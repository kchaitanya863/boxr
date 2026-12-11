//! Experimental CRI v1 endpoint with Linux lifecycle and checked host capabilities.

use crate::storage::image_store::query_matches_image;
use crate::storage::{ImageRecord, ImageStore};
use anyhow::{Context, Result};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Request, Response, Status, transport::Server};

mod image_fs;
#[cfg(target_os = "linux")]
mod lifecycle;
mod pull;

pub mod v1 {
    tonic::include_proto!("runtime.v1");
}

use v1::image_service_server::{ImageService, ImageServiceServer};
use v1::runtime_service_server::{RuntimeService, RuntimeServiceServer};
use v1::*;

struct Cri {
    images: Arc<ImageStore>,
    #[cfg(target_os = "linux")]
    lifecycle: Arc<lifecycle::Lifecycle>,
}

macro_rules! runtime_service {
    (implemented { $( $implemented:ident : $input:ty => $output:ty ),* $(,)? }
     pending { $( $method:ident : $request:ty => $response:ty ),* $(,)? }
     checkpoints { $( $checkpoint:ident : $checkpoint_request:ty => $checkpoint_response:ty ),* $(,)? }
     streams { $( $associated:ident, $stream:ident, $stream_request:ty, $stream_response:ident,
                  $list:ident, $list_request:expr, $list_field:ident, $stream_field:ident; )* }) => {
        #[tonic::async_trait]
        impl RuntimeService for Cri {
            async fn version(&self, _: Request<VersionRequest>) -> Result<Response<VersionResponse>, Status> {
                Ok(Response::new(VersionResponse {
                    version: "0.1.0".into(),
                    runtime_name: "boxr".into(),
                    runtime_version: env!("CARGO_PKG_VERSION").into(),
                    runtime_api_version: "v1".into(),
                }))
            }

            $(
                async fn $checkpoint(&self, request: Request<$checkpoint_request>) -> Result<Response<$checkpoint_response>, Status> {
                    #[cfg(target_os = "linux")]
                    {
                        self.lifecycle.$checkpoint(request).await.map(Response::new)
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = request;
                        Err(Status::unimplemented("CRI checkpoint and restore require Linux and optional CRIU"))
                    }
                }
            )*

            $(
                async fn $implemented(&self, request: Request<$input>) -> Result<Response<$output>, Status> {
                    #[cfg(target_os = "linux")]
                    {
                        self.lifecycle.$implemented(request.into_inner()).await.map(Response::new)
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = request;
                        Err(Status::unimplemented("CRI lifecycle requires Linux"))
                    }
                }
            )*

            async fn status(&self, request: Request<StatusRequest>) -> Result<Response<StatusResponse>, Status> {
                #[cfg(target_os = "linux")]
                {
                    self.lifecycle.status(request.into_inner()).await.map(Response::new)
                }
                #[cfg(not(target_os = "linux"))]
                {
                let _ = request;
                let condition = |kind: &str| RuntimeCondition {
                    r#type: kind.into(),
                    status: false,
                    reason: "NotImplemented".into(),
                    message: "CRI lifecycle and networking are not implemented".into(),
                };
                Ok(Response::new(StatusResponse {
                    status: Some(RuntimeStatus {
                        conditions: vec![condition("RuntimeReady"), condition("NetworkReady")],
                    }),
                    info: Default::default(),
                    ..Default::default()
                }))
                }
            }

            $(
                async fn $method(&self, _: Request<$request>) -> Result<Response<$response>, Status> {
                    Err(Status::unimplemented(concat!(stringify!($method), " is not implemented")))
                }
            )*

            type GetContainerEventsStream = std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<ContainerEventResponse, Status>> + Send + 'static>>;
            async fn get_container_events(&self, _: Request<GetEventsRequest>) -> Result<Response<Self::GetContainerEventsStream>, Status> {
                #[cfg(target_os = "linux")]
                {
                    Ok(Response::new(self.lifecycle.container_events()))
                }
                #[cfg(not(target_os = "linux"))]
                {
                    Err(Status::unimplemented("container events require Linux"))
                }
            }
            $(
                type $associated = tokio_stream::Iter<std::vec::IntoIter<Result<$stream_response, Status>>>;
                async fn $stream(&self, request: Request<$stream_request>) -> Result<Response<Self::$associated>, Status> {
                    let request = request.into_inner();
                    let items = self.$list(Request::new(($list_request)(request))).await?.into_inner().$list_field;
                    let batches = items.into_iter().map(|item| Ok($stream_response { $stream_field: vec![item] })).collect::<Vec<_>>();
                    Ok(Response::new(tokio_stream::iter(batches)))
                }
            )*
        }
    };
}

runtime_service! {
    implemented {
    run_pod_sandbox: RunPodSandboxRequest => RunPodSandboxResponse,
    stop_pod_sandbox: StopPodSandboxRequest => StopPodSandboxResponse,
    remove_pod_sandbox: RemovePodSandboxRequest => RemovePodSandboxResponse,
    pod_sandbox_status: PodSandboxStatusRequest => PodSandboxStatusResponse,
    list_pod_sandbox: ListPodSandboxRequest => ListPodSandboxResponse,
    create_container: CreateContainerRequest => CreateContainerResponse,
    start_container: StartContainerRequest => StartContainerResponse,
    stop_container: StopContainerRequest => StopContainerResponse,
    remove_container: RemoveContainerRequest => RemoveContainerResponse,
    list_containers: ListContainersRequest => ListContainersResponse,
    container_status: ContainerStatusRequest => ContainerStatusResponse,
    update_container_resources: UpdateContainerResourcesRequest => UpdateContainerResourcesResponse,
    update_pod_sandbox_resources: UpdatePodSandboxResourcesRequest => UpdatePodSandboxResourcesResponse,
    update_runtime_config: UpdateRuntimeConfigRequest => UpdateRuntimeConfigResponse,
    container_stats: ContainerStatsRequest => ContainerStatsResponse,
    list_container_stats: ListContainerStatsRequest => ListContainerStatsResponse,
    pod_sandbox_stats: PodSandboxStatsRequest => PodSandboxStatsResponse,
    list_pod_sandbox_stats: ListPodSandboxStatsRequest => ListPodSandboxStatsResponse,
    runtime_config: RuntimeConfigRequest => RuntimeConfigResponse,
    exec_sync: ExecSyncRequest => ExecSyncResponse,
    exec: ExecRequest => ExecResponse,
    attach: AttachRequest => AttachResponse,
    port_forward: PortForwardRequest => PortForwardResponse,
    reopen_container_log: ReopenContainerLogRequest => ReopenContainerLogResponse,
    list_metric_descriptors: ListMetricDescriptorsRequest => ListMetricDescriptorsResponse,
    list_pod_sandbox_metrics: ListPodSandboxMetricsRequest => ListPodSandboxMetricsResponse,
    }
    pending {
    }
    checkpoints {
    checkpoint_container: CheckpointContainerRequest => CheckpointContainerResponse,
    checkpoint_pod: CheckpointPodRequest => CheckpointPodResponse,
    restore_pod: RestorePodRequest => RestorePodResponse,
    }
    streams {
    StreamPodSandboxesStream, stream_pod_sandboxes, StreamPodSandboxesRequest, StreamPodSandboxesResponse,
        list_pod_sandbox, |r: StreamPodSandboxesRequest| ListPodSandboxRequest { filter: r.filter }, items, pod_sandboxes;
    StreamContainersStream, stream_containers, StreamContainersRequest, StreamContainersResponse,
        list_containers, |r: StreamContainersRequest| ListContainersRequest { filter: r.filter }, containers, containers;
    StreamContainerStatsStream, stream_container_stats, StreamContainerStatsRequest, StreamContainerStatsResponse,
        list_container_stats, |r: StreamContainerStatsRequest| ListContainerStatsRequest { filter: r.filter }, stats, container_stats;
    StreamPodSandboxStatsStream, stream_pod_sandbox_stats, StreamPodSandboxStatsRequest, StreamPodSandboxStatsResponse,
        list_pod_sandbox_stats, |r: StreamPodSandboxStatsRequest| ListPodSandboxStatsRequest { filter: r.filter }, stats, pod_sandbox_stats;
    StreamPodSandboxMetricsStream, stream_pod_sandbox_metrics, StreamPodSandboxMetricsRequest, StreamPodSandboxMetricsResponse,
        list_pod_sandbox_metrics, |_: StreamPodSandboxMetricsRequest| ListPodSandboxMetricsRequest {}, pod_metrics, pod_sandbox_metrics;
    }
}

#[tonic::async_trait]
impl ImageService for Cri {
    type StreamImagesStream =
        tokio_stream::Iter<std::vec::IntoIter<Result<StreamImagesResponse, Status>>>;
    async fn stream_images(
        &self,
        request: Request<StreamImagesRequest>,
    ) -> Result<Response<Self::StreamImagesStream>, Status> {
        let images = self.list_images(request.into_inner().filter)?;
        let batches = images
            .into_iter()
            .map(|image| {
                Ok(StreamImagesResponse {
                    images: vec![image],
                })
            })
            .collect::<Vec<_>>();
        Ok(Response::new(tokio_stream::iter(batches)))
    }
    async fn list_images(
        &self,
        request: Request<ListImagesRequest>,
    ) -> Result<Response<ListImagesResponse>, Status> {
        let images = self.list_images(request.into_inner().filter)?;
        Ok(Response::new(ListImagesResponse { images }))
    }

    async fn image_status(
        &self,
        request: Request<ImageStatusRequest>,
    ) -> Result<Response<ImageStatusResponse>, Status> {
        let request = request.into_inner();
        let spec = request
            .image
            .ok_or_else(|| Status::invalid_argument("image is required"))?;
        if spec.image.is_empty() {
            return Err(Status::invalid_argument("image must not be empty"));
        }
        let records = self
            .images
            .list_primary_checked()
            .map_err(|error| Status::internal(format!("reading image store: {error:#}")))?;
        let record = records
            .iter()
            .rev()
            .find(|record| query_matches_image(record, &spec.image));
        let mut info = std::collections::HashMap::new();
        if request.verbose {
            if let Some(record) = &record {
                let metadata = serde_json::json!({
                    "architecture": record.config.architecture,
                    "os": record.config.os,
                    "manifest_digest": record.manifest_digest,
                    "diff_ids": record.config.rootfs.as_ref().map(|rootfs| &rootfs.diff_ids),
                });
                info.insert("image".to_owned(), metadata.to_string());
            }
        }
        let id = record.map(image_identifier).map(str::to_owned);
        let image = grouped_images(records, Some(&spec.image))?
            .into_iter()
            .find(|image| Some(&image.id) == id.as_ref());
        Ok(Response::new(ImageStatusResponse { image, info }))
    }

    async fn pull_image(
        &self,
        request: Request<PullImageRequest>,
    ) -> Result<Response<PullImageResponse>, Status> {
        let request = request.into_inner();
        let spec = request
            .image
            .ok_or_else(|| Status::invalid_argument("image is required"))?;
        if spec.image.trim().is_empty() {
            return Err(Status::invalid_argument("image must not be empty"));
        }
        if !spec.runtime_handler.is_empty() {
            return Err(Status::invalid_argument("unknown runtime handler"));
        }
        let reference =
            crate::oci::reference::ImageReference::parse(&spec.image).map_err(|error| {
                Status::invalid_argument(format!("invalid image reference: {error:#}"))
            })?;
        let (credentials, registry_token, identity_token) =
            pull_credentials(request.auth, &reference)?;
        let record = pull::pull(
            &self.images,
            &reference,
            credentials,
            registry_token,
            identity_token,
        )
        .await
        .map_err(|error| Status::internal(format!("pulling image: {error:#}")))?;
        Ok(Response::new(PullImageResponse {
            image_ref: image_identifier(&record).to_owned(),
        }))
    }

    async fn image_fs_info(
        &self,
        _: Request<ImageFsInfoRequest>,
    ) -> Result<Response<ImageFsInfoResponse>, Status> {
        let image_filesystems = image_fs::usage(&self.images).map_err(|error| {
            Status::internal(format!("reading image filesystem usage: {error:#}"))
        })?;
        Ok(Response::new(ImageFsInfoResponse {
            image_filesystems,
            container_filesystems: Vec::new(),
        }))
    }

    async fn remove_image(
        &self,
        request: Request<RemoveImageRequest>,
    ) -> Result<Response<RemoveImageResponse>, Status> {
        let spec = request
            .into_inner()
            .image
            .ok_or_else(|| Status::invalid_argument("image is required"))?;
        if spec.image.trim().is_empty() {
            return Err(Status::invalid_argument("image must not be empty"));
        }
        self.images
            .remove_primary_image_checked(&spec.image)
            .map_err(|error| Status::internal(format!("removing image: {error:#}")))?;
        Ok(Response::new(RemoveImageResponse {}))
    }
}

impl Cri {
    fn list_images(&self, filter: Option<ImageFilter>) -> Result<Vec<Image>, Status> {
        let query = filter
            .and_then(|filter| filter.image)
            .map(|spec| spec.image)
            .filter(|image| !image.is_empty());
        let records = self
            .images
            .list_primary_checked()
            .map_err(|error| Status::internal(format!("reading image store: {error:#}")))?;
        grouped_images(records, query.as_deref())
    }
}

fn grouped_images(records: Vec<ImageRecord>, query: Option<&str>) -> Result<Vec<Image>, Status> {
    let mut groups = std::collections::BTreeMap::<String, (Image, bool)>::new();
    for record in records {
        let matches = query.is_none_or(|value| query_matches_image(&record, value));
        let image = cri_image(record)?;
        match groups.entry(image.id.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert((image, matches));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let (existing, selected) = entry.get_mut();
                *selected |= matches;
                existing.size = existing.size.max(image.size);
                for tag in image.repo_tags {
                    if !existing.repo_tags.contains(&tag) {
                        existing.repo_tags.push(tag);
                    }
                }
                for digest in image.repo_digests {
                    if !existing.repo_digests.contains(&digest) {
                        existing.repo_digests.push(digest);
                    }
                }
            }
        }
    }
    Ok(groups
        .into_values()
        .filter_map(|(image, selected)| selected.then_some(image))
        .collect())
}

type PullCredentials = (Option<(String, String)>, Option<String>, Option<String>);

fn pull_credentials(
    auth: Option<AuthConfig>,
    reference: &crate::oci::reference::ImageReference,
) -> Result<PullCredentials, Status> {
    let Some(auth) = auth else {
        return Ok((None, None, None));
    };
    if !auth.server_address.is_empty() {
        let address = if auth.server_address.contains("://") {
            auth.server_address.clone()
        } else {
            format!("https://{}", auth.server_address)
        };
        let url = reqwest::Url::parse(&address)
            .map_err(|_| Status::invalid_argument("invalid registry address"))?;
        let host = url
            .host_str()
            .ok_or_else(|| Status::invalid_argument("invalid registry address"))?;
        let host = match host {
            "docker.io" | "index.docker.io" => "registry-1.docker.io",
            other => other,
        };
        let host = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        if host != reference.registry {
            return Err(Status::invalid_argument(
                "authentication registry does not match image registry",
            ));
        }
    }
    let credentials = if !auth.username.is_empty() || !auth.password.is_empty() {
        if auth.username.is_empty() {
            return Err(Status::invalid_argument(
                "authentication username is required",
            ));
        }
        Some((auth.username, auth.password))
    } else if !auth.auth.is_empty() {
        let decoded = crate::auth::custom_base64_decode(&auth.auth)
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .ok_or_else(|| Status::invalid_argument("invalid encoded authentication"))?;
        let canonical = crate::auth::custom_base64_encode(&decoded);
        if auth.auth != canonical && auth.auth != canonical.trim_end_matches('=') {
            return Err(Status::invalid_argument("invalid encoded authentication"));
        }
        let (username, password) = decoded
            .split_once(':')
            .filter(|(username, _)| !username.is_empty())
            .ok_or_else(|| Status::invalid_argument("invalid encoded authentication"))?;
        Some((username.to_owned(), password.to_owned()))
    } else {
        None
    };
    let registry_token = (!auth.registry_token.is_empty()).then_some(auth.registry_token);
    let identity_token = (!auth.identity_token.is_empty()).then_some(auth.identity_token);
    if usize::from(credentials.is_some())
        + usize::from(registry_token.is_some())
        + usize::from(identity_token.is_some())
        > 1
    {
        return Err(Status::invalid_argument(
            "multiple authentication methods were provided",
        ));
    }
    Ok((credentials, registry_token, identity_token))
}

fn image_identifier(record: &ImageRecord) -> &str {
    if !record.config_digest.is_empty() {
        &record.config_digest
    } else {
        &record.id
    }
}

fn cri_image(record: ImageRecord) -> Result<Image, Status> {
    let id = image_identifier(&record);
    if id.is_empty() || record.size_bytes <= 0 {
        return Err(Status::internal("image record has no ID or valid size"));
    }
    let user = record
        .config
        .config
        .as_ref()
        .and_then(|config| config.user.as_deref())
        .unwrap_or("");
    let user = user.split(':').next().unwrap_or("");
    let (uid, username) = match user.parse::<i64>() {
        Ok(value) if value >= 0 => (Some(Int64Value { value }), String::new()),
        _ => (None, user.to_owned()),
    };
    let name = record.display_reference();
    let repo_tags = if name == "<none>" || record.tag == "<none>" {
        Vec::new()
    } else {
        vec![format!("{}:{}", name, record.tag)]
    };
    let repo_digests = if name == "<none>" || record.manifest_digest.is_empty() {
        Vec::new()
    } else {
        vec![format!("{}@{}", name, record.manifest_digest)]
    };
    Ok(Image {
        id: id.to_owned(),
        repo_tags,
        repo_digests,
        size: record.size_bytes as u64,
        uid,
        username,
        spec: None,
        pinned: false,
    })
}

/// Binds only a vacant socket path; an existing socket or file is never removed.
pub async fn serve(path: &Path) -> Result<()> {
    serve_with_image_store(path, ImageStore::new()).await
}

pub async fn serve_with_image_store(path: &Path, image_store: ImageStore) -> Result<()> {
    // The CLI's pipeline behavior must not terminate a server when a client disconnects.
    if unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) } == libc::SIG_ERR {
        return Err(std::io::Error::last_os_error()).context("ignoring CRI transport SIGPIPE");
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let metadata = std::fs::metadata(parent)
        .with_context(|| format!("reading socket directory {}", parent.display()))?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        anyhow::bail!(
            "CRI socket directory must be owned by the current user and inaccessible to group and others: {}",
            parent.display()
        );
    }
    let images = Arc::new(image_store);
    #[cfg(target_os = "linux")]
    let lifecycle = Arc::new(lifecycle::Lifecycle::open(Arc::clone(&images))?);
    #[cfg(target_os = "linux")]
    let _streaming = lifecycle::streaming::start(&lifecycle).await?;
    let listener = UnixListener::bind(path)
        .with_context(|| format!("binding CRI socket {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting CRI socket permissions {}", path.display()))?;
    #[cfg(target_os = "linux")]
    lifecycle::events::start(&lifecycle);
    Server::builder()
        .add_service(RuntimeServiceServer::new(Cri {
            images: Arc::clone(&images),
            #[cfg(target_os = "linux")]
            lifecycle: Arc::clone(&lifecycle),
        }))
        .add_service(ImageServiceServer::new(Cri {
            images,
            #[cfg(target_os = "linux")]
            lifecycle,
        }))
        .serve_with_incoming(UnixListenerStream::new(listener))
        .await
        .context("serving CRI")
}
