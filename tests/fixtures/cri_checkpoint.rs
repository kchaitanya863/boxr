use super::*;

pub(super) fn identity(id: &str) -> Result<Vec<String>> {
    Ok(
        std::fs::read_to_string(format!("/proc/{}/status", init_pid(id)?))?
            .lines()
            .filter(|line| {
                [
                    "Uid:",
                    "Gid:",
                    "CapInh:",
                    "CapPrm:",
                    "CapEff:",
                    "CapBnd:",
                    "CapAmb:",
                    "NoNewPrivs:",
                    "Seccomp:",
                    "Seccomp_filters:",
                ]
                .iter()
                .any(|key| line.starts_with(key))
            })
            .map(str::to_owned)
            .collect(),
    )
}

pub(super) async fn restart_fixture(client: &mut RuntimeServiceClient<Channel>) -> Result<()> {
    let script = std::env::var("BOXR_CRI_TEST_RESTART")?;
    let status = std::process::Command::new("/bin/sh").arg(script).status()?;
    ensure!(status.success(), "restarting isolated CRI fixture failed");
    let socket = std::env::var("BOXR_CRI_TEST_SOCKET")?;
    *client = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(channel) = channel(socket.clone()).await {
                let mut candidate = RuntimeServiceClient::new(channel);
                if candidate
                    .version(VersionRequest {
                        version: "0.1.0".into(),
                    })
                    .await
                    .is_ok()
                {
                    break candidate;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    Ok(())
}

pub(super) async fn cancel_restore(
    client: &mut RuntimeServiceClient<Channel>,
    checkpoint: &Path,
    mut config: PodSandboxConfig,
    containers: Vec<ContainerConfig>,
    restart: bool,
) -> Result<()> {
    config.metadata.as_mut().unwrap().uid.push_str("-cancel");
    let mut connection = client.clone();
    let request = deadline(RestorePodRequest {
        checkpoint_path: checkpoint.to_string_lossy().into(),
        config: Some(config),
        container_configs: containers,
        ..Default::default()
    });
    let task = tokio::spawn(async move { connection.restore_pod(request).await });
    let home = std::path::PathBuf::from(std::env::var("BOXR_CRI_TEST_HOME")?);
    let state_path = home.join("cri/state.json");
    let observed = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let state: serde_json::Value = serde_json::from_slice(&std::fs::read(&state_path)?)?;
            if state["containers"]
                .as_object()
                .context("missing containers")?
                .len()
                > 2
            {
                ensure!(
                    !task.is_finished(),
                    "restore committed before cancellation could be exercised"
                );
                break;
            }
            ensure!(
                !task.is_finished(),
                "restore ended before creating partial resources"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await;
    if restart {
        restart_fixture(client).await?;
        ensure!(
            task.await?.is_err(),
            "interrupted restore unexpectedly committed"
        );
    } else {
        task.abort();
        ensure!(task.await.unwrap_err().is_cancelled());
    }
    observed??;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let state: serde_json::Value = serde_json::from_slice(&std::fs::read(&state_path)?)?;
            if state["containers"]
                .as_object()
                .context("missing containers")?
                .len()
                == 2
                && state["sandboxes"]
                    .as_object()
                    .context("missing sandboxes")?
                    .len()
                    == 1
                && state["pending_restores"]
                    .as_array()
                    .context("missing restore transactions")?
                    .is_empty()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("cancelled restore leaked resources")??;
    Ok(())
}
