use super::*;
use std::collections::BTreeMap;
use std::io::Read;
use std::net::SocketAddr;
use std::sync::{OnceLock, Weak};
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};

mod execution;
mod spdy;

const REQUEST_TTL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Registry {
    address: OnceLock<SocketAddr>,
    pending: Mutex<BTreeMap<String, (Instant, ExecRequest)>>,
}

pub(in crate::cri) struct Server(JoinHandle<()>);

impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Lifecycle {
    pub async fn exec(&self, request: ExecRequest) -> Result<ExecResponse, Status> {
        exec::validate_command(&request.cmd)?;
        if !(request.stdin || request.stdout || request.stderr) || (request.tty && request.stderr) {
            return Err(Status::invalid_argument("invalid exec stream selection"));
        }
        {
            let state = self.state.lock().await;
            let container = state
                .containers
                .get(&request.container_id)
                .filter(|container| !container.creating)
                .ok_or_else(|| Status::not_found("container not found"))?;
            if !container
                .process
                .as_ref()
                .map(Process::running)
                .transpose()
                .map_err(internal)?
                .unwrap_or(false)
            {
                return Err(Status::failed_precondition("container is not running"));
            }
        }
        let address = self
            .streaming
            .address
            .get()
            .ok_or_else(|| Status::unavailable("streaming listener is not running"))?;
        let mut entropy = [0; 32];
        fs::File::open("/dev/urandom")
            .and_then(|mut source| source.read_exact(&mut entropy))
            .map_err(|error| internal(error.into()))?;
        let token = hex::encode(entropy);
        let mut pending = self.streaming.pending.lock().await;
        pending.retain(|_, (created, _)| created.elapsed() < REQUEST_TTL);
        if pending.len() >= 128 {
            return Err(Status::resource_exhausted(
                "too many unused streaming requests",
            ));
        }
        pending.insert(token.clone(), (Instant::now(), request));
        Ok(ExecResponse {
            url: format!("http://{address}/exec/{token}"),
        })
    }
}

pub(in crate::cri) async fn start(lifecycle: &Arc<Lifecycle>) -> Result<Server> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .context("binding CRI streaming listener")?;
    lifecycle
        .streaming
        .address
        .set(listener.local_addr()?)
        .map_err(|_| anyhow::anyhow!("CRI streaming listener already started"))?;
    let lifecycle = Arc::downgrade(lifecycle);
    Ok(Server(tokio::spawn(async move {
        let capacity = Arc::new(Semaphore::new(32));
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (socket, _) = match accepted {
                        Ok(accepted) => accepted,
                        Err(error) => {
                            eprintln!("CRI streaming accept failed: {error}");
                            break;
                        }
                    };
                    let Ok(permit) = Arc::clone(&capacity).try_acquire_owned() else {
                        drop(socket);
                        continue;
                    };
                    let lifecycle = lifecycle.clone();
                    connections.spawn(async move {
                        let _permit = permit;
                        if let Err(error) = handle(lifecycle, socket).await {
                            eprintln!("CRI streaming connection failed: {error:#}");
                        }
                    });
                }
                result = connections.join_next(), if !connections.is_empty() => {
                    if let Some(Err(error)) = result {
                        eprintln!("CRI streaming task failed: {error}");
                    }
                }
            }
        }
    })))
}

async fn reject(socket: &mut TcpStream, status: &str) -> Result<()> {
    socket
        .write_all(
            format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                .as_bytes(),
        )
        .await?;
    Ok(())
}

async fn handle(lifecycle: Weak<Lifecycle>, mut socket: TcpStream) -> Result<()> {
    let request = tokio::time::timeout(
        Duration::from_secs(10),
        spdystream_rs::server::parse_upgrade_request(&mut socket),
    )
    .await??;
    let Some(token) = request
        .path
        .strip_prefix("/exec/")
        .filter(|token| token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit()))
    else {
        return reject(&mut socket, "404 Not Found").await;
    };
    if !matches!(request.method.as_str(), "GET" | "POST") {
        return reject(&mut socket, "405 Method Not Allowed").await;
    }
    let compatible = request
        .headers
        .get_all("x-stream-protocol-version")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| value.trim() == "v4.channel.k8s.io");
    if !compatible {
        return reject(&mut socket, "400 Bad Request").await;
    }
    let lifecycle = lifecycle.upgrade().context("CRI runtime stopped")?;
    let pending = lifecycle.streaming.pending.lock().await.remove(token);
    let Some((_, request)) = pending.filter(|(created, _)| created.elapsed() < REQUEST_TTL) else {
        return reject(&mut socket, "403 Forbidden").await;
    };
    spdystream_rs::server::send_upgrade_response_with_protocol(
        &mut socket,
        Some("v4.channel.k8s.io"),
    )
    .await?;
    let (session, outgoing) = spdy::Session::new();
    let (incoming, streams) = tokio::sync::mpsc::channel(16);
    tokio::select! {
        result = session.drive(socket, outgoing, incoming) => result,
        result = execution::run(&lifecycle, request, streams) => result,
    }
}
