pub mod args;
pub mod config;
mod interpolate;
pub mod provider;

#[cfg(test)]
mod tests;

pub use config::*;

use crate::builder::{BuildOptions, ImageBuilder};
use crate::network::NetworkStore;
use crate::storage::{ContainerRecord, ContainerStore};
use crate::volume::VolumeStore;
use anyhow::{Context, Result, anyhow};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Hash the parts of a service's effective run configuration that should
/// force a recreate when they change between `compose up` runs. Peer
/// add-host entries are excluded because they change as other services
/// start and stop without the service definition itself changing.
pub fn service_config_hash(args: &crate::cli::RunArgs) -> String {
    let mut labels: Vec<&String> = args
        .labels
        .iter()
        .filter(|l| !l.starts_with("boxr.compose.config-hash="))
        .collect();
    labels.sort();
    let material = serde_json::json!({
        "image": args.image,
        "command": args.command,
        "entrypoint": args.entrypoint,
        "env": args.env,
        "ports": args.ports,
        "expose": args.expose,
        "volumes": args.volumes,
        "labels": labels,
        "network": args.network,
        "network_alias": args.network_alias,
        "hostname": args.hostname,
        "domainname": args.domainname,
        "tmpfs": args.tmpfs,
        "ulimits": args.ulimits,
        "sysctl": args.sysctl,
        "pid": args.pid,
        "user": args.user,
        "workdir": args.workdir,
        "restart": args.restart,
        "read_only": args.read_only,
        "privileged": args.privileged,
        "cap_add": args.cap_add,
        "cap_drop": args.cap_drop,
        "dns": args.dns,
        "dns_search": args.dns_search,
        "dns_option": args.dns_option,
        "security_opt": args.security_opt,
        "devices": args.devices,
        "tty": args.tty,
        "interactive": args.interactive,
        "stop_signal": args.stop_signal,
        "stop_timeout": args.stop_timeout,
        "init": args.init,
        "memory": args.memory,
        "cpus": args.cpus,
        "shm_size": args.shm_size,
        "log_driver": args.log_driver,
        "log_opt": args.log_opt,
        "health_cmd": args.health_cmd,
        "ip": args.ip,
        "ip6": args.ip6,
        "mac_address": args.mac_address,
        "compose_files": args.compose_files.iter().map(|f| {
            serde_json::json!({
                "target": f.target,
                "content": f.content,
                "uid": f.uid,
                "gid": f.gid,
                "mode": f.mode,
            })
        }).collect::<Vec<_>>(),
    });
    let text = material.to_string();
    // FNV-1a; this only needs to detect changes, not resist attacks.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", hash)
}

/// How `compose up` treats an existing container for a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecreatePolicy {
    /// Recreate only when the config or command changed, or it is not running.
    #[default]
    Auto,
    /// `--force-recreate`: always recreate, even when nothing changed.
    Force,
    /// `--no-recreate`: keep a running container even when its config changed.
    Never,
}

/// Decide whether an existing container must be recreated by `compose up`.
pub fn should_recreate(
    policy: RecreatePolicy,
    same_cmd: bool,
    same_config: bool,
    running: bool,
) -> bool {
    match policy {
        RecreatePolicy::Force => true,
        RecreatePolicy::Never => !running,
        RecreatePolicy::Auto => !(same_cmd && same_config && running),
    }
}

/// Read the compose config hash recorded on an existing container, if any.
/// Labels are persisted in the bundle as a JSON list of `key=value` strings.
pub fn existing_config_hash(bundle_path: &str) -> Option<String> {
    let raw = fs::read_to_string(Path::new(bundle_path).join("labels.json")).ok()?;
    let labels: Vec<String> = serde_json::from_str(&raw).ok()?;
    labels.iter().find_map(|label| {
        label
            .strip_prefix("boxr.compose.config-hash=")
            .map(str::to_string)
    })
}

/// Standard Compose file names, in the order Docker Compose prefers them.
pub const COMPOSE_FILE_NAMES: [&str; 4] = [
    "compose.yaml",
    "compose.yml",
    "docker-compose.yaml",
    "docker-compose.yml",
];

/// Find the standard Compose files in `dir`, honouring `COMPOSE_FILE`,
/// which may list several files separated by `COMPOSE_PATH_SEPARATOR`
/// (":" by default). They are returned in order for merging.
pub fn discover_compose_files_in(dir: &Path) -> Result<Vec<PathBuf>> {
    if let Ok(env_file) = std::env::var("COMPOSE_FILE") {
        let env_file = env_file.trim();
        if !env_file.is_empty() {
            let sep = std::env::var("COMPOSE_PATH_SEPARATOR").unwrap_or_else(|_| ":".to_string());
            let files: Vec<PathBuf> = env_file
                .split(&sep)
                .map(|entry| entry.trim())
                .filter(|entry| !entry.is_empty())
                .map(|entry| {
                    let p = PathBuf::from(entry);
                    if p.is_absolute() { p } else { dir.join(p) }
                })
                .collect();
            if !files.is_empty() {
                return Ok(files);
            }
        }
    }
    for name in COMPOSE_FILE_NAMES {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Ok(vec![candidate]);
        }
    }
    Err(anyhow!(
        "no compose file found in {}: looked for {}",
        dir.display(),
        COMPOSE_FILE_NAMES.join(", ")
    ))
}

/// Find the first standard Compose file in `dir`, honouring `COMPOSE_FILE`.
pub fn discover_compose_file_in(dir: &Path) -> Result<PathBuf> {
    Ok(discover_compose_files_in(dir)?.into_iter().next().unwrap())
}

/// Find the standard Compose files in the current directory.
pub fn discover_compose_files() -> Result<Vec<PathBuf>> {
    let dir = std::env::current_dir()
        .with_context(|| "Failed to determine current directory for compose file")?;
    discover_compose_files_in(&dir)
}

/// Find the first standard Compose file in the current directory.
pub fn discover_compose_file() -> Result<PathBuf> {
    let dir = std::env::current_dir()
        .with_context(|| "Failed to determine current directory for compose file")?;
    discover_compose_file_in(&dir)
}

/// Merge an override Compose document into a base document, following the
/// Compose merge rules that matter in practice: mappings merge key by key,
/// scalars and command/entrypoint lists are replaced by the later file,
/// multi-value lists combine, and environment/labels/ports/volumes/
/// secrets/configs merge by their identifying key with the later file
/// winning for the same key.
/// Load one Compose document, resolving top-level `include:` entries
/// (issue #562). Included files merge under the including file, so the
/// including file wins on conflicts, matching Docker Compose. Include
/// paths are relative to the including file (or `project_directory`).

/// Reject unknown top-level and service keys so a typo such as
/// `enviroment:` errors instead of silently changing behavior
/// (cycle 23). Extension fields (`x-*`) stay allowed, as in the
/// Compose specification.
fn validate_compose_keys(doc: &serde_yaml::Value) -> Result<()> {
    const TOP_LEVEL: &[&str] = &[
        "name", "version", "services", "volumes", "networks", "secrets", "configs", "include",
    ];
    const SERVICE: &[&str] = &[
        "annotations",
        "attach",
        "blkio_config",
        "build",
        "cap_add",
        "cap_drop",
        "cgroup",
        "cgroup_parent",
        "command",
        "configs",
        "container_name",
        "cpu_count",
        "cpu_percent",
        "cpu_period",
        "cpu_quota",
        "cpu_rt_period",
        "cpu_rt_runtime",
        "cpu_shares",
        "cpus",
        "cpuset",
        "credential_spec",
        "depends_on",
        "deploy",
        "develop",
        "device_cgroup_rules",
        "devices",
        "dns",
        "dns_opt",
        "dns_search",
        "domainname",
        "entrypoint",
        "env_file",
        "environment",
        "expose",
        "extends",
        "external_links",
        "extra_hosts",
        "gpu",
        "gpus",
        "group_add",
        "healthcheck",
        "hostname",
        "image",
        "init",
        "ipc",
        "isolation",
        "labels",
        "links",
        "logging",
        "mac_address",
        "mem_limit",
        "mem_reservation",
        "mem_swappiness",
        "memswap_limit",
        "network_mode",
        "networks",
        "oom_kill_disable",
        "oom_score_adj",
        "pid",
        "pids_limit",
        "platform",
        "ports",
        "post_start",
        "pre_stop",
        "privileged",
        "profiles",
        "pull_policy",
        "read_only",
        "restart",
        "runtime",
        "scale",
        "secrets",
        "security_opt",
        "shm_size",
        "stdin_open",
        "stop_grace_period",
        "stop_signal",
        "storage_opt",
        "sysctls",
        "tmpfs",
        "tty",
        "ulimits",
        "user",
        "userns_mode",
        "uts",
        "volumes",
        "volumes_from",
        "working_dir",
    ];
    let Some(map) = doc.as_mapping() else {
        return Ok(());
    };
    for (key, value) in map {
        let Some(key) = key.as_str() else { continue };
        if key.starts_with("x-") {
            continue;
        }
        if !TOP_LEVEL.contains(&key) {
            return Err(anyhow!(
                "compose file has unknown top-level key {:?}: valid keys are name, version, services, volumes, networks, secrets, configs, include, and x- extensions",
                key
            ));
        }
        if key == "services" {
            if let Some(services) = value.as_mapping() {
                for (service_name, service) in services {
                    let Some(service_map) = service.as_mapping() else {
                        continue;
                    };
                    for service_key in service_map.keys() {
                        let Some(service_key) = service_key.as_str() else {
                            continue;
                        };
                        if service_key.starts_with("x-") {
                            continue;
                        }
                        if !SERVICE.contains(&service_key) {
                            return Err(anyhow!(
                                "service {:?} has unknown key {:?}",
                                service_name.as_str().unwrap_or_default(),
                                service_key
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn load_compose_doc_with_includes(
    path: &Path,
    env: &HashMap<String, String>,
    stack: &mut Vec<PathBuf>,
) -> Result<serde_yaml::Value> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if stack.contains(&canonical) {
        return Err(anyhow!("compose include cycle detected at {:?}", path));
    }
    let content = fs::read_to_string(path)
        .with_context(|| format!("Failed to read compose file at {:?}", path))?;
    let mut doc: serde_yaml::Value = serde_yaml::from_str(&content)
        .map_err(|e| anyhow!("Failed to parse YAML compose file: {}", e))?;
    // Resolve YAML anchors and merge keys (<<: *common), matching
    // docker compose, in the including and included files alike.
    doc.apply_merge()
        .map_err(|e| anyhow!("Failed to parse YAML compose file: {}", e))?;
    interpolate::interpolate_yaml(&mut doc, env)?;
    validate_compose_keys(&doc)?;

    let includes = match &mut doc {
        serde_yaml::Value::Mapping(map) => {
            map.remove(serde_yaml::Value::String("include".to_string()))
        }
        _ => None,
    };
    let Some(includes) = includes else {
        return Ok(doc);
    };
    let entries = match includes {
        serde_yaml::Value::Sequence(seq) => seq,
        other => vec![other],
    };
    let base_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let mut merged: Option<serde_yaml::Value> = None;
    stack.push(canonical);
    for entry in entries {
        let (paths, project_dir) = match &entry {
            serde_yaml::Value::String(s) => (vec![s.clone()], None),
            serde_yaml::Value::Mapping(map) => {
                let path_val = map
                    .get(serde_yaml::Value::String("path".to_string()))
                    .ok_or_else(|| anyhow!("compose include entry is missing 'path'"))?;
                let paths = match path_val {
                    serde_yaml::Value::String(s) => vec![s.clone()],
                    serde_yaml::Value::Sequence(seq) => seq
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect(),
                    _ => return Err(anyhow!("compose include 'path' must be a string or list")),
                };
                let project_dir = map
                    .get(serde_yaml::Value::String("project_directory".to_string()))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                (paths, project_dir)
            }
            _ => {
                return Err(anyhow!(
                    "compose include entries must be strings or mappings"
                ));
            }
        };
        for include_path in paths {
            let resolved = {
                let raw = Path::new(&include_path);
                if raw.is_absolute() {
                    raw.to_path_buf()
                } else if let Some(dir) = &project_dir {
                    let dir_path = Path::new(dir);
                    if dir_path.is_absolute() {
                        dir_path.join(raw)
                    } else {
                        base_dir.join(dir_path).join(raw)
                    }
                } else {
                    base_dir.join(raw)
                }
            };
            let included = load_compose_doc_with_includes(&resolved, env, stack)?;
            match &mut merged {
                None => merged = Some(included),
                Some(base) => merge_compose_yaml(base, included),
            }
        }
    }
    stack.pop();
    match merged {
        Some(mut base) => {
            merge_compose_yaml(&mut base, doc);
            Ok(base)
        }
        None => Ok(doc),
    }
}

pub fn merge_compose_yaml(base: &mut serde_yaml::Value, overlay: serde_yaml::Value) {
    merge_yaml_value(base, overlay, None);
}

fn merge_yaml_value(base: &mut serde_yaml::Value, overlay: serde_yaml::Value, key: Option<&str>) {
    use serde_yaml::Value;
    match (&mut *base, overlay) {
        (Value::Mapping(base_map), Value::Mapping(overlay_map)) => {
            for (k, v) in overlay_map {
                let key_name = k.as_str().map(|s| s.to_string());
                match base_map.get_mut(&k) {
                    Some(existing) => {
                        merge_yaml_value(existing, v, key_name.as_deref());
                    }
                    None => {
                        base_map.insert(k, v);
                    }
                }
            }
        }
        (Value::Sequence(base_seq), Value::Sequence(overlay_seq)) => {
            match key {
                // These replace rather than combine.
                Some("command") | Some("entrypoint") | Some("test") => {
                    *base_seq = overlay_seq;
                }
                Some("environment") | Some("labels") => {
                    merge_keyed_strings(base_seq, overlay_seq);
                }
                Some("ports") => merge_keyed_values(base_seq, overlay_seq, port_merge_key),
                Some("volumes") => merge_keyed_values(base_seq, overlay_seq, volume_merge_key),
                Some("secrets") | Some("configs") => {
                    merge_keyed_values(base_seq, overlay_seq, source_merge_key)
                }
                _ => {
                    for item in overlay_seq {
                        if !base_seq.contains(&item) {
                            base_seq.push(item);
                        }
                    }
                }
            }
        }
        (slot, overlay) => {
            *slot = overlay;
        }
    }
}

fn merge_keyed_strings(base: &mut Vec<serde_yaml::Value>, overlay: Vec<serde_yaml::Value>) {
    let key_of = |v: &serde_yaml::Value| -> Option<String> {
        v.as_str()
            .map(|s| s.split('=').next().unwrap_or(s).to_string())
    };
    for item in overlay {
        if let Some(k) = key_of(&item) {
            base.retain(|existing| key_of(existing).as_deref() != Some(k.as_str()));
        }
        base.push(item);
    }
}

fn merge_keyed_values(
    base: &mut Vec<serde_yaml::Value>,
    overlay: Vec<serde_yaml::Value>,
    key_fn: fn(&serde_yaml::Value) -> Option<String>,
) {
    for item in overlay {
        if let Some(k) = key_fn(&item) {
            base.retain(|existing| key_fn(existing).as_deref() != Some(k.as_str()));
        }
        base.push(item);
    }
}

fn port_merge_key(value: &serde_yaml::Value) -> Option<String> {
    use serde_yaml::Value;
    match value {
        Value::Mapping(map) => {
            let target = map
                .get(Value::String("target".to_string()))
                .and_then(yaml_scalar_string)?;
            let protocol = map
                .get(Value::String("protocol".to_string()))
                .and_then(yaml_scalar_string)
                .unwrap_or_else(|| "tcp".to_string());
            Some(format!("{}/{}", target, protocol))
        }
        Value::String(s) => {
            let (spec, protocol) = match s.rsplit_once('/') {
                Some((spec, proto)) if matches!(proto, "tcp" | "udp" | "sctp") => (spec, proto),
                _ => (s.as_str(), "tcp"),
            };
            let target = spec.rsplit(':').next().unwrap_or(spec);
            Some(format!("{}/{}", target, protocol))
        }
        Value::Number(n) => Some(format!("{}/tcp", n)),
        _ => None,
    }
}

fn volume_merge_key(value: &serde_yaml::Value) -> Option<String> {
    use serde_yaml::Value;
    match value {
        Value::Mapping(map) => map
            .get(Value::String("target".to_string()))
            .and_then(yaml_scalar_string),
        Value::String(s) => {
            let parts: Vec<&str> = s.split(':').collect();
            if parts.len() >= 2 {
                Some(parts[1].to_string())
            } else {
                Some(s.clone())
            }
        }
        _ => None,
    }
}

fn source_merge_key(value: &serde_yaml::Value) -> Option<String> {
    use serde_yaml::Value;
    match value {
        Value::Mapping(map) => map
            .get(Value::String("source".to_string()))
            .and_then(yaml_scalar_string),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// Parse `--scale service=count` arguments.
pub fn parse_scale_args(args: &[String]) -> Result<HashMap<String, u32>> {
    let mut out = HashMap::new();
    for arg in args {
        let (service, count) = arg
            .split_once('=')
            .ok_or_else(|| anyhow!("invalid --scale value '{}', expected service=count", arg))?;
        let count: u32 = count
            .trim()
            .parse()
            .map_err(|_| anyhow!("invalid --scale count in '{}'", arg))?;
        if service.trim().is_empty() {
            return Err(anyhow!("invalid --scale value '{}'", arg));
        }
        out.insert(service.trim().to_string(), count);
    }
    Ok(out)
}

/// How many containers a service should run: `--scale` wins over the
/// service `scale:` key, which wins over `deploy.replicas`.
pub fn service_replica_count(svc: &ServiceConfig, scale_override: Option<u32>) -> u32 {
    scale_override
        .or(svc.scale)
        .or_else(|| svc.deploy.as_ref().and_then(|d| d.replicas))
        .unwrap_or(1)
}

fn port_has_published_host_port(spec: &str) -> bool {
    let spec = spec.split('/').next().unwrap_or(spec);
    let rest = if let Some(stripped) = spec.strip_prefix('[') {
        match stripped.split_once("]:") {
            Some((_, rest)) => rest,
            None => return false,
        }
    } else {
        spec
    };
    let parts: Vec<&str> = rest.split(':').collect();
    parts.len() >= 2 && !parts[parts.len() - 2].is_empty()
}

/// Reject scaling combinations that cannot work instead of starting one
/// container and silently ignoring the requested count.
pub fn validate_service_scale(svc_name: &str, svc: &ServiceConfig, count: u32) -> Result<()> {
    if count <= 1 {
        return Ok(());
    }
    if svc.container_name.is_some() {
        return Err(anyhow!(
            "service '{}' sets container_name and cannot be scaled to {} replicas",
            svc_name,
            count
        ));
    }
    if svc.mac_address.is_some() {
        return Err(anyhow!(
            "service '{}' sets mac_address and cannot be scaled to {} replicas",
            svc_name,
            count
        ));
    }
    if let Some(ports) = &svc.ports {
        if ports.iter().any(|p| port_has_published_host_port(p)) {
            return Err(anyhow!(
                "service '{}' publishes a fixed host port and cannot be scaled to {} replicas",
                svc_name,
                count
            ));
        }
    }
    if let Some(nets) = &svc.networks {
        for net_name in nets.network_names() {
            if let Some(ep) = nets.endpoint_config(&net_name) {
                if ep.ipv4_address.is_some()
                    || ep.ipv6_address.is_some()
                    || ep.mac_address.is_some()
                {
                    return Err(anyhow!(
                        "service '{}' sets a fixed address on network '{}' and cannot be scaled to {} replicas",
                        svc_name,
                        net_name,
                        count
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Docker Compose project names are lowercase alphanumerics, dashes and
/// underscores, starting with a letter or digit.
pub fn normalize_project_name(raw: &str) -> String {
    let lowered = raw.trim().to_lowercase();
    let cleaned: String = lowered
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    cleaned
        .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
        .to_string()
}

/// Resolve `extends:` in a parsed Compose document in place.
///
/// Both forms are supported: `extends: base` for a service in the same
/// file and `extends: {file: other.yaml, service: base}` for another
/// file (resolved relative to `base_dir`). The base service definition
/// is merged under the extending service with the same merge rules used
/// for multiple Compose files, so environment and labels combine by key
/// while command and entrypoint replace. `profiles` is not inherited:
/// a profiled base service used only as a template must not hide the
/// extending service from a plain `compose up`.
pub fn resolve_compose_extends(
    doc: &mut serde_yaml::Value,
    base_dir: &Path,
    env: &HashMap<String, String>,
) -> Result<()> {
    let mut visiting: Vec<String> = Vec::new();
    resolve_extends_in_doc(doc, base_dir, env, &mut visiting)
}

fn resolve_extends_in_doc(
    doc: &mut serde_yaml::Value,
    base_dir: &Path,
    env: &HashMap<String, String>,
    visiting: &mut Vec<String>,
) -> Result<()> {
    use serde_yaml::Value;
    let service_names: Vec<String> = match doc.get("services") {
        Some(Value::Mapping(services)) => services
            .keys()
            .filter_map(|k| k.as_str().map(str::to_string))
            .collect(),
        _ => return Ok(()),
    };
    for name in service_names {
        resolve_service_extends(doc, &name, base_dir, env, visiting)?;
    }
    Ok(())
}

fn resolve_service_extends(
    doc: &mut serde_yaml::Value,
    service: &str,
    base_dir: &Path,
    env: &HashMap<String, String>,
    visiting: &mut Vec<String>,
) -> Result<()> {
    use serde_yaml::Value;
    let extends = match doc
        .get("services")
        .and_then(|services| services.get(service))
        .and_then(|svc| svc.get("extends"))
    {
        Some(value) => value.clone(),
        None => return Ok(()),
    };
    let (base_service, base_file) = match &extends {
        Value::String(name) => (name.clone(), None),
        Value::Mapping(map) => {
            let name = map
                .get(Value::String("service".to_string()))
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    anyhow!("service '{}' extends is missing the service name", service)
                })?
                .to_string();
            let file = map
                .get(Value::String("file".to_string()))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            (name, file)
        }
        _ => {
            return Err(anyhow!(
                "service '{}' has an invalid extends value",
                service
            ));
        }
    };

    let visit_key = format!(
        "{}:{}",
        base_file.as_deref().unwrap_or("<same file>"),
        base_service
    );
    if visiting.contains(&visit_key) {
        return Err(anyhow!(
            "cyclic extends detected involving service '{}'",
            base_service
        ));
    }

    // Load the base service definition, resolving its own extends first.
    let mut base_def = if let Some(file) = &base_file {
        let path = if Path::new(file).is_absolute() {
            PathBuf::from(file)
        } else {
            base_dir.join(file)
        };
        let content = fs::read_to_string(&path).with_context(|| {
            format!(
                "service '{}' extends file {:?} could not be read",
                service, path
            )
        })?;
        let mut other: Value = serde_yaml::from_str(&content)
            .map_err(|e| anyhow!("Failed to parse YAML compose file {:?}: {}", path, e))?;
        other
            .apply_merge()
            .map_err(|e| anyhow!("Failed to parse YAML compose file: {}", e))?;
        interpolate::interpolate_yaml(&mut other, env)?;
        let other_dir = path
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        visiting.push(visit_key.clone());
        let resolved =
            resolve_service_extends(&mut other, &base_service, &other_dir, env, visiting);
        visiting.pop();
        resolved?;
        other
            .get("services")
            .and_then(|services| services.get(base_service.as_str()))
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "service '{}' extends undefined service '{}' in {:?}",
                    service,
                    base_service,
                    path
                )
            })?
    } else {
        if base_service == service {
            return Err(anyhow!("service '{}' extends itself", service));
        }
        visiting.push(visit_key.clone());
        let resolved = resolve_service_extends(doc, &base_service, base_dir, env, visiting);
        visiting.pop();
        resolved?;
        doc.get("services")
            .and_then(|services| services.get(base_service.as_str()))
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "service '{}' extends undefined service '{}'",
                    service,
                    base_service
                )
            })?
    };

    if let Value::Mapping(base_map) = &mut base_def {
        base_map.remove(Value::String("profiles".to_string()));
        base_map.remove(Value::String("extends".to_string()));
    }

    let services = doc
        .get_mut("services")
        .and_then(|services| services.as_mapping_mut())
        .ok_or_else(|| anyhow!("compose file has no services mapping"))?;
    let overlay = services
        .get_mut(Value::String(service.to_string()))
        .ok_or_else(|| anyhow!("service '{}' disappeared during extends", service))?;
    if let Value::Mapping(overlay_map) = overlay {
        overlay_map.remove(Value::String("extends".to_string()));
    }
    let overlay = overlay.clone();
    merge_yaml_value(&mut base_def, overlay, None);
    services.insert(Value::String(service.to_string()), base_def);
    Ok(())
}

pub struct ComposeProject {
    pub name: String,
    pub compose_file_path: PathBuf,
    pub compose: ComposeFile,
}

impl ComposeProject {
    pub fn from_str(content: &str, project_name: &str) -> Result<Self> {
        // Resolve YAML anchors and merge keys (<<: *common) before
        // deserializing, matching docker compose, then resolve extends.
        let mut doc: serde_yaml::Value = serde_yaml::from_str(content)
            .map_err(|e| anyhow!("Failed to parse YAML compose file: {}", e))?;
        doc.apply_merge()
            .map_err(|e| anyhow!("Failed to parse YAML compose file: {}", e))?;
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let env = interpolate::project_env(&cwd);
        resolve_compose_extends(&mut doc, &cwd, &env)?;
        let merged = serde_yaml::to_string(&doc)
            .map_err(|e| anyhow!("Failed to parse YAML compose file: {}", e))?;
        let compose: ComposeFile = serde_yaml::from_str(&merged)
            .map_err(|e| anyhow!("Failed to parse YAML compose file: {}", e))?;
        compose
            .validate()
            .map_err(|e| anyhow!("invalid compose file: {}", e))?;

        Ok(Self {
            name: project_name.to_string(),
            compose_file_path: PathBuf::from("docker-compose.yml"),
            compose,
        })
    }

    pub fn load(path: &Path) -> Result<Self> {
        Self::load_multiple(&[path.to_path_buf()])
    }

    pub fn load_with_options(path: &Path, project_name_override: Option<&str>) -> Result<Self> {
        Self::load_multiple_with_options(&[path.to_path_buf()], project_name_override)
    }

    /// Load one or more Compose files in order, merging later files over
    /// earlier ones (the base plus override pattern).
    pub fn load_multiple(paths: &[PathBuf]) -> Result<Self> {
        Self::load_multiple_with_options(paths, None)
    }

    pub fn load_multiple_with_options(
        paths: &[PathBuf],
        project_name_override: Option<&str>,
    ) -> Result<Self> {
        if paths.is_empty() {
            return Err(anyhow!("no compose file given"));
        }
        let absolutize = |path: &Path| -> Result<PathBuf> {
            Ok(if path.is_relative() {
                std::env::current_dir()
                    .with_context(|| "Failed to determine current directory for compose file")?
                    .join(path)
            } else {
                path.to_path_buf()
            })
        };
        let compose_path = absolutize(&paths[0])?;
        let project_dir = compose_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let env = interpolate::project_env(&project_dir);

        let mut root: Option<serde_yaml::Value> = None;
        for path in paths {
            let path = absolutize(path)?;
            let doc = load_compose_doc_with_includes(&path, &env, &mut Vec::new())?;
            match &mut root {
                None => root = Some(doc),
                Some(base) => merge_compose_yaml(base, doc),
            }
        }
        let mut root = root.unwrap();
        resolve_compose_extends(&mut root, &project_dir, &env)?;
        // Round trip through YAML text: custom deserializers that read
        // serde_yaml::Value (long syntax ports, file modes, extra_hosts)
        // do not work through from_value.
        let merged = serde_yaml::to_string(&root)
            .map_err(|e| anyhow!("Failed to parse YAML compose file: {}", e))?;
        let compose: ComposeFile = serde_yaml::from_str(&merged)
            .map_err(|e| anyhow!("Failed to parse YAML compose file: {}", e))?;
        compose
            .validate()
            .map_err(|e| anyhow!("invalid compose file: {}", e))?;

        // Precedence, matching Docker Compose: -p/--project-name, then
        // COMPOSE_PROJECT_NAME, then the top-level name in the file, then
        // the directory name.
        let project_name = project_name_override
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("COMPOSE_PROJECT_NAME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| compose.name.clone().filter(|s| !s.trim().is_empty()))
            .or_else(|| {
                project_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_string())
            })
            .map(|s| normalize_project_name(&s))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "compose".to_string());

        Ok(Self {
            name: project_name,
            compose_file_path: compose_path,
            compose,
        })
    }

    /// The real network name for a top-level network key. An explicit
    /// `name:` wins over the project-prefixed default; this is also how
    /// an external network is found.
    pub fn scoped_network_name(&self, key: &str) -> String {
        if let Some(cfg) = self.compose.networks.get(key).and_then(|c| c.as_ref()) {
            if let Some(name) = cfg.name.as_ref().filter(|n| !n.trim().is_empty()) {
                return name.clone();
            }
            if cfg.is_external() {
                return key.to_string();
            }
        }
        format!("{}_{}", self.name, key)
    }

    pub fn network_is_external(&self, key: &str) -> bool {
        self.compose
            .networks
            .get(key)
            .and_then(|c| c.as_ref())
            .is_some_and(|cfg| cfg.is_external())
    }

    /// The real volume name for a top-level volume key, honouring an
    /// explicit `name:` and external volumes the same way as networks.
    pub fn scoped_volume_name(&self, key: &str) -> String {
        if let Some(cfg) = self.compose.volumes.get(key).and_then(|c| c.as_ref()) {
            if let Some(name) = cfg.name.as_ref().filter(|n| !n.trim().is_empty()) {
                return name.clone();
            }
            if cfg.is_external() {
                return key.to_string();
            }
        }
        format!("{}_{}", self.name, key)
    }

    pub fn volume_is_external(&self, key: &str) -> bool {
        self.compose
            .volumes
            .get(key)
            .and_then(|c| c.as_ref())
            .is_some_and(|cfg| cfg.is_external())
    }

    /// Compute topological ordering of services based on depends_on
    pub fn dependency_order(&self) -> Result<Vec<String>> {
        let mut order = Vec::new();
        let mut visited = HashSet::new();
        let mut visiting = HashSet::new();

        for service in self.compose.services.keys() {
            if !visited.contains(service) {
                self.visit_service(service, &mut visited, &mut visiting, &mut order)?;
            }
        }

        Ok(order)
    }

    fn visit_service(
        &self,
        service: &str,
        visited: &mut HashSet<String>,
        visiting: &mut HashSet<String>,
        order: &mut Vec<String>,
    ) -> Result<()> {
        if visiting.contains(service) {
            return Err(anyhow!(
                "Cyclic dependency detected involving service '{}'",
                service
            ));
        }

        if !visited.contains(service) {
            visiting.insert(service.to_string());

            if let Some(cfg) = self.compose.services.get(service) {
                if let Some(deps) = &cfg.depends_on {
                    for dep in deps.dependency_names() {
                        if !self.compose.services.contains_key(&dep) {
                            return Err(anyhow!(
                                "Service '{}' depends on undefined service '{}'",
                                service,
                                dep
                            ));
                        }
                        self.visit_service(&dep, visited, visiting, order)?;
                    }
                }
            }

            visiting.remove(service);
            visited.insert(service.to_string());
            order.push(service.to_string());
        }

        Ok(())
    }

    /// Ensure project networks exist in NetworkStore (custom networks + default network)
    pub fn ensure_networks(&self) -> Result<Vec<String>> {
        let net_store = NetworkStore::new();
        let default_net_name = self.scoped_network_name("default");
        let mut created = Vec::new();

        let apply_net_cfg =
            |scoped_net: &str, cfg_opt: Option<&ComposeNetworkConfig>| -> Result<()> {
                let cfg = cfg_opt.cloned().unwrap_or_default();
                let driver = cfg.driver.as_deref().unwrap_or("bridge");
                let first_pool = cfg.ipam.as_ref().and_then(|i| i.config.first());
                let subnet = first_pool.and_then(|p| p.subnet.as_deref());
                let gateway = first_pool.and_then(|p| p.gateway.as_deref());
                let internal = cfg.internal.unwrap_or(false);
                let attachable = cfg.attachable.unwrap_or(false);
                let mut label_map = std::collections::HashMap::new();
                if let Some(lbls) = &cfg.labels {
                    for l in lbls.to_vec() {
                        if let Some((k, v)) = l.split_once('=') {
                            label_map.insert(k.to_string(), v.to_string());
                        }
                    }
                }
                if net_store.find(scoped_net).is_none() {
                    let _ = net_store.create_with_options(
                        scoped_net, driver, subnet, gateway, internal, attachable, label_map,
                    )?;
                }
                let raw_opts = cfg.driver_opts_map();
                let mut net_iface = None;
                let mut norm_opts = std::collections::HashMap::new();
                for (k, v) in raw_opts {
                    if k == "com.docker.network.bridge.name" {
                        net_iface = Some(v);
                    } else if k == "com.docker.network.driver.mtu" {
                        norm_opts.insert("mtu".to_string(), v);
                    } else if k == "parent" && (driver == "macvlan" || driver == "ipvlan") {
                        net_iface = Some(v);
                    } else {
                        norm_opts.insert(k, v);
                    }
                }
                if net_iface.is_some() || !norm_opts.is_empty() || cfg.enable_ipv6.is_some() {
                    let _ = net_store.configure_network_details(
                        scoped_net,
                        net_iface,
                        if norm_opts.is_empty() {
                            None
                        } else {
                            Some(norm_opts)
                        },
                        None,
                        None,
                        None,
                        cfg.enable_ipv6,
                    );
                }
                Ok(())
            };

        let def_cfg = self
            .compose
            .networks
            .get("default")
            .and_then(|o| o.as_ref());
        if self.network_is_external("default") {
            if net_store.find(&default_net_name).is_none() {
                return Err(anyhow!(
                    "external network '{}' not found; create it before running compose up",
                    default_net_name
                ));
            }
        } else {
            apply_net_cfg(&default_net_name, def_cfg)?;
        }
        created.push(default_net_name);

        for (net_name, cfg_opt) in &self.compose.networks {
            if net_name == "default" {
                continue;
            }
            let scoped_net = self.scoped_network_name(net_name);
            if self.network_is_external(net_name) {
                if net_store.find(&scoped_net).is_none() {
                    return Err(anyhow!(
                        "external network '{}' not found; create it before running compose up",
                        scoped_net
                    ));
                }
            } else {
                apply_net_cfg(&scoped_net, cfg_opt.as_ref())?;
            }
            created.push(scoped_net);
        }
        Ok(created)
    }

    /// Profiles activated through COMPOSE_PROFILES (comma separated).
    pub fn profiles_from_env() -> Vec<String> {
        std::env::var("COMPOSE_PROFILES")
            .map(|v| {
                v.split(',')
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Resolve which services `compose up` should start (Docker parity: includes dependencies).
    pub fn services_for_up(&self, requested: &[String], no_deps: bool) -> Result<Vec<String>> {
        self.services_for_up_with_profiles(requested, no_deps, &Self::profiles_from_env())
    }

    pub fn services_for_up_with_profiles(
        &self,
        requested: &[String],
        no_deps: bool,
        active_profiles: &[String],
    ) -> Result<Vec<String>> {
        let order = self.dependency_order()?;
        if requested.is_empty() {
            // A service with profiles only starts when one of its profiles
            // is active, or when an enabled service depends on it.
            let mut needed: HashSet<String> = self
                .compose
                .services
                .iter()
                .filter(|(_, cfg)| {
                    cfg.profiles.is_empty()
                        || cfg.profiles.iter().any(|p| active_profiles.contains(p))
                })
                .map(|(name, _)| name.clone())
                .collect();
            if !no_deps {
                let mut stack: Vec<String> = needed.iter().cloned().collect();
                while let Some(svc) = stack.pop() {
                    if let Some(cfg) = self.compose.services.get(&svc) {
                        if let Some(deps) = &cfg.depends_on {
                            for dep in deps.dependency_names() {
                                if needed.insert(dep.clone()) {
                                    stack.push(dep);
                                }
                            }
                        }
                    }
                }
            }
            return Ok(order.into_iter().filter(|s| needed.contains(s)).collect());
        }
        for name in requested {
            if !self.compose.services.contains_key(name) {
                return Err(anyhow!("no such service: {}", name));
            }
        }
        if no_deps {
            let want: HashSet<_> = requested.iter().cloned().collect();
            return Ok(order.into_iter().filter(|s| want.contains(s)).collect());
        }

        let mut needed = HashSet::new();
        let mut stack = requested.to_vec();
        while let Some(svc) = stack.pop() {
            if !needed.insert(svc.clone()) {
                continue;
            }
            if let Some(cfg) = self.compose.services.get(&svc) {
                if let Some(deps) = &cfg.depends_on {
                    for dep in deps.dependency_names() {
                        stack.push(dep);
                    }
                }
            }
        }

        Ok(order.into_iter().filter(|s| needed.contains(s)).collect())
    }

    fn dependency_container(&self, dep: &str) -> Option<ContainerRecord> {
        let store = ContainerStore::new();
        if let Some(cname) = self
            .compose
            .services
            .get(dep)
            .and_then(|cfg| cfg.container_name.clone())
        {
            if let Some(rec) = store.find(&cname) {
                return Some(rec);
            }
        }
        store
            .find(&format!("{}-{}-1", self.name, dep))
            .or_else(|| store.find(&format!("{}_{}_1", self.name, dep)))
    }

    /// Honour depends_on long syntax conditions before a service starts.
    fn wait_for_dependency_conditions(&self, svc_name: &str, svc: &ServiceConfig) -> Result<()> {
        let Some(deps) = &svc.depends_on else {
            return Ok(());
        };
        for (dep, condition) in deps.conditions() {
            match condition.as_str() {
                "service_started" => {}
                "service_completed_successfully" | "service_healthy" => {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
                    let none_since = std::time::Instant::now();
                    loop {
                        let rec = self.dependency_container(&dep).ok_or_else(|| {
                            anyhow!(
                                "Service '{}' depends on '{}' with condition {}, but '{}' has no container",
                                svc_name,
                                dep,
                                condition,
                                dep
                            )
                        })?;
                        use crate::storage::ContainerStatus;
                        match (&rec.status, condition.as_str()) {
                            (ContainerStatus::Exited(0), "service_completed_successfully") => {
                                break;
                            }
                            (ContainerStatus::Exited(code), _) => {
                                return Err(anyhow!(
                                    "Service '{}' did not start: dependency '{}' exited with code {} (condition {})",
                                    svc_name,
                                    dep,
                                    code,
                                    condition
                                ));
                            }
                            (ContainerStatus::Failed(err), _) => {
                                return Err(anyhow!(
                                    "Service '{}' did not start: dependency '{}' failed: {} (condition {})",
                                    svc_name,
                                    dep,
                                    err,
                                    condition
                                ));
                            }
                            _ => {}
                        }
                        if condition == "service_healthy" {
                            use crate::health::HealthStatus;
                            match rec.health_status {
                                HealthStatus::Healthy => break,
                                HealthStatus::Unhealthy => {
                                    return Err(anyhow!(
                                        "Service '{}' did not start: dependency '{}' is unhealthy",
                                        svc_name,
                                        dep
                                    ));
                                }
                                HealthStatus::None
                                    if none_since.elapsed()
                                        > std::time::Duration::from_secs(15) =>
                                {
                                    return Err(anyhow!(
                                        "Service '{}' did not start: dependency '{}' has no healthcheck to become healthy",
                                        svc_name,
                                        dep
                                    ));
                                }
                                _ => {}
                            }
                        }
                        if std::time::Instant::now() >= deadline {
                            return Err(anyhow!(
                                "Service '{}' did not start: timed out waiting for dependency '{}' condition {}",
                                svc_name,
                                dep,
                                condition
                            ));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                }
                other => {
                    return Err(anyhow!(
                        "Service '{}' depends on '{}' with unknown condition '{}'",
                        svc_name,
                        dep,
                        other
                    ));
                }
            }
        }
        Ok(())
    }

    async fn resolve_service_image(
        &self,
        root_dir: &Path,
        svc_name: &str,
        svc: &ServiceConfig,
        build: bool,
        quiet: bool,
    ) -> Result<String> {
        if let Some(build_cfg) = &svc.build {
            if build || svc.image.is_none() {
                let context_path = root_dir.join(build_cfg.context_path());
                let dockerfile_path = context_path.join(build_cfg.dockerfile_name());
                let built_tag = format!("{}_{}:latest", self.name, svc_name);
                let record = ImageBuilder::new()
                    .build(BuildOptions {
                        context_dir: context_path,
                        dockerfile_path,
                        tag: Some(built_tag),
                        no_cache: false,
                        build_args: build_cfg.build_args(),
                        target: build_cfg.target(),
                        add_host: Vec::new(),
                        memory: None,
                        shm_size: None,
                        quiet,
                    })
                    .await?;
                return Ok(record.reference);
            }
        }
        if let Some(img) = &svc.image {
            return Ok(img.clone());
        }
        Err(anyhow!(
            "Service '{}' must specify either image or build",
            svc_name
        ))
    }

    pub async fn up(
        &self,
        detach: bool,
        build: bool,
        services: &[String],
        no_deps: bool,
        scale_overrides: &HashMap<String, u32>,
    ) -> Result<()> {
        self.up_with_profiles_and_scale(
            detach,
            build,
            services,
            no_deps,
            &Self::profiles_from_env(),
            scale_overrides,
        )
        .await
    }

    pub async fn up_with_profiles(
        &self,
        detach: bool,
        build: bool,
        services: &[String],
        no_deps: bool,
        active_profiles: &[String],
    ) -> Result<()> {
        self.up_with_profiles_and_scale(
            detach,
            build,
            services,
            no_deps,
            active_profiles,
            &HashMap::new(),
        )
        .await
    }

    pub async fn up_with_profiles_and_scale(
        &self,
        detach: bool,
        build: bool,
        services: &[String],
        no_deps: bool,
        active_profiles: &[String],
        scale_overrides: &HashMap<String, u32>,
    ) -> Result<()> {
        self.up_with_recreate(
            detach,
            build,
            services,
            no_deps,
            active_profiles,
            scale_overrides,
            RecreatePolicy::Auto,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn up_with_recreate(
        &self,
        detach: bool,
        build: bool,
        services: &[String],
        no_deps: bool,
        active_profiles: &[String],
        scale_overrides: &HashMap<String, u32>,
        recreate: RecreatePolicy,
    ) -> Result<()> {
        for svc_name in scale_overrides.keys() {
            if !self.compose.services.contains_key(svc_name) {
                return Err(anyhow!("no such service: {}", svc_name));
            }
        }
        let order = self.services_for_up_with_profiles(services, no_deps, active_profiles)?;
        let replica_counts: HashMap<String, u32> = order
            .iter()
            .map(|svc_name| {
                let svc = self.compose.services.get(svc_name).unwrap();
                let count = service_replica_count(svc, scale_overrides.get(svc_name).copied());
                (svc_name.clone(), count)
            })
            .collect();
        for svc_name in &order {
            let svc = self.compose.services.get(svc_name).unwrap();
            validate_service_scale(svc_name, svc, replica_counts[svc_name])?;
        }
        let c_store = ContainerStore::new();
        let is_reup = order.iter().any(|svc_name| {
            let svc = self.compose.services.get(svc_name).unwrap();
            if let Some(cname) = &svc.container_name {
                return c_store.find(cname).is_some();
            }
            (1..=replica_counts[svc_name].max(1)).any(|replica| {
                c_store
                    .find(&format!("{}-{}-{}", self.name, svc_name, replica))
                    .is_some()
                    || c_store
                        .find(&format!("{}_{}_{}", self.name, svc_name, replica))
                        .is_some()
            })
        });

        if !is_reup {
            println!(
                "Starting compose project '{}' (service order: {:?})",
                self.name, order
            );
        }

        // Ensure project networks (custom networks declared in compose file, plus default network)
        let _ = self.ensure_networks()?;
        let net_store = NetworkStore::new();
        let default_net_name = self.scoped_network_name("default");

        // Helper to resolve the primary network name for a service
        let service_primary_network = |svc: &ServiceConfig| -> String {
            if let Some(nets) = &svc.networks {
                if let Some(first) = nets.network_names().first() {
                    return self.scoped_network_name(first);
                }
            }
            default_net_name.clone()
        };

        // Pre-allocate IPAM endpoints for all services so service discovery knows all service IPs
        for svc_name in &order {
            let svc = self.compose.services.get(svc_name).unwrap();
            if svc.network_mode.is_some() {
                continue;
            }
            for replica in 1..=replica_counts[svc_name] {
                let container_name = svc
                    .container_name
                    .clone()
                    .unwrap_or_else(|| format!("{}-{}-{}", self.name, svc_name, replica));
                let primary_net = service_primary_network(svc);
                let mut aliases = vec![svc_name.clone()];
                let mut ip_ov = None;
                let mut ip6_ov = None;
                let mut mac_ov = svc.mac_address.clone();
                if let Some(nets) = &svc.networks {
                    for net_name in nets.network_names() {
                        let scoped_net = self.scoped_network_name(&net_name);
                        let mut net_aliases = vec![svc_name.clone()];
                        let mut net_ip = None;
                        let mut net_ip6 = None;
                        let mut net_mac = svc.mac_address.clone();
                        if let Some(ep_cfg) = nets.endpoint_config(&net_name) {
                            for a in &ep_cfg.aliases {
                                if !net_aliases.contains(a) {
                                    net_aliases.push(a.clone());
                                }
                                if !aliases.contains(a) {
                                    aliases.push(a.clone());
                                }
                            }
                            net_ip = ep_cfg.ipv4_address.clone();
                            net_ip6 = ep_cfg.ipv6_address.clone();
                            if ep_cfg.mac_address.is_some() {
                                net_mac = ep_cfg.mac_address.clone();
                            }
                            if ip_ov.is_none() {
                                ip_ov = net_ip.clone();
                            }
                            if ip6_ov.is_none() {
                                ip6_ov = net_ip6.clone();
                            }
                            if mac_ov.is_none() {
                                mac_ov = net_mac.clone();
                            }
                        }
                        let _ = net_store.connect_container_with_details(
                            &scoped_net,
                            &container_name,
                            &container_name,
                            net_ip.as_deref(),
                            net_ip6.as_deref(),
                            net_mac.as_deref(),
                            net_aliases,
                        );
                    }
                } else {
                    let _ = net_store.connect_container_with_details(
                        &primary_net,
                        &container_name,
                        &container_name,
                        ip_ov.as_deref(),
                        ip6_ov.as_deref(),
                        mac_ov.as_deref(),
                        aliases,
                    );
                }
            }
        }

        #[cfg(target_os = "macos")]
        let mesh_ports: std::collections::HashMap<String, u16> = order
            .iter()
            .enumerate()
            .map(|(idx, svc)| (svc.clone(), 28000 + idx as u16))
            .collect();

        // Ensure project volumes. External volumes must already exist
        // and are never created by compose.
        let vol_store = VolumeStore::new();
        for vol_name in self.compose.volumes.keys() {
            let scoped_vol = self.scoped_volume_name(vol_name);
            if vol_store.find(&scoped_vol).is_none() {
                if self.volume_is_external(vol_name) {
                    return Err(anyhow!(
                        "external volume '{}' not found; create it before running compose up",
                        scoped_vol
                    ));
                }
                let _ = vol_store.create(Some(&scoped_vol), None);
            }
        }

        // Launch services
        let root_dir = self.compose_file_path.parent().unwrap_or(Path::new("."));

        for svc_name in order {
            let svc = self.compose.services.get(&svc_name).unwrap();
            self.wait_for_dependency_conditions(&svc_name, svc)?;
            let image_name = self
                .resolve_service_image(root_dir, &svc_name, svc, build, is_reup)
                .await?;
            for replica in 1..=replica_counts[&svc_name] {
                let container_name = svc
                    .container_name
                    .clone()
                    .unwrap_or_else(|| format!("{}-{}-{}", self.name, svc_name, replica));

                let existing = ContainerStore::new().find(&container_name).or_else(|| {
                    if replica == 1 {
                        ContainerStore::new().find(&format!("{}_{}_1", self.name, svc_name))
                    } else {
                        None
                    }
                });

                let mut run_args = self.build_service_run_args(
                    &svc_name,
                    svc,
                    &container_name,
                    &image_name,
                    detach,
                )?;

                // Record a hash of the effective service configuration on
                // the container so a later `compose up` can tell whether
                // the running container still matches the file. Without
                // this, editing environment, ports, volumes, or other
                // fields and re-running up silently kept the old config.
                let config_hash = service_config_hash(&run_args);
                run_args
                    .labels
                    .push(format!("boxr.compose.config-hash={}", config_hash));

                if let Some(ex) = existing {
                    let want_cmd = svc
                        .command
                        .as_ref()
                        .map(CommandOrList::to_vec)
                        .transpose()?
                        .unwrap_or_default();
                    let same_cmd = want_cmd.is_empty() || ex.command == want_cmd;
                    let same_config =
                        existing_config_hash(&ex.bundle_path).as_deref() == Some(&config_hash);
                    let running = matches!(ex.status, crate::storage::ContainerStatus::Running);
                    if !should_recreate(recreate, same_cmd, same_config, running) {
                        println!(" Container {}  Running", container_name);
                        continue;
                    }
                    println!(" Container {}  Recreate", container_name);
                    let _ = crate::stop_container_with_home_and_timeout(
                        &ex.id,
                        None,
                        Some(0),
                        None,
                        true,
                        None,
                    );
                    let _ = crate::remove_container_quiet(&ex.id, true, false);
                    println!(" Container {}  Recreated", container_name);
                    println!(" Container {}  Starting", container_name);
                } else if !is_reup {
                    println!(
                        "Creating and starting service '{}' ({})",
                        svc_name, container_name
                    );
                }

                let svc_net = service_primary_network(svc);

                #[cfg(target_os = "macos")]
                for (peer_svc, relay_port) in &mesh_ports {
                    if *peer_svc != *svc_name {
                        run_args.env.push(format!(
                            "BOXR_MESH_{}={}:{}",
                            peer_svc.to_uppercase(),
                            "192.168.64.1",
                            relay_port
                        ));
                    }
                }

                let run_res = if is_reup {
                    crate::run_container_with_output(
                        run_args,
                        crate::CliOutputPolicy {
                            noout: true,
                            out: None,
                        },
                    )
                    .await
                } else {
                    crate::run_container(run_args).await
                };

                match run_res {
                    Ok(code) if code != 0 => {
                        return Err(anyhow!(
                            "Service '{}' in compose project '{}' exited with error code {}",
                            svc_name,
                            self.name,
                            code
                        ));
                    }
                    Err(err) => {
                        return Err(anyhow!(
                            "Failed to start service '{}' in compose project '{}': {:?}",
                            svc_name,
                            self.name,
                            err
                        ));
                    }
                    _ => {}
                }

                if svc.network_mode.is_none() {
                    if let Some(created_c) = ContainerStore::new().find(&container_name) {
                        if let Some(nets) = &svc.networks {
                            for net_name in nets.network_names() {
                                let scoped_net = self.scoped_network_name(&net_name);
                                let mut net_aliases = vec![svc_name.clone()];
                                let mut net_ip = None;
                                let mut net_ip6 = None;
                                let mut net_mac = svc.mac_address.clone();
                                if let Some(ep_cfg) = nets.endpoint_config(&net_name) {
                                    for a in &ep_cfg.aliases {
                                        if !net_aliases.contains(a) {
                                            net_aliases.push(a.clone());
                                        }
                                    }
                                    net_ip = ep_cfg.ipv4_address.clone();
                                    net_ip6 = ep_cfg.ipv6_address.clone();
                                    if ep_cfg.mac_address.is_some() {
                                        net_mac = ep_cfg.mac_address.clone();
                                    }
                                }
                                let _ = net_store.connect_container_with_details(
                                    &scoped_net,
                                    &created_c.id,
                                    &container_name,
                                    net_ip.as_deref(),
                                    net_ip6.as_deref(),
                                    net_mac.as_deref(),
                                    net_aliases,
                                );
                                let _ = crate::network::refresh_bridge_hosts_for_network(
                                    &scoped_net,
                                    None,
                                );
                            }
                        } else {
                            let _ = net_store.connect_container_with_details(
                                &svc_net,
                                &created_c.id,
                                &container_name,
                                None,
                                None,
                                svc.mac_address.as_deref(),
                                vec![svc_name.clone()],
                            );
                            let _ =
                                crate::network::refresh_bridge_hosts_for_network(&svc_net, None);
                        }
                    }
                }

                if is_reup {
                    println!(" Container {}  Started", container_name);
                }
            }
        }

        #[cfg(target_os = "macos")]
        if let Err(e) = crate::network::macos_compose::start_compose_mesh(&default_net_name).await {
            eprintln!(
                "Warning: compose inter-service mesh relays unavailable: {:?}",
                e
            );
        }

        if !is_reup {
            println!("Project '{}' started successfully.", self.name);
        }
        Ok(())
    }

    pub fn down(&self, remove_volumes: bool, timeout_secs: Option<u64>) -> Result<()> {
        println!("Stopping compose project '{}'...", self.name);
        let store = ContainerStore::new();
        let prefix_under = format!("{}_", self.name);
        let prefix_dash = format!("{}-", self.name);

        let mut custom_names = HashSet::new();
        for (svc_name, svc) in &self.compose.services {
            if let Some(cname) = &svc.container_name {
                custom_names.insert(cname.clone());
            }
            for num in 1..=20 {
                custom_names.insert(format!("{}_{}_{}", self.name, svc_name, num));
                custom_names.insert(format!("{}-{}-{}", self.name, svc_name, num));
            }
        }

        for c in store.list() {
            let matches_project = custom_names.contains(&c.name) || {
                if let Some(rest) = c.name.strip_prefix(&prefix_under) {
                    if let Some((svc, _num)) = rest.rsplit_once('_') {
                        self.compose.services.contains_key(svc)
                    } else {
                        false
                    }
                } else if let Some(rest) = c.name.strip_prefix(&prefix_dash) {
                    if let Some((svc, _num)) = rest.rsplit_once('-') {
                        self.compose.services.contains_key(svc)
                    } else {
                        false
                    }
                } else {
                    false
                }
            };

            if matches_project {
                println!("Stopping container {}", c.name);
                let _ = crate::stop_container_with_home_and_timeout(
                    &c.id,
                    None,
                    timeout_secs,
                    None,
                    false,
                    None,
                );
                println!("Removing container {}", c.name);
                let _ = crate::remove_container(&c.id, true);
            }
        }

        if remove_volumes {
            let vol_store = VolumeStore::new();
            for vol_name in self.compose.volumes.keys() {
                if self.volume_is_external(vol_name) {
                    continue;
                }
                let scoped_vol = self.scoped_volume_name(vol_name);
                let _ = vol_store.remove(&scoped_vol);
            }
        }

        let net_store = NetworkStore::new();
        let default_net_name = self.scoped_network_name("default");
        let mut all_project_nets = vec![default_net_name.clone()];
        let mut removable_nets = Vec::new();
        if !self.network_is_external("default") {
            removable_nets.push(default_net_name.clone());
        }
        for net_name in self.compose.networks.keys() {
            if net_name == "default" {
                continue;
            }
            let scoped_net = self.scoped_network_name(net_name);
            all_project_nets.push(scoped_net.clone());
            if !self.network_is_external(net_name) {
                removable_nets.push(scoped_net);
            }
        }

        for (svc_name, svc) in &self.compose.services {
            for container_name in [
                svc.container_name
                    .clone()
                    .unwrap_or_else(|| format!("{}-{}-1", self.name, svc_name)),
                format!("{}_{}_1", self.name, svc_name),
            ] {
                for pnet in &all_project_nets {
                    let _ = net_store.disconnect_container(pnet, &container_name);
                    let _ = net_store.disconnect_container(pnet, svc_name);
                }
                let _ = net_store.cleanup_container_endpoints(&container_name, svc_name);
            }
        }
        for pnet in removable_nets {
            let _ = net_store.remove_with_force(&pnet, true);
        }

        println!("Project '{}' stopped and removed.", self.name);
        Ok(())
    }

    /// Resolves which services `build` should act on. Unknown names error before anything
    /// builds; duplicates collapse; services without a `build` section are skipped.
    pub fn select_build_services(&self, requested: &[String]) -> Result<Vec<String>> {
        let mut names: Vec<String> = Vec::new();
        if requested.is_empty() {
            names.extend(self.compose.services.keys().cloned());
            names.sort();
        } else {
            for name in requested {
                if !self.compose.services.contains_key(name) {
                    return Err(anyhow!("no such service: {}", name));
                }
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
        }
        names.retain(|n| self.compose.services[n].build.is_some());
        Ok(names)
    }

    pub async fn build(&self, services: &[String], no_cache: bool, quiet: bool) -> Result<()> {
        let root_dir = self.compose_file_path.parent().unwrap_or(Path::new("."));
        for svc_name in &self.select_build_services(services)? {
            let svc = &self.compose.services[svc_name];
            {
                let build_cfg = svc.build.as_ref().expect("selected services have build");
                let ctx_path = root_dir.join(build_cfg.context_path());
                let dockerfile = ctx_path.join(build_cfg.dockerfile_name());
                if dockerfile.exists() {
                    let builder = ImageBuilder::new();
                    let tag = svc
                        .image
                        .clone()
                        .unwrap_or_else(|| format!("{}_{}:latest", self.name, svc_name));
                    let _ = builder
                        .build(BuildOptions {
                            context_dir: ctx_path,
                            dockerfile_path: dockerfile,
                            tag: Some(tag),
                            no_cache,
                            build_args: build_cfg.build_args(),
                            target: build_cfg.target(),
                            add_host: Vec::new(),
                            memory: None,
                            shm_size: None,
                            quiet,
                        })
                        .await?;
                }
            }
        }
        Ok(())
    }

    pub fn ps(&self) -> Result<Vec<ContainerRecord>> {
        let store = ContainerStore::new();
        let prefix_under = format!("{}_", self.name);
        let prefix_dash = format!("{}-", self.name);

        let mut custom_names = HashSet::new();
        for svc in self.compose.services.values() {
            if let Some(cname) = &svc.container_name {
                custom_names.insert(cname.clone());
            }
        }

        let containers: Vec<ContainerRecord> = store
            .list()
            .into_iter()
            .filter(|c| {
                c.name.starts_with(&prefix_under)
                    || c.name.starts_with(&prefix_dash)
                    || custom_names.contains(&c.name)
            })
            .collect();
        Ok(containers)
    }

    pub async fn pull_images(&self) -> Result<()> {
        for (svc_name, svc) in &self.compose.services {
            if let Some(img) = &svc.image {
                println!("Pulling service {} image {}...", svc_name, img);
                let _ = crate::pull_image(img).await?;
            }
        }
        Ok(())
    }

    pub async fn push_images(&self) -> Result<()> {
        for (svc_name, svc) in &self.compose.services {
            if let Some(img) = &svc.image {
                println!("Pushing service {} image {}...", svc_name, img);
                let _ = crate::push_image(img).await?;
            }
        }
        Ok(())
    }

    pub async fn create_containers(&self) -> Result<()> {
        let order = self.services_for_up(&[], false)?;
        let _ = self.ensure_networks()?;
        for svc_name in order {
            let svc = self.compose.services.get(&svc_name).unwrap();
            let count = service_replica_count(svc, None);
            validate_service_scale(&svc_name, svc, count)?;
            if let Some(img) = &svc.image {
                for replica in 1..=count {
                    let container_name = svc
                        .container_name
                        .clone()
                        .unwrap_or_else(|| format!("{}-{}-{}", self.name, svc_name, replica));
                    let run_args =
                        self.build_service_run_args(&svc_name, svc, &container_name, img, false)?;
                    let _ = crate::create_only_container(run_args).await?;
                }
            }
        }
        Ok(())
    }

    pub async fn run_one_off(
        &self,
        service: &str,
        command: Vec<String>,
        rm: bool,
        env: Vec<String>,
        entrypoint: Option<String>,
    ) -> Result<i32> {
        let svc = self
            .compose
            .services
            .get(service)
            .ok_or_else(|| anyhow!("Service '{}' not found", service))?;
        let container_name = format!(
            "{}_{}_run_{}",
            self.name,
            service,
            hex::encode(crate::storage::container_store::rand_id())
        );
        let _ = self.ensure_networks()?;
        let root_dir = self.compose_file_path.parent().unwrap_or(Path::new("."));
        let image_name = self
            .resolve_service_image(root_dir, service, svc, false, false)
            .await?;
        let mut run_args =
            self.build_service_run_args(service, svc, &container_name, &image_name, true)?;
        run_args.rm = rm;
        run_args.detach = false;
        run_args.interactive = true;
        run_args.tty = true;
        // One-off containers do not publish the service ports.
        run_args.ports.clear();
        run_args.env.extend(env);
        if let Some(entrypoint) = entrypoint {
            run_args.entrypoint = Some(entrypoint);
        }
        if !command.is_empty() {
            run_args.command = command;
        }
        crate::run_container(run_args).await
    }
}
