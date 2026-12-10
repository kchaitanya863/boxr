use super::state::Container as StoredContainer;
use super::*;
use crate::stats::{CgroupV2Stats, read_cgroup_v2_stats};

impl Lifecycle {
    pub async fn container_stats(
        &self,
        request: ContainerStatsRequest,
    ) -> Result<ContainerStatsResponse, Status> {
        let state = self.state.lock().await;
        let container = state
            .containers
            .get(&request.container_id)
            .ok_or_else(|| Status::not_found("container not found"))?;
        Ok(ContainerStatsResponse {
            stats: Some(self.measure_container(container).map_err(internal)?),
        })
    }

    pub async fn list_container_stats(
        &self,
        request: ListContainerStatsRequest,
    ) -> Result<ListContainerStatsResponse, Status> {
        let state = self.state.lock().await;
        let mut stats = Vec::new();
        for container in state.containers.values() {
            if container.creating
                || !container
                    .process
                    .as_ref()
                    .map(Process::running)
                    .transpose()
                    .map_err(internal)?
                    .unwrap_or(false)
            {
                continue;
            }
            let config = container.config().map_err(internal)?;
            if request.filter.as_ref().is_some_and(|filter| {
                (!filter.id.is_empty() && filter.id != container.id)
                    || (!filter.pod_sandbox_id.is_empty()
                        && filter.pod_sandbox_id != container.sandbox_id)
                    || filter
                        .label_selector
                        .iter()
                        .any(|(key, value)| config.labels.get(key) != Some(value))
            }) {
                continue;
            }
            stats.push(self.measure_container(container).map_err(internal)?);
        }
        Ok(ListContainerStatsResponse { stats })
    }

    pub(super) fn measure_container(&self, container: &StoredContainer) -> Result<ContainerStats> {
        if container.creating {
            bail!("container creation is incomplete");
        }
        let counters = read_cgroup_v2_stats(&container.cgroup)?;
        let config = container.config()?;
        let writable_layer =
            super::super::image_fs::path_usage(&self.writable_layer(&container.id)?)?;
        let timestamp = timestamp()?;
        let (cpu, memory) = cgroup_usage(&counters, timestamp);
        Ok(ContainerStats {
            attributes: Some(ContainerAttributes {
                id: container.id.clone(),
                metadata: config.metadata,
                labels: config.labels,
                annotations: config.annotations,
            }),
            cpu: Some(cpu),
            memory: Some(memory),
            writable_layer: Some(writable_layer),
            ..Default::default()
        })
    }

    pub(super) fn writable_layer(&self, id: &str) -> Result<PathBuf> {
        let bundle = self.bundle(id)?;
        let spec: Spec = serde_json::from_slice(&fs::read(bundle.join("config.json"))?)?;
        let layer = spec
            .annotations
            .as_ref()
            .and_then(|annotations| annotations.get("boxr.cri.writableLayer"))
            .context("missing writable layer storage metadata")?;
        if !matches!(layer.as_str(), "upper" | "rootfs") {
            bail!("invalid writable layer storage metadata");
        }
        Ok(bundle.join(layer))
    }
}

pub(super) fn cgroup_usage(counters: &CgroupV2Stats, timestamp: i64) -> (CpuUsage, MemoryUsage) {
    (
        CpuUsage {
            timestamp,
            usage_core_nano_seconds: Some(UInt64Value {
                value: counters.cpu_usage_nanos,
            }),
            ..Default::default()
        },
        MemoryUsage {
            timestamp,
            working_set_bytes: Some(UInt64Value {
                value: counters.memory_working_set_bytes,
            }),
            available_bytes: counters.memory_limit_bytes.map(|limit| UInt64Value {
                value: limit.saturating_sub(counters.memory_working_set_bytes),
            }),
            usage_bytes: Some(UInt64Value {
                value: counters.memory_usage_bytes,
            }),
            rss_bytes: Some(UInt64Value {
                value: counters.memory_rss_bytes,
            }),
            page_faults: Some(UInt64Value {
                value: counters.minor_page_faults,
            }),
            major_page_faults: Some(UInt64Value {
                value: counters.major_page_faults,
            }),
            ..Default::default()
        },
    )
}
