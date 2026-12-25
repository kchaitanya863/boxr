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

#[tokio::test]
async fn request_clients_keep_credentials_separate() {
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::IntoResponse;

    async fn ping(headers: HeaderMap) -> impl IntoResponse {
        let auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        if matches!(
            auth,
            Some("Basic dXNlcjE6cGFzczE=" | "Basic dXNlcjI6cGFzczI=")
        ) {
            StatusCode::OK.into_response()
        } else {
            (
                StatusCode::UNAUTHORIZED,
                [(header::WWW_AUTHENTICATE, "Basic realm=\"test\"")],
            )
                .into_response()
        }
    }

    async fn manifest(
        axum::extract::Path(repository): axum::extract::Path<String>,
        headers: HeaderMap,
    ) -> impl IntoResponse {
        let expected = match repository.as_str() {
            "one" => "Basic dXNlcjE6cGFzczE=",
            "two" => "Basic dXNlcjI6cGFzczI=",
            _ => "",
        };
        if headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            == Some(expected)
        {
            (StatusCode::OK, MANIFEST).into_response()
        } else {
            StatusCode::UNAUTHORIZED.into_response()
        }
    }

    let app = Router::new()
        .route("/v2/", get(ping))
        .route("/v2/{repository}/manifests/latest", get(manifest));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let pull = |repository: &'static str, user: &'static str, password: &'static str| {
        let address = address.clone();
        async move {
            let mut client =
                RegistryClient::for_request(&address, Some((user.to_owned(), password.to_owned())));
            client.use_http = true;
            let reference = ImageReference {
                registry: address,
                repository: repository.into(),
                tag: "latest".into(),
                digest: None,
            };
            client.fetch_manifest(&reference).await
        }
    };
    let (one, two) = tokio::join!(pull("one", "user1", "pass1"), pull("two", "user2", "pass2"));
    assert!(one.is_ok());
    assert!(two.is_ok());
    assert!(pull("one", "user2", "pass2").await.is_err());
    assert!(
        RegistryClient::for_request(&address, None)
            .store_credentials(&ImageReference {
                registry: address,
                repository: "one".into(),
                tag: "latest".into(),
                digest: None,
            })
            .is_none()
    );
    server.abort();
}

#[tokio::test]
async fn request_credentials_are_used_when_registry_ping_is_public() {
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::IntoResponse;

    async fn manifest(headers: HeaderMap) -> impl IntoResponse {
        if headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            == Some("Basic dXNlcjE6cGFzczE=")
        {
            (StatusCode::OK, MANIFEST).into_response()
        } else {
            StatusCode::UNAUTHORIZED.into_response()
        }
    }

    let app = Router::new()
        .route("/v2/", get(|| async { "ok" }))
        .route("/v2/test/manifests/latest", get(manifest));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut client = RegistryClient::for_request(&address, Some(("user1".into(), "pass1".into())));
    client.use_http = true;
    let reference = ImageReference {
        registry: address,
        repository: "test".into(),
        tag: "latest".into(),
        digest: None,
    };
    assert!(client.fetch_manifest(&reference).await.is_ok());
    server.abort();
}

#[tokio::test]
async fn request_tokens_authenticate_without_using_other_credentials() {
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::IntoResponse;
    use axum::routing::post;

    async fn ping(State(realm): State<String>, headers: HeaderMap) -> impl IntoResponse {
        if headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            == Some("Bearer access")
        {
            StatusCode::OK.into_response()
        } else {
            (
                StatusCode::UNAUTHORIZED,
                [(
                    header::WWW_AUTHENTICATE,
                    format!("Bearer realm=\"{realm}\",service=\"test\""),
                )],
            )
                .into_response()
        }
    }

    async fn token(body: String) -> impl IntoResponse {
        if body.contains("grant_type=refresh_token") && body.contains("refresh_token=identity") {
            (StatusCode::OK, r#"{"access_token":"access"}"#)
        } else {
            (StatusCode::UNAUTHORIZED, "{}")
        }
    }

    async fn manifest(headers: HeaderMap) -> impl IntoResponse {
        if headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            == Some("Bearer access")
        {
            (StatusCode::OK, MANIFEST)
        } else {
            (StatusCode::UNAUTHORIZED, "")
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let app = Router::new()
        .route("/v2/", get(ping))
        .route("/token", post(token))
        .route("/v2/test/manifests/latest", get(manifest))
        .with_state(format!("http://{address}/token"));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let reference = ImageReference {
        registry: address.clone(),
        repository: "test".into(),
        tag: "latest".into(),
        digest: None,
    };
    let mut registry = RegistryClient::for_request(&address, None);
    registry.use_http = true;
    registry
        .set_request_registry_token("access".into())
        .unwrap();
    assert!(registry.fetch_manifest(&reference).await.is_ok());
    let mut identity = RegistryClient::for_request(&address, None);
    identity.use_http = true;
    identity
        .set_request_identity_token("identity".into())
        .unwrap();
    assert!(identity.fetch_manifest(&reference).await.is_ok());
    let mut invalid = RegistryClient::for_request(&address, None);
    invalid.use_http = true;
    invalid.set_request_registry_token("bad".into()).unwrap();
    assert!(invalid.fetch_manifest(&reference).await.is_err());
    server.abort();
}

#[test]
fn manifest_fetch_error_is_human_readable() {
    let reference = ImageReference {
        registry: "registry-1.docker.io".into(),
        repository: "library/definitely-not-a-real-image-xyz123".into(),
        tag: "latest".into(),
        digest: None,
    };
    let client = RegistryClient::for_registry("registry-1.docker.io");
    let body = r#"{"errors":[{"code":"UNAUTHORIZED","message":"authentication required"}]}"#;
    let err = client
        .manifest_fetch_error(
            &reference,
            "latest",
            reqwest::StatusCode::UNAUTHORIZED,
            body,
        )
        .to_string();
    assert!(err.contains("not found or access denied"), "{err}");
    assert!(err.contains("definitely-not-a-real-image-xyz123"), "{err}");
    assert!(!err.contains("errors"), "no raw registry JSON: {err}");

    let err = client
        .manifest_fetch_error(
            &reference,
            "latest",
            reqwest::StatusCode::NOT_FOUND,
            r#"{"errors":[{"code":"MANIFEST_UNKNOWN"}]}"#,
        )
        .to_string();
    assert!(err.contains("manifest unknown"), "{err}");
    assert!(err.contains("not found"), "{err}");
}
