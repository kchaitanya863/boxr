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
