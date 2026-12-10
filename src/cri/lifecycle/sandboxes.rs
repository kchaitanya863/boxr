use super::state::Sandbox;
use super::*;
use crate::cli::RunArgs;
use crate::oci::reference::ImageReference;
use prost::Message;

const PAUSE_IMAGE: &str = "registry.k8s.io/pause:3.10";

impl Lifecycle {
    pub async fn run_pod_sandbox(
        &self,
        request: RunPodSandboxRequest,
    ) -> Result<RunPodSandboxResponse, Status> {
        let config = request
            .config
            .ok_or_else(|| Status::invalid_argument("sandbox configuration is required"))?;
        let metadata = config
            .metadata
            .as_ref()
            .ok_or_else(|| Status::invalid_argument("sandbox metadata is required"))?;
        if metadata.name.is_empty() || metadata.uid.is_empty() || metadata.namespace.is_empty() {
            return Err(Status::invalid_argument(
                "sandbox metadata must not be empty",
            ));
        }
        if !request.runtime_handler.is_empty() || config.windows.is_some() {
            return Err(Status::invalid_argument(
                "unsupported runtime handler or platform",
            ));
        }
        let mut state = self.state.lock().await;
        for sandbox in state.sandboxes.values() {
            if sandbox.config().map_err(internal)?.metadata == config.metadata {
                return Err(Status::already_exists("sandbox already exists"));
            }
        }
        let root = cgroups::initialise(state.cgroup_root.as_deref()).map_err(|error| {
            Status::failed_precondition(format!("initialising delegated CRI cgroups: {error:#}"))
        })?;
        let reference = ImageReference::parse(PAUSE_IMAGE).map_err(internal)?;
        let image = match self
            .images
            .list_primary_checked()
            .map_err(internal)?
            .into_iter()
            .find(|image| crate::storage::image_store::query_matches_image(image, PAUSE_IMAGE))
        {
            Some(image) => image,
            None => crate::cri::pull::pull(&self.images, &reference, None, None, None)
                .await
                .map_err(internal)?,
        };
        let security = config
            .linux
            .as_ref()
            .and_then(|linux| linux.security_context.as_ref());
        let options = security.and_then(|security| security.namespace_options.as_ref());
        let host_network =
            options.is_some_and(|options| options.network == NamespaceMode::Node as i32);
        if options.is_some_and(|options| {
            options.network != NamespaceMode::Node as i32
                && options.network != NamespaceMode::Pod as i32
        }) {
            return Err(Status::invalid_argument(
                "invalid sandbox network namespace mode",
            ));
        }
        let network_name = if host_network {
            "host".to_string()
        } else if let Some(network) = &state.pod_network {
            let networks = crate::network::NetworkStore::primary_with_home_checked(&self.home)
                .map_err(internal)?
                .list_primary_checked()
                .map_err(internal)?;
            let selected = networks
                .iter()
                .find(|candidate| candidate.name == network.name)
                .ok_or_else(|| Status::failed_precondition("configured CRI network is missing"))?;
            if selected.subnet != network.subnet
                || selected.gateway != network.gateway
                || selected.driver != "bridge"
                || selected.effective_subnets()
                    != vec![(network.subnet.clone(), network.gateway.clone())]
                || selected.labels.get("io.boxr.cri").map(String::as_str) != Some("true")
            {
                return Err(Status::failed_precondition(
                    "configured CRI network does not match the pod CIDR",
                ));
            }
            network.name.clone()
        } else {
            "podman".to_string()
        };
        let host_tap_prefix = if host_network {
            None
        } else {
            match std::env::var("BOXR_CRI_HOST_TAP_PREFIX") {
                Ok(prefix) if unsafe { libc::geteuid() } != 0 => Some(prefix),
                Ok(_) => {
                    return Err(Status::failed_precondition(
                        "CRI bridge requires rootless Boxr",
                    ));
                }
                Err(std::env::VarError::NotPresent) => None,
                Err(std::env::VarError::NotUnicode(_)) => {
                    return Err(Status::failed_precondition(
                        "CRI bridge TAP prefix is not UTF-8",
                    ));
                }
            }
        };
        let mut args = RunArgs {
            image: image.id,
            pull: Some("never".into()),
            detach: true,
            name: Some(format!("cri-sandbox-{}", crate::new_container_id())),
            network: network_name,
            cgroups: Some("disabled".into()),
            systemd: Some("false".into()),
            no_healthcheck: true,
            hostname: (!config.hostname.is_empty()).then(|| config.hostname.clone()),
            log_driver: vec!["none".into()],
            ..Default::default()
        };
        options::sandbox_args(&config, &mut args)?;
        if let Some(options) = options {
            if options.ipc == NamespaceMode::Node as i32 {
                args.ipc = Some("host".into());
            }
            if options.pid == NamespaceMode::Node as i32 {
                args.pid = Some("host".into());
            }
        }
        if let Some(dns) = &config.dns_config {
            args.dns = dns.servers.clone();
            args.dns_search = dns.searches.clone();
            args.dns_option = dns.options.clone();
        }
        if let Some(linux) = &config.linux {
            args.sysctl = linux
                .sysctls
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect();
        }
        let id = crate::new_container_id();
        let parent = config
            .linux
            .as_ref()
            .map(|linux| linux.cgroup_parent.as_str())
            .unwrap_or("");
        let pod = cgroups::pod_path(&root, &id, parent).map_err(internal)?;
        let mut next = state.clone();
        next.cgroup_roots.insert(root.clone());
        next.cgroup_root = Some(root.clone());
        next.sandboxes.insert(
            id.clone(),
            Sandbox {
                id: id.clone(),
                config: config.encode_to_vec(),
                created_at: timestamp().map_err(internal)?,
                stopped: false,
                process: None,
                cgroup: pod.clone(),
                ip: String::new(),
            },
        );
        self.store.save(&next).map_err(internal)?;
        *state = next;
        let result = async {
            crate::create_only_container_with_home_and_id(args, Some(&self.home), Some(id.clone()))
                .await?;
            let pod = cgroups::create_pod(&root, &id, parent)?;
            let leaf = cgroups::create_container(&pod, &id)?;
            if let Some(linux) = &config.linux {
                super::containers::apply_resources(&pod, linux.resources.as_ref())?;
                super::containers::apply_resources(&leaf, linux.overhead.as_ref())?;
            }
            self.configure_bundle(&id, &leaf)?;
            if let Some(prefix) = host_tap_prefix {
                let bundle = self.bundle(&id)?;
                let mut spec: Spec =
                    serde_json::from_slice(&fs::read(bundle.join("config.json"))?)?;
                spec.annotations
                    .get_or_insert_with(Default::default)
                    .insert("boxr.cri.hostTapPrefix".into(), prefix);
                spec.save_to_bundle(&bundle)?;
            }
            let process = self
                .start(&id)
                .await
                .context("starting sandbox")?
                .context("sandbox process exited during startup")?;
            let ip = if host_network {
                String::new()
            } else {
                let ip = fs::read_to_string(self.bundle(&id)?.join("primary_ip.txt"))
                    .context("reading allocated sandbox IP")?;
                ip.trim()
                    .parse::<std::net::IpAddr>()
                    .context("invalid allocated sandbox IP")?;
                ip.trim().to_owned()
            };
            Ok::<_, anyhow::Error>(Sandbox {
                id: id.clone(),
                config: config.encode_to_vec(),
                created_at: timestamp()?,
                stopped: false,
                process: Some(process),
                cgroup: pod,
                ip,
            })
        }
        .await;
        let sandbox = match result {
            Ok(sandbox) => sandbox,
            Err(error) => {
                return Err(rollback_error(
                    error,
                    self.rollback_sandbox(&mut state, &id),
                ));
            }
        };
        let mut next = state.clone();
        next.cgroup_root = Some(root);
        next.sandboxes.insert(id.clone(), sandbox);
        if let Err(error) = self.store.save(&next) {
            return Err(rollback_error(
                error,
                self.rollback_sandbox(&mut state, &id),
            ));
        }
        *state = next;
        Ok(RunPodSandboxResponse { pod_sandbox_id: id })
    }

    fn rollback_sandbox(&self, state: &mut State, id: &str) -> Result<()> {
        let sandbox = state
            .sandboxes
            .get(id)
            .context("sandbox intent is missing")?;
        cgroups::kill(&sandbox.cgroup)?;
        self.remove_bundle(id)?;
        cgroups::remove(&sandbox.cgroup.join(id))?;
        cgroups::remove(&sandbox.cgroup)?;
        let mut next = state.clone();
        next.sandboxes.remove(id);
        self.store.save(&next)?;
        *state = next;
        Ok(())
    }

    pub async fn stop_pod_sandbox(
        &self,
        request: StopPodSandboxRequest,
    ) -> Result<StopPodSandboxResponse, Status> {
        let mut state = self.state.lock().await;
        self.stop_sandbox_locked(&mut state, &request.pod_sandbox_id)
            .await
            .map_err(internal)?;
        Ok(StopPodSandboxResponse {})
    }

    async fn stop_sandbox_locked(&self, state: &mut State, id: &str) -> Result<()> {
        let Some(sandbox) = state.sandboxes.get(id).cloned() else {
            return Ok(());
        };
        let containers = state
            .containers
            .values()
            .filter(|container| container.sandbox_id == id)
            .map(|container| container.id.clone())
            .collect::<Vec<_>>();
        for container in containers {
            self.stop_container_locked(state, &container, 10).await?;
        }
        self.stop(id, sandbox.process.as_ref(), 10).await?;
        cgroups::kill(&sandbox.cgroup)?;
        exec::cleanup_parent(&sandbox.cgroup.join(id))?;
        crate::network::NetworkStore::primary_with_home_checked(&self.home)?
            .disconnect_primary_checked(id)?;
        let mut next = state.clone();
        let sandbox = next.sandboxes.get_mut(id).context("sandbox disappeared")?;
        sandbox.stopped = true;
        self.store.save(&next)?;
        *state = next;
        Ok(())
    }

    pub async fn remove_pod_sandbox(
        &self,
        request: RemovePodSandboxRequest,
    ) -> Result<RemovePodSandboxResponse, Status> {
        let mut state = self.state.lock().await;
        let id = &request.pod_sandbox_id;
        self.stop_sandbox_locked(&mut state, id)
            .await
            .map_err(internal)?;
        let Some(sandbox) = state.sandboxes.get(id).cloned() else {
            return Ok(RemovePodSandboxResponse {});
        };
        let containers = state
            .containers
            .values()
            .filter(|container| &container.sandbox_id == id)
            .map(|container| container.id.clone())
            .collect::<Vec<_>>();
        for container in containers {
            self.remove_container_locked(&mut state, &container)
                .map_err(internal)?;
        }
        self.remove_bundle(id).map_err(internal)?;
        cgroups::remove(&sandbox.cgroup.join(id)).map_err(internal)?;
        cgroups::remove(&sandbox.cgroup).map_err(internal)?;
        let mut next = state.clone();
        next.sandboxes.remove(id);
        self.store.save(&next).map_err(internal)?;
        *state = next;
        Ok(RemovePodSandboxResponse {})
    }

    pub async fn pod_sandbox_status(
        &self,
        request: PodSandboxStatusRequest,
    ) -> Result<PodSandboxStatusResponse, Status> {
        let state = self.state.lock().await;
        let sandbox = state
            .sandboxes
            .get(&request.pod_sandbox_id)
            .ok_or_else(|| Status::not_found("sandbox not found"))?;
        Ok(PodSandboxStatusResponse {
            status: Some(sandbox_status(sandbox).map_err(internal)?),
            ..Default::default()
        })
    }

    pub async fn list_pod_sandbox(
        &self,
        request: ListPodSandboxRequest,
    ) -> Result<ListPodSandboxResponse, Status> {
        let state = self.state.lock().await;
        let mut items = Vec::new();
        for sandbox in state.sandboxes.values() {
            let config = sandbox.config().map_err(internal)?;
            let ready = sandbox_ready(sandbox).map_err(internal)?;
            let sandbox_state = if ready {
                PodSandboxState::SandboxReady
            } else {
                PodSandboxState::SandboxNotready
            } as i32;
            if request.filter.as_ref().is_some_and(|filter| {
                (!filter.id.is_empty() && filter.id != sandbox.id)
                    || filter
                        .state
                        .as_ref()
                        .is_some_and(|state| state.state != sandbox_state)
                    || filter
                        .label_selector
                        .iter()
                        .any(|(key, value)| config.labels.get(key) != Some(value))
            }) {
                continue;
            }
            items.push(PodSandbox {
                id: sandbox.id.clone(),
                metadata: config.metadata,
                state: sandbox_state,
                created_at: sandbox.created_at,
                labels: config.labels,
                annotations: config.annotations,
                ..Default::default()
            });
        }
        Ok(ListPodSandboxResponse { items })
    }
}

pub(super) fn sandbox_ready(sandbox: &Sandbox) -> Result<bool> {
    match &sandbox.process {
        Some(process) if !sandbox.stopped => process.running(),
        _ => Ok(false),
    }
}

pub(super) fn sandbox_status(sandbox: &Sandbox) -> Result<PodSandboxStatus> {
    let config = sandbox.config()?;
    let ready = sandbox_ready(sandbox)?;
    let options = config
        .linux
        .as_ref()
        .and_then(|linux| linux.security_context.as_ref())
        .and_then(|security| security.namespace_options.clone());
    Ok(PodSandboxStatus {
        id: sandbox.id.clone(),
        metadata: config.metadata,
        state: if ready {
            PodSandboxState::SandboxReady
        } else {
            PodSandboxState::SandboxNotready
        } as i32,
        created_at: sandbox.created_at,
        network: Some(PodSandboxNetworkStatus {
            ip: if ready {
                sandbox.ip.clone()
            } else {
                String::new()
            },
            ..Default::default()
        }),
        linux: Some(LinuxPodSandboxStatus {
            namespaces: Some(Namespace { options }),
        }),
        labels: config.labels,
        annotations: config.annotations,
        ..Default::default()
    })
}
