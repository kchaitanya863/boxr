use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComposeFile {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    pub services: HashMap<String, ServiceConfig>,
    #[serde(default)]
    pub volumes: HashMap<String, Option<ComposeVolumeConfig>>,
    #[serde(default)]
    pub networks: HashMap<String, Option<ComposeNetworkConfig>>,
    #[serde(default)]
    pub secrets: HashMap<String, Option<TopLevelFileConfig>>,
    #[serde(default)]
    pub configs: HashMap<String, Option<TopLevelFileConfig>>,
}

/// Top-level `secrets:` / `configs:` entry. The content comes from a file,
/// an environment variable, or an external (pre-created) secret.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TopLevelFileConfig {
    pub file: Option<String>,
    pub environment: Option<String>,
    pub external: Option<ExternalFileConfig>,
    pub name: Option<String>,
    pub driver: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExternalFileConfig {
    Bool(bool),
    Spec { name: Option<String> },
}

impl ExternalFileConfig {
    pub fn is_external(&self) -> bool {
        match self {
            ExternalFileConfig::Bool(b) => *b,
            ExternalFileConfig::Spec { .. } => true,
        }
    }
    pub fn external_name(&self) -> Option<&str> {
        match self {
            ExternalFileConfig::Spec { name } => name.as_deref(),
            ExternalFileConfig::Bool(_) => None,
        }
    }
}

/// Service-level `secrets:` / `configs:` entry, short or long syntax.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServiceFileConfig {
    Short(String),
    Long(ServiceFileLongConfig),
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ServiceFileLongConfig {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub uid: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub gid: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_opt_mode",
        skip_serializing_if = "Option::is_none"
    )]
    pub mode: Option<u32>,
}

impl ServiceFileConfig {
    pub fn source(&self) -> &str {
        match self {
            ServiceFileConfig::Short(s) => s,
            ServiceFileConfig::Long(l) => &l.source,
        }
    }
    pub fn target(&self) -> Option<&str> {
        match self {
            ServiceFileConfig::Short(_) => None,
            ServiceFileConfig::Long(l) => l.target.as_deref(),
        }
    }
    pub fn uid(&self) -> Option<&str> {
        match self {
            ServiceFileConfig::Short(_) => None,
            ServiceFileConfig::Long(l) => l.uid.as_deref(),
        }
    }
    pub fn gid(&self) -> Option<&str> {
        match self {
            ServiceFileConfig::Short(_) => None,
            ServiceFileConfig::Long(l) => l.gid.as_deref(),
        }
    }
    pub fn mode(&self) -> Option<u32> {
        match self {
            ServiceFileConfig::Short(_) => None,
            ServiceFileConfig::Long(l) => l.mode,
        }
    }
}

/// Normalize a Compose file mode. YAML may already have parsed an octal
/// literal such as 0400 into 256, while a quoted or plain 644 arrives as
/// the decimal digits of the octal mode. Values that cannot be a mode
/// (above 0o7777) are rejected by the caller.
pub fn normalize_file_mode(mode: u32) -> u32 {
    if mode > 0o777 {
        let digits = mode.to_string();
        if digits.chars().all(|c| ('0'..='7').contains(&c)) {
            if let Ok(parsed) = u32::from_str_radix(&digits, 8) {
                return parsed;
            }
        }
    }
    mode
}

/// `extra_hosts:` in list form (`host:ip`) or map form (`host: ip`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExtraHostsConfig {
    List(Vec<String>),
    Map(HashMap<String, serde_yaml::Value>),
}

impl ExtraHostsConfig {
    pub fn to_vec(&self) -> Vec<String> {
        match self {
            ExtraHostsConfig::List(l) => l.clone(),
            ExtraHostsConfig::Map(m) => {
                let mut out = Vec::new();
                let mut hosts: Vec<_> = m.iter().collect();
                hosts.sort_by(|a, b| a.0.cmp(b.0));
                for (host, value) in hosts {
                    match value {
                        serde_yaml::Value::Sequence(ips) => {
                            for ip in ips {
                                if let Some(ip) = yaml_scalar_string(ip) {
                                    out.push(format!("{}:{}", host, ip));
                                }
                            }
                        }
                        other => {
                            if let Some(ip) = yaml_scalar_string(other) {
                                out.push(format!("{}:{}", host, ip));
                            }
                        }
                    }
                }
                out
            }
        }
    }
}

pub fn yaml_scalar_string(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        serde_yaml::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn deserialize_opt_mode<'de, D>(deserializer: D) -> std::result::Result<Option<u32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<serde_yaml::Value>::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(serde_yaml::Value::Number(n)) => n
            .as_u64()
            .map(|v| Some(v as u32))
            .ok_or_else(|| serde::de::Error::custom("invalid file mode")),
        Some(serde_yaml::Value::String(s)) => {
            let digits = s.trim().trim_start_matches("0o");
            u32::from_str_radix(digits, 8)
                .map(Some)
                .map_err(|_| serde::de::Error::custom(format!("invalid file mode '{}'", s)))
        }
        Some(other) => Err(serde::de::Error::custom(format!(
            "invalid file mode {:?}",
            other
        ))),
    }
}

fn deserialize_opt_string<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<serde_yaml::Value>::deserialize(deserializer)?;
    Ok(opt.and_then(|v| yaml_scalar_string(&v)))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComposeVolumeConfig {
    pub name: Option<String>,
    pub external: Option<bool>,
    pub driver: Option<String>,
    pub driver_opts: Option<HashMap<String, serde_yaml::Value>>,
    pub labels: Option<LabelsConfig>,
}

impl ComposeVolumeConfig {
    pub fn is_external(&self) -> bool {
        self.external.unwrap_or(false)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComposeIpamPool {
    pub subnet: Option<String>,
    pub gateway: Option<String>,
    pub ip_range: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComposeIpamConfig {
    pub driver: Option<String>,
    #[serde(default)]
    pub config: Vec<ComposeIpamPool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComposeNetworkConfig {
    pub name: Option<String>,
    pub external: Option<bool>,
    pub driver: Option<String>,
    pub driver_opts: Option<HashMap<String, serde_yaml::Value>>,
    pub ipam: Option<ComposeIpamConfig>,
    pub internal: Option<bool>,
    pub attachable: Option<bool>,
    pub enable_ipv6: Option<bool>,
    pub labels: Option<LabelsConfig>,
}

impl ComposeNetworkConfig {
    pub fn is_external(&self) -> bool {
        self.external.unwrap_or(false)
    }

    pub fn driver_opts_map(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        if let Some(opts) = &self.driver_opts {
            for (k, v) in opts {
                let s = match v {
                    serde_yaml::Value::String(s) => s.clone(),
                    serde_yaml::Value::Number(n) => n.to_string(),
                    serde_yaml::Value::Bool(b) => b.to_string(),
                    other => serde_yaml::to_string(other)
                        .unwrap_or_default()
                        .trim()
                        .to_string(),
                };
                out.insert(k.clone(), s);
            }
        }
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ServiceNetworkEndpointConfig {
    #[serde(default)]
    pub aliases: Vec<String>,
    pub ipv4_address: Option<String>,
    pub ipv6_address: Option<String>,
    pub mac_address: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ServiceNetworksConfig {
    List(Vec<String>),
    Map(HashMap<String, Option<ServiceNetworkEndpointConfig>>),
}

impl ServiceNetworksConfig {
    pub fn network_names(&self) -> Vec<String> {
        match self {
            Self::List(v) => v.clone(),
            Self::Map(m) => {
                let mut names: Vec<String> = m.keys().cloned().collect();
                names.sort();
                names
            }
        }
    }

    pub fn endpoint_config(&self, net_name: &str) -> Option<&ServiceNetworkEndpointConfig> {
        match self {
            Self::List(_) => None,
            Self::Map(m) => m.get(net_name).and_then(|v| v.as_ref()),
        }
    }
}

/// `expose:` entries may be numbers (`9090`) or strings (`"9090/udp"`).
fn deserialize_opt_scalar_list<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<Vec<serde_yaml::Value>>::deserialize(deserializer)?;
    Ok(opt.map(|values| {
        values
            .iter()
            .filter_map(yaml_scalar_string)
            .collect::<Vec<_>>()
    }))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LabelsConfig {
    List(Vec<String>),
    Map(HashMap<String, serde_yaml::Value>),
}

impl LabelsConfig {
    pub fn to_vec(&self) -> Vec<String> {
        match self {
            Self::List(l) => l.clone(),
            Self::Map(m) => m
                .iter()
                .map(|(k, v)| {
                    let s = match v {
                        serde_yaml::Value::String(s) => s.clone(),
                        serde_yaml::Value::Number(n) => n.to_string(),
                        serde_yaml::Value::Bool(b) => b.to_string(),
                        other => serde_yaml::to_string(other)
                            .unwrap_or_default()
                            .trim()
                            .to_string(),
                    };
                    format!("{}={}", k, s)
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComposeHealthcheck {
    pub test: Option<CommandOrList>,
    #[serde(default)]
    pub disable: bool,
    pub interval: Option<String>,
    pub timeout: Option<String>,
    pub retries: Option<u32>,
    pub start_period: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComposeDeviceReservation {
    pub driver: Option<String>,
    #[serde(default)]
    pub device_ids: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComposeResourceSpec {
    pub cpus: Option<serde_yaml::Value>,
    pub memory: Option<String>,
    pub devices: Option<Vec<ComposeDeviceReservation>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComposeDeployResources {
    pub reservations: Option<ComposeResourceSpec>,
    pub limits: Option<ComposeResourceSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComposeDeploy {
    pub replicas: Option<u32>,
    pub mode: Option<String>,
    pub resources: Option<ComposeDeployResources>,
}

/// Convert one `ports:` entry to short syntax. Long syntax maps with
/// target/published/host_ip/protocol become `host_ip:published:target/proto`
/// so the existing port parser handles every form the same way.
pub fn port_value_to_string(value: &serde_yaml::Value) -> std::result::Result<String, String> {
    match value {
        serde_yaml::Value::String(s) => Ok(s.clone()),
        serde_yaml::Value::Number(n) => Ok(n.to_string()),
        serde_yaml::Value::Mapping(map) => {
            let get = |key: &str| {
                map.get(serde_yaml::Value::String(key.to_string()))
                    .and_then(yaml_scalar_string)
            };
            let target = get("target")
                .ok_or_else(|| "long syntax port is missing the required target".to_string())?;
            let published = get("published");
            let host_ip = get("host_ip");
            let protocol = get("protocol").unwrap_or_else(|| "tcp".to_string());
            if !matches!(protocol.as_str(), "tcp" | "udp" | "sctp") {
                return Err(format!("invalid port protocol: {}", protocol));
            }
            let mut out = String::new();
            if let Some(ip) = &host_ip {
                if ip.contains(':') && !ip.starts_with('[') {
                    out.push_str(&format!("[{}]:", ip));
                } else {
                    out.push_str(&format!("{}:", ip));
                }
            }
            if let Some(published) = &published {
                if !published.is_empty() {
                    out.push_str(&format!("{}:", published));
                }
            } else if host_ip.is_some() {
                // host_ip without published: keep an empty published slot so
                // the parser allocates an ephemeral host port.
                out.push(':');
            }
            out.push_str(&target);
            if protocol != "tcp" {
                out.push_str(&format!("/{}", protocol));
            }
            Ok(out)
        }
        other => Err(format!("invalid port specification: {:?}", other)),
    }
}

fn deserialize_opt_ports<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<Vec<serde_yaml::Value>>::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(vec) => {
            let mut out = Vec::new();
            for v in &vec {
                out.push(port_value_to_string(v).map_err(serde::de::Error::custom)?);
            }
            Ok(Some(out))
        }
    }
}

/// Convert one compose volume entry to short syntax. Long syntax maps
/// (type/source/target/read_only plus bind, volume, and tmpfs options)
/// become `source:target[:options]`; a tmpfs long entry becomes
/// `tmpfs:target[:size=...]` for the run-args volume handling, and a
/// volume with no source becomes the anonymous target path.
fn volume_value_to_string(v: &serde_yaml::Value) -> std::result::Result<String, String> {
    match v {
        serde_yaml::Value::String(s) => Ok(s.clone()),
        serde_yaml::Value::Mapping(m) => {
            let get_str = |key: &str| -> Option<String> {
                m.get(serde_yaml::Value::String(key.to_string()))
                    .and_then(|val| match val {
                        serde_yaml::Value::String(s) => Some(s.clone()),
                        serde_yaml::Value::Number(n) => Some(n.to_string()),
                        _ => None,
                    })
            };
            let get_bool = |key: &str| -> bool {
                m.get(serde_yaml::Value::String(key.to_string()))
                    .and_then(|val| val.as_bool())
                    .unwrap_or(false)
            };
            let target = get_str("target")
                .ok_or_else(|| "compose volume long syntax requires a target".to_string())?;
            let vol_type = get_str("type").unwrap_or_else(|| "volume".to_string());
            let mut opts: Vec<String> = Vec::new();
            if get_bool("read_only") {
                opts.push("ro".to_string());
            }
            match vol_type.as_str() {
                "tmpfs" => {
                    if let Some(tmpfs) = m
                        .get(serde_yaml::Value::String("tmpfs".to_string()))
                        .and_then(|t| t.as_mapping())
                    {
                        if let Some(size) = tmpfs
                            .get(serde_yaml::Value::String("size".to_string()))
                            .and_then(|val| match val {
                                serde_yaml::Value::String(s) => Some(s.clone()),
                                serde_yaml::Value::Number(n) => Some(n.to_string()),
                                _ => None,
                            })
                        {
                            opts.push(format!("size={}", size));
                        }
                    }
                    let mut out = format!("tmpfs:{}", target);
                    if !opts.is_empty() {
                        out.push(':');
                        out.push_str(&opts.join(","));
                    }
                    Ok(out)
                }
                "bind" | "volume" | "npipe" | "cluster" => {
                    if let Some(bind) = m
                        .get(serde_yaml::Value::String("bind".to_string()))
                        .and_then(|b| b.as_mapping())
                    {
                        if let Some(prop) = bind
                            .get(serde_yaml::Value::String("propagation".to_string()))
                            .and_then(|val| val.as_str())
                        {
                            opts.push(prop.to_string());
                        }
                    }
                    if let Some(vol) = m
                        .get(serde_yaml::Value::String("volume".to_string()))
                        .and_then(|b| b.as_mapping())
                    {
                        if vol
                            .get(serde_yaml::Value::String("nocopy".to_string()))
                            .and_then(|val| val.as_bool())
                            .unwrap_or(false)
                        {
                            opts.push("nocopy".to_string());
                        }
                        if let Some(subpath) = vol
                            .get(serde_yaml::Value::String("subpath".to_string()))
                            .and_then(|val| val.as_str())
                        {
                            opts.push(format!("subpath={}", subpath));
                        }
                    }
                    if let Some(consistency) = get_str("consistency") {
                        opts.push(consistency);
                    }
                    match get_str("source") {
                        Some(source) => {
                            let mut out = format!("{}:{}", source, target);
                            if !opts.is_empty() {
                                out.push(':');
                                out.push_str(&opts.join(","));
                            }
                            Ok(out)
                        }
                        // Anonymous volume: target only.
                        None => Ok(target),
                    }
                }
                other => Err(format!("unsupported compose volume type {:?}", other)),
            }
        }
        _ => Err("compose volume entries must be strings or long-syntax maps".to_string()),
    }
}

fn deserialize_opt_volumes<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<Vec<serde_yaml::Value>>::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(vec) => {
            let mut out = Vec::new();
            for v in &vec {
                out.push(volume_value_to_string(v).map_err(serde::de::Error::custom)?);
            }
            Ok(Some(out))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BuildConfig {
    Path(String),
    Spec(ServiceBuildSpec),
}

impl BuildConfig {
    pub fn context_path(&self) -> String {
        match self {
            BuildConfig::Path(p) => p.clone(),
            BuildConfig::Spec(s) => s.context.clone().unwrap_or_else(|| ".".to_string()),
        }
    }

    pub fn dockerfile_name(&self) -> String {
        match self {
            BuildConfig::Path(_) => "Dockerfile".to_string(),
            BuildConfig::Spec(s) => s
                .dockerfile
                .clone()
                .unwrap_or_else(|| "Dockerfile".to_string()),
        }
    }

    pub fn build_args(&self) -> HashMap<String, String> {
        match self {
            BuildConfig::Path(_) => HashMap::new(),
            BuildConfig::Spec(s) => s.args.clone().unwrap_or_default(),
        }
    }

    pub fn target(&self) -> Option<String> {
        match self {
            BuildConfig::Path(_) => None,
            BuildConfig::Spec(s) => s.target.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ServiceBuildSpec {
    pub context: Option<String>,
    pub dockerfile: Option<String>,
    pub args: Option<HashMap<String, String>>,
    pub target: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DependsOnConfig {
    List(Vec<String>),
    Map(HashMap<String, serde_yaml::Value>),
}

/// Validate one compose `ports:` short-syntax entry: optional host IP,
/// optional host port or range, container port or range, optional
/// protocol. Ports must be in 1..=65535 (host port may be empty).
pub fn validate_compose_port(spec: &str) -> std::result::Result<(), String> {
    let spec = spec.trim();
    let (body, proto) = match spec.rsplit_once('/') {
        Some((b, p)) => (b, Some(p.trim().to_ascii_lowercase())),
        None => (spec, None),
    };
    if let Some(p) = &proto {
        if !matches!(p.as_str(), "tcp" | "udp" | "sctp") {
            return Err(format!("invalid port protocol {:?} in {:?}", p, spec));
        }
    }
    // Split host IP (possibly bracketed IPv6) from the port parts.
    let rest = if let Some(stripped) = body.strip_prefix('[') {
        match stripped.split_once(']') {
            Some((ip, tail)) => {
                if ip.parse::<std::net::IpAddr>().is_err() {
                    return Err(format!("invalid host IP in port {:?}", spec));
                }
                tail.strip_prefix(':').unwrap_or(tail).to_string()
            }
            None => return Err(format!("invalid port specification {:?}", spec)),
        }
    } else {
        body.to_string()
    };
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.len() > 3 {
        return Err(format!("invalid port specification {:?}", spec));
    }
    let check_range = |value: &str, allow_empty: bool| -> std::result::Result<(), String> {
        let value = value.trim();
        if value.is_empty() {
            return if allow_empty {
                Ok(())
            } else {
                Err(format!("invalid port specification {:?}", spec))
            };
        }
        let (start, end) = match value.split_once('-') {
            Some((a, b)) => (a.trim(), Some(b.trim())),
            None => (value, None),
        };
        let parse = |s: &str| -> std::result::Result<u32, String> {
            s.parse::<u32>()
                .ok()
                .filter(|n| (1..=65535).contains(n))
                .ok_or_else(|| format!("invalid port {:?} in {:?}", s, spec))
        };
        let start_n = parse(start)?;
        if let Some(end) = end {
            let end_n = parse(end)?;
            if end_n < start_n {
                return Err(format!("invalid port range {:?} in {:?}", value, spec));
            }
        }
        Ok(())
    };
    match parts.len() {
        1 => check_range(parts[0], false),
        2 => {
            // Either host:container or ip:container.
            if parts[0].trim().parse::<std::net::IpAddr>().is_ok() {
                check_range(parts[1], false)
            } else {
                check_range(parts[0], true)?;
                check_range(parts[1], false)
            }
        }
        _ => {
            if parts[0].trim().parse::<std::net::IpAddr>().is_err() {
                return Err(format!("invalid host IP in port {:?}", spec));
            }
            check_range(parts[1], true)?;
            check_range(parts[2], false)
        }
    }
}

impl ComposeFile {
    /// Cross-field validation that serde cannot express: port ranges and
    /// depends_on conditions. Runs at load so `compose config` and
    /// `compose up` reject the same files.
    pub fn validate(&self) -> std::result::Result<(), String> {
        for (svc_name, svc) in &self.services {
            if let Some(ports) = &svc.ports {
                for port in ports {
                    validate_compose_port(port)
                        .map_err(|e| format!("service {:?}: {}", svc_name, e))?;
                }
            }
            if let Some(deps) = &svc.depends_on {
                for (dep, condition) in deps.conditions() {
                    if !matches!(
                        condition.as_str(),
                        "service_started" | "service_healthy" | "service_completed_successfully"
                    ) {
                        return Err(format!(
                            "service {:?} depends on {:?} with unknown condition {:?}",
                            svc_name, dep, condition
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

impl DependsOnConfig {
    pub fn dependency_names(&self) -> Vec<String> {
        match self {
            DependsOnConfig::List(names) => names.clone(),
            DependsOnConfig::Map(map) => map.keys().cloned().collect(),
        }
    }

    /// True when this depends_on entry asks for the dependent service
    /// to restart when `dep` restarts (`restart: true`).
    pub fn restart_on_dependency(&self, dep: &str) -> bool {
        match self {
            DependsOnConfig::List(_) => false,
            DependsOnConfig::Map(map) => map
                .get(dep)
                .and_then(|v| v.get("restart"))
                .and_then(|r| r.as_bool())
                .unwrap_or(false),
        }
    }

    /// Long syntax conditions: service_started (default),
    /// service_healthy, or service_completed_successfully.
    pub fn conditions(&self) -> Vec<(String, String)> {
        match self {
            DependsOnConfig::List(names) => names
                .iter()
                .map(|n| (n.clone(), "service_started".to_string()))
                .collect(),
            DependsOnConfig::Map(map) => map
                .iter()
                .map(|(name, value)| {
                    let condition = value
                        .get("condition")
                        .and_then(|c| c.as_str())
                        .unwrap_or("service_started")
                        .to_string();
                    (name.clone(), condition)
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComposeLoggingConfig {
    pub driver: Option<String>,
    pub options: Option<HashMap<String, serde_yaml::Value>>,
}

impl ComposeLoggingConfig {
    /// Log options as `key=value` strings, sorted for stable run args.
    pub fn options_vec(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .options
            .as_ref()
            .map(|opts| {
                opts.iter()
                    .filter_map(|(k, v)| yaml_scalar_string(v).map(|v| format!("{}={}", k, v)))
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ServiceConfig {
    pub image: Option<String>,
    pub build: Option<BuildConfig>,
    pub container_name: Option<String>,
    pub hostname: Option<String>,
    pub mac_address: Option<String>,
    pub tty: Option<bool>,
    pub stdin_open: Option<bool>,
    pub stop_signal: Option<String>,
    pub security_opt: Option<Vec<String>>,
    pub labels: Option<LabelsConfig>,
    pub network_mode: Option<String>,
    pub healthcheck: Option<ComposeHealthcheck>,
    pub deploy: Option<ComposeDeploy>,
    pub devices: Option<Vec<String>>,
    pub env_file: Option<EnvFileConfig>,
    pub command: Option<CommandOrList>,
    pub entrypoint: Option<CommandOrList>,
    pub environment: Option<EnvironmentConfig>,
    #[serde(default, deserialize_with = "deserialize_opt_ports")]
    pub ports: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_volumes")]
    pub volumes: Option<Vec<String>>,
    pub depends_on: Option<DependsOnConfig>,
    #[serde(default)]
    pub profiles: Vec<String>,
    pub networks: Option<ServiceNetworksConfig>,
    pub restart: Option<String>,
    pub working_dir: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_string")]
    pub user: Option<String>,
    pub extra_hosts: Option<ExtraHostsConfig>,
    pub secrets: Option<Vec<ServiceFileConfig>>,
    pub configs: Option<Vec<ServiceFileConfig>>,
    pub scale: Option<u32>,
    pub read_only: Option<bool>,
    pub privileged: Option<bool>,
    pub dns: Option<CommandOrList>,
    pub dns_search: Option<CommandOrList>,
    pub dns_opt: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_opt_scalar_list")]
    pub expose: Option<Vec<String>>,
    pub cap_add: Option<Vec<String>>,
    pub cap_drop: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub develop: Option<ComposeDevelop>,
    pub domainname: Option<String>,
    pub tmpfs: Option<CommandOrList>,
    pub ulimits: Option<HashMap<String, UlimitConfig>>,
    pub sysctls: Option<SysctlsConfig>,
    pub pid: Option<String>,
    pub init: Option<bool>,
    pub logging: Option<ComposeLoggingConfig>,
    pub mem_limit: Option<serde_yaml::Value>,
    pub cpus: Option<serde_yaml::Value>,
    pub shm_size: Option<serde_yaml::Value>,
    pub stop_grace_period: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_policy: Option<String>,
}

/// Service `develop:` section (Docker Compose watch).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComposeDevelop {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<Vec<ComposeWatchRule>>,
}

/// One `develop.watch` rule: sync, sync+restart, or rebuild on change.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ComposeWatchRule {
    pub action: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignore: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_sync: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UlimitConfig {
    Single(i64),
    SoftHard { soft: i64, hard: i64 },
}

impl UlimitConfig {
    pub fn to_cli(&self, name: &str) -> String {
        match self {
            UlimitConfig::Single(v) => format!("{}={}:{}", name, v, v),
            UlimitConfig::SoftHard { soft, hard } => {
                format!("{}={}:{}", name, soft, hard)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SysctlsConfig {
    List(Vec<String>),
    Map(HashMap<String, serde_yaml::Value>),
}

impl SysctlsConfig {
    pub fn to_vec(&self) -> Vec<String> {
        match self {
            SysctlsConfig::List(l) => l.clone(),
            SysctlsConfig::Map(m) => {
                let mut out: Vec<String> = m
                    .iter()
                    .map(|(k, v)| {
                        let value = match v {
                            serde_yaml::Value::String(s) => s.clone(),
                            serde_yaml::Value::Number(n) => n.to_string(),
                            serde_yaml::Value::Bool(b) => b.to_string(),
                            other => serde_yaml::to_string(other)
                                .unwrap_or_default()
                                .trim()
                                .to_string(),
                        };
                        format!("{}={}", k, value)
                    })
                    .collect();
                out.sort();
                out
            }
        }
    }
}

/// Parse a Compose duration such as `7s`, `1m30s`, or `500ms` into whole
/// seconds, rounding up so a sub-second grace period still grants time.
pub fn parse_compose_duration_secs(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(secs);
    }
    let mut total_ms: u64 = 0;
    let mut rest = raw;
    while !rest.is_empty() {
        let digit_len = rest.chars().take_while(|c| c.is_ascii_digit()).count();
        if digit_len == 0 {
            return None;
        }
        let (num, after) = rest.split_at(digit_len);
        let value: u64 = num.parse().ok()?;
        let (mult_ms, consumed) = if let Some(r) = after.strip_prefix("ms") {
            (1u64, after.len() - r.len())
        } else if let Some(r) = after.strip_prefix('s') {
            (1000, after.len() - r.len())
        } else if let Some(r) = after.strip_prefix('m') {
            (60_000, after.len() - r.len())
        } else if let Some(r) = after.strip_prefix('h') {
            (3_600_000, after.len() - r.len())
        } else {
            return None;
        };
        total_ms = total_ms.checked_add(value.checked_mul(mult_ms)?)?;
        rest = &after[consumed..];
    }
    Some(total_ms.div_ceil(1000))
}

/// `env_file:` short form (a path or list of paths) or long form
/// entries with `path` and optional `required` (default true), as in
/// the Compose specification for optional env files.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EnvFileConfig {
    Single(String),
    List(Vec<EnvFileEntry>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EnvFileEntry {
    Short(String),
    Long {
        path: String,
        #[serde(default)]
        required: Option<bool>,
        #[serde(default)]
        format: Option<String>,
    },
}

impl EnvFileConfig {
    /// (path, required) pairs in declaration order.
    pub fn entries(&self) -> Vec<(String, bool)> {
        match self {
            EnvFileConfig::Single(path) => vec![(path.clone(), true)],
            EnvFileConfig::List(entries) => entries
                .iter()
                .map(|e| match e {
                    EnvFileEntry::Short(path) => (path.clone(), true),
                    EnvFileEntry::Long { path, required, .. } => {
                        (path.clone(), required.unwrap_or(true))
                    }
                })
                .collect(),
        }
    }

    pub fn paths(&self) -> Vec<String> {
        self.entries().into_iter().map(|(p, _)| p).collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CommandOrList {
    String(String),
    List(Vec<String>),
}

impl CommandOrList {
    pub fn to_vec(&self) -> Result<Vec<String>> {
        match self {
            CommandOrList::String(s) => {
                shlex::split(s).ok_or_else(|| anyhow!("invalid quoting in Compose command string"))
            }
            CommandOrList::List(l) => Ok(l.clone()),
        }
    }

    pub fn paths(&self) -> Vec<String> {
        match self {
            CommandOrList::String(path) => vec![path.clone()],
            CommandOrList::List(paths) => paths.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum EnvironmentConfig {
    List(Vec<String>),
    // Map values may be null (take the value from the host environment,
    // or leave unset) or a scalar such as a number or boolean, both of
    // which Compose accepts.
    Map(HashMap<String, Option<serde_yaml::Value>>),
}

impl EnvironmentConfig {
    pub fn to_vec(&self) -> Vec<String> {
        match self {
            EnvironmentConfig::List(l) => l.clone(),
            EnvironmentConfig::Map(m) => {
                let mut out: Vec<String> = m
                    .iter()
                    .map(|(k, v)| match v {
                        // Null: bare key, resolved from the host at run
                        // time like the bare list form.
                        None => k.clone(),
                        Some(serde_yaml::Value::String(s)) => format!("{}={}", k, s),
                        Some(serde_yaml::Value::Number(n)) => format!("{}={}", k, n),
                        Some(serde_yaml::Value::Bool(b)) => format!("{}={}", k, b),
                        Some(other) => format!(
                            "{}={}",
                            k,
                            serde_yaml::to_string(other).unwrap_or_default().trim()
                        ),
                    })
                    .collect();
                out.sort();
                out
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn validate_compose_port_ranges() {
        assert!(super::validate_compose_port("8080:80").is_ok());
        assert!(super::validate_compose_port("127.0.0.1:8080:80/udp").is_ok());
        assert!(super::validate_compose_port("80").is_ok());
        assert!(super::validate_compose_port("99999:80").is_err());
        assert!(super::validate_compose_port("8080:99999").is_err());
        assert!(super::validate_compose_port("8080:80/bogus").is_err());
        assert!(super::validate_compose_port("9000-8000:80").is_err());
    }

    use super::*;

    #[test]
    fn develop_watch_rules_parse_and_serialize() {
        let yaml = r#"
services:
  web:
    image: alpine:latest
    develop:
      watch:
        - action: sync
          path: ./src
          target: /app
        - action: rebuild
          path: ./Dockerfile
"#;
        let compose: ComposeFile = serde_yaml::from_str(yaml).unwrap();
        let watch = compose.services["web"]
            .develop
            .as_ref()
            .unwrap()
            .watch
            .as_ref()
            .unwrap();
        assert_eq!(watch.len(), 2);
        assert_eq!(watch[0].action, "sync");
        assert_eq!(watch[0].target.as_deref(), Some("/app"));
        let out = serde_yaml::to_string(&compose).unwrap();
        assert!(out.contains("develop"), "{out}");
        assert!(out.contains("watch"), "{out}");
    }

    #[test]
    fn environment_map_null_and_scalar_values_parse() {
        let yaml = r#"
services:
  app:
    image: alpine:latest
    environment:
      NULLVAR:
      SETVAR: setval
      NUMVAR: 42
      BOOLVAR: true
"#;
        let compose: ComposeFile = serde_yaml::from_str(yaml).unwrap();
        let env = compose.services["app"]
            .environment
            .as_ref()
            .unwrap()
            .to_vec();
        assert!(env.contains(&"NULLVAR".to_string()), "{env:?}");
        assert!(env.contains(&"SETVAR=setval".to_string()), "{env:?}");
        assert!(env.contains(&"NUMVAR=42".to_string()), "{env:?}");
        assert!(env.contains(&"BOOLVAR=true".to_string()), "{env:?}");
    }

    #[test]
    fn volume_long_syntax_parses_to_short_form() {
        let yaml = r#"
services:
  app:
    image: alpine:latest
    volumes:
      - type: volume
        source: datavol
        target: /data
      - type: bind
        source: ./bindsrc
        target: /mnt
        read_only: true
      - type: tmpfs
        target: /scratch
        tmpfs:
          size: 2m
      - type: volume
        target: /anon
      - named:/short:ro
volumes:
  datavol:
"#;
        let compose: ComposeFile = serde_yaml::from_str(yaml).unwrap();
        let vols = compose.services["app"].volumes.clone().unwrap();
        assert_eq!(
            vols,
            vec![
                "datavol:/data".to_string(),
                "./bindsrc:/mnt:ro".to_string(),
                "tmpfs:/scratch:size=2m".to_string(),
                "/anon".to_string(),
                "named:/short:ro".to_string(),
            ]
        );
    }

    #[test]
    fn env_file_long_form_parses_with_required() {
        let yaml = r#"
services:
  app:
    image: alpine:latest
    env_file:
      - path: long.env
        required: true
      - path: missing-optional.env
        required: false
      - plain.env
"#;
        let compose: ComposeFile = serde_yaml::from_str(yaml).unwrap();
        let entries = compose.services["app"].env_file.as_ref().unwrap().entries();
        assert_eq!(
            entries,
            vec![
                ("long.env".to_string(), true),
                ("missing-optional.env".to_string(), false),
                ("plain.env".to_string(), true),
            ]
        );
    }

    #[test]
    fn command_strings_preserve_quoted_argument_boundaries() {
        let command = CommandOrList::String(
            r#"printf "%s" "hello world" 'two words' escaped\ value"#.to_string(),
        );
        assert_eq!(
            command.to_vec().unwrap(),
            ["printf", "%s", "hello world", "two words", "escaped value"]
        );
    }

    #[test]
    fn top_level_network_and_volume_name_parse() {
        let yaml = r#"
services:
  app:
    image: alpine:latest
networks:
  front:
    name: c8frontnet2
  plain:
volumes:
  data:
    name: c8datanamed2
    external: true
  plain:
"#;
        let compose: ComposeFile = serde_yaml::from_str(yaml).unwrap();
        let net = compose.networks["front"].as_ref().unwrap();
        assert_eq!(net.name.as_deref(), Some("c8frontnet2"));
        let vol = compose.volumes["data"].as_ref().unwrap();
        assert_eq!(vol.name.as_deref(), Some("c8datanamed2"));
        assert_eq!(vol.external, Some(true));
        assert!(compose.networks["plain"].is_none());
        assert!(compose.volumes["plain"].is_none());
    }

    #[test]
    fn command_strings_reject_unmatched_quotes() {
        let command = CommandOrList::String("echo 'unfinished".to_string());
        assert!(command.to_vec().is_err());
    }

    #[test]
    fn long_syntax_ports_convert_to_short_syntax() {
        let yaml = r#"
services:
  app:
    image: alpine:latest
    ports:
      - target: 80
        published: 18098
        protocol: tcp
      - target: 53
        published: "15353"
        host_ip: 127.0.0.1
        protocol: udp
      - target: 443
      - "8080:80"
      - 9000
"#;
        let compose: ComposeFile = serde_yaml::from_str(yaml).unwrap();
        let ports = compose.services["app"].ports.as_ref().unwrap();
        assert_eq!(
            ports,
            &vec![
                "18098:80".to_string(),
                "127.0.0.1:15353:53/udp".to_string(),
                "443".to_string(),
                "8080:80".to_string(),
                "9000".to_string(),
            ]
        );
    }

    #[test]
    fn long_syntax_port_without_target_is_rejected() {
        let yaml = "services:\n  app:\n    image: alpine\n    ports:\n      - published: 8080\n";
        let err = serde_yaml::from_str::<ComposeFile>(yaml).unwrap_err();
        assert!(err.to_string().contains("target"), "{err}");
    }

    #[test]
    fn service_fields_parse_working_dir_user_extra_hosts_secrets_scale() {
        let yaml = r#"
services:
  app:
    image: alpine:latest
    working_dir: /tmp
    user: "1000:1000"
    scale: 2
    deploy:
      replicas: 3
    extra_hosts:
      - "myhost:10.99.88.77"
    secrets:
      - mysecret
      - source: other
        target: /etc/other
        mode: 0400
    configs:
      - myconfig
secrets:
  mysecret:
    file: ./mysecret.txt
  other:
    environment: OTHER_SECRET
configs:
  myconfig:
    file: ./myconfig.txt
"#;
        let compose: ComposeFile = serde_yaml::from_str(yaml).unwrap();
        let svc = &compose.services["app"];
        assert_eq!(svc.working_dir.as_deref(), Some("/tmp"));
        assert_eq!(svc.user.as_deref(), Some("1000:1000"));
        assert_eq!(svc.scale, Some(2));
        assert_eq!(svc.deploy.as_ref().unwrap().replicas, Some(3));
        assert_eq!(
            svc.extra_hosts.as_ref().unwrap().to_vec(),
            vec!["myhost:10.99.88.77".to_string()]
        );
        let secrets = svc.secrets.as_ref().unwrap();
        assert_eq!(secrets[0].source(), "mysecret");
        assert_eq!(secrets[1].target(), Some("/etc/other"));
        assert_eq!(normalize_file_mode(secrets[1].mode().unwrap()), 0o400);
        assert_eq!(
            compose.secrets["mysecret"]
                .as_ref()
                .unwrap()
                .file
                .as_deref(),
            Some("./mysecret.txt")
        );
        assert!(compose.configs.contains_key("myconfig"));
    }

    #[test]
    fn extra_hosts_map_form_and_numeric_user_parse() {
        let yaml = "services:\n  app:\n    image: alpine\n    user: 1000\n    extra_hosts:\n      myhost: 10.0.0.9\n";
        let compose: ComposeFile = serde_yaml::from_str(yaml).unwrap();
        let svc = &compose.services["app"];
        assert_eq!(svc.user.as_deref(), Some("1000"));
        assert_eq!(
            svc.extra_hosts.as_ref().unwrap().to_vec(),
            vec!["myhost:10.0.0.9".to_string()]
        );
    }

    #[test]
    fn service_fields_parse_read_only_dns_expose_caps() {
        let yaml = r#"
services:
  app:
    image: alpine:latest
    read_only: true
    privileged: true
    dns:
      - 8.8.8.8
      - 1.1.1.1
    dns_search: example.com
    dns_opt:
      - ndots:2
    expose:
      - "9090"
      - 5353
      - "53/udp"
    cap_add:
      - NET_ADMIN
    cap_drop:
      - MKNOD
"#;
        let compose: ComposeFile = serde_yaml::from_str(yaml).unwrap();
        let svc = &compose.services["app"];
        assert_eq!(svc.read_only, Some(true));
        assert_eq!(svc.privileged, Some(true));
        assert_eq!(
            svc.dns.as_ref().unwrap().paths(),
            vec!["8.8.8.8", "1.1.1.1"]
        );
        assert_eq!(
            svc.dns_search.as_ref().unwrap().paths(),
            vec!["example.com"]
        );
        assert_eq!(svc.dns_opt.as_deref(), Some(&["ndots:2".to_string()][..]));
        assert_eq!(
            svc.expose.as_deref(),
            Some(&["9090".to_string(), "5353".to_string(), "53/udp".to_string()][..])
        );
        assert_eq!(svc.cap_add.as_deref(), Some(&["NET_ADMIN".to_string()][..]));
        assert_eq!(svc.cap_drop.as_deref(), Some(&["MKNOD".to_string()][..]));
    }

    #[test]
    fn string_paths_are_not_split() {
        let paths = CommandOrList::String("./config with spaces.env".to_string());
        assert_eq!(paths.paths(), ["./config with spaces.env"]);
    }
}
