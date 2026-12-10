use super::state::Sandbox;
use super::*;
use crate::stats::read_cgroup_v2_stats;

impl Lifecycle {
    pub async fn pod_sandbox_stats(
        &self,
        request: PodSandboxStatsRequest,
    ) -> Result<PodSandboxStatsResponse, Status> {
        let state = self.state.lock().await;
        let sandbox = state
            .sandboxes
            .get(&request.pod_sandbox_id)
            .ok_or_else(|| Status::not_found("sandbox not found"))?;
        Ok(PodSandboxStatsResponse {
            stats: Some(self.measure_sandbox(sandbox, &state).map_err(internal)?),
        })
    }

    pub async fn list_pod_sandbox_stats(
        &self,
        request: ListPodSandboxStatsRequest,
    ) -> Result<ListPodSandboxStatsResponse, Status> {
        let state = self.state.lock().await;
        let mut stats = Vec::new();
        for sandbox in state.sandboxes.values() {
            let config = sandbox.config().map_err(internal)?;
            if request.filter.as_ref().is_some_and(|filter| {
                (!filter.id.is_empty() && filter.id != sandbox.id)
                    || filter
                        .label_selector
                        .iter()
                        .any(|(key, value)| config.labels.get(key) != Some(value))
            }) {
                continue;
            }
            stats.push(self.measure_sandbox(sandbox, &state).map_err(internal)?);
        }
        Ok(ListPodSandboxStatsResponse { stats })
    }

    fn measure_sandbox(&self, sandbox: &Sandbox, state: &State) -> Result<PodSandboxStats> {
        let config = sandbox.config()?;
        let counters = read_cgroup_v2_stats(&sandbox.cgroup)?;
        let timestamp = timestamp()?;
        let (cpu, memory) = super::stats::cgroup_usage(&counters, timestamp);
        let network = match sandbox.process.as_ref() {
            Some(process) if !sandbox.stopped && !sandbox.ip.is_empty() && process.running()? => {
                Some(network_usage(
                    &fs::read_to_string(format!("/proc/{}/net/dev", process.pid))?,
                    timestamp,
                )?)
            }
            _ => None,
        };
        let mut containers = Vec::new();
        for container in state
            .containers
            .values()
            .filter(|container| !container.creating && container.sandbox_id == sandbox.id)
        {
            if container
                .process
                .as_ref()
                .map(Process::running)
                .transpose()?
                .unwrap_or(false)
            {
                containers.push(self.measure_container(container)?);
            }
        }
        Ok(PodSandboxStats {
            attributes: Some(PodSandboxAttributes {
                id: sandbox.id.clone(),
                metadata: config.metadata,
                labels: config.labels,
                annotations: config.annotations,
            }),
            linux: Some(LinuxPodSandboxStats {
                cpu: Some(cpu),
                memory: Some(memory),
                network,
                containers,
                ..Default::default()
            }),
            ..Default::default()
        })
    }
}

fn network_usage(contents: &str, timestamp: i64) -> Result<NetworkUsage> {
    let mut default_interface = None;
    let mut interfaces = Vec::new();
    for (name, values) in network_counters(contents)? {
        let usage = NetworkInterfaceUsage {
            name: name.into(),
            rx_bytes: Some(UInt64Value { value: values[0] }),
            rx_errors: Some(UInt64Value { value: values[2] }),
            tx_bytes: Some(UInt64Value { value: values[8] }),
            tx_errors: Some(UInt64Value { value: values[10] }),
        };
        if name == "eth0" {
            default_interface = Some(usage);
        } else {
            interfaces.push(usage);
        }
    }
    Ok(NetworkUsage {
        timestamp,
        default_interface,
        interfaces,
    })
}

pub(super) fn network_counters(contents: &str) -> Result<Vec<(&str, [u64; 16])>> {
    let mut interfaces = Vec::new();
    for row in contents.lines().skip(2) {
        let (name, values) = row.split_once(':').context("invalid network counter row")?;
        let values = values
            .split_whitespace()
            .map(str::parse::<u64>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let values: [u64; 16] = values
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid network counter count"))?;
        let name = name.trim();
        if name.is_empty() {
            bail!("invalid network interface name");
        }
        interfaces.push((name, values));
    }
    Ok(interfaces)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cri::v1::runtime_service_server::RuntimeService;
    use prost::Message;
    use tokio_stream::StreamExt;

    #[test]
    fn parses_network_counters_and_rejects_bad_rows() {
        let sample = "header\nheader\n eth0: 10 2 3 4 5 6 7 8 20 9 11 12 13 14 15 16\n lo: 1 2 0 0 0 0 0 0 1 2 0 0 0 0 0 0\n";
        let result = network_usage(sample, 123).unwrap();
        let eth0 = result.default_interface.unwrap();
        assert_eq!(eth0.rx_bytes.unwrap().value, 10);
        assert_eq!(eth0.tx_bytes.unwrap().value, 20);
        assert_eq!(eth0.rx_errors.unwrap().value, 3);
        assert_eq!(eth0.tx_errors.unwrap().value, 11);
        assert_eq!(result.interfaces[0].name, "lo");
        assert!(network_usage("header\nheader\neth0: 1 2\n", 1).is_err());
    }

    #[tokio::test]
    async fn pod_stats_use_real_counters_and_filter_list_and_stream() {
        let home = tempfile::tempdir().unwrap();
        let images = Arc::new(ImageStore::with_home(home.path().to_path_buf()));
        let lifecycle = Arc::new(Lifecycle::open(images.clone()).unwrap());
        for (id_char, label) in [('a', "first"), ('b', "second")] {
            let id = id_char.to_string().repeat(64);
            let cgroup = home.path().join(format!("pod-{id_char}"));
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
            let config = PodSandboxConfig {
                labels: std::collections::HashMap::from([("app".into(), label.into())]),
                ..Default::default()
            };
            lifecycle.state.lock().await.sandboxes.insert(
                id.clone(),
                Sandbox {
                    id,
                    config: config.encode_to_vec(),
                    created_at: 1,
                    stopped: true,
                    process: None,
                    cgroup,
                    ip: String::new(),
                },
            );
        }
        let service = super::super::super::Cri { images, lifecycle };
        let response = service
            .pod_sandbox_stats(tonic::Request::new(PodSandboxStatsRequest {
                pod_sandbox_id: "a".repeat(64),
            }))
            .await
            .unwrap()
            .into_inner()
            .stats
            .unwrap();
        let linux = response.linux.unwrap();
        assert_eq!(
            linux.cpu.unwrap().usage_core_nano_seconds.unwrap().value,
            150_000
        );
        assert_eq!(linux.memory.unwrap().working_set_bytes.unwrap().value, 3096);
        assert!(linux.network.is_none());
        assert_eq!(
            service
                .pod_sandbox_stats(tonic::Request::new(PodSandboxStatsRequest {
                    pod_sandbox_id: "missing".into()
                }))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::NotFound
        );
        let filter = PodSandboxStatsFilter {
            label_selector: std::collections::HashMap::from([("app".into(), "second".into())]),
            ..Default::default()
        };
        let listed = service
            .list_pod_sandbox_stats(tonic::Request::new(ListPodSandboxStatsRequest {
                filter: Some(filter.clone()),
            }))
            .await
            .unwrap()
            .into_inner()
            .stats;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].attributes.as_ref().unwrap().id, "b".repeat(64));
        let mut stream = service
            .stream_pod_sandbox_stats(tonic::Request::new(StreamPodSandboxStatsRequest {
                filter: Some(filter),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            stream.next().await.unwrap().unwrap().pod_sandbox_stats[0]
                .attributes
                .as_ref()
                .unwrap()
                .id,
            "b".repeat(64)
        );
        assert!(stream.next().await.is_none());
        fs::remove_file(home.path().join("pod-a/cpu.stat")).unwrap();
        assert_eq!(
            service
                .list_pod_sandbox_stats(tonic::Request::new(ListPodSandboxStatsRequest::default()))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Internal
        );
    }
}
