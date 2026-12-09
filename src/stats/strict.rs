use anyhow::{Context, Result, anyhow};
use std::fs;
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub struct CgroupV2Stats {
    pub cpu_usage_nanos: u64,
    pub memory_usage_bytes: u64,
    pub memory_working_set_bytes: u64,
    pub memory_rss_bytes: u64,
    pub minor_page_faults: u64,
    pub major_page_faults: u64,
    pub memory_limit_bytes: Option<u64>,
    pub pids: u64,
}

/// Read real cgroup v2 counters without inventing fallback measurements.
pub fn read_cgroup_v2_stats(path: &Path) -> Result<CgroupV2Stats> {
    let cpu_usage_usec = read_stat_field(&path.join("cpu.stat"), "usage_usec")?;
    let cpu_usage_nanos = cpu_usage_usec
        .checked_mul(1_000)
        .ok_or_else(|| anyhow!("CPU usage overflows nanoseconds"))?;
    let memory_usage_bytes = read_number(&path.join("memory.current"))?;
    let memory_stat_path = path.join("memory.stat");
    let memory_stat = fs::read_to_string(&memory_stat_path).context("reading memory.stat")?;
    let inactive_file = parse_stat_field(&memory_stat, &memory_stat_path, "inactive_file")?;
    let memory_rss_bytes = parse_stat_field(&memory_stat, &memory_stat_path, "anon")?;
    let page_faults = parse_stat_field(&memory_stat, &memory_stat_path, "pgfault")?;
    let major_page_faults = parse_stat_field(&memory_stat, &memory_stat_path, "pgmajfault")?;
    let memory_max = read_value(&path.join("memory.max"))?;
    let memory_limit_bytes = if memory_max == "max" {
        None
    } else {
        Some(
            memory_max
                .parse()
                .with_context(|| format!("invalid memory.max in {}", path.display()))?,
        )
    };
    Ok(CgroupV2Stats {
        cpu_usage_nanos,
        memory_usage_bytes,
        memory_working_set_bytes: memory_usage_bytes.saturating_sub(inactive_file),
        memory_rss_bytes,
        minor_page_faults: page_faults
            .checked_sub(major_page_faults)
            .context("major memory faults exceed total faults")?,
        major_page_faults,
        memory_limit_bytes,
        pids: read_number(&path.join("pids.current"))?,
    })
}

fn read_value(path: &Path) -> Result<String> {
    Ok(fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?
        .trim()
        .to_string())
}

fn read_number(path: &Path) -> Result<u64> {
    read_value(path)?
        .parse()
        .with_context(|| format!("invalid counter in {}", path.display()))
}

fn read_stat_field(path: &Path, key: &str) -> Result<u64> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse_stat_field(&contents, path, key)
}

fn parse_stat_field(contents: &str, path: &Path, key: &str) -> Result<u64> {
    for line in contents.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some(key) {
            let value = fields
                .next()
                .ok_or_else(|| anyhow!("missing value for {key} in {}", path.display()))?;
            if fields.next().is_some() {
                return Err(anyhow!("invalid {key} entry in {}", path.display()));
            }
            return value
                .parse()
                .with_context(|| format!("invalid {key} in {}", path.display()));
        }
    }
    Err(anyhow!("missing {key} in {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_sample(path: &Path) {
        fs::write(path.join("cpu.stat"), "usage_usec 150\nuser_usec 100\n").unwrap();
        fs::write(path.join("memory.current"), "4096\n").unwrap();
        fs::write(
            path.join("memory.stat"),
            "anon 3000\ninactive_file 1000\npgfault 22\npgmajfault 2\n",
        )
        .unwrap();
        fs::write(path.join("memory.max"), "max\n").unwrap();
        fs::write(path.join("pids.current"), "2\n").unwrap();
    }

    #[test]
    fn reads_cgroup_counters_without_defaulting() {
        let dir = tempfile::tempdir().unwrap();
        write_sample(dir.path());
        assert_eq!(
            read_cgroup_v2_stats(dir.path()).unwrap(),
            CgroupV2Stats {
                cpu_usage_nanos: 150_000,
                memory_usage_bytes: 4096,
                memory_working_set_bytes: 3096,
                memory_rss_bytes: 3000,
                minor_page_faults: 20,
                major_page_faults: 2,
                memory_limit_bytes: None,
                pids: 2,
            }
        );
        fs::write(dir.path().join("memory.max"), "8192").unwrap();
        assert_eq!(
            read_cgroup_v2_stats(dir.path()).unwrap().memory_limit_bytes,
            Some(8192)
        );
    }

    #[test]
    fn fails_when_counters_are_missing_malformed_or_overflow() {
        let dir = tempfile::tempdir().unwrap();
        write_sample(dir.path());
        fs::write(dir.path().join("cpu.stat"), "user_usec 3").unwrap();
        assert!(read_cgroup_v2_stats(dir.path()).is_err());
        fs::write(dir.path().join("cpu.stat"), "usage_usec nope").unwrap();
        assert!(read_cgroup_v2_stats(dir.path()).is_err());
        fs::write(
            dir.path().join("cpu.stat"),
            format!("usage_usec {}", u64::MAX),
        )
        .unwrap();
        assert!(read_cgroup_v2_stats(dir.path()).is_err());
        write_sample(dir.path());
        fs::remove_file(dir.path().join("memory.stat")).unwrap();
        assert!(read_cgroup_v2_stats(dir.path()).is_err());
    }
}
