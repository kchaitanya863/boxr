#![allow(dead_code)]

use anyhow::{Context, Result};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::Notify;

/// A user-space TCP port forwarder proxy running in rootless user mode without requiring root/sudo privileges.
/// On Linux, the forwarder relays through a Unix socket into the container netns (`run_forward_helper`).
/// On macOS micro-VMs and Windows, it dials the guest/container TCP address directly.
pub struct RootlessPortForwarder {
    host_addr: SocketAddr,
    v6_only: Option<bool>,
    #[cfg(all(unix, not(target_os = "macos")))]
    target_sock: PathBuf,
    #[cfg(all(unix, not(target_os = "macos")))]
    bundle_dir: Option<PathBuf>,
    #[cfg(any(windows, target_os = "macos"))]
    target_addr: SocketAddr,
    stop_notify: Arc<Notify>,
    is_stopped: Arc<AtomicBool>,
}

#[cfg(target_os = "linux")]
fn bind_linux_tcp_listener(addr: SocketAddr, v6_only: Option<bool>) -> Result<TcpListener> {
    use std::os::unix::io::FromRawFd;
    if let (SocketAddr::V6(v6), Some(only)) = (addr, v6_only) {
        unsafe {
            let fd = libc::socket(libc::AF_INET6, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            let reuse: libc::c_int = 1;
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                &reuse as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            let flag: libc::c_int = if only { 1 } else { 0 };
            let _ = libc::setsockopt(
                fd,
                libc::IPPROTO_IPV6,
                libc::IPV6_V6ONLY,
                &flag as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            let mut sa: libc::sockaddr_in6 = std::mem::zeroed();
            sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            sa.sin6_port = v6.port().to_be();
            sa.sin6_flowinfo = v6.flowinfo();
            sa.sin6_addr.s6_addr = v6.ip().octets();
            sa.sin6_scope_id = v6.scope_id();
            if libc::bind(
                fd,
                &sa as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
            ) < 0
            {
                let err = std::io::Error::last_os_error();
                libc::close(fd);
                return Err(err.into());
            }
            if libc::listen(fd, 128) < 0 {
                let err = std::io::Error::last_os_error();
                libc::close(fd);
                return Err(err.into());
            }
            let std_listener = std::net::TcpListener::from_raw_fd(fd);
            std_listener.set_nonblocking(true)?;
            return Ok(TcpListener::from_std(std_listener)?);
        }
    }
    let std_listener = std::net::TcpListener::bind(addr)?;
    std_listener.set_nonblocking(true)?;
    Ok(TcpListener::from_std(std_listener)?)
}

impl RootlessPortForwarder {
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn new(host_addr: SocketAddr, target_sock: PathBuf) -> Self {
        Self {
            host_addr,
            v6_only: None,
            bundle_dir: target_sock.parent().map(|p| p.to_path_buf()),
            target_sock,
            stop_notify: Arc::new(Notify::new()),
            is_stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn new_with_v6_only(
        host_addr: SocketAddr,
        v6_only: Option<bool>,
        target_sock: PathBuf,
        bundle_dir: PathBuf,
    ) -> Self {
        Self {
            host_addr,
            v6_only,
            bundle_dir: Some(bundle_dir),
            target_sock,
            stop_notify: Arc::new(Notify::new()),
            is_stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub fn new_tcp(host_addr: SocketAddr, target_addr: SocketAddr) -> Self {
        Self {
            host_addr,
            v6_only: None,
            target_addr,
            stop_notify: Arc::new(Notify::new()),
            is_stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    async fn connect_target(target_addr: SocketAddr) -> Option<TcpStream> {
        let attempts = if cfg!(target_os = "macos") { 100 } else { 1 };
        for _ in 0..attempts {
            if let Ok(stream) = TcpStream::connect(target_addr).await {
                return Some(stream);
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        None
    }

    /// Start the user-space TCP proxy forwarding traffic between host and container target
    pub async fn start(&self) -> Result<()> {
        #[cfg(target_os = "linux")]
        let listener = bind_linux_tcp_listener(self.host_addr, self.v6_only)
            .or_else(|e| {
                if self.v6_only == Some(false) {
                    let fallback = SocketAddr::from(([0, 0, 0, 0], self.host_addr.port()));
                    bind_linux_tcp_listener(fallback, None)
                } else {
                    Err(e)
                }
            })
            .with_context(|| {
                format!(
                    "Failed to bind rootless port forwarder on {}",
                    self.host_addr
                )
            })?;
        #[cfg(not(target_os = "linux"))]
        let listener = TcpListener::bind(self.host_addr).await.with_context(|| {
            format!(
                "Failed to bind rootless port forwarder on {}",
                self.host_addr
            )
        })?;

        let stop_notify = self.stop_notify.clone();
        let is_stopped = self.is_stopped.clone();
        #[cfg(all(unix, not(target_os = "macos")))]
        let target_sock = self.target_sock.clone();
        #[cfg(all(unix, not(target_os = "macos")))]
        let bundle_dir = self.bundle_dir.clone();
        #[cfg(any(windows, target_os = "macos"))]
        let target_addr = self.target_addr;

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_notify.notified() => {
                        break;
                    }
                    accept_res = listener.accept() => {
                        if is_stopped.load(Ordering::SeqCst) {
                            break;
                        }
                        match accept_res {
                            Ok((mut inbound, _)) => {
                                #[cfg(all(unix, not(target_os = "macos")))]
                                {
                                    if bundle_dir
                                        .as_ref()
                                        .is_some_and(|b| b.join("network_disconnected").exists())
                                    {
                                        drop(inbound);
                                        continue;
                                    }
                                    let sock_path = target_sock.clone();
                                    tokio::spawn(async move {
                                        if let Ok(mut outbound) =
                                            tokio::net::UnixStream::connect(&sock_path).await
                                        {
                                            let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                                        }
                                    });
                                }
                                #[cfg(any(windows, target_os = "macos"))]
                                {
                                    tokio::spawn(async move {
                                        if let Some(mut outbound) =
                                            RootlessPortForwarder::connect_target(target_addr).await
                                        {
                                            let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                                        }
                                    });
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        });

        Ok(())
    }

    pub fn stop(&self) {
        self.is_stopped.store(true, Ordering::SeqCst);
        self.stop_notify.notify_waiters();
    }

    pub fn is_running(&self) -> bool {
        !self.is_stopped.load(Ordering::SeqCst)
    }
}

/// UDP published-port forwarder: binds a UDP socket on the host and relays
/// datagrams into the container (Unix helper on Linux, direct dial on macOS).
pub struct RootlessUdpPortForwarder {
    pub host_addr: SocketAddr,
    #[cfg(all(unix, not(target_os = "macos")))]
    pub target_sock: PathBuf,
    #[cfg(any(windows, target_os = "macos"))]
    pub target_addr: SocketAddr,
    stop_notify: Arc<Notify>,
    is_stopped: Arc<AtomicBool>,
}

impl RootlessUdpPortForwarder {
    #[cfg(all(unix, not(target_os = "macos")))]
    pub fn new(host_addr: SocketAddr, target_sock: PathBuf) -> Self {
        Self {
            host_addr,
            target_sock,
            stop_notify: Arc::new(Notify::new()),
            is_stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    pub fn new_direct(host_addr: SocketAddr, target_addr: SocketAddr) -> Self {
        Self {
            host_addr,
            target_addr,
            stop_notify: Arc::new(Notify::new()),
            is_stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    pub async fn start(&self) -> Result<()> {
        let socket =
            Arc::new(UdpSocket::bind(self.host_addr).await.with_context(|| {
                format!("Failed to bind UDP port forwarder on {}", self.host_addr)
            })?);
        let stop_notify = self.stop_notify.clone();
        let is_stopped = self.is_stopped.clone();
        #[cfg(all(unix, not(target_os = "macos")))]
        let target_sock = self.target_sock.clone();
        #[cfg(any(windows, target_os = "macos"))]
        let target_addr = self.target_addr;
        tokio::spawn(async move {
            let mut buf = [0u8; 65507];
            loop {
                tokio::select! {
                    _ = stop_notify.notified() => break,
                    recv = socket.recv_from(&mut buf) => {
                        if is_stopped.load(Ordering::SeqCst) {
                            break;
                        }
                        match recv {
                            Ok((n, peer)) => {
                                #[cfg(all(unix, not(target_os = "macos")))]
                                {
                                    let target_sock = target_sock.clone();
                                    let socket = socket.clone();
                                    tokio::spawn(async move {
                                        if let Ok(mut unix) =
                                            tokio::net::UnixStream::connect(&target_sock).await
                                        {
                                            use tokio::io::{AsyncReadExt, AsyncWriteExt};
                                            let peer_ip = peer_ipv4_octets(peer.ip());
                                            let peer_port = peer.port();
                                            let mut frame = Vec::with_capacity(8 + n);
                                            frame.extend_from_slice(&peer_ip);
                                            frame.extend_from_slice(&peer_port.to_be_bytes());
                                            frame.extend_from_slice(&(n as u16).to_be_bytes());
                                            frame.extend_from_slice(&buf[..n]);
                                            if unix.write_all(&frame).await.is_err() {
                                                return;
                                            }
                                            let mut resp_len = [0u8; 2];
                                            let read_res = tokio::time::timeout(
                                                std::time::Duration::from_millis(500),
                                                unix.read_exact(&mut resp_len),
                                            )
                                            .await;
                                            if let Ok(Ok(_)) = read_res {
                                                let resp_n = u16::from_be_bytes(resp_len) as usize;
                                                let mut resp_buf = vec![0u8; resp_n];
                                                if let Ok(Ok(_)) = tokio::time::timeout(
                                                    std::time::Duration::from_millis(500),
                                                    unix.read_exact(&mut resp_buf),
                                                )
                                                .await
                                                {
                                                    let _ = socket.send_to(&resp_buf, peer).await;
                                                }
                                            }
                                        }
                                    });
                                }
                                #[cfg(any(windows, target_os = "macos"))]
                                {
                                    let socket = socket.clone();
                                    tokio::spawn(async move {
                                        if let Ok(guest) = UdpSocket::bind("0.0.0.0:0").await {
                                            if guest.send_to(&buf[..n], target_addr).await.is_ok() {
                                                let mut resp_buf = [0u8; 65507];
                                                if let Ok(Ok((resp_n, _))) = tokio::time::timeout(
                                                    std::time::Duration::from_millis(500),
                                                    guest.recv_from(&mut resp_buf),
                                                )
                                                .await
                                                {
                                                    let _ = socket.send_to(&resp_buf[..resp_n], peer).await;
                                                }
                                            }
                                        }
                                    });
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
        });
        Ok(())
    }

    pub fn stop(&self) {
        self.is_stopped.store(true, Ordering::SeqCst);
        self.stop_notify.notify_waiters();
    }

    pub fn is_running(&self) -> bool {
        !self.is_stopped.load(Ordering::SeqCst)
    }
}

/// IPv4 octets for the UDP relay frame header. The host forwarder binds
/// the IPv6 wildcard, so IPv4 clients arrive as IPv4-mapped IPv6
/// addresses; those must be unwrapped, not dropped. Genuine IPv6 peers
/// have no IPv4 form and are recorded as 0.0.0.0 (the header is
/// informational; replies go back over the same socket).
pub fn peer_ipv4_octets(ip: std::net::IpAddr) -> [u8; 4] {
    match ip {
        std::net::IpAddr::V4(v4) => v4.octets(),
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(|v4| v4.octets())
            .unwrap_or([0, 0, 0, 0]),
    }
}

pub enum ActiveForwarder {
    Tcp(Arc<RootlessPortForwarder>),
    Udp(Arc<RootlessUdpPortForwarder>),
}

impl ActiveForwarder {
    fn stop(&self) {
        match self {
            Self::Tcp(f) => f.stop(),
            Self::Udp(f) => f.stop(),
        }
    }
}

pub struct PortForwardManager;

impl PortForwardManager {
    /// Start forwarding for all requested port mappings.
    /// On Unix, each mapping is relayed through the in-netns forward helper's Unix
    /// socket (`forward_sock_name`), which bridges to the container's localhost.
    /// On Windows (no netns), the forwarder dials the target TCP address directly.
    pub async fn start_forwarding(
        bundle_path: &Path,
        ports: &[crate::network::PortMapping],
    ) -> Result<Vec<ActiveForwarder>> {
        #[cfg(target_os = "macos")]
        let _ = bundle_path;
        let mut forwarders = Vec::new();
        for p in ports {
            let raw_ip = p
                .host_ip
                .as_deref()
                .map(|s| s.trim().trim_matches(|c| c == '[' || c == ']'));
            #[cfg(target_os = "linux")]
            let (host_addr, v6_only): (SocketAddr, Option<bool>) = match raw_ip {
                None | Some("") => (
                    SocketAddr::from(([0u16, 0, 0, 0, 0, 0, 0, 0], p.host_port)),
                    Some(false),
                ),
                Some("::") => (
                    SocketAddr::from(([0u16, 0, 0, 0, 0, 0, 0, 0], p.host_port)),
                    Some(true),
                ),
                Some(ip) if ip.contains(':') => (
                    format!("[{}]:{}", ip, p.host_port)
                        .parse()
                        .unwrap_or_else(|_| {
                            SocketAddr::from(([0u16, 0, 0, 0, 0, 0, 0, 0], p.host_port))
                        }),
                    Some(true),
                ),
                Some(ip) => (
                    format!("{}:{}", ip, p.host_port)
                        .parse()
                        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], p.host_port))),
                    None,
                ),
            };
            #[cfg(not(target_os = "linux"))]
            let host_addr: SocketAddr = {
                let host_ip_str = raw_ip.filter(|s| !s.is_empty()).unwrap_or("0.0.0.0");
                if host_ip_str.contains(':') {
                    format!("[{}]:{}", host_ip_str, p.host_port)
                        .parse()
                        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], p.host_port)))
                } else {
                    format!("{}:{}", host_ip_str, p.host_port)
                        .parse()
                        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], p.host_port)))
                }
            };

            #[cfg(all(unix, not(target_os = "macos")))]
            {
                let sock_path = if p.protocol.eq_ignore_ascii_case("udp") {
                    bundle_forward_sock_path(bundle_path, &forward_udp_sock_name(p.container_port))
                } else {
                    bundle_forward_sock_path(bundle_path, &forward_sock_name(p.container_port))
                };
                if p.protocol.eq_ignore_ascii_case("udp") {
                    let forwarder = Arc::new(RootlessUdpPortForwarder::new(host_addr, sock_path));
                    let _ = forwarder.start().await;
                    forwarders.push(ActiveForwarder::Udp(forwarder));
                } else {
                    let forwarder = Arc::new(RootlessPortForwarder::new_with_v6_only(
                        host_addr,
                        v6_only,
                        sock_path,
                        bundle_path.to_path_buf(),
                    ));
                    let _ = forwarder.start().await;
                    forwarders.push(ActiveForwarder::Tcp(forwarder));
                }
            }
            #[cfg(target_os = "macos")]
            {
                let target_addr: SocketAddr = format!("192.168.64.2:{}", p.container_port)
                    .parse()
                    .unwrap_or_else(|_| SocketAddr::from(([192, 168, 64, 2], p.container_port)));
                if p.protocol.eq_ignore_ascii_case("udp") {
                    let forwarder =
                        Arc::new(RootlessUdpPortForwarder::new_direct(host_addr, target_addr));
                    let _ = forwarder.start().await;
                    forwarders.push(ActiveForwarder::Udp(forwarder));
                } else {
                    let forwarder =
                        Arc::new(RootlessPortForwarder::new_tcp(host_addr, target_addr));
                    let _ = forwarder.start().await;
                    forwarders.push(ActiveForwarder::Tcp(forwarder));
                }
            }
            #[cfg(windows)]
            {
                let target_addr: SocketAddr = format!("127.0.0.1:{}", p.container_port)
                    .parse()
                    .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], p.container_port)));
                let forwarder = Arc::new(RootlessPortForwarder::new_tcp(host_addr, target_addr));
                let _ = forwarder.start().await;
                forwarders.push(ActiveForwarder::Tcp(forwarder));
            }
        }
        Ok(forwarders)
    }
}

/// Unix socket name (inside the container bundle dir) for a published container
/// port. The in-netns forward helper listens here; the host-side forwarder
/// daemon connects here to relay inbound connections into the container.
/// Unix only; Windows has no network namespaces and dials TCP directly.
#[cfg(unix)]
pub fn forward_sock_name(container_port: u16) -> String {
    format!("forward-{}.sock", container_port)
}

/// Unix socket for UDP published-port relay (framed datagram bridge).
#[cfg(unix)]
pub fn forward_udp_sock_name(container_port: u16) -> String {
    format!("forward-udp-{}.sock", container_port)
}

#[cfg(unix)]
pub fn bundle_forward_sock_path(bundle_path: &Path, sock_name: &str) -> PathBuf {
    let candidate = bundle_path.join(sock_name);
    if candidate.to_string_lossy().len() < 100 {
        return candidate;
    }
    let cid = bundle_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("ctr");
    let short = &cid[..12.min(cid.len())];
    PathBuf::from(format!("/tmp/bx-{}-{}", short, sock_name))
}

#[cfg(unix)]
pub fn forward_sock_path(bundle_path: &Path, container_port: u16) -> PathBuf {
    bundle_forward_sock_path(bundle_path, &forward_sock_name(container_port))
}

#[cfg(unix)]
pub fn forward_udp_sock_path(bundle_path: &Path, container_port: u16) -> PathBuf {
    bundle_forward_sock_path(bundle_path, &forward_udp_sock_name(container_port))
}

/// Send one UDP datagram to a port inside this network namespace and wait
/// briefly for a reply. Tries the container primary IP first, then
/// loopback, matching the TCP forward helper: services bound to the
/// container address do not answer on 127.0.0.1 and vice versa.
#[cfg(unix)]
fn udp_exchange_in_netns(bundle_path: &Path, port: u16, payload: &[u8]) -> Option<Vec<u8>> {
    use std::net::UdpSocket as StdUdpSocket;
    let primary_ip = std::fs::read_to_string(bundle_path.join("primary_ip.txt"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut targets: Vec<std::net::SocketAddr> = Vec::new();
    if let Some(ip) = &primary_ip {
        if let Ok(addr) = format!("{}:{}", ip, port).parse() {
            targets.push(addr);
        }
    }
    targets.push(std::net::SocketAddr::from(([127, 0, 0, 1], port)));
    for target in targets {
        let Ok(udp) = StdUdpSocket::bind("0.0.0.0:0") else {
            continue;
        };
        let _ = udp.set_read_timeout(Some(std::time::Duration::from_millis(500)));
        if udp.connect(target).is_err() || udp.send(payload).is_err() {
            continue;
        }
        let mut resp = [0u8; 65507];
        if let Ok(resp_n) = udp.recv(&mut resp) {
            return Some(resp[..resp_n].to_vec());
        }
    }
    None
}

/// Runs INSIDE the container's network namespace (call after unsharing
/// CLONE_NEWNET). For each published port, listens on a Unix socket in the
/// bundle dir and bridges connections to the container's localhost.
/// Returns when all listeners fail; normally killed with the container.
/// Unix only; Windows has no network namespaces.
#[cfg(unix)]
pub fn run_forward_helper(bundle_path: &Path, ports: &[crate::network::PortMapping]) -> Result<()> {
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;

    let mut tcp_listeners = Vec::new();
    let mut udp_listeners = Vec::new();
    let mut seen_tcp = std::collections::HashSet::new();
    let mut seen_udp = std::collections::HashSet::new();
    for p in ports {
        if p.protocol.eq_ignore_ascii_case("udp") {
            if !seen_udp.insert(p.container_port) {
                continue;
            }
            let sock_path =
                bundle_forward_sock_path(bundle_path, &forward_udp_sock_name(p.container_port));
            let _ = std::fs::remove_file(&sock_path);
            match UnixListener::bind(&sock_path) {
                Ok(l) => udp_listeners.push((p.container_port, l)),
                Err(e) => eprintln!(
                    "forward helper: cannot bind {}: {:?}",
                    sock_path.display(),
                    e
                ),
            }
        } else {
            if !seen_tcp.insert(p.container_port) {
                continue;
            }
            let sock_path =
                bundle_forward_sock_path(bundle_path, &forward_sock_name(p.container_port));
            let _ = std::fs::remove_file(&sock_path);
            match UnixListener::bind(&sock_path) {
                Ok(l) => tcp_listeners.push((p.container_port, l)),
                Err(e) => eprintln!(
                    "forward helper: cannot bind {}: {:?}",
                    sock_path.display(),
                    e
                ),
            }
        }
    }

    let peer_sock_path = bundle_forward_sock_path(bundle_path, "peer-tcp.sock");
    let _ = std::fs::remove_file(&peer_sock_path);
    let peer_listener = UnixListener::bind(&peer_sock_path).ok();
    let peer_udp_sock_path = bundle_forward_sock_path(bundle_path, "peer-udp.sock");
    let _ = std::fs::remove_file(&peer_udp_sock_path);
    let peer_udp_listener = UnixListener::bind(&peer_udp_sock_path).ok();

    if tcp_listeners.is_empty()
        && udp_listeners.is_empty()
        && peer_listener.is_none()
        && peer_udp_listener.is_none()
    {
        return Ok(());
    }

    let primary_ip = std::fs::read_to_string(bundle_path.join("primary_ip.txt"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut handles = Vec::new();
    if let Some(pl) = peer_listener {
        let primary_ip = primary_ip.clone();
        handles.push(std::thread::spawn(move || {
            for conn in pl.incoming() {
                let mut unix_stream = match conn {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let primary_ip = primary_ip.clone();
                std::thread::spawn(move || {
                    let mut port_buf = [0u8; 2];
                    if unix_stream.read_exact(&mut port_buf).is_err() {
                        return;
                    }
                    let target_port = u16::from_be_bytes(port_buf);
                    let tcp = primary_ip
                        .as_deref()
                        .and_then(|ip| {
                            std::net::TcpStream::connect(format!("{}:{}", ip, target_port)).ok()
                        })
                        .or_else(|| {
                            std::net::TcpStream::connect(format!("127.0.0.1:{}", target_port)).ok()
                        });
                    let Some(mut tcp) = tcp else {
                        let _ = unix_stream.write_all(&[0u8]);
                        return;
                    };
                    let _ = unix_stream.write_all(&[1u8]);
                    let _ = tcp.set_nodelay(true);
                    if let (Ok(mut u2), Ok(mut t2)) = (unix_stream.try_clone(), tcp.try_clone()) {
                        let h = std::thread::spawn(move || {
                            let _ = std::io::copy(&mut u2, &mut t2);
                            let _ = t2.shutdown(std::net::Shutdown::Write);
                        });
                        let _ = std::io::copy(&mut tcp, &mut unix_stream);
                        let _ = unix_stream.shutdown(std::net::Shutdown::Write);
                        let _ = h.join();
                    }
                });
            }
        }));
    }
    if let Some(pl) = peer_udp_listener {
        let bundle_dir = bundle_path.to_path_buf();
        handles.push(std::thread::spawn(move || {
            for conn in pl.incoming() {
                let mut unix_stream = match conn {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let bundle_dir = bundle_dir.clone();
                std::thread::spawn(move || {
                    // Frame: target port (2 bytes), payload length
                    // (2 bytes), payload. Reply: length + payload, with
                    // length 0 when the container does not answer.
                    let mut header = [0u8; 4];
                    if unix_stream.read_exact(&mut header).is_err() {
                        return;
                    }
                    let target_port = u16::from_be_bytes([header[0], header[1]]);
                    let payload_len = u16::from_be_bytes([header[2], header[3]]) as usize;
                    let mut payload = vec![0u8; payload_len];
                    if unix_stream.read_exact(&mut payload).is_err() {
                        return;
                    }
                    if bundle_dir.join("network_disconnected").exists() {
                        let _ = unix_stream.write_all(&0u16.to_be_bytes());
                        return;
                    }
                    let reply = udp_exchange_in_netns(&bundle_dir, target_port, &payload);
                    match reply {
                        Some(resp) => {
                            let _ = unix_stream.write_all(&(resp.len() as u16).to_be_bytes());
                            let _ = unix_stream.write_all(&resp);
                        }
                        None => {
                            let _ = unix_stream.write_all(&0u16.to_be_bytes());
                        }
                    }
                });
            }
        }));
    }
    for (container_port, listener) in tcp_listeners {
        let bundle_dir = bundle_path.to_path_buf();
        handles.push(std::thread::spawn(move || {
            for conn in listener.incoming() {
                let unix_stream = match conn {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let bundle_dir = bundle_dir.clone();
                std::thread::spawn(move || {
                    if bundle_dir.join("network_disconnected").exists() {
                        return;
                    }
                    let cur_primary_ip = std::fs::read_to_string(bundle_dir.join("primary_ip.txt"))
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let tcp = cur_primary_ip
                        .as_deref()
                        .and_then(|ip| {
                            std::net::TcpStream::connect(format!("{}:{}", ip, container_port)).ok()
                        })
                        .or_else(|| {
                            std::net::TcpStream::connect(format!("127.0.0.1:{}", container_port))
                                .ok()
                        });
                    let Some(tcp) = tcp else {
                        return;
                    };
                    let _ = tcp.set_nodelay(true);
                    let mut unix_stream = unix_stream;
                    let mut tcp = tcp;
                    match (unix_stream.try_clone(), tcp.try_clone()) {
                        (Ok(mut u2), Ok(mut t2)) => {
                            let h = std::thread::spawn(move || {
                                let _ = std::io::copy(&mut u2, &mut t2);
                                let _ = t2.shutdown(std::net::Shutdown::Write);
                            });
                            let _ = std::io::copy(&mut tcp, &mut unix_stream);
                            let _ = unix_stream.shutdown(std::net::Shutdown::Write);
                            let _ = h.join();
                        }
                        _ => {}
                    }
                });
            }
        }));
    }

    for (container_port, listener) in udp_listeners {
        let bundle_dir = bundle_path.to_path_buf();
        handles.push(std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut unix_stream = match conn {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let bundle_dir = bundle_dir.clone();
                std::thread::spawn(move || {
                    let mut frame = [0u8; 8 + 65507];
                    let n = match unix_stream.read(&mut frame) {
                        Ok(n) if n >= 8 => n,
                        _ => return,
                    };
                    let payload_len = u16::from_be_bytes([frame[6], frame[7]]) as usize;
                    if 8 + payload_len > n {
                        return;
                    }
                    if bundle_dir.join("network_disconnected").exists() {
                        return;
                    }
                    let Some(resp) = udp_exchange_in_netns(
                        &bundle_dir,
                        container_port,
                        &frame[8..8 + payload_len],
                    ) else {
                        return;
                    };
                    let len_bytes = (resp.len() as u16).to_be_bytes();
                    if unix_stream.write_all(&len_bytes).is_err() {
                        return;
                    }
                    let _ = unix_stream.write_all(&resp);
                });
            }
        }));
    }

    for h in handles {
        let _ = h.join();
    }
    Ok(())
}

/// Persistent port forwarder daemon for a running container bundle.
/// Runs in a background process decoupled from the short-lived CLI process.
pub async fn run_port_forward_daemon(bundle_path: &Path) -> Result<()> {
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let ports_path = bundle_path.join("ports.json");
    if !ports_path.exists() {
        return Ok(());
    }
    let content = std::fs::read_to_string(&ports_path)?;
    let ports: Vec<crate::network::PortMapping> = serde_json::from_str(&content)?;
    if ports.is_empty() {
        return Ok(());
    }

    // Record forwarder PID so container stop/kill/rm can terminate it
    let my_pid = std::process::id();
    let _ = std::fs::write(bundle_path.join("forwarder.pid"), my_pid.to_string());

    // Start all port forwarders (relayed via the in-netns forward helper)
    let forwarders = PortForwardManager::start_forwarding(bundle_path, &ports).await?;

    // Wait until target container exits
    let vm_pid_path = bundle_path.join("vm.pid");
    let cont_pid_path = bundle_path.join("container.pid");

    // Wait a brief moment for container PID file to be written
    let wait_start = std::time::Instant::now();
    while !vm_pid_path.exists()
        && !cont_pid_path.exists()
        && wait_start.elapsed() < std::time::Duration::from_secs(30)
    {
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    }

    loop {
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

        let mut target_pid: Option<i32> = None;
        if let Ok(pid_str) = std::fs::read_to_string(&vm_pid_path) {
            if let Ok(pid) = pid_str.trim().parse::<i32>() {
                target_pid = Some(pid);
            }
        }
        if target_pid.is_none() {
            if let Ok(pid_str) = std::fs::read_to_string(&cont_pid_path) {
                if let Ok(pid) = pid_str.trim().parse::<i32>() {
                    target_pid = Some(pid);
                }
            }
        }

        match target_pid {
            Some(pid) => {
                #[cfg(unix)]
                let alive = unsafe { libc::kill(pid, 0) == 0 };
                #[cfg(windows)]
                let alive = true;
                if !alive {
                    break;
                }
            }
            None => {
                // If PID files were removed (e.g. by stop_container), exit
                break;
            }
        }
    }

    for f in forwarders {
        f.stop();
    }
    let _ = std::fs::remove_file(bundle_path.join("forwarder.pid"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[cfg(all(unix, not(target_os = "macos")))]
    async fn test_rootless_port_forwarder_lifecycle() {
        let host: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let target = std::path::PathBuf::from("/tmp/boxr-test-nonexistent.sock"); // dummy target
        let forwarder = RootlessPortForwarder::new(host, target);
        assert!(forwarder.is_running());
        forwarder.stop();
        assert!(!forwarder.is_running());
    }

    #[test]
    fn test_peer_ipv4_octets_unwraps_ipv4_mapped_ipv6() {
        use std::net::IpAddr;
        // The forwarder binds the IPv6 wildcard, so IPv4 clients arrive
        // mapped; dropping them broke all published UDP forwarding.
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert_eq!(peer_ipv4_octets(mapped), [127, 0, 0, 1]);
        let v4: IpAddr = "192.168.1.20".parse().unwrap();
        assert_eq!(peer_ipv4_octets(v4), [192, 168, 1, 20]);
        let v6: IpAddr = "2001:db8::1".parse().unwrap();
        assert_eq!(peer_ipv4_octets(v6), [0, 0, 0, 0]);
    }

    #[test]
    #[cfg(unix)]
    fn test_udp_exchange_in_netns_round_trip() {
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            let (n, peer) = server.recv_from(&mut buf).unwrap();
            let mut reply = b"echo:".to_vec();
            reply.extend_from_slice(&buf[..n]);
            server.send_to(&reply, peer).unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let reply = udp_exchange_in_netns(dir.path(), port, b"ping").unwrap();
        assert_eq!(reply, b"echo:ping");
        handle.join().unwrap();
        // No listener: no reply, not a hang.
        assert!(udp_exchange_in_netns(dir.path(), port, b"ping").is_none());
    }

    #[tokio::test]
    #[cfg(all(unix, not(target_os = "macos")))]
    async fn test_udp_forwarder_binds_udp_not_tcp() {
        let host_port = {
            let l = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let host_addr: SocketAddr = format!("127.0.0.1:{}", host_port).parse().unwrap();
        let target = std::path::PathBuf::from("/tmp/boxr-udp-test-nonexistent.sock");
        let forwarder = RootlessUdpPortForwarder::new(host_addr, target);
        forwarder.start().await.unwrap();
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        // UDP port must accept datagrams; TCP connect should fail.
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        assert!(udp.send_to(b"ping", host_addr).await.is_ok());
        use tokio::net::TcpStream;
        let tcp = TcpStream::connect(host_addr).await;
        assert!(
            tcp.is_err(),
            "UDP forwarder must not accept TCP connections"
        );
        forwarder.stop();
    }

    #[tokio::test]
    #[cfg(all(unix, not(target_os = "macos")))]
    async fn test_rootless_port_forwarder_unblocks_on_stop() {
        let host: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let target = std::path::PathBuf::from("/tmp/boxr-test-nonexistent.sock");
        let forwarder = RootlessPortForwarder::new(host, target);
        forwarder.start().await.unwrap();
        // Immediately stop; should unblock without any client connection
        forwarder.stop();
        assert!(!forwarder.is_running());
    }

    #[tokio::test]
    async fn test_issue_415_port_forward_daemon_lifecycle() {
        use tempfile::tempdir;
        let dir = tempdir().unwrap();
        let bundle_path = dir.path().to_path_buf();

        let dummy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target_port = dummy_listener.local_addr().unwrap().port();

        // An available host port
        let host_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };

        let ports = vec![crate::network::PortMapping {
            host_ip: Some("127.0.0.1".to_string()),
            host_port,
            container_port: target_port,
            protocol: "tcp".to_string(),
        }];
        let ports_json = serde_json::to_string(&ports).unwrap();
        std::fs::write(bundle_path.join("ports.json"), ports_json).unwrap();

        // Spawn mock target PID
        let mut mock_child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let pid = mock_child.id() as i32;
        std::fs::write(bundle_path.join("vm.pid"), pid.to_string()).unwrap();

        let bpath = bundle_path.clone();
        let daemon_handle = tokio::spawn(async move {
            run_port_forward_daemon(&bpath).await.unwrap();
        });

        // Give daemon a moment to bind and write forwarder.pid
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        assert!(bundle_path.join("forwarder.pid").exists());

        // Connect to published host port
        let connect_res = tokio::net::TcpStream::connect(format!("127.0.0.1:{}", host_port)).await;
        assert!(
            connect_res.is_ok(),
            "Forwarder should be listening on host port"
        );

        // Terminate mock child
        let _ = mock_child.kill();
        let _ = mock_child.wait();

        // Daemon should detect container exit and terminate cleanly
        let _ = tokio::time::timeout(tokio::time::Duration::from_secs(3), daemon_handle).await;
        assert!(!bundle_path.join("forwarder.pid").exists());
    }

    /// End-to-end: host TCP -> forwarder -> helper Unix socket -> container localhost.
    /// The helper runs in the same netns as the test here, so the dummy TCP
    /// echo server on 127.0.0.1 plays the role of the container's localhost.
    #[tokio::test]
    #[cfg(all(unix, not(target_os = "macos")))]
    async fn test_forward_helper_bridges_into_container_netns() {
        use tempfile::tempdir;
        let dir = tempdir().unwrap();
        let bundle_path = dir.path().to_path_buf();

        // Dummy "container" service: echo server on localhost.
        let svc_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let svc_port = svc_listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for conn in svc_listener.incoming() {
                if let Ok(mut s) = conn {
                    std::thread::spawn(move || {
                        use std::io::{Read, Write};
                        let mut buf = [0u8; 64];
                        if let Ok(n) = s.read(&mut buf) {
                            let _ = s.write_all(&buf[..n]);
                        }
                    });
                }
            }
        });

        // Grab an ephemeral host port for the forwarder.
        let host_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };

        let ports = vec![crate::network::PortMapping {
            host_ip: Some("127.0.0.1".to_string()),
            host_port,
            container_port: svc_port,
            protocol: "tcp".to_string(),
        }];

        // Start the in-netns helper in the background.
        let helper_bundle = bundle_path.clone();
        let helper_ports = ports.clone();
        std::thread::spawn(move || {
            let _ = run_forward_helper(&helper_bundle, &helper_ports);
        });

        // Wait for the helper's Unix socket to appear.
        let sock_path = bundle_path.join(forward_sock_name(svc_port));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !sock_path.exists() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            sock_path.exists(),
            "forward helper did not create its socket"
        );

        // Start the host-side forwarder via the manager (as the daemon does).
        let _forwarders = PortForwardManager::start_forwarding(&bundle_path, &ports)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Data sent to the published host port must come back from the echo server.
        let mut stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{}", host_port))
            .await
            .expect("could not connect to forwarded host port");
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        stream.write_all(b"hello-boxr").await.unwrap();
        let mut buf = [0u8; 10];
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), stream.read(&mut buf))
            .await
            .expect("timed out waiting for echo")
            .expect("failed to read echo");
        assert_eq!(&buf[..n], b"hello-boxr");
    }
}
