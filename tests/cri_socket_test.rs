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
