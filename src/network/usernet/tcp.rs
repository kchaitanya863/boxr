use super::packets::{EthernetHeader, Ipv4Header, TcpHeader};
use super::relay::RelayStream;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::time::{Duration, Instant};

pub(super) const FIN: u16 = 0x01;
pub(super) const SYN: u16 = 0x02;
pub(super) const RST: u16 = 0x04;
pub(super) const PSH: u16 = 0x08;
pub(super) const ACK: u16 = 0x10;

const IPV4_DEFAULT_MSS: usize = 536;
pub(super) const TAP_MSS: usize = 1460;
const RETRANSMIT_AFTER: Duration = Duration::from_millis(250);

pub(super) fn receive_mss(raw_header: &[u8]) -> usize {
    let mut options = raw_header.get(20..).unwrap_or_default();
    while let Some(&kind) = options.first() {
        match kind {
            0 => break,
            1 => options = &options[1..],
            _ => {
                let Some(&len) = options.get(1) else { break };
                let len = usize::from(len);
                if len < 2 || len > options.len() {
                    break;
                }
                if kind == 2 && len == 4 {
                    return usize::from(u16::from_be_bytes([options[2], options[3]]))
                        .clamp(1, TAP_MSS);
                }
                options = &options[len..];
            }
        }
    }
    IPV4_DEFAULT_MSS
}

pub(super) struct Segment {
    pub seq: u32,
    pub flags: u16,
    pub bytes: Vec<u8>,
    sent: Instant,
}

impl Segment {
    fn end(&self) -> u32 {
        self.seq
            .wrapping_add(self.bytes.len() as u32 + u32::from(self.flags & FIN != 0))
    }
}

pub(super) struct TcpFlow {
    relay: RelayStream,
    pub eth: EthernetHeader,
    pub ip: Ipv4Header,
    pub guest_next: u32,
    pub host_next: u32,
    pub syn: u32,
    established: bool,
    guest_finished: bool,
    host_finished: bool,
    receive_window: usize,
    mss: usize,
    pending: Option<Segment>,
}

impl TcpFlow {
    pub(super) fn new(
        relay: RelayStream,
        eth: EthernetHeader,
        ip: Ipv4Header,
        syn: u32,
        mss: usize,
    ) -> Self {
        Self {
            relay,
            eth,
            ip,
            guest_next: syn.wrapping_add(1),
            host_next: 1001,
            syn,
            established: false,
            guest_finished: false,
            host_finished: false,
            receive_window: 0,
            mss,
            pending: None,
        }
    }

    pub(super) fn receive(&mut self, tcp: &TcpHeader, data: &[u8]) -> io::Result<bool> {
        if tcp.flags & ACK == 0 {
            return Ok(false);
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|s| s.end() == tcp.ack_num)
        {
            let segment = self.pending.take().expect("checked pending segment");
            self.host_next = tcp.ack_num;
            self.host_finished = segment.flags & FIN != 0;
        }
        if tcp.ack_num == self.host_next {
            self.receive_window = usize::from(tcp.window_size);
            self.established = true;
        }
        if !self.established || (data.is_empty() && tcp.flags & FIN == 0) {
            return Ok(false);
        }

        // A retransmit may overlap accepted bytes after a partial Unix socket write.
        let accepted = self.guest_next.wrapping_sub(tcp.seq_num) as usize;
        if self.guest_finished || accepted > data.len() {
            return Ok(true);
        }
        let remaining = &data[accepted..];
        if !remaining.is_empty() {
            match self.relay.write(remaining) {
                Ok(n) => self.guest_next = self.guest_next.wrapping_add(n as u32),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        if tcp.flags & FIN != 0 && self.guest_next == tcp.seq_num.wrapping_add(data.len() as u32) {
            self.relay.shutdown(Shutdown::Write)?;
            self.guest_finished = true;
            self.guest_next = self.guest_next.wrapping_add(1);
        }
        Ok(true)
    }

    pub(super) fn next_reply(&mut self) -> io::Result<Option<&Segment>> {
        if let Some(segment) = &mut self.pending {
            if segment.sent.elapsed() < RETRANSMIT_AFTER {
                return Ok(None);
            }
            segment.sent = Instant::now();
            return Ok(self.pending.as_ref());
        }
        if !self.established || self.host_finished || self.receive_window == 0 {
            return Ok(None);
        }

        let mut bytes = [0; TAP_MSS];
        let n = match self
            .relay
            .read(&mut bytes[..self.mss.min(self.receive_window)])
        {
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        self.pending = Some(Segment {
            seq: self.host_next,
            flags: ACK | if n == 0 { FIN } else { PSH },
            bytes: bytes[..n].to_vec(),
            sent: Instant::now(),
        });
        Ok(self.pending.as_ref())
    }

    pub(super) fn closed(&self) -> bool {
        self.guest_finished && self.host_finished
    }
}
