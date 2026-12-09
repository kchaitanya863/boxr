use super::*;

impl Lifecycle {
    pub async fn status(&self, request: StatusRequest) -> Result<StatusResponse, Status> {
        let mut state = self.state.lock().await;
        let runtime = match cgroups::initialise(state.cgroup_root.as_deref()) {
            Ok(root) => {
                state.cgroup_roots.insert(root.clone());
                state.cgroup_root = Some(root);
                self.store.save(&state).map_err(internal)?;
                condition("RuntimeReady", Ok(()))
            }
            Err(error) => condition("RuntimeReady", Err(error)),
        };
        let network = condition(
            "NetworkReady",
            (|| {
                crate::network::NetworkStore::primary_with_home_checked(&self.home)?
                    .list_primary_checked()?;
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open("/dev/net/tun")
                    .context("opening rootless TAP device")?;
                Ok(())
            })(),
        );
        let mut info = std::collections::HashMap::new();
        if request.verbose {
            info.insert(
                "config".into(),
                serde_json::json!({
                    "runtime": "boxr",
                    "home": self.home,
                    "cgroupRoot": state.cgroup_root,
                    "network": "embedded-usernet"
                })
                .to_string(),
            );
        }
        Ok(StatusResponse {
            status: Some(RuntimeStatus {
                conditions: vec![runtime, network],
            }),
            info,
            ..Default::default()
        })
    }
}

fn condition(kind: &str, result: Result<()>) -> RuntimeCondition {
    match result {
        Ok(()) => RuntimeCondition {
            r#type: kind.into(),
            status: true,
            reason: String::new(),
            message: String::new(),
        },
        Err(error) => RuntimeCondition {
            r#type: kind.into(),
            status: false,
            reason: "CapabilityUnavailable".into(),
            message: format!("{error:#}"),
        },
    }
}
