#[path = "common/blackbox.rs"]
mod blackbox;

use blackbox::*;

#[cfg(unix)]
#[test]
fn qa_runner_preserves_binary_path_and_arguments() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("boxr ' fake");
    let log = dir.path().join("arguments");
    std::fs::write(
        &binary,
        "#!/bin/sh\nprintf '%s\\n' '---' \"$@\" >> \"$ARG_LOG\"\n\
         if [ \"$1\" = ps ]; then exit 0; fi\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let source = std::env::var_os("BOXR_CI_SOURCE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into());
    let output = Command::new("bash")
        .arg(source.join("scripts/run_blackbox_qa.sh"))
        .args([
            "-b",
            binary.to_str().unwrap(),
            "--no-rust",
            "-s",
            "negative",
        ])
        .env("ARG_LOG", &log)
        .env("HOME", dir.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let arguments = std::fs::read_to_string(log).unwrap();
    assert!(arguments.contains("---\nrun\n--rm\n-v\na:b:c:d\nalpine\ntrue\n"));
    assert!(arguments.contains("---\nrun\n--rm\n--dns\nnot_an_ip\nalpine\ntrue\n"));
}

#[cfg(unix)]
#[test]
fn qa_runner_remote_preserves_arguments_without_global_cleanup() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let ssh = dir.path().join("ssh");
    let log = dir.path().join("commands");
    std::fs::write(
        &ssh,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$SSH_LOG\"\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap()
    );
    let source = std::env::var_os("BOXR_CI_SOURCE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into());
    let output = Command::new("bash")
        .arg(source.join("scripts/run_blackbox_qa.sh"))
        .args(["--remote", "fake-host", "--no-rust", "-s", "negative"])
        .env("SSH_LOG", &log)
        .env("HOME", dir.path())
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let commands = std::fs::read_to_string(log).unwrap();
    assert_eq!(commands.lines().count(), 8);
    assert!(commands.contains("'docker' 'run' '--rm' '-v' 'a:b:c:d' 'alpine' 'true'"));
    assert!(!commands.contains("'ps'"));
}

#[cfg(unix)]
#[test]
fn qa_runner_preserves_container_shell_arguments() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("boxr");
    let log = dir.path().join("arguments");
    std::fs::write(
        &binary,
        "#!/bin/sh\nprintf '%s\\n' '---' \"$@\" >> \"$ARG_LOG\"\n\
         printf 'Client ok 1777 8 shm-ok\\n'\n",
    )
    .unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let source = std::env::var_os("BOXR_CI_SOURCE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into());
    let output = Command::new("bash")
        .arg(source.join("scripts/run_blackbox_qa.sh"))
        .args(["-b", binary.to_str().unwrap(), "--no-rust", "-s", "runtime"])
        .env("ARG_LOG", &log)
        .env("HOME", dir.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let arguments = std::fs::read_to_string(log).unwrap();
    assert!(arguments.contains("sh\n-c\necho ok > /tmp/t && cat /tmp/t\n"));
    assert!(arguments.contains("sh\n-c\necho ok > /data/f && cat /data/f\n"));
}

#[cfg(target_os = "linux")]
#[test]
fn bats_wrapper_preserves_empty_format_and_other_arguments() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let cache = dir.path().join("cache");
    let podman = cache.join("podman");
    let fake_bin = dir.path().join("bin");
    std::fs::create_dir_all(podman.join(".git")).unwrap();
    std::fs::create_dir_all(podman.join("test/system")).unwrap();
    std::fs::create_dir_all(podman.join("hack")).unwrap();
    std::fs::create_dir_all(&fake_bin).unwrap();
    let write_executable = |path: &std::path::Path, content: &str| {
        std::fs::write(path, content).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let boxr = fake_bin.join("boxr with spaces");
    let log = dir.path().join("arguments");
    write_executable(
        &boxr,
        "#!/bin/sh\nprintf '%s\\n' '---' \"$@\" >> \"$ARG_LOG\"\n",
    );
    write_executable(&fake_bin.join("bats"), "#!/bin/sh\nexit 0\n");
    write_executable(
        &podman.join("hack/bats"),
        "#!/bin/sh\n\"$PODMAN\" tag --format '' 'image with spaces'\n",
    );
    let path = format!("{}:{}", fake_bin.display(), std::env::var("PATH").unwrap());
    let source = std::env::var_os("BOXR_CI_SOURCE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_MANIFEST_DIR").into());
    let output = Command::new("bash")
        .arg(source.join("scripts/run_podman_bats_conformance.sh"))
        .env("BOXR_BIN", &boxr)
        .env("ARG_LOG", &log)
        .env("PODMAN_BATS_CACHE", &cache)
        .env("RESULTS_DIR", dir.path().join("results"))
        .env("PODMAN_BATS_PATTERN", "015-help")
        .env("TMPDIR", dir.path())
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let arguments = std::fs::read_to_string(log).unwrap();
    assert!(arguments.contains("---\ntag\n--format\n__EMPTY_FORMAT__\nimage with spaces\n"));
}

#[test]
fn test_i_missing_image() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    run_boxr_fail(
        &home,
        &[
            "run",
            "--rm",
            "nosuch/image:definitely-missing-xyz",
            "echo",
            "hi",
        ],
    );
}

#[test]
fn test_i_malformed_port() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    pull_if_needed(&home, "alpine:latest");
    run_boxr_fail(&home, &["run", "--rm", "-p", "70000:80", "alpine", "true"]);
}

#[test]
fn test_i_malformed_volume() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    pull_if_needed(&home, "alpine:latest");
    run_boxr_fail(&home, &["run", "--rm", "-v", "a:b:c:d", "alpine", "true"]);
}

#[test]
fn test_i_nonexistent_container_exec() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    run_boxr_fail(&home, &["exec", "bb-nonexistent-container-xyz", "true"]);
}

#[test]
fn test_i_invalid_dns() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    pull_if_needed(&home, "alpine:latest");
    run_boxr_fail(
        &home,
        &["run", "--rm", "--dns", "not_an_ip", "alpine", "true"],
    );
}

#[test]
fn test_i_duplicate_container_name() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    pull_if_needed(&home, "alpine:latest");
    let name = format!("bb-dup-name-{}", rand_suffix());
    run_boxr_ok(
        &home,
        &["run", "-d", "--name", &name, "alpine", "sleep", "60"],
    );
    run_boxr_fail(
        &home,
        &["run", "-d", "--name", &name, "alpine", "sleep", "60"],
    );
    cleanup_container(&home, &name);
}

#[test]
fn test_i_compose_cycle_fails() {
    if !blackbox::netns_available() {
        eprintln!("SKIPPED: network namespaces not permitted in this environment");
        return;
    }
    let (_guard, home) = isolated_home();
    let fixture = fixture_path("tests/fixtures/compose/cycle.yml");
    let out = run_boxr(
        &home,
        &["compose", "-f", fixture.to_str().unwrap(), "up", "-d"],
    );
    let _ = run_boxr(
        &home,
        &["compose", "-f", fixture.to_str().unwrap(), "down", "-v"],
    );
    assert!(!out.status.success(), "circular depends_on should fail");
}
