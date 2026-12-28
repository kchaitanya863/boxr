use anyhow::Result;
use clap::Parser;
use std::path::Path;

mod sentry_reporting;

#[cfg(unix)]
fn trusted_preexec_hooks_dir(path: &Path) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_dir() {
        return None;
    }

    let canonical = path.canonicalize().ok()?;
    let euid = unsafe { libc::geteuid() };
    let mut current = canonical.as_path();
    loop {
        let metadata = std::fs::symlink_metadata(current).ok()?;
        let mode = metadata.permissions().mode();
        if !metadata.file_type().is_dir()
            || (metadata.uid() != 0 && metadata.uid() != euid)
            || ((mode & 0o022) != 0 && (mode & 0o1000) == 0)
        {
            return None;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent;
    }
    Some(canonical)
}

#[cfg(not(unix))]
fn trusted_preexec_hooks_dir(_path: &Path) -> Option<std::path::PathBuf> {
    None
}

#[cfg(unix)]
fn trusted_preexec_hook(path: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    let mode = metadata.permissions().mode();
    metadata.file_type().is_file()
        && (metadata.uid() == 0 || metadata.uid() == unsafe { libc::geteuid() })
        && (mode & 0o022) == 0
        && (mode & 0o111) != 0
        && (mode & 0o6000) == 0
}

#[cfg(not(unix))]
fn trusted_preexec_hook(_path: &Path) -> bool {
    false
}

#[cfg(all(test, unix))]
mod preexec_hook_tests {
    use super::{trusted_preexec_hook, trusted_preexec_hooks_dir};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn accepts_owned_non_writable_hook_paths() {
        let temp = tempfile::tempdir().unwrap();
        let hooks_dir = temp.path().join("hooks");
        fs::create_dir(&hooks_dir).unwrap();
        fs::set_permissions(&hooks_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let script = hooks_dir.join("hook");
        fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(trusted_preexec_hooks_dir(&hooks_dir).is_some());
        assert!(trusted_preexec_hook(&script));
    }

    #[test]
    fn rejects_writable_directories_and_symlinked_hooks() {
        let temp = tempfile::tempdir().unwrap();
        let hooks_dir = temp.path().join("hooks");
        fs::create_dir(&hooks_dir).unwrap();
        fs::set_permissions(&hooks_dir, fs::Permissions::from_mode(0o777)).unwrap();
        let script = hooks_dir.join("hook");
        fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o777)).unwrap();

        assert!(trusted_preexec_hooks_dir(&hooks_dir).is_none());
        assert!(!trusted_preexec_hook(&script));

        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let link = temp.path().join("linked-hook");
        symlink(&script, &link).unwrap();
        assert!(!trusted_preexec_hook(&link));
    }
}

fn main() -> Result<()> {
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    boxr::cli::record_inherited_fds();

    let sentry_guard = sentry_reporting::init();
    if sentry_reporting::run_test_event(sentry_guard.is_some()) {
        return Ok(());
    }
    let result = run_main();
    if result.is_err() && sentry_guard.is_some() {
        sentry_reporting::capture_error();
    }
    result
}

fn run_main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args
        .first()
        .is_some_and(|a| a.ends_with("/conmon") || a == "conmon")
        && args.get(1).is_some_and(|a| a == "--version" || a == "-v")
    {
        println!("conmon version 2.2.0");
        std::process::exit(0);
    }
    if args.len() > 1 {
        #[cfg(target_os = "linux")]
        if args[1] == "__internal-cri-cleanup" {
            let code = boxr::runtime::linux::run_cri_cleanup(&args[2..])?;
            std::process::exit(code);
        }
        #[cfg(target_os = "linux")]
        if args[1] == "__internal-cri-forward" {
            let code = boxr::runtime::linux::run_cri_forward(&args[2..])?;
            std::process::exit(code);
        }
        #[cfg(target_os = "linux")]
        if args[1] == "__internal-cri-exec" {
            let code = boxr::runtime::linux::run_cri_exec(&args[2..])?;
            std::process::exit(code);
        }
        if args[1] == "__internal-trampoline" {
            #[cfg(target_os = "linux")]
            {
                let code = boxr::runtime::linux::run_trampoline(&args[2..])?;
                std::process::exit(code);
            }
            #[cfg(not(target_os = "linux"))]
            {
                std::process::exit(0);
            }
        }
        if args[1] == "__internal-conmon-supervisor" {
            #[cfg(target_os = "linux")]
            {
                let code = boxr::runtime::linux::run_conmon_supervisor(&args[2..])?;
                std::process::exit(code);
            }
            #[cfg(not(target_os = "linux"))]
            {
                std::process::exit(0);
            }
        }
        if args[1] == "__internal-health-supervisor" {
            #[cfg(target_os = "linux")]
            {
                let bundle = std::path::Path::new(&args[2]);
                let code = boxr::health::supervisor::run_internal_health_supervisor(bundle)
                    .map(|_| 0)
                    .unwrap_or(1);
                std::process::exit(code);
            }
            #[cfg(not(target_os = "linux"))]
            {
                std::process::exit(0);
            }
        }
        if args[1] == "__internal-detached-wait" {
            #[cfg(target_os = "linux")]
            {
                let code = boxr::runtime::linux::run_detached_wait(&args[2..])?;
                std::process::exit(code);
            }
            #[cfg(not(target_os = "linux"))]
            {
                std::process::exit(0);
            }
        }
        if args[1] == "__internal-trampoline-exec" {
            #[cfg(target_os = "linux")]
            {
                let code = boxr::runtime::linux::run_trampoline_exec(&args[2..])?;
                std::process::exit(code);
            }
            #[cfg(not(target_os = "linux"))]
            {
                std::process::exit(0);
            }
        }
        if args[1] == "__internal-pause" {
            #[cfg(target_os = "linux")]
            {
                let code = boxr::runtime::linux::run_internal_pause(&args[2..])?;
                std::process::exit(code);
            }
            #[cfg(not(target_os = "linux"))]
            {
                std::process::exit(0);
            }
        }
        if args[1] == "__completeNoDesc" {
            let comp = &args[2..];
            if comp == ["--module"] {
                println!("--module\n:4");
                eprintln!("Completion ended with directive: ShellCompDirectiveNoFileComp");
                std::process::exit(0);
            }
            if comp == ["--module", ""] {
                let xdg = std::env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| {
                    format!("{}/.config", std::env::var("HOME").unwrap_or_default())
                });
                let mod_dir =
                    std::path::PathBuf::from(xdg).join("containers/containers.conf.modules");
                if let Ok(entries) = std::fs::read_dir(mod_dir) {
                    let mut names: Vec<String> = entries
                        .flatten()
                        .filter_map(|e| e.file_name().into_string().ok())
                        .collect();
                    names.sort();
                    for n in names {
                        println!("{}", n);
                    }
                }
                println!(":4");
                eprintln!("Completion ended with directive: ShellCompDirectiveNoFileComp");
                std::process::exit(0);
            }
        }
        if std::path::Path::new("/etc/containers/podman_preexec_hooks.txt").exists() {
            if let Ok(hooks_dir) = std::env::var("PODMAN_PREEXEC_HOOKS_DIR") {
                let hooks_dir = std::path::PathBuf::from(hooks_dir);
                if let Some(hooks_dir) = trusted_preexec_hooks_dir(&hooks_dir) {
                    if let Ok(entries) = std::fs::read_dir(&hooks_dir) {
                        let mut scripts: Vec<std::path::PathBuf> =
                            entries.flatten().map(|e| e.path()).collect();
                        scripts.sort();
                        for script in scripts {
                            if trusted_preexec_hook(&script) {
                                if let Ok(status) = std::process::Command::new(&script)
                                    .args(&args[1..])
                                    .status()
                                {
                                    if !status.success() {
                                        std::process::exit(status.code().unwrap_or(1));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let sub_idx = boxr::cli::podman_subcommand_index(&args);
        if args.get(sub_idx).map(String::as_str) == Some("unshare")
            && !args
                .iter()
                .any(|a| a == "__completeNoDesc" || a == "__complete")
        {
            let sub = &args[sub_idx + 1..];
            let wants_help = sub
                .iter()
                .take_while(|a| a.starts_with('-'))
                .any(|a| *a == "--help" || *a == "-h");
            if !wants_help {
                #[cfg(target_os = "linux")]
                {
                    let globals =
                        boxr::cli::podman_globals::parse_podman_global_options(&args[..=sub_idx]);
                    boxr::cli::podman_globals::set_podman_global_options(globals);
                    let noout = args[..=sub_idx].iter().any(|a| a == "--noout");
                    let code = boxr::runtime::linux::run_unshare_cli(sub, noout)?;
                    std::process::exit(code);
                }
            }
        }
        if args[1] == "__internal-port-forward" {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            let code = rt.block_on(async {
                let path = std::path::Path::new(&args[2]);
                boxr::network::rootless::run_port_forward_daemon(path).await
            });
            match code {
                Ok(_) => std::process::exit(0),
                Err(e) => {
                    eprintln!("Port forward daemon error: {:?}", e);
                    sentry_reporting::report_error();
                    std::process::exit(1);
                }
            }
        }
    }

    let handle = std::thread::Builder::new()
        .name("boxr-main".to_string())
        .stack_size(16 * 1024 * 1024)
        .spawn(move || -> Result<()> {
            boxr::cli::log_level::init_from_process_args();
            boxr::completions::cobra::try_handle_cobra_complete(&args);
            if boxr::compose::provider::try_run_external_compose_provider(&args) {
                unreachable!();
            }
            if boxr::cli::usage_errors::try_print_argv_help(&args) {
                unreachable!();
            }

            let rt = tokio::runtime::Builder::new_multi_thread()
                .thread_stack_size(16 * 1024 * 1024)
                .enable_all()
                .build()?;
            rt.block_on(async {
                let raw_argv: Vec<String> = std::env::args().collect();
                let argv: Vec<String> = boxr::cli::preprocess_argv(raw_argv);
                let cli = match boxr::cli::Cli::try_parse_from(&argv) {
                    Ok(c) => c,
                    Err(e) => {
                        boxr::cli::usage_errors::exit_on_clap_error(e, &argv);
                    }
                };
                let code = match boxr::run_cli(cli).await {
                    Ok(c) => c,
                    Err(e) => {
                        let msg = e.to_string();
                        eprintln!("Error: {}", msg);
                        if let Some(validation) =
                            e.downcast_ref::<boxr::cli::usage_errors::ValidationError>()
                        {
                            validation.emit_cli_diagnostics();
                            std::process::exit(validation.exit_code());
                        }
                        sentry_reporting::report_error();
                        if msg.contains(
                            "restart policy retries can only be specified with on-failure restart policy",
                        ) || msg.contains("Invalid restart policy")
                            || msg.contains("the --rm option conflicts with --restart")
                            || msg.contains("bad format for add-host:")
                            || msg.contains("invalid DNS server address:")
                            || msg.contains("conflicting port mappings for host port")
                        {
                            std::process::exit(125);
                        }
                        std::process::exit(1);
                    }
                };
                std::process::exit(code);
            })
        })?;
    match handle.join() {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}
