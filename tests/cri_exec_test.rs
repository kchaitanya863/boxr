#![cfg(target_os = "linux")]

use boxr::cri::v1::{
    ContainerState, ContainerStatusRequest, ExecRequest, ExecSyncRequest,
    runtime_service_client::RuntimeServiceClient,
};
use hyper_util::rt::TokioIo;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::UnixStream;
use tonic::{
    Code,
    transport::{Channel, Endpoint},
};
use tower::service_fn;

async fn client() -> RuntimeServiceClient<Channel> {
    let socket = PathBuf::from(
        std::env::var_os("BOXR_CRI_TEST_SOCKET").expect("private CRI socket is required"),
    );
    let channel = Endpoint::from_static("http://[::]:50051")
        .timeout(Duration::from_secs(30))
        .connect_with_connector(service_fn(move |_| {
            let socket = socket.clone();
            async move { UnixStream::connect(socket).await.map(TokioIo::new) }
        }))
        .await
        .unwrap();
    RuntimeServiceClient::new(channel).max_decoding_message_size(32 * 1024 * 1024 + 1024)
}

fn request(script: &str, timeout: i64) -> ExecSyncRequest {
    ExecSyncRequest {
        container_id: std::env::var("BOXR_CRI_TEST_CONTAINER")
            .expect("running isolated Busybox fixture is required"),
        cmd: vec!["/bin/sh".into(), "-c".into(), script.into()],
        timeout,
    }
}

fn exec_groups() -> Vec<PathBuf> {
    let root = PathBuf::from(
        std::env::var_os("BOXR_CRI_TEST_CGROUP").expect("fixture cgroup is required"),
    );
    std::fs::read_dir(root)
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
#[ignore = "requires an isolated delegated Linux CRI fixture with Busybox, /tmp workdir, and confinement"]
async fn exec_uses_the_container_root_identity_environment_workdir_and_namespaces() {
    let host_only = tempfile::NamedTempFile::new().unwrap();
    let mut command = request(
        "test ! -e \"$1\" && test -z \"$BOXR_CRI_HOST_ONLY\" && test ! -e /proc/self/fd/3 && printf '%s\\n' \"$CRI_EXEC_PROBE\" && pwd && id -u && id -g && hostname && grep -E '^(CapEff|CapBnd|NoNewPrivs|Seccomp):' /proc/self/status",
        10,
    );
    command
        .cmd
        .extend(["probe".into(), host_only.path().to_str().unwrap().into()]);
    let response = client()
        .await
        .exec_sync(command)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        response.exit_code,
        0,
        "{}",
        String::from_utf8_lossy(&response.stderr)
    );
    let output = String::from_utf8(response.stdout).unwrap();
    assert!(
        output.starts_with("exec-env\n/tmp\n0\n0\ncri-native\n"),
        "{output}"
    );
    assert!(output.contains("CapEff:\t0000000000000000"), "{output}");
    assert!(output.contains("CapBnd:\t0000000000000000"), "{output}");
    assert!(output.contains("NoNewPrivs:\t1"), "{output}");
    assert!(output.contains("Seccomp:\t2"), "{output}");
    let pid = std::env::var("BOXR_CRI_TEST_INIT_PID").unwrap();
    for namespace in ["user", "pid", "net", "ipc", "uts", "mnt", "cgroup"] {
        let response = client()
            .await
            .exec_sync(request(&format!("readlink /proc/self/ns/{namespace}"), 10))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.exit_code, 0);
        assert_eq!(
            String::from_utf8(response.stdout).unwrap().trim(),
            std::fs::read_link(format!("/proc/{pid}/ns/{namespace}"))
                .unwrap()
                .to_str()
                .unwrap()
        );
    }
    assert!(exec_groups().is_empty());
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture"]
async fn exec_preserves_binary_stdout_stderr_and_actual_exit_status() {
    let response = client()
        .await
        .exec_sync(request(
            r"printf '\000\377'; printf '\000\376' >&2; exit 7",
            10,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.stdout, [0, 255]);
    assert_eq!(response.stderr, [0, 254]);
    assert_eq!(response.exit_code, 7);
    assert!(exec_groups().is_empty());
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture"]
async fn exec_timeout_kills_descendants_and_keeps_the_container_running() {
    let mut client = client().await;
    let error = client
        .exec_sync(request(
            "sleep 30 & echo \"$!\" > /tmp/boxr-exec-timeout.pid; wait",
            1,
        ))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::DeadlineExceeded);
    let response = client.exec_sync(request("pid=$(cat /tmp/boxr-exec-timeout.pid); for i in 1 2 3 4 5; do test ! -d /proc/$pid && exit 0; sleep 0.1; done; exit 1", 5))
        .await.unwrap().into_inner();
    assert_eq!(response.exit_code, 0);
    let status = client
        .container_status(ContainerStatusRequest {
            container_id: request("", 0).container_id,
            verbose: false,
        })
        .await
        .unwrap()
        .into_inner()
        .status
        .unwrap();
    assert_eq!(status.state, ContainerState::ContainerRunning as i32);
    assert!(exec_groups().is_empty());
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture"]
async fn exec_discards_excess_output_per_stream_without_stopping_the_command() {
    let response = client()
        .await
        .exec_sync(request(
            "head -c 16785408 /dev/zero; head -c 16785408 /dev/zero >&2; exit 9",
            20,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.stdout.len(), 16 * 1024 * 1024);
    assert_eq!(response.stderr.len(), 16 * 1024 * 1024);
    assert!(
        response
            .stdout
            .iter()
            .chain(&response.stderr)
            .all(|byte| *byte == 0)
    );
    assert_eq!(response.exit_code, 9);
    assert!(exec_groups().is_empty());
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture"]
async fn exec_reports_setup_failure_instead_of_an_invented_command_status() {
    let mut command = request("", 10);
    command.cmd = vec!["/not-a-container-command".into()];
    let error = client().await.exec_sync(command).await.unwrap_err();
    assert_eq!(error.code(), Code::Internal);
    assert!(
        error.message().contains("executing container command"),
        "{error}"
    );
    assert!(exec_groups().is_empty());
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture"]
async fn exec_client_cancellation_cleans_up_its_private_cgroup() {
    let mut client = client().await;
    let result = tokio::time::timeout(
        Duration::from_millis(300),
        client.exec_sync(request("sleep 30 & wait", 0)),
    )
    .await;
    assert!(result.is_err());
    drop(client);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !exec_groups().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("cancelled exec left running processes");
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture and the real crictl client"]
async fn streaming_exec_preserves_large_binary_duplex_io_and_separate_stderr() {
    use tokio::io::AsyncWriteExt;
    let crictl = std::env::var_os("BOXR_CRI_TEST_CRICTL").expect("real crictl binary is required");
    let mut process = tokio::process::Command::new(crictl)
        .args(["--config", "/dev/null", "--runtime-endpoint"])
        .arg(format!(
            "unix://{}",
            std::env::var("BOXR_CRI_TEST_SOCKET").unwrap()
        ))
        .args(["exec", "-i"])
        .arg(request("", 0).container_id)
        .args(["/bin/sh", "-c", r"cat; printf '\000\376' >&2"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let data: Vec<u8> = (0..524288).map(|index| (index % 256) as u8).collect();
    let mut input = process.stdin.take().unwrap();
    let ((), output) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(
            async {
                input.write_all(&data).await.unwrap();
                input.shutdown().await.unwrap();
                drop(input);
            },
            process.wait_with_output(),
        )
    })
    .await
    .unwrap();
    let output = output.unwrap();
    assert!(
        output.stdout == data,
        "binary output mismatch: {} bytes instead of {}",
        output.stdout.len(),
        data.len()
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stderr, [0, 254]);
    assert!(exec_groups().is_empty());
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture"]
async fn streaming_exec_terminal_resizes_and_consumes_single_use_authenticated_urls() {
    use axum::{body::Bytes, http::HeaderMap};
    use spdystream_rs::{
        Frame,
        frame::{DataFrame, SynStreamFrame},
        framer::Framer,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let url = client()
        .await
        .exec(ExecRequest {
            container_id: request("", 0).container_id,
            cmd: vec![
                "/bin/sh".into(),
                "-c".into(),
                "read ready; stty size; test -t 0 && test -t 1 && test -t 2 && exit 9".into(),
            ],
            tty: true,
            stdin: true,
            stdout: true,
            stderr: false,
        })
        .await
        .unwrap()
        .into_inner()
        .url;
    let parsed = reqwest::Url::parse(&url).unwrap();
    assert_eq!(parsed.host_str(), Some("127.0.0.1"));
    let http = reqwest::Client::new();
    let mut forged = url.clone();
    let last = forged.pop().unwrap();
    forged.push(if last == '0' { '1' } else { '0' });
    assert_eq!(
        http.post(forged)
            .header("Upgrade", "SPDY/3.1")
            .header("X-Stream-Protocol-Version", "v4.channel.k8s.io")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", parsed.port().unwrap()))
        .await
        .unwrap();
    socket.write_all(format!(
        "POST {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: Upgrade\r\nUpgrade: SPDY/3.1\r\nX-Stream-Protocol-Version: v4.channel.k8s.io\r\n\r\n",
        parsed.path(), parsed.port().unwrap()
    ).as_bytes()).await.unwrap();
    let mut response = Vec::new();
    while !response.ends_with(b"\r\n\r\n") {
        assert!(response.len() < 8192);
        response.push(socket.read_u8().await.unwrap());
    }
    assert!(response.starts_with(b"HTTP/1.1 101"));
    let (read, write) = tokio::io::split(socket);
    let mut frames = Framer::new(write, read);
    for (id, kind) in [(1, "error"), (3, "stdout"), (5, "stdin"), (7, "resize")] {
        let mut headers = HeaderMap::new();
        headers.insert("streamtype", kind.parse().unwrap());
        frames
            .write_frame(&Frame::SynStream(SynStreamFrame {
                stream_id: id,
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
    frames
        .write_frame(&Frame::Data(DataFrame {
            stream_id: 5,
            flags: 0,
            data: Bytes::from_static(b"go\n"),
        }))
        .await
        .unwrap();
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
                    _ => panic!("unexpected output stream"),
                }
            }
        }
    })
    .await
    .unwrap();
    assert!(
        String::from_utf8_lossy(&output).contains("37 121"),
        "{output:?}"
    );
    let status: serde_json::Value = serde_json::from_slice(&status).unwrap();
    assert_eq!(status["status"], "Failure");
    assert_eq!(status["reason"], "NonZeroExitCode");
    assert_eq!(status["details"]["causes"][0]["message"], "9");
    assert_eq!(
        http.post(url)
            .header("Upgrade", "SPDY/3.1")
            .header("X-Stream-Protocol-Version", "v4.channel.k8s.io")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
    assert!(exec_groups().is_empty());
}

#[tokio::test]
#[ignore = "requires an isolated delegated Linux CRI fixture and the real crictl client"]
async fn streaming_exec_disconnect_kills_its_descendants_without_stopping_the_container() {
    let crictl = std::env::var_os("BOXR_CRI_TEST_CRICTL").expect("real crictl binary is required");
    let mut process = tokio::process::Command::new(crictl)
        .args(["--config", "/dev/null", "--runtime-endpoint"])
        .arg(format!(
            "unix://{}",
            std::env::var("BOXR_CRI_TEST_SOCKET").unwrap()
        ))
        .arg("exec")
        .arg(request("", 0).container_id)
        .args(["/bin/sh", "-c", "sleep 30 & wait"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            assert!(process.try_wait().unwrap().is_none());
            if exec_groups().iter().any(|group| {
                std::fs::read_to_string(group.join("cgroup.events"))
                    .unwrap()
                    .contains("populated 1")
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("streaming command did not start");
    process.kill().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !exec_groups().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("streaming disconnect left running processes");
    let result = client()
        .await
        .exec_sync(request("true", 5))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(result.exit_code, 0);
}
