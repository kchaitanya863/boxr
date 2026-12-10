use super::*;
use futures_util::{Stream, stream};
use std::pin::Pin;
use std::sync::Weak;
use tokio::sync::broadcast;

pub(super) type EventStream =
    Pin<Box<dyn Stream<Item = Result<ContainerEventResponse, Status>> + Send + 'static>>;

pub(super) struct EventHub {
    sender: broadcast::Sender<Result<ContainerEventResponse, Status>>,
}

impl EventHub {
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(256);
        Self { sender }
    }

    pub fn subscribe(&self) -> EventStream {
        let receiver = self.sender.subscribe();
        Box::pin(stream::unfold(Some(receiver), |receiver| async move {
            let mut receiver = receiver?;
            match receiver.recv().await {
                Ok(event) => Some((event, Some(receiver))),
                Err(broadcast::error::RecvError::Lagged(count)) => Some((
                    Err(Status::resource_exhausted(format!(
                        "container event subscriber missed {count} events"
                    ))),
                    None,
                )),
                Err(broadcast::error::RecvError::Closed) => None,
            }
        }))
    }

    pub(super) fn report_error(&self, error: Status) {
        eprintln!("CRI event monitor: {error}");
        let _ = self.sender.send(Err(error));
    }

    pub fn emit(
        &self,
        home: &Path,
        state: &State,
        id: &str,
        sandbox_id: &str,
        kind: ContainerEventType,
    ) {
        if self.sender.receiver_count() == 0 {
            return;
        }
        let event = (|| {
            let sandbox = state
                .sandboxes
                .get(sandbox_id)
                .context("event sandbox is missing")?;
            let statuses = state
                .containers
                .values()
                .filter(|container| container.sandbox_id == sandbox_id && !container.creating)
                .map(|container| {
                    super::container_status::container_status_snapshot(home, state, container)
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(ContainerEventResponse {
                container_id: id.into(),
                container_event_type: kind as i32,
                created_at: timestamp()?,
                pod_sandbox_status: Some(super::sandboxes::sandbox_status(sandbox)?),
                containers_statuses: statuses,
            })
        })()
        .map_err(internal);
        let _ = self.sender.send(event);
    }
}

impl Lifecycle {
    pub fn container_events(&self) -> EventStream {
        self.events.subscribe()
    }

    pub(super) fn stopped_event(&self, state: &mut State, id: &str) {
        let Some(container) = state.containers.get(id) else {
            return;
        };
        if container.exit_code.is_none() || state.event_stopped.contains(id) {
            return;
        }
        let sandbox_id = container.sandbox_id.clone();
        state.event_stopped.insert(id.to_owned());
        self.events.emit(
            &self.home,
            state,
            id,
            &sandbox_id,
            ContainerEventType::ContainerStoppedEvent,
        );
    }
}

pub(in crate::cri) fn start(lifecycle: &Arc<Lifecycle>) {
    let lifecycle = Arc::downgrade(lifecycle);
    tokio::spawn(async move {
        monitor(lifecycle).await;
    });
}

async fn monitor(lifecycle: Weak<Lifecycle>) {
    let mut interval = tokio::time::interval(Duration::from_millis(100));
    let mut missing = std::collections::BTreeMap::new();
    loop {
        interval.tick().await;
        let Some(lifecycle) = lifecycle.upgrade() else {
            return;
        };
        let mut state = lifecycle.state.lock().await;
        missing.retain(|id, _| state.containers.contains_key(id));
        let ids = state
            .containers
            .values()
            .filter(|container| {
                container.started_at != 0 && !state.event_stopped.contains(&container.id)
            })
            .map(|container| container.id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            let container = &state.containers[&id];
            if container.exit_code.is_none() {
                let path = match lifecycle.bundle(&id) {
                    Ok(bundle) => bundle.join("boxr-exitcode"),
                    Err(error) => {
                        lifecycle.events.report_error(internal(error));
                        continue;
                    }
                };
                match fs::metadata(path) {
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        match container.process.as_ref().map(Process::running).transpose() {
                            Ok(Some(true)) => {
                                missing.remove(&id);
                            }
                            Ok(_) => {
                                let since = missing
                                    .entry(id.clone())
                                    .or_insert_with(std::time::Instant::now);
                                if since.elapsed() >= Duration::from_secs(2) {
                                    lifecycle.events.report_error(Status::internal(format!(
                                        "container {id} exited without a recorded exit status"
                                    )));
                                    *since = std::time::Instant::now();
                                }
                            }
                            Err(error) => {
                                lifecycle.events.report_error(internal(error));
                            }
                        }
                        continue;
                    }
                    Err(error) => {
                        lifecycle.events.report_error(internal(error.into()));
                        continue;
                    }
                }
            }
            missing.remove(&id);
            let mut next = state.clone();
            let result = (|| {
                let container = next
                    .containers
                    .get_mut(&id)
                    .context("container disappeared")?;
                let was_exited = container.exit_code.is_some();
                lifecycle.refresh(container)?;
                let newly_exited = !was_exited && container.exit_code.is_some();
                if newly_exited {
                    lifecycle.store.save(&next)?;
                }
                Ok(())
            })();
            match result {
                Ok(()) => {
                    *state = next;
                    lifecycle.stopped_event(&mut state, &id);
                }
                Err(error) => {
                    lifecycle.events.report_error(internal(error));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;
    use tokio_stream::StreamExt;

    #[tokio::test]
    async fn monitor_emits_one_exit_event_with_persisted_status() {
        let home = tempfile::tempdir().unwrap();
        let images = Arc::new(ImageStore::with_home(home.path().to_path_buf()));
        let lifecycle = Arc::new(Lifecycle::open(images).unwrap());
        let pod = "a".repeat(64);
        let id = "b".repeat(64);
        let bundle = home.path().join("containers").join(&id);
        fs::create_dir_all(&bundle).unwrap();
        let mut state = lifecycle.state.lock().await;
        state.sandboxes.insert(
            pod.clone(),
            state::Sandbox {
                id: pod.clone(),
                config: PodSandboxConfig::default().encode_to_vec(),
                created_at: 1,
                stopped: true,
                process: None,
                cgroup: home.path().join("pod"),
                ip: String::new(),
            },
        );
        state.containers.insert(
            id.clone(),
            state::Container {
                id: id.clone(),
                sandbox_id: pod.clone(),
                config: ContainerConfig {
                    metadata: Some(ContainerMetadata {
                        name: "test".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
                .encode_to_vec(),
                image_ref: String::new(),
                created_at: 1,
                creating: false,
                started_at: 2,
                finished_at: 0,
                exit_code: None,
                process: Some(Process::capture(std::process::id() as i32).unwrap()),
                cgroup: home.path().join("pod").join(&id),
            },
        );
        lifecycle.store.save(&state).unwrap();
        drop(state);
        let mut events = lifecycle.container_events();
        start(&lifecycle);
        fs::write(bundle.join("boxr-exitcode"), "7").unwrap();
        let event = tokio::time::timeout(Duration::from_secs(3), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(event.container_id, id);
        assert_eq!(
            event.container_event_type,
            ContainerEventType::ContainerStoppedEvent as i32
        );
        assert_eq!(event.pod_sandbox_status.unwrap().id, pod);
        assert_eq!(
            event.containers_statuses[0].state,
            ContainerState::ContainerExited as i32
        );
        assert_eq!(event.containers_statuses[0].exit_code, 7);
        let persisted: State =
            serde_json::from_slice(&fs::read(home.path().join("cri/state.json")).unwrap()).unwrap();
        assert_eq!(persisted.containers[&id].exit_code, Some(7));
        assert!(
            tokio::time::timeout(Duration::from_millis(250), events.next())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn slow_subscriber_gets_explicit_overflow_error() {
        let hub = EventHub::new();
        let mut events = hub.subscribe();
        for _ in 0..257 {
            hub.sender
                .send(Ok(ContainerEventResponse::default()))
                .unwrap();
        }
        assert_eq!(
            events.next().await.unwrap().unwrap_err().code(),
            tonic::Code::ResourceExhausted
        );
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn missing_exit_status_does_not_prevent_container_cleanup() {
        let home = tempfile::tempdir().unwrap();
        let lifecycle =
            Lifecycle::open(Arc::new(ImageStore::with_home(home.path().to_path_buf()))).unwrap();
        let pod = "a".repeat(64);
        let id = "b".repeat(64);
        fs::create_dir_all(home.path().join("containers").join(&id)).unwrap();
        let mut state = lifecycle.state.lock().await;
        state.sandboxes.insert(
            pod.clone(),
            state::Sandbox {
                id: pod.clone(),
                config: PodSandboxConfig::default().encode_to_vec(),
                created_at: 1,
                stopped: true,
                process: None,
                cgroup: PathBuf::from("/sys/fs/cgroup/boxr-missing-exit-test"),
                ip: String::new(),
            },
        );
        state.containers.insert(
            id.clone(),
            state::Container {
                id: id.clone(),
                sandbox_id: pod,
                config: ContainerConfig::default().encode_to_vec(),
                image_ref: String::new(),
                created_at: 1,
                creating: false,
                started_at: 2,
                finished_at: 0,
                exit_code: None,
                process: None,
                cgroup: PathBuf::from("/sys/fs/cgroup/boxr-missing-exit-test/container"),
            },
        );
        lifecycle.store.save(&state).unwrap();
        drop(state);
        let mut stream = lifecycle.container_events();
        lifecycle
            .remove_container(RemoveContainerRequest {
                container_id: id.clone(),
            })
            .await
            .unwrap();
        assert_eq!(
            stream.next().await.unwrap().unwrap_err().code(),
            tonic::Code::Internal
        );
        assert!(!lifecycle.state.lock().await.containers.contains_key(&id));
    }
}
