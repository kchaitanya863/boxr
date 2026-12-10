#![cfg(target_os = "linux")]

use anyhow::{Context, Result, ensure};
use boxr::cri::v1::{
    ContainerConfig, ContainerEventResponse, ContainerEventType, ContainerMetadata, ContainerState,
    CreateContainerRequest, GetEventsRequest, ImageSpec, PodSandboxConfig, PodSandboxMetadata,
    RemoveContainerRequest, RemovePodSandboxRequest, RunPodSandboxRequest, StartContainerRequest,
    StopContainerRequest, StopPodSandboxRequest, runtime_service_client::RuntimeServiceClient,
};
use hyper_util::rt::TokioIo;
use std::time::Duration;
use tokio::net::UnixStream;
use tonic::{Streaming, transport::Endpoint};
use tower::service_fn;

async fn event(
    stream: &mut Streaming<ContainerEventResponse>,
    id: &str,
    kind: ContainerEventType,
) -> Result<ContainerEventResponse> {
    let response = tokio::time::timeout(Duration::from_secs(10), stream.message())
        .await??
        .context("event stream closed")?;
    ensure!(response.container_id == id, "unexpected container ID");
    ensure!(
        response.container_event_type == kind as i32,
        "unexpected event type"
    );
    ensure!(
        response.pod_sandbox_status.is_some(),
        "missing sandbox snapshot"
    );
    ensure!(response.created_at > 0, "missing event timestamp");
    Ok(response)
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture with cached Busybox"]
async fn event_stream_reports_lifecycle_and_spontaneous_exit() -> Result<()> {
    let socket = std::env::var("BOXR_CRI_TEST_SOCKET")?;
    let run = std::env::var("BOXR_CRI_TEST_DIR")?;
    let channel = Endpoint::from_static("http://[::]:50051")
        .connect_with_connector(service_fn(move |_| {
            let socket = socket.clone();
            async move { UnixStream::connect(socket).await.map(TokioIo::new) }
        }))
        .await?;
    let mut client = RuntimeServiceClient::new(channel);
    let mut first = client
        .get_container_events(GetEventsRequest {})
        .await?
        .into_inner();
    let mut second = client
        .get_container_events(GetEventsRequest {})
        .await?
        .into_inner();
    let pod = PodSandboxConfig {
        metadata: Some(PodSandboxMetadata {
            name: "events".into(),
            namespace: "default".into(),
            uid: "events-test".into(),
            ..Default::default()
        }),
        log_directory: format!("{run}/logs"),
        ..Default::default()
    };
    let pod_id = client
        .run_pod_sandbox(RunPodSandboxRequest {
            config: Some(pod.clone()),
            ..Default::default()
        })
        .await?
        .into_inner()
        .pod_sandbox_id;
    for (name, command, explicit) in [
        (
            "spontaneous",
            vec!["/bin/sh", "-c", "sleep 1; exit 7"],
            false,
        ),
        ("explicit", vec!["/bin/sleep", "60"], true),
    ] {
        let config = ContainerConfig {
            metadata: Some(ContainerMetadata {
                name: name.into(),
                ..Default::default()
            }),
            image: Some(ImageSpec {
                image: "docker.io/library/busybox:1.37.0".into(),
                ..Default::default()
            }),
            command: command.into_iter().map(str::to_owned).collect(),
            ..Default::default()
        };
        let id = client
            .create_container(CreateContainerRequest {
                pod_sandbox_id: pod_id.clone(),
                config: Some(config),
                sandbox_config: Some(pod.clone()),
            })
            .await?
            .into_inner()
            .container_id;
        let created = event(&mut first, &id, ContainerEventType::ContainerCreatedEvent).await?;
        event(&mut second, &id, ContainerEventType::ContainerCreatedEvent).await?;
        ensure!(created.containers_statuses[0].state == ContainerState::ContainerCreated as i32);
        client
            .start_container(StartContainerRequest {
                container_id: id.clone(),
            })
            .await?;
        let started = event(&mut first, &id, ContainerEventType::ContainerStartedEvent).await?;
        event(&mut second, &id, ContainerEventType::ContainerStartedEvent).await?;
        ensure!(started.containers_statuses[0].state == ContainerState::ContainerRunning as i32);
        if explicit {
            client
                .stop_container(StopContainerRequest {
                    container_id: id.clone(),
                    timeout: 0,
                })
                .await?;
        }
        let stopped = event(&mut first, &id, ContainerEventType::ContainerStoppedEvent).await?;
        event(&mut second, &id, ContainerEventType::ContainerStoppedEvent).await?;
        ensure!(stopped.containers_statuses[0].state == ContainerState::ContainerExited as i32);
        if !explicit {
            ensure!(stopped.containers_statuses[0].exit_code == 7);
        }
        client
            .remove_container(RemoveContainerRequest {
                container_id: id.clone(),
            })
            .await?;
        let deleted = event(&mut first, &id, ContainerEventType::ContainerDeletedEvent).await?;
        event(&mut second, &id, ContainerEventType::ContainerDeletedEvent).await?;
        ensure!(deleted.containers_statuses.is_empty());
    }
    client
        .stop_pod_sandbox(StopPodSandboxRequest {
            pod_sandbox_id: pod_id.clone(),
        })
        .await?;
    client
        .remove_pod_sandbox(RemovePodSandboxRequest {
            pod_sandbox_id: pod_id,
        })
        .await?;
    Ok(())
}
