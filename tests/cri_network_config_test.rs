#![cfg(target_os = "linux")]

use anyhow::{Result, ensure};
use boxr::cri::v1::{
    NetworkConfig, PodSandboxConfig, PodSandboxMetadata, PodSandboxStatusRequest,
    RemovePodSandboxRequest, RunPodSandboxRequest, RuntimeConfig, StopPodSandboxRequest,
    UpdateRuntimeConfigRequest, runtime_service_client::RuntimeServiceClient,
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
            config: Some(pod),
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
