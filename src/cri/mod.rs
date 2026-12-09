//! Experimental CRI v1 endpoint. The runtime reports not-ready until lifecycle support exists.

use crate::storage::image_store::query_matches_image;
use crate::storage::{ImageRecord, ImageStore};
use anyhow::{Context, Result};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::{Request, Response, Status, transport::Server};

pub mod v1 {
    tonic::include_proto!("runtime.v1");
}

use v1::image_service_server::{ImageService, ImageServiceServer};
use v1::runtime_service_server::{RuntimeService, RuntimeServiceServer};
use v1::*;

struct Cri {
    images: Arc<ImageStore>,
}

macro_rules! runtime_service {
    ($( $method:ident : $request:ty => $response:ty ),* $(,)?) => {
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

            async fn status(&self, _: Request<StatusRequest>) -> Result<Response<StatusResponse>, Status> {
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
                }))
            }

            $(
                async fn $method(&self, _: Request<$request>) -> Result<Response<$response>, Status> {
                    Err(Status::unimplemented(concat!(stringify!($method), " is not implemented")))
                }
            )*

            type GetContainerEventsStream = tokio_stream::Empty<Result<ContainerEventResponse, Status>>;
            async fn get_container_events(&self, _: Request<GetEventsRequest>) -> Result<Response<Self::GetContainerEventsStream>, Status> {
                Err(Status::unimplemented("container events are not implemented"))
            }
        }
    };
}

runtime_service! {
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
    reopen_container_log: ReopenContainerLogRequest => ReopenContainerLogResponse,
    exec_sync: ExecSyncRequest => ExecSyncResponse,
    exec: ExecRequest => ExecResponse,
    attach: AttachRequest => AttachResponse,
    port_forward: PortForwardRequest => PortForwardResponse,
    container_stats: ContainerStatsRequest => ContainerStatsResponse,
    list_container_stats: ListContainerStatsRequest => ListContainerStatsResponse,
    pod_sandbox_stats: PodSandboxStatsRequest => PodSandboxStatsResponse,
    list_pod_sandbox_stats: ListPodSandboxStatsRequest => ListPodSandboxStatsResponse,
    update_runtime_config: UpdateRuntimeConfigRequest => UpdateRuntimeConfigResponse,
    checkpoint_container: CheckpointContainerRequest => CheckpointContainerResponse,
}

macro_rules! image_service {
    ($( $method:ident : $request:ty => $response:ty ),* $(,)?) => {
        #[tonic::async_trait]
        impl ImageService for Cri {
            async fn list_images(&self, request: Request<ListImagesRequest>) -> Result<Response<ListImagesResponse>, Status> {
                let query = request.into_inner().filter.and_then(|filter| filter.image).map(|spec| spec.image);
                let records = self.images.list_primary_checked()
                    .map_err(|error| Status::internal(format!("reading image store: {error:#}")))?;
                let images = records.into_iter()
                    .filter(|record| query.as_deref().is_none_or(|value| query_matches_image(record, value)))
                    .map(cri_image)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Response::new(ListImagesResponse { images }))
            }

            async fn image_status(&self, request: Request<ImageStatusRequest>) -> Result<Response<ImageStatusResponse>, Status> {
                let spec = request.into_inner().image.ok_or_else(|| Status::invalid_argument("image is required"))?;
                if spec.image.is_empty() {
                    return Err(Status::invalid_argument("image must not be empty"));
                }
                let records = self.images.list_primary_checked()
                    .map_err(|error| Status::internal(format!("reading image store: {error:#}")))?;
                let image = records.into_iter().rev()
                    .find(|record| query_matches_image(record, &spec.image))
                    .map(cri_image).transpose()?;
                Ok(Response::new(ImageStatusResponse { image, info: Default::default() }))
            }

            $(
                async fn $method(&self, _: Request<$request>) -> Result<Response<$response>, Status> {
                    Err(Status::unimplemented(concat!(stringify!($method), " is not implemented")))
                }
            )*
        }
    };
}

image_service! {
    pull_image: PullImageRequest => PullImageResponse,
    remove_image: RemoveImageRequest => RemoveImageResponse,
    image_fs_info: ImageFsInfoRequest => ImageFsInfoResponse,
}

fn cri_image(record: ImageRecord) -> Result<Image, Status> {
    let id = if !record.config_digest.is_empty() {
        &record.config_digest
    } else {
        &record.id
    };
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
    let listener = UnixListener::bind(path)
        .with_context(|| format!("binding CRI socket {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting CRI socket permissions {}", path.display()))?;
    let images = Arc::new(image_store);
    Server::builder()
        .add_service(RuntimeServiceServer::new(Cri {
            images: Arc::clone(&images),
        }))
        .add_service(ImageServiceServer::new(Cri { images }))
        .serve_with_incoming(UnixListenerStream::new(listener))
        .await
        .context("serving CRI")
}
