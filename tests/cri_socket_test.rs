#![cfg(unix)]

use boxr::cri::v1::{
    ImageFilter, ImageSpec, ImageStatusRequest, ListImagesRequest, RemoveImageRequest,
    RunPodSandboxRequest, StatusRequest, StreamImagesRequest, VersionRequest,
    image_service_client::ImageServiceClient, runtime_service_client::RuntimeServiceClient,
};
use boxr::oci::image::{ExecutionConfig, ImageConfig, RootFsConfig};
use boxr::storage::{ImageRecord, ImageStore};
use hyper_util::rt::TokioIo;
use std::time::Duration;
use tokio::net::UnixStream;
use tonic::{Code, transport::Endpoint};
use tower::service_fn;

#[tokio::test]
async fn grpc_unix_socket_reports_not_ready_and_rejects_invalid_sandbox_requests() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("cri.sock");
    let server_path = socket.clone();
    let images_dir = dir.path().join("images");
    let store = ImageStore::with_home(images_dir.clone());
    let first = ImageRecord {
        id: "abcdef".into(),
        reference: "library/alpine".into(),
        tag: "latest".into(),
        registry: "registry-1.docker.io".into(),
        manifest_digest: "sha256:manifest".into(),
        config_digest: "sha256:config".into(),
        size_bytes: 4096,
        created_at: chrono::Utc::now(),
        rootfs_path: "/unused".into(),
        config: ImageConfig {
            architecture: "amd64".into(),
            os: "linux".into(),
            config: Some(ExecutionConfig {
                user: Some("1000:1000".into()),
                ..Default::default()
            }),
            rootfs: Some(RootFsConfig {
                fs_type: "layers".into(),
                diff_ids: vec!["sha256:layer".into()],
            }),
            history: Vec::new(),
        },
    };
    store.add(first.clone()).unwrap();
    store
        .add(ImageRecord {
            tag: "3.19".into(),
            ..first.clone()
        })
        .unwrap();
    store
        .add(ImageRecord {
            id: "another".into(),
            reference: "library/busybox".into(),
            manifest_digest: "sha256:another-manifest".into(),
            config_digest: "sha256:another-config".into(),
            ..first
        })
        .unwrap();
    let mut server =
        tokio::spawn(async move { boxr::cri::serve_with_image_store(&server_path, store).await });

    tokio::time::timeout(Duration::from_secs(5), async {
        while !socket.exists() {
            if server.is_finished() {
                panic!(
                    "CRI server exited before binding: {:?}",
                    (&mut server).await
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let channel = tokio::time::timeout(
        Duration::from_secs(5),
        Endpoint::from_static("http://[::]:50051").connect_with_connector(service_fn(move |_| {
            let socket = socket.clone();
            async move { UnixStream::connect(socket).await.map(TokioIo::new) }
        })),
    )
    .await
    .expect("connecting to CRI timed out")
    .unwrap();
    let mut runtime = RuntimeServiceClient::new(channel.clone());
    let version = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.version(VersionRequest {
            version: "0.1.0".into(),
        }),
    )
    .await
    .expect("CRI version timed out")
    .unwrap()
    .into_inner();
    assert_eq!(version.runtime_name, "boxr");
    assert_eq!(version.runtime_api_version, "v1");
    let status = runtime
        .status(StatusRequest { verbose: false })
        .await
        .unwrap()
        .into_inner()
        .status
        .unwrap();
    assert_eq!(status.conditions.len(), 2);
    assert!(
        status
            .conditions
            .iter()
            .any(|condition| condition.r#type == "RuntimeReady" && !condition.status)
    );
    assert!(
        status
            .conditions
            .iter()
            .any(|condition| condition.r#type == "NetworkReady")
    );
    assert_eq!(
        runtime
            .run_pod_sandbox(RunPodSandboxRequest::default())
            .await
            .unwrap_err()
            .code(),
        if cfg!(target_os = "linux") {
            Code::InvalidArgument
        } else {
            Code::Unimplemented
        }
    );
    let mut images = ImageServiceClient::new(channel);
    assert_eq!(
        images
            .list_images(ListImagesRequest {
                filter: Some(ImageFilter {
                    image: Some(ImageSpec::default()),
                }),
            })
            .await
            .unwrap()
            .into_inner()
            .images
            .len(),
        2
    );
    let spec = ImageSpec {
        image: "alpine".into(),
        ..Default::default()
    };
    let listed = images
        .list_images(ListImagesRequest {
            filter: Some(ImageFilter {
                image: Some(spec.clone()),
            }),
        })
        .await
        .unwrap()
        .into_inner()
        .images;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "sha256:config");
    assert_eq!(listed[0].uid.as_ref().unwrap().value, 1000);
    assert_eq!(listed[0].repo_tags.len(), 2);
    let mut stream = images
        .stream_images(StreamImagesRequest { filter: None })
        .await
        .unwrap()
        .into_inner();
    let first_id = stream.message().await.unwrap().unwrap().images[0]
        .id
        .clone();
    let second_id = stream.message().await.unwrap().unwrap().images[0]
        .id
        .clone();
    assert_eq!(
        [first_id.as_str(), second_id.as_str()],
        ["sha256:another-config", "sha256:config"]
    );
    assert!(stream.message().await.unwrap().is_none());
    let status = images
        .image_status(ImageStatusRequest {
            image: Some(spec.clone()),
            verbose: true,
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(status.image.unwrap().size, 4096);
    let info: serde_json::Value = serde_json::from_str(&status.info["image"]).unwrap();
    assert_eq!(info["architecture"], "amd64");
    assert_eq!(info["diff_ids"][0], "sha256:layer");
    assert!(
        images
            .image_status(ImageStatusRequest {
                image: Some(spec),
                verbose: false
            })
            .await
            .unwrap()
            .into_inner()
            .info
            .is_empty()
    );
    images
        .remove_image(RemoveImageRequest {
            image: Some(ImageSpec {
                image: "alpine".into(),
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    assert!(
        images
            .image_status(ImageStatusRequest {
                image: Some(ImageSpec {
                    image: "alpine:3.19".into(),
                    ..Default::default()
                }),
                verbose: false,
            })
            .await
            .unwrap()
            .into_inner()
            .image
            .is_none()
    );
    assert_eq!(
        images
            .list_images(ListImagesRequest::default())
            .await
            .unwrap()
            .into_inner()
            .images
            .len(),
        1
    );
    images
        .remove_image(RemoveImageRequest {
            image: Some(ImageSpec {
                image: "alpine".into(),
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    assert_eq!(
        images
            .remove_image(RemoveImageRequest::default())
            .await
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
    std::fs::write(images_dir.join("images.json"), "not-json").unwrap();
    assert_eq!(
        images
            .list_images(ListImagesRequest::default())
            .await
            .unwrap_err()
            .code(),
        Code::Internal
    );
    assert_eq!(
        images
            .remove_image(RemoveImageRequest {
                image: Some(ImageSpec {
                    image: "busybox".into(),
                    ..Default::default()
                }),
            })
            .await
            .unwrap_err()
            .code(),
        Code::Internal
    );
    server.abort();
}

#[tokio::test]
async fn refuses_to_replace_an_existing_socket_path() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.path().join("cri.sock");
    std::fs::write(&path, "keep").unwrap();
    assert!(boxr::cri::serve(&path).await.is_err());
    assert_eq!(std::fs::read_to_string(path).unwrap(), "keep");
}

#[tokio::test]
async fn refuses_a_socket_directory_accessible_to_other_users() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = dir.path().join("cri.sock");
    assert!(boxr::cri::serve(&path).await.is_err());
    assert!(!path.exists());
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn grpc_list_streams_preserve_filters_and_finish_without_empty_batches() {
    use boxr::cri::v1::{
        ContainerConfig, ContainerFilter, ContainerStatsFilter, ListContainersRequest,
        ListPodSandboxMetricsRequest, ListPodSandboxRequest, PodSandboxConfig, PodSandboxFilter,
        StreamContainerStatsRequest, StreamContainersRequest, StreamPodSandboxMetricsRequest,
        StreamPodSandboxesRequest,
    };
    use prost::Message;
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let home = dir.path().join("home");
    let state_dir = home.join("cri");
    std::fs::create_dir_all(&state_dir).unwrap();
    let root = "/sys/fs/cgroup/boxr-cri";
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let start_time: u64 = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap();
    let process = serde_json::json!({
        "pid": std::process::id(),
        "start_time": start_time,
        "boot_id": std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap(),
    });
    let mut pods = serde_json::Map::new();
    let mut containers = serde_json::Map::new();
    for (pod_char, container_char, label) in [('a', 'c', "first"), ('b', 'd', "second")] {
        let pod = pod_char.to_string().repeat(64);
        let container = container_char.to_string().repeat(64);
        let cgroup = format!("{root}/pod_{pod}");
        let labels = HashMap::from([("app".to_owned(), label.to_owned())]);
        pods.insert(pod.clone(), serde_json::json!({
            "id": pod, "config": PodSandboxConfig { labels: labels.clone(), ..Default::default() }.encode_to_vec(),
            "created_at": 1, "stopped": false, "process": process, "cgroup": cgroup, "ip": ""
        }));
        containers.insert(
            container.clone(),
            serde_json::json!({
                "id": container, "sandbox_id": pod,
                "config": ContainerConfig { labels, ..Default::default() }.encode_to_vec(),
                "image_ref": "sha256:test", "created_at": 1, "creating": false, "started_at": 0,
                "finished_at": 0, "exit_code": null, "process": null,
                "cgroup": format!("{cgroup}/{container}")
            }),
        );
    }
    std::fs::write(
        state_dir.join("state.json"),
        serde_json::to_vec(&serde_json::json!({
            "cgroup_root": root, "cgroup_roots": [root], "sandboxes": pods, "containers": containers
        }))
        .unwrap(),
    )
    .unwrap();
    let socket = dir.path().join("cri.sock");
    let server_path = socket.clone();
    let server = tokio::spawn(async move {
        boxr::cri::serve_with_image_store(&server_path, ImageStore::with_home(home)).await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !socket.exists() {
            assert!(!server.is_finished(), "CRI server exited before binding");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let channel = Endpoint::from_static("http://[::]:50051")
        .connect_with_connector(service_fn(move |_| {
            let socket = socket.clone();
            async move { UnixStream::connect(socket).await.map(TokioIo::new) }
        }))
        .await
        .unwrap();
    let mut runtime = RuntimeServiceClient::new(channel);

    let expected = runtime
        .list_pod_sandbox(ListPodSandboxRequest::default())
        .await
        .unwrap()
        .into_inner()
        .items;
    assert_eq!(expected.len(), 2);
    let mut stream = runtime
        .stream_pod_sandboxes(StreamPodSandboxesRequest::default())
        .await
        .unwrap()
        .into_inner();
    let mut actual = Vec::new();
    while let Some(batch) = stream.message().await.unwrap() {
        assert_eq!(batch.pod_sandboxes.len(), 1);
        actual.extend(batch.pod_sandboxes);
    }
    assert_eq!(actual, expected);
    let filter = PodSandboxFilter {
        label_selector: HashMap::from([("app".into(), "second".into())]),
        ..Default::default()
    };
    let mut stream = runtime
        .stream_pod_sandboxes(StreamPodSandboxesRequest {
            filter: Some(filter),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        stream.message().await.unwrap().unwrap().pod_sandboxes[0].id,
        "b".repeat(64)
    );
    assert!(stream.message().await.unwrap().is_none());

    let expected = runtime
        .list_containers(ListContainersRequest::default())
        .await
        .unwrap()
        .into_inner()
        .containers;
    assert_eq!(expected.len(), 2);
    let mut stream = runtime
        .stream_containers(StreamContainersRequest::default())
        .await
        .unwrap()
        .into_inner();
    let mut actual = Vec::new();
    while let Some(batch) = stream.message().await.unwrap() {
        assert_eq!(batch.containers.len(), 1);
        actual.extend(batch.containers);
    }
    assert_eq!(actual, expected);
    let filter = ContainerFilter {
        pod_sandbox_id: "a".repeat(64),
        ..Default::default()
    };
    let mut stream = runtime
        .stream_containers(StreamContainersRequest {
            filter: Some(filter),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        stream.message().await.unwrap().unwrap().containers[0].id,
        "c".repeat(64)
    );
    assert!(stream.message().await.unwrap().is_none());

    let mut stream = runtime
        .stream_container_stats(StreamContainerStatsRequest {
            filter: Some(ContainerStatsFilter::default()),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(stream.message().await.unwrap().is_none());
    let expected = runtime
        .list_pod_sandbox_metrics(ListPodSandboxMetricsRequest {})
        .await
        .unwrap()
        .into_inner()
        .pod_metrics;
    assert_eq!(expected.len(), 2);
    let mut stream = runtime
        .stream_pod_sandbox_metrics(StreamPodSandboxMetricsRequest {})
        .await
        .unwrap()
        .into_inner();
    let mut actual = Vec::new();
    while let Some(batch) = stream.message().await.unwrap() {
        assert_eq!(batch.pod_sandbox_metrics.len(), 1);
        actual.extend(batch.pod_sandbox_metrics);
    }
    assert_eq!(actual, expected);
    server.abort();
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn grpc_cli_survives_disconnected_clients_and_sigpipe() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("cri.sock");
    let binary = std::env::var_os("BOXR_CRI_TEST_BINARY")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_boxr").into());
    let diagnostics = dir.path().join("server.log");
    let mut server = tokio::process::Command::new(binary)
        .args(["cri", "--socket"])
        .arg(&socket)
        .env("BOXR_HOME", dir.path().join("home"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(&diagnostics).unwrap())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !socket.exists() {
            assert!(
                server.try_wait().unwrap().is_none(),
                "{}",
                std::fs::read_to_string(&diagnostics).unwrap()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    for _ in 0..8 {
        drop(UnixStream::connect(&socket).await.unwrap());
    }
    assert_eq!(
        unsafe { libc::kill(server.id().unwrap() as i32, libc::SIGPIPE) },
        0
    );
    let channel = Endpoint::from_static("http://[::]:50051")
        .connect_with_connector(service_fn(move |_| {
            let socket = socket.clone();
            async move { UnixStream::connect(socket).await.map(TokioIo::new) }
        }))
        .await
        .unwrap();
    let version = RuntimeServiceClient::new(channel)
        .version(VersionRequest::default())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(version.runtime_name, "boxr");
    server.kill().await.unwrap();
}
