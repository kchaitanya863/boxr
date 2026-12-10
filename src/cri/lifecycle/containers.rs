use super::sandboxes::sandbox_ready;
use super::state::Container as StoredContainer;
use super::*;
use crate::cgroups::{CgroupV2Manager, StrictResourceUpdate};
use crate::cli::RunArgs;
use prost::Message;

impl Lifecycle {
    pub async fn create_container(
        &self,
        request: CreateContainerRequest,
    ) -> Result<CreateContainerResponse, Status> {
        let config = request
            .config
            .ok_or_else(|| Status::invalid_argument("container configuration is required"))?;
        let metadata = config
            .metadata
            .as_ref()
            .filter(|metadata| !metadata.name.is_empty())
            .ok_or_else(|| Status::invalid_argument("container metadata is required"))?;
        let mut state = self.state.lock().await;
        let sandbox = state
            .sandboxes
            .get(&request.pod_sandbox_id)
            .ok_or_else(|| Status::not_found("sandbox not found"))?
            .clone();
        if !sandbox_ready(&sandbox).map_err(internal)? {
            return Err(Status::failed_precondition("sandbox is not ready"));
        }
        for existing in state.containers.values() {
            if existing.sandbox_id == sandbox.id
                && existing.config().map_err(internal)?.metadata.as_ref() == Some(metadata)
            {
                return Err(Status::already_exists("container already exists"));
            }
        }
        let image_spec = config
            .image
            .as_ref()
            .filter(|image| !image.image.is_empty())
            .ok_or_else(|| Status::invalid_argument("container image is required"))?;
        let image = self
            .images
            .list_primary_checked()
            .map_err(internal)?
            .into_iter()
            .rev()
            .find(|image| {
                crate::storage::image_store::query_matches_image(image, &image_spec.image)
            })
            .ok_or_else(|| Status::not_found("container image is not present"))?;
        let sandbox_config = sandbox.config().map_err(internal)?;
        let mut args = RunArgs {
            image: image.id.clone(),
            pull: Some("never".into()),
            detach: true,
            cgroups: Some("disabled".into()),
            name: Some(format!("cri-container-{}", crate::new_container_id())),
            network: format!("container:{}", sandbox.id),
            ipc: Some(format!("container:{}", sandbox.id)),
            uts: Some(format!("container:{}", sandbox.id)),
            systemd: Some("false".into()),
            no_healthcheck: true,
            interactive: config.stdin,
            tty: config.tty,
            image_volume: Some("ignore".into()),
            workdir: (!config.working_dir.is_empty()).then(|| config.working_dir.clone()),
            ..Default::default()
        };
        for value in &config.envs {
            if value.key.is_empty() || value.key.contains(['=', '\0']) || value.value.contains(&0) {
                return Err(Status::invalid_argument("invalid environment variable"));
            }
            let contents = std::str::from_utf8(&value.value).map_err(|_| {
                Status::invalid_argument("non-UTF-8 environment values are unsupported")
            })?;
            args.env.push(format!("{}={contents}", value.key));
        }
        options::namespaces(&mut args, &state, &sandbox.id, &sandbox_config, &config)?;
        let log = log_path(&self.home, &sandbox_config, &config).map_err(internal)?;
        fs::create_dir_all(
            log.parent()
                .ok_or_else(|| Status::invalid_argument("invalid log path"))?,
        )
        .map_err(|error| internal(error.into()))?;
        args.log_driver = vec!["k8s-file".into()];
        args.log_opt = vec![format!("path={}", log.display())];
        for mount in &config.mounts {
            if mount.host_path.contains(':') || mount.container_path.contains(':') {
                return Err(Status::invalid_argument(
                    "mount paths containing ':' are unsupported",
                ));
            }
            if mount.propagation != 0 || mount.recursive_read_only {
                return Err(Status::unimplemented(
                    "requested mount propagation is unsupported",
                ));
            }
            if mount.selinux_relabel {
                let active = fs::read_to_string("/sys/kernel/security/lsm")
                    .map_err(|error| internal(error.into()))?;
                validate_selinux_relabel(&active)?;
            }
            args.volumes.push(format!(
                "{}:{}:{}",
                mount.host_path,
                mount.container_path,
                if mount.readonly { "ro" } else { "rw" }
            ));
        }
        if config.windows.is_some() || !config.cdi_devices.is_empty() {
            return Err(Status::unimplemented(
                "requested container platform or CDI devices are unsupported",
            ));
        }
        if let Some(linux) = &config.linux {
            if let Some(security) = &linux.security_context {
                if security.privileged || security.selinux_options.is_some() {
                    return Err(Status::unimplemented(
                        "requested container security profile is unsupported",
                    ));
                }
                args.read_only = security.readonly_rootfs;
                if let Some(capabilities) = &security.capabilities {
                    args.cap_add = capabilities.add_capabilities.clone();
                    args.cap_drop = capabilities.drop_capabilities.clone();
                }
                if security.no_new_privs {
                    args.security_opt.push("no-new-privileges".into());
                }
            }
        }
        for device in &config.devices {
            args.devices.push(format!(
                "{}:{}:{}",
                device.host_path, device.container_path, device.permissions
            ));
        }
        options::container_args(&config, &mut args)?;
        let execution = image.config.config.as_ref();
        let mut command = if config.command.is_empty() {
            execution
                .and_then(|config| config.entrypoint.clone())
                .unwrap_or_default()
        } else {
            config.command.clone()
        };
        command.extend(if config.args.is_empty() && config.command.is_empty() {
            execution
                .and_then(|config| config.cmd.clone())
                .unwrap_or_default()
        } else {
            config.args.clone()
        });
        if command.is_empty() {
            return Err(Status::invalid_argument("container command is empty"));
        }
        let id = crate::new_container_id();
        let mut next = state.clone();
        next.containers.insert(
            id.clone(),
            StoredContainer {
                id: id.clone(),
                sandbox_id: sandbox.id.clone(),
                config: config.encode_to_vec(),
                image_ref: crate::cri::image_identifier(&image).to_owned(),
                created_at: timestamp().map_err(internal)?,
                creating: true,
                started_at: 0,
                finished_at: 0,
                exit_code: None,
                process: None,
                cgroup: sandbox.cgroup.join(&id),
            },
        );
        self.store.save(&next).map_err(internal)?;
        *state = next;
        let result = async {
            crate::create_only_container_with_home_and_id(args, Some(&self.home), Some(id.clone()))
                .await?;
            let cgroup = cgroups::create_container(&sandbox.cgroup, &id)?;
            apply_resources(
                &cgroup,
                config
                    .linux
                    .as_ref()
                    .and_then(|linux| linux.resources.as_ref()),
            )?;
            self.configure_bundle(&id, &cgroup)?;
            let bundle = self.bundle(&id)?;
            let mut spec: Spec = serde_json::from_slice(&fs::read(bundle.join("config.json"))?)?;
            spec.process.args = command;
            spec.process.terminal = config.tty;
            spec.annotations
                .get_or_insert_with(Default::default)
                .insert("boxr.attach_stdin".into(), config.stdin.to_string());
            spec.annotations
                .get_or_insert_with(Default::default)
                .insert("boxr.cri.stdinOnce".into(), config.stdin_once.to_string());
            if config
                .linux
                .as_ref()
                .and_then(|linux| linux.security_context.as_ref())
                .is_some_and(|security| {
                    !security.masked_paths.is_empty() || !security.readonly_paths.is_empty()
                })
            {
                spec.annotations
                    .get_or_insert_with(Default::default)
                    .insert("boxr.cri.strictSystemPaths".into(), "true".into());
            }
            spec.save_to_bundle(&bundle)?;
            // Members use the sandbox DNS files, without reconfiguring its network namespace.
            for name in ["resolv.conf", "hosts"] {
                let source = self.bundle(&sandbox.id)?.join(name);
                if source.exists() {
                    fs::copy(source, bundle.join(name))?;
                }
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = result {
            return Err(rollback_error(
                error,
                self.remove_container_locked(&mut state, &id),
            ));
        }
        let mut next = state.clone();
        next.containers
            .get_mut(&id)
            .context("container intent is missing")
            .map_err(internal)?
            .creating = false;
        if let Err(error) = self.store.save(&next) {
            return Err(rollback_error(
                error,
                self.remove_container_locked(&mut state, &id),
            ));
        }
        *state = next;
        Ok(CreateContainerResponse { container_id: id })
    }

    pub async fn start_container(
        &self,
        request: StartContainerRequest,
    ) -> Result<StartContainerResponse, Status> {
        let mut state = self.state.lock().await;
        let container = state
            .containers
            .get(&request.container_id)
            .ok_or_else(|| Status::not_found("container not found"))?
            .clone();
        if container.creating || container.started_at != 0 {
            return Err(Status::failed_precondition(
                "container has already been started",
            ));
        }
        let sandbox = state
            .sandboxes
            .get(&container.sandbox_id)
            .ok_or_else(|| Status::not_found("sandbox not found"))?;
        if !sandbox_ready(sandbox).map_err(internal)? {
            return Err(Status::failed_precondition("sandbox is not ready"));
        }
        let started_at = timestamp().map_err(internal)?;
        let mut next = state.clone();
        next.containers
            .get_mut(&container.id)
            .context("container is missing")
            .map_err(internal)?
            .started_at = started_at;
        self.store.save(&next).map_err(internal)?;
        *state = next;
        let process = match self.start(&container.id).await {
            Ok(process) => process,
            Err(error) => return Err(rollback_error(error, cgroups::kill(&container.cgroup))),
        };
        let mut next = state.clone();
        let container = next
            .containers
            .get_mut(&container.id)
            .context("container is missing")
            .map_err(internal)?;
        container.started_at = started_at;
        container.process = process;
        let cgroup = container.cgroup.clone();
        if let Err(error) = self.refresh(container) {
            return Err(rollback_error(error, cgroups::kill(&cgroup)));
        }
        if let Err(error) = self.store.save(&next) {
            return Err(rollback_error(error, cgroups::kill(&cgroup)));
        }
        *state = next;
        Ok(StartContainerResponse {})
    }

    pub async fn stop_container(
        &self,
        request: StopContainerRequest,
    ) -> Result<StopContainerResponse, Status> {
        let mut state = self.state.lock().await;
        self.stop_container_locked(&mut state, &request.container_id, request.timeout)
            .await
            .map_err(internal)?;
        Ok(StopContainerResponse {})
    }

    pub async fn reopen_container_log(
        &self,
        request: ReopenContainerLogRequest,
    ) -> Result<ReopenContainerLogResponse, Status> {
        use crate::runtime::linux::cri_io;
        use tokio::io::AsyncWriteExt;

        let state = self.state.lock().await;
        let container = state
            .containers
            .get(&request.container_id)
            .filter(|container| !container.creating)
            .ok_or_else(|| Status::not_found("container not found"))?;
        if !container
            .process
            .as_ref()
            .map(Process::running)
            .transpose()
            .map_err(internal)?
            .unwrap_or(false)
        {
            return Err(Status::failed_precondition("container is not running"));
        }
        let bundle = self.bundle(&request.container_id).map_err(internal)?;
        let (_directory, path) = cri_io::socket_path(&bundle).map_err(internal)?;
        let operation = async {
            let mut socket = tokio::net::UnixStream::connect(path).await?;
            if socket.peer_cred()?.uid() != unsafe { libc::geteuid() } {
                anyhow::bail!("container I/O broker has an unexpected owner");
            }
            socket.write_u8(cri_io::REOPEN_LOG).await?;
            let (kind, data) = cri_io::read_frame(&mut socket).await?;
            match kind {
                cri_io::STDIN if data.is_empty() => Ok(()),
                255 => anyhow::bail!(
                    "reopening container log: {}",
                    String::from_utf8_lossy(&data)
                ),
                _ => anyhow::bail!("invalid reopen container log response"),
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), operation)
            .await
            .map_err(|_| Status::deadline_exceeded("reopening container log timed out"))?
            .map_err(internal)?;
        Ok(ReopenContainerLogResponse {})
    }

    pub(super) async fn stop_container_locked(
        &self,
        state: &mut State,
        id: &str,
        timeout: i64,
    ) -> Result<()> {
        let Some(container) = state.containers.get(id).cloned() else {
            return Ok(());
        };
        self.stop(id, container.process.as_ref(), timeout).await?;
        cgroups::kill(&container.cgroup)?;
        let mut next = state.clone();
        self.refresh(
            next.containers
                .get_mut(id)
                .context("container disappeared")?,
        )?;
        self.store.save(&next)?;
        *state = next;
        Ok(())
    }

    pub async fn remove_container(
        &self,
        request: RemoveContainerRequest,
    ) -> Result<RemoveContainerResponse, Status> {
        let mut state = self.state.lock().await;
        self.stop_container_locked(&mut state, &request.container_id, 0)
            .await
            .map_err(internal)?;
        self.remove_container_locked(&mut state, &request.container_id)
            .map_err(internal)?;
        Ok(RemoveContainerResponse {})
    }

    pub(super) fn remove_container_locked(&self, state: &mut State, id: &str) -> Result<()> {
        let Some(container) = state.containers.get(id).cloned() else {
            return Ok(());
        };
        cgroups::kill(&container.cgroup)?;
        self.remove_bundle(id)?;
        cgroups::remove(&container.cgroup)?;
        let mut next = state.clone();
        next.containers.remove(id);
        self.store.save(&next)?;
        *state = next;
        Ok(())
    }

    fn refresh(&self, container: &mut StoredContainer) -> Result<()> {
        let exit = self.bundle(&container.id)?.join("boxr-exitcode");
        match fs::read_to_string(&exit) {
            Ok(value) => {
                container.exit_code = Some(
                    value
                        .trim()
                        .parse()
                        .context("invalid container exit code")?,
                );
                container.finished_at =
                    chrono::DateTime::<chrono::Utc>::from(fs::metadata(exit)?.modified()?)
                        .timestamp_nanos_opt()
                        .context("invalid finish timestamp")?;
                container.process = None;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("reading container exit status"),
        }
        Ok(())
    }

    pub async fn container_status(
        &self,
        request: ContainerStatusRequest,
    ) -> Result<ContainerStatusResponse, Status> {
        let mut state = self.state.lock().await;
        let mut next = state.clone();
        let container = next
            .containers
            .get_mut(&request.container_id)
            .ok_or_else(|| Status::not_found("container not found"))?;
        self.refresh(container).map_err(internal)?;
        let config = container.config().map_err(internal)?;
        let sandbox_config = next
            .sandboxes
            .get(&container.sandbox_id)
            .ok_or_else(|| Status::internal("container sandbox is missing"))?
            .config()
            .map_err(internal)?;
        let status = ContainerStatus {
            id: container.id.clone(),
            metadata: config.metadata.clone(),
            state: container_state(container).map_err(internal)?,
            created_at: container.created_at,
            started_at: container.started_at,
            finished_at: container.finished_at,
            exit_code: container.exit_code.unwrap_or(0),
            image: config.image.clone(),
            image_ref: container.image_ref.clone(),
            image_id: container.image_ref.clone(),
            reason: match container.exit_code {
                Some(0) => "Completed",
                Some(_) => "Error",
                None => "",
            }
            .into(),
            labels: config.labels.clone(),
            annotations: config.annotations.clone(),
            mounts: config.mounts.clone(),
            log_path: log_path(&self.home, &sandbox_config, &config)
                .map_err(internal)?
                .to_string_lossy()
                .into_owned(),
            resources: config.linux.as_ref().map(|linux| ContainerResources {
                linux: linux.resources.clone(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut info = std::collections::HashMap::new();
        if request.verbose {
            info.insert(
                "info".into(),
                fs::read_to_string(
                    self.bundle(&container.id)
                        .map_err(internal)?
                        .join("config.json"),
                )
                .map_err(|error| internal(error.into()))?,
            );
        }
        self.store.save(&next).map_err(internal)?;
        *state = next;
        Ok(ContainerStatusResponse {
            status: Some(status),
            info,
        })
    }

    pub async fn list_containers(
        &self,
        request: ListContainersRequest,
    ) -> Result<ListContainersResponse, Status> {
        let mut state = self.state.lock().await;
        let mut next = state.clone();
        let mut containers = Vec::new();
        for container in next.containers.values_mut() {
            self.refresh(container).map_err(internal)?;
            let config = container.config().map_err(internal)?;
            let container_state = container_state(container).map_err(internal)?;
            if request.filter.as_ref().is_some_and(|filter| {
                (!filter.id.is_empty() && filter.id != container.id)
                    || (!filter.pod_sandbox_id.is_empty()
                        && filter.pod_sandbox_id != container.sandbox_id)
                    || filter
                        .state
                        .as_ref()
                        .is_some_and(|state| state.state != container_state)
                    || filter
                        .label_selector
                        .iter()
                        .any(|(key, value)| config.labels.get(key) != Some(value))
            }) {
                continue;
            }
            containers.push(Container {
                id: container.id.clone(),
                pod_sandbox_id: container.sandbox_id.clone(),
                metadata: config.metadata,
                image: config.image,
                image_ref: container.image_ref.clone(),
                image_id: container.image_ref.clone(),
                state: container_state,
                created_at: container.created_at,
                labels: config.labels,
                annotations: config.annotations,
                ..Default::default()
            });
        }
        self.store.save(&next).map_err(internal)?;
        *state = next;
        Ok(ListContainersResponse { containers })
    }
}

fn container_state(container: &StoredContainer) -> Result<i32> {
    Ok(if container.creating {
        ContainerState::ContainerUnknown
    } else if container.exit_code.is_some() {
        ContainerState::ContainerExited
    } else if container.started_at == 0 {
        ContainerState::ContainerCreated
    } else if container
        .process
        .as_ref()
        .map(Process::running)
        .transpose()?
        .unwrap_or(false)
    {
        ContainerState::ContainerRunning
    } else {
        ContainerState::ContainerUnknown
    } as i32)
}

fn log_path(home: &Path, sandbox: &PodSandboxConfig, config: &ContainerConfig) -> Result<PathBuf> {
    let path = Path::new(&config.log_path);
    if path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        bail!("container log path must be relative to the sandbox log directory");
    }
    let directory = if sandbox.log_directory.is_empty() {
        home.join("cri/logs")
    } else {
        PathBuf::from(&sandbox.log_directory)
    };
    if config.log_path.is_empty() {
        let name = config
            .metadata
            .as_ref()
            .context("missing container metadata")?;
        let hash = crate::auth::custom_base64_encode(&name.name).replace('/', "_");
        Ok(directory.join(format!("{hash}-{}.log", name.attempt)))
    } else {
        Ok(directory.join(path))
    }
}

pub(super) fn apply_resources(
    path: &Path,
    resources: Option<&LinuxContainerResources>,
) -> Result<()> {
    let Some(resources) = resources else {
        return Ok(());
    };
    if !resources.cpuset_cpus.is_empty() || !resources.cpuset_mems.is_empty() {
        bail!("requested resource controls are not yet supported");
    }
    let mut memory_oom_group = None;
    let mut memory_swap_max = None;
    for (key, value) in &resources.unified {
        match key.as_str() {
            "memory.oom.group" => {
                memory_oom_group = Some(match value.as_str() {
                    "0" => false,
                    "1" => true,
                    _ => bail!("memory.oom.group must be 0 or 1"),
                });
            }
            "memory.swap.max" => {
                memory_swap_max = Some(if value == "max" {
                    crate::cgroups::SwapLimit::Unlimited
                } else {
                    crate::cgroups::SwapLimit::Bytes(
                        value.parse().context("invalid memory.swap.max")?,
                    )
                });
            }
            _ => bail!("unsupported unified resource control: {key}"),
        }
    }
    CgroupV2Manager::from_path(path.to_path_buf()).apply_v2_limits_strict(&StrictResourceUpdate {
        memory_max_bytes: (resources.memory_limit_in_bytes != 0)
            .then_some(resources.memory_limit_in_bytes),
        memory_and_swap_max_bytes: (resources.memory_swap_limit_in_bytes != 0)
            .then_some(resources.memory_swap_limit_in_bytes),
        memory_swap_max,
        memory_oom_group,
        cpu_quota_us: (resources.cpu_quota != 0).then_some(resources.cpu_quota),
        cpu_shares: if resources.cpu_shares == 0 {
            None
        } else {
            Some(u64::try_from(resources.cpu_shares).context("CPU shares must not be negative")?)
        },
        cpu_period_us: if resources.cpu_period == 0 {
            None
        } else {
            Some(u64::try_from(resources.cpu_period).context("CPU period must not be negative")?)
        },
        hugepage_limits: resources
            .hugepage_limits
            .iter()
            .map(|limit| crate::cgroups::HugePageLimit {
                page_size: limit.page_size.clone(),
                limit: limit.limit,
            })
            .collect(),
    })
}

fn validate_selinux_relabel(active: &str) -> Result<(), Status> {
    if active.trim().is_empty() {
        return Err(Status::failed_precondition(
            "active security modules are unknown",
        ));
    }
    if active.split(',').any(|module| module.trim() == "selinux") {
        return Err(Status::unimplemented("SELinux relabeling is unsupported"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_cri_hugetlb_limits_and_rejects_missing_controls() {
        let dir = tempfile::tempdir().unwrap();
        let control = dir.path().join("hugetlb.2MB.max");
        fs::write(&control, "max").unwrap();
        let mut resources = LinuxContainerResources {
            hugepage_limits: vec![HugepageLimit {
                page_size: "2MB".into(),
                limit: 0,
            }],
            ..Default::default()
        };
        apply_resources(dir.path(), Some(&resources)).unwrap();
        assert_eq!(fs::read_to_string(&control).unwrap(), "0");
        resources.hugepage_limits[0].page_size = "1GB".into();
        assert!(apply_resources(dir.path(), Some(&resources)).is_err());
    }

    #[test]
    fn applies_kubelet_unified_memory_controls_without_accepting_arbitrary_keys() {
        let dir = tempfile::tempdir().unwrap();
        let swap = dir.path().join("memory.swap.max");
        let group = dir.path().join("memory.oom.group");
        fs::write(&swap, "max").unwrap();
        fs::write(&group, "0").unwrap();
        let mut resources = LinuxContainerResources {
            unified: [
                ("memory.swap.max".into(), "0".into()),
                ("memory.oom.group".into(), "1".into()),
            ]
            .into(),
            ..Default::default()
        };
        apply_resources(dir.path(), Some(&resources)).unwrap();
        assert_eq!(fs::read_to_string(&swap).unwrap(), "0");
        assert_eq!(fs::read_to_string(&group).unwrap(), "1");
        resources.unified.insert("cgroup.kill".into(), "1".into());
        assert!(apply_resources(dir.path(), Some(&resources)).is_err());
        resources.unified.remove("cgroup.kill");
        resources.memory_swap_limit_in_bytes = -1;
        assert!(apply_resources(dir.path(), Some(&resources)).is_err());
    }

    #[test]
    fn relabel_is_only_a_noop_when_selinux_is_inactive() {
        assert!(validate_selinux_relabel("lockdown,capability,apparmor\n").is_ok());
        assert_eq!(
            validate_selinux_relabel("capability,selinux,apparmor")
                .unwrap_err()
                .code(),
            tonic::Code::Unimplemented
        );
        assert_eq!(
            validate_selinux_relabel("\n").unwrap_err().code(),
            tonic::Code::FailedPrecondition
        );
    }
}
