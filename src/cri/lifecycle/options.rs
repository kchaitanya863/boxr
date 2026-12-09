use super::*;
use crate::cli::RunArgs;

pub(super) fn sandbox_args(config: &PodSandboxConfig, args: &mut RunArgs) -> Result<(), Status> {
    if let Some(linux) = &config.linux {
        if let Some(security) = &linux.security_context {
            if security.privileged || security.selinux_options.is_some() {
                return Err(Status::unimplemented(
                    "requested sandbox security context is unsupported",
                ));
            }
            if let Some(options) = &security.namespace_options {
                if ![NamespaceMode::Pod as i32, NamespaceMode::Node as i32].contains(&options.ipc)
                    || ![
                        NamespaceMode::Pod as i32,
                        NamespaceMode::Container as i32,
                        NamespaceMode::Node as i32,
                    ]
                    .contains(&options.pid)
                    || !options.target_id.is_empty()
                {
                    return Err(Status::unimplemented(
                        "requested sandbox namespace mode is unsupported",
                    ));
                }
                validate_user_namespace(options.userns_options.as_ref())?;
            }
            args.user = user(
                security.run_as_user.as_ref(),
                security.run_as_group.as_ref(),
                "",
            )?;
            args.group_add = groups(&security.supplemental_groups)?;
            validate_group_policy(security.supplemental_groups_policy)?;
            args.read_only = security.readonly_rootfs;
            profiles(
                args,
                security.seccomp.as_ref(),
                &security.seccomp_profile_path,
                security.apparmor.as_ref(),
                "",
            )?;
        }
    }
    for port in &config.port_mappings {
        if !(1..=65535).contains(&port.container_port) || !(0..=65535).contains(&port.host_port) {
            return Err(Status::invalid_argument(
                "port mappings require a valid container port and optional host port",
            ));
        }
        let protocol = match Protocol::try_from(port.protocol) {
            Ok(Protocol::Tcp) => "tcp",
            Ok(Protocol::Udp) => "udp",
            _ => {
                return Err(Status::unimplemented(
                    "port mapping protocol is unsupported",
                ));
            }
        };
        let host = if port.host_ip.is_empty() {
            "0.0.0.0"
        } else {
            &port.host_ip
        };
        host.parse::<std::net::Ipv4Addr>()
            .map_err(|_| Status::invalid_argument("port mappings require an IPv4 host address"))?;
        if port.host_port == 0 {
            continue;
        }
        args.ports.push(format!(
            "{host}:{}:{}/{protocol}",
            port.host_port, port.container_port
        ));
    }
    Ok(())
}

pub(super) fn container_args(config: &ContainerConfig, args: &mut RunArgs) -> Result<(), Status> {
    for mount in &config.mounts {
        if mount.image.is_some()
            || !mount.image_sub_path.is_empty()
            || !mount.uid_mappings.is_empty()
            || !mount.gid_mappings.is_empty()
            || !mount.mount_options.is_empty()
        {
            return Err(Status::unimplemented(
                "requested image, ID-mapped, or custom mount options are unsupported",
            ));
        }
        if !Path::new(&mount.host_path).is_absolute()
            || !Path::new(&mount.container_path).is_absolute()
        {
            return Err(Status::invalid_argument("mount paths must be absolute"));
        }
        fs::metadata(&mount.host_path)
            .map_err(|error| Status::invalid_argument(format!("reading mount source: {error}")))?;
    }
    if let Some(linux) = &config.linux {
        if let Some(resources) = &linux.resources {
            if !(-1000..=1000).contains(&resources.oom_score_adj) {
                return Err(Status::invalid_argument(
                    "OOM score adjustment must be between -1000 and 1000",
                ));
            }
            if resources.oom_score_adj < 0 {
                return Err(Status::unimplemented(
                    "negative OOM score adjustments require host privileges",
                ));
            }
            args.oom_score_adj = Some(resources.oom_score_adj as i32);
        }
        if let Some(security) = &linux.security_context {
            args.user = user(
                security.run_as_user.as_ref(),
                security.run_as_group.as_ref(),
                &security.run_as_username,
            )?;
            args.group_add = groups(&security.supplemental_groups)?;
            validate_group_policy(security.supplemental_groups_policy)?;
            if security
                .capabilities
                .as_ref()
                .is_some_and(|caps| !caps.add_ambient_capabilities.is_empty())
            {
                return Err(Status::unimplemented(
                    "ambient capabilities are unsupported",
                ));
            }
            validate_system_paths(security)?;
            if security
                .masked_paths
                .iter()
                .any(|path| path == "/proc/asound")
            {
                args.security_opt.push("mask=/proc/asound".into());
            }
            profiles(
                args,
                security.seccomp.as_ref(),
                &security.seccomp_profile_path,
                security.apparmor.as_ref(),
                &security.apparmor_profile,
            )?;
        }
    }
    if config.stop_signal != Signal::RuntimeDefault as i32 {
        let signal = Signal::try_from(config.stop_signal)
            .map_err(|_| Status::invalid_argument("invalid stop signal"))?;
        args.stop_signal = Some(signal.as_str_name().trim_start_matches("SIGNAL_").into());
    }
    Ok(())
}

pub(super) fn namespaces(
    args: &mut RunArgs,
    state: &State,
    sandbox_id: &str,
    sandbox: &PodSandboxConfig,
    config: &ContainerConfig,
) -> Result<(), Status> {
    let sandbox_options = sandbox
        .linux
        .as_ref()
        .and_then(|linux| linux.security_context.as_ref())
        .and_then(|security| security.namespace_options.as_ref());
    let override_options = config
        .linux
        .as_ref()
        .and_then(|linux| linux.security_context.as_ref())
        .and_then(|security| security.namespace_options.as_ref());
    let options = override_options
        .or(sandbox_options)
        .cloned()
        .unwrap_or_default();
    validate_user_namespace(options.userns_options.as_ref())?;
    for (mode, network) in [(options.network, true), (options.ipc, false)] {
        let value = match NamespaceMode::try_from(mode) {
            Ok(NamespaceMode::Pod) => format!("container:{sandbox_id}"),
            Ok(NamespaceMode::Node) => "host".into(),
            _ => {
                return Err(Status::invalid_argument(
                    "invalid network or IPC namespace mode",
                ));
            }
        };
        if network {
            args.network = value;
        } else {
            args.ipc = Some(value);
        }
    }
    args.pid = match NamespaceMode::try_from(options.pid) {
        Ok(NamespaceMode::Pod) => Some(format!("container:{sandbox_id}")),
        Ok(NamespaceMode::Node) => Some("host".into()),
        Ok(NamespaceMode::Container) => None,
        Ok(NamespaceMode::Target) => {
            let target = state
                .containers
                .get(&options.target_id)
                .filter(|target| target.sandbox_id == sandbox_id)
                .ok_or_else(|| {
                    Status::invalid_argument("PID namespace target is not in this sandbox")
                })?;
            if !target
                .process
                .as_ref()
                .map(Process::running)
                .transpose()
                .map_err(internal)?
                .unwrap_or(false)
            {
                return Err(Status::failed_precondition(
                    "PID namespace target is not running",
                ));
            }
            Some(format!("container:{}", target.id))
        }
        Err(_) => return Err(Status::invalid_argument("invalid PID namespace mode")),
    };
    if options.pid != NamespaceMode::Target as i32 && !options.target_id.is_empty() {
        return Err(Status::invalid_argument(
            "namespace target requires TARGET PID mode",
        ));
    }
    Ok(())
}

fn validate_system_paths(security: &LinuxContainerSecurityContext) -> Result<(), Status> {
    const MASKED: &[&str] = &[
        "/proc/acpi",
        "/proc/asound",
        "/proc/interrupts",
        "/proc/kcore",
        "/proc/keys",
        "/proc/latency_stats",
        "/proc/sched_debug",
        "/proc/scsi",
        "/proc/timer_list",
        "/proc/timer_stats",
        "/sys/devices/virtual/powercap",
        "/sys/firmware",
    ];
    const READ_ONLY: &[&str] = &[
        "/proc/asound",
        "/proc/bus",
        "/proc/fs",
        "/proc/irq",
        "/proc/sys",
        "/proc/sysrq-trigger",
    ];
    if security.masked_paths.iter().any(|path| {
        !MASKED.contains(&path.as_str())
            && !path
                .strip_prefix("/sys/devices/system/cpu/cpu")
                .and_then(|tail| tail.strip_suffix("/thermal_throttle"))
                .is_some_and(|cpu| {
                    !cpu.is_empty()
                        && cpu.bytes().all(|byte| byte.is_ascii_digit())
                        && Path::new(path).exists()
                })
    }) || security
        .readonly_paths
        .iter()
        .any(|path| !READ_ONLY.contains(&path.as_str()))
    {
        return Err(Status::unimplemented(
            "custom system path protections are unsupported",
        ));
    }
    Ok(())
}

fn validate_user_namespace(options: Option<&UserNamespace>) -> Result<(), Status> {
    // Kubelet sends NODE when no Kubernetes-managed user namespace was requested.
    // Boxr still applies its own rootless user-namespace isolation.
    if options.is_some_and(|options| {
        options.mode != NamespaceMode::Node as i32
            || !options.uids.is_empty()
            || !options.gids.is_empty()
    }) {
        return Err(Status::unimplemented(
            "Kubernetes-managed user namespaces are unsupported",
        ));
    }
    Ok(())
}

fn user(
    uid: Option<&Int64Value>,
    gid: Option<&Int64Value>,
    name: &str,
) -> Result<Option<String>, Status> {
    if (uid.is_some() && !name.is_empty()) || (gid.is_some() && uid.is_none() && name.is_empty()) {
        return Err(Status::invalid_argument(
            "invalid UID, username, and GID combination",
        ));
    }
    let uid = uid
        .map(|uid| u32::try_from(uid.value))
        .transpose()
        .map_err(|_| Status::invalid_argument("UID is outside the supported range"))?;
    let gid = gid
        .map(|gid| u32::try_from(gid.value))
        .transpose()
        .map_err(|_| Status::invalid_argument("GID is outside the supported range"))?;
    if name.contains([':', '\0']) {
        return Err(Status::invalid_argument("invalid user name"));
    }
    let user = uid
        .map(|uid| uid.to_string())
        .or_else(|| (!name.is_empty()).then(|| name.to_owned()));
    Ok(user.map(|user| gid.map_or_else(|| user.clone(), |gid| format!("{user}:{gid}"))))
}

fn groups(values: &[i64]) -> Result<Vec<String>, Status> {
    values
        .iter()
        .map(|value| {
            u32::try_from(*value)
                .map(|value| value.to_string())
                .map_err(|_| {
                    Status::invalid_argument("supplemental GID is outside the supported range")
                })
        })
        .collect()
}

fn validate_group_policy(policy: i32) -> Result<(), Status> {
    SupplementalGroupsPolicy::try_from(policy)
        .map_err(|_| Status::invalid_argument("invalid supplemental groups policy"))?;
    if policy == SupplementalGroupsPolicy::Strict as i32 {
        return Err(Status::unimplemented(
            "strict supplemental groups policy is unsupported",
        ));
    }
    Ok(())
}

fn profiles(
    args: &mut RunArgs,
    seccomp: Option<&SecurityProfile>,
    legacy_seccomp: &str,
    apparmor: Option<&SecurityProfile>,
    legacy_apparmor: &str,
) -> Result<(), Status> {
    if apparmor.is_some_and(|profile| {
        profile.profile_type != security_profile::ProfileType::Unconfined as i32
            || !profile.localhost_ref.is_empty()
    }) || !["", "unconfined"].contains(&legacy_apparmor)
    {
        return Err(Status::unimplemented("AppArmor confinement is unsupported"));
    }
    let value = if let Some(profile) = seccomp {
        match security_profile::ProfileType::try_from(profile.profile_type) {
            Ok(security_profile::ProfileType::RuntimeDefault)
                if profile.localhost_ref.is_empty() =>
            {
                None
            }
            Ok(security_profile::ProfileType::Unconfined) if profile.localhost_ref.is_empty() => {
                Some("unconfined")
            }
            Ok(security_profile::ProfileType::Localhost)
                if Path::new(&profile.localhost_ref).is_absolute() =>
            {
                Some(profile.localhost_ref.as_str())
            }
            _ => return Err(Status::invalid_argument("invalid seccomp profile")),
        }
    } else {
        match legacy_seccomp {
            "runtime/default" => None,
            "" | "unconfined" => Some("unconfined"),
            path => Some(
                path.strip_prefix("localhost/")
                    .filter(|path| Path::new(path).is_absolute())
                    .ok_or_else(|| Status::invalid_argument("invalid seccomp profile path"))?,
            ),
        }
    };
    if let Some(value) = value {
        args.security_opt.push(format!("seccomp={value}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kubelet_system_paths_do_not_allow_arbitrary_mount_targets() {
        let mut security = LinuxContainerSecurityContext {
            masked_paths: vec!["/proc/asound".into(), "/sys/firmware".into()],
            readonly_paths: vec!["/proc/sys".into()],
            ..Default::default()
        };
        assert!(validate_system_paths(&security).is_ok());
        security.masked_paths.push("/proc/../etc".into());
        assert!(validate_system_paths(&security).is_err());
        security.masked_paths.pop();
        security.readonly_paths.push("/etc".into());
        assert!(validate_system_paths(&security).is_err());
    }

    #[test]
    fn kubelet_default_does_not_enable_kubernetes_managed_user_namespaces() {
        assert!(validate_user_namespace(None).is_ok());
        let mut options = UserNamespace {
            mode: NamespaceMode::Node as i32,
            ..Default::default()
        };
        assert!(validate_user_namespace(Some(&options)).is_ok());
        options.uids.push(Default::default());
        assert!(validate_user_namespace(Some(&options)).is_err());
        options.uids.clear();
        options.mode = NamespaceMode::Pod as i32;
        assert!(validate_user_namespace(Some(&options)).is_err());
    }

    #[test]
    fn zero_host_port_does_not_publish_a_host_listener() {
        let mut config = PodSandboxConfig {
            port_mappings: vec![PortMapping {
                container_port: 8080,
                host_port: 0,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut args = RunArgs::default();
        sandbox_args(&config, &mut args).unwrap();
        assert!(args.ports.is_empty());
        config.port_mappings[0].host_port = 18080;
        sandbox_args(&config, &mut args).unwrap();
        assert_eq!(args.ports, ["0.0.0.0:18080:8080/tcp"]);
        config.port_mappings[0].host_port = -1;
        assert_eq!(
            sandbox_args(&config, &mut RunArgs::default())
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
        config.port_mappings[0].host_port = 0;
        config.port_mappings[0].container_port = 0;
        assert_eq!(
            sandbox_args(&config, &mut RunArgs::default())
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
    }

    #[test]
    fn rejects_privileged_or_out_of_range_oom_adjustments() {
        let mut config = ContainerConfig {
            linux: Some(LinuxContainerConfig {
                resources: Some(LinuxContainerResources {
                    oom_score_adj: -1,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            container_args(&config, &mut RunArgs::default())
                .unwrap_err()
                .code(),
            tonic::Code::Unimplemented
        );
        config
            .linux
            .as_mut()
            .unwrap()
            .resources
            .as_mut()
            .unwrap()
            .oom_score_adj = 1001;
        assert_eq!(
            container_args(&config, &mut RunArgs::default())
                .unwrap_err()
                .code(),
            tonic::Code::InvalidArgument
        );
    }

    #[test]
    fn rejects_invalid_user_combinations_without_falling_back_to_root() {
        assert!(user(None, Some(&Int64Value { value: 1 }), "").is_err());
        assert!(user(Some(&Int64Value { value: 1 }), None, "root").is_err());
        assert!(user(Some(&Int64Value { value: i64::MAX }), None, "").is_err());
        assert!(groups(&[-1]).is_err());
        assert_eq!(
            user(None, Some(&Int64Value { value: 12 }), "nobody")
                .unwrap()
                .as_deref(),
            Some("nobody:12")
        );
    }

    #[test]
    fn default_pid_namespace_joins_pod_but_explicit_container_mode_does_not() {
        let mut args = RunArgs::default();
        let mut config = ContainerConfig::default();
        namespaces(
            &mut args,
            &State::default(),
            "sandbox",
            &PodSandboxConfig::default(),
            &config,
        )
        .unwrap();
        assert_eq!(args.pid.as_deref(), Some("container:sandbox"));
        config.linux = Some(LinuxContainerConfig {
            security_context: Some(LinuxContainerSecurityContext {
                namespace_options: Some(NamespaceOption {
                    pid: NamespaceMode::Container as i32,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        });
        namespaces(
            &mut args,
            &State::default(),
            "sandbox",
            &PodSandboxConfig::default(),
            &config,
        )
        .unwrap();
        assert!(args.pid.is_none());
        config
            .linux
            .as_mut()
            .unwrap()
            .security_context
            .as_mut()
            .unwrap()
            .namespace_options
            .as_mut()
            .unwrap()
            .pid = NamespaceMode::Target as i32;
        assert!(
            namespaces(
                &mut args,
                &State::default(),
                "sandbox",
                &PodSandboxConfig::default(),
                &config
            )
            .is_err()
        );
    }

    #[test]
    fn validates_seccomp_selection_and_rejects_unsupported_apparmor() {
        let mut args = RunArgs::default();
        let profile = SecurityProfile {
            profile_type: security_profile::ProfileType::Unconfined as i32,
            ..Default::default()
        };
        profiles(&mut args, Some(&profile), "", None, "").unwrap();
        assert!(
            args.security_opt
                .iter()
                .any(|value| value == "seccomp=unconfined")
        );
        let unsupported = SecurityProfile {
            profile_type: security_profile::ProfileType::Localhost as i32,
            localhost_ref: "profile".into(),
        };
        assert!(profiles(&mut args, None, "", Some(&unsupported), "").is_err());
        assert!(profiles(&mut args, Some(&unsupported), "", None, "").is_err());
    }
}
