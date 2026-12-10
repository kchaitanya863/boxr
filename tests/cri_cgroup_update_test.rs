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

#[test]
fn combined_memory_and_swap_limits_translate_to_swap_only() {
    let dir = tempfile::tempdir().unwrap();
    let memory = dir.path().join("memory.max");
    let swap = dir.path().join("memory.swap.max");
    fs::write(&memory, "8192").unwrap();
    fs::write(&swap, "max").unwrap();
    let manager = CgroupV2Manager::from_path(dir.path().to_path_buf());
    assert!(
        manager
            .apply_v2_limits_strict(&StrictResourceUpdate {
                memory_max_bytes: Some(4096),
                memory_and_swap_max_bytes: Some(2048),
                ..Default::default()
            })
            .is_err()
    );
    assert_eq!(fs::read_to_string(&memory).unwrap(), "8192");
    assert_eq!(fs::read_to_string(&swap).unwrap(), "max");
    manager
        .apply_v2_limits_strict(&StrictResourceUpdate {
            memory_and_swap_max_bytes: Some(8192),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(fs::read_to_string(&swap).unwrap(), "0");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an explicitly delegated writable cgroup v2"]
fn strict_update_writes_real_cgroup_controls() {
    let cgroup = std::env::var_os("BOXR_CRI_TEST_CGROUP")
        .expect("BOXR_CRI_TEST_CGROUP must name an empty delegated cgroup");
    let path = std::path::PathBuf::from(cgroup);
    let manager = CgroupV2Manager::from_path(path.clone());
    manager
        .apply_v2_limits_strict(&StrictResourceUpdate {
            memory_max_bytes: Some(268_435_456),
            memory_swap_max: Some(boxr::cgroups::SwapLimit::Bytes(0)),
            memory_oom_group: Some(true),
            cpu_quota_us: Some(50_000),
            cpu_period_us: Some(100_000),
            cpu_shares: Some(1024),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        fs::read_to_string(path.join("memory.max")).unwrap().trim(),
        "268435456"
    );
    assert_eq!(
        fs::read_to_string(path.join("memory.swap.max"))
            .unwrap()
            .trim(),
        "0"
    );
    assert_eq!(
        fs::read_to_string(path.join("memory.oom.group"))
            .unwrap()
            .trim(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(path.join("cpu.max")).unwrap().trim(),
        "50000 100000"
    );
    assert!(path.join("pids.max").exists());
    assert_eq!(
        fs::read_to_string(path.join("cpu.weight")).unwrap().trim(),
        "39"
    );
    fs::write(path.join("cgroup.procs"), std::process::id().to_string()).unwrap();
    let stats = boxr::stats::read_cgroup_v2_stats(&path).unwrap();
    assert_eq!(stats.memory_limit_bytes, Some(268_435_456));
    assert!(stats.memory_usage_bytes > 0);
    assert!(stats.pids >= 1);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an explicitly delegated writable HugeTLB cgroup"]
fn strict_update_writes_real_hugetlb_controls() {
    let path = std::path::PathBuf::from(
        std::env::var_os("BOXR_CRI_TEST_CGROUP").expect("delegated cgroup path required"),
    );
    let manager = CgroupV2Manager::from_path(path.clone());
    manager
        .apply_v2_limits_strict(&StrictResourceUpdate {
            hugepage_limits: vec![boxr::cgroups::HugePageLimit {
                page_size: "2MB".into(),
                limit: 0,
            }],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        fs::read_to_string(path.join("hugetlb.2MB.max"))
            .unwrap()
            .trim(),
        "0"
    );
}
