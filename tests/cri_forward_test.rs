#![cfg(target_os = "linux")]

use boxr::cri::v1::{
    ContainerConfig, ContainerMetadata, CreateContainerRequest, ExecSyncRequest, ImageSpec,
    LinuxContainerConfig, PortForwardRequest, RemoveContainerRequest, StartContainerRequest,
    StatusRequest, StopContainerRequest, runtime_service_client::RuntimeServiceClient,
};
use hyper_util::rt::TokioIo;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tonic::transport::{Channel, Endpoint};
use tower::service_fn;

async fn client() -> RuntimeServiceClient<Channel> {
    let path = std::env::var("BOXR_CRI_TEST_SOCKET").expect("private CRI socket required");
    let channel = Endpoint::from_static("http://[::]:50051")
        .timeout(Duration::from_secs(30))
        .connect_with_connector(service_fn(move |_| {
            let path = path.clone();
            async move {
                tokio::net::UnixStream::connect(path)
                    .await
                    .map(TokioIo::new)
            }
        }))
        .await
        .unwrap();
    RuntimeServiceClient::new(channel)
}

fn groups(path: &std::path::Path) -> Vec<PathBuf> {
    std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("exec_")
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture and real crictl"]
async fn port_forward_preserves_binary_data_reuses_pairs_and_cleans_up_disconnects() {
    let pod = std::env::var("BOXR_CRI_TEST_POD").expect("isolated pod required");
    let mut runtime = client().await;
    for port in [0, -1, 65536] {
        assert_eq!(
            runtime
                .port_forward(PortForwardRequest {
                    pod_sandbox_id: pod.clone(),
                    port: vec![port],
                })
                .await
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
    }

    let server = runtime.create_container(CreateContainerRequest {
        pod_sandbox_id: pod.clone(), sandbox_config: None,
        config: Some(ContainerConfig {
            metadata: Some(ContainerMetadata { name: "forward-http".into(), attempt: 0 }),
            image: Some(ImageSpec { image: "docker.io/library/busybox:1.37.0".into(), ..Default::default() }),
            command: ["/bin/sh", "-c", "mkdir -p /tmp/forward-http && dd if=/dev/zero of=/tmp/forward-http/index.html bs=1024 count=512 2>/dev/null && printf 'native-pod-forward\\n' >> /tmp/forward-http/index.html && exec httpd -f -p 18080 -h /tmp/forward-http"].map(str::to_owned).into(),
            linux: Some(LinuxContainerConfig::default()), ..Default::default()
        }),
    }).await.unwrap().into_inner().container_id;
    runtime
        .start_container(StartContainerRequest {
            container_id: server.clone(),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let response = runtime
                .exec_sync(ExecSyncRequest {
                    container_id: std::env::var("BOXR_CRI_TEST_CONTAINER").unwrap(),
                    cmd: ["/bin/sh", "-c", "wget -qO /dev/null http://127.0.0.1:18080"]
                        .map(str::to_owned)
                        .into(),
                    timeout: 2,
                })
                .await
                .unwrap()
                .into_inner();
            if response.exit_code == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let status = runtime
        .status(StatusRequest { verbose: true })
        .await
        .unwrap()
        .into_inner();
    let config: serde_json::Value = serde_json::from_str(&status.info["config"]).unwrap();
    let state: serde_json::Value = serde_json::from_slice(
        &std::fs::read(PathBuf::from(config["home"].as_str().unwrap()).join("cri/state.json"))
            .unwrap(),
    )
    .unwrap();
    let group = PathBuf::from(state["sandboxes"][&pod]["cgroup"].as_str().unwrap()).join(&pod);
    let mut process = tokio::process::Command::new(
        std::env::var_os("BOXR_CRI_TEST_CRICTL").expect("real crictl required"),
    )
    .args(["--config", "/dev/null", "--runtime-endpoint"])
    .arg(format!(
        "unix://{}",
        std::env::var("BOXR_CRI_TEST_SOCKET").unwrap()
    ))
    .args(["port-forward", &pod, "0:18080"])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::inherit())
    .kill_on_drop(true)
    .spawn()
    .unwrap();
    let mut lines = tokio::io::BufReader::new(process.stdout.take().unwrap()).lines();
    let ports = tokio::time::timeout(Duration::from_secs(10), async {
        let mut ports = BTreeMap::new();
        while ports.is_empty() {
            let line = lines
                .next_line()
                .await
                .unwrap()
                .expect("forwarding client exited");
            if let Some(line) = line.strip_prefix("Forwarding from 127.0.0.1:") {
                let (local, remote) = line.split_once(" -> ").unwrap();
                ports.insert(
                    remote.parse::<u16>().unwrap(),
                    local.parse::<u16>().unwrap(),
                );
            }
        }
        ports
    })
    .await
    .unwrap();
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let mut expected = vec![0; 524288];
    expected.extend_from_slice(b"native-pod-forward\n");
    for _ in 0..12 {
        let response = http
            .get(format!("http://127.0.0.1:{}/", ports[&18080]))
            .header("Connection", "close")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.bytes().await.unwrap().as_ref(), expected);
    }
    let mut stalled = tokio::net::TcpStream::connect(("127.0.0.1", ports[&18080]))
        .await
        .unwrap();
    stalled.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if groups(&group).iter().any(|path| {
                std::fs::read_to_string(path.join("cgroup.events"))
                    .unwrap()
                    .contains("populated 1")
            }) {
                break;
            }
            assert!(process.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    process.kill().await.unwrap();
    drop(stalled);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !groups(&group).is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("port-forward disconnect leaked a helper or private cgroup");
    let mut refused = tokio::process::Command::new(
        std::env::var_os("BOXR_CRI_TEST_CRICTL").expect("real crictl required"),
    )
    .args(["--config", "/dev/null", "--runtime-endpoint"])
    .arg(format!(
        "unix://{}",
        std::env::var("BOXR_CRI_TEST_SOCKET").unwrap()
    ))
    .args(["port-forward", &pod, "0:18081"])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true)
    .spawn()
    .unwrap();
    let mut lines = tokio::io::BufReader::new(refused.stdout.take().unwrap()).lines();
    let refused_port = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let line = lines.next_line().await.unwrap().expect("client exited");
            if let Some(line) = line.strip_prefix("Forwarding from 127.0.0.1:") {
                return line.split_once(" -> ").unwrap().0.parse::<u16>().unwrap();
            }
        }
    })
    .await
    .unwrap();
    assert!(
        http.get(format!("http://127.0.0.1:{refused_port}/"))
            .send()
            .await
            .is_err()
    );
    let output = tokio::time::timeout(Duration::from_secs(5), refused.wait_with_output())
        .await
        .expect("crictl did not report refused pod port")
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Connection refused"));
    runtime
        .stop_container(StopContainerRequest {
            container_id: server.clone(),
            timeout: 0,
        })
        .await
        .unwrap();
    runtime
        .remove_container(RemoveContainerRequest {
            container_id: server,
        })
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture with subordinate UID mappings"]
async fn removes_bundle_with_subordinate_owned_private_directory() {
    use std::os::unix::fs::MetadataExt;

    let pod = std::env::var("BOXR_CRI_TEST_POD").expect("isolated pod required");
    let mut runtime = client().await;
    let id = runtime
        .create_container(CreateContainerRequest {
            pod_sandbox_id: pod,
            sandbox_config: None,
            config: Some(ContainerConfig {
                metadata: Some(ContainerMetadata {
                    name: "cleanup-subuid".into(),
                    attempt: 0,
                }),
                image: Some(ImageSpec {
                    image: "docker.io/library/busybox:1.37.0".into(),
                    ..Default::default()
                }),
                command: ["/bin/sleep", "120"].map(str::to_owned).into(),
                linux: Some(LinuxContainerConfig::default()),
                ..Default::default()
            }),
        })
        .await
        .unwrap()
        .into_inner()
        .container_id;
    runtime
        .start_container(StartContainerRequest {
            container_id: id.clone(),
        })
        .await
        .unwrap();
    let result = runtime
        .exec_sync(ExecSyncRequest {
            container_id: id.clone(),
            cmd: [
                "/bin/sh",
                "-c",
                "mkdir -p /tmp/private-dir && chown 100:0 /tmp/private-dir && chmod 700 /tmp/private-dir",
            ]
            .map(str::to_owned)
            .into(),
            timeout: 10,
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        result.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let status = runtime
        .status(StatusRequest { verbose: true })
        .await
        .unwrap()
        .into_inner();
    let config: serde_json::Value = serde_json::from_str(&status.info["config"]).unwrap();
    let bundle = PathBuf::from(config["home"].as_str().unwrap())
        .join("containers")
        .join(&id);
    let private = bundle.join("rootfs/tmp/private-dir");
    assert_ne!(std::fs::metadata(&private).unwrap().uid(), unsafe {
        libc::geteuid()
    });
    assert_eq!(
        std::fs::read_dir(&private).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    runtime
        .stop_container(StopContainerRequest {
            container_id: id.clone(),
            timeout: 0,
        })
        .await
        .unwrap();
    runtime
        .remove_container(RemoveContainerRequest { container_id: id })
        .await
        .unwrap();
    assert!(!bundle.exists());
}
