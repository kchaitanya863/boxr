use super::*;
use crate::network::NetworkStore;
use std::net::Ipv4Addr;

const DEFAULT_CIDR: &str = "10.88.0.0/16";

fn pod_subnet(value: &str) -> Result<(String, String, u8), Status> {
    let (address, prefix) = value
        .split_once('/')
        .ok_or_else(|| Status::invalid_argument("pod CIDR must include a prefix"))?;
    if address.contains(':') {
        return Err(Status::unimplemented("IPv6 pod CIDRs are unsupported"));
    }
    let ip: Ipv4Addr = address
        .parse()
        .map_err(|_| Status::invalid_argument("invalid pod IPv4 address"))?;
    let prefix: u8 = prefix
        .parse()
        .map_err(|_| Status::invalid_argument("invalid pod CIDR prefix"))?;
    if prefix > 30 {
        return Err(Status::invalid_argument(
            "pod CIDR must contain usable addresses",
        ));
    }
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    let base = u32::from(ip) & mask;
    Ok((
        format!("{}/{prefix}", Ipv4Addr::from(base)),
        Ipv4Addr::from(base + 1).to_string(),
        prefix,
    ))
}

impl Lifecycle {
    pub async fn update_runtime_config(
        &self,
        request: UpdateRuntimeConfigRequest,
    ) -> Result<UpdateRuntimeConfigResponse, Status> {
        let config = request
            .runtime_config
            .ok_or_else(|| Status::invalid_argument("runtime configuration is required"))?;
        let Some(network) = config.network_config else {
            return Ok(UpdateRuntimeConfigResponse {});
        };
        if network.pod_cidr.is_empty() {
            return Ok(UpdateRuntimeConfigResponse {});
        }
        let (subnet, gateway, prefix) = pod_subnet(&network.pod_cidr)?;
        if prefix < 16 && std::env::var_os("BOXR_CRI_HOST_TAP_PREFIX").is_some() {
            return Err(Status::unimplemented(
                "CRI host bridge requires a pod CIDR prefix of at least /16",
            ));
        }
        let mut state = self.state.lock().await;
        let current = state
            .pod_network
            .as_ref()
            .map(|network| network.subnet.as_str())
            .unwrap_or(DEFAULT_CIDR);
        if subnet != current
            && state
                .sandboxes
                .values()
                .any(|sandbox| !sandbox.stopped && !sandbox.ip.is_empty())
        {
            return Err(Status::failed_precondition(
                "stop existing networked sandboxes before changing the pod CIDR",
            ));
        }
        let checked = NetworkStore::primary_with_home_checked(&self.home).map_err(internal)?;
        let selection = if subnet == DEFAULT_CIDR {
            let networks = checked.list_primary_checked().map_err(internal)?;
            if let Some(selected) = networks.iter().find(|network| network.name == "podman") {
                if selected.subnet != subnet
                    || selected.gateway != gateway
                    || selected.effective_subnets() != vec![(subnet.clone(), gateway.clone())]
                {
                    return Err(Status::failed_precondition(
                        "default CRI network does not match the pod CIDR",
                    ));
                }
            }
            None
        } else {
            let name = checked
                .prepare_cri_network(&subnet, &gateway)
                .map_err(internal)?;
            Some(state::PodNetwork {
                subnet,
                gateway,
                name,
            })
        };
        let mut next = state.clone();
        next.pod_network = selection;
        self.store.save(&next).map_err(internal)?;
        *state = next;
        Ok(UpdateRuntimeConfigResponse {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    fn request(cidr: &str) -> UpdateRuntimeConfigRequest {
        UpdateRuntimeConfigRequest {
            runtime_config: Some(RuntimeConfig {
                network_config: Some(NetworkConfig {
                    pod_cidr: cidr.into(),
                }),
            }),
        }
    }

    #[tokio::test]
    async fn runtime_cidr_updates_are_real_persistent_and_checked() {
        let home = tempfile::tempdir().unwrap();
        let lifecycle =
            Lifecycle::open(Arc::new(ImageStore::with_home(home.path().to_path_buf()))).unwrap();
        lifecycle
            .update_runtime_config(request("10.99.0.42/16"))
            .await
            .unwrap();
        let state = lifecycle.state.lock().await;
        let network = state.pod_network.as_ref().unwrap();
        assert_eq!(network.subnet, "10.99.0.0/16");
        assert_eq!(network.gateway, "10.99.0.1");
        let name = network.name.clone();
        drop(state);
        assert!(
            NetworkStore::primary_with_home_checked(home.path())
                .unwrap()
                .list_primary_checked()
                .unwrap()
                .iter()
                .any(|network| network.name == name && network.subnet == "10.99.0.0/16")
        );
        drop(lifecycle);
        let reopened =
            Lifecycle::open(Arc::new(ImageStore::with_home(home.path().to_path_buf()))).unwrap();
        assert_eq!(
            reopened
                .state
                .lock()
                .await
                .pod_network
                .as_ref()
                .unwrap()
                .name,
            name
        );
        assert_eq!(
            reopened
                .update_runtime_config(request("bad"))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
        assert_eq!(
            reopened
                .update_runtime_config(request("fd00::/64"))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::Unimplemented
        );
        reopened.update_runtime_config(request("")).await.unwrap();
        {
            let mut state = reopened.state.lock().await;
            let id = "a".repeat(64);
            state.sandboxes.insert(
                id.clone(),
                state::Sandbox {
                    id,
                    config: PodSandboxConfig::default().encode_to_vec(),
                    created_at: 1,
                    stopped: false,
                    process: None,
                    cgroup: PathBuf::from("/sys/fs/cgroup/boxr-cidr-test"),
                    ip: "10.99.0.2".into(),
                },
            );
        }
        assert_eq!(
            reopened
                .update_runtime_config(request("10.100.0.0/16"))
                .await
                .unwrap_err()
                .code(),
            tonic::Code::FailedPrecondition
        );
        reopened.state.lock().await.sandboxes.clear();
        fs::write(home.path().join("networks.json"), b"broken").unwrap();
        assert!(
            reopened
                .update_runtime_config(request("10.100.0.0/16"))
                .await
                .is_err()
        );
        assert_eq!(
            fs::read(home.path().join("networks.json")).unwrap(),
            b"broken"
        );
    }
}
