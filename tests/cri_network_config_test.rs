#![cfg(target_os = "linux")]

use anyhow::{Result, ensure};
use boxr::cri::v1::{
    ContainerConfig, ContainerMetadata, CreateContainerRequest, ExecSyncRequest, ImageSpec,
    NetworkConfig, PodSandboxConfig, PodSandboxMetadata, PodSandboxStatusRequest,
    RemoveContainerRequest, RemovePodSandboxRequest, RunPodSandboxRequest, RuntimeConfig,
    StartContainerRequest, StopContainerRequest, StopPodSandboxRequest, UpdateRuntimeConfigRequest,
    runtime_service_client::RuntimeServiceClient,
};
use hyper_util::rt::TokioIo;
use tokio::net::UnixStream;
use tonic::{Code, transport::Endpoint};
use tower::service_fn;

fn update(cidr: &str) -> UpdateRuntimeConfigRequest {
    UpdateRuntimeConfigRequest {
        runtime_config: Some(RuntimeConfig {
            network_config: Some(NetworkConfig {
                pod_cidr: cidr.into(),
            }),
        }),
    }
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture with an alternate-subnet bridge"]
async fn configured_cidr_controls_real_pod_allocation() -> Result<()> {
    let socket = std::env::var("BOXR_CRI_TEST_SOCKET")?;
    let run = std::env::var("BOXR_CRI_TEST_DIR")?;
    let phase = std::env::var("BOXR_CRI_TEST_PHASE").unwrap_or_default();
    ensure!(
        phase.is_empty() || phase == "prepare" || phase == "verify",
        "invalid restart test phase"
    );
    let channel = Endpoint::from_static("http://[::]:50051")
        .connect_with_connector(service_fn(move |_| {
            let socket = socket.clone();
            async move { UnixStream::connect(socket).await.map(TokioIo::new) }
        }))
        .await?;
    let mut client = RuntimeServiceClient::new(channel);
    assert_eq!(
        client
            .update_runtime_config(update("fd00::/64"))
            .await
            .unwrap_err()
            .code(),
        Code::Unimplemented
    );
    if phase != "verify" {
        client.update_runtime_config(update("10.99.0.0/16")).await?;
    }
    let pod = PodSandboxConfig {
        metadata: Some(PodSandboxMetadata {
            name: "cidr-test".into(),
            namespace: "default".into(),
            uid: "cidr-test".into(),
            ..Default::default()
        }),
        log_directory: format!("{run}/logs"),
        ..Default::default()
    };
    let id = client
        .run_pod_sandbox(RunPodSandboxRequest {
            config: Some(pod.clone()),
            ..Default::default()
        })
        .await?
        .into_inner()
        .pod_sandbox_id;
    let status = client
        .pod_sandbox_status(PodSandboxStatusRequest {
            pod_sandbox_id: id.clone(),
            verbose: false,
        })
        .await?
        .into_inner()
        .status
        .ok_or_else(|| anyhow::anyhow!("missing pod status"))?;
    let ip = status
        .network
        .ok_or_else(|| anyhow::anyhow!("missing pod network status"))?
        .ip;
    ensure!(ip.starts_with("10.99."), "unexpected pod IP {ip}");
    ensure!(
        tokio::process::Command::new("ping")
            .args(["-c", "1", "-W", "3", &ip])
            .status()
            .await?
            .success(),
        "host cannot reach pod at {ip}"
    );
    let container = client
        .create_container(CreateContainerRequest {
            pod_sandbox_id: id.clone(),
            sandbox_config: Some(pod),
            config: Some(ContainerConfig {
                metadata: Some(ContainerMetadata {
                    name: "network-check".into(),
                    ..Default::default()
                }),
                image: Some(ImageSpec {
                    image: "docker.io/library/busybox:1.37.0".into(),
                    ..Default::default()
                }),
                command: ["/bin/sleep", "60"].map(str::to_owned).into(),
                ..Default::default()
            }),
        })
        .await?
        .into_inner()
        .container_id;
    client
        .start_container(StartContainerRequest {
            container_id: container.clone(),
        })
        .await?;
    let octets = ip.parse::<std::net::Ipv4Addr>()?.octets();
    for (command, expected) in [
        (
            "ip -4 addr show dev eth0",
            format!("inet {ip}/16 brd 10.99.255.255"),
        ),
        (
            "ip link show dev eth0",
            format!(
                "02:00:{:02x}:{:02x}:{:02x}:{:02x}",
                octets[0], octets[1], octets[2], octets[3]
            ),
        ),
        ("ip route", "default via 10.99.0.1".into()),
        ("ip link show dev lo", "<LOOPBACK,UP".into()),
    ] {
        let output = client
            .exec_sync(ExecSyncRequest {
                container_id: container.clone(),
                cmd: ["/bin/sh", "-c", command].map(str::to_owned).into(),
                timeout: 10,
            })
            .await?
            .into_inner();
        ensure!(
            output.exit_code == 0 && String::from_utf8_lossy(&output.stdout).contains(&expected),
            "{command} failed or missing {expected}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    client
        .stop_container(StopContainerRequest {
            container_id: container.clone(),
            timeout: 0,
        })
        .await?;
    client
        .remove_container(RemoveContainerRequest {
            container_id: container,
        })
        .await?;
    assert_eq!(
        client
            .update_runtime_config(update("10.100.0.0/16"))
            .await
            .unwrap_err()
            .code(),
        Code::FailedPrecondition
    );
    client
        .stop_pod_sandbox(StopPodSandboxRequest {
            pod_sandbox_id: id.clone(),
        })
        .await?;
    client
        .remove_pod_sandbox(RemovePodSandboxRequest { pod_sandbox_id: id })
        .await?;
    if phase != "prepare" {
        client.update_runtime_config(update("10.88.0.0/16")).await?;
    }
    Ok(())
}
