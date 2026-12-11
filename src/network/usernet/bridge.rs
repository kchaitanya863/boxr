use super::*;
use anyhow::{Context, Result, bail};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::path::Path;

pub(crate) struct Port {
    host: File,
    ip: Ipv4Addr,
    mac: [u8; 6],
    gateway: Ipv4Addr,
    prefix: u8,
    network: u32,
    mask: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum Destination {
    Bridge,
    Usernet,
}

impl Port {
    pub(crate) fn open(bundle: &Path, prefix: &str) -> Result<Self> {
        if prefix.is_empty()
            || prefix.len() > 11
            || !prefix.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            bail!("invalid CRI bridge TAP prefix");
        }
        let ip: Ipv4Addr = fs::read_to_string(bundle.join("primary_ip.txt"))?
            .trim()
            .parse()
            .context("reading CRI bridge pod IPv4 address")?;
        let [a, b, c, d] = ip.octets();
        let (gateway, subnet_prefix, network, mask) = bridge_subnet(bundle, ip)?;
        let name = format!("{prefix}{c:02x}{d:02x}");
        let c_name = std::ffi::CString::new(name.as_str())?;
        if unsafe { libc::if_nametoindex(c_name.as_ptr()) } == 0 {
            bail!("preconfigured CRI bridge TAP {name} is missing");
        }
        let host = engine::platform::create_tap_device(&name)
            .with_context(|| format!("opening preconfigured CRI bridge TAP {name}"))?;
        Ok(Self {
            host,
            ip,
            mac: [2, 0, a, b, c, d],
            gateway,
            prefix: subnet_prefix,
            network,
            mask,
        })
    }

    pub(crate) fn configure(&self, interface: &str) -> Result<()> {
        self.configure_with(interface, Path::new("ip"))
    }

    fn configure_with(&self, interface: &str, ip: &Path) -> Result<()> {
        let mac = self.mac.map(|byte| format!("{byte:02x}")).join(":");
        let cidr = format!("{}/{}", self.ip, self.prefix);
        let gateway = self.gateway.to_string();
        let commands = [
            &["link", "set", "lo", "up"][..],
            &["link", "set", interface, "address", &mac],
            &["addr", "replace", &cidr, "brd", "+", "dev", interface],
            &["link", "set", interface, "up"],
            &["route", "replace", "default", "via", &gateway],
        ];
        let safe_for_batch = !interface.is_empty()
            && interface
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte));
        let supports_batch = safe_for_batch
            && std::process::Command::new(ip)
                .args(["-batch", "-"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .context("checking ip batch support")?
                .success();
        if supports_batch {
            let mut child = std::process::Command::new(ip)
                .args(["-batch", "-"])
                .stdin(std::process::Stdio::piped())
                .spawn()
                .context("starting CRI bridge interface configuration")?;
            let mut input = child.stdin.take().context("missing ip batch stdin")?;
            let write_result = commands
                .iter()
                .try_for_each(|args| writeln!(input, "{}", args.join(" ")));
            drop(input);
            let status = child.wait().context("waiting for ip batch")?;
            write_result.context("writing CRI bridge interface configuration")?;
            if !status.success() {
                bail!("configuring CRI bridge interface: ip batch: {status}");
            }
            return Ok(());
        }
        for args in commands {
            let status = std::process::Command::new(ip).args(args).status()?;
            if !status.success() {
                bail!(
                    "configuring CRI bridge interface: ip {}: {status}",
                    args.join(" ")
                );
            }
        }
        Ok(())
    }

    pub(crate) fn run(mut self, mut pod: File, engine: UserNetEngine) -> Result<()> {
        let mut packet = [0; 65536];
        let mut poll = [pod.as_raw_fd(), self.host.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        loop {
            if unsafe { libc::poll(poll.as_mut_ptr(), 2, engine.tap_poll_timeout(-1)) } < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error).context("polling CRI bridge TAPs");
            }
            if poll
                .iter()
                .any(|fd| fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0)
            {
                bail!("CRI bridge TAP disconnected");
            }
            if poll[0].revents & libc::POLLIN != 0
                && let Some(frame) = read_packet(&mut pod, &mut packet)?
            {
                match self.destination(frame) {
                    Some(Destination::Bridge) => write_packet(&mut self.host, frame)?,
                    Some(Destination::Usernet) => {
                        if let Some(reply) = engine.handle_incoming_frame(frame) {
                            write_packet(&mut pod, &reply)?;
                        }
                    }
                    None => {}
                }
            }
            if poll[1].revents & libc::POLLIN != 0
                && let Some(frame) = read_packet(&mut self.host, &mut packet)?
            {
                write_packet(&mut pod, frame)?;
            }
            for reply in engine.poll_tcp_replies() {
                write_packet(&mut pod, &reply)?;
            }
        }
    }

    fn destination(&self, frame: &[u8]) -> Option<Destination> {
        let (ethernet, payload) = EthernetHeader::parse(frame)?;
        if ethernet.src_mac != self.mac {
            return None;
        }
        match ethernet.ethertype {
            ETHERTYPE_ARP => {
                let arp = ArpPacket::parse(payload)?;
                (arp.sender_mac == self.mac && arp.sender_ip == self.ip)
                    .then(|| self.route(arp.target_ip))
            }
            ETHERTYPE_IPV4 => {
                let (ip, _) = Ipv4Header::parse(payload)?;
                (ip.src_ip == self.ip).then(|| self.route(ip.dst_ip))
            }
            _ => None,
        }
    }
    fn route(&self, ip: Ipv4Addr) -> Destination {
        if u32::from(ip) & self.mask == self.network {
            Destination::Bridge
        } else {
            Destination::Usernet
        }
    }
}

fn bridge_subnet(bundle: &Path, ip: Ipv4Addr) -> Result<(Ipv4Addr, u8, u32, u32)> {
    let interfaces: Vec<(String, Vec<(String, String, String)>, bool)> =
        serde_json::from_slice(&fs::read(bundle.join("network_interfaces_v2.json"))?)
            .context("reading CRI bridge network configuration")?;
    let (_, addresses, _) = interfaces.first().context("missing CRI bridge interface")?;
    let (_, prefix, gateway) = addresses
        .iter()
        .find(|(address, _, _)| address.parse::<Ipv4Addr>().ok() == Some(ip))
        .context("missing CRI bridge address")?;
    let prefix: u8 = prefix.parse().context("invalid CRI bridge prefix")?;
    if !(16..=30).contains(&prefix) {
        bail!("CRI bridge requires an IPv4 subnet between /16 and /30");
    }
    let gateway: Ipv4Addr = gateway.parse().context("invalid CRI bridge gateway")?;
    let mask = u32::MAX << (32 - prefix);
    let network = u32::from(ip) & mask;
    let broadcast = network | !mask;
    if u32::from(gateway) & mask != network
        || u32::from(gateway) == network
        || u32::from(gateway) == broadcast
        || ip == gateway
    {
        bail!("invalid gateway for CRI bridge subnet");
    }
    Ok((gateway, prefix, network, mask))
}

fn read_packet<'a>(file: &mut File, buf: &'a mut [u8]) -> Result<Option<&'a [u8]>> {
    match file.read(buf) {
        Ok(0) => bail!("CRI bridge TAP reached EOF"),
        Ok(size) => Ok(Some(&buf[..size])),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error).context("reading CRI bridge TAP"),
    }
}

fn write_packet(file: &mut File, frame: &[u8]) -> Result<()> {
    match file.write(frame) {
        Ok(size) if size == frame.len() => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Ok(_) => bail!("partial write to CRI bridge TAP"),
        Err(error) => Err(error).context("writing CRI bridge TAP"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn test_port() -> Port {
        Port {
            host: File::open("/dev/null").unwrap(),
            ip: Ipv4Addr::new(10, 99, 2, 3),
            mac: [2, 0, 10, 99, 2, 3],
            gateway: Ipv4Addr::new(10, 99, 2, 1),
            prefix: 24,
            network: u32::from(Ipv4Addr::new(10, 99, 2, 0)),
            mask: 0xffff_ff00,
        }
    }

    fn fake_ip(path: &Path, probe_status: u8, batch_status: u8) {
        fs::write(
            path,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.log\"\n\
                 if [ \"$1\" = '-batch' ]; then\n\
                   if [ -p /dev/stdin ]; then cat >> \"$0.log\"; exit {batch_status}; fi\n\
                   exit {probe_status}\n\
                 fi\n"
            ),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn bridge_configuration_batches_or_falls_back() {
        for probe_status in [0, 1] {
            let dir = tempfile::tempdir().unwrap();
            let ip = dir.path().join("ip");
            fake_ip(&ip, probe_status, 0);
            test_port().configure_with("eth0", &ip).unwrap();
            let calls = fs::read_to_string(dir.path().join("ip.log")).unwrap();
            assert_eq!(
                calls.matches("-batch -").count(),
                if probe_status == 0 { 2 } else { 1 }
            );
            assert!(calls.contains("addr replace 10.99.2.3/24 brd + dev eth0"));
            assert!(calls.contains("route replace default via 10.99.2.1"));
        }

        let dir = tempfile::tempdir().unwrap();
        let ip = dir.path().join("ip");
        fake_ip(&ip, 0, 0);
        test_port().configure_with("eth 0", &ip).unwrap();
        let calls = fs::read_to_string(dir.path().join("ip.log")).unwrap();
        assert!(!calls.contains("-batch"));
        assert!(calls.contains("link set eth 0 address"));
    }

    #[test]
    fn bridge_configuration_reports_batch_failure() {
        let dir = tempfile::tempdir().unwrap();
        let ip = dir.path().join("ip");
        fake_ip(&ip, 0, 42);
        let error = test_port().configure_with("eth0", &ip).unwrap_err();
        assert!(error.to_string().contains("ip batch"));
    }

    #[test]
    fn only_leased_identity_can_send_to_bridge_or_usernet() {
        let port = Port {
            host: File::open("/dev/null").unwrap(),
            ip: Ipv4Addr::new(10, 88, 0, 2),
            mac: [2, 0, 10, 88, 0, 2],
            gateway: Ipv4Addr::new(10, 88, 0, 1),
            prefix: 16,
            network: u32::from(Ipv4Addr::new(10, 88, 0, 0)),
            mask: 0xffff_0000,
        };
        let gateway = port.gateway;
        let frame = |mac, src, dst| {
            let mut frame = Vec::new();
            EthernetHeader {
                dst_mac: VIRTUAL_GATEWAY_MAC,
                src_mac: mac,
                ethertype: ETHERTYPE_IPV4,
            }
            .write_to(&mut frame);
            Ipv4Header {
                ihl: 5,
                tos: 0,
                total_length: 20,
                id: 0,
                flags_and_frag: 0,
                ttl: 64,
                protocol: IP_PROTO_TCP,
                checksum: 0,
                src_ip: src,
                dst_ip: dst,
            }
            .write_to(&mut frame);
            frame
        };
        assert_eq!(
            port.destination(&frame(port.mac, port.ip, gateway)),
            Some(Destination::Bridge)
        );
        assert_eq!(
            port.destination(&frame(port.mac, port.ip, DEFAULT_DNS_IP)),
            Some(Destination::Usernet)
        );
        assert_eq!(port.destination(&frame(port.mac, gateway, port.ip)), None);
        assert_eq!(
            port.destination(&frame(VIRTUAL_GATEWAY_MAC, port.ip, gateway)),
            None
        );
    }

    #[test]
    fn bridge_uses_configured_subnet_and_rejects_bad_gateway() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("network_interfaces_v2.json");
        fs::write(
            &path,
            r#"[["eth0",[["10.99.2.3","24","10.99.2.1"]],false]]"#,
        )
        .unwrap();
        let ip = Ipv4Addr::new(10, 99, 2, 3);
        let (gateway, prefix, network, mask) = bridge_subnet(home.path(), ip).unwrap();
        let port = Port {
            host: File::open("/dev/null").unwrap(),
            ip,
            mac: [2, 0, 10, 99, 2, 3],
            gateway,
            prefix,
            network,
            mask,
        };
        assert_eq!(port.route(Ipv4Addr::new(10, 99, 2, 7)), Destination::Bridge);
        assert_eq!(
            port.route(Ipv4Addr::new(10, 99, 3, 7)),
            Destination::Usernet
        );
        fs::write(
            &path,
            r#"[["eth0",[["10.99.2.3","24","10.99.3.1"]],false]]"#,
        )
        .unwrap();
        assert!(bridge_subnet(home.path(), ip).is_err());
    }
}
