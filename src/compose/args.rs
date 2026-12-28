use super::ComposeProject;
use super::config::*;
use crate::cli::{ComposeFileMount, RunArgs};
use crate::network::NetworkStore;
use anyhow::{Context, Result, anyhow};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Resolves a relative bind source (".", "..", "./x", "../x", or another
/// dot-prefixed path such as ".hidden") against the project directory and
/// lexically normalizes it, so no ".." component remains. Dot-prefixed
/// sources are already treated as host paths, not named volumes, by the
/// caller and by volume resolution.
pub(crate) fn resolve_relative_bind_source(root_dir: &Path, src: &str) -> Option<String> {
    if !src.starts_with(".") {
        return None;
    }
    let base = if root_dir.is_absolute() {
        root_dir.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(root_dir)
    };
    let mut out = PathBuf::new();
    for comp in base.join(src).components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    Some(out.to_string_lossy().into_owned())
}

pub(crate) fn resolve_cdi_device_mounts(device_id: &str) -> Vec<String> {
    let mut mounts = Vec::new();
    let Some((kind, dev_name)) = device_id.split_once('=') else {
        return mounts;
    };
    for dir in crate::storage::effective_cdi_spec_dirs() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let val: serde_json::Value = if let Ok(v) = serde_json::from_str(&raw) {
                v
            } else if let Ok(v) = serde_yaml::from_str(&raw) {
                v
            } else {
                continue;
            };
            if val.get("kind").and_then(|k| k.as_str()) != Some(kind) {
                continue;
            }
            if let Some(devs) = val.get("devices").and_then(|d| d.as_array()) {
                for dev in devs {
                    if dev.get("name").and_then(|n| n.as_str()) == Some(dev_name) {
                        if let Some(m_arr) = dev
                            .get("containerEdits")
                            .and_then(|ce| ce.get("mounts"))
                            .and_then(|m| m.as_array())
                        {
                            for m in m_arr {
                                let hp = m.get("hostPath").and_then(|s| s.as_str()).unwrap_or("");
                                let cp = m
                                    .get("containerPath")
                                    .and_then(|s| s.as_str())
                                    .unwrap_or("");
                                if !hp.is_empty() && !cp.is_empty() {
                                    mounts.push(format!("{}:{}", hp, cp));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    mounts
}

/// Map a compose `pull_policy` value to the run pull policy. Unknown
/// values error instead of being silently ignored.
pub(crate) fn compose_pull_policy(policy: Option<&str>) -> Result<Option<String>> {
    let Some(policy) = policy.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let mapped = match policy {
        "always" => "always",
        "never" => "never",
        "missing" | "if_not_present" | "build" => "missing",
        "daily" | "weekly" => "missing",
        other if other.starts_with("every_") && other.len() > "every_".len() => "missing",
        other => {
            return Err(anyhow!(
                "invalid pull_policy {:?}: must be always, never, missing, build, daily, weekly, or every_<duration>",
                other
            ));
        }
    };
    Ok(Some(mapped.to_string()))
}

impl ComposeProject {
    /// Resolve service `secrets:` and `configs:` into files to place in the
    /// container. Missing definitions or files are errors, not silent skips,
    /// because services would otherwise start without their credentials.
    fn resolve_service_files(
        &self,
        svc_name: &str,
        svc: &ServiceConfig,
        root_dir: &Path,
    ) -> Result<Vec<ComposeFileMount>> {
        let mut out = Vec::new();
        for (kind, entries, top_level) in [
            ("secret", &svc.secrets, &self.compose.secrets),
            ("config", &svc.configs, &self.compose.configs),
        ] {
            let Some(entries) = entries else { continue };
            for entry in entries {
                let source = entry.source();
                let definition = top_level.get(source).ok_or_else(|| {
                    anyhow!(
                        "service '{}' references undefined {} '{}'",
                        svc_name,
                        kind,
                        source
                    )
                })?;
                let definition = definition.as_ref().ok_or_else(|| {
                    anyhow!(
                        "{} '{}' used by service '{}' has no file, environment, or external definition",
                        kind,
                        source,
                        svc_name
                    )
                })?;
                let content = if let Some(file) = &definition.file {
                    let path = if Path::new(file).is_absolute() {
                        Path::new(file).to_path_buf()
                    } else {
                        root_dir.join(file)
                    };
                    fs::read(&path).with_context(|| {
                        format!(
                            "reading {} '{}' for service '{}' from {:?}",
                            kind, source, svc_name, path
                        )
                    })?
                } else if let Some(env_name) = &definition.environment {
                    std::env::var(env_name)
                        .map(|v| v.into_bytes())
                        .map_err(|_| {
                            anyhow!(
                                "{} '{}' for service '{}' needs environment variable '{}', which is not set",
                                kind,
                                source,
                                svc_name,
                                env_name
                            )
                        })?
                } else if let Some(external) = &definition.external {
                    if !external.is_external() {
                        return Err(anyhow!(
                            "{} '{}' for service '{}' is marked external: false with no file or environment source",
                            kind,
                            source,
                            svc_name
                        ));
                    }
                    if kind != "secret" {
                        return Err(anyhow!(
                            "external config '{}' for service '{}' is not supported; use file or environment",
                            source,
                            svc_name
                        ));
                    }
                    let store_name = external
                        .external_name()
                        .or(definition.name.as_deref())
                        .unwrap_or(source);
                    crate::secret::SecretStore::new()
                        .read_data(store_name)
                        .with_context(|| {
                            format!(
                                "reading external secret '{}' for service '{}'",
                                store_name, svc_name
                            )
                        })?
                } else {
                    return Err(anyhow!(
                        "{} '{}' used by service '{}' has no file, environment, or external definition",
                        kind,
                        source,
                        svc_name
                    ));
                };
                let default_target = if kind == "secret" {
                    format!("/run/secrets/{}", source)
                } else {
                    format!("/{}", source)
                };
                let target = match entry.target() {
                    Some(t) if t.starts_with('/') => t.to_string(),
                    Some(t) if kind == "secret" => format!("/run/secrets/{}", t),
                    Some(t) => format!("/{}", t),
                    None => default_target,
                };
                if target.split('/').any(|part| part == "..") {
                    return Err(anyhow!(
                        "{} '{}' for service '{}' has an invalid target '{}'",
                        kind,
                        source,
                        svc_name,
                        target
                    ));
                }
                let parse_id = |value: Option<&str>, label: &str| -> Result<u32> {
                    match value {
                        None => Ok(0),
                        Some(v) => v.parse::<u32>().map_err(|_| {
                            anyhow!(
                                "{} '{}' for service '{}' has invalid {} '{}'",
                                kind,
                                source,
                                svc_name,
                                label,
                                v
                            )
                        }),
                    }
                };
                let mode = normalize_file_mode(entry.mode().unwrap_or(0o444));
                if mode > 0o7777 {
                    return Err(anyhow!(
                        "{} '{}' for service '{}' has invalid mode {:o}",
                        kind,
                        source,
                        svc_name,
                        mode
                    ));
                }
                out.push(ComposeFileMount {
                    target,
                    content,
                    uid: parse_id(entry.uid(), "uid")?,
                    gid: parse_id(entry.gid(), "gid")?,
                    mode,
                });
            }
        }
        Ok(out)
    }

    pub fn build_service_run_args(
        &self,
        svc_name: &str,
        svc: &ServiceConfig,
        container_name: &str,
        image_name: &str,
        detach: bool,
    ) -> Result<RunArgs> {
        let root_dir = self.compose_file_path.parent().unwrap_or(Path::new("."));
        let mut env_vec = Vec::new();
        if let Some(ef) = &svc.env_file {
            for (path_str, required) in ef.entries() {
                let p = root_dir.join(&path_str);
                match fs::read_to_string(&p) {
                    Ok(content) => {
                        for line in content.lines() {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                                env_vec.push(trimmed.to_string());
                            }
                        }
                    }
                    Err(e) => {
                        if required {
                            return Err(anyhow!("env file {} not found: {}", p.display(), e));
                        }
                    }
                }
            }
        }
        if let Some(env_entries) = &svc.environment {
            env_vec.extend(env_entries.to_vec());
        }
        let cmd_vec = svc
            .command
            .as_ref()
            .map(CommandOrList::to_vec)
            .transpose()?
            .unwrap_or_default();
        let port_vec = svc.ports.clone().unwrap_or_default();
        let mut vol_vec = Vec::new();
        let mut tmpfs_vec: Vec<String> = svc.tmpfs.as_ref().map(|t| t.paths()).unwrap_or_default();
        if let Some(vols) = &svc.volumes {
            for v in vols {
                // Long-syntax tmpfs volumes arrive as tmpfs:target[:opts]
                // from the config deserializer; route them to the tmpfs
                // run argument instead of a named volume called tmpfs.
                if let Some(rest) = v.strip_prefix("tmpfs:") {
                    tmpfs_vec.push(rest.to_string());
                    continue;
                }
                if let Some((src, dest)) = v.split_once(':') {
                    if !src.starts_with('/') && !src.starts_with('.') && !src.starts_with('~') {
                        vol_vec.push(format!("{}:{}", self.scoped_volume_name(src), dest));
                    } else if let Some(abs) = resolve_relative_bind_source(root_dir, src) {
                        vol_vec.push(format!("{}:{}", abs, dest));
                    } else {
                        vol_vec.push(v.clone());
                    }
                } else {
                    vol_vec.push(v.clone());
                }
            }
        }
        if let Some(deploy) = &svc.deploy {
            if let Some(res) = &deploy.resources {
                if let Some(reservations) = &res.reservations {
                    if let Some(devs) = &reservations.devices {
                        for d in devs {
                            for id in &d.device_ids {
                                for m in resolve_cdi_device_mounts(id) {
                                    if !vol_vec.contains(&m) {
                                        vol_vec.push(m);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let net_store = NetworkStore::new();
        let net_names = svc
            .networks
            .as_ref()
            .map(|n| n.network_names())
            .unwrap_or_default();
        let svc_net = if let Some(ref nm) = svc.network_mode {
            nm.clone()
        } else if let Some(first) = net_names.first() {
            self.scoped_network_name(first)
        } else {
            self.scoped_network_name("default")
        };

        let mut attached_nets = Vec::new();
        if svc.network_mode.is_none() {
            attached_nets.push(svc_net.clone());
            for net_name in &net_names {
                attached_nets.push(self.scoped_network_name(net_name));
            }
            if net_names.is_empty() {
                let default_net = self.scoped_network_name("default");
                if !attached_nets.contains(&default_net) {
                    attached_nets.push(default_net);
                }
            }
            attached_nets.sort();
            attached_nets.dedup();
        }

        let mut add_host = Vec::new();
        for anet in &attached_nets {
            if let Some(net) = net_store.find(anet) {
                for (_, ep) in &net.containers {
                    if !ep.ipv4_address.is_empty() {
                        add_host.push(format!("{}:{}", ep.container_name, ep.ipv4_address));
                        if ep.container_id != ep.container_name {
                            add_host.push(format!("{}:{}", ep.container_id, ep.ipv4_address));
                        }
                        for alias in &ep.aliases {
                            add_host.push(format!("{}:{}", alias, ep.ipv4_address));
                        }
                    }
                }
            }
        }
        add_host.sort();
        add_host.dedup();

        let mut ip_override = None;
        let mut ip6_override = None;
        let mut mac_override = svc.mac_address.clone();
        let mut aliases = vec![svc_name.to_string()];
        if let Some(nets_cfg) = &svc.networks {
            for net_name in &net_names {
                if let Some(ep_cfg) = nets_cfg.endpoint_config(net_name) {
                    if ip_override.is_none() && ep_cfg.ipv4_address.is_some() {
                        ip_override = ep_cfg.ipv4_address.clone();
                    }
                    if ip6_override.is_none() && ep_cfg.ipv6_address.is_some() {
                        ip6_override = ep_cfg.ipv6_address.clone();
                    }
                    if mac_override.is_none() && ep_cfg.mac_address.is_some() {
                        mac_override = ep_cfg.mac_address.clone();
                    }
                    for a in &ep_cfg.aliases {
                        if !aliases.contains(a) {
                            aliases.push(a.clone());
                        }
                    }
                }
            }
        }

        let labels_vec = svc.labels.as_ref().map(|l| l.to_vec()).unwrap_or_default();
        let security_opt_vec = svc.security_opt.clone().unwrap_or_default();
        let healthcheck_args = svc
            .healthcheck
            .as_ref()
            .and_then(|h| h.test.as_ref())
            .map(CommandOrList::to_vec)
            .transpose()?
            .unwrap_or_default();
        let no_healthcheck = svc.healthcheck.as_ref().is_some_and(|h| h.disable)
            || healthcheck_args.first().is_some_and(|s| s == "NONE");
        let health_cmd = if no_healthcheck || healthcheck_args.is_empty() {
            None
        } else {
            let mut args = healthcheck_args;
            if args.first().is_some_and(|s| s == "CMD" || s == "CMD-SHELL") {
                args.remove(0);
            }
            Some(args.join(" "))
        };
        // Keep the whole entrypoint list. RunArgs carries one string, and
        // the run path already accepts a JSON array there, so encode lists
        // with more than one element that way instead of dropping the rest.
        let entrypoint = svc
            .entrypoint
            .as_ref()
            .map(CommandOrList::to_vec)
            .transpose()?
            .and_then(|args| match args.len() {
                0 => None,
                1 => args.into_iter().next(),
                _ => serde_json::to_string(&args).ok(),
            });
        if let Some(extra) = &svc.extra_hosts {
            for host_entry in extra.to_vec() {
                if !add_host.contains(&host_entry) {
                    add_host.push(host_entry);
                }
            }
        }
        let compose_files = self.resolve_service_files(svc_name, svc, root_dir)?;
        // Replicas beyond the first get their container name as hostname so
        // they do not all claim the service name; the service alias still
        // resolves through the network.
        let replica_suffix = container_name
            .rsplit('-')
            .next()
            .and_then(|suffix| suffix.parse::<u32>().ok())
            .unwrap_or(1);
        let hostname = svc.hostname.clone().unwrap_or_else(|| {
            if replica_suffix > 1 {
                container_name.to_string()
            } else {
                svc_name.to_string()
            }
        });

        // Resource limits: deploy.resources.limits is the current form,
        // mem_limit and cpus are the legacy service fields. Either way
        // they must reach the container instead of being dropped.
        let deploy_limits = svc
            .deploy
            .as_ref()
            .and_then(|d| d.resources.as_ref())
            .and_then(|r| r.limits.as_ref());
        let deploy_reservations = svc
            .deploy
            .as_ref()
            .and_then(|d| d.resources.as_ref())
            .and_then(|r| r.reservations.as_ref());
        let memory = svc
            .mem_limit
            .as_ref()
            .and_then(yaml_scalar_string)
            .or_else(|| deploy_limits.and_then(|l| l.memory.clone()));
        let memory_reservation = deploy_reservations.and_then(|r| r.memory.clone());
        let cpus = svc.cpus.as_ref().and_then(yaml_scalar_string).or_else(|| {
            deploy_limits
                .and_then(|l| l.cpus.as_ref())
                .and_then(yaml_scalar_string)
        });
        let (log_driver, log_opt) = match &svc.logging {
            Some(logging) => (
                logging.driver.clone().map(|d| vec![d]).unwrap_or_default(),
                logging.options_vec(),
            ),
            None => (Vec::new(), Vec::new()),
        };
        let stop_timeout = svc
            .stop_grace_period
            .as_deref()
            .and_then(parse_compose_duration_secs);
        let pull = compose_pull_policy(svc.pull_policy.as_deref())?;

        Ok(RunArgs {
            registry_auth: Default::default(),
            interactive: svc.stdin_open.unwrap_or(false),
            tty: svc.tty.unwrap_or(false),
            detach,
            rm: false,
            rmi: false,
            name: Some(container_name.to_string()),
            replace: false,
            env: env_vec,
            unsetenv: Vec::new(),
            unsetenv_all: false,
            env_merge: Vec::new(),
            systemd: None,
            ports: port_vec,
            volumes: vol_vec,
            image_volume: None,
            memory,
            kernel_memory: None,
            labels: labels_vec,
            dns: svc.dns.as_ref().map(|d| d.paths()).unwrap_or_default(),
            cidfile: None,
            conmon_pidfile: None,
            cpus,
            pids_limit: None,
            rootless: true,
            restart: svc.restart.clone().unwrap_or_else(|| "no".to_string()),
            health_cmd,
            secret: Vec::new(),
            health_startup_cmd: None,
            health_startup_interval: None,
            health_startup_timeout: None,
            health_startup_retries: None,
            health_startup_success: None,
            health_max_log_count: None,
            health_max_log_size: None,
            health_log_destination: None,
            platform: None,
            privileged: svc.privileged.unwrap_or(false),
            network: svc_net,
            disable_content_trust: false,
            gpus: None,
            entrypoint,
            tz: Vec::new(),
            env_file: None,
            compose_files,
            user: svc.user.clone(),
            hostuser: Vec::new(),
            group_entry: Vec::new(),
            hostname: Some(hostname),
            no_hostname: false,
            add_host,
            shm_size: svc.shm_size.as_ref().and_then(yaml_scalar_string),
            cap_add: svc.cap_add.clone().unwrap_or_default(),
            cap_drop: svc.cap_drop.clone().unwrap_or_default(),
            read_only: svc.read_only.unwrap_or(false),
            http_proxy: false,
            read_only_tmpfs: None,
            init: svc.init.unwrap_or(false),
            tmpfs: tmpfs_vec,
            devices: svc.devices.clone().unwrap_or_default(),
            cdi_spec_dir: Vec::new(),
            security_opt: security_opt_vec,
            cpu_shares: None,
            cpuset_cpus: None,
            memory_swap: None,
            memory_reservation,
            dns_search: svc
                .dns_search
                .as_ref()
                .map(|d| d.paths())
                .unwrap_or_default(),
            dns_option: svc.dns_opt.clone().unwrap_or_default(),
            expose: svc.expose.clone().unwrap_or_default(),
            sysctl: svc.sysctls.as_ref().map(|s| s.to_vec()).unwrap_or_default(),
            stop_timeout,
            stop_signal: svc.stop_signal.clone(),
            annotations: Vec::new(),
            ulimits: svc
                .ulimits
                .as_ref()
                .map(|m| {
                    let mut out: Vec<String> =
                        m.iter().map(|(name, cfg)| cfg.to_cli(name)).collect();
                    out.sort();
                    out
                })
                .unwrap_or_default(),
            hooks_dir: None,
            conmon_syslog: false,
            ipc: None,
            pid: svc.pid.as_ref().and_then(|p| {
                let p = p.trim();
                if p.is_empty() {
                    None
                } else if let Some(service) = p.strip_prefix("service:") {
                    Some(format!("container:{}-{}-1", self.name, service.trim()))
                } else {
                    Some(p.to_string())
                }
            }),
            uts: None,
            userns: Vec::new(),
            uidmap: Vec::new(),
            gidmap: Vec::new(),
            cgroupns: None,
            cgroup_parent: None,
            isolation: None,
            cpu_count: None,
            cpu_percent: None,
            io_maxbandwidth: None,
            io_maxiops: None,
            publish_all: false,
            ip: ip_override,
            ip6: ip6_override,
            mac_address: mac_override,
            link: Vec::new(),
            network_alias: aliases,
            mount: Vec::new(),
            health_interval: svc.healthcheck.as_ref().and_then(|h| h.interval.clone()),
            health_timeout: svc.healthcheck.as_ref().and_then(|h| h.timeout.clone()),
            health_retries: svc.healthcheck.as_ref().and_then(|h| h.retries),
            health_start_period: svc
                .healthcheck
                .as_ref()
                .and_then(|h| h.start_period.clone()),
            health_on_failure: None,
            health_start_interval: None,
            no_healthcheck,
            attach: Vec::new(),
            preserve_fds: None,
            preserve_fd: Vec::new(),
            sdnotify: None,
            cgroups: None,
            pod_id_file: None,
            pull,
            quiet: false,
            log_driver,
            log_opt,
            oom_kill_disable: false,
            oom_score_adj: None,
            group_add: Vec::new(),
            label_file: None,
            umask: None,
            domainname: svc.domainname.clone(),
            detach_keys: None,
            blkio_weight: None,
            blkio_weight_device: Vec::new(),
            cpu_period: None,
            cpu_quota: None,
            cpu_rt_period: None,
            cpu_rt_runtime: None,
            cpuset_mems: None,
            device_cgroup_rule: Vec::new(),
            device_read_bps: Vec::new(),
            device_read_iops: Vec::new(),
            device_write_bps: Vec::new(),
            device_write_iops: Vec::new(),
            link_local_ip: Vec::new(),
            memory_swappiness: None,
            cgroup_conf: Vec::new(),
            runtime: None,
            sig_proxy: true,
            storage_opt: Vec::new(),
            use_api_socket: false,
            volume_driver: None,
            volumes_from: Vec::new(),
            workdir: svc.working_dir.clone(),
            pod: None,
            rootfs: None,
            default_mounts_file: None,
            init_ctr: None,
            timeout: None,
            image: image_name.to_string(),
            command: cmd_vec,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn project_from(yaml: &str, dir: &Path) -> ComposeProject {
        let mut project = ComposeProject::from_str(yaml, "argtest").unwrap();
        project.compose_file_path = dir.join("compose.yaml");
        project
    }

    #[test]
    fn resolve_relative_bind_source_cases() {
        let root = Path::new("/srv/proj/app");
        let r = |s| resolve_relative_bind_source(root, s);
        assert_eq!(r("../data").as_deref(), Some("/srv/proj/data"));
        assert_eq!(r("../../data").as_deref(), Some("/srv/data"));
        assert_eq!(r("./data").as_deref(), Some("/srv/proj/app/data"));
        assert_eq!(r("./a/../b").as_deref(), Some("/srv/proj/app/b"));
        assert_eq!(r(".").as_deref(), Some("/srv/proj/app"));
        assert_eq!(r("..").as_deref(), Some("/srv/proj"));
        assert_eq!(r("../my..data").as_deref(), Some("/srv/proj/my..data"));
        assert_eq!(r(".hidden").as_deref(), Some("/srv/proj/app/.hidden"));
        assert_eq!(r("..data").as_deref(), Some("/srv/proj/app/..data"));
        assert_eq!(r("../../../../../x").as_deref(), Some("/x"));
        assert_eq!(r("/abs/../x"), None);
        assert_eq!(r("named"), None);
        assert_eq!(r("~/x"), None);
        let rel = resolve_relative_bind_source(Path::new("a"), "../b").unwrap();
        assert_eq!(Path::new(&rel), std::env::current_dir().unwrap().join("b"));
    }

    #[test]
    fn relative_bind_volumes_resolve_against_project_dir() {
        let dir = tempfile::tempdir().unwrap();
        let proj_dir = dir.path().join("proj");
        let yaml = r#"
services:
  app:
    image: alpine:latest
    volumes:
      - ../data:/data
      - ./local:/local:ro
      - /abs/path:/abs
      - named:/n
"#;
        let project = project_from(yaml, &proj_dir);
        let svc = &project.compose.services["app"];
        let args = project
            .build_service_run_args("app", svc, "argtest-app-1", "alpine:latest", true)
            .unwrap();
        assert_eq!(
            args.volumes[0],
            format!("{}:/data", dir.path().join("data").display())
        );
        assert_eq!(
            args.volumes[1],
            format!("{}:/local:ro", proj_dir.join("local").display())
        );
        assert_eq!(args.volumes[2], "/abs/path:/abs");
        assert_eq!(
            args.volumes[3],
            format!("{}:/n", project.scoped_volume_name("named"))
        );
    }

    #[test]
    fn entrypoint_list_working_dir_user_extra_hosts_reach_run_args() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
services:
  app:
    image: alpine:latest
    entrypoint: ["sh", "-c"]
    command: ["echo hi"]
    working_dir: /tmp
    user: "1000"
    extra_hosts:
      - "myhost:10.99.88.77"
"#;
        let project = project_from(yaml, dir.path());
        let svc = &project.compose.services["app"];
        let args = project
            .build_service_run_args("app", svc, "argtest-app-1", "alpine:latest", true)
            .unwrap();
        assert_eq!(args.entrypoint.as_deref(), Some(r#"["sh","-c"]"#));
        assert_eq!(args.command, vec!["echo hi".to_string()]);
        assert_eq!(args.workdir.as_deref(), Some("/tmp"));
        assert_eq!(args.user.as_deref(), Some("1000"));
        assert!(args.add_host.contains(&"myhost:10.99.88.77".to_string()));
    }

    #[test]
    fn read_only_dns_expose_caps_reach_run_args() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = r#"
services:
  app:
    image: alpine:latest
    read_only: true
    dns: 8.8.8.8
    expose:
      - "9090"
    cap_add: [NET_ADMIN]
    cap_drop: [MKNOD]
"#;
        let project = project_from(yaml, dir.path());
        let svc = &project.compose.services["app"];
        let args = project
            .build_service_run_args("app", svc, "argtest-app-1", "alpine:latest", true)
            .unwrap();
        assert!(args.read_only);
        assert_eq!(args.dns, vec!["8.8.8.8".to_string()]);
        assert_eq!(args.expose, vec!["9090".to_string()]);
        assert_eq!(args.cap_add, vec!["NET_ADMIN".to_string()]);
        assert_eq!(args.cap_drop, vec!["MKNOD".to_string()]);
    }

    #[test]
    fn secrets_and_configs_resolve_to_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("mysecret.txt"), "s3cr3t\n").unwrap();
        fs::write(dir.path().join("myconfig.txt"), "cfg=1\n").unwrap();
        let yaml = r#"
services:
  app:
    image: alpine:latest
    secrets: [mysecret]
    configs:
      - source: myconfig
        target: /etc/app/config.txt
        mode: 0400
secrets:
  mysecret:
    file: ./mysecret.txt
configs:
  myconfig:
    file: ./myconfig.txt
"#;
        let project = project_from(yaml, dir.path());
        let svc = &project.compose.services["app"];
        let args = project
            .build_service_run_args("app", svc, "argtest-app-1", "alpine:latest", true)
            .unwrap();
        assert_eq!(args.compose_files.len(), 2);
        let secret_file = &args.compose_files[0];
        assert_eq!(secret_file.target, "/run/secrets/mysecret");
        assert_eq!(secret_file.content, b"s3cr3t\n");
        let config_file = &args.compose_files[1];
        assert_eq!(config_file.target, "/etc/app/config.txt");
        assert_eq!(config_file.content, b"cfg=1\n");
        assert_eq!(config_file.mode, 0o400);
        let _ = PathBuf::new();
    }

    #[test]
    fn missing_secret_definition_and_file_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        let yaml = "services:\n  app:\n    image: alpine\n    secrets: [nope]\n";
        let project = project_from(yaml, dir.path());
        let svc = &project.compose.services["app"];
        let err = project
            .build_service_run_args("app", svc, "argtest-app-1", "alpine:latest", true)
            .unwrap_err();
        assert!(err.to_string().contains("undefined secret"), "{err}");

        let yaml = "services:\n  app:\n    image: alpine\n    secrets: [s1]\nsecrets:\n  s1:\n    file: ./missing.txt\n";
        let project = project_from(yaml, dir.path());
        let svc = &project.compose.services["app"];
        let err = project
            .build_service_run_args("app", svc, "argtest-app-1", "alpine:latest", true)
            .unwrap_err();
        assert!(format!("{err:#}").contains("missing.txt"), "{err:#}");
    }

    #[test]
    fn pull_policy_maps_and_validates() {
        assert_eq!(compose_pull_policy(None).unwrap(), None);
        assert_eq!(
            compose_pull_policy(Some("never")).unwrap().as_deref(),
            Some("never")
        );
        assert_eq!(
            compose_pull_policy(Some("always")).unwrap().as_deref(),
            Some("always")
        );
        assert_eq!(
            compose_pull_policy(Some("missing")).unwrap().as_deref(),
            Some("missing")
        );
        assert!(compose_pull_policy(Some("bogus")).is_err());
        let dir = tempfile::tempdir().unwrap();
        let yaml = "services:\n  app:\n    image: alpine:latest\n    pull_policy: never\n";
        let project = project_from(yaml, dir.path());
        let svc = &project.compose.services["app"];
        let args = project
            .build_service_run_args("app", svc, "argtest-app-1", "alpine:latest", true)
            .unwrap();
        assert_eq!(args.pull.as_deref(), Some("never"));
    }
}
