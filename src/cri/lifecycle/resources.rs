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

    pub async fn update_pod_sandbox_resources(
        &self,
        request: UpdatePodSandboxResourcesRequest,
    ) -> Result<UpdatePodSandboxResourcesResponse, Status> {
        for resources in [request.resources.as_ref(), request.overhead.as_ref()]
            .into_iter()
            .flatten()
        {
            if resources.oom_score_adj != 0 {
                return Err(Status::unimplemented(
                    "pod resource updates do not support OOM score adjustment",
                ));
            }
        }
        let mut state = self.state.lock().await;
        let mut next = state.clone();
        let sandbox = next
            .sandboxes
            .get_mut(&request.pod_sandbox_id)
            .ok_or_else(|| Status::not_found("sandbox not found"))?;
        let mut config = sandbox.config().map_err(internal)?;
        let linux = config.linux.get_or_insert_with(Default::default);
        if let Some(resources) = &request.resources {
            super::containers::apply_resources(&sandbox.cgroup, Some(resources))
                .map_err(internal)?;
            merge_resources(
                linux.resources.get_or_insert_with(Default::default),
                resources,
            );
        }
        if let Some(overhead) = &request.overhead {
            super::containers::apply_resources(&sandbox.cgroup.join(&sandbox.id), Some(overhead))
                .map_err(internal)?;
            merge_resources(
                linux.overhead.get_or_insert_with(Default::default),
                overhead,
            );
        }
        sandbox.config = config.encode_to_vec();
        self.store.save(&next).map_err(internal)?;
        *state = next;
        Ok(UpdatePodSandboxResourcesResponse {})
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
    for (key, value) in &update.unified {
        current.unified.insert(key.clone(), value.clone());
    }
    for limit in &update.hugepage_limits {
        if let Some(current) = current
            .hugepage_limits
            .iter_mut()
            .find(|current| current.page_size == limit.page_size)
        {
            *current = limit.clone();
        } else {
            current.hugepage_limits.push(limit.clone());
        }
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

    #[tokio::test]
    async fn pod_resource_updates_write_cgroups_and_persist_merged_config() {
        let home = tempfile::tempdir().unwrap();
        let images = Arc::new(ImageStore::with_home(home.path().to_path_buf()));
        let lifecycle = Lifecycle::open(images).unwrap();
        let id = "a".repeat(64);
        let pod = home.path().join("pod");
        let overhead = pod.join(&id);
        fs::create_dir_all(&overhead).unwrap();
        for path in [&pod, &overhead] {
            fs::write(path.join("memory.max"), "max").unwrap();
            fs::write(path.join("cpu.max"), "max 100000").unwrap();
            fs::write(path.join("memory.oom.group"), "0").unwrap();
            fs::write(path.join("hugetlb.2MB.max"), "max").unwrap();
        }
        let config = PodSandboxConfig {
            linux: Some(LinuxPodSandboxConfig {
                resources: Some(LinuxContainerResources {
                    cpu_period: 100_000,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        lifecycle.state.lock().await.sandboxes.insert(
            id.clone(),
            state::Sandbox {
                id: id.clone(),
                config: config.encode_to_vec(),
                created_at: 1,
                stopped: true,
                process: None,
                cgroup: pod.clone(),
                ip: String::new(),
            },
        );
        lifecycle
            .update_pod_sandbox_resources(UpdatePodSandboxResourcesRequest {
                pod_sandbox_id: id.clone(),
                resources: Some(LinuxContainerResources {
                    memory_limit_in_bytes: 4096,
                    cpu_quota: 50_000,
                    unified: std::collections::HashMap::from([(
                        "memory.oom.group".into(),
                        "1".into(),
                    )]),
                    hugepage_limits: vec![HugepageLimit {
                        page_size: "2MB".into(),
                        limit: 2_097_152,
                    }],
                    ..Default::default()
                }),
                overhead: Some(LinuxContainerResources {
                    memory_limit_in_bytes: 2048,
                    ..Default::default()
                }),
            })
            .await
            .unwrap();
        assert_eq!(fs::read_to_string(pod.join("memory.max")).unwrap(), "4096");
        assert_eq!(
            fs::read_to_string(pod.join("cpu.max")).unwrap(),
            "50000 100000"
        );
        assert_eq!(
            fs::read_to_string(pod.join("memory.oom.group")).unwrap(),
            "1"
        );
        assert_eq!(
            fs::read_to_string(pod.join("hugetlb.2MB.max")).unwrap(),
            "2097152"
        );
        assert_eq!(
            fs::read_to_string(overhead.join("memory.max")).unwrap(),
            "2048"
        );
        let persisted = lifecycle.state.lock().await.sandboxes[&id]
            .config()
            .unwrap()
            .linux
            .unwrap();
        let resources = persisted.resources.unwrap();
        assert_eq!(resources.cpu_period, 100_000);
        assert_eq!(resources.unified["memory.oom.group"], "1");
        assert_eq!(resources.hugepage_limits[0].limit, 2_097_152);
        assert_eq!(persisted.overhead.unwrap().memory_limit_in_bytes, 2048);
        let persisted_state: State =
            serde_json::from_slice(&fs::read(home.path().join("cri/state.json")).unwrap()).unwrap();
        assert_eq!(
            persisted_state.sandboxes[&id]
                .config()
                .unwrap()
                .linux
                .unwrap()
                .resources
                .unwrap()
                .memory_limit_in_bytes,
            4096
        );
        let error = lifecycle
            .update_pod_sandbox_resources(UpdatePodSandboxResourcesRequest {
                pod_sandbox_id: id,
                resources: Some(LinuxContainerResources {
                    oom_score_adj: 1,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unimplemented);
        assert_eq!(fs::read_to_string(pod.join("memory.max")).unwrap(), "4096");
    }
}
