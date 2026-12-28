use crate::storage::container_state_home;
use anyhow::{Result, anyhow};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub fn rand_id() -> [u8; 6] {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 6];
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let combined = now ^ ((pid as u128) << 32) ^ ((seq as u128) << 64);
    let mut hasher = Sha256::new();
    hasher.update(combined.to_le_bytes());
    let hash = hasher.finalize();
    bytes.copy_from_slice(&hash[..6]);
    bytes
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContainerStatus {
    Created,
    Initialized,
    Running,
    Stopping,
    Paused,
    Exited(i32),
    Failed(String),
}

impl std::fmt::Display for ContainerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ContainerStatus::Created => write!(f, "Created"),
            ContainerStatus::Initialized => write!(f, "Initialized"),
            ContainerStatus::Running => write!(f, "Up"),
            ContainerStatus::Stopping => write!(f, "Stopping"),
            ContainerStatus::Paused => write!(f, "Paused"),
            ContainerStatus::Exited(code) => write!(f, "Exited ({})", code),
            ContainerStatus::Failed(err) => write!(f, "Failed: {}", err),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerRecord {
    pub id: String,
    pub name: String,
    pub image: String,
    pub command: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub status: ContainerStatus,
    pub bundle_path: String,
    #[serde(default)]
    pub restart_policy: crate::health::RestartPolicy,
    #[serde(default = "default_health_status")]
    pub health_status: crate::health::HealthStatus,
    #[serde(default)]
    pub restart_count: u32,
    #[serde(default)]
    pub ports: Vec<crate::network::PortMapping>,
    #[serde(default)]
    pub exposed_ports: Vec<String>,
}

fn default_health_status() -> crate::health::HealthStatus {
    crate::health::HealthStatus::None
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ContainerStoreData {
    containers: Vec<ContainerRecord>,
}

pub struct ContainerStore {
    index_file: PathBuf,
}

impl ContainerStore {
    pub fn remove_primary_checked(&self, id: &str) -> Result<Option<ContainerRecord>> {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let content = match fs::read(&self.index_file) {
                Ok(content) => content,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let mut data: ContainerStoreData = serde_json::from_slice(&content)?;
            let Some(position) = data.containers.iter().position(|record| record.id == id) else {
                return Ok(None);
            };
            let record = data.containers.remove(position);
            self.save_unlocked(&data)?;
            Ok(Some(record))
        })
    }

    pub fn new() -> Self {
        Self::with_home(container_state_home())
    }

    pub fn with_home(home: PathBuf) -> Self {
        Self {
            index_file: home.join("containers.json"),
        }
    }

    fn load_unlocked(&self) -> ContainerStoreData {
        if let Some(home) = self.index_file.parent() {
            let ov = home.join("overlay-containers");
            if ov.exists() && !ov.join("containers.json").exists() && self.index_file.exists() {
                let _ = fs::remove_file(&self.index_file);
                return ContainerStoreData::default();
            }
        }
        if let Ok(content) = fs::read_to_string(&self.index_file) {
            serde_json::from_str(&content).unwrap_or_default()
        } else {
            ContainerStoreData::default()
        }
    }

    fn save_unlocked(&self, data: &ContainerStoreData) -> Result<()> {
        let content = serde_json::to_string(data)?;
        let rand_suffix = hex::encode(rand_id());
        let temp_file = self
            .index_file
            .with_extension(format!("tmp.{}", rand_suffix));
        fs::write(&temp_file, &content)?;
        fs::rename(&temp_file, &self.index_file)?;
        if let Some(home) = self.index_file.parent() {
            let ov = home.join("overlay-containers");
            let _ = fs::create_dir_all(&ov);
            let _ = fs::write(ov.join("containers.json"), &content);
            let lock_p = ov.join("containers.lock");
            if !lock_p.exists() {
                let _ = fs::write(lock_p, "");
            }
            let libpod = home.join("libpod");
            let bolt_p = libpod.join("bolt_state.db");
            if !bolt_p.exists() {
                let _ = fs::create_dir_all(&libpod);
                let _ = fs::write(bolt_p, "");
            }
            let sql_p = home.join("db.sql");
            if !sql_p.exists() {
                let _ = fs::write(sql_p, "");
            }
        }
        Ok(())
    }

    pub fn list(&self) -> Vec<ContainerRecord> {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            Ok(self.load_unlocked().containers)
        })
        .unwrap_or_default()
    }

    #[allow(dead_code)]
    pub fn normalize_container_name(name: &str) -> String {
        name.trim().trim_start_matches('/').to_string()
    }

    pub fn find(&self, query: &str) -> Option<ContainerRecord> {
        let q = Self::normalize_container_name(query);
        if q.is_empty() {
            return None;
        }
        let home = self.index_file.parent().map(Path::to_path_buf);
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let containers = self.load_unlocked().containers;
            if let Some(exact) = containers
                .iter()
                .find(|c| c.name == q || c.id == q)
                .cloned()
            {
                return Ok(Some(exact));
            }
            if let Some(found) = containers.iter().find(|c| c.id.starts_with(&q)).cloned() {
                return Ok(Some(found));
            }
            if let Some(pod_prefix) = q.strip_suffix("-infra") {
                if let Some(h) = &home {
                    if let Ok(raw) = fs::read_to_string(h.join("pods.json")) {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                            if let Some(pods_arr) = val.get("pods").and_then(|v| v.as_array()) {
                                let matched_pod = pods_arr
                                    .iter()
                                    .find(|p_val| {
                                        let pid =
                                            p_val.get("id").and_then(|v| v.as_str()).unwrap_or("");
                                        let pname = p_val
                                            .get("name")
                                            .and_then(|v| v.as_str())
                                            .unwrap_or("");
                                        !pid.is_empty()
                                            && (pname == pod_prefix || pid == pod_prefix)
                                    })
                                    .or_else(|| {
                                        pods_arr.iter().find(|p_val| {
                                            let pid = p_val
                                                .get("id")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("");
                                            !pid.is_empty() && pid.starts_with(pod_prefix)
                                        })
                                    });
                                if let Some(p_val) = matched_pod {
                                    let pname =
                                        p_val.get("name").and_then(|v| v.as_str()).unwrap_or("");
                                    let infra_cid = p_val
                                        .get("infra_container_id")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");
                                    let alt_name = format!("{}-infra", pname);
                                    if let Some(found) = containers
                                        .into_iter()
                                        .find(|c| c.id == infra_cid || c.name == alt_name)
                                    {
                                        return Ok(Some(found));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Ok(None)
        })
        .ok()
        .flatten()
    }

    pub fn add(&self, record: ContainerRecord) -> Result<()> {
        let name = Self::normalize_container_name(&record.name);
        if name.is_empty()
            || !name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
        {
            return Err(anyhow!(
                "Invalid container name '{}': names must match [a-zA-Z0-9][a-zA-Z0-9_.-]*",
                record.name
            ));
        }

        let record = ContainerRecord { name, ..record };

        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_unlocked();
            if let Some(existing) = data
                .containers
                .iter()
                .find(|c| c.name == record.name && c.id != record.id)
            {
                return Err(anyhow!(
                    "creating container storage: the container name \"{}\" is already in use by {} You have to remove that container to be able to reuse that name: that name is already in use, or use --replace to instruct Podman to do so.",
                    record.name,
                    existing.id
                ));
            }
            let cid = record.id.clone();
            data.containers.retain(|c| c.id != cid);
            data.containers.push(record);
            self.save_unlocked(&data)?;
            if let Some(home) = self.index_file.parent() {
                let _ = fs::create_dir_all(home.join("overlay-containers").join(&cid));
            }
            Ok(())
        })
    }

    pub fn update_status(&self, id_or_name: &str, status: ContainerStatus) -> Result<()> {
        let q = Self::normalize_container_name(id_or_name);
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_unlocked();
            let pos = data
                .containers
                .iter()
                .position(|c| c.name == q || c.id == q)
                .or_else(|| data.containers.iter().position(|c| c.id.starts_with(&q)));
            if let Some(idx) = pos {
                let c = &mut data.containers[idx];
                // SIGKILL during `podman stop` (separate process) must not be downgraded.
                if matches!(c.status, ContainerStatus::Exited(137))
                    && matches!(status, ContainerStatus::Exited(code) if code != 137)
                {
                    return Ok(());
                }
                let bundle_path = PathBuf::from(&c.bundle_path);
                c.status = status;
                // Keep bundle start/finish markers in step with the status so
                // `ps` can measure Up/Exited from the transition, not creation.
                match &c.status {
                    ContainerStatus::Running => {
                        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
                        let _ = fs::write(bundle_path.join("started_at"), &now);
                        let _ = fs::write(bundle_path.join("started_at.txt"), &now);
                        let _ = fs::remove_file(bundle_path.join("finished_at"));
                        let _ = fs::remove_file(bundle_path.join("finished_at.txt"));
                    }
                    ContainerStatus::Exited(_) => {
                        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
                        let _ = fs::write(bundle_path.join("finished_at"), &now);
                        let _ = fs::write(bundle_path.join("finished_at.txt"), &now);
                    }
                    _ => {}
                }
                self.save_unlocked(&data)?;
                Ok(())
            } else {
                Err(anyhow!("Container not found: {}", id_or_name))
            }
        })
    }

    pub fn increment_restart_count(&self, id_or_name: &str) -> Result<u32> {
        let q = Self::normalize_container_name(id_or_name);
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_unlocked();
            if let Some(c) = data
                .containers
                .iter_mut()
                .find(|c| c.id == q || c.id.starts_with(&q) || c.name == q)
            {
                c.restart_count += 1;
                let count = c.restart_count;
                self.save_unlocked(&data)?;
                Ok(count)
            } else {
                Err(anyhow!("Container not found: {}", id_or_name))
            }
        })
    }

    pub fn update_health_status(
        &self,
        id_or_name: &str,
        status: crate::health::HealthStatus,
    ) -> Result<()> {
        let q = Self::normalize_container_name(id_or_name);
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_unlocked();
            if let Some(c) = data
                .containers
                .iter_mut()
                .find(|c| c.id == q || c.id.starts_with(&q) || c.name == q)
            {
                c.health_status = status;
                self.save_unlocked(&data)?;
                Ok(())
            } else {
                Err(anyhow!("Container not found: {}", id_or_name))
            }
        })
    }

    pub fn rename(&self, old_query: &str, new_name: &str) -> Result<()> {
        let new_name_trimmed = Self::normalize_container_name(new_name);
        if new_name_trimmed.is_empty()
            || !new_name_trimmed
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            || !new_name_trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
        {
            return Err(anyhow!(
                "names must match [a-zA-Z0-9][a-zA-Z0-9_.-]*: invalid argument"
            ));
        }

        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_unlocked();

            let old_q = Self::normalize_container_name(old_query);
            let old_container = data
                .containers
                .iter()
                .find(|c| c.id == old_q || c.id.starts_with(&old_q) || c.name == old_q)
                .ok_or_else(|| anyhow!("Container not found: {}", old_query))?;

            let old_id = old_container.id.clone();
            if old_container.name == new_name_trimmed {
                return Ok(());
            }

            if data
                .containers
                .iter()
                .any(|c| c.name == new_name_trimmed && c.id != old_id)
            {
                return Err(anyhow!(
                    "Container name '{}' is already in use",
                    new_name_trimmed
                ));
            }

            if let Some(c) = data.containers.iter_mut().find(|c| c.id == old_id) {
                c.name = new_name_trimmed.to_string();
                self.save_unlocked(&data)?;
                Ok(())
            } else {
                Err(anyhow!("Container not found: {}", old_query))
            }
        })
    }

    pub fn set_image(&self, query: &str, new_image: &str) -> Result<()> {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_unlocked();
            let q = Self::normalize_container_name(query);
            if let Some(c) = data
                .containers
                .iter_mut()
                .find(|c| c.id == q || c.id.starts_with(&q) || c.name == q)
            {
                c.image = new_image.to_string();
                self.save_unlocked(&data)?;
            }
            Ok(())
        })
    }

    pub fn remove(&self, query: &str) -> Result<ContainerRecord> {
        let q = Self::normalize_container_name(query);
        if q.is_empty() {
            return Err(anyhow!("Container not found: ''"));
        }
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_unlocked();
            let pos = data
                .containers
                .iter()
                .position(|c| c.name == q || c.id == q)
                .or_else(|| data.containers.iter().position(|c| c.id.starts_with(&q)));

            if let Some(index) = pos {
                let removed = data.containers.remove(index);
                self.save_unlocked(&data)?;
                if let Some(home) = self.index_file.parent() {
                    let _ = fs::remove_dir_all(home.join("overlay-containers").join(&removed.id));
                }

                // Clean up bundle folder
                let bundle = PathBuf::from(&removed.bundle_path);
                if bundle.exists() {
                    #[cfg(unix)]
                    {
                        let mut pids = Vec::new();
                        if let Ok(pid_str) = std::fs::read_to_string(bundle.join("vm.pid")) {
                            if let Ok(pid) = pid_str.trim().parse::<i32>() {
                                pids.push(pid);
                            }
                        }
                        if let Ok(pid_str) = std::fs::read_to_string(bundle.join("container.pid")) {
                            if let Ok(pid) = pid_str.trim().parse::<i32>() {
                                pids.push(pid);
                            }
                        }
                        for pid in pids {
                            unsafe {
                                libc::kill(pid, libc::SIGTERM);
                                let _ = libc::kill(-pid, libc::SIGTERM);
                            }
                            for _ in 0..40 {
                                std::thread::sleep(std::time::Duration::from_millis(50));
                                if unsafe { libc::kill(pid, 0) != 0 } {
                                    break;
                                }
                            }
                            if unsafe { libc::kill(pid, 0) == 0 } {
                                unsafe {
                                    libc::kill(pid, libc::SIGKILL);
                                    let _ = libc::kill(-pid, libc::SIGKILL);
                                }
                            }
                        }
                    }
                    #[cfg(target_os = "windows")]
                    {
                        let pid_file = bundle.join("vm.pid");
                        if let Ok(pid_str) = std::fs::read_to_string(pid_file) {
                            if let Ok(pid) = pid_str.trim().parse::<u32>() {
                                let _ = std::process::Command::new("taskkill")
                                    .args(["/F", "/PID", &pid.to_string()])
                                    .output();
                            }
                        }
                    }

                    if bundle_conmon_is_current_process(&bundle) {
                        let _ = fs::write(bundle.join("deferred-bundle-rm"), "1");
                    } else {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let _ = fs::set_permissions(
                                bundle.join("rootfs"),
                                fs::Permissions::from_mode(0o755),
                            );
                        }
                        if fs::remove_dir_all(&bundle).is_err() {
                            make_tree_writable(&bundle);
                            let _ = fs::remove_dir_all(&bundle);
                        }
                        // Files owned by subordinate uids can only be removed from inside the user namespace.
                        #[cfg(target_os = "linux")]
                        if bundle.exists() {
                            let _ = crate::runtime::linux::remove_cri_bundle(&bundle);
                        }
                    }
                }

                Ok(removed)
            } else {
                Err(anyhow!("Container not found: {}", query))
            }
        })
    }
}

pub(crate) fn make_tree_writable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.is_dir() {
                let mode = meta.permissions().mode();
                if (mode & 0o700) != 0o700 {
                    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700));
                }
                if let Ok(entries) = fs::read_dir(path) {
                    for entry in entries.flatten() {
                        make_tree_writable(&entry.path());
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(unix)]
fn bundle_conmon_is_current_process(bundle: &Path) -> bool {
    if std::env::args().nth(1).as_deref() != Some("__internal-conmon-supervisor") {
        return false;
    }
    if let Ok(s) = fs::read_to_string(bundle.join("conmon.pid")) {
        if let Ok(cp) = s.trim().parse::<i32>() {
            return cp == unsafe { libc::getpid() };
        }
    }
    false
}

#[cfg(not(unix))]
fn bundle_conmon_is_current_process(_bundle: &Path) -> bool {
    false
}

impl super::traits::ContainerReader for ContainerStore {
    fn find(&self, id_or_name: &str) -> Option<ContainerRecord> {
        self.find(id_or_name)
    }

    fn list(&self) -> Vec<ContainerRecord> {
        self.list()
    }
}

impl super::traits::ContainerWriter for ContainerStore {
    fn add(&self, record: ContainerRecord) -> Result<()> {
        self.add(record)
    }

    fn update_status(&self, id_or_name: &str, status: ContainerStatus) -> Result<()> {
        self.update_status(id_or_name, status)
    }

    fn remove(&self, id_or_name: &str) -> Result<()> {
        self.remove(id_or_name).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn record(home: &std::path::Path) -> ContainerRecord {
        ContainerRecord {
            id: "aabbccddeeff".to_string(),
            name: "test-box".to_string(),
            image: "alpine:latest".to_string(),
            command: vec!["/bin/sh".to_string()],
            created_at: Utc::now(),
            status: ContainerStatus::Running,
            bundle_path: home.join("bundle").to_string_lossy().to_string(),
            restart_policy: crate::health::RestartPolicy::No,
            health_status: crate::health::HealthStatus::None,
            restart_count: 0,
            ports: Vec::new(),
            exposed_ports: Vec::new(),
        }
    }

    #[test]
    fn checked_removal_is_exact_idempotent_and_preserves_corrupt_indexes() {
        let home = tempdir().unwrap();
        let store = ContainerStore::with_home(home.path().to_path_buf());
        let first = record(home.path());
        let mut second = first.clone();
        second.id.push_str("0011");
        second.name = "other".into();
        store.add(first.clone()).unwrap();
        store.add(second.clone()).unwrap();
        assert!(store.remove_primary_checked(&first.name).unwrap().is_none());
        assert!(store.remove_primary_checked("aabbcc").unwrap().is_none());
        assert_eq!(
            store.remove_primary_checked(&first.id).unwrap().unwrap().id,
            first.id
        );
        assert!(store.remove_primary_checked(&first.id).unwrap().is_none());
        let persisted: ContainerStoreData =
            serde_json::from_slice(&fs::read(&store.index_file).unwrap()).unwrap();
        assert_eq!(persisted.containers.len(), 1);
        assert_eq!(persisted.containers[0].id, second.id);
        fs::write(&store.index_file, b"broken").unwrap();
        assert!(store.remove_primary_checked(&second.id).is_err());
        assert_eq!(fs::read(&store.index_file).unwrap(), b"broken");
    }

    #[test]
    fn test_container_store_lifecycle() {
        let temp = tempdir().unwrap();
        let store = ContainerStore {
            index_file: temp.path().join("containers.json"),
        };
        let rec = record(temp.path());

        store.add(rec).unwrap();
        assert_eq!(store.list().len(), 1);

        assert!(store.find("aabbcc").is_some());
        assert!(store.find("test-box").is_some());

        store
            .update_status("aabbcc", ContainerStatus::Paused)
            .unwrap();
        let updated = store.find("test-box").unwrap();
        assert_eq!(updated.status, ContainerStatus::Paused);

        store
            .update_health_status("aabbcc", crate::health::HealthStatus::Healthy)
            .unwrap();
        let updated = store.find("test-box").unwrap();
        assert_eq!(updated.health_status, crate::health::HealthStatus::Healthy);

        store.rename("test-box", "renamed-box").unwrap();
        assert!(store.find("renamed-box").is_some());
        assert!(store.find("test-box").is_none());

        store.remove("renamed-box").unwrap();
        assert_eq!(store.list().len(), 0);
    }
}
