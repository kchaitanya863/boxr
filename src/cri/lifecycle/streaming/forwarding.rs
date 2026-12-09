use super::spdy::Stream;
use super::*;
use crate::cri::lifecycle::forward::Forward;
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

struct Pair {
    created: Instant,
    error: Option<Stream>,
    data: Option<Stream>,
}

pub(super) async fn run(
    lifecycle: Arc<Lifecycle>,
    request: PortForwardRequest,
    mut incoming: mpsc::Receiver<Stream>,
) -> Result<()> {
    let mut pending = BTreeMap::<(u16, u64), Pair>::new();
    let mut tasks = JoinSet::new();
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            stream = incoming.recv() => {
                let stream = stream.context("port-forward transport closed")?;
                let port: u16 = stream.headers.get("port").context("missing forwarding port")?.to_str()?.parse()?;
                if port == 0 || (!request.port.is_empty() && !request.port.contains(&i32::from(port))) {
                    bail!("port was not requested or is invalid");
                }
                let id: u64 = stream.headers.get("requestid").context("missing forwarding request ID")?.to_str()?.parse()?;
                let kind = stream.headers.get("streamtype").context("missing forwarding stream type")?.to_str()?.to_owned();
                while let Some(result) = tasks.try_join_next() {
                    if let Err(error) = result { eprintln!("CRI forwarding task failed: {error}"); }
                }
                if !pending.contains_key(&(port, id)) && pending.len() + tasks.len() >= 8 {
                    bail!("too many active forwarding connections");
                }
                let pair = pending.entry((port, id)).or_insert_with(|| Pair { created: Instant::now(), error: None, data: None });
                let slot = match kind.as_str() {
                    "error" => &mut pair.error,
                    "data" => &mut pair.data,
                    _ => bail!("invalid forwarding stream type"),
                };
                if slot.replace(stream).is_some() { bail!("duplicate forwarding stream"); }
                if pair.error.is_some() && pair.data.is_some() {
                    let mut pair = pending.remove(&(port, id)).context("forwarding pair disappeared")?;
                    let error = pair.error.take().context("missing forwarding error stream")?;
                    let data = pair.data.take().context("missing forwarding data stream")?;
                    let lifecycle = Arc::clone(&lifecycle);
                    let sandbox = request.pod_sandbox_id.clone();
                    tasks.spawn(async move {
                        if let Err(failure) = relay(&lifecycle, &sandbox, port, &data, &error).await {
                            eprintln!("CRI port-forward connection failed: {failure:#}");
                        }
                    });
                }
            }
            result = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(error)) = result { eprintln!("CRI forwarding task failed: {error}"); }
            }
            _ = timer.tick() => {
                let expired = pending.iter().filter(|(_, pair)| pair.created.elapsed() > Duration::from_secs(10))
                    .map(|(key, _)| *key).collect::<Vec<_>>();
                for key in expired {
                    if let Some(pair) = pending.remove(&key) {
                        tasks.spawn(async move {
                            let result = async {
                                if let Some(error) = pair.error {
                                    error.write(b"forwarding stream negotiation timed out").await?;
                                    error.finish().await?;
                                }
                                if let Some(data) = pair.data { data.finish().await?; }
                                Ok::<(), anyhow::Error>(())
                            }.await;
                            if let Err(error) = result { eprintln!("Closing expired forwarding pair: {error:#}"); }
                        });
                    }
                }
            }
        }
    }
}

async fn relay(
    lifecycle: &Lifecycle,
    sandbox: &str,
    port: u16,
    data: &Stream,
    error: &Stream,
) -> Result<()> {
    let result = async {
        let Forward {
            mut child,
            mut group,
            socket,
        } = tokio::select! {
            result = lifecycle.forward(sandbox, port) => result?,
            failure = data.cancelled() => return Err(failure),
            failure = error.cancelled() => return Err(failure),
        };
        let diagnostic = child
            .stderr
            .take()
            .context("forwarding diagnostics unavailable")?;
        let (mut reader, mut writer) = socket.into_split();
        let output = async {
            let mut buffer = [0; 8192];
            loop {
                let count = reader.read(&mut buffer).await?;
                if count == 0 {
                    return data.finish().await;
                }
                data.write(&buffer[..count]).await?;
            }
        };
        let input = async {
            while let Some(bytes) = data.read().await? {
                writer.write_all(&bytes).await?;
            }
            writer.shutdown().await?;
            Ok::<(), anyhow::Error>(())
        };
        let wait = async {
            let mut message = Vec::new();
            let mut diagnostic = diagnostic.take(8193);
            let capture = diagnostic.read_to_end(&mut message);
            let (status, _) = tokio::try_join!(child.wait(), capture)?;
            if !status.success() {
                bail!(
                    "pod forwarding helper exited {status}: {}",
                    String::from_utf8_lossy(&message)
                );
            }
            Ok::<(), anyhow::Error>(())
        };
        let operation = async {
            tokio::try_join!(input, output, wait)?;
            Ok(())
        };
        let result = tokio::select! {
            result = operation => result,
            failure = data.cancelled() => Err(failure),
            failure = error.cancelled() => Err(failure),
        };
        child.kill().await.context("stopping forwarding helper")?;
        group.finish()?;
        result
    }
    .await;
    if data.reset_by_peer() {
        return error.finish().await;
    }
    if let Err(failure) = result {
        error.write(format!("{failure:#}").as_bytes()).await?;
    }
    data.finish().await?;
    error.finish().await
}
