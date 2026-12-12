use anyhow::{Context, Result, bail};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{broadcast, oneshot};

pub(crate) const STDIN: u8 = 0;
pub(crate) const STDOUT: u8 = 1;
pub(crate) const STDERR: u8 = 2;
pub(crate) const EOF: u8 = 3;
pub(crate) const RESIZE: u8 = 4;
pub(crate) const REOPEN_LOG: u8 = 4;
const LIMIT: usize = 16384;

pub(super) fn release_supervisor_stdin(spec: &super::Spec) -> Result<()> {
    if spec
        .annotations
        .as_ref()
        .is_some_and(|annotations| annotations.contains_key("boxr.cri.stdinOnce"))
    {
        let null = File::open("/dev/null")?;
        if unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) } < 0 {
            return Err(io::Error::last_os_error()).context("releasing supervisor stdin");
        }
    }
    Ok(())
}

pub(super) fn bind_closed_stdin_in_container(spec: &super::Spec) -> Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};

    if spec.process.terminal
        || !spec.annotations.as_ref().is_some_and(|annotations| {
            annotations.contains_key("boxr.cri.stdinOnce")
                && annotations.get("boxr.attach_stdin").map(String::as_str) == Some("false")
        })
    {
        return Ok(());
    }

    // Keep the null descriptor on a mount CRIU can see in the container.
    let null = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open("/dev/null")?;
    let metadata = null.metadata()?;
    if !metadata.file_type().is_char_device() || metadata.rdev() != nix::sys::stat::makedev(1, 3) {
        bail!("container /dev/null is not the null device");
    }
    if unsafe { libc::dup2(null.as_raw_fd(), libc::STDIN_FILENO) } < 0 {
        return Err(io::Error::last_os_error()).context("binding container stdin to /dev/null");
    }
    Ok(())
}

pub(crate) fn socket_path(bundle: &Path) -> Result<(File, PathBuf)> {
    let directory = File::open(bundle)?;
    let path = PathBuf::from(format!(
        "/proc/self/fd/{}/cri-io.sock",
        directory.as_raw_fd()
    ));
    Ok((directory, path))
}

pub(crate) async fn write_frame(
    socket: &mut (impl AsyncWrite + Unpin),
    kind: u8,
    data: &[u8],
) -> Result<()> {
    if data.len() > LIMIT {
        bail!("container I/O frame exceeds limit");
    }
    socket.write_u8(kind).await?;
    socket.write_u32(data.len() as u32).await?;
    socket.write_all(data).await?;
    Ok(())
}

pub(crate) async fn read_frame(socket: &mut (impl AsyncRead + Unpin)) -> Result<(u8, Vec<u8>)> {
    let kind = socket.read_u8().await?;
    let count = socket.read_u32().await? as usize;
    if count > LIMIT {
        bail!("container I/O frame exceeds limit");
    }
    let mut data = vec![0; count];
    socket.read_exact(&mut data).await?;
    Ok((kind, data))
}

#[derive(Clone)]
pub(super) struct Hub(Arc<Shared>);

struct Shared {
    output: Mutex<Output>,
    input: Mutex<Option<File>>,
    log: Mutex<PathBuf>,
    tty: bool,
    stdin_once: bool,
}

struct Output {
    sender: broadcast::Sender<(u8, Vec<u8>)>,
    ended: u8,
}

pub(super) struct Broker {
    pub hub: Hub,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<std::thread::JoinHandle<()>>,
    path: PathBuf,
}

impl Broker {
    pub fn start(bundle: &Path, log: PathBuf, tty: bool, stdin_once: bool) -> Result<Self> {
        if unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) } == libc::SIG_ERR {
            return Err(io::Error::last_os_error()).context("protecting CRI I/O supervisor");
        }
        let (_directory, path) = socket_path(bundle)?;
        let listener = std::os::unix::net::UnixListener::bind(&path)
            .context("binding persistent CRI container I/O")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("starting persistent CRI I/O runtime")?;
        let listener = {
            let _context = runtime.enter();
            tokio::net::UnixListener::from_std(listener)?
        };
        let (output, _) = broadcast::channel(128);
        let hub = Hub(Arc::new(Shared {
            output: Mutex::new(Output {
                sender: output,
                ended: if tty { STDERR } else { 0 },
            }),
            input: Mutex::new(None),
            log: Mutex::new(log),
            tty,
            stdin_once,
        }));
        let (stop, shutdown) = oneshot::channel();
        let shared = hub.clone();
        let worker = std::thread::Builder::new()
            .name("cri-io".into())
            .spawn(move || {
                let result = runtime.block_on(serve(listener, shared, shutdown));
                if let Err(error) = result {
                    eprintln!("CRI container I/O broker failed: {error:#}");
                }
            })?;
        Ok(Self {
            hub,
            stop: Some(stop),
            worker: Some(worker),
            path: bundle.join("cri-io.sock"),
        })
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            eprintln!("CRI container I/O broker panicked");
        }
        if let Err(error) = fs::remove_file(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("Removing CRI container I/O socket: {error}");
        }
    }
}

impl Hub {
    fn reopen_log(&self) -> Result<()> {
        let path = self
            .0
            .log
            .lock()
            .map_err(|_| anyhow::anyhow!("CRI log lock poisoned"))?;
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&*path)
            .context("reopening container log")?;
        Ok(())
    }

    fn log(&self, stream: &str, data: &[u8]) -> Result<()> {
        let path = self
            .0
            .log
            .lock()
            .map_err(|_| anyhow::anyhow!("CRI log lock poisoned"))?;
        for part in data.split_inclusive(|&byte| byte == b'\n') {
            crate::logging::append_k8s_log_chunk(&path, stream, part)?;
        }
        Ok(())
    }

    pub fn set_input(&self, input: File) -> Result<()> {
        let descriptor = input.as_raw_fd();
        let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
        {
            return Err(io::Error::last_os_error()).context("configuring CRI stdin");
        }
        *self
            .0
            .input
            .lock()
            .map_err(|_| anyhow::anyhow!("CRI stdin lock poisoned"))? = Some(input);
        Ok(())
    }

    pub(super) fn tee_log<R: Read>(mut reader: R, hub: Hub, stream: &str) {
        let mut buffer = [0; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    if let Err(error) = hub.log(stream, &buffer[..count]) {
                        eprintln!("Writing CRI container log: {error:#}");
                    }
                }
                Err(error) => {
                    eprintln!("Reading CRI container log: {error}");
                    break;
                }
            }
        }
    }

    fn publish(&self, kind: u8, data: &[u8]) {
        let mut output = match self.0.output.lock() {
            Ok(output) => output,
            Err(error) => {
                eprintln!("CRI output state poisoned: {error}");
                return;
            }
        };
        if kind == EOF {
            output.ended |= data[0];
        }
        // No subscribers is normal: logging continues independently of attach clients.
        let _ = output.sender.send((kind, data.to_vec()));
    }

    async fn input(&self, data: &[u8]) -> Result<()> {
        let mut remaining = data;
        while !remaining.is_empty() {
            let result = self
                .0
                .input
                .lock()
                .map_err(|_| anyhow::anyhow!("CRI stdin lock poisoned"))?
                .as_mut()
                .context("container stdin is closed")?
                .write(remaining);
            match result {
                Ok(0) => bail!("container stdin closed while writing"),
                Ok(count) => remaining = &remaining[count..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error).context("writing container stdin"),
            }
        }
        Ok(())
    }

    async fn close_input(&self) -> Result<()> {
        if self.0.stdin_once {
            let input = self
                .0
                .input
                .lock()
                .map_err(|_| anyhow::anyhow!("CRI stdin lock poisoned"))?
                .take();
            if let Some(mut input) = input {
                let ended = self
                    .0
                    .output
                    .lock()
                    .map_err(|_| anyhow::anyhow!("CRI output lock poisoned"))?
                    .ended
                    == 3;
                if self.0.tty && !ended {
                    input
                        .write_all(&[4])
                        .context("closing container terminal input")?;
                }
            }
        }
        Ok(())
    }
}

pub(super) struct Reader<R> {
    source: R,
    hub: Option<Hub>,
    kind: u8,
}

impl<R> Reader<R> {
    pub fn new(source: R, hub: Option<Hub>, kind: u8) -> Self {
        Self { source, hub, kind }
    }
}

impl<R: Read + AsRawFd> Read for Reader<R> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        loop {
            let result = self.source.read(data);
            let count = match result {
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let mut descriptor = libc::pollfd {
                        fd: self.source.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    if unsafe { libc::poll(&mut descriptor, 1, -1) } < 0 {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::Interrupted {
                            return Err(error);
                        }
                    }
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error)
                    if self.hub.as_ref().is_some_and(|hub| hub.0.tty)
                        && error.raw_os_error() == Some(libc::EIO) =>
                {
                    0
                }
                Err(error) => {
                    if let Some(hub) = &self.hub {
                        eprintln!("Reading CRI container output: {error}");
                        hub.publish(255, error.to_string().as_bytes());
                    }
                    return Err(error);
                }
            };
            if let Some(hub) = &self.hub {
                if count == 0 {
                    hub.publish(EOF, &[self.kind]);
                } else {
                    hub.publish(self.kind, &data[..count]);
                }
            }
            return Ok(count);
        }
    }
}

async fn serve(
    listener: tokio::net::UnixListener,
    hub: Hub,
    mut stop: oneshot::Receiver<()>,
) -> Result<()> {
    let mut clients = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            accepted = listener.accept() => {
                let (socket, _) = accepted?;
                if clients.len() >= 16 { continue; }
                if socket.peer_cred()?.uid() != unsafe { libc::geteuid() } {
                    eprintln!("Rejected foreign CRI container I/O client");
                    continue;
                }
                let hub = hub.clone();
                clients.spawn(async move {
                    if let Err(error) = connection(socket, hub).await {
                        eprintln!("CRI attach connection failed: {error:#}");
                    }
                });
            }
            result = clients.join_next(), if !clients.is_empty() => {
                if let Some(Err(error)) = result {
                    eprintln!("CRI attach task failed: {error}");
                }
            }
        }
    }
    if tokio::time::timeout(Duration::from_secs(2), async {
        while clients.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        eprintln!("Closing unfinished CRI attach clients after container exit");
    }
    Ok(())
}

async fn connection(mut socket: tokio::net::UnixStream, hub: Hub) -> Result<()> {
    let flags = tokio::time::timeout(Duration::from_secs(5), socket.read_u8()).await??;
    if flags == REOPEN_LOG {
        match hub.reopen_log() {
            Ok(()) => write_frame(&mut socket, STDIN, &[]).await?,
            Err(error) => write_frame(&mut socket, 255, error.to_string().as_bytes()).await?,
        }
        return Ok(());
    }
    if flags & !3 != 0 || (flags & 2 != 0) != hub.0.tty {
        bail!("invalid container I/O selection");
    }
    let (mut output, mut ended) = {
        let state = hub
            .0
            .output
            .lock()
            .map_err(|_| anyhow::anyhow!("CRI output lock poisoned"))?;
        (state.sender.subscribe(), state.ended)
    };
    write_frame(&mut socket, STDIN, &[]).await?;
    let (mut reader, mut writer) = socket.into_split();
    let outgoing = async {
        loop {
            if ended == 3 {
                return write_frame(&mut writer, EOF, &[]).await;
            }
            let (kind, data) = output
                .recv()
                .await
                .context("container output interrupted or attach client too slow")?;
            if kind == EOF {
                ended |= data[0];
            } else {
                write_frame(&mut writer, kind, &data).await?;
            }
        }
    };
    let incoming = async {
        let mut closed = false;
        loop {
            let (kind, data) = read_frame(&mut reader).await?;
            match kind {
                STDIN if flags & 1 != 0 && !closed => hub.input(&data).await?,
                EOF if data.is_empty() && flags & 1 != 0 && !closed => {
                    hub.close_input().await?;
                    closed = true;
                }
                RESIZE if hub.0.tty && data.len() == 4 => {
                    let input = hub
                        .0
                        .input
                        .lock()
                        .map_err(|_| anyhow::anyhow!("CRI stdin lock poisoned"))?;
                    let input = input.as_ref().context("container terminal is closed")?;
                    let size = libc::winsize {
                        ws_col: u16::from_be_bytes([data[0], data[1]]),
                        ws_row: u16::from_be_bytes([data[2], data[3]]),
                        ws_xpixel: 0,
                        ws_ypixel: 0,
                    };
                    if unsafe { libc::ioctl(input.as_raw_fd(), libc::TIOCSWINSZ, &size) } < 0 {
                        return Err(io::Error::last_os_error())
                            .context("resizing container terminal");
                    }
                }
                _ => bail!("invalid container input frame"),
            }
        }
    };
    let result: Result<()> = tokio::select! {
        result = outgoing => result,
        result = incoming => result,
    };
    if flags & 1 != 0 {
        hub.close_input().await?;
    }
    result
}
