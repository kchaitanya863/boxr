#![cfg(target_os = "linux")]

use anyhow::{Context, Result, ensure};
use boxr::cri::v1::*;
use boxr::cri::v1::{
    image_service_client::ImageServiceClient, runtime_service_client::RuntimeServiceClient,
};
use hyper_util::rt::TokioIo;
use std::path::Path;
use std::time::Duration;
use tokio::net::UnixStream;
use tonic::{
    Code, Request,
    transport::{Channel, Endpoint},
};
use tower::service_fn;

#[path = "fixtures/cri_checkpoint.rs"]
mod checkpoint_fixture;
use checkpoint_fixture::{cancel_restore, identity, restart_fixture};

async fn channel(socket: String) -> Result<Channel> {
    Ok(Endpoint::from_static("http://[::]:50051")
        .connect_with_connector(service_fn(move |_| {
            let socket = socket.clone();
            async move { UnixStream::connect(socket).await.map(TokioIo::new) }
        }))
        .await?)
}

fn deadline<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    request.set_timeout(Duration::from_secs(60));
    request
}

#[tokio::test]
async fn grpc_checkpoint_requests_validate_deadlines_options_and_handler() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir()?;
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
    let socket = directory.path().join("cri.sock");
    let server_socket = socket.clone();
    let store = boxr::storage::ImageStore::with_home(directory.path().join("store"));
    let server =
        tokio::spawn(async move { boxr::cri::serve_with_image_store(&server_socket, store).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !socket.exists() {
            assert!(!server.is_finished(), "CRI server exited before binding");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    let mut client = RuntimeServiceClient::new(channel(socket.to_string_lossy().into()).await?);
    assert_eq!(
        client
            .checkpoint_pod(CheckpointPodRequest::default())
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    assert_eq!(
        client
            .restore_pod(RestorePodRequest::default())
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    assert_eq!(
        client
            .checkpoint_container(CheckpointContainerRequest {
                timeout: -1,
                ..Default::default()
            })
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    assert_eq!(
        client
            .checkpoint_pod(deadline(CheckpointPodRequest {
                options: [("unknown".into(), "true".into())].into(),
                ..Default::default()
            }))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    assert_eq!(
        client
            .restore_pod(deadline(RestorePodRequest {
                runtime_handler: "unknown".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    assert_eq!(
        client
            .restore_pod(deadline(RestorePodRequest {
                options: [("unknown".into(), "true".into())].into(),
                ..Default::default()
            }))
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    server.abort();
    Ok(())
}

async fn counter(client: &mut RuntimeServiceClient<Channel>, id: &str) -> Result<u64> {
    let status = client
        .container_status(ContainerStatusRequest {
            container_id: id.into(),
            verbose: false,
        })
        .await?
        .into_inner()
        .status
        .context("missing counter container status")?;
    ensure!(status.state == ContainerState::ContainerRunning as i32);
    read_counter(id)
}

fn init_pid(id: &str) -> Result<i32> {
    let home = std::env::var("BOXR_CRI_TEST_HOME")?;
    Ok(std::fs::read_to_string(
        Path::new(&home)
            .join("containers")
            .join(id)
            .join("container.pid"),
    )?
    .trim()
    .parse()?)
}

fn read_counter(id: &str) -> Result<u64> {
    let pid = init_pid(id)?;
    Ok(
        std::fs::read_to_string(format!("/proc/{pid}/root/counter"))?
            .trim()
            .parse()?,
    )
}

async fn failed_captures_resume_all(
    client: &RuntimeServiceClient<Channel>,
    pod: &str,
    ids: &[String],
    run: &str,
) -> Result<()> {
    let control = std::path::PathBuf::from(std::env::var("BOXR_CRI_TEST_CONTROL")?);
    for mode in ["deadline", "cancel", "error"] {
        let output = Path::new(run).join(format!("{mode}-checkpoint"));
        std::fs::create_dir(&output)?;
        let marker = control.join("dump-entered");
        if marker.try_exists()? {
            std::fs::remove_file(&marker)?;
        }
        let fault = control.join(if mode == "error" { "fail" } else { "delay" });
        std::fs::write(&fault, b"1")?;
        let result = async {
            let mut connection = client.clone();
            let mut request = deadline(CheckpointPodRequest {
                pod_sandbox_id: pod.into(),
                container_ids: ids.to_vec(),
                output_path: output.to_string_lossy().into(),
                ..Default::default()
            });
            if mode == "deadline" {
                request.set_timeout(Duration::from_secs(5));
            }
            let mut task = tokio::spawn(async move { connection.checkpoint_pod(request).await });
            if mode != "error" {
                tokio::time::timeout(Duration::from_secs(10), async {
                    while !marker.exists() {
                        ensure!(
                            !task.is_finished(),
                            "capture ended before entering the delayed real dump"
                        );
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Ok::<_, anyhow::Error>(())
                })
                .await??;
                let frozen = ids
                    .iter()
                    .map(|id| read_counter(id))
                    .collect::<Result<Vec<_>>>()?;
                tokio::time::sleep(Duration::from_millis(150)).await;
                for (id, value) in ids.iter().zip(frozen) {
                    ensure!(
                        read_counter(id)? == value,
                        "pod was not consistently stopped"
                    );
                    ensure!(
                        std::fs::read_to_string(format!("/proc/{}/status", init_pid(id)?))?
                            .lines()
                            .any(|line| line.starts_with("State:") && line.contains('T')),
                        "application init was not stopped at the delayed dump"
                    );
                }
            }
            if mode == "cancel" {
                task.abort();
                ensure!(task.await.unwrap_err().is_cancelled());
            } else {
                let error = (&mut task).await??.into_inner();
                anyhow::bail!("fault unexpectedly captured a checkpoint: {error:?}");
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        std::fs::remove_file(&fault)?;
        if mode != "cancel" {
            let error = result.unwrap_err();
            let status = error
                .downcast_ref::<tonic::Status>()
                .context("fault was not a gRPC error")?;
            if mode == "error" {
                ensure!(
                    status.code() == Code::FailedPrecondition
                        && status.message().contains("fixture failure"),
                    "unexpected dump failure: {status}"
                );
            } else {
                ensure!(
                    matches!(status.code(), Code::Cancelled | Code::DeadlineExceeded),
                    "{status}"
                );
            }
        } else {
            result?;
        }
        let before = ids
            .iter()
            .map(|id| read_counter(id))
            .collect::<Result<Vec<_>>>()?;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if ids
                    .iter()
                    .zip(&before)
                    .all(|(id, value)| read_counter(id).is_ok_and(|current| current > *value))
                    && std::fs::read_dir(&output).is_ok_and(|mut entries| entries.next().is_none())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("cancelled or failed checkpoint left tasks stopped or partial output")?;
        ensure!(output.is_dir(), "caller-owned output directory was removed");
    }
    Ok(())
}

fn digest_tree(path: &Path) -> Result<Vec<(std::path::PathBuf, Vec<u8>)>> {
    let mut result = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            for (relative, bytes) in digest_tree(&entry.path())? {
                result.push((
                    std::path::PathBuf::from(entry.file_name()).join(relative),
                    bytes,
                ));
            }
        } else {
            use sha2::Digest;
            result.push((
                entry.file_name().into(),
                sha2::Sha256::digest(std::fs::read(entry.path())?).to_vec(),
            ));
        }
    }
    result.sort();
    Ok(result)
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture with functional optional CRIU"]
async fn live_multi_container_checkpoint_restores_memory_only_after_start() -> Result<()> {
    let socket = std::env::var("BOXR_CRI_TEST_SOCKET")?;
    let run = std::env::var("BOXR_CRI_TEST_DIR")?;
    let channel = channel(socket).await?;
    let mut images = ImageServiceClient::new(channel.clone());
    images
        .pull_image(PullImageRequest {
            image: Some(ImageSpec {
                image: "docker.io/library/busybox:1.37.0".into(),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await?;
    let mut client = RuntimeServiceClient::new(channel);
    let config = PodSandboxConfig {
        metadata: Some(PodSandboxMetadata {
            name: "checkpoint".into(),
            namespace: "default".into(),
            uid: format!("checkpoint-{}", std::process::id()),
            ..Default::default()
        }),
        linux: Some(LinuxPodSandboxConfig {
            security_context: Some(LinuxSandboxSecurityContext {
                namespace_options: Some(NamespaceOption {
                    network: NamespaceMode::Node as i32,
                    ipc: NamespaceMode::Pod as i32,
                    pid: NamespaceMode::Container as i32,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        log_directory: format!("{run}/original-logs"),
        ..Default::default()
    };
    let pod = client
        .run_pod_sandbox(RunPodSandboxRequest {
            config: Some(config.clone()),
            ..Default::default()
        })
        .await?
        .into_inner()
        .pod_sandbox_id;
    let mut configs = Vec::new();
    let mut ids = Vec::new();
    for name in ["first", "second"] {
        let container = ContainerConfig {
            metadata: Some(ContainerMetadata { name: name.into(), ..Default::default() }),
            image: Some(ImageSpec { image: "docker.io/library/busybox:1.37.0".into(), ..Default::default() }),
            command: vec!["/bin/sh".into(), "-c".into(),
                "n=1000000; while :; do n=$((n+1)); echo \"$n\" > /counter.next; mv /counter.next /counter; echo \"$n\"; echo \"stderr:$n\" >&2; sleep 0.02; done".into()],
            log_path: format!("{name}.log"),
            linux: Some(LinuxContainerConfig::default()), ..Default::default()
        };
        let id = client
            .create_container(CreateContainerRequest {
                pod_sandbox_id: pod.clone(),
                config: Some(container.clone()),
                sandbox_config: Some(config.clone()),
            })
            .await?
            .into_inner()
            .container_id;
        client
            .start_container(StartContainerRequest {
                container_id: id.clone(),
            })
            .await?;
        configs.push(container);
        ids.push(id);
    }
    let result = async {
        tokio::time::sleep(Duration::from_secs(2)).await;
        failed_captures_resume_all(&client, &pod, &ids, &run).await?;
        let identities = ids
            .iter()
            .map(|id| identity(id))
            .collect::<Result<Vec<_>>>()?;
        let container_env = ids
            .iter()
            .map(|id| {
                let pid = init_pid(id)?;
                Ok(std::fs::read(format!(
                    "/proc/{pid}/root/run/.containerenv"
                ))?)
            })
            .collect::<Result<Vec<_>>>()?;
        let before = vec![
            counter(&mut client, &ids[0]).await?,
            counter(&mut client, &ids[1]).await?,
        ];
        let output = Path::new(&run).join("pod-checkpoint");
        std::fs::create_dir(&output)?;
        client
            .checkpoint_pod(deadline(CheckpointPodRequest {
                pod_sandbox_id: pod.clone(),
                container_ids: ids.clone(),
                output_path: output.to_string_lossy().into(),
                ..Default::default()
            }))
            .await?;
        let checkpoint_digest = digest_tree(&output)?;
        let archive = Path::new(&run).join("container-checkpoint.tar");
        client
            .checkpoint_container(deadline(CheckpointContainerRequest {
                container_id: ids[0].clone(),
                location: archive.to_string_lossy().into(),
                timeout: 60,
            }))
            .await?;
        let bytes = std::fs::read(&archive)?;
        ensure!(
            tar::Archive::new(bytes.as_slice())
                .entries()?
                .any(|entry| entry.is_ok_and(|entry| entry
                    .path()
                    .is_ok_and(|path| path.ends_with("inventory.img")))),
            "archive lacks CRIU process images"
        );
        ensure!(
            client
                .checkpoint_container(deadline(CheckpointContainerRequest {
                    container_id: ids[0].clone(),
                    location: archive.to_string_lossy().into(),
                    timeout: 60,
                }))
                .await
                .unwrap_err()
                .code()
                == Code::AlreadyExists
        );
        ensure!(
            std::fs::read(&archive)? == bytes,
            "existing checkpoint archive was overwritten"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        for (index, id) in ids.iter().enumerate() {
            ensure!(
                counter(&mut client, id).await? > before[index],
                "original task stayed paused"
            );
        }
        let mut restored_config = config.clone();
        restored_config
            .metadata
            .as_mut()
            .unwrap()
            .uid
            .push_str("-restored");
        restored_config.log_directory = format!("{run}/restored-logs");
        for restart in [false, true] {
            cancel_restore(
                &mut client,
                &output,
                restored_config.clone(),
                configs.clone(),
                restart,
            )
            .await?;
        }
        let mut invalid_config = restored_config.clone();
        invalid_config
            .metadata
            .as_mut()
            .unwrap()
            .uid
            .push_str("-rollback");
        let mut invalid_containers = configs.clone();
        invalid_containers[1].linux.as_mut().unwrap().resources = Some(LinuxContainerResources {
            oom_score_adj: 1001,
            ..Default::default()
        });
        let error = client
            .restore_pod(deadline(RestorePodRequest {
                checkpoint_path: output.to_string_lossy().into(),
                config: Some(invalid_config),
                container_configs: invalid_containers,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        ensure!(
            error.code() == Code::InvalidArgument,
            "unexpected rollback error: {error}"
        );
        let sandboxes = client
            .list_pod_sandbox(ListPodSandboxRequest::default())
            .await?
            .into_inner()
            .items;
        ensure!(
            sandboxes.len() == 1 && sandboxes[0].id == pod,
            "failed restore leaked a sandbox"
        );
        let containers = client
            .list_containers(ListContainersRequest::default())
            .await?
            .into_inner()
            .containers;
        ensure!(
            containers.len() == 2
                && containers
                    .iter()
                    .all(|container| ids.contains(&container.id)),
            "failed restore leaked a container"
        );
        let restore = client
            .restore_pod(deadline(RestorePodRequest {
                checkpoint_path: output.to_string_lossy().into(),
                config: Some(restored_config),
                container_configs: configs
                    .iter()
                    .cloned()
                    .map(|mut config| {
                        config.linux.as_mut().unwrap().resources = Some(LinuxContainerResources {
                            memory_limit_in_bytes: 64 * 1024 * 1024,
                            ..Default::default()
                        });
                        config
                    })
                    .collect(),
                ..Default::default()
            }))
            .await?
            .into_inner();
        ensure!(restore.restored_containers.len() == 2);
        let restored_result = async {
            restart_fixture(&mut client).await?;
            tokio::time::sleep(Duration::from_millis(200)).await;
            for container in &restore.restored_containers {
                let status = client
                    .container_status(ContainerStatusRequest {
                        container_id: container.container_id.clone(),
                        verbose: true,
                    })
                    .await?
                    .into_inner()
                    .status
                    .context("missing restored status")?;
                ensure!(
                    status.state == ContainerState::ContainerCreated as i32,
                    "restored task ran before StartContainer"
                );
                ensure!(status.started_at == 0);
                let home = std::env::var("BOXR_CRI_TEST_HOME")?;
                ensure!(
                    !Path::new(&home)
                        .join("containers")
                        .join(&container.container_id)
                        .join("container.pid")
                        .try_exists()?,
                    "CREATED restore already has a process"
                );
                client
                    .start_container(StartContainerRequest {
                        container_id: container.container_id.clone(),
                    })
                    .await?;
                tokio::time::sleep(Duration::from_millis(100)).await;
                let index = if container.name == "first" { 0 } else { 1 };
                ensure!(
                    counter(&mut client, &container.container_id).await? >= before[index],
                    "restored process restarted instead of continuing its in-memory counter"
                );
                ensure!(
                    identity(&container.container_id)? == identities[index],
                    "restored process identity/security changed"
                );
                let home = std::env::var("BOXR_CRI_TEST_HOME")?;
                let state: serde_json::Value = serde_json::from_slice(&std::fs::read(
                    Path::new(&home).join("cri/state.json"),
                )?)?;
                let cgroup = state["containers"][&container.container_id]["cgroup"]
                    .as_str()
                    .context("missing restored cgroup")?;
                ensure!(
                    std::fs::read_to_string(Path::new(cgroup).join("memory.max"))?.trim()
                        == "67108864",
                    "restored memory limit was not applied"
                );
                let pid = init_pid(&container.container_id)?;
                ensure!(
                    std::fs::read(format!("/proc/{pid}/root/run/.containerenv"))?
                        == container_env[index],
                    "restored container metadata mount changed"
                );
                let sandbox_pid = init_pid(&restore.pod_sandbox_id)?;
                for namespace in ["ipc", "net"] {
                    ensure!(
                        std::fs::read_link(format!("/proc/{pid}/ns/{namespace}"))?
                            == std::fs::read_link(format!("/proc/{sandbox_pid}/ns/{namespace}"))?,
                        "restored task did not join its new sandbox {namespace} namespace"
                    );
                }
                ensure!(
                    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))?
                        .contains(&container.container_id),
                    "restored process escaped its new cgroup"
                );
                let log = Path::new(&run)
                    .join("restored-logs")
                    .join(format!("{}.log", container.name));
                let log = std::fs::read_to_string(log)?;
                ensure!(
                    log.contains(" stdout ") && log.contains(" stderr ") && log.contains("stderr:"),
                    "restored stdout/stderr were not reconnected"
                );
            }
            restart_fixture(&mut client).await?;
            for container in &restore.restored_containers {
                ensure!(
                    counter(&mut client, &container.container_id).await?
                        >= before[if container.name == "first" { 0 } else { 1 }],
                    "running restored process was not recovered after daemon restart"
                );
            }
            ensure!(
                digest_tree(&output)? == checkpoint_digest,
                "restore mutated checkpoint input"
            );
            Ok::<_, anyhow::Error>(())
        }
        .await;
        client
            .remove_pod_sandbox(RemovePodSandboxRequest {
                pod_sandbox_id: restore.pod_sandbox_id,
            })
            .await?;
        restored_result
    }
    .await;
    let diagnostics = (|| -> Result<()> {
        if result.is_err() {
            let home = std::env::var("BOXR_CRI_TEST_HOME")?;
            for id in &ids {
                let pid = std::fs::read_to_string(
                    Path::new(&home)
                        .join("containers")
                        .join(id)
                        .join("container.pid"),
                )?;
                std::fs::write(
                    Path::new(&run).join(format!("{id}-mountinfo")),
                    std::fs::read(format!("/proc/{}/mountinfo", pid.trim()))?,
                )?;
            }
        }
        Ok(())
    })();
    client
        .remove_pod_sandbox(RemovePodSandboxRequest {
            pod_sandbox_id: pod,
        })
        .await?;
    result.and(diagnostics)
}
