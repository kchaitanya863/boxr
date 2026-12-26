//! Host-side TCP relay for embedded usernet (TAP worker cannot setns into host net).
//!
//! Started from the trampoline (host network namespace). TAP workers open one Unix
//! connection per outbound flow and exchange length-framed payloads.

use anyhow::{Context, Result, anyhow};
use std::fs;
#[cfg(unix)]
use std::io::{BufRead, BufReader, Read, Write};
use std::net::Ipv4Addr;
#[cfg(unix)]
use std::net::TcpStream;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
pub type RelayStream = UnixStream;
#[cfg(not(unix))]
pub type RelayStream = std::net::TcpStream;

pub fn relay_socket_path(bundle_path: &Path) -> std::path::PathBuf {
    let candidate = bundle_path.join("usernet-relay.sock");
    if candidate.to_string_lossy().len() < 100 {
        return candidate;
    }
    let cid = bundle_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("ctr");
    let short = &cid[..12.min(cid.len())];
    std::path::PathBuf::from(format!("/tmp/bx-relay-{}.sock", short))
}

pub fn peer_socket_path(bundle_path: &Path) -> std::path::PathBuf {
    let candidate = bundle_path.join("usernet-peer.sock");
    if candidate.to_string_lossy().len() < 100 {
        return candidate;
    }
    let cid = bundle_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("ctr");
    let short = &cid[..12.min(cid.len())];
    std::path::PathBuf::from(format!("/tmp/bx-peer-{}.sock", short))
}

/// Spawn a background thread inside the container's network namespace that accepts
/// connections from peer containers on the same custom network and relays them to
/// `127.0.0.1:<port>` inside this container's network namespace.
#[cfg(unix)]
pub fn spawn_in_netns_peer_listener(bundle_path: &Path) {
    let sock_path = peer_socket_path(bundle_path);
    let _ = fs::remove_file(&sock_path);
    let Ok(listener) = UnixListener::bind(&sock_path) else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o666));
    }
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut unix) = conn else {
                break;
            };
            std::thread::spawn(move || {
                let mut port_bytes = [0u8; 2];
                if unix.read_exact(&mut port_bytes).is_err() {
                    return;
                }
                let port = u16::from_be_bytes(port_bytes);
                let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
                let Ok(mut tcp) = TcpStream::connect_timeout(&addr, Duration::from_secs(2)) else {
                    let _ = unix.write_all(&[0]);
                    return;
                };
                let _ = tcp.set_nodelay(true);
                if unix.write_all(&[1]).is_err() {
                    return;
                }
                let (Ok(mut u2), Ok(mut t2)) = (unix.try_clone(), tcp.try_clone()) else {
                    return;
                };
                let h = std::thread::spawn(move || {
                    let _ = std::io::copy(&mut u2, &mut t2);
                    let _ = t2.shutdown(std::net::Shutdown::Write);
                });
                let _ = std::io::copy(&mut tcp, &mut unix);
                let _ = unix.shutdown(std::net::Shutdown::Write);
                let _ = h.join();
            });
        }
    });
}

#[cfg(not(unix))]
pub fn spawn_in_netns_peer_listener(_bundle_path: &Path) {}

/// Fork a relay child that serves `bundle/usernet-relay.sock`. Returns child PID.
#[cfg(target_os = "linux")]
pub fn spawn_host_relay(bundle_path: &Path) -> Result<i32> {
    let sock_path = relay_socket_path(bundle_path);
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("bind usernet relay at {}", sock_path.display()))?;
    listener
        .set_nonblocking(false)
        .context("relay listener nonblocking")?;
    let bundle_owned = bundle_path.to_path_buf();

    match unsafe { nix::unistd::fork() }? {
        nix::unistd::ForkResult::Parent { child } => Ok(child.as_raw()),
        nix::unistd::ForkResult::Child => {
            unsafe {
                libc::signal(libc::SIGPIPE, libc::SIG_IGN);
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
                if devnull >= 0 {
                    libc::dup2(devnull, libc::STDIN_FILENO);
                    libc::dup2(devnull, libc::STDOUT_FILENO);
                    libc::dup2(devnull, libc::STDERR_FILENO);
                    if devnull > 2 {
                        libc::close(devnull);
                    }
                }
            }
            let _ = run_relay_server(listener, &bundle_owned);
            std::process::exit(0);
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn spawn_host_relay(_bundle_path: &Path) -> Result<i32> {
    anyhow::bail!("usernet relay is only supported on Linux")
}

#[cfg(unix)]
fn run_relay_server(listener: UnixListener, bundle_path: &Path) -> Result<()> {
    for conn in listener.incoming() {
        let mut unix = match conn {
            Ok(s) => s,
            Err(_) => break,
        };
        let b_path = bundle_path.to_path_buf();
        std::thread::spawn(move || {
            if let Err(e) = dispatch_client(&mut unix, &b_path) {
                let _ = writeln!(unix, "ERR {}", e);
            }
        });
    }
    Ok(())
}

#[cfg(unix)]
fn dispatch_client(unix: &mut UnixStream, bundle_path: &Path) -> Result<()> {
    let mut reader = BufReader::new(unix.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let line = line.trim();
    if line.starts_with("DNSUDP ") {
        let internal = !super::engine::read_internal_subnets(bundle_path).is_empty();
        let len_s = line
            .strip_prefix("DNSUDP ")
            .ok_or_else(|| anyhow!("bad DNSUDP"))?;
        let len: usize = len_s.parse().context("bad DNSUDP length")?;
        let mut query = vec![0u8; len];
        reader.read_exact(&mut query)?;
        let reply = if let Some(r) = try_resolve_aardvark_dns(&query, bundle_path) {
            r
        } else if let Some(synth) = try_answer_dns_from_bundle_hosts(bundle_path, &query) {
            synth
        } else if internal {
            // Internal networks resolve peer names only; external DNS
            // forwarding would leak queries and enable external access.
            return Err(anyhow!("external DNS is disabled on an internal network"));
        } else {
            forward_dns_on_host(bundle_path, &query)?
        };
        writeln!(unix, "DATA {}", reply.len())?;
        unix.write_all(&reply)?;
        unix.flush()?;
        return Ok(());
    }
    if let Some(rest) = line.strip_prefix("UDP ") {
        return serve_udp_datagram(unix, &mut reader, rest, bundle_path);
    }
    let rest = line
        .strip_prefix("CONNECT ")
        .ok_or_else(|| anyhow!("expected CONNECT, DNSUDP, or UDP"))?;
    serve_tcp_flow(unix, rest, bundle_path)
}

fn parse_dns_qname(pkt: &[u8], start: usize) -> Option<(String, usize)> {
    let mut pos = start;
    let mut labels = Vec::new();
    while pos < pkt.len() {
        let len = pkt[pos] as usize;
        pos += 1;
        if len == 0 {
            return Some((labels.join("."), pos));
        }
        if (len & 0xc0) != 0 {
            return None;
        }
        if pos + len > pkt.len() {
            return None;
        }
        let s = std::str::from_utf8(&pkt[pos..pos + len]).ok()?;
        labels.push(s.to_string());
        pos += len;
    }
    None
}

fn encode_dns_name(name: &str, out: &mut Vec<u8>) {
    for label in name
        .trim_end_matches('.')
        .split('.')
        .filter(|s| !s.is_empty())
    {
        let bytes = label.as_bytes();
        let l = bytes.len().min(63);
        out.push(l as u8);
        out.extend_from_slice(&bytes[..l]);
    }
    out.push(0);
}

pub fn try_resolve_aardvark_dns(query: &[u8], bundle_path: &Path) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }
    let qdcount = u16::from_be_bytes([query[4], query[5]]);
    if qdcount == 0 {
        return None;
    }
    let (qname, qend) = parse_dns_qname(query, 12)?;
    if qend + 4 > query.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([query[qend], query[qend + 1]]);
    let qclass = u16::from_be_bytes([query[qend + 2], query[qend + 3]]);
    if qclass != 1 {
        return None;
    }

    let container_id = bundle_path.file_name()?.to_str()?;
    let home = bundle_path.parent()?.parent()?;
    let net_store = crate::network::NetworkStore::with_home(home.to_path_buf());
    let c_store = crate::storage::ContainerStore::with_home(home.to_path_buf());
    let pod_store = crate::pod::PodStore::with_home(home.to_path_buf());
    let all_nets = net_store.list();
    let caller_nets: Vec<&crate::network::NetworkRecord> = all_nets
        .iter()
        .filter(|n| {
            n.name != crate::network::NetworkStore::DEFAULT_NETWORK
                && n.name != "podman"
                && !n.disable_dns
                && n.containers.contains_key(container_id)
        })
        .collect();
    if caller_nets.is_empty() {
        return None;
    }

    let qname_clean = qname.trim_end_matches('.').to_ascii_lowercase();
    let question_slice = &query[12..qend + 4];

    // PTR reverse lookup (qtype == 12)
    if qtype == 12 {
        if let Some(ip_rev) = qname_clean.strip_suffix(".in-addr.arpa") {
            let octs: Vec<&str> = ip_rev.split('.').collect();
            if octs.len() == 4 {
                let target_ip = format!("{}.{}.{}.{}", octs[3], octs[2], octs[1], octs[0]);
                for net in &caller_nets {
                    for (cid, ep) in &net.containers {
                        if ep.ipv4_address == target_ip {
                            let short_id = &cid[..12.min(cid.len())];
                            let ptr_names = vec![ep.container_name.clone(), short_id.to_string()];
                            let mut resp = Vec::with_capacity(128);
                            resp.extend_from_slice(&query[0..2]); // ID
                            resp.extend_from_slice(&[0x85, 0x80]); // QR=1, AA=1, RD=1, RA=1
                            resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
                            resp.extend_from_slice(&(ptr_names.len() as u16).to_be_bytes()); // ANCOUNT
                            resp.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
                            resp.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
                            resp.extend_from_slice(question_slice);
                            for pname in ptr_names {
                                resp.extend_from_slice(&[0xc0, 0x0c]); // Pointer to qname
                                resp.extend_from_slice(&12u16.to_be_bytes()); // TYPE PTR
                                resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS IN
                                resp.extend_from_slice(&60u32.to_be_bytes()); // TTL
                                let mut rdata = Vec::new();
                                encode_dns_name(&pname, &mut rdata);
                                resp.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
                                resp.extend_from_slice(&rdata);
                            }
                            return Some(resp);
                        }
                    }
                }
            }
        }
        return None;
    }

    // A / AAAA lookup on container names / short IDs / aliases / hostnames / pods
    let pods = pod_store.list();
    let mut matched_ips: Vec<Ipv4Addr> = Vec::new();
    for net in &caller_nets {
        let lookup_key = qname_clean
            .strip_suffix(&format!(".{}", net.name.to_ascii_lowercase()))
            .or_else(|| qname_clean.strip_suffix(".dns.podman"))
            .unwrap_or(&qname_clean);
        for (cid, ep) in &net.containers {
            let c_rec = c_store.find(cid);
            let is_running = c_rec
                .as_ref()
                .is_some_and(|c| matches!(c.status, crate::storage::ContainerStatus::Running));
            if !is_running && cid != container_id {
                continue;
            }
            let short_id = &cid[..12.min(cid.len())];
            let mut name_match = ep.container_name.eq_ignore_ascii_case(lookup_key)
                || short_id.eq_ignore_ascii_case(lookup_key)
                || cid.eq_ignore_ascii_case(lookup_key)
                || ep
                    .aliases
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(lookup_key));
            if !name_match {
                if let Some(c) = &c_rec {
                    let cfg_path = std::path::PathBuf::from(&c.bundle_path).join("config.json");
                    if let Ok(raw) = fs::read_to_string(cfg_path) {
                        if let Ok(sp) = serde_json::from_str::<crate::oci::runtime::Spec>(&raw) {
                            if sp
                                .hostname
                                .as_deref()
                                .is_some_and(|h| h.eq_ignore_ascii_case(lookup_key))
                            {
                                name_match = true;
                            }
                        }
                    }
                }
            }
            if !name_match {
                for p in &pods {
                    let infra_name = pod_store.infra_name(p);
                    if p.infra_container_id == *cid || infra_name == ep.container_name {
                        if p.name.eq_ignore_ascii_case(lookup_key)
                            || p.hostname
                                .as_deref()
                                .is_some_and(|h| h.eq_ignore_ascii_case(lookup_key))
                        {
                            name_match = true;
                            break;
                        }
                    }
                }
            }
            if name_match {
                if let Ok(ipv4) = ep.ipv4_address.parse::<Ipv4Addr>() {
                    if !matched_ips.contains(&ipv4) {
                        matched_ips.push(ipv4);
                    }
                }
            }
        }
    }

    if !matched_ips.is_empty() {
        let mut resp = Vec::with_capacity(128);
        resp.extend_from_slice(&query[0..2]); // ID
        resp.extend_from_slice(&[0x85, 0x80]); // QR=1, AA=1, RD=1, RA=1, RCODE=0
        resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
        if qtype == 1 {
            resp.extend_from_slice(&(matched_ips.len() as u16).to_be_bytes()); // ANCOUNT
        } else {
            resp.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT=0 for AAAA when IPv4 matched
        }
        resp.extend_from_slice(&0u16.to_be_bytes());
        resp.extend_from_slice(&0u16.to_be_bytes());
        resp.extend_from_slice(question_slice);
        if qtype == 1 {
            for ip in matched_ips {
                resp.extend_from_slice(&[0xc0, 0x0c]); // Name pointer
                resp.extend_from_slice(&1u16.to_be_bytes()); // TYPE A
                resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS IN
                resp.extend_from_slice(&60u32.to_be_bytes()); // TTL
                resp.extend_from_slice(&4u16.to_be_bytes()); // RDLENGTH
                resp.extend_from_slice(&ip.octets());
            }
        }
        return Some(resp);
    }

    // Single-label name or .dns.podman not found in caller's networks -> return NXDOMAIN immediately
    if !qname_clean.contains('.') || qname_clean.ends_with(".dns.podman") {
        let mut resp = Vec::with_capacity(64);
        resp.extend_from_slice(&query[0..2]); // ID
        resp.extend_from_slice(&[0x85, 0x83]); // QR=1, RCODE=3 (NXDOMAIN)
        resp.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
        resp.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
        resp.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
        resp.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
        resp.extend_from_slice(question_slice);
        return Some(resp);
    }

    None
}

/// Run an in-netns UDP/TCP port 53 DNS server bound to `bind_ip:53` (or `0.0.0.0:53`)
/// that delegates queries to the host relay (`dns_via_relay`).
pub fn run_in_netns_dns_server(bundle_path: &Path, bind_ip: Ipv4Addr) {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
    }
    let udp_sock = std::net::UdpSocket::bind((bind_ip, 53))
        .or_else(|_| std::net::UdpSocket::bind(("0.0.0.0", 53)));
    let Ok(sock) = udp_sock else {
        return;
    };
    let mut buf = [0u8; 4096];
    while let Ok((len, peer)) = sock.recv_from(&mut buf) {
        let query = &buf[..len];
        if let Some(reply) = try_resolve_aardvark_dns(query, bundle_path)
            .or_else(|| dns_via_relay(bundle_path, query).ok())
        {
            let _ = sock.send_to(&reply, peer);
        }
    }
}

fn parse_dns_question(query: &[u8]) -> Option<(String, u16, usize)> {
    if query.len() < 17 {
        return None;
    }
    let mut pos = 12usize;
    let mut labels = Vec::new();
    loop {
        if pos >= query.len() {
            return None;
        }
        let len = query[pos] as usize;
        pos += 1;
        if len == 0 {
            break;
        }
        if (len & 0xc0) != 0 || pos + len > query.len() {
            return None;
        }
        let label = String::from_utf8_lossy(&query[pos..pos + len]).to_ascii_lowercase();
        labels.push(label);
        pos += len;
    }
    if pos + 4 > query.len() {
        return None;
    }
    let qtype = u16::from_be_bytes([query[pos], query[pos + 1]]);
    Some((labels.join("."), qtype, pos + 4))
}

fn build_dns_a_response(query: &[u8], question_end: usize, ip: Ipv4Addr) -> Vec<u8> {
    let mut resp = Vec::with_capacity(question_end + 16);
    resp.extend_from_slice(&query[0..2]); // Transaction ID
    resp.extend_from_slice(&[0x81, 0x80]); // Standard query response, NoError
    resp.extend_from_slice(&[0x00, 0x01]); // QDCOUNT = 1
    resp.extend_from_slice(&[0x00, 0x01]); // ANCOUNT = 1
    resp.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // NSCOUNT, ARCOUNT
    resp.extend_from_slice(&query[12..question_end]);
    resp.extend_from_slice(&[0xc0, 0x0c]); // Pointer to QNAME at offset 12
    resp.extend_from_slice(&[0x00, 0x01]); // TYPE A
    resp.extend_from_slice(&[0x00, 0x01]); // CLASS IN
    resp.extend_from_slice(&60u32.to_be_bytes()); // TTL = 60s
    resp.extend_from_slice(&4u16.to_be_bytes()); // RDLENGTH = 4
    resp.extend_from_slice(&ip.octets());
    resp
}

fn build_dns_empty_or_nxdomain(query: &[u8], question_end: usize, nxdomain: bool) -> Vec<u8> {
    let mut resp = Vec::with_capacity(question_end);
    resp.extend_from_slice(&query[0..2]);
    let rcode = if nxdomain { 0x83 } else { 0x80 };
    resp.extend_from_slice(&[0x81, rcode]);
    resp.extend_from_slice(&[0x00, 0x01]); // QDCOUNT = 1
    resp.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    resp.extend_from_slice(&query[12..question_end]);
    resp
}

fn forward_dns_on_host(bundle_path: &Path, query: &[u8]) -> Result<Vec<u8>> {
    use std::net::UdpSocket;

    let home = bundle_path
        .parent()
        .and_then(|p| p.parent())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(crate::storage::boxr_home);
    let self_cid = bundle_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let net_store = crate::network::NetworkStore::with_home(home.clone());
    let c_store = crate::storage::ContainerStore::with_home(home.clone());
    let pod_store = crate::pod::PodStore::with_home(home.clone());

    let connected_nets: Vec<crate::network::NetworkRecord> = net_store
        .list()
        .into_iter()
        .filter(|n| {
            n.name != crate::network::NetworkStore::DEFAULT_NETWORK
                && n.name != "podman"
                && !n.disable_dns
                && n.containers.contains_key(self_cid)
        })
        .collect();

    if let Some((qname, qtype, question_end)) = parse_dns_question(query) {
        let q_clean = qname
            .trim_end_matches('.')
            .strip_suffix(".dns.podman")
            .unwrap_or_else(|| qname.trim_end_matches('.'));
        let is_local_domain = !qname.contains('.') || qname.ends_with(".dns.podman");

        if !connected_nets.is_empty() {
            let pods = pod_store.list();
            for net in &connected_nets {
                for (cid, ep) in &net.containers {
                    let c_rec = c_store.find(cid);
                    let is_running = c_rec.as_ref().is_some_and(|c| {
                        matches!(c.status, crate::storage::ContainerStatus::Running)
                    });
                    if !is_running && cid != self_cid {
                        continue;
                    }
                    let mut matched = ep.container_name.eq_ignore_ascii_case(q_clean)
                        || (q_clean.len() >= 6 && cid.starts_with(q_clean));
                    if !matched {
                        if let Some(c) = &c_rec {
                            let cfg_path =
                                std::path::PathBuf::from(&c.bundle_path).join("config.json");
                            if let Ok(raw) = fs::read_to_string(cfg_path) {
                                if let Ok(sp) =
                                    serde_json::from_str::<crate::oci::runtime::Spec>(&raw)
                                {
                                    if sp
                                        .hostname
                                        .as_deref()
                                        .is_some_and(|h| h.eq_ignore_ascii_case(q_clean))
                                    {
                                        matched = true;
                                    }
                                }
                            }
                        }
                    }
                    if !matched {
                        for p in &pods {
                            let infra_name = pod_store.infra_name(p);
                            if p.infra_container_id == *cid || infra_name == ep.container_name {
                                if p.name.eq_ignore_ascii_case(q_clean)
                                    || p.hostname
                                        .as_deref()
                                        .is_some_and(|h| h.eq_ignore_ascii_case(q_clean))
                                {
                                    matched = true;
                                    break;
                                }
                            }
                        }
                    }
                    if matched {
                        if let Ok(ip) = ep.ipv4_address.parse::<Ipv4Addr>() {
                            if qtype == 1 {
                                return Ok(build_dns_a_response(query, question_end, ip));
                            } else {
                                return Ok(build_dns_empty_or_nxdomain(query, question_end, false));
                            }
                        }
                    }
                }
            }
            if is_local_domain {
                return Ok(build_dns_empty_or_nxdomain(query, question_end, true));
            }
        }
    }

    let mut custom_dns_servers: Vec<String> = fs::read_to_string(bundle_path.join("dns.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s != "none" && !s.trim().is_empty())
        .collect();
    for srv in connected_nets
        .iter()
        .flat_map(|n| n.dns_servers.iter().cloned())
    {
        if !custom_dns_servers.contains(&srv) {
            custom_dns_servers.push(srv);
        }
    }

    let socket = UdpSocket::bind("0.0.0.0:0").context("bind DNS UDP")?;
    if !custom_dns_servers.is_empty() {
        socket.set_read_timeout(Some(Duration::from_millis(200)))?;
        for srv in &custom_dns_servers {
            let target = if srv.contains(':') {
                srv.clone()
            } else {
                format!("{}:53", srv.trim())
            };
            if socket.send_to(query, &target).is_ok() {
                let mut buf = [0u8; 4096];
                if let Ok((len, _)) = socket.recv_from(&mut buf) {
                    return Ok(buf[..len].to_vec());
                }
            }
        }
        return Err(anyhow!("Custom network DNS upstream timeout"));
    }

    socket.set_read_timeout(Some(Duration::from_millis(800)))?;
    for target in ["127.0.0.53:53", "1.1.1.1:53", "8.8.8.8:53"] {
        if socket.send_to(query, target).is_ok() {
            let mut buf = [0u8; 4096];
            if let Ok((len, _)) = socket.recv_from(&mut buf) {
                return Ok(buf[..len].to_vec());
            }
        }
    }
    Err(anyhow!("DNS upstream timeout"))
}

fn try_answer_dns_from_bundle_hosts(bundle_path: &Path, query: &[u8]) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }
    let qdcount = u16::from_be_bytes([query[4], query[5]]);
    if qdcount == 0 {
        return None;
    }
    let mut idx = 12usize;
    let mut labels = Vec::new();
    while idx < query.len() {
        let len = query[idx] as usize;
        idx += 1;
        if len == 0 {
            break;
        }
        if idx + len > query.len() {
            return None;
        }
        labels.push(String::from_utf8_lossy(&query[idx..idx + len]).to_lowercase());
        idx += len;
    }
    if idx + 4 > query.len() || labels.is_empty() {
        return None;
    }
    let qtype = u16::from_be_bytes([query[idx], query[idx + 1]]);
    let qclass = u16::from_be_bytes([query[idx + 2], query[idx + 3]]);
    if qclass != 1 {
        return None;
    }
    let qend = idx + 4;
    let qname = labels.join(".");
    let stripped = qname
        .strip_suffix(".dns.podman")
        .unwrap_or(&qname)
        .to_string();

    let mut candidate_hosts_files = vec![bundle_path.join("hosts")];
    if let Some(containers_dir) = bundle_path.parent() {
        if let Ok(entries) = fs::read_dir(containers_dir) {
            for e in entries.flatten() {
                let hp = e.path().join("hosts");
                if hp.is_file() && !candidate_hosts_files.contains(&hp) {
                    candidate_hosts_files.push(hp);
                }
            }
        }
    }
    let mut matched_v4: Option<Ipv4Addr> = None;
    for hp in candidate_hosts_files {
        let Ok(content) = fs::read_to_string(&hp) else {
            continue;
        };
        for line in content.lines() {
            let clean = line.split('#').next().unwrap_or("").trim();
            if clean.is_empty() {
                continue;
            }
            let mut parts = clean.split_whitespace();
            let Some(ip_tok) = parts.next() else {
                continue;
            };
            let Ok(v4) = ip_tok.parse::<Ipv4Addr>() else {
                continue;
            };
            if v4.is_loopback() {
                continue;
            }
            for host_tok in parts {
                let ht = host_tok.to_lowercase();
                if ht == qname || ht == stripped {
                    matched_v4 = Some(v4);
                    break;
                }
            }
            if matched_v4.is_some() {
                break;
            }
        }
        if matched_v4.is_some() {
            break;
        }
    }
    let v4 = matched_v4?;
    let mut resp = Vec::with_capacity(qend + 16);
    resp.extend_from_slice(&query[0..2]); // ID
    resp.extend_from_slice(&[0x81, 0x80]); // QR=1, RD=1, RA=1, RCODE=0
    resp.extend_from_slice(&[0x00, 0x01]); // QDCOUNT=1
    if qtype == 1 {
        resp.extend_from_slice(&[0x00, 0x01]); // ANCOUNT=1
    } else {
        resp.extend_from_slice(&[0x00, 0x00]); // ANCOUNT=0 (e.g. AAAA query -> NODATA)
    }
    resp.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]); // NSCOUNT=0, ARCOUNT=0
    resp.extend_from_slice(&query[12..qend]); // Question section
    if qtype == 1 {
        resp.extend_from_slice(&[0xc0, 0x0c]); // Name pointer to offset 12
        resp.extend_from_slice(&1u16.to_be_bytes()); // TYPE A
        resp.extend_from_slice(&1u16.to_be_bytes()); // CLASS IN
        resp.extend_from_slice(&60u32.to_be_bytes()); // TTL 60s
        resp.extend_from_slice(&4u16.to_be_bytes()); // RDLENGTH 4
        resp.extend_from_slice(&v4.octets());
    }
    Some(resp)
}

#[cfg(unix)]
fn connect_peer_bundle_sock(peer_bundle: &Path, port: u16) -> Option<UnixStream> {
    let sock_cand = peer_bundle.join("peer-tcp.sock");
    let sock_path = if sock_cand.exists() {
        sock_cand
    } else {
        let cid = peer_bundle.file_name()?.to_str()?;
        let short = &cid[..12.min(cid.len())];
        std::path::PathBuf::from(format!("/tmp/bx-{}-peer-tcp.sock", short))
    };
    let mut s = UnixStream::connect(&sock_path).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(10)));
    s.write_all(&port.to_be_bytes()).ok()?;
    s.flush().ok()?;
    let mut status = [0u8; 1];
    s.read_exact(&mut status).ok()?;
    if status[0] == 1 {
        return Some(s);
    }
    None
}

/// Find the bundle directory of the peer container that owns `ip`, by
/// scanning sibling bundles and then the network store.
#[cfg(unix)]
fn find_peer_bundle(bundle_path: &Path, ip: Ipv4Addr) -> Option<std::path::PathBuf> {
    let ip_str = ip.to_string();
    if let Some(containers_dir) = bundle_path.parent() {
        if let Ok(entries) = fs::read_dir(containers_dir) {
            for entry in entries.flatten() {
                let peer_bundle = entry.path();
                if !peer_bundle.is_dir() || peer_bundle == bundle_path {
                    continue;
                }
                let mut matches_ip = false;
                if let Ok(p_ip) = fs::read_to_string(peer_bundle.join("primary_ip.txt")) {
                    if p_ip.trim() == ip_str {
                        matches_ip = true;
                    }
                }
                if !matches_ip {
                    if let Ok(ifaces_raw) =
                        fs::read_to_string(peer_bundle.join("network_interfaces.json"))
                    {
                        if let Ok(ifaces) =
                            serde_json::from_str::<Vec<(String, String, String)>>(&ifaces_raw)
                        {
                            if ifaces
                                .iter()
                                .any(|(_, cidr, _)| cidr.split('/').next().unwrap_or("") == ip_str)
                            {
                                matches_ip = true;
                            }
                        }
                    }
                }
                if matches_ip {
                    return Some(peer_bundle);
                }
            }
        }
    }
    let home = bundle_path.parent()?.parent()?;
    let net_store = crate::network::NetworkStore::new();
    let net_store_home = crate::network::NetworkStore::with_home(home.to_path_buf());
    let c_store = crate::storage::ContainerStore::with_home(home.to_path_buf());
    let mut all_nets = net_store.list();
    for n in net_store_home.list() {
        if !all_nets.iter().any(|existing| existing.name == n.name) {
            all_nets.push(n);
        }
    }
    for net in all_nets {
        for (cid, ep) in &net.containers {
            if ep.ipv4_address == ip_str
                || ep
                    .ips
                    .iter()
                    .any(|(assigned_ip, _, _)| assigned_ip == &ip_str)
            {
                if let Some(peer) = c_store
                    .find(cid)
                    .or_else(|| c_store.find(&ep.container_name))
                {
                    return Some(std::path::PathBuf::from(&peer.bundle_path));
                }
            }
        }
    }
    None
}

/// Exchange one UDP datagram with a peer container through its in-netns
/// peer-udp helper. Returns the reply payload, or None when the peer does
/// not answer.
#[cfg(unix)]
fn udp_exchange_with_peer(peer_bundle: &Path, port: u16, payload: &[u8]) -> Option<Vec<u8>> {
    let sock_cand = peer_bundle.join("peer-udp.sock");
    let sock_path = if sock_cand.exists() {
        sock_cand
    } else {
        let cid = peer_bundle.file_name()?.to_str()?;
        let short = &cid[..12.min(cid.len())];
        std::path::PathBuf::from(format!("/tmp/bx-{}-peer-udp.sock", short))
    };
    let mut s = UnixStream::connect(&sock_path).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    s.write_all(&port.to_be_bytes()).ok()?;
    s.write_all(&(payload.len() as u16).to_be_bytes()).ok()?;
    s.write_all(payload).ok()?;
    s.flush().ok()?;
    let mut len_bytes = [0u8; 2];
    s.read_exact(&mut len_bytes).ok()?;
    let resp_len = u16::from_be_bytes(len_bytes) as usize;
    if resp_len == 0 {
        return None;
    }
    let mut resp = vec![0u8; resp_len];
    s.read_exact(&mut resp).ok()?;
    Some(resp)
}

/// Serve one generic UDP datagram from the TAP engine: peer containers are
/// reached through their peer-udp helper, external addresses directly from
/// the host network namespace, and internal networks get no external route.
#[cfg(unix)]
fn serve_udp_datagram(
    unix: &mut UnixStream,
    reader: &mut BufReader<UnixStream>,
    rest: &str,
    bundle_path: &Path,
) -> Result<()> {
    let mut parts = rest.split_whitespace();
    let ip: Ipv4Addr = parts
        .next()
        .ok_or_else(|| anyhow!("bad UDP line"))?
        .parse()
        .context("bad UDP ip")?;
    let port: u16 = parts
        .next()
        .ok_or_else(|| anyhow!("bad UDP line"))?
        .parse()
        .context("bad UDP port")?;
    let len: usize = parts
        .next()
        .ok_or_else(|| anyhow!("bad UDP line"))?
        .parse()
        .context("bad UDP length")?;
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;

    let reply = if let Some(peer_bundle) = find_peer_bundle(bundle_path, ip) {
        udp_exchange_with_peer(&peer_bundle, port, &payload)
    } else if !super::engine::read_internal_subnets(bundle_path).is_empty() {
        return Err(anyhow!(
            "external access is disabled on an internal network: {}:{}",
            ip,
            port
        ));
    } else {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").context("bind UDP relay")?;
        let _ = socket.set_read_timeout(Some(Duration::from_millis(1000)));
        socket
            .send_to(&payload, std::net::SocketAddr::from((ip, port)))
            .context("send UDP relay")?;
        let mut buf = [0u8; 65507];
        socket
            .recv_from(&mut buf)
            .ok()
            .map(|(n, _)| buf[..n].to_vec())
    };
    match reply {
        Some(reply) => {
            writeln!(unix, "DATA {}", reply.len())?;
            unix.write_all(&reply)?;
            unix.flush()?;
            Ok(())
        }
        None => Err(anyhow!("no UDP reply from {}:{}", ip, port)),
    }
}

#[cfg(unix)]
fn try_connect_peer_container(bundle_path: &Path, ip: Ipv4Addr, port: u16) -> Option<UnixStream> {
    let ip_str = ip.to_string();
    if let Some(containers_dir) = bundle_path.parent() {
        if let Ok(entries) = fs::read_dir(containers_dir) {
            for entry in entries.flatten() {
                let peer_bundle = entry.path();
                if !peer_bundle.is_dir() {
                    continue;
                }
                let mut matches_ip = false;
                if let Ok(p_ip) = fs::read_to_string(peer_bundle.join("primary_ip.txt")) {
                    if p_ip.trim() == ip_str {
                        matches_ip = true;
                    }
                }
                if !matches_ip {
                    if let Ok(ifaces_raw) =
                        fs::read_to_string(peer_bundle.join("network_interfaces.json"))
                    {
                        if let Ok(ifaces) =
                            serde_json::from_str::<Vec<(String, String, String)>>(&ifaces_raw)
                        {
                            if ifaces
                                .iter()
                                .any(|(_, cidr, _)| cidr.split('/').next().unwrap_or("") == ip_str)
                            {
                                matches_ip = true;
                            }
                        }
                    }
                }
                if matches_ip {
                    if let Some(s) = connect_peer_bundle_sock(&peer_bundle, port) {
                        return Some(s);
                    }
                }
            }
        }
    }
    let home = bundle_path.parent()?.parent()?;
    let net_store = crate::network::NetworkStore::new();
    let net_store_home = crate::network::NetworkStore::with_home(home.to_path_buf());
    let c_store = crate::storage::ContainerStore::with_home(home.to_path_buf());
    let mut all_nets = net_store.list();
    for n in net_store_home.list() {
        if !all_nets.iter().any(|existing| existing.name == n.name) {
            all_nets.push(n);
        }
    }
    for net in all_nets {
        for (cid, ep) in &net.containers {
            if ep.ipv4_address == ip_str {
                let peer = c_store
                    .find(cid)
                    .or_else(|| c_store.find(&ep.container_name))?;
                let peer_bundle = std::path::PathBuf::from(&peer.bundle_path);
                if let Some(s) = connect_peer_bundle_sock(&peer_bundle, port) {
                    return Some(s);
                }
            }
        }
    }
    None
}

#[cfg(unix)]
fn serve_tcp_flow(unix: &mut UnixStream, rest: &str, bundle_path: &Path) -> Result<()> {
    let (ip_s, port_s) = rest
        .split_once(' ')
        .ok_or_else(|| anyhow!("bad CONNECT line"))?;
    let ip: Ipv4Addr = ip_s.parse().context("bad ip")?;
    let port: u16 = port_s.parse().context("bad port")?;

    // Check if target IP belongs to a peer container in networks.json
    let home = bundle_path
        .parent()
        .and_then(|p| p.parent())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(crate::storage::boxr_home);
    let net_store = crate::network::NetworkStore::with_home(home.clone());
    let mut peer_cid_opt = None;
    for net in net_store.list() {
        for (cid, ep) in &net.containers {
            if ep.ipv4_address == ip_s
                || ep.ips.iter().any(|(assigned_ip, _, _)| assigned_ip == ip_s)
            {
                peer_cid_opt = Some(cid.clone());
                break;
            }
        }
        if peer_cid_opt.is_some() {
            break;
        }
    }

    if let Some(peer_cid) = peer_cid_opt {
        let peer_bundle = home.join("containers").join(&peer_cid);
        let peer_sock = peer_socket_path(&peer_bundle);
        if let Ok(mut peer_stream) = UnixStream::connect(&peer_sock) {
            let _ = peer_stream.set_read_timeout(Some(Duration::from_millis(250)));
            let _ = peer_stream.set_write_timeout(Some(Duration::from_secs(5)));
            peer_stream.write_all(&port.to_be_bytes())?;
            peer_stream.flush()?;
            let mut status = [0u8; 1];
            if peer_stream.read_exact(&mut status).is_ok() && status[0] == 1 {
                peer_stream.set_read_timeout(None)?;
                peer_stream.set_write_timeout(None)?;
                return proxy_tcp_stream(
                    unix,
                    peer_stream.try_clone()?,
                    peer_stream.try_clone()?,
                    move || peer_stream.shutdown(std::net::Shutdown::Write),
                );
            }
        }
    }

    if let Some(peer_stream) = try_connect_peer_container(bundle_path, ip, port) {
        peer_stream.set_read_timeout(None)?;
        peer_stream.set_write_timeout(None)?;
        return proxy_tcp_stream(
            unix,
            peer_stream.try_clone()?,
            peer_stream.try_clone()?,
            move || peer_stream.shutdown(std::net::Shutdown::Write),
        );
    }

    let internal_subnets = super::engine::read_internal_subnets(bundle_path);
    if !internal_subnets.is_empty() {
        // No peer container owns this address and the network is internal,
        // so there is no external route to fall back to.
        return Err(anyhow!(
            "external access is disabled on an internal network: {}:{}",
            ip,
            port
        ));
    }

    let addr = std::net::SocketAddr::from((ip, port));
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
        .with_context(|| format!("connect {}", addr))?;
    tcp.set_nodelay(true)?;
    proxy_tcp_stream(unix, tcp.try_clone()?, tcp.try_clone()?, move || {
        tcp.shutdown(std::net::Shutdown::Write)
    })
}

#[cfg(unix)]
fn proxy_tcp_stream(
    unix: &mut UnixStream,
    mut upstream_read: impl Read + std::os::fd::AsRawFd,
    mut upstream_write: impl Write + Send + 'static,
    shutdown_write: impl FnOnce() -> std::io::Result<()> + Send + 'static,
) -> Result<()> {
    use std::os::fd::AsRawFd;

    let mut guest_read = unix.try_clone()?;
    // No application payload may be buffered or treated as a response to a guest write.
    unix.write_all(b"OK\n")?;
    let upload = std::thread::spawn(move || {
        let result = std::io::copy(&mut guest_read, &mut upstream_write);
        let _ = shutdown_write();
        if let Err(error) = result {
            let _ = guest_read.shutdown(std::net::Shutdown::Both);
            log_tcp_proxy_error(error);
        }
    });
    let download = (|| -> std::io::Result<()> {
        let mut fds = [
            libc::pollfd {
                fd: upstream_read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: unix.as_raw_fd(),
                events: 0,
                revents: 0,
            },
        ];
        let mut bytes = [0; 16 * 1024];
        loop {
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) } < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if fds[1].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                return Ok(());
            }
            match upstream_read.read(&mut bytes) {
                Ok(0) => return Ok(()),
                Ok(n) => unix.write_all(&bytes[..n])?,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    })();
    if let Err(error) = download {
        let _ = unix.shutdown(std::net::Shutdown::Both);
        log_tcp_proxy_error(error);
    } else {
        let _ = unix.shutdown(std::net::Shutdown::Write);
    }
    let _ = upload.join();
    Ok(())
}

#[cfg(unix)]
fn log_tcp_proxy_error(error: std::io::Error) {
    if matches!(
        std::env::var("BOXR_USERNET_DEBUG").as_deref(),
        Ok("1" | "true")
    ) {
        eprintln!("usernet TCP relay: {error}");
    }
}

/// Dial outbound TCP via the host relay (must run inside container/TAP context).
#[cfg(unix)]
pub fn dial_via_relay(bundle_path: &Path, ip: Ipv4Addr, port: u16) -> Result<RelayStream> {
    let mut s = UnixStream::connect(relay_socket_path(bundle_path))
        .context("connect usernet-relay.sock")?;
    writeln!(s, "CONNECT {} {}", ip, port)?;
    s.flush()?;
    let mut status = [0; 3];
    s.read_exact(&mut status)?;
    if &status != b"OK\n" {
        return Err(anyhow!("relay refused connection to {ip}:{port}"));
    }
    s.set_nonblocking(true)?;
    Ok(s)
}

#[cfg(not(unix))]
pub fn dial_via_relay(_bundle_path: &Path, _ip: Ipv4Addr, _port: u16) -> Result<RelayStream> {
    anyhow::bail!("usernet relay is only supported on Unix")
}

/// Forward a DNS UDP query via the host relay (one-shot connection).
#[cfg(unix)]
pub fn dns_via_relay(bundle_path: &Path, query: &[u8]) -> Result<Vec<u8>> {
    let mut s = UnixStream::connect(relay_socket_path(bundle_path))
        .context("connect usernet-relay.sock for DNS")?;
    writeln!(s, "DNSUDP {}", query.len())?;
    s.write_all(query)?;
    s.flush()?;
    let mut reader = BufReader::new(s.try_clone()?);
    let mut hdr = String::new();
    reader.read_line(&mut hdr)?;
    let len_s = hdr
        .trim()
        .strip_prefix("DATA ")
        .ok_or_else(|| anyhow!("bad DNS relay response"))?;
    let len: usize = len_s.parse()?;
    let mut out = vec![0u8; len];
    reader.read_exact(&mut out)?;
    Ok(out)
}

#[cfg(not(unix))]
pub fn dns_via_relay(_bundle_path: &Path, _query: &[u8]) -> Result<Vec<u8>> {
    anyhow::bail!("usernet relay is only supported on Unix")
}

/// Forward one generic UDP datagram via the host relay (one-shot
/// connection). The relay reaches peer containers through their in-netns
/// helper, which a direct send from the TAP worker cannot do because the
/// peer address only exists inside the peer network namespace.
#[cfg(unix)]
pub fn udp_via_relay(
    bundle_path: &Path,
    ip: Ipv4Addr,
    port: u16,
    payload: &[u8],
) -> Result<Vec<u8>> {
    let mut s = UnixStream::connect(relay_socket_path(bundle_path))
        .context("connect usernet-relay.sock for UDP")?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    writeln!(s, "UDP {} {} {}", ip, port, payload.len())?;
    s.write_all(payload)?;
    s.flush()?;
    let mut reader = BufReader::new(s.try_clone()?);
    let mut hdr = String::new();
    reader.read_line(&mut hdr)?;
    let len_s = hdr
        .trim()
        .strip_prefix("DATA ")
        .ok_or_else(|| anyhow!("bad UDP relay response: {}", hdr.trim()))?;
    let len: usize = len_s.parse()?;
    let mut out = vec![0u8; len];
    reader.read_exact(&mut out)?;
    Ok(out)
}

#[cfg(not(unix))]
pub fn udp_via_relay(
    _bundle_path: &Path,
    _ip: Ipv4Addr,
    _port: u16,
    _payload: &[u8],
) -> Result<Vec<u8>> {
    anyhow::bail!("usernet relay is only supported on Unix")
}
