use crate::cri::v1::{ContainerConfig, PodSandboxConfig};
use anyhow::{Context, Result, bail};
use prost::Message;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Process {
    pub pid: i32,
    pub start_time: u64,
    pub boot_id: String,
}

impl Process {
    pub fn capture(pid: i32) -> Result<Self> {
        if pid <= 0 {
            bail!("invalid container PID");
        }
        Ok(Self {
            pid,
            start_time: process_stat(pid)?.0,
            boot_id: fs::read_to_string("/proc/sys/kernel/random/boot_id")?,
        })
    }

    pub fn running(&self) -> Result<bool> {
        if fs::read_to_string("/proc/sys/kernel/random/boot_id")? != self.boot_id {
            return Ok(false);
        }
        match process_stat(self.pid) {
            Ok((value, alive)) => Ok(alive && value == self.start_time),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

fn process_stat(pid: i32) -> Result<(u64, bool)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let (_, fields) = stat.rsplit_once(')').context("invalid process stat")?;
    let fields = fields.split_whitespace().collect::<Vec<_>>();
    let state = fields.first().context("missing process state")?;
    let start_time = fields
        .get(19)
        .context("missing process start time")?
        .parse()
        .context("invalid process start time")?;
    Ok((start_time, !matches!(*state, "Z" | "X" | "x")))
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Sandbox {
    pub id: String,
    pub config: Vec<u8>,
    pub created_at: i64,
    pub stopped: bool,
    pub process: Option<Process>,
    pub cgroup: PathBuf,
    pub ip: String,
}

impl Sandbox {
    pub fn config(&self) -> Result<PodSandboxConfig> {
        PodSandboxConfig::decode(self.config.as_slice()).context("decoding sandbox configuration")
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Container {
    pub id: String,
    pub sandbox_id: String,
    pub config: Vec<u8>,
    pub image_ref: String,
    pub created_at: i64,
    #[serde(default)]
    pub creating: bool,
    pub started_at: i64,
    pub finished_at: i64,
    pub exit_code: Option<i32>,
    pub process: Option<Process>,
    pub cgroup: PathBuf,
}

impl Container {
    pub fn config(&self) -> Result<ContainerConfig> {
        ContainerConfig::decode(self.config.as_slice()).context("decoding container configuration")
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct State {
    #[serde(default)]
    pub pending_restores: BTreeSet<String>,
    pub cgroup_root: Option<PathBuf>,
    #[serde(default)]
    pub cgroup_roots: BTreeSet<PathBuf>,
    pub sandboxes: BTreeMap<String, Sandbox>,
    pub containers: BTreeMap<String, Container>,
    #[serde(default)]
    pub pod_network: Option<PodNetwork>,
    #[serde(skip)]
    pub event_stopped: BTreeSet<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct PodNetwork {
    pub subnet: String,
    pub gateway: String,
    pub name: String,
}

pub(super) struct Store {
    path: PathBuf,
    journal: super::state_journal::Journal,
    _lock: File,
}

impl Store {
    pub fn open(home: &Path) -> Result<(Self, State)> {
        let directory = home.join("cri");
        fs::create_dir_all(&directory)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(directory.join("runtime.lock"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error())
                .context("CRI state is already in use by another server");
        }
        let path = directory.join("state.json");
        let (journal, data) = super::state_journal::Journal::open(&directory)?;
        File::open(home)?.sync_all()?;
        let journal_exists = data.is_some();
        let data = match data {
            Some(data) => Some(data),
            None => match fs::read(&path) {
                Ok(data) => Some(data),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error).context("reading persisted CRI state"),
            },
        };
        let mut state: State = match data {
            Some(data) => serde_json::from_slice(&data).context("parsing persisted CRI state")?,
            None => State::default(),
        };
        let store = Self {
            path,
            journal,
            _lock: lock,
        };
        if let Some(root) = &state.cgroup_root {
            state.cgroup_roots.insert(root.clone());
        }
        for root in &state.cgroup_roots {
            super::cgroups::validate_path(root)?;
            if root.file_name().and_then(|name| name.to_str()) != Some("boxr-cri") {
                bail!("invalid persisted CRI cgroup root");
            }
        }
        for marker in &state.pending_restores {
            validate_id(marker).context("invalid persisted CRI restore transaction")?;
        }
        for (id, sandbox) in &state.sandboxes {
            validate_id(id)?;
            super::cgroups::validate_path(&sandbox.cgroup)?;
            if !state
                .cgroup_roots
                .iter()
                .any(|root| sandbox.cgroup.starts_with(root))
                || id != &sandbox.id
                || sandbox.cgroup.file_name().and_then(|name| name.to_str())
                    != Some(format!("pod_{id}").as_str())
            {
                bail!("sandbox state ID does not match its key");
            }
            sandbox.config()?;
        }
        for (id, container) in &state.containers {
            validate_id(id)?;
            let sandbox = state
                .sandboxes
                .get(&container.sandbox_id)
                .context("container state references a missing sandbox")?;
            if id != &container.id || container.cgroup != sandbox.cgroup.join(id) {
                bail!("container state has inconsistent ownership");
            }
            container.config()?;
        }
        if journal_exists {
            store.refresh_readable_snapshot(&serde_json::to_vec(&state)?);
        }
        Ok((store, state))
    }

    pub fn save(&self, state: &State) -> Result<()> {
        let data = serde_json::to_vec(state)?;
        if self.journal.commit(&data)? {
            self.refresh_readable_snapshot(&data);
        }
        Ok(())
    }

    fn refresh_readable_snapshot(&self, data: &[u8]) {
        if let Err(error) = self.publish_readable_snapshot(data) {
            eprintln!("CRI state committed, but could not publish state.json: {error:#}");
        }
    }

    fn publish_readable_snapshot(&self, data: &[u8]) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(
            self.path.parent().context("missing CRI state directory")?,
        )?;
        file.write_all(data)?;
        file.persist(&self.path)
            .map_err(|error| error.error)
            .context("publishing readable CRI state snapshot")?;
        Ok(())
    }
}

pub(super) fn validate_id(id: &str) -> Result<()> {
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("invalid CRI object ID");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_proto_metadata_and_rejects_concurrent_servers() {
        let dir = tempfile::tempdir().unwrap();
        let (store, mut state) = Store::open(dir.path()).unwrap();
        assert!(Store::open(dir.path()).is_err());
        let id = "a".repeat(64);
        let root = PathBuf::from("/sys/fs/cgroup/boxr-state-test/boxr-cri");
        state.cgroup_root = Some(root.clone());
        let config = PodSandboxConfig {
            hostname: "pod-host".into(),
            ..Default::default()
        };
        state.sandboxes.insert(
            id.clone(),
            Sandbox {
                id: id.clone(),
                config: config.encode_to_vec(),
                created_at: 1,
                stopped: true,
                process: None,
                cgroup: root.join(format!("pod_{id}")),
                ip: String::new(),
            },
        );
        store.save(&state).unwrap();
        drop(store);
        let (_, restored) = Store::open(dir.path()).unwrap();
        assert_eq!(
            restored
                .sandboxes
                .values()
                .next()
                .unwrap()
                .config()
                .unwrap(),
            config
        );
    }

    #[test]
    fn corrupt_state_is_not_treated_as_an_empty_runtime() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("cri")).unwrap();
        fs::write(dir.path().join("cri/state.json"), b"broken").unwrap();
        assert!(Store::open(dir.path()).is_err());
        fs::write(
            dir.path().join("cri/state.json"),
            br#"{"cgroup_root":"/tmp/boxr-cri","sandboxes":{},"containers":{}}"#,
        )
        .unwrap();
        assert!(Store::open(dir.path()).is_err());
    }

    #[test]
    fn legacy_state_can_migrate_to_journal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cri/state.json");
        fs::create_dir(dir.path().join("cri")).unwrap();
        let root = PathBuf::from("/sys/fs/cgroup/boxr-state-test/boxr-cri");
        fs::write(
            &path,
            serde_json::to_vec(&State {
                cgroup_root: Some(root.clone()),
                ..State::default()
            })
            .unwrap(),
        )
        .unwrap();
        let (store, imported) = Store::open(dir.path()).unwrap();
        assert_eq!(imported.cgroup_root.as_ref(), Some(&root));
        store.save(&imported).unwrap();
        drop(store);
        fs::remove_file(&path).unwrap();
        let (_, reopened) = Store::open(dir.path()).unwrap();
        assert_eq!(reopened.cgroup_root, Some(root));
        assert!(path.exists());
    }

    #[test]
    fn synced_state_survives_process_death_before_json_publication() {
        use std::os::unix::process::ExitStatusExt;

        const CHILD_HOME: &str = "BOXR_CRI_STATE_CRASH_TEST_HOME";
        let root = PathBuf::from("/sys/fs/cgroup/boxr-state-test/boxr-cri");
        if let Some(home) = std::env::var_os(CHILD_HOME) {
            let (store, mut state) = Store::open(Path::new(&home)).unwrap();
            state.cgroup_root = Some(root);
            assert!(
                store
                    .journal
                    .commit(&serde_json::to_vec(&state).unwrap())
                    .unwrap()
            );
            unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
            unreachable!("failed to stop crash fixture");
        }

        let dir = tempfile::tempdir().unwrap();
        let (store, state) = Store::open(dir.path()).unwrap();
        store.save(&state).unwrap();
        let previous = fs::read(&store.path).unwrap();
        drop(store);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!(
                    "{}::synced_state_survives_process_death_before_json_publication",
                    module_path!().trim_start_matches("boxr::")
                ),
            ])
            .env(CHILD_HOME, dir.path())
            .status()
            .unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        let path = dir.path().join("cri/state.json");
        assert_eq!(fs::read(&path).unwrap(), previous);
        let (_, reopened) = Store::open(dir.path()).unwrap();
        assert_eq!(reopened.cgroup_root, Some(root));
        assert_ne!(fs::read(path).unwrap(), previous);
    }

    #[test]
    fn process_identity_detects_reused_pids_and_reboots() {
        let process = Process::capture(std::process::id() as i32).unwrap();
        assert!(process.running().unwrap());
        let reused = Process {
            start_time: process.start_time + 1,
            ..process.clone()
        };
        assert!(!reused.running().unwrap());
        let rebooted = Process {
            boot_id: "different boot".into(),
            ..process
        };
        assert!(!rebooted.running().unwrap());
    }

    #[test]
    fn exited_unreaped_process_is_not_reported_running() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let process = Process::capture(child.id() as i32).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while process.running().unwrap() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let running = process.running().unwrap();
        child.wait().unwrap();
        assert!(!running);
    }
}
