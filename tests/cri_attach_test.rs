#![cfg(target_os = "linux")]

use boxr::cri::v1::{
    AttachRequest, ContainerConfig, ContainerMetadata, ContainerState, ContainerStatusRequest,
    CreateContainerRequest, ImageSpec, LinuxContainerConfig, RemoveContainerRequest,
    ReopenContainerLogRequest, StartContainerRequest, StatusRequest, StopContainerRequest,
    runtime_service_client::RuntimeServiceClient,
};
use hyper_util::rt::TokioIo;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tonic::transport::{Channel, Endpoint};
use tower::service_fn;

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture and real crictl"]
async fn reopen_log_rotates_live_output_and_rejects_stopped_containers() {
    let id = container(
        &["/bin/sh", "-c", "while :; do echo marker; sleep 0.1; done"],
        false,
        false,
    )
    .await;
    let mut client = client().await;
    let status = client
        .container_status(ContainerStatusRequest {
            container_id: id.clone(),
            verbose: false,
        })
        .await
        .unwrap()
        .into_inner()
        .status
        .unwrap();
    let log = std::path::PathBuf::from(status.log_path);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !log.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let rotated = log.with_extension("rotated");
    std::fs::rename(&log, &rotated).unwrap();
    client
        .reopen_container_log(ReopenContainerLogRequest {
            container_id: id.clone(),
        })
        .await
        .unwrap();
    let old_len = std::fs::metadata(&rotated).unwrap().len();
    tokio::time::timeout(Duration::from_secs(10), async {
        while std::fs::metadata(&log).unwrap().len() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(std::fs::metadata(&rotated).unwrap().len(), old_len);
    assert!(std::fs::read_to_string(&log).unwrap().contains("marker"));
    client
        .stop_container(StopContainerRequest {
            container_id: id.clone(),
            timeout: 0,
        })
        .await
        .unwrap();
    std::fs::remove_file(&log).unwrap();
    assert_eq!(
        client
            .reopen_container_log(ReopenContainerLogRequest {
                container_id: id.clone(),
            })
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    assert!(!log.exists());
    remove(id).await;
    std::fs::remove_file(rotated).unwrap();
}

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

async fn container(command: &[&str], tty: bool, stdin_once: bool) -> String {
    let mut client = client().await;
    let id = client
        .create_container(CreateContainerRequest {
            pod_sandbox_id: std::env::var("BOXR_CRI_TEST_POD").expect("isolated pod required"),
            config: Some(ContainerConfig {
                metadata: Some(ContainerMetadata {
                    name: format!("attach-{}", boxr::new_container_id()),
                    attempt: 0,
                }),
                image: Some(ImageSpec {
                    image: "docker.io/library/busybox:1.37.0".into(),
                    ..Default::default()
                }),
                command: command.iter().map(|value| (*value).to_owned()).collect(),
                stdin: true,
                stdin_once,
                tty,
                linux: Some(LinuxContainerConfig::default()),
                ..Default::default()
            }),
            sandbox_config: None,
        })
        .await
        .unwrap()
        .into_inner()
        .container_id;
    client
        .start_container(StartContainerRequest {
            container_id: id.clone(),
        })
        .await
        .unwrap();
    id
}

async fn remove(id: String) {
    let mut client = client().await;
    client
        .stop_container(StopContainerRequest {
            container_id: id.clone(),
            timeout: 0,
        })
        .await
        .unwrap();
    client
        .remove_container(RemoveContainerRequest { container_id: id })
        .await
        .unwrap();
}

fn attach(id: &str) -> Command {
    let mut command =
        Command::new(std::env::var_os("BOXR_CRI_TEST_CRICTL").expect("real crictl required"));
    command
        .args(["--config", "/dev/null", "--runtime-endpoint"])
        .arg(format!(
            "unix://{}",
            std::env::var("BOXR_CRI_TEST_SOCKET").unwrap()
        ))
        .args(["attach", "-i", id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture and real crictl"]
async fn attach_transfers_binary_init_io_and_stdin_once_delivers_real_eof() {
    let id = container(
        &[
            "/bin/sh",
            "-c",
            r#"read -r line; test "$line" = go || exit 3; printf '\000\376' >&2; cat"#,
        ],
        false,
        true,
    )
    .await;
    let mut process = attach(&id).spawn().unwrap();
    let mut stdin = process.stdin.take().unwrap();
    let data: Vec<u8> = (0..524288).map(|index| (index % 256) as u8).collect();
    let expected = data.clone();
    let input = async move {
        stdin.write_all(b"go\n").await.unwrap();
        stdin.write_all(&data).await.unwrap();
        stdin.shutdown().await.unwrap();
        drop(stdin);
    };
    let operation = async {
        let (_, output) = tokio::join!(input, process.wait_with_output());
        output.unwrap()
    };
    let output = tokio::time::timeout(Duration::from_secs(20), operation)
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, expected);
    assert_eq!(output.stderr, [0, 254]);
    let status = client()
        .await
        .container_status(ContainerStatusRequest {
            container_id: id.clone(),
            verbose: false,
        })
        .await
        .unwrap()
        .into_inner()
        .status
        .unwrap();
    assert_eq!(status.state, ContainerState::ContainerExited as i32);
    assert_eq!(status.exit_code, 0);
    remove(id).await;
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture and real crictl"]
async fn attach_disconnect_preserves_init_and_allows_reattach_when_stdin_once_is_false() {
    let id = container(&["/bin/sh"], false, false).await;
    let mut first = attach(&id).spawn().unwrap();
    first
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"printf 'first:%s\\n' \"$$\"\n")
        .await
        .unwrap();
    let mut stdout = tokio::io::BufReader::new(first.stdout.take().unwrap());
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(10), stdout.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let pid = line
        .strip_prefix("first:")
        .expect("actual init response")
        .trim()
        .to_owned();
    first.kill().await.unwrap();
    let state = client()
        .await
        .container_status(ContainerStatusRequest {
            container_id: id.clone(),
            verbose: false,
        })
        .await
        .unwrap()
        .into_inner()
        .status
        .unwrap();
    assert_eq!(state.state, ContainerState::ContainerRunning as i32);
    let mut second = attach(&id).spawn().unwrap();
    second
        .stdin
        .take()
        .unwrap()
        .write_all(b"printf 'second:%s\\n' \"$$\"; exit 0\n")
        .await
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(10), second.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("second:{pid}\n")
    );
    assert!(output.stderr.is_empty());
    remove(id).await;
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture and real crictl"]
async fn attach_broken_container_stdin_does_not_kill_the_native_supervisor() {
    let id = container(
        &[
            "/bin/sh",
            "-c",
            "read -r line; exec 0<&-; printf 'input-closed\\n'; sleep 30",
        ],
        false,
        false,
    )
    .await;
    let runtime = client()
        .await
        .status(StatusRequest { verbose: true })
        .await
        .unwrap()
        .into_inner();
    let config: serde_json::Value = serde_json::from_str(&runtime.info["config"]).unwrap();
    let bundle = std::path::Path::new(config["home"].as_str().unwrap())
        .join("containers")
        .join(&id);
    let supervisor: i32 = std::fs::read_to_string(bundle.join("conmon.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let mut process = attach(&id).spawn().unwrap();
    process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"go\n")
        .await
        .unwrap();
    let mut stdout = tokio::io::BufReader::new(process.stdout.take().unwrap());
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(10), stdout.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(line, "input-closed\n");
    process
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"write-after-close\n")
        .await
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(10), process.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!output.status.success());
    assert!(!output.stderr.is_empty());
    assert_eq!(
        std::fs::read_link(format!("/proc/{supervisor}/exe")).unwrap(),
        bundle.join("conmon"),
    );
    let state = client()
        .await
        .container_status(ContainerStatusRequest {
            container_id: id.clone(),
            verbose: false,
        })
        .await
        .unwrap()
        .into_inner()
        .status
        .unwrap();
    assert_eq!(state.state, ContainerState::ContainerRunning as i32);
    remove(id).await;
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture"]
async fn attach_uses_the_init_terminal_and_applies_actual_resize() {
    use axum::{body::Bytes, http::HeaderMap};
    use spdystream_rs::{frame::*, framer::Framer};
    let id = container(&["/bin/sh"], true, true).await;
    let url = client()
        .await
        .attach(AttachRequest {
            container_id: id.clone(),
            stdin: true,
            stdout: true,
            stderr: false,
            tty: true,
        })
        .await
        .unwrap()
        .into_inner()
        .url;
    let url = reqwest::Url::parse(&url).unwrap();
    let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", url.port().unwrap()))
        .await
        .unwrap();
    socket.write_all(format!(
        "POST {} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: Upgrade\r\nUpgrade: SPDY/3.1\r\nX-Stream-Protocol-Version: v4.channel.k8s.io\r\n\r\n", url.path()
    ).as_bytes()).await.unwrap();
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        assert!(headers.len() < 8192);
        headers.push(socket.read_u8().await.unwrap());
    }
    assert!(headers.starts_with(b"HTTP/1.1 101"));
    let (read, write) = tokio::io::split(socket);
    let mut frames = Framer::new(write, read);
    for (stream_id, kind) in [(1, "error"), (3, "stdout"), (5, "stdin"), (7, "resize")] {
        let mut headers = HeaderMap::new();
        headers.insert("streamtype", kind.parse().unwrap());
        frames
            .write_frame(&Frame::SynStream(SynStreamFrame {
                stream_id,
                associated_stream_id: 0,
                priority: 0,
                flags: 0,
                headers,
            }))
            .await
            .unwrap();
    }
    frames
        .write_frame(&Frame::Data(DataFrame {
            stream_id: 7,
            flags: 0,
            data: Bytes::from_static(br#"{"Width":121,"Height":37}"#),
        }))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    frames.write_frame(&Frame::Data(DataFrame {
        stream_id: 5, flags: 0,
        data: Bytes::from_static(b"test -t 0 && test -t 1 && test -t 2 && stty size && printf 'terminal-init:%s\\n' \"$$\"; exit 0\n"),
    })).await.unwrap();
    let mut output = Vec::new();
    let mut status = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Frame::Data(frame) = frames.read_frame().await.unwrap() {
                match frame.stream_id {
                    3 => output.extend(frame.data),
                    1 => {
                        status.extend(frame.data);
                        if frame.flags & 1 != 0 {
                            break;
                        }
                    }
                    _ => panic!("unexpected attach output stream"),
                }
            }
        }
    })
    .await
    .unwrap();
    let text = String::from_utf8_lossy(&output);
    assert!(text.contains("37 121\r\n"), "{text}");
    assert!(text.contains("terminal-init:"), "{text}");
    let status: serde_json::Value = serde_json::from_slice(&status).unwrap();
    assert_eq!(status["status"], "Success");
    remove(id).await;
}
