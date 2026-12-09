use super::*;
use axum::{Router, routing::get};

const CONFIG: &str = r#"{"architecture":"amd64","os":"linux"}"#;
const MANIFEST: &str = r#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:unused","size":1},"layers":[]}"#;

fn digest(data: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(data.as_bytes())))
}

#[tokio::test]
async fn rejects_modified_registry_manifest_and_config() {
    let app = Router::new()
        .route("/v2/", get(|| async { "ok" }))
        .route("/v2/test/manifests/{digest}", get(|| async { MANIFEST }))
        .route("/v2/test/blobs/{digest}", get(|| async { CONFIG }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut client = RegistryClient::for_registry(&address.to_string());
    client.use_http = true;
    let mut reference = ImageReference {
        registry: address.to_string(),
        repository: "test".into(),
        tag: "latest".into(),
        digest: Some(digest(MANIFEST)),
    };
    assert!(
        client
            .fetch_manifest_with_platform(&reference, None)
            .await
            .is_ok()
    );
    reference.digest = Some(digest("different manifest"));
    let error = client
        .fetch_manifest_with_platform(&reference, None)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("verifying manifest digest"));

    let mut descriptor = Descriptor {
        media_type: media_types::OCI_IMAGE_CONFIG_V1.into(),
        digest: digest(CONFIG),
        size: CONFIG.len() as i64,
        platform: None,
        annotations: None,
    };
    assert!(
        client
            .fetch_config_blob(&reference, &descriptor)
            .await
            .is_ok()
    );
    descriptor.digest = digest("different config");
    let error = client
        .fetch_config_blob(&reference, &descriptor)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("verifying image configuration digest"));
    server.abort();
}

#[test]
fn blob_download_does_not_publish_mismatched_content() {
    let dir = tempfile::tempdir().unwrap();
    let temp = dir.path().join("blob.download");
    let destination = dir.path().join("blob");
    let mut file = File::create(&temp).unwrap();
    file.write_all(b"payload").unwrap();
    let mut hasher = Sha256::new();
    hasher.update(b"payload");
    assert!(finish_blob_download(file, &temp, &destination, hasher, &digest("other")).is_err());
    assert!(!temp.exists());
    assert!(!destination.exists());

    let mut file = File::create(&temp).unwrap();
    file.write_all(b"payload").unwrap();
    let mut hasher = Sha256::new();
    hasher.update(b"payload");
    finish_blob_download(file, &temp, &destination, hasher, &digest("payload")).unwrap();
    assert_eq!(fs::read(destination).unwrap(), b"payload");
}

#[tokio::test]
async fn rejects_unsafe_layer_digest_before_touching_cached_files() {
    const BAD_MANIFEST: &str = r#"{"schemaVersion":2,"config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:unused","size":1},"layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar","digest":"../../outside","size":1}]}"#;
    let app = Router::new()
        .route("/v2/", get(|| async { "ok" }))
        .route("/v2/test/manifests/{tag}", get(|| async { BAD_MANIFEST }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut client = RegistryClient::for_registry(&address.to_string());
    client.use_http = true;
    let reference = ImageReference {
        registry: address.to_string(),
        repository: "test".into(),
        tag: "latest".into(),
        digest: None,
    };
    let error = client.fetch_manifest(&reference).await.unwrap_err();
    assert!(format!("{error:#}").contains("validating layer digest"));

    let dir = tempfile::tempdir().unwrap();
    let existing = dir.path().join("existing");
    fs::write(&existing, b"preserve").unwrap();
    let descriptor = Descriptor {
        media_type: media_types::OCI_LAYER_TAR.into(),
        digest: "../../outside".into(),
        size: 1,
        platform: None,
        annotations: None,
    };
    let error = client
        .download_blob_to_file(&reference, &descriptor, &existing)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("validating blob digest"));
    assert_eq!(fs::read(existing).unwrap(), b"preserve");
    server.abort();
}
