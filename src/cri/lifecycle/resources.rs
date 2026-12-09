use super::*;
use prost::Message;
use std::os::fd::AsRawFd;

impl Lifecycle {
    pub async fn runtime_config(
        &self,
        _: RuntimeConfigRequest,
    ) -> Result<RuntimeConfigResponse, Status> {
        Ok(RuntimeConfigResponse {
            linux: Some(LinuxRuntimeConfiguration {
                cgroup_driver: CgroupDriver::Cgroupfs as i32,
            }),
        })
    }

    pub async fn update_container_resources(
        &self,
        request: UpdateContainerResourcesRequest,
    ) -> Result<UpdateContainerResourcesResponse, Status> {
        if request.windows.is_some() || !request.annotations.is_empty() {
            return Err(Status::unimplemented(
                "Windows and experimental resource updates are unsupported",
            ));
        }
        let resources = request
            .linux
            .ok_or_else(|| Status::invalid_argument("Linux resources are required"))?;
        let mut validation = crate::cli::RunArgs::default();
        options::container_args(
            &ContainerConfig {
                linux: Some(LinuxContainerConfig {
                    resources: Some(resources.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            &mut validation,
        )?;
        let mut state = self.state.lock().await;
        let mut next = state.clone();
        let container = next
            .containers
            .get_mut(&request.container_id)
            .ok_or_else(|| Status::not_found("container not found"))?;
        if container.creating {
            return Err(Status::failed_precondition(
                "container creation is incomplete",
            ));
        }
        let mut config = container.config().map_err(internal)?;
        let current = config
            .linux
            .get_or_insert_with(Default::default)
            .resources
            .get_or_insert_with(Default::default);
        let bundle = self.bundle(&container.id).map_err(internal)?;
        let mut spec: Spec = serde_json::from_slice(
            &fs::read(bundle.join("config.json")).map_err(|error| internal(error.into()))?,
        )
        .map_err(|error| internal(error.into()))?;
        super::containers::apply_resources(&container.cgroup, Some(&resources))
            .map_err(internal)?;
        if resources.oom_score_adj != 0 {
            let score = resources.oom_score_adj.to_string();
            if let Some(process) = &container.process {
                let directory = fs::File::open(format!("/proc/{}", process.pid))
                    .map_err(|error| internal(error.into()))?;
                if !process.running().map_err(internal)? {
                    return Err(Status::failed_precondition(
                        "container process is no longer running",
                    ));
                }
                let path = format!("/proc/self/fd/{}/oom_score_adj", directory.as_raw_fd());
                let actual = fs::read_to_string(&path).map_err(|error| internal(error.into()))?;
                if actual.trim() != score {
                    fs::write(&path, &score).map_err(|error| internal(error.into()))?;
                }
            }
            spec.process.oom_score_adj = Some(
                validation
                    .oom_score_adj
                    .context("validated OOM score is missing")
                    .map_err(internal)?,
            );
            let file =
                tempfile::NamedTempFile::new_in(&bundle).map_err(|error| internal(error.into()))?;
            serde_json::to_writer(file.as_file(), &spec).map_err(|error| internal(error.into()))?;
            file.as_file()
                .sync_all()
                .map_err(|error| internal(error.into()))?;
            file.persist(bundle.join("config.json"))
                .map_err(|error| internal(error.error.into()))?;
            current.oom_score_adj = resources.oom_score_adj;
        }
        merge_resources(current, &resources);
        container.config = config.encode_to_vec();
        self.store.save(&next).map_err(internal)?;
        *state = next;
        Ok(UpdateContainerResourcesResponse {})
    }
}

fn merge_resources(current: &mut LinuxContainerResources, update: &LinuxContainerResources) {
    if update.memory_limit_in_bytes != 0 {
        current.memory_limit_in_bytes = update.memory_limit_in_bytes;
    }
    if update.memory_swap_limit_in_bytes != 0 {
        current.memory_swap_limit_in_bytes = update.memory_swap_limit_in_bytes;
    }
    if update.cpu_quota != 0 {
        current.cpu_quota = update.cpu_quota;
    }
    if update.cpu_period != 0 {
        current.cpu_period = update.cpu_period;
    }
    if update.cpu_shares != 0 {
        current.cpu_shares = update.cpu_shares;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_updates_preserve_unspecified_limits_and_allow_unlimited() {
        let mut current = LinuxContainerResources {
            memory_limit_in_bytes: 4096,
            cpu_quota: 50000,
            cpu_period: 100000,
            cpu_shares: 1024,
            ..Default::default()
        };
        merge_resources(
            &mut current,
            &LinuxContainerResources {
                memory_limit_in_bytes: -1,
                cpu_period: 200000,
                ..Default::default()
            },
        );
        assert_eq!(current.memory_limit_in_bytes, -1);
        assert_eq!(current.cpu_quota, 50000);
        assert_eq!(current.cpu_period, 200000);
        assert_eq!(current.cpu_shares, 1024);
    }
}
