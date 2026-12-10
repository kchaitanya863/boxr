use super::state::Container as StoredContainer;
use super::*;

impl Lifecycle {
    pub async fn container_status(
        &self,
        request: ContainerStatusRequest,
    ) -> Result<ContainerStatusResponse, Status> {
        let mut state = self.state.lock().await;
        let mut next = state.clone();
        {
            let container = next
                .containers
                .get_mut(&request.container_id)
                .ok_or_else(|| Status::not_found("container not found"))?;
            self.refresh(container).map_err(internal)?;
        }
        let container = &next.containers[&request.container_id];
        let status = container_status_snapshot(&self.home, &next, container).map_err(internal)?;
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
        self.stopped_event(&mut state, &request.container_id);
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
        let ids = state.containers.keys().cloned().collect::<Vec<_>>();
        for id in ids {
            self.stopped_event(&mut state, &id);
        }
        Ok(ListContainersResponse { containers })
    }
}

pub(super) fn container_status_snapshot(
    home: &Path,
    state: &State,
    container: &StoredContainer,
) -> Result<ContainerStatus> {
    let config = container.config()?;
    let sandbox_config = state
        .sandboxes
        .get(&container.sandbox_id)
        .context("container sandbox is missing")?
        .config()?;
    Ok(ContainerStatus {
        id: container.id.clone(),
        metadata: config.metadata.clone(),
        state: container_state(container)?,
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
        log_path: log_path(home, &sandbox_config, &config)?
            .to_string_lossy()
            .into_owned(),
        resources: config.linux.as_ref().map(|linux| ContainerResources {
            linux: linux.resources.clone(),
            ..Default::default()
        }),
        ..Default::default()
    })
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

pub(super) fn log_path(
    home: &Path,
    sandbox: &PodSandboxConfig,
    config: &ContainerConfig,
) -> Result<PathBuf> {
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
