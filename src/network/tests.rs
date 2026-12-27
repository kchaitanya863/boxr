use super::*;
use crate::storage::ContainerStore;
use chrono::Utc;
use std::fs;
use std::time::Duration;
use tempfile::tempdir;

#[test]
fn test_port_mapping_parse() {
    let p1 = PortMapping::parse("8080:80").unwrap();
    assert_eq!(p1.host_port, 8080);
    assert_eq!(p1.container_port, 80);
    assert_eq!(p1.protocol, "tcp");

    let p2 = PortMapping::parse("127.0.0.1:5432:5432/udp").unwrap();
    assert_eq!(p2.host_ip.as_deref(), Some("127.0.0.1"));
    assert_eq!(p2.host_port, 5432);
    assert_eq!(p2.container_port, 5432);
    assert_eq!(p2.protocol, "udp");
}

#[test]
fn test_refresh_bridge_hosts_writes_bundle_files() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let net_store = NetworkStore::with_home(home.to_path_buf());
    let net_name = "refresh-net";
    net_store.create(net_name, None, None).unwrap();
    net_store
        .connect_container(net_name, "aaa111", "alpha")
        .unwrap();
    net_store
        .connect_container(net_name, "bbb222", "beta")
        .unwrap();

    let bundle = home.join("bundles/alpha");
    fs::create_dir_all(bundle.join("rootfs/etc")).unwrap();
    fs::write(
        bundle.join("config.json"),
        r#"{"hostname":"alpha","process":{"args":["sleep"]}}"#,
    )
    .unwrap();
    let c_store = ContainerStore::with_home(home.to_path_buf());
    c_store
        .add(crate::storage::ContainerRecord {
            id: "aaa111".to_string(),
            name: "alpha".to_string(),
            image: "alpine:latest".to_string(),
            command: vec!["sleep".to_string()],
            created_at: Utc::now(),
            status: crate::storage::ContainerStatus::Running,
            bundle_path: bundle.to_string_lossy().to_string(),
            restart_policy: crate::health::RestartPolicy::No,
            health_status: crate::health::HealthStatus::None,
            restart_count: 0,
            ports: Vec::new(),
            exposed_ports: Vec::new(),
        })
        .unwrap();

    refresh_bridge_hosts_for_network(net_name, Some(home)).unwrap();
    let hosts = fs::read_to_string(bundle.join("rootfs/etc/hosts")).unwrap();
    assert!(
        hosts.contains("beta"),
        "running peer must appear in refreshed hosts: {}",
        hosts
    );
    assert!(hosts.contains("localhost"));
}

#[test]
fn test_network_lifecycle_and_ipam() {
    let temp = tempdir().unwrap();
    let store = NetworkStore {
        index_file: temp.path().join("networks.json"),
    };
    store.ensure_default_network();

    // Check default network
    let default_net = store.find("boxr0").unwrap();
    assert_eq!(default_net.name, "boxr0");

    // Create custom network
    let custom = store.create("custom-net", None, None).unwrap();
    assert_eq!(custom.name, "custom-net");

    // Connect container
    let ep = store
        .connect_container("custom-net", "c123456", "web-server")
        .unwrap();
    assert_eq!(ep.container_name, "web-server");
    assert!(ep.ipv4_address.starts_with("172."));

    // Generate hosts
    let hosts = store.generate_hosts_file("custom-net", "c123456").unwrap();
    assert!(hosts.contains("web-server"));

    // Disconnect
    store.disconnect_container("custom-net", "c123456").unwrap();
    let updated = store.find("custom-net").unwrap();
    assert!(updated.containers.is_empty());

    // Remove
    store.remove("custom-net").unwrap();
    assert!(store.find("custom-net").is_none());
}

#[test]
fn test_issue_416_readiness_probe_non_http_tcp() {
    use std::net::TcpListener;
    // Bind an ephemeral TCP listener representing a non-HTTP service on host
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    // Spawn a thread that accepts TCP connections and immediately closes or sends raw non-HTTP bytes
    let handle = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            use std::io::Write;
            let _ = stream.write_all(b"SSH-2.0-OpenSSH\r\n");
        }
    });

    // Even if container_port is 80 (previously forced HTTP), probe must succeed with raw TCP
    let mapping = PortMapping {
        host_ip: Some("127.0.0.1".to_string()),
        host_port: port,
        container_port: 80,
        protocol: "tcp".to_string(),
    };

    let result = wait_for_published_ports(&[mapping], Duration::from_secs(3));
    assert!(
        result.is_ok(),
        "Non-HTTP TCP service should be probed successfully without requiring HTTP"
    );
    let _ = handle.join();
}

#[test]
fn test_issue_420_cleanup_container_endpoints() {
    let dir = tempdir().unwrap();
    let store = NetworkStore::with_home(dir.path().to_path_buf());
    store.create("test-proj_default", None, None).unwrap();

    // Connect two containers like compose does
    store
        .connect_container("test-proj_default", "test-proj_web_1", "web")
        .unwrap();
    store
        .connect_container("test-proj_default", "test-proj_api_1", "api")
        .unwrap();

    let net = store.find("test-proj_default").unwrap();
    assert_eq!(net.containers.len(), 2);

    // Before cleanup, remove without force fails
    assert!(store.remove("test-proj_default").is_err());

    // Cleanup first container by name/id
    store
        .cleanup_container_endpoints("test-proj_web_1", "web")
        .unwrap();
    let net = store.find("test-proj_default").unwrap();
    assert_eq!(net.containers.len(), 1);

    // Cleanup second container
    store
        .cleanup_container_endpoints("test-proj_api_1", "api")
        .unwrap();
    let net = store.find("test-proj_default").unwrap();
    assert_eq!(net.containers.len(), 0);

    // Now remove succeeds without force
    assert!(store.remove("test-proj_default").is_ok());
    assert!(store.find("test-proj_default").is_none());
}

#[test]
fn test_static_ip_validation_rejects_outside_gateway_and_in_use() {
    let dir = tempdir().unwrap();
    let store = NetworkStore::with_home(dir.path().to_path_buf());
    store
        .create("static-net", Some("172.32.0.0/24"), Some("172.32.0.1"))
        .unwrap();

    // A valid in-subnet address is accepted and assigned as requested.
    let ep = store
        .connect_container_with_details(
            "static-net",
            "aaa111",
            "alpha",
            Some("172.32.0.50"),
            None,
            None,
            Vec::new(),
        )
        .unwrap();
    assert_eq!(ep.ipv4_address, "172.32.0.50");

    // Outside the subnet: error, not a silent auto-assignment.
    let err = store
        .connect_container_with_details(
            "static-net",
            "bbb222",
            "beta",
            Some("10.99.0.5"),
            None,
            None,
            Vec::new(),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("not in network"), "{err}");

    // The gateway address itself is rejected.
    let err = store
        .connect_container_with_details(
            "static-net",
            "ccc333",
            "gamma",
            Some("172.32.0.1"),
            None,
            None,
            Vec::new(),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("gateway"), "{err}");

    // Network and broadcast addresses are rejected.
    for bad in ["172.32.0.0", "172.32.0.255"] {
        assert!(
            store
                .connect_container_with_details(
                    "static-net",
                    "ddd444",
                    "delta",
                    Some(bad),
                    None,
                    None,
                    Vec::new(),
                )
                .is_err(),
            "{bad} should be rejected"
        );
    }

    // An address held by another container is rejected, but the holder
    // itself may reconnect with it.
    let err = store
        .connect_container_with_details(
            "static-net",
            "eee555",
            "epsilon",
            Some("172.32.0.50"),
            None,
            None,
            Vec::new(),
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("already in use"), "{err}");
    assert!(
        store
            .connect_container_with_details(
                "static-net",
                "aaa111",
                "alpha",
                Some("172.32.0.50"),
                None,
                None,
                Vec::new(),
            )
            .is_ok()
    );
}

#[test]
fn test_issue_616_connect_adopts_placeholder_and_recreate_keeps_single_endpoint() {
    let dir = tempdir().unwrap();
    let store = NetworkStore::with_home(dir.path().to_path_buf());
    store.create("p_default", None, None).unwrap();

    let placeholder = store
        .connect_container_with_details("p_default", "b", "b", None, None, None, vec!["b".into()])
        .unwrap();
    let adopted = store
        .connect_container_with_details(
            "p_default",
            "id-old",
            "b",
            None,
            None,
            None,
            vec!["svc-b".into()],
        )
        .unwrap();
    let net = store.find("p_default").unwrap();
    assert_eq!(net.containers.len(), 1);
    assert_eq!(adopted.ipv4_address, placeholder.ipv4_address);
    assert_eq!(adopted.container_id, "id-old");
    assert!(adopted.aliases.contains(&"b".to_string()));
    assert!(adopted.aliases.contains(&"svc-b".to_string()));

    // Recreate: new placeholder by name, then new id.
    store
        .connect_container_with_details("p_default", "b", "b", None, None, None, vec![])
        .unwrap();
    let new_ep = store
        .connect_container_with_details("p_default", "id-new", "b", None, None, None, vec![])
        .unwrap();
    let net = store.find("p_default").unwrap();
    assert_eq!(net.containers.len(), 1);
    assert!(net.containers.contains_key("id-new"));
    assert_eq!(new_ep.container_id, "id-new");
}

#[test]
fn test_issue_616_adoption_applies_static_ip_consistently() {
    let dir = tempdir().unwrap();
    let store = NetworkStore::with_home(dir.path().to_path_buf());
    store
        .create("s_net", Some("172.40.0.0/24"), Some("172.40.0.1"))
        .unwrap();
    store
        .connect_container_with_details("s_net", "b", "b", None, None, None, vec![])
        .unwrap();
    let ep = store
        .connect_container_with_details(
            "s_net",
            "id1",
            "b",
            Some("172.40.0.77"),
            None,
            None,
            vec![],
        )
        .unwrap();
    assert_eq!(ep.ipv4_address, "172.40.0.77");
    assert!(ep.ips.iter().any(|(ip, _, _)| ip == "172.40.0.77"));
    assert_eq!(
        ep.ips.iter().filter(|(ip, _, _)| !ip.contains(':')).count(),
        1
    );
}

#[test]
fn test_issue_616_disconnect_removes_all_duplicates_and_hosts_has_one_ip() {
    let dir = tempdir().unwrap();
    let store = NetworkStore::with_home(dir.path().to_path_buf());
    store.create("d_net", None, None).unwrap();
    let a = store.connect_container("d_net", "id-a", "a").unwrap();

    // Seed duplicates for name "b" directly, as older versions left behind.
    let raw = fs::read_to_string(&store.index_file).unwrap();
    let mut data: serde_json::Value = serde_json::from_str(&raw).unwrap();
    for n in data["networks"].as_array_mut().unwrap() {
        if n["name"] != "d_net" {
            continue;
        }
        for (key, ip) in [
            ("b", "10.0.0.5"),
            ("id-b-old", "10.0.0.6"),
            ("id-b-new", "10.0.0.7"),
        ] {
            n["containers"][key] = serde_json::json!({
                "container_id": key,
                "container_name": "b",
                "ipv4_address": ip,
                "mac_address": "",
                "ipv6_address": "",
                "ips": [],
                "interface_name": "eth0",
                "aliases": ["b"],
            });
        }
    }
    fs::write(&store.index_file, serde_json::to_string(&data).unwrap()).unwrap();

    let bundle = dir.path().join("bundle");
    fs::create_dir_all(&bundle).unwrap();
    let content = assemble_bridge_hosts_content(&store, "d_net", "id-a", &bundle).unwrap();
    let b_lines = content
        .lines()
        .filter(|l| l.split_whitespace().skip(1).any(|n| n == "b"))
        .count();
    assert_eq!(b_lines, 1, "{content}");
    assert!(content.contains(&a.ipv4_address));

    store.disconnect_container("d_net", "b").unwrap();
    let net = store.find("d_net").unwrap();
    assert_eq!(net.containers.len(), 1);
    assert!(store.disconnect_container("d_net", "b").is_err());
}

#[test]
fn test_issue_616_live_endpoint_overrides_stale_add_host_snapshot() {
    let dir = tempdir().unwrap();
    let store = NetworkStore::with_home(dir.path().to_path_buf());
    store.create("h_net", None, None).unwrap();
    store.connect_container("h_net", "id-a", "a").unwrap();
    let b = store.connect_container("h_net", "id-b-new", "b").unwrap();

    let bundle = dir.path().join("bundle");
    fs::create_dir_all(&bundle).unwrap();
    fs::write(
        bundle.join("hosts.json"),
        serde_json::to_string(&vec![
            "b:10.77.0.3".to_string(),
            "b;extra-svc:10.9.9.9".to_string(),
            "custom.example:10.1.2.3".to_string(),
        ])
        .unwrap(),
    )
    .unwrap();

    let content = assemble_bridge_hosts_content(&store, "h_net", "id-a", &bundle).unwrap();
    let b_lines: Vec<&str> = content
        .lines()
        .filter(|l| l.split_whitespace().skip(1).any(|n| n == "b"))
        .collect();
    assert_eq!(b_lines.len(), 1, "{content}");
    assert!(b_lines[0].starts_with(&b.ipv4_address), "{content}");
    assert!(!content.contains("10.77.0.3"), "{content}");
    assert!(content.contains("10.1.2.3\tcustom.example"), "{content}");
    assert!(content.contains("10.9.9.9\textra-svc"), "{content}");
}
