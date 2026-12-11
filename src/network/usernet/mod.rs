#[cfg(target_os = "linux")]
pub(crate) mod bridge;
pub mod engine;
pub mod packets;
pub mod relay;
mod tcp;

pub use engine::UserNetEngine;
pub use packets::*;

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn test_ethernet_header_parse_and_write() {
        let header = EthernetHeader {
            dst_mac: [0x01, 0x02, 0x03, 0x04, 0x05, 0x06],
            src_mac: [0x11, 0x12, 0x13, 0x14, 0x15, 0x16],
            ethertype: ETHERTYPE_IPV4,
        };
        let mut out = Vec::new();
        header.write_to(&mut out);
        assert_eq!(out.len(), 14);

        let (parsed, rest) = EthernetHeader::parse(&out).unwrap();
        assert_eq!(parsed, header);
        assert!(rest.is_empty());
    }

    #[test]
    fn test_arp_request_and_reply_cycle() {
        let engine = UserNetEngine::new(None, &[], None);
        let arp = ArpPacket {
            htype: 1,
            ptype: 0x0800,
            hlen: 6,
            plen: 4,
            opcode: 1,
            sender_mac: CONTAINER_MAC,
            sender_ip: DEFAULT_CONTAINER_IP,
            target_mac: [0; 6],
            target_ip: DEFAULT_GATEWAY_IP,
        };

        let mut arp_bytes = Vec::new();
        arp.write_request(&mut arp_bytes);

        let eth = EthernetHeader {
            dst_mac: [0xff; 6],
            src_mac: CONTAINER_MAC,
            ethertype: ETHERTYPE_ARP,
        };

        let mut frame = Vec::new();
        eth.write_to(&mut frame);
        frame.extend_from_slice(&arp_bytes);

        let reply = engine.handle_incoming_frame(&frame);
        assert!(reply.is_some());
        let reply_frame = reply.unwrap();

        let (r_eth, r_payload) = EthernetHeader::parse(&reply_frame).unwrap();
        assert_eq!(r_eth.dst_mac, CONTAINER_MAC);
        assert_eq!(r_eth.src_mac, VIRTUAL_GATEWAY_MAC);

        let r_arp = ArpPacket::parse(r_payload).unwrap();
        assert_eq!(r_arp.opcode, 2); // Reply
        assert_eq!(r_arp.sender_mac, VIRTUAL_GATEWAY_MAC);
        assert_eq!(r_arp.sender_ip, DEFAULT_GATEWAY_IP);
        assert_eq!(r_arp.target_ip, DEFAULT_CONTAINER_IP);
    }

    #[test]
    fn test_icmp_echo_ping_handling() {
        let engine = UserNetEngine::new(None, &[], None);
        let icmp_echo = [
            0x08, 0x00, // Type: 8 (Echo), Code: 0
            0xf7, 0xff, // Checksum placeholder
            0x00, 0x01, // Identifier
            0x00, 0x01, // Sequence
            0x61, 0x62, 0x63, 0x64, // Payload "abcd"
        ];

        let ip = Ipv4Header {
            ihl: 5,
            tos: 0,
            total_length: 20 + icmp_echo.len() as u16,
            id: 1,
            flags_and_frag: 0,
            ttl: 64,
            protocol: IP_PROTO_ICMP,
            checksum: 0,
            src_ip: DEFAULT_CONTAINER_IP,
            dst_ip: DEFAULT_GATEWAY_IP,
        };

        let eth = EthernetHeader {
            dst_mac: VIRTUAL_GATEWAY_MAC,
            src_mac: CONTAINER_MAC,
            ethertype: ETHERTYPE_IPV4,
        };

        let mut frame = Vec::new();
        eth.write_to(&mut frame);
        ip.write_to(&mut frame);
        frame.extend_from_slice(&icmp_echo);

        let reply = engine.handle_incoming_frame(&frame);
        assert!(reply.is_some());
        let reply_frame = reply.unwrap();

        let (r_eth, r_payload) = EthernetHeader::parse(&reply_frame).unwrap();
        assert_eq!(r_eth.dst_mac, CONTAINER_MAC);

        let (r_ip, r_icmp) = Ipv4Header::parse(r_payload).unwrap();
        assert_eq!(r_ip.protocol, IP_PROTO_ICMP);
        assert_eq!(r_ip.src_ip, DEFAULT_GATEWAY_IP);
        assert_eq!(r_ip.dst_ip, DEFAULT_CONTAINER_IP);

        assert_eq!(r_icmp[0], 0); // Type: 0 (Echo Reply)
        assert_eq!(r_icmp[1], 0); // Code: 0
        assert_eq!(&r_icmp[4..8], &icmp_echo[4..8]); // ID and Sequence match
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_usernet_tcp_syn_and_handshake() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let _ = listener.accept();
        });

        let bundle = std::env::temp_dir().join(format!("boxr-usernet-syn-{}", port));
        std::fs::create_dir_all(&bundle).unwrap();
        let _relay_pid = relay::spawn_host_relay(&bundle).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));

        let engine = UserNetEngine::new(Some(&bundle), &[], None);

        let tcp_syn = TcpHeader {
            src_port: 54321,
            dst_port: port,
            seq_num: 500,
            ack_num: 0,
            data_offset: 20,
            flags: 0x02, // SYN
            window_size: 65535,
            checksum: 0,
            urgent_ptr: 0,
        };

        let mut tcp_bytes = Vec::new();
        tcp_syn.write_to(&mut tcp_bytes);

        let ip = Ipv4Header {
            ihl: 5,
            tos: 0,
            total_length: 40,
            id: 1,
            flags_and_frag: 0,
            ttl: 64,
            protocol: IP_PROTO_TCP,
            checksum: 0,
            src_ip: DEFAULT_CONTAINER_IP,
            dst_ip: Ipv4Addr::new(127, 0, 0, 1),
        };

        let eth = EthernetHeader {
            dst_mac: VIRTUAL_GATEWAY_MAC,
            src_mac: CONTAINER_MAC,
            ethertype: ETHERTYPE_IPV4,
        };

        let mut frame = Vec::new();
        eth.write_to(&mut frame);
        ip.write_to(&mut frame);
        frame.extend_from_slice(&tcp_bytes);

        let reply = engine.handle_incoming_frame(&frame);
        assert!(
            reply.is_some(),
            "UserNetEngine must handle outbound TCP SYN"
        );
        let reply_frame = reply.unwrap();

        let (r_eth, r_payload) = EthernetHeader::parse(&reply_frame).unwrap();
        assert_eq!(r_eth.dst_mac, CONTAINER_MAC);

        let (r_ip, r_tcp_raw) = Ipv4Header::parse(r_payload).unwrap();
        assert_eq!(r_ip.protocol, IP_PROTO_TCP);
        let (r_tcp, _) = TcpHeader::parse(r_tcp_raw).unwrap();
        assert_eq!(r_tcp.src_port, port);
        assert_eq!(r_tcp.dst_port, 54321);
        assert_eq!(r_tcp.flags, 0x12); // SYN | ACK
        assert_eq!(r_tcp.ack_num, 501); // ACK = SEQ + 1
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_usernet_tcp_forwards_split_request_and_segments_streamed_response() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::{Duration, Instant};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let response: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        let host_response = response.clone();

        let host = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = vec![0; 1552];
            stream.read_exact(&mut request).unwrap();
            assert_eq!(request[..1460], vec![b'a'; 1460]);
            assert_eq!(request[1460..], vec![b'b'; 92]);
            stream.write_all(&host_response).unwrap();
        });

        let bundle = tempfile::tempdir().unwrap();
        let _relay_pid = relay::spawn_host_relay(bundle.path()).unwrap();
        let engine = UserNetEngine::new(Some(bundle.path()), &[], None);

        let incoming = |flags, seq_num, ack_num, data: &[u8]| {
            let mut frame = Vec::new();
            EthernetHeader {
                dst_mac: VIRTUAL_GATEWAY_MAC,
                src_mac: CONTAINER_MAC,
                ethertype: ETHERTYPE_IPV4,
            }
            .write_to(&mut frame);
            let options: &[u8] = if flags & tcp::SYN != 0 {
                &[2, 4, 5, 180]
            } else {
                &[]
            };
            Ipv4Header {
                ihl: 5,
                tos: 0,
                total_length: (40 + options.len() + data.len()) as u16,
                id: 2,
                flags_and_frag: 0,
                ttl: 64,
                protocol: IP_PROTO_TCP,
                checksum: 0,
                src_ip: DEFAULT_CONTAINER_IP,
                dst_ip: Ipv4Addr::LOCALHOST,
            }
            .write_to(&mut frame);
            TcpHeader {
                src_port: 43210,
                dst_port: port,
                seq_num,
                ack_num,
                data_offset: (20 + options.len()) as u8,
                flags,
                window_size: 65535,
                checksum: 0,
                urgent_ptr: 0,
            }
            .write_to(&mut frame);
            frame.extend_from_slice(options);
            frame.extend_from_slice(data);
            engine.handle_incoming_frame(&frame)
        };

        let decode = |frame: Vec<u8>| {
            let (eth, ipv4) = EthernetHeader::parse(&frame).unwrap();
            assert_eq!(eth.dst_mac, CONTAINER_MAC);
            let (ip, segment) = Ipv4Header::parse(ipv4).unwrap();
            assert!(ip.total_length <= 1500);
            let (header, bytes) = TcpHeader::parse(segment).unwrap();
            (header, bytes.to_vec())
        };

        let (syn, _) = decode(incoming(tcp::SYN, 500, 0, &[]).unwrap());
        assert_eq!(syn.flags, tcp::SYN | tcp::ACK);
        let mut host_next = syn.seq_num + 1;
        let first = vec![b'a'; 1460];
        for _ in 0..2 {
            let (ack, payload) = decode(incoming(tcp::ACK, 501, host_next, &first).unwrap());
            assert_eq!(ack.ack_num, 1961);
            assert!(payload.is_empty());
        }
        let (ack, _) = decode(incoming(tcp::ACK, 1961, host_next, &[b'b'; 92]).unwrap());
        assert_eq!(ack.ack_num, 2053);

        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while received.len() < response.len() {
            assert!(
                Instant::now() < deadline,
                "timed out draining host response"
            );
            let Some(frame) = engine.poll_tcp_replies().pop() else {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            };
            let (header, payload) = decode(frame);
            assert_eq!(header.seq_num, host_next);
            assert_eq!(header.ack_num, 2053);
            assert_eq!(header.flags, tcp::ACK | tcp::PSH);
            assert!(
                engine.poll_tcp_replies().is_empty(),
                "sent before guest ack"
            );
            host_next += payload.len() as u32;
            received.extend(payload);
            assert!(incoming(tcp::ACK, 2053, host_next, &[]).is_none());
        }
        assert_eq!(received, response);
        host.join().unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let fin = loop {
            assert!(Instant::now() < deadline, "timed out waiting for host FIN");
            if let Some(frame) = engine.poll_tcp_replies().pop() {
                break decode(frame).0;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(fin.flags, tcp::ACK | tcp::FIN);
        assert_eq!(fin.seq_num, host_next);
        let (ack, _) = decode(incoming(tcp::ACK | tcp::FIN, 2053, host_next + 1, &[]).unwrap());
        assert_eq!(ack.ack_num, 2054);
        assert_eq!(engine.tap_poll_timeout(-1), -1);
    }

    #[test]
    fn test_compute_checksum() {
        // Standard sample data
        let sample = [
            0x45, 0x00, 0x00, 0x3c, 0x1c, 0x46, 0x40, 0x00, 0x40, 0x06, 0x00, 0x00, 0xac, 0x10,
            0x0a, 0x63, 0xac, 0x10, 0x0a, 0x0c,
        ];
        let csum = compute_checksum(&sample);
        assert_ne!(csum, 0);
    }
}
