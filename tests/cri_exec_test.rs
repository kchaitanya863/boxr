#![cfg(target_os = "linux")]

use boxr::cri::v1::{
    ContainerState, ContainerStatusRequest, ExecSyncRequest,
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
