use super::checkpoint::{FORMAT, Manifest, validate_options};
use super::checkpoint_io::{Checked, Directory, Operation, read_json, write_json};
use super::*;
use prost::Message;
use std::collections::{BTreeMap, BTreeSet};
use tonic::Request;

const TRANSACTION: &str = "io.boxr.cri.restore-transaction";

impl Lifecycle {
    pub(super) fn recover_prepared_restores(&self, state: &State) -> Result<()> {
        for container in state
            .containers
            .values()
            .filter(|container| !container.creating && container.started_at == 0)
        {
            if !self
                .bundle(&container.id)?
                .join("cri-restore.json")
                .try_exists()?
                || container.cgroup.is_dir()
            {
                continue;
            }
            let sandbox = state
                .sandboxes
                .get(&container.sandbox_id)
                .context("missing restore sandbox")?;
            if !super::sandboxes::sandbox_ready(sandbox)? {
                continue;
            }
            let cgroup = cgroups::create_container(&sandbox.cgroup, &container.id)
                .context("recovering prepared restore cgroup after daemon restart")?;
            let config = container.config()?;
            super::containers::apply_resources(
                &cgroup,
                config
                    .linux
                    .as_ref()
                    .and_then(|linux| linux.resources.as_ref()),
            )?;
        }
        Ok(())
    }

    pub async fn restore_pod(
        self: &Arc<Self>,
        request: Request<RestorePodRequest>,
    ) -> Result<RestorePodResponse, Status> {
        let (operation, _cancel) = Operation::new(&request, None)?;
        let request = request.into_inner();
        validate_options(&request.options)?;
        if !request.runtime_handler.is_empty() {
            return Err(Status::invalid_argument("unknown restore runtime handler"));
        }
        let runtime = self.clone();
        tokio::spawn(async move {
            let input = Directory::open(&request.checkpoint_path, false)?;
            let checkpoint = input.path().join("checkpoint");
            let manifest: Manifest = read_json(&checkpoint.join("manifest.json"))?;
            validate(&request, &manifest)?;
            let probe = operation.clone();
            let verify_checkpoint = checkpoint.clone();
            let checkpoint_ids = manifest
                .containers
                .iter()
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>();
            tokio::task::spawn_blocking(move || {
                for id in checkpoint_ids {
                    probe.check()?;
                    let images = verify_checkpoint.join(id).join("images");
                    let inventory =
                        fs::symlink_metadata(images.join("inventory.img")).map_err(|error| {
                            Status::invalid_argument(format!("missing CRIU inventory: {error}"))
                        })?;
                    if !inventory.is_file() || inventory.len() < 8 {
                        return Err(Status::invalid_argument("invalid CRIU inventory"));
                    }
                    super::checkpoint::validate_shared_memory(&images)?;
                }
                probe.prerequisites()
            })
            .await
            .map_err(|error| Status::internal(format!("checking CRIU: {error}")))??;
            operation.check()?;
            let marker = crate::new_container_id();
            {
                let mut state = runtime.state.lock().await;
                let mut next = state.clone();
                next.pending_restores.insert(marker.clone());
                runtime.store.save(&next).map_err(internal)?;
                *state = next;
            }
            let result = runtime
                .prepare_restore(request, manifest, checkpoint, &marker, &operation)
                .await;
            if result.is_err() || operation.check().is_err() {
                let mut state = runtime.state.lock().await;
                if let Err(cleanup) = runtime.cleanup_restore(&mut state, &marker) {
                    return Err(Status::internal(format!(
                        "restore result: {result:?}; rollback failed: {cleanup:#}"
                    )));
                }
                operation.check()?;
                return result;
            }
            let mut state = runtime.state.lock().await;
            let committed = (|| {
                operation.check()?;
                let mut next = state.clone();
                for sandbox in next.sandboxes.values_mut() {
                    let mut config = sandbox.config().map_err(internal)?;
                    if config.annotations.get(TRANSACTION) == Some(&marker) {
                        config.annotations.remove(TRANSACTION);
                        sandbox.config = config.encode_to_vec();
                    }
                }
                for container in next.containers.values_mut() {
                    let mut config = container.config().map_err(internal)?;
                    if config.annotations.get(TRANSACTION) == Some(&marker) {
                        config.annotations.remove(TRANSACTION);
                        container.config = config.encode_to_vec();
                    }
                }
                next.pending_restores.remove(&marker);
                runtime.store.save(&next).map_err(internal)?;
                operation.check()?;
                Ok::<_, Status>(next)
            })();
            match committed {
                Ok(next) => *state = next,
                Err(error) => {
                    return Err(match runtime.cleanup_restore(&mut state, &marker) {
                        Ok(()) => error,
                        Err(cleanup) => Status::internal(format!(
                            "{error}; restore commit rollback failed: {cleanup:#}"
                        )),
                    });
                }
            };
            result
        })
        .await
        .map_err(|error| Status::internal(format!("restore task failed: {error}")))?
    }

    async fn prepare_restore(
        self: &Arc<Self>,
        request: RestorePodRequest,
        manifest: Manifest,
        checkpoint: PathBuf,
        marker: &str,
        operation: &Operation,
    ) -> Result<RestorePodResponse, Status> {
        let mut config = request
            .config
            .context("missing validated sandbox config")
            .map_err(internal)?;
        config.annotations.insert(TRANSACTION.into(), marker.into());
        operation.check()?;
        let sandbox = self
            .run_pod_sandbox(RunPodSandboxRequest {
                config: Some(config.clone()),
                runtime_handler: String::new(),
            })
            .await?;
        let mut response = RestorePodResponse {
            pod_sandbox_id: sandbox.pod_sandbox_id.clone(),
            restored_containers: Vec::new(),
        };
        let mut entries = manifest
            .containers
            .into_iter()
            .map(|entry| {
                let config = ContainerConfig::decode(entry.config.as_slice())
                    .map_err(|error| internal(error.into()))?;
                let name = config
                    .metadata
                    .context("missing validated container name")
                    .map_err(internal)?
                    .name;
                Ok((name, entry))
            })
            .collect::<Result<BTreeMap<_, _>, Status>>()?;
        for mut container in request.container_configs {
            operation.check()?;
            let name = container
                .metadata
                .as_ref()
                .context("missing validated container name")
                .map_err(internal)?
                .name
                .clone();
            let entry = entries
                .remove(&name)
                .context("missing validated checkpoint entry")
                .map_err(internal)?;
            container
                .annotations
                .insert(TRANSACTION.into(), marker.into());
            let created = self
                .create_container(CreateContainerRequest {
                    pod_sandbox_id: sandbox.pod_sandbox_id.clone(),
                    config: Some(container),
                    sandbox_config: Some(config.clone()),
                })
                .await?;
            operation.check()?;
            let bundle = self.bundle(&created.container_id).map_err(internal)?;
            let source = checkpoint.join(&entry.id);
            let operation = operation.clone();
            tokio::task::spawn_blocking(move || {
                operation.check()?;
                let destination = bundle.join("cri-restore");
                fs::create_dir(&destination).map_err(|error| internal(error.into()))?;
                let images = destination.join("images");
                copy_images(&source.join("images"), &images, &operation)?;
                copy_images(
                    &source.join("external"),
                    &destination.join("external"),
                    &operation,
                )?;
                let root = destination.join("rootfs");
                fs::create_dir(&root).map_err(|error| internal(error.into()))?;
                let mut archive = tar::Archive::new(Checked {
                    inner: fs::File::open(source.join("rootfs.tar"))
                        .map_err(|error| internal(error.into()))?,
                    operation: &operation,
                });
                archive.set_preserve_permissions(true);
                archive.set_preserve_ownerships(true);
                archive.set_unpack_xattrs(true);
                for entry in archive.entries().map_err(|error| internal(error.into()))? {
                    operation.check()?;
                    if !entry
                        .map_err(|error| internal(error.into()))?
                        .unpack_in(&root)
                        .map_err(|error| internal(error.into()))?
                    {
                        return Err(Status::invalid_argument(
                            "checkpoint filesystem escapes its root",
                        ));
                    }
                }
                let mut spec: Spec = serde_json::from_slice(
                    &fs::read(bundle.join("config.json"))
                        .map_err(|error| internal(error.into()))?,
                )
                .map_err(|error| internal(error.into()))?;
                spec.root.path = "cri-restore/rootfs".into();
                spec.save_to_bundle(&bundle).map_err(internal)?;
                write_json(
                    &bundle.join("cri-restore.json"),
                    &crate::runtime::linux::cri_checkpoint::Recipe {
                        version: FORMAT,
                        stdio: entry.stdio,
                        mounts: entry.mounts,
                    },
                )?;
                operation.check()
            })
            .await
            .map_err(|error| {
                Status::internal(format!("preparing restored container: {error}"))
            })??;
            response.restored_containers.push(RestoredContainer {
                name,
                container_id: created.container_id,
            });
        }
        operation.check()?;
        Ok(response)
    }

    pub(super) fn cleanup_restore(&self, state: &mut State, marker: &str) -> Result<()> {
        state::validate_id(marker).context("invalid pending restore transaction ID")?;
        let mut ids = Vec::new();
        for sandbox in state.sandboxes.values() {
            if sandbox
                .config()?
                .annotations
                .get(TRANSACTION)
                .map(String::as_str)
                == Some(marker)
            {
                ids.push(sandbox.id.clone());
            }
        }
        for id in ids {
            let sandbox = state
                .sandboxes
                .get(&id)
                .context("missing restore sandbox")?
                .clone();
            cgroups::kill(&sandbox.cgroup)?;
            let containers = state
                .containers
                .values()
                .filter(|container| container.sandbox_id == id)
                .map(|container| container.id.clone())
                .collect::<Vec<_>>();
            for container in containers {
                self.remove_container_locked(state, &container)?;
            }
            self.remove_bundle(&id)?;
            cgroups::remove(&sandbox.cgroup.join(&id))?;
            cgroups::remove(&sandbox.cgroup)?;
            let mut next = state.clone();
            next.sandboxes.remove(&id);
            self.store.save(&next)?;
            *state = next;
        }
        let mut next = state.clone();
        next.pending_restores.remove(marker);
        self.store.save(&next)?;
        *state = next;
        Ok(())
    }
}

fn copy_images(source: &Path, destination: &Path, operation: &Operation) -> Result<(), Status> {
    fs::create_dir(destination).map_err(|error| internal(error.into()))?;
    for entry in fs::read_dir(source).map_err(|error| internal(error.into()))? {
        operation.check()?;
        let entry = entry.map_err(|error| internal(error.into()))?;
        if !entry
            .file_type()
            .map_err(|error| internal(error.into()))?
            .is_file()
        {
            return Err(Status::invalid_argument(
                "checkpoint images must be regular files",
            ));
        }
        use std::os::unix::fs::MetadataExt;
        let metadata = entry.metadata().map_err(|error| internal(error.into()))?;
        let destination = destination.join(entry.file_name());
        let mut source = Checked {
            inner: fs::File::open(entry.path()).map_err(|error| internal(error.into()))?,
            operation,
        };
        let mut output = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&destination)
            .map_err(|error| internal(error.into()))?;
        std::io::copy(&mut source, &mut output).map_err(|error| internal(error.into()))?;
        nix::unistd::chown(
            &destination,
            Some(nix::unistd::Uid::from_raw(metadata.uid())),
            Some(nix::unistd::Gid::from_raw(metadata.gid())),
        )
        .map_err(|error| internal(error.into()))?;
        fs::set_permissions(destination, metadata.permissions())
            .map_err(|error| internal(error.into()))?;
        output.sync_all().map_err(|error| internal(error.into()))?;
    }
    Ok(())
}

fn validate(request: &RestorePodRequest, manifest: &Manifest) -> Result<(), Status> {
    if manifest.version != FORMAT || manifest.architecture != std::env::consts::ARCH {
        return Err(Status::invalid_argument(
            "incompatible checkpoint format or architecture",
        ));
    }
    let mut original = PodSandboxConfig::decode(manifest.sandbox.as_slice()).map_err(|error| {
        Status::invalid_argument(format!("invalid checkpoint sandbox config: {error}"))
    })?;
    let mut config = request
        .config
        .clone()
        .ok_or_else(|| Status::invalid_argument("sandbox config is required"))?;
    if config.annotations.contains_key(TRANSACTION) {
        return Err(Status::invalid_argument("reserved restore annotation"));
    }
    let metadata = config
        .metadata
        .as_ref()
        .ok_or_else(|| Status::invalid_argument("sandbox metadata is required"))?;
    if metadata.name.is_empty() || metadata.uid.is_empty() || metadata.namespace.is_empty() {
        return Err(Status::invalid_argument(
            "sandbox metadata must not be empty",
        ));
    }
    original.metadata = None;
    config.metadata = None;
    original.labels.clear();
    config.labels.clear();
    original.annotations.clear();
    config.annotations.clear();
    original.log_directory.clear();
    config.log_directory.clear();
    for pod in [&mut original, &mut config] {
        if let Some(linux) = &mut pod.linux {
            linux.cgroup_parent.clear();
            linux.resources = None;
            linux.overhead = None;
        }
    }
    if original != config {
        return Err(Status::invalid_argument(
            "restore sandbox configuration is incompatible with checkpoint",
        ));
    }
    if request.container_configs.is_empty() || manifest.containers.is_empty() {
        return Err(Status::invalid_argument(
            "restore container configurations must not be empty",
        ));
    }
    let mut expected = BTreeMap::new();
    let mut ids = BTreeSet::new();
    for entry in &manifest.containers {
        state::validate_id(&entry.id)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        if !ids.insert(&entry.id) {
            return Err(Status::invalid_argument(
                "duplicate checkpoint container ID",
            ));
        }
        let config = ContainerConfig::decode(entry.config.as_slice()).map_err(|error| {
            Status::invalid_argument(format!("invalid checkpoint container config: {error}"))
        })?;
        let name = config
            .metadata
            .as_ref()
            .map(|metadata| metadata.name.as_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| Status::invalid_argument("checkpoint container name is required"))?;
        if expected
            .insert(name.to_owned(), normalise(config))
            .is_some()
        {
            return Err(Status::invalid_argument(
                "duplicate checkpoint container name",
            ));
        }
    }
    for config in &request.container_configs {
        super::checkpoint::validate_namespaces(&original, config)?;
        let name = config
            .metadata
            .as_ref()
            .map(|metadata| metadata.name.as_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| Status::invalid_argument("restore container name is required"))?;
        let original = expected.remove(name).ok_or_else(|| {
            Status::invalid_argument("mismatched or duplicate restore container name")
        })?;
        if config.annotations.contains_key(TRANSACTION) || original != normalise(config.clone()) {
            return Err(Status::invalid_argument(
                "restore process, filesystem, or security configuration differs from checkpoint",
            ));
        }
    }
    if !expected.is_empty() {
        return Err(Status::invalid_argument(
            "restore container names do not match checkpoint",
        ));
    }
    Ok(())
}

fn normalise(mut config: ContainerConfig) -> ContainerConfig {
    config.metadata = None;
    config.labels.clear();
    config.annotations.clear();
    config.log_path.clear();
    if let Some(linux) = &mut config.linux {
        linux.resources = None;
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (RestorePodRequest, Manifest) {
        let sandbox = PodSandboxConfig {
            metadata: Some(PodSandboxMetadata {
                name: "pod".into(),
                namespace: "default".into(),
                uid: "original".into(),
                ..Default::default()
            }),
            linux: Some(LinuxPodSandboxConfig {
                security_context: Some(LinuxSandboxSecurityContext {
                    namespace_options: Some(NamespaceOption {
                        pid: NamespaceMode::Container as i32,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let container = ContainerConfig {
            metadata: Some(ContainerMetadata {
                name: "main".into(),
                ..Default::default()
            }),
            image: Some(ImageSpec {
                image: "busybox".into(),
                ..Default::default()
            }),
            command: vec!["/bin/sleep".into(), "300".into()],
            linux: Some(LinuxContainerConfig::default()),
            ..Default::default()
        };
        (
            RestorePodRequest {
                config: Some(sandbox.clone()),
                container_configs: vec![container.clone()],
                ..Default::default()
            },
            Manifest {
                version: FORMAT,
                architecture: std::env::consts::ARCH.into(),
                sandbox: sandbox.encode_to_vec(),
                containers: vec![super::super::checkpoint::Entry {
                    id: "a".repeat(64),
                    config: container.encode_to_vec(),
                    stdio: vec![],
                    mounts: vec![],
                }],
            },
        )
    }

    #[test]
    fn restore_matches_exact_unique_names_and_rejects_process_overrides() {
        let (request, manifest) = fixture();
        validate(&request, &manifest).unwrap();
        let mut wrong = request.clone();
        wrong.container_configs.clear();
        assert!(validate(&wrong, &manifest).is_err());
        wrong = request.clone();
        wrong
            .container_configs
            .push(wrong.container_configs[0].clone());
        assert!(validate(&wrong, &manifest).is_err());
        wrong = request.clone();
        wrong.container_configs[0].metadata.as_mut().unwrap().name = "other".into();
        assert!(validate(&wrong, &manifest).is_err());
        for field in [
            "image", "command", "args", "workdir", "env", "security", "mount",
        ] {
            wrong = request.clone();
            let config = &mut wrong.container_configs[0];
            match field {
                "image" => config.image.as_mut().unwrap().image = "other".into(),
                "command" => config.command = vec!["other".into()],
                "args" => config.args.push("other".into()),
                "workdir" => config.working_dir = "/other".into(),
                "env" => config.envs.push(KeyValue {
                    key: "OTHER".into(),
                    value: b"value".to_vec(),
                }),
                "security" => {
                    config.linux.as_mut().unwrap().security_context =
                        Some(LinuxContainerSecurityContext {
                            run_as_user: Some(Int64Value { value: 1000 }),
                            ..Default::default()
                        })
                }
                "mount" => config.mounts.push(Mount {
                    host_path: "/tmp".into(),
                    container_path: "/tmp".into(),
                    ..Default::default()
                }),
                _ => unreachable!(),
            }
            assert!(validate(&wrong, &manifest).is_err(), "{field}");
        }
    }

    #[test]
    fn restore_allows_node_local_metadata_logging_and_resources() {
        let (mut request, manifest) = fixture();
        let config = request.config.as_mut().unwrap();
        config.metadata.as_mut().unwrap().uid = "new-uid".into();
        config.log_directory = "/new/logs".into();
        config.labels.insert("restored".into(), "true".into());
        let container = &mut request.container_configs[0];
        container.metadata.as_mut().unwrap().attempt = 2;
        container.log_path = "new.log".into();
        container.linux.as_mut().unwrap().resources = Some(LinuxContainerResources {
            memory_limit_in_bytes: 64 * 1024 * 1024,
            ..Default::default()
        });
        validate(&request, &manifest).unwrap();
    }

    #[test]
    fn corrupt_checkpoint_identity_and_reserved_annotations_are_rejected() {
        let (mut request, mut manifest) = fixture();
        manifest.containers[0].id = "../escape".into();
        assert!(validate(&request, &manifest).is_err());
        manifest.containers[0].id = "a".repeat(64);
        manifest.version += 1;
        assert!(validate(&request, &manifest).is_err());
        manifest.version = FORMAT;
        request
            .config
            .as_mut()
            .unwrap()
            .annotations
            .insert(TRANSACTION.into(), "other".into());
        assert!(validate(&request, &manifest).is_err());
    }
}
