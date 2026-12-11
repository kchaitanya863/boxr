use crate::oci::distribution::RegistryClient;
use crate::oci::image::{ImageConfig, unpack_layer_strict};
use crate::oci::reference::ImageReference;
use crate::storage::{ImageRecord, ImageStore};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

pub(super) async fn pull(
    store: &ImageStore,
    reference: &ImageReference,
    credentials: Option<(String, String)>,
    registry_token: Option<String>,
    identity_token: Option<String>,
) -> Result<ImageRecord> {
    let mut client = RegistryClient::for_request(&reference.registry, credentials);
    if let Some(token) = registry_token {
        client.set_request_registry_token(token)?;
    }
    if let Some(token) = identity_token {
        client.set_request_identity_token(token)?;
    }
    pull_with_client(store, reference, client).await
}

pub(crate) async fn pull_with_client(
    store: &ImageStore,
    reference: &ImageReference,
    mut client: RegistryClient,
) -> Result<ImageRecord> {
    store.list_primary_checked()?;
    let (manifest, manifest_digest, manifest_bytes) = client.fetch_manifest(reference).await?;
    if manifest.schema_version != 2 {
        bail!("only schema version 2 images are supported");
    }
    let (config, config_bytes) = client
        .fetch_config_blob(reference, &manifest.config)
        .await?;
    if u64::try_from(manifest.config.size).ok() != Some(config_bytes.len() as u64) {
        bail!("image configuration size does not match its descriptor");
    }
    let rootfs = config
        .rootfs
        .as_ref()
        .context("image config has no rootfs")?;
    if rootfs.fs_type != "layers" || rootfs.diff_ids.len() != manifest.layers.len() {
        bail!("image config rootfs does not match the manifest layers");
    }
    let image_dir = store.home().join("images");
    fs::create_dir_all(&image_dir)?;
    let compressed_size = manifest.layers.iter().try_fold(0_u64, |total, layer| {
        let size = u64::try_from(layer.size).context("negative layer size")?;
        total.checked_add(size).context("image size overflow")
    })?;
    crate::guardrails::DiskGuard::ensure_headroom(&image_dir, compressed_size)?;
    let staging = tempfile::Builder::new()
        .prefix(crate::storage::managed_rootfs::PREFIX)
        .tempdir_in(&image_dir)?;
    let _publication_lease = crate::storage::managed_rootfs::stage(staging.path())?;
    let rootfs_dir = staging.path().join("rootfs");
    fs::create_dir(&rootfs_dir)?;
    let mut size = i64::try_from(manifest_bytes.len() + config_bytes.len())?;
    for (layer, diff_id) in manifest.layers.iter().zip(&rootfs.diff_ids) {
        if layer.size < 0 {
            bail!("negative layer size");
        }
        size = size
            .checked_add(layer.size)
            .context("image size overflow")?;
        let layer_path = staging
            .path()
            .join(format!("{}.tar", layer.digest.replace(':', "_")));
        client
            .download_blob_to_file(reference, layer, &layer_path)
            .await?;
        if fs::metadata(&layer_path)?.len() != layer.size as u64 {
            bail!("image layer size does not match its descriptor");
        }
        let actual = uncompressed_digest(&layer_path)?;
        if actual != *diff_id {
            bail!("uncompressed layer digest mismatch: expected {diff_id}, got {actual}");
        }
        unpack_layer_strict(&layer_path, &rootfs_dir)?;
        fs::remove_file(layer_path)?;
    }
    fs::write(staging.path().join("manifest.json"), manifest_bytes)?;
    fs::write(staging.path().join("config.json"), config_bytes)?;
    let record = ImageRecord {
        id: manifest.config.digest.clone(),
        reference: reference.repository.clone(),
        tag: if reference.digest.is_some() {
            "<none>".into()
        } else {
            reference.tag.clone()
        },
        registry: reference.registry.clone(),
        manifest_digest,
        config_digest: manifest.config.digest,
        size_bytes: size,
        created_at: chrono::Utc::now(),
        rootfs_path: rootfs_dir.to_string_lossy().into_owned(),
        config: add_list_digest(config, client.last_list_digest),
    };
    store.add_primary_checked(record.clone())?;
    let _persisted_path = staging.keep();
    Ok(record)
}

fn add_list_digest(mut config: ImageConfig, digest: Option<String>) -> ImageConfig {
    if let Some(digest) = digest {
        let execution = config.config.get_or_insert_with(Default::default);
        execution
            .labels
            .get_or_insert_with(Default::default)
            .insert("io.boxr.list_digest".into(), digest);
    }
    config
}

fn uncompressed_digest(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut header = [0; 4];
    let count = file.read(&mut header)?;
    drop(file);
    let file = File::open(path)?;
    let mut reader: Box<dyn Read> = if count >= 2 && header[..2] == [0x1f, 0x8b] {
        Box::new(flate2::read::MultiGzDecoder::new(file))
    } else if count == 4 && header == [0x28, 0xb5, 0x2f, 0xfd] {
        bail!("zstd-compressed layers are not yet supported by CRI pulls");
    } else {
        Box::new(file)
    };
    let mut hasher = Sha256::new();
    io::copy(&mut reader, &mut hasher)?;
    Ok(format!("sha256:{}", hex::encode(hasher.finalize())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::{Path as AxumPath, State};
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::routing::get;
    use std::io::Write;
    use std::sync::Arc;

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

    #[test]
    fn validates_request_authentication_and_registry_scope() {
        let reference = ImageReference {
            registry: "registry-1.docker.io".into(),
            repository: "library/test".into(),
            tag: "latest".into(),
            digest: None,
        };
        let auth = super::super::AuthConfig {
            auth: "dXNlcjpwYXNz".into(),
            server_address: "https://index.docker.io/v1/".into(),
            ..Default::default()
        };
        let (credentials, registry_token, identity_token) =
            super::super::pull_credentials(Some(auth.clone()), &reference).unwrap();
        assert_eq!(credentials, Some(("user".into(), "pass".into())));
        assert!(registry_token.is_none() && identity_token.is_none());
        let mismatch = super::super::AuthConfig {
            server_address: "https://other.example".into(),
            ..auth.clone()
        };
        assert!(super::super::pull_credentials(Some(mismatch), &reference).is_err());
        let malformed = super::super::AuthConfig {
            auth: "dXNlcjpwYXNz!".into(),
            ..auth.clone()
        };
        assert!(super::super::pull_credentials(Some(malformed), &reference).is_err());
        let conflicting = super::super::AuthConfig {
            registry_token: "token".into(),
            ..auth
        };
        assert!(super::super::pull_credentials(Some(conflicting), &reference).is_err());
    }

    fn fixture(bad_diff: bool) -> Registry {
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
            "architecture": "amd64",
            "os": "linux",
            "rootfs": {
                "type": "layers",
                "diff_ids": [if bad_diff { digest(b"wrong") } else { layer_digest.clone() }]
            }
        }))
        .unwrap();
        let config_digest = digest(&config);
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": config_digest,
                "size": config.len()
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar",
                "digest": layer_digest,
                "size": layer.len()
            }]
        }))
        .unwrap();
        Registry {
            manifest,
            config,
            config_digest,
            layer,
            layer_digest,
        }
    }

    fn multi_member_fixture() -> Registry {
        let mut registry = fixture(false);
        let mut compressed = Vec::new();
        for part in [&registry.layer[..256], &registry.layer[256..]] {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(part).unwrap();
            compressed.extend(encoder.finish().unwrap());
        }
        registry.layer = compressed;
        registry.layer_digest = digest(&registry.layer);
        let mut manifest: serde_json::Value = serde_json::from_slice(&registry.manifest).unwrap();
        manifest["layers"][0]["mediaType"] = "application/vnd.oci.image.layer.v1.tar+gzip".into();
        manifest["layers"][0]["digest"] = registry.layer_digest.clone().into();
        manifest["layers"][0]["size"] = registry.layer.len().into();
        registry.manifest = serde_json::to_vec(&manifest).unwrap();
        registry
    }

    async fn manifest(
        State(registry): State<Registry>,
        headers: HeaderMap,
    ) -> (StatusCode, Vec<u8>) {
        if headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            != Some("Basic dXNlcjpwYXNz")
        {
            return (StatusCode::UNAUTHORIZED, Vec::new());
        }
        (StatusCode::OK, registry.manifest)
    }

    async fn blob(
        State(registry): State<Registry>,
        AxumPath(digest): AxumPath<String>,
        headers: HeaderMap,
    ) -> (StatusCode, Vec<u8>) {
        if headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            != Some("Basic dXNlcjpwYXNz")
        {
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

    #[tokio::test]
    async fn pulls_authenticated_images_without_replacing_existing_rootfs() {
        let registry = fixture(false);
        let app = Router::new()
            .route("/v2/", get(|| async { "ok" }))
            .route("/v2/test/manifests/latest", get(manifest))
            .route("/v2/test/blobs/{digest}", get(blob))
            .with_state(registry.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(ImageStore::with_home(dir.path().to_path_buf()));
        let reference = ImageReference {
            registry: address.clone(),
            repository: "test".into(),
            tag: "latest".into(),
            digest: None,
        };
        let make_client = || {
            let mut client =
                RegistryClient::for_request(&address, Some(("user".into(), "pass".into())));
            client.use_test_http();
            client
        };
        let first = pull_with_client(&store, &reference, make_client())
            .await
            .unwrap();
        assert_eq!(first.config_digest, registry.config_digest);
        assert_eq!(
            fs::read(Path::new(&first.rootfs_path).join("hello")).unwrap(),
            b"world"
        );
        fs::write(Path::new(&first.rootfs_path).join("sentinel"), b"keep").unwrap();
        let (second, third) = tokio::join!(
            pull_with_client(&store, &reference, make_client()),
            pull_with_client(&store, &reference, make_client())
        );
        let second = second.unwrap();
        let third = third.unwrap();
        assert_ne!(first.rootfs_path, second.rootfs_path);
        assert_ne!(second.rootfs_path, third.rootfs_path);
        assert_eq!(
            fs::read(Path::new(&first.rootfs_path).join("sentinel")).unwrap(),
            b"keep"
        );
        assert_eq!(store.list_primary_checked().unwrap().len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn rejects_invalid_diff_id_without_publishing_an_image() {
        let registry = fixture(true);
        let app = Router::new()
            .route("/v2/", get(|| async { "ok" }))
            .route("/v2/test/manifests/latest", get(manifest))
            .route("/v2/test/blobs/{digest}", get(blob))
            .with_state(registry);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let store = ImageStore::with_home(dir.path().to_path_buf());
        let reference = ImageReference {
            registry: address.clone(),
            repository: "test".into(),
            tag: "latest".into(),
            digest: None,
        };
        let mut client =
            RegistryClient::for_request(&address, Some(("user".into(), "pass".into())));
        client.use_test_http();
        let error = pull_with_client(&store, &reference, client)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("uncompressed layer digest mismatch"));
        assert!(store.list_primary_checked().unwrap().is_empty());
        assert_eq!(fs::read_dir(dir.path().join("images")).unwrap().count(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn pulls_a_layer_split_across_gzip_members() {
        let registry = multi_member_fixture();
        let app = Router::new()
            .route("/v2/", get(|| async { "ok" }))
            .route("/v2/test/manifests/latest", get(manifest))
            .route("/v2/test/blobs/{digest}", get(blob))
            .with_state(registry);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let store = ImageStore::with_home(dir.path().to_path_buf());
        let reference = ImageReference {
            registry: address.clone(),
            repository: "test".into(),
            tag: "latest".into(),
            digest: None,
        };
        let mut client =
            RegistryClient::for_request(&address, Some(("user".into(), "pass".into())));
        client.use_test_http();
        let image = pull_with_client(&store, &reference, client).await.unwrap();
        assert_eq!(
            fs::read(Path::new(&image.rootfs_path).join("hello")).unwrap(),
            b"world"
        );
        server.abort();
    }

    #[test]
    fn rejects_a_truncated_later_gzip_member() {
        let mut registry = multi_member_fixture();
        registry.layer.truncate(registry.layer.len() - 3);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layer");
        fs::write(&path, registry.layer).unwrap();
        assert!(uncompressed_digest(&path).is_err());
    }
}
