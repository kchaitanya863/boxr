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

mod attachment;
mod execution;
mod forwarding;
mod spdy;

const REQUEST_TTL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Registry {
    address: OnceLock<SocketAddr>,
    pending: Mutex<BTreeMap<String, (Instant, Pending)>>,
}

enum Pending {
    Exec(ExecRequest),
    Attach(AttachRequest),
    PortForward(PortForwardRequest),
}

impl Pending {
    fn kind(&self) -> &'static str {
        match self {
            Self::Exec(_) => "exec",
            Self::Attach(_) => "attach",
            Self::PortForward(_) => "portforward",
        }
    }
}

pub(in crate::cri) struct Server(JoinHandle<()>);

impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Lifecycle {
    pub async fn port_forward(
        &self,
        request: PortForwardRequest,
    ) -> Result<PortForwardResponse, Status> {
        if request.port.iter().any(|port| !(1..=65535).contains(port)) {
            return Err(Status::invalid_argument(
                "forwarded ports must be between 1 and 65535",
            ));
        }
        {
            let state = self.state.lock().await;
            let sandbox = state
                .sandboxes
                .get(&request.pod_sandbox_id)
                .ok_or_else(|| Status::not_found("sandbox not found"))?;
            if !sandboxes::sandbox_ready(sandbox).map_err(internal)? {
                return Err(Status::failed_precondition("sandbox is not ready"));
            }
        }
        Ok(PortForwardResponse {
            url: self.streaming_url(Pending::PortForward(request)).await?,
        })
    }

    pub async fn exec(&self, request: ExecRequest) -> Result<ExecResponse, Status> {
        exec::validate_command(&request.cmd)?;
        if !(request.stdin || request.stdout || request.stderr) || (request.tty && request.stderr) {
            return Err(Status::invalid_argument("invalid exec stream selection"));
        }
        self.streaming_container(&request.container_id).await?;
        Ok(ExecResponse {
            url: self.streaming_url(Pending::Exec(request)).await?,
        })
    }

    pub async fn attach(&self, request: AttachRequest) -> Result<AttachResponse, Status> {
        if !(request.stdin || request.stdout || request.stderr) || (request.tty && request.stderr) {
            return Err(Status::invalid_argument("invalid attach stream selection"));
        }
        let config = self.streaming_container(&request.container_id).await?;
        if request.tty != config.tty || (request.stdin && !config.stdin) {
            return Err(Status::invalid_argument(
                "attach streams do not match container configuration",
            ));
        }
        use std::os::unix::fs::FileTypeExt;
        let socket = self
            .bundle(&request.container_id)
            .map_err(internal)?
            .join("cri-io.sock");
        match fs::symlink_metadata(socket) {
            Ok(metadata) if metadata.file_type().is_socket() => {}
            Ok(_) => {
                return Err(Status::failed_precondition(
                    "container attach socket is not a socket",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Status::failed_precondition(
                    "container has no persistent I/O broker; recreate it to enable attach",
                ));
            }
            Err(error) => return Err(internal(error.into())),
        }
        Ok(AttachResponse {
            url: self.streaming_url(Pending::Attach(request)).await?,
        })
    }

    async fn streaming_container(&self, id: &str) -> Result<ContainerConfig, Status> {
        let state = self.state.lock().await;
        let container = state
            .containers
            .get(id)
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
        container.config().map_err(internal)
    }

    async fn streaming_url(&self, request: Pending) -> Result<String, Status> {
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
        let kind = request.kind();
        pending.insert(token.clone(), (Instant::now(), request));
        Ok(format!("http://{address}/{kind}/{token}"))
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
    let Some((kind, token)) = request
        .path
        .strip_prefix('/')
        .and_then(|path| path.split_once('/'))
        .filter(|(kind, token)| {
            matches!(*kind, "exec" | "attach" | "portforward")
                && token.len() == 64
                && token.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    else {
        return reject(&mut socket, "404 Not Found").await;
    };
    if !matches!(request.method.as_str(), "GET" | "POST") {
        return reject(&mut socket, "405 Method Not Allowed").await;
    }
    let protocol = if kind == "portforward" {
        "portforward.k8s.io"
    } else {
        "v4.channel.k8s.io"
    };
    let compatible = request
        .headers
        .get_all("x-stream-protocol-version")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| value.trim() == protocol);
    if !compatible {
        return reject(&mut socket, "400 Bad Request").await;
    }
    let lifecycle = lifecycle.upgrade().context("CRI runtime stopped")?;
    let pending = lifecycle.streaming.pending.lock().await.remove(token);
    let Some((_, request)) = pending
        .filter(|(created, request)| created.elapsed() < REQUEST_TTL && request.kind() == kind)
    else {
        return reject(&mut socket, "403 Forbidden").await;
    };
    spdystream_rs::server::send_upgrade_response_with_protocol(&mut socket, Some(protocol)).await?;
    let (session, outgoing) = spdy::Session::new(kind == "portforward");
    let (incoming, streams) = tokio::sync::mpsc::channel(16);
    let operation = async {
        match request {
            Pending::Exec(request) => execution::run(&lifecycle, request, streams).await,
            Pending::Attach(request) => attachment::run(&lifecycle, request, streams).await,
            Pending::PortForward(request) => {
                forwarding::run(Arc::clone(&lifecycle), request, streams).await
            }
        }
    };
    tokio::select! {
        result = session.drive(socket, outgoing, incoming) => result,
        result = operation => result,
    }
}
