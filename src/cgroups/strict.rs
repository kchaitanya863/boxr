use super::CgroupV2Manager;
use anyhow::{Context, Result, bail};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

/// Resource values for an existing cgroup v2. `None` leaves the value unchanged;
/// `-1` removes a memory or CPU quota limit.
#[derive(Debug, Default)]
pub struct StrictResourceUpdate {
    pub memory_max_bytes: Option<i64>,
    pub memory_and_swap_max_bytes: Option<i64>,
    pub memory_swap_max: Option<SwapLimit>,
    pub memory_oom_group: Option<bool>,
    pub cpu_quota_us: Option<i64>,
    pub cpu_period_us: Option<u64>,
    pub cpu_shares: Option<u64>,
    pub hugepage_limits: Vec<HugePageLimit>,
}

#[derive(Debug)]
pub struct HugePageLimit {
    pub page_size: String,
    pub limit: u64,
}

#[derive(Debug)]
pub enum SwapLimit {
    Bytes(u64),
    Unlimited,
}

impl CgroupV2Manager {
    pub fn add_process_strict(&self, pid: i32) -> Result<()> {
        if pid <= 0 {
            bail!("cgroup process ID must be positive");
        }
        write_existing(&self.cgroup_path().join("cgroup.procs"), &pid.to_string())
    }

    /// Apply requested values without creating cgroups or modifying their parents.
    ///
    /// Kernel writes are not transactional: a later write can fail after an
    /// earlier one succeeded. Callers must propagate the error.
    pub fn apply_v2_limits_strict(&self, update: &StrictResourceUpdate) -> Result<()> {
        let path = self.cgroup_path();
        if !path.is_dir() {
            bail!("cgroup does not exist: {}", path.display());
        }
        if update.memory_max_bytes.is_some_and(|v| v == 0 || v < -1) {
            bail!("memory limit must be positive or -1");
        }
        if update.memory_swap_max.is_some() && update.memory_and_swap_max_bytes.is_some() {
            bail!("cannot set both a swap-only limit and a combined memory and swap limit");
        }
        let swap = match update.memory_and_swap_max_bytes {
            None => None,
            Some(-1) => Some("max".to_owned()),
            Some(total) => {
                let memory = match update.memory_max_bytes {
                    Some(memory) => memory,
                    None => fs::read_to_string(path.join("memory.max"))?
                        .trim()
                        .parse::<i64>()
                        .context("a finite combined memory and swap limit requires a finite memory limit")?,
                };
                if memory <= 0 || total < memory {
                    bail!(
                        "combined memory and swap limit must be at least the finite memory limit"
                    );
                }
                Some((total - memory).to_string())
            }
        }
        .or_else(|| {
            update.memory_swap_max.as_ref().map(|limit| match limit {
                SwapLimit::Bytes(bytes) => bytes.to_string(),
                SwapLimit::Unlimited => "max".to_owned(),
            })
        });
        if update.cpu_quota_us.is_some_and(|v| v == 0 || v < -1) {
            bail!("CPU quota must be positive or -1");
        }
        if update
            .cpu_period_us
            .is_some_and(|v| !(1_000..=1_000_000).contains(&v))
        {
            bail!("CPU period must be between 1000 and 1000000 microseconds");
        }
        if update
            .cpu_shares
            .is_some_and(|shares| !(2..=262_144).contains(&shares))
        {
            bail!("CPU shares must be between 2 and 262144");
        }
        let mut hugepages = Vec::new();
        let mut sizes = std::collections::HashSet::new();
        for limit in &update.hugepage_limits {
            let size = parse_hugepage_size(&limit.page_size)?;
            if !sizes.insert(&limit.page_size) {
                bail!("duplicate HugeTLB page size {}", limit.page_size);
            }
            if limit.limit % size != 0 {
                bail!("HugeTLB limit must be a multiple of the page size");
            }
            let control = path.join(format!("hugetlb.{}.max", limit.page_size));
            fs::metadata(&control)
                .with_context(|| format!("HugeTLB control unavailable: {}", control.display()))?;
            hugepages.push((control, limit.limit.to_string()));
        }

        let cpu = if update.cpu_quota_us.is_some() || update.cpu_period_us.is_some() {
            let current = fs::read_to_string(path.join("cpu.max"))
                .with_context(|| format!("reading {}/cpu.max", path.display()))?;
            let mut fields = current.split_whitespace();
            let quota = fields.next().context("missing CPU quota in cpu.max")?;
            let period = fields.next().context("missing CPU period in cpu.max")?;
            if fields.next().is_some()
                || (quota != "max" && quota.parse::<u64>().is_err())
                || period.parse::<u64>().is_err()
            {
                bail!("invalid cpu.max in {}", path.display());
            }
            let quota = match update.cpu_quota_us {
                Some(-1) => "max".to_string(),
                Some(value) => value.to_string(),
                None => quota.to_string(),
            };
            let period = update
                .cpu_period_us
                .map_or_else(|| period.to_string(), |value| value.to_string());
            Some(format!("{quota} {period}"))
        } else {
            None
        };
        if let Some(memory) = update.memory_max_bytes {
            let value = if memory == -1 {
                "max".to_string()
            } else {
                memory.to_string()
            };
            write_existing(&path.join("memory.max"), &value)?;
        }
        if let Some(swap) = swap {
            write_existing(&path.join("memory.swap.max"), &swap)?;
        }
        if let Some(group) = update.memory_oom_group {
            write_existing(
                &path.join("memory.oom.group"),
                if group { "1" } else { "0" },
            )?;
        }
        if let Some(cpu) = cpu {
            write_existing(&path.join("cpu.max"), &cpu)?;
        }
        if let Some(shares) = update.cpu_shares {
            write_existing(
                &path.join("cpu.weight"),
                &super::cpu_shares_to_weight(shares).to_string(),
            )?;
        }
        for (control, value) in hugepages {
            write_existing(&control, &value)?;
        }
        Ok(())
    }
}

fn parse_hugepage_size(value: &str) -> Result<u64> {
    let (number, factor) = if let Some(number) = value.strip_suffix("KB") {
        (number, 1024u64)
    } else if let Some(number) = value.strip_suffix("MB") {
        (number, 1024u64.pow(2))
    } else if let Some(number) = value.strip_suffix("GB") {
        (number, 1024u64.pow(3))
    } else if let Some(number) = value.strip_suffix("TB") {
        (number, 1024u64.pow(4))
    } else {
        bail!("invalid HugeTLB page size");
    };
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("invalid HugeTLB page size");
    }
    let size = number
        .parse::<u64>()?
        .checked_mul(factor)
        .context("HugeTLB page size overflow")?;
    if size == 0 {
        bail!("HugeTLB page size must be positive");
    }
    Ok(size)
}

fn write_existing(path: &Path, value: &str) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    file.write_all(value.as_bytes())
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hugepage_limits_are_validated_and_written_to_existing_controls() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hugetlb.2MB.max");
        fs::write(&path, "max").unwrap();
        let manager = CgroupV2Manager::from_path(dir.path().to_path_buf());
        let request = |size: &str, limit| HugePageLimit {
            page_size: size.into(),
            limit,
        };
        manager
            .apply_v2_limits_strict(&StrictResourceUpdate {
                hugepage_limits: vec![request("2MB", 2_097_152)],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "2097152");
        for limits in [
            vec![request("../2MB", 0)],
            vec![request("2MB", 1)],
            vec![request("2MB", 0), request("2MB", 0)],
            vec![request("1GB", 0)],
        ] {
            assert!(
                manager
                    .apply_v2_limits_strict(&StrictResourceUpdate {
                        hugepage_limits: limits,
                        ..Default::default()
                    })
                    .is_err()
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), "2097152");
        }
    }

    #[test]
    fn maps_cpu_shares_and_validates_them_before_other_writes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("cpu.weight"), "100").unwrap();
        fs::write(dir.path().join("memory.max"), "8192").unwrap();
        let manager = CgroupV2Manager::from_path(dir.path().to_path_buf());
        manager
            .apply_v2_limits_strict(&StrictResourceUpdate {
                cpu_shares: Some(1024),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("cpu.weight")).unwrap(),
            "39"
        );
        assert!(
            manager
                .apply_v2_limits_strict(&StrictResourceUpdate {
                    memory_max_bytes: Some(4096),
                    cpu_shares: Some(1),
                    ..Default::default()
                })
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("memory.max")).unwrap(),
            "8192"
        );
    }

    #[test]
    fn updates_values_and_preserves_unspecified_cpu_field() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("memory.max"), "max").unwrap();
        fs::write(dir.path().join("cpu.max"), "20000 100000").unwrap();
        let manager = CgroupV2Manager::from_path(dir.path().to_path_buf());
        manager
            .apply_v2_limits_strict(&StrictResourceUpdate {
                memory_max_bytes: Some(4096),
                cpu_quota_us: Some(-1),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("memory.max")).unwrap(),
            "4096"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("cpu.max")).unwrap(),
            "max 100000"
        );
        manager
            .apply_v2_limits_strict(&StrictResourceUpdate {
                cpu_period_us: Some(200000),
                memory_max_bytes: Some(-1),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("memory.max")).unwrap(),
            "max"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("cpu.max")).unwrap(),
            "max 200000"
        );
    }

    #[test]
    fn rejects_invalid_request_before_writes() {
        let dir = tempfile::tempdir().unwrap();
        let memory = dir.path().join("memory.max");
        fs::write(&memory, "8192").unwrap();
        let manager = CgroupV2Manager::from_path(dir.path().to_path_buf());
        assert!(
            manager
                .apply_v2_limits_strict(&StrictResourceUpdate {
                    memory_max_bytes: Some(4096),
                    cpu_period_us: Some(999),
                    ..Default::default()
                })
                .is_err()
        );
        assert_eq!(fs::read_to_string(memory).unwrap(), "8192");
    }

    #[test]
    fn rejects_missing_cgroup_or_control_file() {
        let dir = tempfile::tempdir().unwrap();
        let manager = CgroupV2Manager::from_path(dir.path().join("absent"));
        assert!(
            manager
                .apply_v2_limits_strict(&StrictResourceUpdate::default())
                .is_err()
        );
        let manager = CgroupV2Manager::from_path(dir.path().to_path_buf());
        assert!(
            manager
                .apply_v2_limits_strict(&StrictResourceUpdate {
                    memory_max_bytes: Some(4096),
                    ..Default::default()
                })
                .is_err()
        );
        assert!(!dir.path().join("memory.max").exists());
        assert!(manager.add_process_strict(1).is_err());
        assert!(!dir.path().join("cgroup.procs").exists());
        fs::write(dir.path().join("cgroup.procs"), "").unwrap();
        assert!(manager.add_process_strict(0).is_err());
        manager.add_process_strict(123).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("cgroup.procs")).unwrap(),
            "123"
        );
    }

    #[test]
    fn rejects_malformed_existing_cpu_settings() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("cpu.max"), "broken").unwrap();
        let manager = CgroupV2Manager::from_path(dir.path().to_path_buf());
        assert!(
            manager
                .apply_v2_limits_strict(&StrictResourceUpdate {
                    cpu_quota_us: Some(50000),
                    ..Default::default()
                })
                .is_err()
        );
    }
}
