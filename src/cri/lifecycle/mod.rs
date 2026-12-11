use crate::cri::v1::*;
use crate::oci::runtime::Spec;
use crate::storage::ImageStore;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tonic::Status;

mod cgroups;
mod checkpoint;
mod checkpoint_capture;
mod checkpoint_io;
mod checkpoint_mounts;
mod container_status;
mod containers;
pub(super) mod events;
mod exec;
mod forward;
mod metrics;
mod network_config;
mod options;
mod pod_stats;
mod pty;
mod resources;
mod restore;
mod sandboxes;
mod state;
mod state_journal;
mod stats;
mod status;
pub(super) mod streaming;

use state::{Process, State, Store};

pub(super) struct Lifecycle {
    home: PathBuf,
    images: Arc<ImageStore>,
    store: Store,
    state: Arc<Mutex<State>>,
    streaming: streaming::Registry,
    events: events::EventHub,
}

impl Lifecycle {
    pub fn open(images: Arc<ImageStore>) -> Result<Self> {
        fs::create_dir_all(images.home())?;
        let home = images.home().canonicalize()?;
        crate::network::NetworkStore::primary_with_home_checked(&home)?;
        let (store, mut state) = Store::open(&home)?;
        for sandbox in state
            .sandboxes
            .values_mut()
            .filter(|sandbox| !sandbox.stopped && sandbox.process.is_none())
        {
            sandbox.process =
                recover_process(&home, &sandbox.id, &sandbox.cgroup.join(&sandbox.id))?;
        }
        for container in state.containers.values_mut().filter(|container| {
            container.started_at != 0
                && container.process.is_none()
                && container.exit_code.is_none()
        }) {
            container.process = recover_process(&home, &container.id, &container.cgroup)?;
        }
        state.event_stopped.extend(
            state
                .containers
                .values()
                .filter(|container| container.exit_code.is_some())
                .map(|container| container.id.clone()),
        );
        exec::cleanup_pending(&state)?;
        store.save(&state)?;
        let runtime = Self {
            home,
            images,
            store,
            state: Arc::new(Mutex::new(state)),
            streaming: streaming::Registry::default(),
            events: events::EventHub::new(),
        };
        {
            let mut state = runtime
                .state
                .try_lock()
                .context("locking startup CRI state")?;
            for marker in state.pending_restores.clone() {
                runtime
                    .cleanup_restore(&mut state, &marker)
                    .context("rolling back interrupted CRI restore")?;
            }
            runtime
                .recover_prepared_restores(&state)
                .context("recovering committed CRI process restores")?;
        }
        Ok(runtime)
    }
}

fn recover_process(home: &Path, id: &str, cgroup: &Path) -> Result<Option<Process>> {
    let value = match fs::read_to_string(home.join("containers").join(id).join("container.pid")) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("reading pending CRI process PID"),
    };
    let pid: i32 = value
        .trim()
        .parse()
        .context("invalid pending CRI process PID")?;
    let membership = match fs::read_to_string(format!("/proc/{pid}/cgroup")) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("reading pending CRI process cgroup"),
    };
    let expected = cgroup
        .strip_prefix("/sys/fs/cgroup")?
        .to_str()
        .context("invalid CRI cgroup path")?;
    if !membership
        .lines()
        .any(|line| line.strip_prefix("0::/") == Some(expected))
    {
        eprintln!("Warning: ignoring stale CRI PID file for {id}: process is outside its cgroup");
        return Ok(None);
    }
    let process = match Process::capture(pid) {
        Ok(process) => process,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error).context("recovering pending CRI process identity"),
    };
    Ok(process.running()?.then_some(process))
}

fn rollback_error(error: anyhow::Error, cleanup: Result<()>) -> Status {
    internal(match cleanup {
        Ok(()) => error,
        Err(cleanup) => error.context(format!("CRI rollback also failed: {cleanup:#}")),
    })
}

impl Lifecycle {
    fn bundle(&self, id: &str) -> Result<PathBuf> {
        state::validate_id(id)?;
        Ok(self.home.join("containers").join(id))
    }

    fn configure_bundle(
        &self,
        id: &str,
        cgroup: &Path,
        configure: impl FnOnce(&mut Spec),
    ) -> Result<()> {
        let bundle = self.bundle(id)?;
        let mut spec: Spec = serde_json::from_slice(
            &fs::read(bundle.join("config.json")).context("reading CRI OCI configuration")?,
        )
        .context("decoding CRI OCI configuration")?;
        let overlay = super::image_fs::parse_mounts(&fs::read("/proc/self/mountinfo")?)?
            .contains(&bundle.join("rootfs"));
        spec.annotations
            .get_or_insert_with(Default::default)
            .insert(
                "boxr.cri.writableLayer".into(),
                if overlay { "upper" } else { "rootfs" }.into(),
            );
        spec.annotations
            .get_or_insert_with(Default::default)
            .insert(
                "boxr.cri.cgroup".into(),
                cgroup.to_str().context("non-UTF-8 cgroup path")?.into(),
            );
        configure(&mut spec);
        spec.save_to_bundle(&bundle)
    }

    async fn start(&self, id: &str) -> Result<Option<Process>> {
        crate::start_container_with_home(id, Some(&self.home), false)
            .await
            .context("starting native CRI container")?;
        let bundle = self.bundle(id)?;
        let restore = bundle.join("cri-restore.json").try_exists()?;
        for _ in 0..150 {
            if restore {
                match fs::read_to_string(bundle.join("cri-restore.error")) {
                    Ok(error) => bail!("restoring checkpointed process: {error}"),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error).context("reading CRIU restore failure"),
                }
            }
            if bundle.join("boxr-exitcode").exists() {
                if restore && !bundle.join("cri-restore.started").try_exists()? {
                    bail!("CRIU restore exited before restoring the process; see container log");
                }
                return Ok(None);
            }
            match fs::read_to_string(bundle.join("container.pid")) {
                Ok(value) => {
                    let pid = value.trim().parse().context("invalid container PID")?;
                    let process = match Process::capture(pid) {
                        Ok(process) => process,
                        Err(error)
                            if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                                error.kind() == std::io::ErrorKind::NotFound
                            }) =>
                        {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                        Err(error) => return Err(error).context("capturing container identity"),
                    };
                    if process.running()?
                        && (!restore || bundle.join("cri-restore.started").try_exists()?)
                    {
                        return Ok(Some(process));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).context("reading container PID"),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        bail!("container init did not become ready");
    }

    async fn stop(&self, id: &str, process: Option<&Process>, seconds: i64) -> Result<()> {
        if seconds < 0 {
            bail!("stop timeout must not be negative");
        }
        if let Some(process) = process {
            if process.running()? {
                crate::stop_container_with_home_and_timeout(
                    id,
                    None,
                    Some(seconds as u64),
                    Some(&self.home),
                    true,
                    None,
                )?;
            }
        }
        Ok(())
    }

    fn remove_bundle(&self, id: &str) -> Result<()> {
        let bundle = self.bundle(id)?;
        crate::network::NetworkStore::primary_with_home_checked(&self.home)?
            .disconnect_primary_checked(id)?;
        if bundle.exists() {
            let mut mounts = super::image_fs::parse_mounts(&fs::read("/proc/self/mountinfo")?)?
                .into_iter()
                .filter(|path| path.starts_with(&bundle))
                .collect::<Vec<_>>();
            mounts.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
            for mount in mounts {
                nix::mount::umount2(&mount, nix::mount::MntFlags::MNT_DETACH)
                    .with_context(|| format!("unmounting {}", mount.display()))?;
            }
            match fs::remove_dir_all(&bundle) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    crate::runtime::linux::remove_cri_bundle(&bundle)
                        .context("removing CRI container bundle in mapped user namespace")?;
                }
                Err(error) => return Err(error).context("removing CRI container bundle"),
            }
        }
        crate::storage::ContainerStore::with_home(self.home.clone()).remove_primary_checked(id)?;
        Ok(())
    }
}

fn internal(error: anyhow::Error) -> Status {
    if error
        .downcast_ref::<crate::cli::usage_errors::ValidationError>()
        .is_some()
    {
        Status::invalid_argument(error.to_string())
    } else {
        Status::internal(format!("{error:#}"))
    }
}

fn timestamp() -> Result<i64> {
    chrono::Utc::now()
        .timestamp_nanos_opt()
        .filter(|value| *value > 0)
        .context("invalid CRI timestamp")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cri::v1::runtime_service_server::RuntimeService;
    use prost::Message;
    use tokio_stream::StreamExt;

    #[test]
    fn pending_process_recovery_requires_matching_cgroup_membership() {
        let home = tempfile::tempdir().unwrap();
        let id = "a".repeat(64);
        let bundle = home.path().join("containers").join(&id);
        fs::create_dir_all(&bundle).unwrap();
        fs::write(bundle.join("container.pid"), std::process::id().to_string()).unwrap();
        let membership = fs::read_to_string("/proc/self/cgroup").unwrap();
        let relative = membership
            .lines()
            .find_map(|line| line.strip_prefix("0::/"))
            .unwrap();
        let cgroup = Path::new("/sys/fs/cgroup").join(relative);
        let process = recover_process(home.path(), &id, &cgroup).unwrap().unwrap();
        assert_eq!(process.pid, std::process::id() as i32);
        assert!(
            recover_process(home.path(), &id, &cgroup.join("another-container"))
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn container_stats_stream_returns_real_samples_and_propagates_errors() {
        let home = tempfile::tempdir().unwrap();
        let images = Arc::new(ImageStore::with_home(home.path().to_path_buf()));
        let lifecycle = Arc::new(Lifecycle::open(images.clone()).unwrap());
        let process = Process::capture(std::process::id() as i32).unwrap();
        for (id_char, label) in [('a', "first"), ('b', "second")] {
            let id = id_char.to_string().repeat(64);
            let cgroup = home.path().join(format!("cgroup-{id_char}"));
            fs::create_dir(&cgroup).unwrap();
            for (file, contents) in [
                ("cpu.stat", "usage_usec 150\n"),
                ("memory.current", "4096"),
                (
                    "memory.stat",
                    "anon 3000\ninactive_file 1000\npgfault 22\npgmajfault 2\n",
                ),
                ("memory.max", "8192"),
                ("pids.current", "1"),
            ] {
                fs::write(cgroup.join(file), contents).unwrap();
            }
            let bundle = home.path().join("containers").join(&id);
            fs::create_dir_all(bundle.join("rootfs")).unwrap();
            let mut spec = Spec::new_default(None, None, None);
            spec.annotations = Some(std::collections::HashMap::from([(
                "boxr.cri.writableLayer".into(),
                "rootfs".into(),
            )]));
            spec.save_to_bundle(&bundle).unwrap();
            let config = ContainerConfig {
                labels: std::collections::HashMap::from([("app".into(), label.into())]),
                ..Default::default()
            };
            lifecycle.state.lock().await.containers.insert(
                id.clone(),
                state::Container {
                    id,
                    sandbox_id: "sandbox".into(),
                    config: config.encode_to_vec(),
                    image_ref: String::new(),
                    created_at: 1,
                    creating: false,
                    started_at: 1,
                    finished_at: 0,
                    exit_code: None,
                    process: Some(process.clone()),
                    cgroup,
                },
            );
        }
        let service = super::super::Cri { images, lifecycle };
        let mut stream = service
            .stream_container_stats(tonic::Request::new(StreamContainerStatsRequest::default()))
            .await
            .unwrap()
            .into_inner();
        let mut ids = Vec::new();
        while let Some(batch) = stream.next().await {
            let batch = batch.unwrap();
            assert_eq!(batch.container_stats.len(), 1);
            let stat = &batch.container_stats[0];
            ids.push(stat.attributes.as_ref().unwrap().id.clone());
            assert_eq!(
                stat.cpu
                    .as_ref()
                    .unwrap()
                    .usage_core_nano_seconds
                    .as_ref()
                    .unwrap()
                    .value,
                150_000
            );
        }
        assert_eq!(ids, vec!["a".repeat(64), "b".repeat(64)]);
        let filter = ContainerStatsFilter {
            label_selector: std::collections::HashMap::from([("app".into(), "second".into())]),
            ..Default::default()
        };
        let mut stream = service
            .stream_container_stats(tonic::Request::new(StreamContainerStatsRequest {
                filter: Some(filter),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            stream.next().await.unwrap().unwrap().container_stats[0]
                .attributes
                .as_ref()
                .unwrap()
                .id,
            "b".repeat(64)
        );
        assert!(stream.next().await.is_none());
        fs::remove_file(home.path().join("cgroup-a/cpu.stat")).unwrap();
        assert_eq!(
            service
                .stream_container_stats(tonic::Request::new(StreamContainerStatsRequest::default()))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Internal
        );
    }
}
