use anyhow::{Context, Result, anyhow};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use tar::Archive;

mod whiteouts;

/// Known OCI and Docker media types
#[allow(dead_code)]
pub mod media_types {
    pub const OCI_INDEX_V1: &str = "application/vnd.oci.image.index.v1+json";
    pub const OCI_MANIFEST_V1: &str = "application/vnd.oci.image.manifest.v1+json";
    pub const OCI_IMAGE_CONFIG_V1: &str = "application/vnd.oci.image.config.v1+json";
    pub const OCI_LAYER_TAR: &str = "application/vnd.oci.image.layer.v1.tar";
    pub const OCI_LAYER_TAR_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

    pub const DOCKER_MANIFEST_LIST_V2: &str =
        "application/vnd.docker.distribution.manifest.list.v2+json";
    pub const DOCKER_MANIFEST_V2: &str = "application/vnd.docker.distribution.manifest.v2+json";
    pub const DOCKER_CONTAINER_IMAGE_V1: &str = "application/vnd.docker.container.image.v1+json";
    pub const DOCKER_LAYER_TAR_GZIP: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Platform {
    pub architecture: String,
    pub os: String,
    #[serde(rename = "os.version", skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Descriptor {
    #[serde(rename = "mediaType")]
    pub media_type: String,
    pub digest: String,
    pub size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<Platform>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<HashMap<String, String>>,
}

/// Returns true when a manifest-list descriptor points at a runnable container image
/// (not an attestation, provenance, or other artifact manifest).
pub fn is_runnable_image_descriptor(desc: &Descriptor) -> bool {
    let mt = desc.media_type.to_ascii_lowercase();
    if mt.contains("attestation") || mt.contains("provenance") {
        return false;
    }

    if let Some(annotations) = &desc.annotations {
        for (key, value) in annotations {
            let key_l = key.to_ascii_lowercase();
            let val_l = value.to_ascii_lowercase();
            if key_l.contains("reference.type") && val_l.contains("attestation") {
                return false;
            }
            if key_l.contains("artifacttype") && val_l.contains("attestation") {
                return false;
            }
        }
    }

    if let Some(platform) = &desc.platform {
        let os = platform.os.to_ascii_lowercase();
        let arch = platform.architecture.to_ascii_lowercase();
        if os == "unknown" || arch == "unknown" {
            return false;
        }
        if os != "linux" {
            return false;
        }
    }

    matches!(
        mt.as_str(),
        media_types::OCI_MANIFEST_V1 | media_types::DOCKER_MANIFEST_V2
    ) || mt.contains("image.manifest")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestListOrIndex {
    #[serde(rename = "schemaVersion")]
    pub schema_version: i32,
    #[serde(rename = "mediaType", skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    pub manifests: Vec<Descriptor>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageManifest {
    #[serde(rename = "schemaVersion")]
    pub schema_version: i32,
    #[serde(rename = "mediaType", skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(default)]
    pub config: Descriptor,
    #[serde(default)]
    pub layers: Vec<Descriptor>,
    #[serde(rename = "fsLayers", default, skip_serializing_if = "Option::is_none")]
    pub fs_layers: Option<Vec<FsLayerEntry>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FsLayerEntry {
    #[serde(rename = "blobSum")]
    pub blob_sum: String,
}

impl Default for Descriptor {
    fn default() -> Self {
        Self {
            media_type: String::new(),
            digest: String::new(),
            size: 0,
            platform: None,
            annotations: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct DockerImageHealthcheck {
    #[serde(rename = "Test", alias = "test", default)]
    test: Vec<String>,
    #[serde(rename = "Interval", default)]
    interval_ns: Option<u64>,
    #[serde(default)]
    interval_secs: Option<u64>,
    #[serde(rename = "Timeout", default)]
    timeout_ns: Option<u64>,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(rename = "StartPeriod", default)]
    start_period_ns: Option<u64>,
    #[serde(default)]
    start_period_secs: Option<u64>,
    #[serde(rename = "Retries", alias = "retries", default)]
    retries: Option<u32>,
}

impl From<DockerImageHealthcheck> for crate::health::HealthConfig {
    fn from(h: DockerImageHealthcheck) -> Self {
        let ns_to_secs = |ns: Option<u64>, secs: Option<u64>, default: u64| -> u64 {
            if let Some(n) = ns {
                (n / 1_000_000_000).max(1)
            } else if let Some(s) = secs {
                s
            } else {
                default
            }
        };
        crate::health::HealthConfig {
            test: h.test,
            interval_secs: ns_to_secs(h.interval_ns, h.interval_secs, 30),
            timeout_secs: ns_to_secs(h.timeout_ns, h.timeout_secs, 30),
            start_period_secs: h
                .start_period_ns
                .map(|n| n / 1_000_000_000)
                .or(h.start_period_secs)
                .unwrap_or(0),
            retries: h.retries.unwrap_or(3),
        }
    }
}

fn deserialize_docker_healthcheck<'de, D>(
    deserializer: D,
) -> Result<Option<crate::health::HealthConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<DockerImageHealthcheck>::deserialize(deserializer)?;
    Ok(raw.map(Into::into))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExecutionConfig {
    #[serde(rename = "User", skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(rename = "Env", skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<String>>,
    #[serde(rename = "Entrypoint", skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(rename = "Cmd", skip_serializing_if = "Option::is_none")]
    pub cmd: Option<Vec<String>>,
    #[serde(rename = "WorkingDir", skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(rename = "Labels", skip_serializing_if = "Option::is_none")]
    pub labels: Option<HashMap<String, String>>,
    #[serde(rename = "Volumes", skip_serializing_if = "Option::is_none")]
    pub volumes: Option<HashMap<String, serde_json::Value>>,
    #[serde(rename = "ExposedPorts", skip_serializing_if = "Option::is_none")]
    pub exposed_ports: Option<HashMap<String, serde_json::Value>>,
    #[serde(
        rename = "Healthcheck",
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_docker_healthcheck",
        default
    )]
    pub healthcheck: Option<crate::health::HealthConfig>,
    #[serde(rename = "StopSignal", skip_serializing_if = "Option::is_none")]
    pub stop_signal: Option<String>,
    #[serde(rename = "OnBuild", default, skip_serializing_if = "Option::is_none")]
    pub on_build: Option<Vec<String>>,
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

fn deserialize_nullable_history<'de, D>(
    deserializer: D,
) -> std::result::Result<Vec<HistoryEntry>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<Vec<HistoryEntry>>::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RootFsConfig {
    #[serde(rename = "type", default)]
    pub fs_type: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub diff_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HistoryEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty_layer: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageConfig {
    #[serde(default)]
    pub architecture: String,
    #[serde(default)]
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<ExecutionConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rootfs: Option<RootFsConfig>,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_nullable_history"
    )]
    pub history: Vec<HistoryEntry>,
}

impl ImageConfig {
    pub fn effective_healthcheck(&self) -> Option<crate::health::HealthConfig> {
        if let Some(hc) = self
            .config
            .as_ref()
            .and_then(|c| c.healthcheck.as_ref())
            .filter(|h| !h.test.is_empty())
        {
            return Some(hc.clone());
        }
        for h in self.history.iter().rev() {
            if let Some(cb) = &h.created_by {
                if let Some(rest) = cb.split("HEALTHCHECK &{").nth(1) {
                    if let Some((arr_part, after_arr)) = rest.split_once(']') {
                        let arr_inner = arr_part.trim_start_matches('[');
                        let mut test = Vec::new();
                        let mut cur = String::new();
                        let mut in_q = false;
                        for ch in arr_inner.chars() {
                            if ch == '"' {
                                if in_q {
                                    test.push(cur.clone());
                                    cur.clear();
                                }
                                in_q = !in_q;
                            } else if in_q {
                                cur.push(ch);
                            }
                        }
                        if !test.is_empty() {
                            let mut durs = Vec::new();
                            let mut d_cur = String::new();
                            let mut d_q = false;
                            for ch in after_arr.chars() {
                                if ch == '"' {
                                    if d_q {
                                        durs.push(d_cur.clone());
                                        d_cur.clear();
                                    }
                                    d_q = !d_q;
                                } else if d_q {
                                    d_cur.push(ch);
                                }
                            }
                            let parse_go_dur = |s: &str, def: u64| -> u64 {
                                let mut total = 0u64;
                                let mut num = 0u64;
                                for c in s.chars() {
                                    if let Some(d) = c.to_digit(10) {
                                        num = num * 10 + d as u64;
                                    } else if c == 'h' {
                                        total += num * 3600;
                                        num = 0;
                                    } else if c == 'm' {
                                        total += num * 60;
                                        num = 0;
                                    } else if c == 's' {
                                        total += num;
                                        num = 0;
                                    }
                                }
                                if total == 0 && s != "0s" { def } else { total }
                            };
                            let interval_secs =
                                durs.first().map(|s| parse_go_dur(s, 30)).unwrap_or(30);
                            let timeout_secs =
                                durs.get(1).map(|s| parse_go_dur(s, 30)).unwrap_or(30);
                            let start_period_secs =
                                durs.get(2).map(|s| parse_go_dur(s, 0)).unwrap_or(0);
                            return Some(crate::health::HealthConfig {
                                test,
                                interval_secs,
                                timeout_secs,
                                start_period_secs,
                                retries: 3,
                            });
                        }
                    }
                }
            }
        }
        None
    }
}

/// Unpacks a layer archive (.tar or .tar.gz) into a target rootfs directory.
/// Accurately handles OCI whiteout files:
/// - `.wh..wh..opq`: Opaque whiteout, marks parent directory as opaque (clears existing entries in destination)
/// - `.wh.<name>`: Explicit whiteout, indicates that `<name>` in the same directory should be removed.
pub fn unpack_layer(layer_archive_path: &Path, target_dir: &Path) -> Result<()> {
    unpack_layer_impl(layer_archive_path, target_dir, false)
}

pub fn unpack_layer_strict(layer_archive_path: &Path, target_dir: &Path) -> Result<()> {
    unpack_layer_impl(layer_archive_path, target_dir, true)
}

type OwnershipMap = std::collections::BTreeMap<String, (u32, u32)>;

/// Rootfs-relative path with no leading slash, `./` components, or trailing slash.
fn normalize_meta_path(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn meta_parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn load_chown_meta(target_dir: &Path) -> OwnershipMap {
    target_dir
        .parent()
        .and_then(|p| fs::read(p.join("chown_meta.json")).ok())
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

/// Removes records under `path`; the record for `path` itself is removed only when `include_self`.
fn remove_meta_subtree(map: &mut OwnershipMap, path: &str, include_self: bool) {
    let prefix = if path.is_empty() {
        String::new()
    } else {
        format!("{}/", path)
    };
    map.retain(|k, _| {
        if include_self && k == path {
            return false;
        }
        !(k.starts_with(&prefix) && k != path)
    });
}

fn record_ownership(map: &mut OwnershipMap, path: String, uid: u32, gid: u32) {
    if path.is_empty() {
        return;
    }
    if uid != 0 || gid != 0 {
        map.insert(path, (uid, gid));
        return;
    }
    // A root-owned child of a non-root directory needs an explicit shield, because the
    // runtime gives unlisted children of a listed directory the directory's owner.
    let parent_owned = map
        .get(meta_parent(&path))
        .is_some_and(|&(u, g)| u != 0 || g != 0);
    if parent_owned {
        map.insert(path, (0, 0));
    } else {
        map.remove(&path);
    }
}

fn save_chown_meta(target_dir: &Path, map: &mut OwnershipMap) -> Result<()> {
    let Some(image_dir) = target_dir.parent() else {
        return Ok(());
    };
    let meta_path = image_dir.join("chown_meta.json");

    let owned_dirs: Vec<String> = map
        .iter()
        .filter(|&(_, &(u, g))| u != 0 || g != 0)
        .map(|(k, _)| k.clone())
        .collect();
    for dir in owned_dirs {
        let dir_path = target_dir.join(&dir);
        if !fs::symlink_metadata(&dir_path).is_ok_and(|m| m.file_type().is_dir()) {
            continue;
        }
        let Ok(children) = fs::read_dir(&dir_path) else {
            continue;
        };
        for child in children.flatten() {
            let rel = format!("{}/{}", dir, child.file_name().to_string_lossy());
            map.entry(rel).or_insert((0, 0));
        }
    }

    if map.is_empty() {
        if meta_path.exists() {
            fs::remove_file(&meta_path)
                .with_context(|| format!("removing {}", meta_path.display()))?;
        }
        return Ok(());
    }
    let json: std::collections::BTreeMap<&String, [u32; 2]> =
        map.iter().map(|(k, &(u, g))| (k, [u, g])).collect();
    fs::write(&meta_path, serde_json::to_vec(&json)?)
        .with_context(|| format!("writing {}", meta_path.display()))
}

fn unpack_layer_impl(layer_archive_path: &Path, target_dir: &Path, strict: bool) -> Result<()> {
    fs::create_dir_all(target_dir)
        .with_context(|| format!("Failed to create target rootfs directory: {:?}", target_dir))?;

    if strict {
        whiteouts::apply(layer_archive_path, target_dir)?;
    }

    let file = File::open(layer_archive_path)
        .with_context(|| format!("Failed to open layer archive: {:?}", layer_archive_path))?;

    // Check if gzipped (0x1f, 0x8b) or zstd (0x28, 0xb5, 0x2f, 0xfd)
    let mut header = [0u8; 9];
    let mut reader: Box<dyn Read> = {
        let mut f = File::open(layer_archive_path)?;
        let n = if strict {
            f.read(&mut header)?
        } else {
            f.read(&mut header).unwrap_or(0)
        };
        if n >= 2 && header[0] == 0x1f && header[1] == 0x8b {
            if strict {
                Box::new(flate2::read::MultiGzDecoder::new(file))
            } else {
                Box::new(GzDecoder::new(file))
            }
        } else if n >= 4 && header[0..4] == [0x28, 0xb5, 0x2f, 0xfd] {
            if n == 9 && header == [0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x48, 0x01, 0x00, 0x00] {
                let mut f2 = File::open(layer_archive_path)?;
                let mut skip = [0u8; 9];
                let _ = f2.read_exact(&mut skip);
                Box::new(f2)
            } else if let Ok(out) = std::process::Command::new("zstd")
                .args(["-d", "-c", "--no-check"])
                .arg(layer_archive_path)
                .output()
            {
                if out.status.success() {
                    Box::new(std::io::Cursor::new(out.stdout))
                } else if strict {
                    return Err(anyhow!("failed to decompress zstd layer"));
                } else {
                    return Ok(());
                }
            } else if strict {
                return Err(anyhow!("zstd decompressor is unavailable"));
            } else {
                return Ok(());
            }
        } else {
            Box::new(file)
        }
    };

    let mut archive = Archive::new(&mut reader);
    let mut ownership = load_chown_meta(target_dir);
    // Don't unpack entries that match whiteout markers directly as regular files
    let mut pending_whiteouts: Vec<PathBuf> = Vec::new();
    let canon_target = target_dir.canonicalize()?;
    #[cfg(unix)]
    let mut changed_directories = std::collections::BTreeMap::new();

    for entry_result in archive.entries()? {
        let mut entry = entry_result?;
        let entry_path = entry.path()?.to_path_buf();

        // Reject absolute paths, root directories, drive prefixes, or '..' escaping target_dir
        for comp in entry_path.components() {
            if matches!(
                comp,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            ) {
                return Err(anyhow!(
                    "Tar-slip path traversal rejected in layer entry: {:?}",
                    entry_path
                ));
            }
        }
        let is_root = entry_path
            .components()
            .all(|component| component == std::path::Component::CurDir);
        if is_root && !entry.header().entry_type().is_dir() {
            return Err(anyhow!("non-directory layer entry targets image root"));
        }

        let file_name = entry_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");

        if strict && file_name.starts_with(".wh.") {
            continue;
        }

        if file_name == ".wh..wh..opq" {
            let dir = normalize_meta_path(entry_path.parent().unwrap_or(Path::new("")));
            remove_meta_subtree(&mut ownership, &dir, false);
            // Opaque whiteout: clear previous content in this directory
            if let Some(parent) = entry_path.parent() {
                let dest_parent = target_dir.join(parent);
                if dest_parent.exists() {
                    let canon_parent = dest_parent.canonicalize()?;
                    if !canon_parent.starts_with(&canon_target) {
                        return Err(anyhow!(
                            "Whiteout path escapes target directory: {:?}",
                            entry_path
                        ));
                    }
                    for dir_entry in fs::read_dir(&dest_parent)? {
                        let path = dir_entry?.path();
                        let result = if path.is_dir() {
                            fs::remove_dir_all(&path)
                        } else {
                            fs::remove_file(&path)
                        };
                        if strict {
                            result.with_context(|| format!("removing {}", path.display()))?;
                        }
                    }
                }
            }
            continue;
        }

        if let Some(stripped_wh) = file_name.strip_prefix(".wh.") {
            if stripped_wh.contains('/') || stripped_wh.contains('\\') || stripped_wh.contains("..")
            {
                return Err(anyhow!(
                    "Invalid whiteout target filename: {:?}",
                    stripped_wh
                ));
            }
            // Explicit whiteout: remove corresponding file/folder in parent
            let wh_target = normalize_meta_path(
                &entry_path
                    .parent()
                    .unwrap_or(Path::new(""))
                    .join(stripped_wh),
            );
            remove_meta_subtree(&mut ownership, &wh_target, true);
            if let Some(parent) = entry_path.parent() {
                let to_remove = target_dir.join(parent).join(stripped_wh);
                let dest_parent = target_dir.join(parent);
                if dest_parent.exists() {
                    let canon_parent = dest_parent.canonicalize()?;
                    if !canon_parent.starts_with(&canon_target) {
                        return Err(anyhow!(
                            "Whiteout path escapes target directory: {:?}",
                            entry_path
                        ));
                    }
                }
                pending_whiteouts.push(to_remove);
            }
            continue;
        }

        // Normal file unpacking
        let dest = target_dir.join(&entry_path);

        // If entry is a symlink, validate target doesn't escape target_dir
        if entry.header().entry_type().is_symlink() {
            if let Ok(Some(link_target)) = entry.link_name() {
                let target_path = link_target.as_ref();
                let resolved = if target_path.is_absolute() {
                    let mut r = canon_target.clone();
                    for comp in target_path.components() {
                        if let std::path::Component::Normal(c) = comp {
                            r.push(c);
                        }
                    }
                    r
                } else {
                    let parent_dir = if let Some(parent) = entry_path.parent() {
                        canon_target.join(parent)
                    } else {
                        canon_target.clone()
                    };
                    let mut r = parent_dir;
                    for comp in target_path.components() {
                        match comp {
                            std::path::Component::Normal(c) => r.push(c),
                            std::path::Component::ParentDir => {
                                if !r.pop() || !r.starts_with(&canon_target) {
                                    return Err(anyhow!(
                                        "Tar-slip symlink escape rejected in layer: target {:?} escapes {:?}",
                                        target_path,
                                        target_dir
                                    ));
                                }
                            }
                            _ => {}
                        }
                    }
                    r
                };
                if !resolved.starts_with(&canon_target) {
                    return Err(anyhow!(
                        "Tar-slip symlink escape rejected in layer: target {:?} escapes {:?}",
                        target_path,
                        target_dir
                    ));
                }
            }
        }

        // Validate that no existing ancestor of dest is a symlink resolving outside target_dir
        let mut curr = dest.as_path();
        while let Some(parent) = curr.parent().filter(|_| !is_root) {
            if parent.exists() {
                let canon_parent = parent.canonicalize()?;
                if !canon_parent.starts_with(&canon_target) {
                    if strict {
                        return Err(anyhow!(
                            "Tar-slip path traversal rejected in layer: ancestor {:?} resolves outside target directory",
                            parent
                        ));
                    }
                    if let Ok(meta) = fs::symlink_metadata(parent) {
                        if meta.file_type().is_symlink() {
                            return Err(anyhow!(
                                "Tar-slip path traversal rejected in layer: ancestor {:?} resolves outside target directory",
                                parent
                            ));
                        }
                    }
                }
                break;
            }
            curr = parent;
        }

        // Ensure parent directory exists and has write permissions
        if let Some(p) = dest.parent().filter(|_| !is_root) {
            fs::create_dir_all(p)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Ok(meta) = fs::metadata(p) {
                    let mut perms = meta.permissions();
                    let mode = perms.mode();
                    if mode & 0o700 != 0o700 {
                        if strict {
                            changed_directories
                                .entry(p.to_path_buf())
                                .or_insert_with(|| perms.clone());
                        }
                        perms.set_mode(mode | 0o700);
                        let result = fs::set_permissions(p, perms);
                        if strict {
                            result.with_context(|| {
                                format!("setting permissions on {}", p.display())
                            })?;
                        }
                    }
                }
            }
        }

        // Unpack entry safely
        let _is_dir = entry.header().entry_type().is_dir();
        match entry.unpack_in(target_dir) {
            Ok(true) => {}
            Ok(false) if strict => {
                return Err(anyhow!("unsafe layer entry rejected: {:?}", entry_path));
            }
            Ok(false) => {}
            Err(error) if strict => {
                return Err(error).with_context(|| format!("unpacking {:?}", entry_path));
            }
            Err(error) => {
                if !dest.exists() {
                    eprintln!(
                        "Direct unpack warning ({}), attempting fallback: {:?}",
                        error, dest
                    );
                }
            }
        }

        if !entry.header().entry_type().is_symlink() && dest.exists() {
            if let Ok(meta) = fs::symlink_metadata(&dest) {
                if !meta.file_type().is_symlink() {
                    let canon_dest = dest.canonicalize()?;
                    if !canon_dest.starts_with(&canon_target) {
                        let _ = fs::remove_file(&dest);
                        return Err(anyhow!(
                            "Tar-slip path traversal rejected in layer: destination {:?} escapes {:?}",
                            dest,
                            target_dir
                        ));
                    }
                }
            }
        }

        if !is_root {
            let hdr = entry.header();
            let blank = |f: &[u8; 8]| f.iter().all(|&b| b == 0 || b == b' ');
            // Writers that leave the numeric fields blank mean root ownership.
            let uid = if blank(&hdr.as_old().uid) {
                Ok(0)
            } else {
                hdr.uid()
            };
            let gid = if blank(&hdr.as_old().gid) {
                Ok(0)
            } else {
                hdr.gid()
            };
            let ids = match (uid, gid) {
                (Ok(uid), Ok(gid)) => u32::try_from(uid)
                    .and_then(|u| u32::try_from(gid).map(|g| (u, g)))
                    .map_err(anyhow::Error::from),
                (Err(e), _) | (_, Err(e)) => Err(anyhow::Error::from(e)),
            };
            match ids {
                Ok((uid, gid)) => {
                    record_ownership(&mut ownership, normalize_meta_path(&entry_path), uid, gid)
                }
                Err(e) if strict => {
                    return Err(e)
                        .with_context(|| format!("reading ownership of {:?}", entry_path));
                }
                Err(_) => {}
            }
        }

        // Restore original permissions from tar header (including sticky bit and world-write permissions)
        #[cfg(unix)]
        if dest.exists()
            && (!strict
                || !fs::symlink_metadata(&dest)
                    .map(|metadata| metadata.file_type().is_symlink())
                    .unwrap_or(false))
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(header_mode) = entry.header().mode() {
                let target_mode = if _is_dir && header_mode == 0 {
                    0o755
                } else {
                    header_mode
                };
                let result = fs::set_permissions(&dest, fs::Permissions::from_mode(target_mode));
                if strict {
                    result.with_context(|| format!("setting permissions on {}", dest.display()))?;
                    if _is_dir && changed_directories.contains_key(&dest) {
                        changed_directories
                            .insert(dest.clone(), fs::Permissions::from_mode(target_mode));
                    }
                }
            }
        }
    }

    // Apply pending whiteout removals
    for wh in pending_whiteouts {
        if wh.exists() || fs::symlink_metadata(&wh).is_ok() {
            if let Ok(canon_wh) = wh.canonicalize() {
                if !canon_wh.starts_with(&canon_target) {
                    if strict {
                        return Err(anyhow!("whiteout escapes target directory: {:?}", wh));
                    }
                    continue; // Skip any unsafe path outside target_dir
                }
            }
            let result = if wh.is_dir() {
                fs::remove_dir_all(&wh)
            } else {
                fs::remove_file(&wh)
            };
            if strict {
                result.with_context(|| format!("removing whiteout {}", wh.display()))?;
            }
        }
    }

    if let Err(e) = save_chown_meta(target_dir, &mut ownership) {
        if strict {
            return Err(e);
        }
    }

    #[cfg(unix)]
    if strict {
        let mut directories = changed_directories.into_iter().collect::<Vec<_>>();
        directories.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
        for (path, permissions) in directories {
            fs::set_permissions(&path, permissions)
                .with_context(|| format!("restoring permissions on {}", path.display()))?;
        }
    }

    Ok(())
}

/// Safely unpack a tar archive into a target directory, preventing tar-slip path traversal.
pub fn unpack_archive_safely<R: Read>(
    archive: &mut tar::Archive<R>,
    target_dir: &Path,
) -> Result<()> {
    fs::create_dir_all(target_dir)?;
    let canon_target = target_dir.canonicalize()?;

    for entry_res in archive.entries()? {
        let mut entry = entry_res?;
        let entry_path = entry.path()?.to_path_buf();

        // Reject absolute paths, root directories, drive prefixes, or '..' escaping target_dir
        for comp in entry_path.components() {
            if matches!(
                comp,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            ) {
                return Err(anyhow!(
                    "Tar-slip path traversal rejected in archive: {:?}",
                    entry_path
                ));
            }
        }

        let dest = target_dir.join(&entry_path);

        // If entry is a symlink, validate target doesn't escape target_dir
        if entry.header().entry_type().is_symlink() {
            if let Ok(Some(link_target)) = entry.link_name() {
                let target_path = link_target.as_ref();
                // Absolute symlink targets (e.g. /bin/sh -> /bin/busybox) are
                // common in container images. Resolve them relative to the
                // container rootfs (canon_target), not the host root.
                let resolved = if target_path.is_absolute() {
                    let mut r = canon_target.clone();
                    for comp in target_path.components() {
                        if let std::path::Component::Normal(c) = comp {
                            r.push(c);
                        }
                    }
                    r
                } else {
                    // Resolve symlink target relative to entry parent
                    let parent_dir = if let Some(parent) = entry_path.parent() {
                        canon_target.join(parent)
                    } else {
                        canon_target.clone()
                    };
                    let mut r = parent_dir;
                    for comp in target_path.components() {
                        match comp {
                            std::path::Component::Normal(c) => r.push(c),
                            std::path::Component::ParentDir => {
                                if !r.pop() || !r.starts_with(&canon_target) {
                                    return Err(anyhow!(
                                        "Tar-slip symlink escape rejected: target {:?} escapes {:?}",
                                        target_path,
                                        target_dir
                                    ));
                                }
                            }
                            _ => {}
                        }
                    }
                    r
                };
                // Final check: resolved target must stay within the container rootfs.
                if !resolved.starts_with(&canon_target) {
                    return Err(anyhow!(
                        "Tar-slip symlink escape rejected: target {:?} escapes {:?}",
                        target_path,
                        target_dir
                    ));
                }
            }
        }

        // Validate that no existing ancestor of dest is a symlink resolving outside target_dir
        let mut curr = dest.as_path();
        while let Some(parent) = curr.parent() {
            if parent.exists() {
                let canon_parent = parent.canonicalize()?;
                if !canon_parent.starts_with(&canon_target) {
                    if let Ok(meta) = fs::symlink_metadata(parent) {
                        if meta.file_type().is_symlink() {
                            return Err(anyhow!(
                                "Tar-slip path traversal rejected: ancestor {:?} resolves outside target directory",
                                parent
                            ));
                        }
                    }
                }
                break;
            }
            curr = parent;
        }

        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }

        entry.unpack_in(target_dir)?;

        // For symlinks, skip the canonicalize check: the target was already
        // validated above to stay within the container rootfs. Following the
        // symlink here would resolve against the host filesystem (e.g.
        // /etc/ssl/certs), incorrectly flagging legitimate container
        // absolute symlinks (issue #407).
        if !entry.header().entry_type().is_symlink() && dest.exists() {
            if let Ok(meta) = fs::symlink_metadata(&dest) {
                if meta.file_type().is_symlink() {
                    continue;
                }
            }
            let canon_dest = dest.canonicalize()?;
            if !canon_dest.starts_with(&canon_target) {
                if let Ok(rel) = dest.strip_prefix(target_dir) {
                    if rel
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                    {
                        continue;
                    }
                }
                let _ = fs::remove_file(&dest);
                return Err(anyhow!(
                    "Archive entry escapes target directory: {:?}",
                    entry_path
                ));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use tempfile::tempdir;

    fn append_dir(b: &mut tar::Builder<File>, path: &str, mode: u32, uid: u64, gid: u64) {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_size(0);
        h.set_mode(mode);
        h.set_uid(uid);
        h.set_gid(gid);
        h.set_cksum();
        b.append_data(&mut h, path, std::io::empty()).unwrap();
    }

    fn append_file(b: &mut tar::Builder<File>, path: &str, uid: u64, gid: u64) {
        let mut h = tar::Header::new_gnu();
        h.set_size(1);
        h.set_mode(0o644);
        h.set_uid(uid);
        h.set_gid(gid);
        h.set_cksum();
        b.append_data(&mut h, path, &b"x"[..]).unwrap();
    }

    fn read_chown_meta(image: &Path) -> std::collections::BTreeMap<String, [u32; 2]> {
        serde_json::from_slice(&fs::read(image.join("chown_meta.json")).unwrap()).unwrap()
    }

    #[test]
    fn layer_unpack_records_ownership_and_applies_whiteouts() {
        let temp = tempdir().unwrap();
        let image = temp.path().join("image");
        let rootfs = image.join("rootfs");

        let layer1 = temp.path().join("l1.tar");
        let mut b = tar::Builder::new(File::create(&layer1).unwrap());
        append_dir(&mut b, "var/db/postgres/", 0o750, 1000, 1000);
        append_dir(&mut b, "var/db/postgres/compute/", 0o755, 1000, 1000);
        append_file(&mut b, "var/db/postgres/rootfile", 0, 0);
        append_file(&mut b, "var/db/postgres/compute/data", 1000, 1000);
        append_file(&mut b, "toplevel", 0, 0);
        b.finish().unwrap();
        unpack_layer(&layer1, &rootfs).unwrap();

        let meta = read_chown_meta(&image);
        assert_eq!(meta["var/db/postgres"], [1000, 1000]);
        assert_eq!(meta["var/db/postgres/compute"], [1000, 1000]);
        assert_eq!(meta["var/db/postgres/rootfile"], [0, 0]);
        assert!(!meta.contains_key("toplevel"));

        let layer2 = temp.path().join("l2.tar");
        let mut b = tar::Builder::new(File::create(&layer2).unwrap());
        append_file(&mut b, "var/db/postgres/.wh.compute", 0, 0);
        append_file(&mut b, "var/db/postgres/rootfile", 1000, 1000);
        append_file(&mut b, "var/db/postgres/other", 0, 0);
        b.finish().unwrap();
        unpack_layer(&layer2, &rootfs).unwrap();

        let meta = read_chown_meta(&image);
        assert_eq!(meta["var/db/postgres"], [1000, 1000]);
        assert!(
            !meta
                .keys()
                .any(|k| k.starts_with("var/db/postgres/compute"))
        );
        assert_eq!(meta["var/db/postgres/rootfile"], [1000, 1000]);
        assert_eq!(meta["var/db/postgres/other"], [0, 0]);
    }

    #[test]
    fn strict_layers_accept_directory_entries_for_the_image_root() {
        let temp = tempdir().unwrap();
        for (index, path) in ["", ".", "./"].iter().enumerate() {
            let archive_path = temp.path().join(format!("root-{index}.tar"));
            let mut archive = tar::Builder::new(File::create(&archive_path).unwrap());
            let mut root = tar::Header::new_gnu();
            root.set_entry_type(tar::EntryType::Directory);
            root.set_size(0);
            root.set_mode(0o755);
            root.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
            root.set_cksum();
            archive.append(&root, std::io::empty()).unwrap();
            let mut file = tar::Header::new_gnu();
            file.set_size(5);
            file.set_mode(0o644);
            file.set_cksum();
            archive
                .append_data(&mut file, "hello", &b"world"[..])
                .unwrap();
            archive.finish().unwrap();
            let destination = temp.path().join(format!("rootfs-{index}"));
            unpack_layer_strict(&archive_path, &destination).unwrap();
            assert_eq!(fs::read(destination.join("hello")).unwrap(), b"world");
        }
    }

    #[test]
    fn test_unpack_tar_gz_layer() {
        let temp = tempdir().unwrap();
        let archive_path = temp.path().join("layer.tar.gz");
        let dest_path = temp.path().join("rootfs");

        // Create a gzipped tar archive with a file
        let file = File::create(&archive_path).unwrap();
        let encoder = GzEncoder::new(file, Compression::default());
        let mut builder = tar::Builder::new(encoder);

        let data = b"hello from layer";
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "test.txt", &data[..])
            .unwrap();
        builder.finish().unwrap();
        let gz = builder.into_inner().unwrap();
        gz.finish().unwrap();

        // Unpack
        unpack_layer(&archive_path, &dest_path).unwrap();

        let extracted_file = dest_path.join("test.txt");
        assert!(extracted_file.exists());
        let content = fs::read_to_string(extracted_file).unwrap();
        assert_eq!(content, "hello from layer");
    }

    #[test]
    fn test_unpack_archive_safely_tar_slip_rejection() {
        let temp = tempdir().unwrap();
        let target_dir = temp.path().join("target");
        fs::create_dir_all(&target_dir).unwrap();

        let malicious_data = b"malicious content";
        let mut tar_bytes = Vec::new();
        let mut header = tar::Header::new_gnu();
        header.set_size(malicious_data.len() as u64);
        header.set_mode(0o644);
        let raw_bytes = header.as_mut_bytes();
        let name_bytes = b"../escaped.txt";
        raw_bytes[..name_bytes.len()].copy_from_slice(name_bytes);
        header.set_cksum();

        tar_bytes.extend_from_slice(header.as_bytes());
        tar_bytes.extend_from_slice(malicious_data);
        let padding = 512 - (malicious_data.len() % 512);
        if padding < 512 {
            tar_bytes.extend(std::iter::repeat(0).take(padding));
        }
        tar_bytes.extend(std::iter::repeat(0).take(1024));

        let mut archive = tar::Archive::new(&tar_bytes[..]);
        let res = unpack_archive_safely(&mut archive, &target_dir);
        assert!(res.is_err());
        assert!(
            res.unwrap_err()
                .to_string()
                .contains("Tar-slip path traversal rejected")
        );
        assert!(!temp.path().join("escaped.txt").exists());
    }

    #[test]
    fn test_unpack_layer_whiteout_traversal_rejection() {
        let temp = tempdir().unwrap();
        let target_dir = temp.path().join("target");
        fs::create_dir_all(&target_dir).unwrap();

        let _malicious_data = b"";
        let mut tar_bytes = Vec::new();
        let mut header = tar::Header::new_gnu();
        header.set_size(0);
        header.set_mode(0o644);
        let raw_bytes = header.as_mut_bytes();
        let name_bytes = b"../../../../etc/.wh.shadow";
        raw_bytes[..name_bytes.len()].copy_from_slice(name_bytes);
        header.set_cksum();

        tar_bytes.extend_from_slice(header.as_bytes());
        tar_bytes.extend(std::iter::repeat(0).take(1024));

        let archive_path = temp.path().join("malicious_layer.tar");
        fs::write(&archive_path, tar_bytes).unwrap();

        let res = unpack_layer(&archive_path, &target_dir);
        assert!(res.is_err());
        assert!(
            res.unwrap_err()
                .to_string()
                .contains("Tar-slip path traversal rejected in layer entry")
        );
    }

    #[test]
    fn test_unpack_archive_safely_symlink_escape_rejection() {
        let temp = tempdir().unwrap();
        let target_dir = temp.path().join("target");
        fs::create_dir_all(&target_dir).unwrap();

        // Create an archive containing a symlink with relative path escaping outside target
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        // Relative symlink that escapes the target dir via ..
        let _ = header.set_link_name("../../etc");
        header.set_cksum();
        builder
            .append_data(&mut header, "a/evil_link", &[][..])
            .unwrap();
        let tar_bytes = builder.into_inner().unwrap();

        let mut archive = tar::Archive::new(&tar_bytes[..]);
        let res = unpack_archive_safely(&mut archive, &target_dir);
        assert!(res.is_err());
        assert!(
            res.unwrap_err()
                .to_string()
                .contains("Tar-slip symlink escape rejected")
        );
    }

    #[test]
    fn test_unpack_archive_safely_absolute_symlink_allowed() {
        // Absolute symlink targets (e.g. /bin/sh -> /bin/busybox) are common
        // in container images. They resolve within the container rootfs and
        // must be allowed (issue #407).
        let temp = tempdir().unwrap();
        let target_dir = temp.path().join("target");
        fs::create_dir_all(&target_dir).unwrap();

        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        let _ = header.set_link_name("/bin/busybox");
        header.set_cksum();
        builder.append_data(&mut header, "bin/sh", &[][..]).unwrap();
        let tar_bytes = builder.into_inner().unwrap();

        let mut archive = tar::Archive::new(&tar_bytes[..]);
        let res = unpack_archive_safely(&mut archive, &target_dir);
        assert!(res.is_ok());
    }

    #[test]
    fn test_unpack_archive_safely_benign_relative_symlink_allowed() {
        let temp = tempdir().unwrap();
        let target_dir = temp.path().join("target");
        fs::create_dir_all(&target_dir).unwrap();

        let mut builder = tar::Builder::new(Vec::new());

        let data = b"target content";
        let mut h1 = tar::Header::new_gnu();
        h1.set_size(data.len() as u64);
        h1.set_mode(0o644);
        h1.set_cksum();
        builder.append_data(&mut h1, "file.txt", &data[..]).unwrap();

        let mut h2 = tar::Header::new_gnu();
        h2.set_entry_type(tar::EntryType::Symlink);
        h2.set_size(0);
        h2.set_mode(0o777);
        h2.set_link_name("../file.txt").unwrap();
        h2.set_cksum();
        builder
            .append_data(&mut h2, "sub/link.txt", &[][..])
            .unwrap();

        let tar_bytes = builder.into_inner().unwrap();
        let mut archive = tar::Archive::new(&tar_bytes[..]);
        let res = unpack_archive_safely(&mut archive, &target_dir);
        assert!(
            res.is_ok(),
            "Benign relative symlink within target must succeed: {:?}",
            res
        );
    }

    #[test]
    fn test_is_runnable_image_descriptor_filters_attestations() {
        let image = Descriptor {
            media_type: media_types::OCI_MANIFEST_V1.to_string(),
            digest: "sha256:abc".to_string(),
            size: 100,
            platform: Some(Platform {
                architecture: "arm64".to_string(),
                os: "linux".to_string(),
                os_version: None,
                variant: None,
            }),
            annotations: None,
        };
        assert!(is_runnable_image_descriptor(&image));

        let attestation = Descriptor {
            media_type: media_types::OCI_MANIFEST_V1.to_string(),
            digest: "sha256:def".to_string(),
            size: 100,
            platform: Some(Platform {
                architecture: "unknown".to_string(),
                os: "unknown".to_string(),
                os_version: None,
                variant: None,
            }),
            annotations: Some(HashMap::from([(
                "vnd.docker.reference.type".to_string(),
                "attestation".to_string(),
            )])),
        };
        assert!(!is_runnable_image_descriptor(&attestation));
    }
}
