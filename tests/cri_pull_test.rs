#![cfg(unix)]

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::{Router, routing::get};
use boxr::cri::v1::{
    AuthConfig, ImageFsInfoRequest, ImageSpec, ImageStatusRequest, PullImageRequest,
    RemoveImageRequest, image_service_client::ImageServiceClient,
};
use boxr::storage::ImageStore;
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use std::net::TcpListener;
use std::process::Command;
use std::time::Duration;
use tokio::net::UnixStream;
use tonic::transport::Endpoint;
use tower::service_fn;

#[derive(Clone)]
struct Registry {
    manifest: Vec<u8>,
    config: Vec<u8>,
    config_digest: String,
    layer: Vec<u8>,
    layer_digest: String,
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

fn fixture() -> Registry {
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(5);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append_data(&mut header, "hello", &b"world"[..])
        .unwrap();
    let layer = tar.into_inner().unwrap();
    let layer_digest = digest(&layer);
    let config = serde_json::to_vec(&serde_json::json!({
        "architecture": "amd64", "os": "linux",
        "rootfs": {"type": "layers", "diff_ids": [layer_digest]}
    }))
    .unwrap();
    let config_digest = digest(&config);
    let manifest = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": config_digest, "size": config.len()},
        "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar", "digest": layer_digest, "size": layer.len()}]
    })).unwrap();
    Registry {
        manifest,
        config,
        config_digest,
        layer,
        layer_digest,
    }
}

fn authorized(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        == Some("Basic dXNlcjpwYXNz")
}

async fn manifest(State(registry): State<Registry>, headers: HeaderMap) -> (StatusCode, Vec<u8>) {
    if authorized(&headers) {
        (StatusCode::OK, registry.manifest)
    } else {
        (StatusCode::UNAUTHORIZED, Vec::new())
    }
}

async fn blob(
    State(registry): State<Registry>,
    AxumPath(digest): AxumPath<String>,
    headers: HeaderMap,
) -> (StatusCode, Vec<u8>) {
    if !authorized(&headers) {
        return (StatusCode::UNAUTHORIZED, Vec::new());
    }
    if digest == registry.config_digest {
        (StatusCode::OK, registry.config)
    } else if digest == registry.layer_digest {
        (StatusCode::OK, registry.layer)
    } else {
        (StatusCode::NOT_FOUND, Vec::new())
    }
}

#[test]
fn grpc_pulls_authenticated_image_without_replacing_existing_rootfs() {
    if let Ok(port) = std::env::var("BOXR_CRI_PULL_TEST_PORT") {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(run_grpc_pull_test(port.parse().unwrap()));
        return;
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("registries.conf");
    std::fs::write(&config, format!("[[registry]]\nprefix = \"127.0.0.1:{port}\"\nlocation = \"127.0.0.1:{port}\"\ninsecure = true\n")).unwrap();
    drop(listener);
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "grpc_pulls_authenticated_image_without_replacing_existing_rootfs",
            "--nocapture",
        ])
        .env("BOXR_CRI_PULL_TEST_PORT", port.to_string())
        .env("CONTAINERS_REGISTRIES_CONF", config)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "child test failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn run_grpc_pull_test(port: u16) {
    use std::os::unix::fs::PermissionsExt;
    let registry = fixture();
    let app = Router::new()
        .route("/v2/", get(|| async { "ok" }))
        .route("/v2/test/manifests/latest", get(manifest))
        .route("/v2/test/blobs/{digest}", get(blob))
        .with_state(registry.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    let registry_server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = dir.path().join("cri.sock");
    let server_path = socket.clone();
    let images_dir = dir.path().join("store");
    std::fs::create_dir(&images_dir).unwrap();
    let store = ImageStore::with_home(images_dir.clone());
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
    let channel = Endpoint::from_static("http://[::]:50051")
        .connect_with_connector(service_fn(move |_| {
            let socket = socket.clone();
            async move { UnixStream::connect(socket).await.map(TokioIo::new) }
        }))
        .await
        .unwrap();
    let mut client = ImageServiceClient::new(channel);
    let before = client
        .image_fs_info(ImageFsInfoRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(before.image_filesystems.len(), 1);
    assert!(before.image_filesystems[0].timestamp > 0);
    assert_eq!(
        before.image_filesystems[0]
            .used_bytes
            .as_ref()
            .unwrap()
            .value,
        0
    );
    let request = PullImageRequest {
        image: Some(ImageSpec {
            image: format!("127.0.0.1:{port}/test:latest"),
            ..Default::default()
        }),
        auth: Some(AuthConfig {
            username: "user".into(),
            password: "pass".into(),
            server_address: format!("127.0.0.1:{port}"),
            ..Default::default()
        }),
        sandbox_config: None,
    };
    let mut wrong = request.clone();
    wrong.auth.as_mut().unwrap().password = "wrong".into();
    assert!(client.pull_image(wrong).await.is_err());
    assert!(
        ImageStore::with_home(images_dir.clone())
            .list_primary_checked()
            .unwrap()
            .is_empty()
    );
    let response = client
        .pull_image(request.clone())
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.image_ref, registry.config_digest);
    let store = ImageStore::with_home(images_dir);
    let first = store.list_primary_checked().unwrap().pop().unwrap();
    assert_eq!(
        std::fs::read(std::path::Path::new(&first.rootfs_path).join("hello")).unwrap(),
        b"world"
    );
    std::fs::write(
        std::path::Path::new(&first.rootfs_path).join("sentinel"),
        b"keep",
    )
    .unwrap();
    assert_eq!(
        client
            .pull_image(request)
            .await
            .unwrap()
            .into_inner()
            .image_ref,
        response.image_ref
    );
    assert_eq!(
        std::fs::read(std::path::Path::new(&first.rootfs_path).join("sentinel")).unwrap(),
        b"keep"
    );
    let after = client
        .image_fs_info(ImageFsInfoRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(
        after.image_filesystems[0]
            .used_bytes
            .as_ref()
            .unwrap()
            .value
            > 0
    );
    let image = ImageSpec {
        image: response.image_ref.clone(),
        ..Default::default()
    };
    let active = dir.path().join("active");
    let snapshot = boxr::storage::overlay::OverlayDriver::create_cow_layer(
        &active,
        std::path::Path::new(&first.rootfs_path),
    )
    .unwrap();
    let latest = store.find(&response.image_ref).unwrap();
    let mut shared = latest.clone();
    shared.reference = "shared".into();
    shared.id = digest(b"another image sharing the same rootfs");
    shared.config_digest = shared.id.clone();
    store.add_primary_checked(shared.clone()).unwrap();
    client
        .remove_image(RemoveImageRequest {
            image: Some(image.clone()),
        })
        .await
        .unwrap();
    assert!(
        client
            .image_status(ImageStatusRequest {
                image: Some(image),
                verbose: false,
            })
            .await
            .unwrap()
            .into_inner()
            .image
            .is_none()
    );
    assert!(!std::path::Path::new(&first.rootfs_path).exists());
    assert!(std::path::Path::new(&latest.rootfs_path).exists());
    assert_eq!(
        std::fs::read(snapshot.merged_dir.join("sentinel")).unwrap(),
        b"keep"
    );
    client
        .remove_image(RemoveImageRequest {
            image: Some(ImageSpec {
                image: shared.id,
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    assert!(!std::path::Path::new(&latest.rootfs_path).exists());
    let reclaimed = client
        .image_fs_info(ImageFsInfoRequest {})
        .await
        .unwrap()
        .into_inner();
    assert!(
        reclaimed.image_filesystems[0]
            .used_bytes
            .as_ref()
            .unwrap()
            .value
            < after.image_filesystems[0]
                .used_bytes
                .as_ref()
                .unwrap()
                .value
    );
    server.abort();
    registry_server.abort();
}
