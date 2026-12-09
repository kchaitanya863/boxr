use boxr::cgroups::{CgroupV2Manager, StrictResourceUpdate};
use std::fs;

#[test]
fn strict_update_uses_existing_cgroup_and_reports_missing_controls() {
    let dir = tempfile::tempdir().unwrap();
    let cgroup = dir.path().join("container");
    fs::create_dir(&cgroup).unwrap();
    fs::write(cgroup.join("cpu.max"), "30000 100000").unwrap();
    let manager = CgroupV2Manager::from_path(cgroup.clone());

    manager
        .apply_v2_limits_strict(&StrictResourceUpdate {
            cpu_period_us: Some(200000),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        fs::read_to_string(cgroup.join("cpu.max")).unwrap(),
        "30000 200000"
    );
    assert!(
        manager
            .apply_v2_limits_strict(&StrictResourceUpdate {
                memory_max_bytes: Some(1048576),
                ..Default::default()
            })
            .is_err()
    );
    assert!(!cgroup.join("memory.max").exists());
}
