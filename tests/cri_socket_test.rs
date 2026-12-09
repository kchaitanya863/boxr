#![cfg(unix)]

use boxr::cri::v1::{
    ImageFilter, ImageSpec, ImageStatusRequest, ListImagesRequest, RunPodSandboxRequest,
    StatusRequest, VersionRequest, image_service_client::ImageServiceClient,
    runtime_service_client::RuntimeServiceClient,
};
use boxr::oci::image::{ExecutionConfig, ImageConfig};
use boxr::storage::{ImageRecord, ImageStore};
use hyper_util::rt::TokioIo;
use std::time::Duration;
use tokio::net::UnixStream;
use tonic::{Code, transport::Endpoint};
use tower::service_fn;

#[tokio::test]
async fn grpc_unix_socket_reports_not_ready_and_rejects_unimplemented_operations() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("cri.sock");
    let server_path = socket.clone();
    let images_dir = dir.path().join("images");
    let store = ImageStore::with_home(images_dir.clone());
    store
        .add(ImageRecord {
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
                rootfs: None,
                history: Vec::new(),
            },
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
    assert!(status.conditions.iter().all(|condition| !condition.status));
    assert_eq!(
        runtime
            .run_pod_sandbox(RunPodSandboxRequest::default())
            .await
            .unwrap_err()
            .code(),
        Code::Unimplemented
    );
    let mut images = ImageServiceClient::new(channel);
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
    assert_eq!(
        images
            .image_status(ImageStatusRequest {
                image: Some(spec),
                verbose: false
            })
            .await
            .unwrap()
            .into_inner()
            .image
            .unwrap()
            .size,
        4096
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
