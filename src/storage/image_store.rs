use crate::oci::image::ImageConfig;
use crate::oci::reference::ImageReference;
use crate::storage::boxr_home;
use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

fn default_image_registry() -> String {
    ImageReference::DEFAULT_REGISTRY.to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageRecord {
    pub id: String, // Short 12-char ID or full sha256
    pub reference: String,
    pub tag: String,
    /// Normalized registry host (e.g. "registry-1.docker.io").
    /// Defaults to Docker Hub for records written before this field existed.
    #[serde(default = "default_image_registry")]
    pub registry: String,
    pub manifest_digest: String,
    pub config_digest: String,
    pub size_bytes: i64,
    pub created_at: DateTime<Utc>,
    pub rootfs_path: String,
    pub config: ImageConfig,
}

impl ImageRecord {
    /// Repository name for display and filters: qualified with the registry
    /// unless it is the default Docker Hub registry, e.g. "library/alpine"
    /// for Docker Hub but "ghcr.io/org/repo" elsewhere.
    pub fn display_reference(&self) -> String {
        if self.reference == "<none>" || self.registry.is_empty() {
            self.reference.clone()
        } else if self.registry == ImageReference::DEFAULT_REGISTRY {
            self.reference.clone()
        } else {
            format!("{}/{}", self.registry, self.reference)
        }
    }

    /// Fully qualified "registry/repository:tag" string, usable as a query.
    pub fn qualified_name(&self) -> String {
        if self.reference == "<none>" || self.registry.is_empty() {
            format!("{}:{}", self.reference, self.tag)
        } else {
            format!("{}/{}:{}", self.registry, self.reference, self.tag)
        }
    }

    /// 64-character lowercase hex image ID (without `sha256:` prefix).
    pub fn full_hex_id(&self) -> String {
        let raw = self.id.strip_prefix("sha256:").unwrap_or(&self.id);
        if raw.len() == 64 && raw.chars().all(|c| c.is_ascii_hexdigit()) {
            return raw.to_string();
        }
        let c = self
            .config_digest
            .strip_prefix("sha256:")
            .unwrap_or(&self.config_digest);
        if c.len() == 64 && c.chars().all(|c| c.is_ascii_hexdigit()) && c.starts_with(raw) {
            return c.to_string();
        }
        let m = self
            .manifest_digest
            .strip_prefix("sha256:")
            .unwrap_or(&self.manifest_digest);
        if m.len() == 64 && m.chars().all(|c| c.is_ascii_hexdigit()) && m.starts_with(raw) {
            return m.to_string();
        }
        if c.len() == 64 && c.chars().all(|c| c.is_ascii_hexdigit()) {
            return c.to_string();
        }
        if m.len() == 64 && m.chars().all(|c| c.is_ascii_hexdigit()) {
            return m.to_string();
        }
        format!("{:0<64}", raw)
    }
}

/// Collapse duplicate rows for image listing.
///
/// The same untagged image could be stored twice, once with an empty
/// registry (added by the builder as an intermediate) and once with
/// registry `localhost` (the displaced tag pushed back as untagged on
/// rebuild), so `boxr images` printed two identical `<none>` rows.
/// Untagged rows are deduped by image ID regardless of registry. Tagged
/// rows are deduped only when repository, tag, and ID all match, so two
/// tags of one image (latest and v2) both still list. The read-only
/// flag is part of the key so an additional image store row is not
/// hidden by a primary store row.
pub fn dedupe_image_rows(rows: Vec<(ImageRecord, bool)>) -> Vec<(ImageRecord, bool)> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(rows.len());
    for (img, read_only) in rows {
        let key = if img.reference == "<none>" && img.tag == "<none>" {
            (
                read_only,
                img.full_hex_id(),
                "<none>".to_string(),
                "<none>".to_string(),
            )
        } else {
            (
                read_only,
                img.full_hex_id(),
                img.display_reference(),
                img.tag.clone(),
            )
        };
        if seen.insert(key) {
            out.push((img, read_only));
        }
    }
    out
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ImageStoreData {
    images: Vec<ImageRecord>,
    #[serde(default)]
    parents: std::collections::HashMap<String, String>,
    #[serde(default)]
    intermediates: std::collections::HashSet<String>,
}

/// True when `query` identifies `img`: by image id prefix, by manifest
/// digest, or by normalized (registry, repository, tag) reference.
///
/// The reference is parsed with `ImageReference::parse`, which normalizes
/// Docker Hub aliases (`docker.io`, `index.docker.io`,
/// `registry-1.docker.io`), adds the `library/` prefix for official images,
/// applies the default `latest` tag, and handles registry ports. Equivalent
/// spellings of the same image (e.g. `alpine`,
/// `docker.io/library/alpine:latest`) therefore match the same record.
pub fn query_matches_image(img: &ImageRecord, query: &str) -> bool {
    let query = query
        .trim()
        .strip_prefix("containers-storage:")
        .or_else(|| query.trim().strip_prefix("docker://"))
        .unwrap_or_else(|| query.trim());
    if query.is_empty() {
        return false;
    }
    if img.id.starts_with(query) || img.full_hex_id().starts_with(query) {
        return true;
    }
    let cfg_hex = img
        .config_digest
        .strip_prefix("sha256:")
        .unwrap_or(&img.config_digest);
    if !cfg_hex.is_empty() && (cfg_hex.starts_with(query) || img.config_digest == query) {
        return true;
    }
    let list_digest = img
        .config
        .config
        .as_ref()
        .and_then(|c| c.labels.as_ref())
        .and_then(|l| l.get("io.boxr.list_digest"))
        .map(|s| s.as_str());
    if let Some(hex) = query.strip_prefix("sha256:") {
        return img.manifest_digest == query
            || list_digest == Some(query)
            || img.tag == query
            || img.tag.ends_with(&format!("@{}", query))
            || img.id.starts_with(hex)
            || img.full_hex_id().starts_with(hex)
            || img.config_digest == query
            || (!cfg_hex.is_empty() && cfg_hex.starts_with(hex));
    }
    if query == "<none>:<none>" || query == "/<none>:<none>" || query == "<none>" {
        return img.reference == "<none>";
    }
    if query == &img.qualified_name()
        || (query == &img.display_reference() && img.tag == ImageReference::DEFAULT_TAG)
    {
        return true;
    }
    match ImageReference::parse(query) {
        Ok(r) => {
            if let Some(digest) = r.digest {
                return img.manifest_digest == digest
                    || list_digest == Some(digest.as_str())
                    || img.tag == digest
                    || img.tag.ends_with(&format!("@{}", digest));
            }
            let clean_q = query
                .trim()
                .strip_prefix("docker://")
                .or_else(|| query.trim().strip_prefix("containers-storage:"))
                .unwrap_or(query.trim());
            let query_has_explicit_registry = if let Some((first, _)) = clean_q.split_once('/') {
                first.contains('.') || first.contains(':') || first == "localhost"
            } else {
                false
            };
            let (reg, repo, tag) = record_identity(img);
            let repo_matches = repo == r.repository
                || (!query_has_explicit_registry
                    && (repo.strip_prefix("library/") == Some(r.repository.as_str())
                        || r.repository.strip_prefix("library/") == Some(repo.as_str())));
            if tag == r.tag && repo_matches {
                if reg == r.registry
                    || (!query_has_explicit_registry
                        && (reg == "localhost" || reg == "registry-1.docker.io"))
                {
                    return true;
                }
            }
            false
        }
        Err(_) => {
            // Fall back to the historical raw comparison for unparseable queries.
            img.reference == query
        }
    }
}

/// Canonical (registry, repository, tag) identity for a stored record. The
/// record's reference is parsed exactly like a query so that legacy records
/// written with un-normalized references (e.g. "test101" instead of
/// "library/test101") still match normalized queries.
fn record_identity(img: &ImageRecord) -> (String, String, String) {
    let probe = format!("{}/{}:{}", img.registry, img.reference, img.tag);
    match ImageReference::parse(&probe) {
        Ok(r) => (r.registry, r.repository, r.tag),
        Err(_) => (img.registry.clone(), img.reference.clone(), img.tag.clone()),
    }
}

/// True when two image query strings name the same image, normalizing
/// registry aliases, `library/` prefixes, default tags, and digests.
/// Used where exact string comparison would miss equivalent spellings
/// (e.g. checking whether a container uses the image being removed).
pub fn refs_equivalent(a: &str, b: &str) -> bool {
    match (ImageReference::parse(a), ImageReference::parse(b)) {
        (Ok(ra), Ok(rb)) => {
            match (ra.digest.as_deref(), rb.digest.as_deref()) {
                // A digest pins an exact image: both sides must carry the
                // same digest. A digest on only one side is never equivalent
                // to a tag on the other.
                (Some(da), Some(db)) => da == db,
                (Some(_), None) | (None, Some(_)) => false,
                (None, None) => {
                    ra.registry == rb.registry && ra.repository == rb.repository && ra.tag == rb.tag
                }
            }
        }
        _ => a.trim() == b.trim(),
    }
}

pub struct ImageStore {
    index_file: PathBuf,
}

impl ImageStore {
    pub fn new() -> Self {
        Self::with_home(boxr_home())
    }

    pub fn with_home(home: PathBuf) -> Self {
        Self {
            index_file: home.join("images.json"),
        }
    }

    pub fn home(&self) -> &Path {
        self.index_file.parent().unwrap_or(Path::new("."))
    }

    fn load_unlocked(&self) -> ImageStoreData {
        let mut data: ImageStoreData = if let Ok(content) = fs::read_to_string(&self.index_file) {
            serde_json::from_str(&content).unwrap_or_default()
        } else {
            ImageStoreData::default()
        };

        let globals = crate::cli::podman_globals::podman_global_options();
        let mut alt_roots: Vec<PathBuf> = Vec::new();
        let mut storage_opts = globals.storage_opts.clone();
        if storage_opts.is_empty() {
            if let Some(meta) = crate::storage::remote_service_meta_for_globals(&globals) {
                if let Some(arr) = meta.get("storage_opts").and_then(|v| v.as_array()) {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            storage_opts.push(s.to_string());
                        }
                    }
                }
            }
        }
        for opt in &storage_opts {
            if let Some((k, v)) = opt.split_once('=') {
                if k.ends_with(".imagestore") {
                    alt_roots.push(PathBuf::from(v));
                }
            }
        }
        if let Some(ref is_dir) = globals.imagestore {
            alt_roots.push(is_dir.clone());
        }
        for env_key in [
            "CONTAINERS_STORAGE_CONF_OVERRIDE",
            "CONTAINERS_STORAGE_CONF",
        ] {
            if let Ok(conf_path) = std::env::var(env_key) {
                if let Ok(content) = fs::read_to_string(&conf_path) {
                    for line in content.lines() {
                        let trimmed = line.split('#').next().unwrap_or("").trim();
                        if let Some((k, v)) = trimmed.split_once('=') {
                            if k.trim() == "imagestore" {
                                let clean = v.trim().trim_matches('"').trim_matches('\'').trim();
                                if !clean.is_empty() {
                                    alt_roots.push(PathBuf::from(clean));
                                }
                            }
                        }
                    }
                }
            }
        }
        for alt_root in alt_roots {
            let alt_file = alt_root.join("images.json");
            if alt_file.exists() && alt_file != self.index_file {
                if let Ok(content) = fs::read_to_string(&alt_file) {
                    if let Ok(alt_data) = serde_json::from_str::<ImageStoreData>(&content) {
                        for alt_img in alt_data.images {
                            if !data.images.iter().any(|i| {
                                i.id == alt_img.id
                                    && i.reference == alt_img.reference
                                    && i.tag == alt_img.tag
                            }) {
                                data.images.push(alt_img);
                            }
                        }
                    }
                }
            }
        }
        data
    }

    fn save_unlocked(&self, data: &ImageStoreData) -> Result<()> {
        let globals = crate::cli::podman_globals::podman_global_options();
        let filtered = if let Some(ref is_dir) = globals.imagestore {
            if self.index_file.parent() != Some(is_dir.as_path()) {
                let imgs = data
                    .images
                    .iter()
                    .filter(|img| !Path::new(&img.rootfs_path).starts_with(is_dir))
                    .cloned()
                    .collect();
                ImageStoreData {
                    images: imgs,
                    intermediates: data.intermediates.clone(),
                    parents: data.parents.clone(),
                }
            } else {
                ImageStoreData {
                    images: data.images.clone(),
                    intermediates: data.intermediates.clone(),
                    parents: data.parents.clone(),
                }
            }
        } else {
            ImageStoreData {
                images: data.images.clone(),
                intermediates: data.intermediates.clone(),
                parents: data.parents.clone(),
            }
        };
        #[cfg(unix)]
        for image in &filtered.images {
            super::managed_rootfs::check_publish(Path::new(&image.rootfs_path), self.home())?;
        }
        self.save_primary_unlocked(&filtered)
    }

    fn save_primary_unlocked(&self, data: &ImageStoreData) -> Result<()> {
        let content = serde_json::to_string_pretty(data)?;
        let rand_suffix = hex::encode(crate::storage::container_store::rand_id());
        let temp_file = self
            .index_file
            .with_extension(format!("tmp.{}", rand_suffix));
        fs::write(&temp_file, content)?;
        fs::rename(&temp_file, &self.index_file)?;
        Ok(())
    }

    pub fn list(&self) -> Vec<ImageRecord> {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            Ok(self.load_unlocked().images)
        })
        .unwrap_or_default()
    }

    /// Read the primary image index, reporting corrupt or inaccessible data.
    pub fn list_primary_checked(&self) -> Result<Vec<ImageRecord>> {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            Ok(self.load_primary_checked()?.images)
        })
    }

    fn load_primary_checked(&self) -> Result<ImageStoreData> {
        let content = match fs::read_to_string(&self.index_file) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ImageStoreData::default());
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("reading {}", self.index_file.display()));
            }
        };
        serde_json::from_str(&content)
            .with_context(|| format!("parsing {}", self.index_file.display()))
    }

    pub fn find(&self, query: &str) -> Option<ImageRecord> {
        self.find_with_platform(query, None)
    }

    pub fn find_with_platform(&self, query: &str, platform: Option<&str>) -> Option<ImageRecord> {
        let query_trimmed = query.trim();
        if query_trimmed.is_empty() {
            return None;
        }
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_unlocked();
            let mut matching: Vec<ImageRecord> = data
                .images
                .iter()
                .rev()
                .filter(|img| query_matches_image(img, query_trimmed))
                .cloned()
                .collect();
            if matching.is_empty() {
                let mut alt_roots = additional_image_store_roots_from_env();
                if let Ok(env_roots) = std::env::var("BOXR_ADDITIONAL_IMAGE_STORE") {
                    for part in env_roots.split(':') {
                        let trimmed = part.trim();
                        if !trimmed.is_empty() {
                            alt_roots.push(PathBuf::from(trimmed));
                        }
                    }
                }
                for alt_root in alt_roots {
                    let alt_file = alt_root.join("images.json");
                    if alt_file.exists() && alt_file != self.index_file {
                        if let Ok(content) = fs::read_to_string(&alt_file) {
                            if let Ok(alt_data) = serde_json::from_str::<ImageStoreData>(&content) {
                                for alt_img in alt_data.images {
                                    if query_matches_image(&alt_img, query_trimmed) {
                                        matching.push(alt_img);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if matching.is_empty() {
                return Ok(None);
            }
            let _ = &mut data;
            if let Some(target_plat) = platform {
                let (target_os, norm_arch) = {
                    let (os, arch) = if let Some((os, arch)) = target_plat.split_once('/') {
                        (Some(os), arch)
                    } else {
                        (None, target_plat)
                    };
                    let norm = match arch {
                        "x86_64" => "amd64",
                        "aarch64" => "arm64",
                        other => other,
                    };
                    (os, norm)
                };
                return Ok(matching.into_iter().find(|img| {
                    let img_arch = match img.config.architecture.as_str() {
                        "x86_64" => "amd64",
                        "aarch64" => "arm64",
                        other => other,
                    };
                    let arch_matches = img_arch == norm_arch;
                    let os_matches = if let Some(tos) = target_os {
                        img.config.os.eq_ignore_ascii_case(tos)
                    } else {
                        true
                    };
                    arch_matches && os_matches
                }));
            }

            // When no specific platform requested: prefer matching host arch & os,
            // but if none match, fall back to the first matching image in the store.
            let host_arch = match std::env::consts::ARCH {
                "x86_64" => "amd64",
                "aarch64" => "arm64",
                other => other,
            };
            let default_os = if cfg!(target_os = "windows") {
                "windows"
            } else {
                "linux"
            };
            if let Some(preferred) = matching.iter().find(|img| {
                let img_arch = match img.config.architecture.as_str() {
                    "x86_64" => "amd64",
                    "aarch64" => "arm64",
                    other => other,
                };
                img_arch == host_arch && img.config.os.eq_ignore_ascii_case(default_os)
            }) {
                return Ok(Some(preferred.clone()));
            }

            Ok(matching.into_iter().next())
        })
        .ok()
        .flatten()
    }

    pub fn add(&self, record: ImageRecord) -> Result<()> {
        self.add_impl(record, false)
    }

    pub fn add_primary_checked(&self, record: ImageRecord) -> Result<()> {
        self.add_impl(record, true)
    }

    /// Remove all primary-index aliases for the image and collect unused
    /// generations published with CRI rootfs lease tracking.
    pub fn remove_primary_image_checked(&self, query: &str) -> Result<bool> {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_primary_checked()?;
            let Some(selected) = data
                .images
                .iter()
                .rev()
                .find(|image| query_matches_image(image, query))
            else {
                #[cfg(unix)]
                super::managed_rootfs::collect(
                    self.home(),
                    data.images.iter().map(|img| Path::new(&img.rootfs_path)),
                )?;
                return Ok(false);
            };
            let identifier = if selected.config_digest.is_empty() {
                selected.id.clone()
            } else {
                selected.config_digest.clone()
            };
            let removed_ids = data
                .images
                .iter()
                .filter(|image| {
                    let id = if image.config_digest.is_empty() {
                        &image.id
                    } else {
                        &image.config_digest
                    };
                    *id == identifier
                })
                .map(|image| image.id.clone())
                .collect::<std::collections::HashSet<_>>();
            data.images.retain(|image| {
                let id = if image.config_digest.is_empty() {
                    &image.id
                } else {
                    &image.config_digest
                };
                *id != identifier
            });
            for id in removed_ids {
                if !data.images.iter().any(|image| image.id == id) {
                    data.parents.remove(&id);
                    data.intermediates.remove(&id);
                }
            }
            self.save_primary_unlocked(&data)?;
            #[cfg(unix)]
            super::managed_rootfs::collect(
                self.home(),
                data.images.iter().map(|img| Path::new(&img.rootfs_path)),
            )?;
            Ok(true)
        })
    }

    fn add_impl(&self, record: ImageRecord, checked: bool) -> Result<()> {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = if checked {
                self.load_primary_checked()?
            } else {
                self.load_unlocked()
            };
            #[cfg(unix)]
            super::managed_rootfs::check_publish(Path::new(&record.rootfs_path), self.home())?;
            fn norm_arch(a: &str) -> &str {
                match a {
                    "x86_64" => "amd64",
                    "aarch64" => "arm64",
                    other => other,
                }
            }
            if record.reference == "<none>" {
                data.images
                    .retain(|img| !(img.id == record.id && img.reference == "<none>"));
            } else {
                let mut displaced_ids = Vec::new();
                data.images.retain(|img| {
                    let same_slot = img.registry == record.registry
                        && img.reference == record.reference
                        && img.tag == record.tag
                        && norm_arch(&img.config.architecture)
                            == norm_arch(&record.config.architecture)
                        && img.config.os.eq_ignore_ascii_case(&record.config.os);
                    if same_slot {
                        if img.id != record.id {
                            displaced_ids.push(img.clone());
                        }
                        false
                    } else {
                        true
                    }
                });
                for mut old in displaced_ids {
                    let still_named = data
                        .images
                        .iter()
                        .any(|i| i.id == old.id && i.reference != "<none>");
                    // The builder may already have stored this image as
                    // untagged (with an empty registry). Pushing the
                    // displaced tag back as a second untagged record is
                    // what made `boxr images` print duplicate rows.
                    let already_untagged = data
                        .images
                        .iter()
                        .any(|i| i.id == old.id && i.reference == "<none>");
                    if !still_named && !already_untagged {
                        record_untagged_image_history(&self.index_file, &old);
                        old.reference = "<none>".to_string();
                        old.tag = "<none>".to_string();
                        data.images.push(old);
                    }
                }
            }
            data.images.push(record);
            if checked {
                self.save_primary_unlocked(&data)?;
            } else {
                self.save_unlocked(&data)?;
            }
            Ok(())
        })
    }

    pub fn set_parent(&self, child_id: &str, parent_id: &str) {
        if child_id == parent_id || child_id.is_empty() || parent_id.is_empty() {
            return;
        }
        let _ = crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_unlocked();
            data.parents
                .insert(child_id.to_string(), parent_id.to_string());
            self.save_unlocked(&data)?;
            Ok(())
        });
    }

    pub fn get_parent(&self, child_id: &str) -> Option<String> {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let data = self.load_unlocked();
            Ok(data.parents.get(child_id).cloned())
        })
        .ok()
        .flatten()
    }

    pub fn mark_intermediate(&self, id: &str) {
        let _ = crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_unlocked();
            data.intermediates.insert(id.to_string());
            self.save_unlocked(&data)?;
            Ok(())
        });
    }

    pub fn is_intermediate(&self, id: &str) -> bool {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let data = self.load_unlocked();
            Ok(data.intermediates.contains(id)
                || (data
                    .images
                    .iter()
                    .any(|i| i.id == id && i.reference == "<none>")
                    && data.parents.values().any(|p| p == id)))
        })
        .unwrap_or(false)
    }

    pub fn has_children(&self, parent_id: &str) -> bool {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let data = self.load_unlocked();
            Ok(data
                .parents
                .iter()
                .any(|(child, p)| p == parent_id && data.images.iter().any(|i| &i.id == child)))
        })
        .unwrap_or(false)
    }

    pub fn untag_to_intermediate(&self, query: &str) -> Result<ImageRecord> {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_unlocked();
            let pos = data
                .images
                .iter()
                .position(|img| img.qualified_name() == query)
                .or_else(|| {
                    data.images
                        .iter()
                        .position(|img| query_matches_image(img, query))
                })
                .ok_or_else(|| anyhow!("Image not found: '{}'", query))?;
            let orig = data.images[pos].clone();
            record_untagged_image_history(&self.index_file, &orig);
            let other_tags = data
                .images
                .iter()
                .enumerate()
                .any(|(i, img)| i != pos && img.id == orig.id && img.reference != "<none>");
            if other_tags {
                data.images.remove(pos);
            } else {
                data.images[pos].reference = "<none>".to_string();
                data.images[pos].tag = "<none>".to_string();
                data.intermediates.insert(orig.id.clone());
            }
            self.save_unlocked(&data)?;
            Ok(orig)
        })
    }

    pub fn prune_untagged_parents(&self, start_parent_id: Option<String>) -> Vec<String> {
        let mut deleted_full_ids = Vec::new();
        let mut cur = start_parent_id;
        while let Some(pid) = cur {
            if self.has_children(&pid) {
                break;
            }
            let parent_rec = self
                .list()
                .into_iter()
                .find(|i| i.id == pid && i.reference == "<none>" && i.tag == "<none>");
            if let Some(p_img) = parent_rec {
                let next_parent = self.get_parent(&p_img.id);
                if self.remove(&p_img.id).is_ok() {
                    deleted_full_ids.push(p_img.full_hex_id());
                }
                cur = next_parent;
            } else {
                break;
            }
        }
        deleted_full_ids
    }

    pub fn remove(&self, query: &str) -> Result<ImageRecord> {
        let query_trimmed = query.trim();
        if query_trimmed.is_empty() {
            return Err(anyhow!("Image not found: ''"));
        }
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_unlocked();

            let pos = data
                .images
                .iter()
                .position(|img| img.qualified_name() == query_trimmed)
                .or_else(|| {
                    data.images
                        .iter()
                        .position(|img| query_matches_image(img, query_trimmed))
                });

            if let Some(index) = pos {
                let removed = data.images.remove(index);
                if !data.images.iter().any(|img| img.id == removed.id) {
                    data.parents.remove(&removed.id);
                    data.intermediates.remove(&removed.id);
                }
                self.save_unlocked(&data)?;
                record_untagged_image_history(&self.index_file, &removed);

                // Only clean up rootfs directory if NO OTHER image shares this rootfs_path
                // and the rootfs resides within this store's root directory.
                let is_shared = data.images.iter().any(|img| {
                    img.rootfs_path == removed.rootfs_path
                        || img.manifest_digest == removed.manifest_digest
                });
                let rootfs = PathBuf::from(&removed.rootfs_path);
                #[cfg(unix)]
                if super::managed_rootfs::is_managed(&rootfs) {
                    if !is_shared {
                        super::managed_rootfs::collect(
                            self.home(),
                            data.images.iter().map(|img| Path::new(&img.rootfs_path)),
                        )?;
                    }
                    return Ok(removed);
                }
                let store_root = self.index_file.parent().unwrap_or(Path::new("."));
                let is_local_to_store = rootfs.starts_with(store_root)
                    && !removed
                        .rootfs_path
                        .starts_with("/var/tmp/boxr-e2e-tar-cache")
                    && !removed.rootfs_path.starts_with("/tmp/boxr-e2e-tar-cache");
                if !is_shared && is_local_to_store {
                    if rootfs.exists() {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let _ = fs::set_permissions(&rootfs, fs::Permissions::from_mode(0o755));
                        }
                        if fs::remove_dir_all(&rootfs).is_err() {
                            crate::storage::container_store::make_tree_writable(&rootfs);
                            let _ = fs::remove_dir_all(&rootfs);
                        }
                    }
                    if let Some(parent) = rootfs.parent() {
                        let root_dir = self.index_file.parent().unwrap_or(Path::new("."));
                        if parent.exists() && parent != root_dir && parent != Path::new("/") {
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt;
                                let _ =
                                    fs::set_permissions(parent, fs::Permissions::from_mode(0o755));
                            }
                            if fs::remove_dir_all(parent).is_err() {
                                crate::storage::container_store::make_tree_writable(parent);
                                let _ = fs::remove_dir_all(parent);
                            }
                        }
                    }
                }

                Ok(removed)
            } else {
                Err(anyhow!("Image not found: {}", query))
            }
        })
    }

    pub fn remove_metadata_only(&self, query: &str) -> Result<ImageRecord> {
        crate::storage::index_lock::with_index_lock(&self.index_file, || {
            let mut data = self.load_unlocked();
            let query_trimmed = query.trim();

            let pos = data
                .images
                .iter()
                .position(|img| img.qualified_name() == query_trimmed)
                .or_else(|| {
                    data.images
                        .iter()
                        .position(|img| query_matches_image(img, query_trimmed))
                });

            if let Some(index) = pos {
                let removed = data.images.remove(index);
                self.save_unlocked(&data)?;
                record_untagged_image_history(&self.index_file, &removed);
                Ok(removed)
            } else {
                Err(anyhow!("Image not found: {}", query))
            }
        })
    }

    /// Commit a container's current filesystem snapshot into a new image
    pub fn commit_container(
        &self,
        container: &crate::storage::ContainerRecord,
        repo_tag: Option<&str>,
        message: Option<&str>,
        author: Option<&str>,
    ) -> Result<ImageRecord> {
        self.commit_container_with_changes(container, repo_tag, message, author, &[])
    }

    pub fn commit_container_with_changes(
        &self,
        container: &crate::storage::ContainerRecord,
        repo_tag: Option<&str>,
        message: Option<&str>,
        author: Option<&str>,
        changes: &[String],
    ) -> Result<ImageRecord> {
        let home = boxr_home();
        use sha2::{Digest, Sha256};
        let random_id = hex::encode(Sha256::digest(crate::storage::container_store::rand_id()));
        let image_id = format!("sha256:{}", random_id);
        let safe_id = image_id.replace(':', "_");

        let dest_image_dir = home.join("images").join(&safe_id);
        let dest_rootfs = dest_image_dir.join("rootfs");
        fs::create_dir_all(&dest_rootfs)?;

        let container_rootfs = PathBuf::from(&container.bundle_path).join("rootfs");
        crate::storage::overlay::OverlayDriver::create_hardlink_tree(
            &container_rootfs,
            &dest_rootfs,
        )?;
        if let Some(base_img) = self.find(&container.image) {
            let _ = fs::write(
                dest_image_dir.join("parent_rootfs.txt"),
                &base_img.rootfs_path,
            );
        }

        let _ = fs::remove_file(dest_rootfs.join("boxr-run.sh"));
        let _ = fs::remove_file(dest_rootfs.join("boxr-exitcode"));
        let _ = fs::remove_file(dest_rootfs.join("logs.txt"));
        let _ = fs::remove_dir_all(dest_rootfs.join("run/secrets"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dest_rootfs, fs::Permissions::from_mode(0o755));
        }

        let (repo, tag, reg) = if let Some(full_tag) = repo_tag {
            let parsed_ref = ImageReference::parse(full_tag).unwrap_or(ImageReference {
                registry: ImageReference::DEFAULT_REGISTRY.to_string(),
                repository: full_tag.to_string(),
                tag: ImageReference::DEFAULT_TAG.to_string(),
                digest: None,
            });
            let name_only = full_tag
                .split('@')
                .next()
                .unwrap_or(full_tag)
                .split(':')
                .next()
                .unwrap_or(full_tag);
            let first_comp = full_tag.split('/').next().unwrap_or("");
            let has_registry = full_tag.contains('/')
                && (first_comp.contains('.')
                    || first_comp.contains(':')
                    || first_comp == "localhost");
            if !has_registry {
                let repo_part = name_only.strip_prefix("localhost/").unwrap_or(name_only);
                (
                    repo_part.to_string(),
                    parsed_ref.tag.clone(),
                    "localhost".to_string(),
                )
            } else {
                (
                    parsed_ref.repository.clone(),
                    parsed_ref.tag.clone(),
                    parsed_ref.registry.clone(),
                )
            }
        } else {
            (
                "<none>".to_string(),
                "<none>".to_string(),
                ImageReference::DEFAULT_REGISTRY.to_string(),
            )
        };

        let mut base_config = self
            .find(&container.image)
            .map(|i| i.config)
            .unwrap_or_else(|| crate::oci::image::ImageConfig {
                architecture: std::env::consts::ARCH.to_string(),
                os: "linux".to_string(),
                config: Some(crate::oci::image::ExecutionConfig {
                    cmd: Some(container.command.clone()),
                    ..Default::default()
                }),
                rootfs: None,
                history: Vec::new(),
            });

        let bundle_dir_path = PathBuf::from(&container.bundle_path);
        let bundle_config = bundle_dir_path.join("config.json");
        if let Ok(content) = fs::read_to_string(&bundle_config) {
            if let Ok(spec) = serde_json::from_str::<crate::oci::runtime::Spec>(&content) {
                let exec = base_config
                    .config
                    .get_or_insert_with(crate::oci::image::ExecutionConfig::default);
                let run_args = spec.process.args;
                let exec = base_config
                    .config
                    .get_or_insert_with(crate::oci::image::ExecutionConfig::default);
                if !run_args.is_empty() {
                    if exec.entrypoint.as_ref().is_none_or(|e| e.is_empty()) {
                        exec.cmd = Some(run_args);
                    }
                }
                let masked: Vec<String> = spec
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get("boxr.masked_env"))
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                if !spec.process.env.is_empty() {
                    let filtered_env: Vec<String> = spec
                        .process
                        .env
                        .into_iter()
                        .filter(|e| {
                            if let Some((k, _)) = e.split_once('=') {
                                !masked.iter().any(|m| m == k)
                            } else {
                                true
                            }
                        })
                        .collect();
                    exec.env = Some(filtered_env);
                }
                let mut exp = exec.exposed_ports.take().unwrap_or_default();
                for pm in &container.ports {
                    let proto = if pm.protocol.is_empty() {
                        "tcp"
                    } else {
                        pm.protocol.as_str()
                    };
                    exp.insert(
                        format!("{}/{}", pm.container_port, proto),
                        serde_json::json!({}),
                    );
                }
                for ep in &container.exposed_ports {
                    let key = if ep.contains('/') {
                        ep.clone()
                    } else {
                        format!("{}/tcp", ep)
                    };
                    exp.insert(key, serde_json::json!({}));
                }
                if !exp.is_empty() {
                    exec.exposed_ports = Some(exp);
                }
                if !spec.process.cwd.is_empty() {
                    exec.working_dir = Some(spec.process.cwd);
                }
            }
        }
        if let Ok(raw_labels) = fs::read_to_string(bundle_dir_path.join("labels.json")) {
            if let Ok(lbls) = serde_json::from_str::<Vec<String>>(&raw_labels) {
                let exec = base_config
                    .config
                    .get_or_insert_with(crate::oci::image::ExecutionConfig::default);
                let mut labels = exec.labels.take().unwrap_or_default();
                for l in lbls {
                    if let Some((k, v)) = l.split_once('=') {
                        labels.insert(k.to_string(), v.to_string());
                    }
                }
                exec.labels = Some(labels);
            }
        }

        let bundle_labels_path = PathBuf::from(&container.bundle_path).join("labels.json");
        if let Ok(content) = fs::read_to_string(&bundle_labels_path) {
            if let Ok(ctr_labels) = serde_json::from_str::<Vec<String>>(&content) {
                let exec = base_config
                    .config
                    .get_or_insert_with(crate::oci::image::ExecutionConfig::default);
                let mut labels = exec.labels.take().unwrap_or_default();
                for l in ctr_labels {
                    if let Some((k, v)) = l.split_once('=') {
                        labels.insert(k.trim().to_string(), v.trim().to_string());
                    } else {
                        labels.insert(l.trim().to_string(), String::new());
                    }
                }
                exec.labels = Some(labels);
            }
        }

        for raw_ch in changes {
            let ch = raw_ch.trim();
            let (key, val) = if let Some(idx_eq) = ch.find('=') {
                let idx_sp = ch.find(' ').unwrap_or(usize::MAX);
                if idx_eq < idx_sp {
                    (ch[..idx_eq].trim(), ch[idx_eq + 1..].trim())
                } else {
                    (ch[..idx_sp].trim(), ch[idx_sp + 1..].trim())
                }
            } else if let Some((k, v)) = ch.split_once(' ') {
                (k.trim(), v.trim())
            } else {
                (ch, "")
            };
            let exec = base_config
                .config
                .get_or_insert_with(crate::oci::image::ExecutionConfig::default);
            if key.eq_ignore_ascii_case("CMD") {
                if val.starts_with('[') && val.ends_with(']') {
                    if let Ok(arr) = serde_json::from_str::<Vec<String>>(val) {
                        exec.cmd = Some(arr);
                        exec.entrypoint = None;
                        continue;
                    }
                }
                exec.cmd = Some(vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    val.to_string(),
                ]);
                exec.entrypoint = None;
            } else if key.eq_ignore_ascii_case("ENTRYPOINT") {
                if val.starts_with('[') && val.ends_with(']') {
                    if let Ok(arr) = serde_json::from_str::<Vec<String>>(val) {
                        exec.entrypoint = Some(arr);
                        continue;
                    }
                }
                exec.entrypoint = Some(vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    val.to_string(),
                ]);
            } else if key.eq_ignore_ascii_case("LABEL") {
                let mut labels = exec.labels.take().unwrap_or_default();
                for token in val.split_whitespace() {
                    if let Some((lk, lv)) = token.split_once('=') {
                        labels.insert(
                            lk.trim_matches('"').trim_matches('\'').to_string(),
                            lv.trim_matches('"').trim_matches('\'').to_string(),
                        );
                    }
                }
                if labels.is_empty() {
                    if let Some((lk, lv)) = val.split_once(' ') {
                        labels.insert(
                            lk.trim_matches('"').trim_matches('\'').to_string(),
                            lv.trim().trim_matches('"').trim_matches('\'').to_string(),
                        );
                    } else if !val.is_empty() {
                        labels.insert(val.to_string(), String::new());
                    }
                }
                exec.labels = Some(labels);
            } else if key.eq_ignore_ascii_case("ENV") {
                let mut envs = exec.env.take().unwrap_or_default();
                if let Some((ek, ev)) = val.split_once('=').or_else(|| val.split_once(' ')) {
                    let ek = ek.trim();
                    if ek.is_empty() || !ek.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                        return Err(anyhow!(
                            "applying changes: invalid ENV change {:?}: environment variable name must not be empty",
                            val
                        ));
                    }
                    let ev = ev.trim().trim_matches('"');
                    envs.retain(|e| !e.starts_with(&format!("{ek}=")));
                    envs.push(format!("{ek}={ev}"));
                }
                exec.env = Some(envs);
            } else if key.eq_ignore_ascii_case("EXPOSE") {
                let mut exp = exec.exposed_ports.take().unwrap_or_default();
                for p in val.split_whitespace() {
                    let (num, proto) = match p.split_once('/') {
                        Some((n, pr)) => (n, pr.to_ascii_lowercase()),
                        None => (p, "tcp".to_string()),
                    };
                    let range_ok = num.split_once('-').is_some_and(|(a, b)| {
                        matches!((a.parse::<u16>(), b.parse::<u16>()), (Ok(a), Ok(b)) if a >= 1 && a <= b)
                    });
                    if !(num.parse::<u16>().is_ok_and(|n| n >= 1) || range_ok)
                        || !matches!(proto.as_str(), "tcp" | "udp" | "sctp")
                    {
                        return Err(anyhow!(
                            "applying changes: invalid EXPOSE change {:?}: {:?} is not a valid port",
                            val,
                            p
                        ));
                    }
                    let k = if p.contains('/') {
                        p.to_string()
                    } else {
                        format!("{p}/tcp")
                    };
                    exp.insert(k, serde_json::json!({}));
                }
                exec.exposed_ports = Some(exp);
            } else if key.eq_ignore_ascii_case("USER") {
                exec.user = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("WORKDIR") {
                exec.working_dir = Some(val.to_string());
            } else if key.eq_ignore_ascii_case("VOLUME") {
                let mut vols = exec.volumes.take().unwrap_or_default();
                for v in val
                    .trim_matches(|c| c == '[' || c == ']')
                    .split(|c: char| c == ',' || c.is_whitespace())
                {
                    let v = v.trim().trim_matches('"');
                    if !v.is_empty() {
                        vols.insert(v.to_string(), serde_json::json!({}));
                    }
                }
                exec.volumes = Some(vols);
            } else if key.eq_ignore_ascii_case("STOPSIGNAL") {
                if !crate::builder::parser::valid_signal_name(val) {
                    return Err(anyhow!(
                        "applying changes: invalid STOPSIGNAL change {:?}: not a known signal",
                        val
                    ));
                }
                let sig = if val == "51" {
                    "SIGRTMAX-13".to_string()
                } else {
                    val.to_string()
                };
                exec.stop_signal = Some(sig);
            } else if key.eq_ignore_ascii_case("ONBUILD") {
            } else {
                let norm = format!("{} {}", key, val);
                return Err(anyhow!(
                    "applying changes: processing change {:?}: did not understand change instruction {:?}",
                    norm.trim(),
                    norm.trim()
                ));
            }
        }

        if let Some(auth) = author {
            if let Some(cfg) = &mut base_config.config {
                let mut labels = cfg.labels.take().unwrap_or_default();
                labels.insert("author".to_string(), auth.to_string());
                cfg.labels = Some(labels);
            }
        }
        if let Some(msg) = message {
            if let Some(cfg) = &mut base_config.config {
                let mut labels = cfg.labels.take().unwrap_or_default();
                labels.insert("commit_message".to_string(), msg.to_string());
                cfg.labels = Some(labels);
            }
        }

        let base_max = self
            .list()
            .iter()
            .map(|i| i.size_bytes.max(0) as u64)
            .max()
            .unwrap_or(0);
        let total_size = crate::system::dir_size(&dest_rootfs).max(base_max);

        let record = ImageRecord {
            id: random_id[..12].to_string(),
            reference: repo,
            tag,
            registry: reg,
            manifest_digest: image_id.clone(),
            config_digest: image_id.clone(),
            size_bytes: if total_size > 0 {
                total_size as i64
            } else {
                1024 * 1024
            },
            created_at: Utc::now(),
            rootfs_path: dest_rootfs.to_string_lossy().to_string(),
            config: base_config,
        };

        let parent_img_id = self.find(&container.image).map(|b| b.id);
        self.add(record.clone())?;
        if let Some(pid) = parent_img_id {
            self.set_parent(&record.id, &pid);
        }
        Ok(record)
    }
}

fn record_untagged_image_history(index_file: &Path, removed: &ImageRecord) {
    if removed.reference == "<none>" || removed.tag == "<none>" || removed.tag.contains("@sha256:")
    {
        return;
    }
    let Some(home) = index_file.parent() else {
        return;
    };
    let hist_file = home.join("image_history.json");
    let mut map: std::collections::HashMap<String, Vec<String>> = fs::read_to_string(&hist_file)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let tag_name = format!("{}:{}", removed.display_reference(), removed.tag);
    let list = map.entry(removed.id.clone()).or_default();
    list.retain(|x| x != &tag_name);
    list.insert(0, tag_name);
    if let Ok(json) = serde_json::to_string_pretty(&map) {
        let _ = fs::write(&hist_file, json);
    }
}

pub fn load_untagged_image_history(home: &Path) -> std::collections::HashMap<String, Vec<String>> {
    let hist_file = home.join("image_history.json");
    fs::read_to_string(&hist_file)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn additional_image_store_roots_from_env() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let globals = crate::cli::podman_globals::podman_global_options();
    for opt in &globals.storage_opts {
        if let Some((k, v)) = opt.split_once('=') {
            if k.ends_with(".imagestore") {
                let p = PathBuf::from(v.trim());
                if p.exists() && !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    let Ok(conf_path) = std::env::var("CONTAINERS_STORAGE_CONF") else {
        return out;
    };
    let Ok(content) = fs::read_to_string(&conf_path) else {
        return out;
    };
    let mut in_list = false;
    let mut buf = String::new();
    for line in content.lines() {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if !in_list {
            if let Some(rest) = trimmed.strip_prefix("additionalimagestores") {
                let rest = rest.trim_start().strip_prefix('=').unwrap_or(rest).trim();
                buf.push_str(rest);
                if buf.contains(']') {
                    break;
                }
                in_list = true;
            }
        } else {
            buf.push(' ');
            buf.push_str(trimmed);
            if buf.contains(']') {
                break;
            }
        }
    }
    if let Some(start) = buf.find('[') {
        let end = buf.rfind(']').unwrap_or(buf.len());
        let inner = &buf[start + 1..end];
        for item in inner.split(',') {
            let clean = item.trim().trim_matches('"').trim_matches('\'').trim();
            if !clean.is_empty() {
                out.push(PathBuf::from(clean));
            }
        }
    }
    out
}

impl super::traits::ImageReader for ImageStore {
    fn find(&self, reference: &str) -> Option<ImageRecord> {
        self.find(reference)
    }

    fn find_with_platform(&self, reference: &str, platform: Option<&str>) -> Option<ImageRecord> {
        self.find_with_platform(reference, platform)
    }

    fn list(&self) -> Vec<ImageRecord> {
        self.list()
    }
}

impl super::traits::ImageWriter for ImageStore {
    fn add(&self, record: ImageRecord) -> Result<()> {
        self.add(record)
    }

    fn remove(&self, reference: &str) -> Result<()> {
        self.remove(reference).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oci::image::{ExecutionConfig, ImageConfig};
    use tempfile::tempdir;

    #[test]
    fn test_image_store_lifecycle() {
        let temp = tempdir().unwrap();
        let store = ImageStore {
            index_file: temp.path().join("images.json"),
        };

        let img_dir = temp.path().join("img_1234");
        let rootfs = img_dir.join("rootfs");
        fs::create_dir_all(&rootfs).unwrap();
        fs::write(rootfs.join("layer.txt"), b"test").unwrap();

        let rec = ImageRecord {
            id: "1234567890ab".to_string(),
            reference: "library/test".to_string(),
            tag: "latest".to_string(),
            registry: ImageReference::DEFAULT_REGISTRY.to_string(),
            manifest_digest: "sha256:1234".to_string(),
            config_digest: "sha256:5678".to_string(),
            size_bytes: 1024,
            created_at: Utc::now(),
            rootfs_path: rootfs.to_string_lossy().to_string(),
            config: ImageConfig {
                architecture: match std::env::consts::ARCH {
                    "x86_64" => "amd64".to_string(),
                    "aarch64" => "arm64".to_string(),
                    other => other.to_string(),
                },
                os: "linux".to_string(),
                config: Some(ExecutionConfig::default()),
                rootfs: None,
                history: Vec::new(),
            },
        };

        store.add(rec).unwrap();
        assert_eq!(store.list().len(), 1);

        assert!(store.find("test").is_some());
        assert!(store.find("library/test:latest").is_some());
        assert!(store.find("123456").is_some());

        store.remove("test").unwrap();
        assert_eq!(store.list().len(), 0);
        assert!(!rootfs.exists(), "Image rootfs must be deleted on remove");
    }

    fn test_record(reference: &str, tag: &str, registry: &str) -> ImageRecord {
        ImageRecord {
            id: "1234567890ab".to_string(),
            reference: reference.to_string(),
            tag: tag.to_string(),
            registry: registry.to_string(),
            manifest_digest: "sha256:abcdef123456".to_string(),
            config_digest: "sha256:fedcba654321".to_string(),
            size_bytes: 1024,
            created_at: Utc::now(),
            rootfs_path: "/nonexistent".to_string(),
            config: ImageConfig {
                architecture: match std::env::consts::ARCH {
                    "x86_64" => "amd64".to_string(),
                    "aarch64" => "arm64".to_string(),
                    other => other.to_string(),
                },
                os: "linux".to_string(),
                config: Some(ExecutionConfig::default()),
                rootfs: None,
                history: Vec::new(),
            },
        }
    }

    // Issue #398: fully-qualified docker.io spellings must resolve to the
    // same cached image as the short spelling.
    #[test]
    fn test_issue_398_qualified_refs_hit_cache() {
        let temp = tempdir().unwrap();
        let store = ImageStore {
            index_file: temp.path().join("images.json"),
        };
        store
            .add(test_record(
                "library/alpine",
                "latest",
                ImageReference::DEFAULT_REGISTRY,
            ))
            .unwrap();

        for query in [
            "alpine",
            "alpine:latest",
            "library/alpine",
            "library/alpine:latest",
            "docker.io/library/alpine",
            "docker.io/library/alpine:latest",
            "docker.io/alpine:latest",
            "index.docker.io/library/alpine:latest",
            "registry-1.docker.io/library/alpine:latest",
        ] {
            assert!(
                store.find(query).is_some(),
                "query '{}' should hit the cached image",
                query
            );
        }

        // A different tag must not match.
        assert!(store.find("alpine:3.19").is_none());
        // A different repository must not match.
        assert!(store.find("docker.io/library/busybox:latest").is_none());
        // Digest query matches by manifest digest.
        assert!(store.find("alpine@sha256:abcdef123456").is_some());
        assert!(store.find("sha256:abcdef123456").is_some());

        // Removal works with a qualified spelling too.
        store.remove("docker.io/library/alpine:latest").unwrap();
        assert_eq!(store.list().len(), 0);
    }

    // Equivalent spellings of a non-Docker-Hub image must hit the cache,
    // and must not collide with a Docker Hub image of the same repo path.
    #[test]
    fn test_issue_398_custom_registry_refs() {
        let temp = tempdir().unwrap();
        let store = ImageStore {
            index_file: temp.path().join("images.json"),
        };
        store.add(test_record("org/repo", "v1", "ghcr.io")).unwrap();

        assert!(store.find("ghcr.io/org/repo:v1").is_some());
        assert!(store.find("ghcr.io/org/repo").is_none()); // default tag is latest
        assert!(store.find("org/repo:v1").is_none()); // unqualified means Docker Hub
        assert!(store.find("quay.io/org/repo:v1").is_none()); // wrong registry

        // Registry with a port.
        let temp2 = tempdir().unwrap();
        let store2 = ImageStore {
            index_file: temp2.path().join("images.json"),
        };
        store2
            .add(test_record("myrepo", "latest", "localhost:5000"))
            .unwrap();
        assert!(store2.find("localhost:5000/myrepo:v2").is_none());
        assert!(store2.find("localhost:5000/myrepo:latest").is_some());
        assert!(store2.find("localhost:5000/myrepo").is_some());
    }

    // Records written before the `registry` field existed must still load,
    // defaulting to Docker Hub.
    #[test]
    fn test_issue_398_registry_field_backward_compatible() {
        let json = r#"{"images": [{"id": "abc123def456", "reference": "library/alpine",
            "tag": "latest", "manifest_digest": "sha256:aaa",
            "config_digest": "sha256:bbb", "size_bytes": 1,
            "created_at": "2026-01-01T00:00:00Z", "rootfs_path": "/x",
            "config": {"architecture": "amd64", "os": "linux"}}]}"#;
        let data: ImageStoreData = serde_json::from_str(json).unwrap();
        assert_eq!(data.images.len(), 1);
        assert_eq!(data.images[0].registry, ImageReference::DEFAULT_REGISTRY);
    }

    // Records stored with an un-normalized reference (e.g. "test101" instead
    // of "library/test101", as older code paths wrote) must still match
    // normalized queries for lookup and removal.
    #[test]
    fn test_issue_398_legacy_unnormalized_record_matches() {
        let temp = tempdir().unwrap();
        let store = ImageStore {
            index_file: temp.path().join("images.json"),
        };
        store
            .add(test_record(
                "test101",
                "latest",
                ImageReference::DEFAULT_REGISTRY,
            ))
            .unwrap();

        for query in [
            "test101",
            "test101:latest",
            "library/test101:latest",
            "docker.io/test101:latest",
            "docker.io/library/test101:latest",
        ] {
            assert!(
                store.find(query).is_some(),
                "query '{}' should match the legacy record",
                query
            );
        }
        assert!(store.find("test101:other").is_none());
        assert!(store.find("other:latest").is_none());

        store.remove("docker.io/library/test101:latest").unwrap();
        assert_eq!(store.list().len(), 0);
    }

    #[test]
    fn test_refs_equivalent() {
        assert!(refs_equivalent("alpine", "docker.io/library/alpine:latest"));
        assert!(refs_equivalent(
            "docker.io/library/alpine:3.19",
            "registry-1.docker.io/library/alpine:3.19"
        ));
        assert!(!refs_equivalent("alpine:3.19", "alpine:latest"));
        assert!(!refs_equivalent("ghcr.io/org/repo:v1", "org/repo:v1"));
        assert!(refs_equivalent(
            "alpine@sha256:aaa",
            "docker.io/library/alpine@sha256:aaa"
        ));
        // A digest on only one side is never equivalent to a tag.
        assert!(!refs_equivalent("alpine@sha256:aaa", "alpine:latest"));
        assert!(!refs_equivalent("alpine:latest", "alpine@sha256:aaa"));
    }

    fn record_with_id(id: &str, reference: &str, tag: &str, registry: &str) -> ImageRecord {
        let mut rec = test_record(reference, tag, registry);
        rec.id = id.to_string();
        rec.manifest_digest = format!("sha256:{}", id);
        rec.config_digest = format!("sha256:{}", id);
        rec
    }

    #[test]
    fn dedupe_image_rows_collapses_duplicate_untagged() {
        // The exact duplicate pair from the bug report: same untagged
        // image stored with an empty registry and with localhost.
        let rows = vec![
            (
                record_with_id("ffcbbb737dd0", "<none>", "<none>", ""),
                false,
            ),
            (
                record_with_id("ffcbbb737dd0", "<none>", "<none>", "localhost"),
                false,
            ),
            (
                record_with_id("c77a0489e30e", "cachetest", "latest", "localhost"),
                false,
            ),
            (
                record_with_id("c77a0489e30e", "cachetest", "v2", "localhost"),
                false,
            ),
        ];
        let deduped = dedupe_image_rows(rows);
        assert_eq!(deduped.len(), 3);
        assert_eq!(
            deduped
                .iter()
                .filter(|(img, _)| img.reference == "<none>")
                .count(),
            1
        );
        // Two tags of one image both list.
        assert_eq!(
            deduped
                .iter()
                .filter(|(img, _)| img.reference == "cachetest")
                .count(),
            2
        );
    }

    #[test]
    fn dedupe_image_rows_keeps_readonly_store_rows() {
        let rows = vec![
            (
                record_with_id("ffcbbb737dd0", "<none>", "<none>", ""),
                false,
            ),
            (record_with_id("ffcbbb737dd0", "<none>", "<none>", ""), true),
            (
                record_with_id("aaaaaaaaaaaa", "<none>", "<none>", ""),
                false,
            ),
        ];
        assert_eq!(dedupe_image_rows(rows).len(), 3);
    }

    #[test]
    fn displaced_tag_does_not_duplicate_existing_untagged() {
        // Build v1 as cachetest:latest, store it untagged as the builder
        // does, then rebuild latest with a new image. The displaced v1
        // must appear once as untagged, not twice.
        let temp = tempdir().unwrap();
        let store = ImageStore {
            index_file: temp.path().join("images.json"),
        };
        store
            .add(record_with_id(
                "ffcbbb737dd0",
                "cachetest",
                "latest",
                "localhost",
            ))
            .unwrap();
        store
            .add(record_with_id("ffcbbb737dd0", "<none>", "<none>", ""))
            .unwrap();
        store
            .add(record_with_id(
                "c77a0489e30e",
                "cachetest",
                "latest",
                "localhost",
            ))
            .unwrap();

        let images = store.list();
        let untagged: Vec<_> = images
            .iter()
            .filter(|img| img.reference == "<none>" && img.id == "ffcbbb737dd0")
            .collect();
        assert_eq!(untagged.len(), 1, "images: {:?}", images);
        assert_eq!(images.len(), 2);
    }

    #[test]
    fn displaced_tag_becomes_untagged_when_no_untagged_record() {
        let temp = tempdir().unwrap();
        let store = ImageStore {
            index_file: temp.path().join("images.json"),
        };
        store
            .add(record_with_id(
                "ffcbbb737dd0",
                "cachetest",
                "latest",
                "localhost",
            ))
            .unwrap();
        store
            .add(record_with_id(
                "c77a0489e30e",
                "cachetest",
                "latest",
                "localhost",
            ))
            .unwrap();
        let images = store.list();
        assert_eq!(images.len(), 2);
        assert_eq!(
            images
                .iter()
                .filter(|img| img.reference == "<none>" && img.id == "ffcbbb737dd0")
                .count(),
            1
        );
    }
}
