use super::checkpoint_capture::{Paused, snapshot};
use super::checkpoint_io::{Checked, Directory, Operation, cleanup_error, sync_tree, write_json};
use super::*;
use prost::Message;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::process::Command;
use tonic::Request;

pub(super) const FORMAT: u32 = 1;

#[derive(Serialize, Deserialize)]
pub(super) struct Manifest {
    pub version: u32,
    pub architecture: String,
    pub sandbox: Vec<u8>,
    pub containers: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Entry {
    pub id: String,
    pub config: Vec<u8>,
    pub stdio: Vec<(u32, String)>,
    pub mounts: Vec<crate::runtime::linux::cri_checkpoint::ExternalMount>,
}

impl Lifecycle {
    pub async fn checkpoint_pod(
        self: &Arc<Self>,
        request: Request<CheckpointPodRequest>,
    ) -> Result<CheckpointPodResponse, Status> {
        let (operation, _cancel) = Operation::new(&request, None)?;
        let request = request.into_inner();
        validate_options(&request.options)?;
        let runtime = self.clone();
        tokio::spawn(async move {
            runtime.capture_pod(request, operation).await?;
            Ok(CheckpointPodResponse {})
        })
        .await
        .map_err(|error| Status::internal(format!("checkpoint task failed: {error}")))?
    }

    pub async fn checkpoint_container(
        self: &Arc<Self>,
        request: Request<CheckpointContainerRequest>,
    ) -> Result<CheckpointContainerResponse, Status> {
        if request.get_ref().timeout < 0 {
            return Err(Status::invalid_argument(
                "checkpoint timeout must not be negative",
            ));
        }
        let seconds = match request.get_ref().timeout {
            0 => 60,
            value => value as u64,
        };
        let (operation, _cancel) = Operation::new(&request, Some(Duration::from_secs(seconds)))?;
        let request = request.into_inner();
        let runtime = self.clone();
        tokio::spawn(async move {
            let path = Path::new(&request.location);
            let parent = Directory::open(
                path.parent()
                    .and_then(Path::to_str)
                    .ok_or_else(|| Status::invalid_argument("invalid checkpoint archive path"))?,
                false,
            )?;
            let filename = path
                .file_name()
                .ok_or_else(|| Status::invalid_argument("archive filename is required"))?;
            let target = parent.path().join(filename);
            if target
                .try_exists()
                .map_err(|error| internal(error.into()))?
            {
                return Err(Status::already_exists("checkpoint archive already exists"));
            }
            let temporary =
                tempfile::tempdir_in(parent.path()).map_err(|error| internal(error.into()))?;
            let sandbox_id = {
                let state = runtime.state.lock().await;
                state
                    .containers
                    .get(&request.container_id)
                    .ok_or_else(|| Status::not_found("container not found"))?
                    .sandbox_id
                    .clone()
            };
            let captured = runtime
                .capture_pod(
                    CheckpointPodRequest {
                        pod_sandbox_id: sandbox_id,
                        output_path: temporary
                            .path()
                            .canonicalize()
                            .map_err(|error| internal(error.into()))?
                            .to_str()
                            .context("non-UTF-8 checkpoint directory")
                            .map_err(internal)?
                            .into(),
                        container_ids: vec![request.container_id],
                        options: Default::default(),
                    },
                    operation.clone(),
                )
                .await;
            if let Err(error) = captured {
                return Err(cleanup_error(error, temporary.close()));
            }
            tokio::task::spawn_blocking(move || {
                let result = (|| {
                    operation.check()?;
                    let mut file = tempfile::NamedTempFile::new_in(parent.path())
                        .map_err(|error| internal(error.into()))?;
                    let archived = (|| {
                        let mut archive = tar::Builder::new(Checked {
                            inner: file.as_file_mut(),
                            operation: &operation,
                        });
                        archive
                            .append_dir_all("checkpoint", temporary.path().join("checkpoint"))
                            .map_err(|error| internal(error.into()))?;
                        archive.finish().map_err(|error| internal(error.into()))?;
                        Ok::<_, Status>(())
                    })();
                    if let Err(error) = archived {
                        return Err(cleanup_error(
                            operation.check().err().unwrap_or(error),
                            file.close(),
                        ));
                    }
                    file.as_file()
                        .sync_all()
                        .map_err(|error| internal(error.into()))?;
                    operation.check()?;
                    file.persist_noclobber(&target).map_err(|error| {
                        let status = if error.error.kind() == std::io::ErrorKind::AlreadyExists {
                            Status::already_exists("checkpoint archive already exists")
                        } else {
                            internal(error.error.into())
                        };
                        cleanup_error(status, error.file.close())
                    })?;
                    parent
                        .sync()
                        .and_then(|_| operation.check())
                        .map_err(|error| cleanup_error(error, fs::remove_file(&target)))?;
                    Ok(CheckpointContainerResponse {})
                })();
                let cleanup = temporary.close();
                match result {
                    Ok(response) => {
                        cleanup.map_err(|error| {
                            cleanup_error(internal(error.into()), fs::remove_file(&target))
                        })?;
                        Ok(response)
                    }
                    Err(error) => Err(cleanup_error(error, cleanup)),
                }
            })
            .await
            .map_err(|error| Status::internal(format!("archiving checkpoint: {error}")))?
        })
        .await
        .map_err(|error| Status::internal(format!("checkpoint task failed: {error}")))?
    }

    async fn capture_pod(
        self: &Arc<Self>,
        request: CheckpointPodRequest,
        operation: Operation,
    ) -> Result<(), Status> {
        operation.check()?;
        validate_options(&request.options)?;
        let state = self.state.clone().lock_owned().await;
        operation.check()?;
        let sandbox = state
            .sandboxes
            .get(&request.pod_sandbox_id)
            .ok_or_else(|| Status::not_found("sandbox not found"))?;
        if !super::sandboxes::sandbox_ready(sandbox).map_err(internal)? {
            return Err(Status::failed_precondition("sandbox is not running"));
        }
        if request.container_ids.is_empty() {
            return Err(Status::invalid_argument(
                "at least one running container is required",
            ));
        }
        let mut unique = BTreeSet::new();
        let mut containers = Vec::new();
        let mut names = BTreeSet::new();
        for id in &request.container_ids {
            if !unique.insert(id) {
                return Err(Status::invalid_argument(
                    "duplicate checkpoint container ID",
                ));
            }
            let container = state
                .containers
                .get(id)
                .ok_or_else(|| Status::not_found("checkpoint container not found"))?;
            if container.sandbox_id != sandbox.id {
                return Err(Status::invalid_argument(
                    "checkpoint container belongs to another sandbox",
                ));
            }
            if container.creating
                || container.exit_code.is_some()
                || !container
                    .process
                    .as_ref()
                    .map(Process::running)
                    .transpose()
                    .map_err(internal)?
                    .unwrap_or(false)
            {
                return Err(Status::failed_precondition(
                    "checkpoint container is not running",
                ));
            }
            let config = container.config().map_err(internal)?;
            validate_namespaces(&sandbox.config().map_err(internal)?, &config)?;
            if !config.mounts.is_empty() || !config.devices.is_empty() {
                return Err(Status::unimplemented(
                    "checkpointing caller-provided mounts and devices is unsupported",
                ));
            }
            let name = config
                .metadata
                .as_ref()
                .map(|metadata| metadata.name.as_str())
                .filter(|name| !name.is_empty())
                .ok_or_else(|| Status::invalid_argument("checkpoint container name is required"))?;
            if !names.insert(name.to_owned()) {
                return Err(Status::invalid_argument(
                    "checkpoint container names must be unique",
                ));
            }
            containers.push(container.clone());
        }
        let sandbox_config = sandbox.config().map_err(internal)?.encode_to_vec();
        tokio::task::spawn_blocking(move || {
            // Hold lifecycle ownership until all selected tasks have been resumed.
            let _state = state;
            let output = Directory::open(&request.output_path, true)?;
            operation.prerequisites()?;
            let temporary =
                tempfile::tempdir_in(output.path()).map_err(|error| internal(error.into()))?;
            let paths = containers
                .iter()
                .map(|container| container.cgroup.clone())
                .collect::<Vec<_>>();
            let mut paused = match Paused::all(&paths, &operation) {
                Ok(paused) => paused,
                Err(error) => return Err(cleanup_error(error, temporary.close())),
            };
            let result = (|| {
                let mut manifest = Manifest {
                    version: FORMAT,
                    architecture: std::env::consts::ARCH.into(),
                    sandbox: sandbox_config,
                    containers: Vec::new(),
                };
                for container in &containers {
                    operation.check()?;
                    let process = container.process.as_ref().ok_or_else(|| {
                        Status::failed_precondition("checkpoint process is missing")
                    })?;
                    if !process.running().map_err(internal)? {
                        return Err(Status::failed_precondition("checkpoint process exited"));
                    }
                    let directory = temporary.path().join(&container.id);
                    fs::create_dir(&directory).map_err(|error| internal(error.into()))?;
                    let images = directory.join("images");
                    fs::create_dir(&images).map_err(|error| internal(error.into()))?;
                    snapshot(process.pid, &directory.join("rootfs.tar"), &operation)?;
                    let mut command = Command::new("criu");
                    command
                        .args(["dump", "--no-default-config", "--tree"])
                        .arg(process.pid.to_string())
                        .arg("--images-dir")
                        .arg(&images)
                        .args(["--leave-stopped", "--shell-job", "--empty-ns", "net"]);
                    let mut stdio = Vec::new();
                    let mounts = super::checkpoint_mounts::capture(
                        process.pid,
                        &directory,
                        &mut command,
                        &operation,
                    )?;
                    for fd in 0..3 {
                        let source = format!("/proc/{}/fd/{fd}", process.pid);
                        let link =
                            fs::read_link(&source).map_err(|error| internal(error.into()))?;
                        let value = link
                            .to_str()
                            .context("invalid checkpoint stdio")
                            .map_err(internal)?;
                        if value.starts_with("pipe:[") {
                            stdio.push((fd, value.to_owned()));
                        } else {
                            use std::os::unix::fs::FileTypeExt;
                            let metadata =
                                fs::metadata(&source).map_err(|error| internal(error.into()))?;
                            if metadata.file_type().is_char_device()
                                && value.starts_with("/dev/pts/")
                            {
                                let resource =
                                    format!("tty[{:x}:{:x}]", metadata.rdev(), metadata.dev());
                                command.arg("--external").arg(&resource);
                                if !stdio.iter().any(|(_, existing)| existing == &resource) {
                                    stdio.push((fd, resource));
                                }
                            }
                        }
                    }
                    operation.command(&mut command)?;
                    validate_shared_memory(&images)?;
                    manifest.containers.push(Entry {
                        id: container.id.clone(),
                        config: container.config.clone(),
                        stdio,
                        mounts,
                    });
                }
                write_json(&temporary.path().join("manifest.json"), &manifest)?;
                operation.check()
            })();
            let resumed = paused.resume().map_err(internal);
            let result = match (result, resumed) {
                (Err(error), Ok(())) => Err(operation.check().err().unwrap_or(error)),
                (result, Err(error)) => Err(Status::internal(format!(
                    "resuming pod after checkpoint: {error}; checkpoint result: {result:?}"
                ))),
                (Ok(()), Ok(())) => {
                    sync_tree(temporary.path(), &operation).and_then(|_| operation.check())
                }
            };
            if let Err(error) = result {
                return Err(cleanup_error(error, temporary.close()));
            }
            let published = match output.publish(temporary.path()) {
                Ok(path) => path,
                Err(error) => return Err(cleanup_error(error, temporary.close())),
            };
            let _old_staging_path = temporary.keep();
            output
                .sync()
                .and_then(|_| operation.check())
                .map_err(|error| cleanup_error(error, fs::remove_dir_all(published)))
        })
        .await
        .map_err(|error| Status::internal(format!("capturing checkpoint: {error}")))?
    }
}

pub(super) fn validate_namespaces(
    sandbox: &PodSandboxConfig,
    container: &ContainerConfig,
) -> Result<(), Status> {
    let options = container
        .linux
        .as_ref()
        .and_then(|linux| linux.security_context.as_ref())
        .and_then(|security| security.namespace_options.as_ref())
        .or_else(|| {
            sandbox
                .linux
                .as_ref()
                .and_then(|linux| linux.security_context.as_ref())
                .and_then(|security| security.namespace_options.as_ref())
        })
        .cloned()
        .unwrap_or_default();
    if options.pid != NamespaceMode::Container as i32 || options.ipc != NamespaceMode::Pod as i32 {
        return Err(Status::unimplemented(
            "CRI checkpoints require per-container PID namespaces and pod IPC namespaces",
        ));
    }
    Ok(())
}

pub(super) fn validate_shared_memory(images: &Path) -> Result<(), Status> {
    for entry in fs::read_dir(images).map_err(|error| internal(error.into()))? {
        let entry = entry.map_err(|error| internal(error.into()))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if ["ipcns-shm-", "ipcns-sem-", "ipcns-msg-", "shmem", "memfd"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            return Err(Status::unimplemented(
                "checkpointing shared IPC objects, shared memory, and memfds is unsupported",
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_options(
    options: &std::collections::HashMap<String, String>,
) -> Result<(), Status> {
    if !options.is_empty() {
        return Err(Status::invalid_argument(
            "Boxr does not support runtime-specific checkpoint options",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_shared_pid_and_ipc_modes_fail_before_capture() {
        let sandbox = PodSandboxConfig::default();
        let mut container = ContainerConfig::default();
        assert_eq!(
            validate_namespaces(&sandbox, &container)
                .unwrap_err()
                .code(),
            tonic::Code::Unimplemented
        );
        container.linux = Some(LinuxContainerConfig {
            security_context: Some(LinuxContainerSecurityContext {
                namespace_options: Some(NamespaceOption {
                    pid: NamespaceMode::Container as i32,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        });
        validate_namespaces(&sandbox, &container).unwrap();
        container
            .linux
            .as_mut()
            .unwrap()
            .security_context
            .as_mut()
            .unwrap()
            .namespace_options
            .as_mut()
            .unwrap()
            .ipc = NamespaceMode::Node as i32;
        assert!(validate_namespaces(&sandbox, &container).is_err());
    }

    #[test]
    fn shared_ipc_and_memfd_images_are_explicitly_unsupported() {
        let images = tempfile::tempdir().unwrap();
        fs::write(images.path().join("inventory.img"), "inventory").unwrap();
        validate_shared_memory(images.path()).unwrap();
        for name in [
            "ipcns-shm-10.img",
            "ipcns-sem-10.img",
            "ipcns-msg-10.img",
            "shmem-1.img",
            "memfd.img",
        ] {
            fs::write(images.path().join(name), "state").unwrap();
            assert_eq!(
                validate_shared_memory(images.path()).unwrap_err().code(),
                tonic::Code::Unimplemented
            );
            fs::remove_file(images.path().join(name)).unwrap();
        }
    }
}
