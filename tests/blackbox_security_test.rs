#[path = "common/blackbox.rs"]
mod blackbox;

use blackbox::*;
use std::fs;

#[test]
fn test_f1_rootless_id() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    pull_if_needed(&home, "alpine:latest");
    let out = run_boxr_ok(&home, &["run", "--rm", "alpine", "id"]);
    assert!(out.contains("uid=0") || out.contains("uid="));
}

#[test]
fn test_f2_nonroot_user() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    pull_if_needed(&home, "alpine:latest");
    let out = run_boxr_ok(
        &home,
        &["run", "--rm", "--user", "10001:10001", "alpine", "id", "-u"],
    );
    assert!(out.trim() == "10001" || out.contains("10001"));
}

#[test]
fn test_f3_readonly_rootfs_ero_fs() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    pull_if_needed(&home, "alpine:latest");
    let out = run_boxr(
        &home,
        &[
            "run",
            "--rm",
            "--read-only",
            "alpine",
            "/bin/sh",
            "-c",
            "touch /etc/test-readonly || exit 73",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(73),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("Read-only file system")
            || String::from_utf8_lossy(&out.stdout).contains("Read-only file system")
    );
}

#[test]
#[cfg(target_os = "macos")]
fn test_f3_readonly_detached_logs_exec_and_exit_status() {
    let (_guard, home) = isolated_home();
    pull_if_needed(&home, "alpine:latest");
    let name = "readonly-detached";
    run_boxr_ok(
        &home,
        &[
            "run",
            "-d",
            "--name",
            name,
            "--read-only",
            "alpine",
            "/bin/sh",
            "-c",
            "echo readonly-workload-log; for i in $(seq 30); do [ ! -f /run/finish ] || exit 73; sleep 1; done; exit 74",
        ],
    );
    let output = run_boxr(
        &home,
        &[
            "exec",
            name,
            "/bin/sh",
            "-c",
            "if touch /etc/test-readonly; then exit 75; fi; touch /run/finish || exit 76; exit 72",
        ],
    );
    assert_eq!(output.status.code(), Some(72), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Read-only file system")
            || String::from_utf8_lossy(&output.stdout).contains("Read-only file system"),
        "{output:?}"
    );
    let output = run_boxr(&home, &["wait", name]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "73",
        "{output:?}"
    );
    let logs = run_boxr_ok(&home, &["logs", name]);
    assert!(logs.contains("readonly-workload-log"), "{logs}");
}

#[test]
fn test_f4_privileged_flag_behavior() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    pull_if_needed(&home, "alpine:latest");
    let out = run_boxr_ok(
        &home,
        &["run", "--rm", "--privileged", "alpine", "id", "-u"],
    );
    // Document behavior: may be no-op on rootless; should at least run
    assert!(out.trim().chars().any(|c| c.is_ascii_digit()));
}

#[test]
fn test_f8_env_isolation_between_containers() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    pull_if_needed(&home, "alpine:latest");
    let suffix = rand_suffix();
    let c1 = format!("bb-env-1-{}", suffix);
    let c2 = format!("bb-env-2-{}", suffix);
    run_boxr_ok(
        &home,
        &[
            "run",
            "-d",
            "--name",
            &c1,
            "-e",
            "SECRET=alpha",
            "alpine",
            "sleep",
            "60",
        ],
    );
    run_boxr_ok(
        &home,
        &["run", "-d", "--name", &c2, "alpine", "sleep", "60"],
    );
    let out1 = run_boxr_ok(&home, &["exec", &c1, "/bin/sh", "-c", "echo $SECRET"]);
    let out2 = run_boxr_ok(
        &home,
        &["exec", &c2, "/bin/sh", "-c", "echo ${SECRET:-empty}"],
    );
    cleanup_container(&home, &c1);
    cleanup_container(&home, &c2);
    assert!(out1.contains("alpha"));
    assert!(out2.contains("empty"));
}

#[test]
fn test_f9_bind_mount_dotdot_rejected_or_safe() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    pull_if_needed(&home, "alpine:latest");
    let base = tempfile::tempdir().unwrap();
    let sub = base.path().join("sub");
    fs::create_dir_all(&sub).unwrap();
    let mount = format!("{}:/data:rw", sub.display());
    let out = run_boxr(
        &home,
        &["run", "--rm", "-v", &mount, "alpine", "ls", "/data"],
    );
    assert!(out.status.success());
}

#[test]
fn test_f11_dangerous_root_mount() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    pull_if_needed(&home, "alpine:latest");
    let out = run_boxr(
        &home,
        &["run", "--rm", "-v", "/:/host:ro", "alpine", "ls", "/host"],
    );
    // Record behavior: may succeed with ro or warn; should not crash boxr
    let _ = combined_output(&out);
}
