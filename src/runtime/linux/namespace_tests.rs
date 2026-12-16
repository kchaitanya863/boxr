use super::*;
use crate::oci::runtime::LinuxNamespace;

#[test]
fn missing_requested_namespace_is_an_error_not_an_isolation_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let mut spec = Spec::new_default(None, None, None);
    spec.linux
        .as_mut()
        .unwrap()
        .namespaces
        .push(LinuxNamespace {
            ns_type: "ipc".into(),
            path: Some(missing.to_string_lossy().into_owned()),
        });
    assert!(open_target_namespace_fds(dir.path(), &spec).is_err());
    assert!(apply_spec_namespace_joins(&spec, NamespaceJoinState::default()).is_err());
}

#[test]
fn invalid_namespace_fd_fails_the_requested_join() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("not-a-namespace");
    fs::write(&path, b"").unwrap();
    assert!(setns_file_path(path.to_str().unwrap(), "ipc", CloneFlags::CLONE_NEWIPC).is_err());
    let mut state = NamespaceJoinState::default();
    let file = fs::File::open(&path).unwrap();
    assert!(
        apply_spec_pid_namespace_join(
            &Spec::new_default(None, None, None),
            Some(&file),
            &mut state
        )
        .is_err()
    );
    assert!(!state.pid);
}

#[test]
fn missing_container_namespace_target_is_reported_before_fork() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = dir.path().join("containers/child");
    fs::create_dir_all(&bundle).unwrap();
    let mut spec = Spec::new_default(None, None, None);
    spec.annotations
        .get_or_insert_with(Default::default)
        .insert("boxr.network_container".into(), "nonexistent".into());
    let error = open_target_namespace_fds(&bundle, &spec).err().unwrap();
    assert!(error.to_string().contains("not found"));
}

#[test]
fn joining_the_current_namespace_needs_no_privilege() {
    setns_file_path("/proc/self/ns/ipc", "ipc", CloneFlags::CLONE_NEWIPC).unwrap();
}

#[test]
fn userns_rootfs_permissions_are_not_world_writable() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let bundle = temp.path().join("bundle");
    let rootfs = bundle.join("rootfs");
    fs::create_dir_all(&rootfs).unwrap();
    fs::set_permissions(&bundle, fs::Permissions::from_mode(0o777)).unwrap();
    fs::set_permissions(&rootfs, fs::Permissions::from_mode(0o777)).unwrap();

    for sub in ["etc", "dev", "proc", "sys", "run", "tmp", "var/tmp"] {
        let path = rootfs.join(sub);
        fs::create_dir_all(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o777)).unwrap();
    }
    let config_file = rootfs.join("etc/hosts");
    fs::write(&config_file, b"").unwrap();
    fs::set_permissions(&config_file, fs::Permissions::from_mode(0o666)).unwrap();

    restrict_userns_rootfs_permissions(&rootfs, &bundle).unwrap();

    let mode = |path: &std::path::Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode(&bundle), 0o755);
    assert_eq!(mode(&rootfs), 0o755);
    assert_eq!(mode(&rootfs.join("etc")), 0o755);
    assert_eq!(mode(&rootfs.join("tmp")), 0o1777);
    assert_eq!(mode(&rootfs.join("var/tmp")), 0o1777);
    assert_eq!(mode(&config_file), 0o644);
}

#[test]
fn device_mounts_reject_regular_files_and_symlinks() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let regular_file = temp.path().join("not-a-device");
    fs::write(&regular_file, b"").unwrap();
    let symlink_path = temp.path().join("device-link");
    symlink(&regular_file, &symlink_path).unwrap();

    assert!(validate_char_device_source(&regular_file).is_err());
    assert!(validate_char_device_source(&symlink_path).is_err());

    let target = temp.path().join("device-mountpoint");
    let host_file = temp.path().join("host-file");
    fs::write(&host_file, b"preserve").unwrap();
    symlink(&host_file, &target).unwrap();
    ensure_dev_mountpoint_file(&target).unwrap();
    assert_eq!(fs::read(&host_file).unwrap(), b"preserve");
    assert!(fs::symlink_metadata(&target).unwrap().file_type().is_file());
}

#[test]
fn mountpoint_directories_reject_symlinks() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let mountpoint = temp.path().join("proc");
    symlink(&outside, &mountpoint).unwrap();

    assert!(ensure_mountpoint_directory(&mountpoint).is_err());
}

#[test]
fn proc_fallback_only_allowed_for_shared_pid_namespaces() {
    let mut spec = Spec::new_default(None, None, None);
    assert!(!spec_shares_pid_namespace(&spec));

    spec.annotations
        .get_or_insert_with(Default::default)
        .insert("boxr.pid".into(), "host".into());
    assert!(spec_shares_pid_namespace(&spec));

    let mut joined = Spec::new_default(None, None, None);
    joined
        .linux
        .as_mut()
        .unwrap()
        .namespaces
        .push(LinuxNamespace {
            ns_type: "pid".into(),
            path: Some("/proc/1/ns/pid".into()),
        });
    assert!(spec_shares_pid_namespace(&joined));
}

#[test]
fn device_mount_destinations_cannot_escape_dev() {
    let temp = tempfile::tempdir().unwrap();
    let dev_root = temp.path().join("dev");

    assert_eq!(
        dev_mount_target(&dev_root, "/dev/null").unwrap(),
        Some(dev_root.join("null"))
    );
    assert!(dev_mount_target(&dev_root, "/dev/../etc/passwd").is_err());
    assert!(dev_mount_target(&dev_root, "/dev//etc/passwd").is_err());
    assert_eq!(dev_mount_target(&dev_root, "/dev/pts").unwrap(), None);
}
