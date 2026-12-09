use super::*;
use crate::stats::read_cgroup_v2_stats;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;

use MetricType::{Counter, Gauge};

struct Definition(
    &'static str,
    &'static str,
    MetricType,
    &'static [&'static str],
);

const PROCESS: &[&str] = &[];
const DISK: &[&str] = &["device"];
const NET: &[&str] = &["interface"];
const FAULT: &[&str] = &["failure_type", "scope"];
const IO: &[&str] = &["device", "major", "minor", "operation"];

const DEFINITIONS: &[Definition] = &[
    Definition(
        "blkio_device_usage_total",
        "Per-device I/O bytes",
        Counter,
        IO,
    ),
    Definition(
        "cpu_cfs_periods_total",
        "CFS enforcement periods",
        Counter,
        PROCESS,
    ),
    Definition(
        "cpu_cfs_throttled_periods_total",
        "CFS throttled periods",
        Counter,
        PROCESS,
    ),
    Definition(
        "cpu_cfs_throttled_seconds_total",
        "Seconds throttled by CFS",
        Counter,
        PROCESS,
    ),
    Definition(
        "cpu_system_seconds_total",
        "CPU seconds in kernel mode",
        Counter,
        PROCESS,
    ),
    Definition(
        "cpu_usage_seconds_total",
        "Total CPU seconds",
        Counter,
        PROCESS,
    ),
    Definition(
        "cpu_user_seconds_total",
        "CPU seconds in user mode",
        Counter,
        PROCESS,
    ),
    Definition(
        "file_descriptors",
        "Open file descriptor count",
        Gauge,
        PROCESS,
    ),
    Definition(
        "fs_inodes_free",
        "Free inodes on backing filesystem",
        Gauge,
        DISK,
    ),
    Definition(
        "fs_inodes_total",
        "Total inodes on backing filesystem",
        Gauge,
        DISK,
    ),
    Definition(
        "fs_limit_bytes",
        "Backing filesystem capacity in bytes",
        Gauge,
        DISK,
    ),
    Definition("fs_reads_bytes_total", "Device bytes read", Counter, DISK),
    Definition("fs_reads_total", "Device read operations", Counter, DISK),
    Definition(
        "fs_usage_bytes",
        "Allocated root filesystem layer bytes",
        Gauge,
        DISK,
    ),
    Definition(
        "fs_writes_bytes_total",
        "Device bytes written",
        Counter,
        DISK,
    ),
    Definition("fs_writes_total", "Device write operations", Counter, DISK),
    Definition("last_seen", "Sample time in Unix seconds", Gauge, PROCESS),
    Definition("memory_cache", "File-backed memory bytes", Gauge, PROCESS),
    Definition(
        "memory_failcnt",
        "Memory maximum breaches",
        Counter,
        PROCESS,
    ),
    Definition(
        "memory_failures_total",
        "Page fault counts by type and scope",
        Counter,
        FAULT,
    ),
    Definition("memory_kernel_usage", "Kernel memory bytes", Gauge, PROCESS),
    Definition(
        "memory_mapped_file",
        "Mapped file memory bytes",
        Gauge,
        PROCESS,
    ),
    Definition(
        "memory_max_usage_bytes",
        "Peak memory usage in bytes",
        Gauge,
        PROCESS,
    ),
    Definition(
        "memory_rss",
        "Resident anonymous memory bytes",
        Gauge,
        PROCESS,
    ),
    Definition("memory_swap", "Current swap bytes", Gauge, PROCESS),
    Definition("memory_usage_bytes", "Current memory bytes", Gauge, PROCESS),
    Definition(
        "memory_working_set_bytes",
        "Current non-reclaimable estimate in bytes",
        Gauge,
        PROCESS,
    ),
    Definition(
        "network_receive_bytes_total",
        "Received bytes",
        Counter,
        NET,
    ),
    Definition(
        "network_receive_errors_total",
        "Receive errors",
        Counter,
        NET,
    ),
    Definition(
        "network_receive_packets_dropped_total",
        "Dropped received packets",
        Counter,
        NET,
    ),
    Definition(
        "network_receive_packets_total",
        "Received packets",
        Counter,
        NET,
    ),
    Definition(
        "network_transmit_bytes_total",
        "Transmitted bytes",
        Counter,
        NET,
    ),
    Definition(
        "network_transmit_errors_total",
        "Transmit errors",
        Counter,
        NET,
    ),
    Definition(
        "network_transmit_packets_dropped_total",
        "Dropped transmitted packets",
        Counter,
        NET,
    ),
    Definition(
        "network_transmit_packets_total",
        "Transmitted packets",
        Counter,
        NET,
    ),
    Definition(
        "oom_events_total",
        "Cgroup out-of-memory events",
        Counter,
        PROCESS,
    ),
    Definition(
        "processes",
        "Processes in the container cgroup",
        Gauge,
        PROCESS,
    ),
    Definition("sockets", "Open socket descriptors", Gauge, PROCESS),
    Definition(
        "spec_cpu_period",
        "CFS period in microseconds",
        Gauge,
        PROCESS,
    ),
    Definition("spec_cpu_shares", "CPU scheduling shares", Gauge, PROCESS),
    Definition(
        "spec_memory_limit_bytes",
        "Memory limit, zero if unlimited",
        Gauge,
        PROCESS,
    ),
    Definition(
        "spec_memory_swap_limit_bytes",
        "Combined memory and swap limit, zero if unlimited",
        Gauge,
        PROCESS,
    ),
    Definition(
        "start_time_seconds",
        "Start time in Unix seconds",
        Gauge,
        PROCESS,
    ),
    Definition("threads", "Tasks in the container cgroup", Gauge, PROCESS),
    Definition(
        "threads_max",
        "Task limit, zero if unlimited",
        Gauge,
        PROCESS,
    ),
];

const SECOND: u64 = 1_000_000_000;

impl Lifecycle {
    pub async fn list_metric_descriptors(
        &self,
        _: ListMetricDescriptorsRequest,
    ) -> Result<ListMetricDescriptorsResponse, Status> {
        Ok(ListMetricDescriptorsResponse {
            descriptors: DEFINITIONS
                .iter()
                .map(|definition| MetricDescriptor {
                    name: format!("container_{}", definition.0),
                    help: definition.1.into(),
                    label_keys: std::iter::once("id".to_owned())
                        .chain(definition.3.iter().map(|key| (*key).to_owned()))
                        .collect(),
                })
                .collect(),
        })
    }

    pub async fn list_pod_sandbox_metrics(
        &self,
        _: ListPodSandboxMetricsRequest,
    ) -> Result<ListPodSandboxMetricsResponse, Status> {
        let state = self.state.lock().await;
        let mut pod_metrics = Vec::new();
        for pod in state.sandboxes.values().filter(|pod| !pod.stopped) {
            let Some(process) = active(pod.process.as_ref()).map_err(internal)? else {
                continue;
            };
            let mut network = Samples::new(&pod.id);
            network
                .network(process, pod.ip.is_empty())
                .map_err(internal)?;
            let mut container_metrics = Vec::new();
            for container in state
                .containers
                .values()
                .filter(|container| !container.creating && container.sandbox_id == pod.id)
            {
                if active(container.process.as_ref())
                    .map_err(internal)?
                    .is_none()
                {
                    continue;
                }
                let mut samples = Samples::new(&container.id);
                let layer = self.writable_layer(&container.id).map_err(internal)?;
                samples
                    .container(&container.cgroup, &layer, container.started_at)
                    .map_err(internal)?;
                container_metrics.push(ContainerMetrics {
                    container_id: container.id.clone(),
                    metrics: samples.values,
                });
            }
            pod_metrics.push(PodSandboxMetrics {
                pod_sandbox_id: pod.id.clone(),
                metrics: network.values,
                container_metrics,
            });
        }
        Ok(ListPodSandboxMetricsResponse { pod_metrics })
    }
}

fn active(process: Option<&Process>) -> Result<Option<&Process>> {
    match process {
        Some(process) if process.running()? => Ok(Some(process)),
        _ => Ok(None),
    }
}

struct Samples<'a> {
    id: &'a str,
    values: Vec<Metric>,
}

impl<'a> Samples<'a> {
    fn new(id: &'a str) -> Self {
        Self {
            id,
            values: Vec::new(),
        }
    }

    fn add(&mut self, name: &str, value: u64, labels: &[&str]) {
        let definition = DEFINITIONS
            .iter()
            .find(|definition| definition.0 == name)
            .expect("metric sample has a descriptor");
        debug_assert_eq!(definition.3.len(), labels.len());
        self.values.push(Metric {
            name: format!("container_{name}"),
            metric_type: definition.2 as i32,
            label_values: std::iter::once(self.id.to_owned())
                .chain(labels.iter().map(|label| (*label).to_owned()))
                .collect(),
            value: Some(UInt64Value { value }),
            ..Default::default()
        });
    }

    fn network(&mut self, process: &Process, host_network: bool) -> Result<()> {
        if host_network {
            return Ok(());
        }
        let text = fs::read_to_string(format!("/proc/{}/net/dev", process.pid))
            .context("reading sandbox network counters")?;
        for row in text.lines().skip(2) {
            let (interface, fields) = row.split_once(':').context("invalid network counter row")?;
            let fields = fields
                .split_whitespace()
                .map(str::parse::<u64>)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if fields.len() != 16 {
                bail!("invalid network counter count");
            }
            for (index, name) in [
                (0, "network_receive_bytes_total"),
                (1, "network_receive_packets_total"),
                (2, "network_receive_errors_total"),
                (3, "network_receive_packets_dropped_total"),
                (8, "network_transmit_bytes_total"),
                (9, "network_transmit_packets_total"),
                (10, "network_transmit_errors_total"),
                (11, "network_transmit_packets_dropped_total"),
            ] {
                self.add(name, fields[index], &[interface.trim()]);
            }
        }
        Ok(())
    }

    fn container(&mut self, cgroup: &Path, layer: &Path, started_at: i64) -> Result<()> {
        let stats = read_cgroup_v2_stats(cgroup)?;
        let cpu_text = fs::read_to_string(cgroup.join("cpu.stat"))?;
        let memory_text = fs::read_to_string(cgroup.join("memory.stat"))?;
        let events_text = fs::read_to_string(cgroup.join("memory.events"))?;
        let cpu = fields(&cpu_text)?;
        let memory = fields(&memory_text)?;
        let events = fields(&events_text)?;
        let cpu_max = fs::read_to_string(cgroup.join("cpu.max"))?;
        let period = cpu_max
            .split_whitespace()
            .nth(1)
            .context("missing CPU period")?
            .parse()?;
        let weight = number(cgroup, "cpu.weight")?;
        if !(1..=10_000).contains(&weight) {
            bail!("invalid CPU weight");
        }
        let swap_limit = fs::read_to_string(cgroup.join("memory.swap.max"))?;
        let combined_limit = match stats.memory_limit_bytes {
            Some(memory) if swap_limit.trim() != "max" => memory
                .checked_add(swap_limit.trim().parse()?)
                .context("combined limit overflow")?,
            _ => 0,
        };
        for (name, value) in [
            ("cpu_cfs_periods_total", field(&cpu, "nr_periods")?),
            (
                "cpu_cfs_throttled_periods_total",
                field(&cpu, "nr_throttled")?,
            ),
            (
                "cpu_cfs_throttled_seconds_total",
                field(&cpu, "throttled_usec")? / 1_000_000,
            ),
            (
                "cpu_system_seconds_total",
                field(&cpu, "system_usec")? / 1_000_000,
            ),
            ("cpu_usage_seconds_total", stats.cpu_usage_nanos / SECOND),
            (
                "cpu_user_seconds_total",
                field(&cpu, "user_usec")? / 1_000_000,
            ),
            ("last_seen", u64::try_from(timestamp()?)? / SECOND),
            ("memory_cache", field(&memory, "file")?),
            ("memory_failcnt", field(&events, "max")?),
            ("memory_kernel_usage", field(&memory, "kernel")?),
            ("memory_mapped_file", field(&memory, "file_mapped")?),
            ("memory_max_usage_bytes", number(cgroup, "memory.peak")?),
            ("memory_rss", stats.memory_rss_bytes),
            ("memory_swap", number(cgroup, "memory.swap.current")?),
            ("memory_usage_bytes", stats.memory_usage_bytes),
            ("memory_working_set_bytes", stats.memory_working_set_bytes),
            ("oom_events_total", field(&events, "oom")?),
            ("spec_cpu_period", period),
            (
                "spec_cpu_shares",
                if weight == 100 {
                    1024
                } else {
                    2 + (weight - 1) * 262_142 / 9_999
                },
            ),
            (
                "spec_memory_limit_bytes",
                stats.memory_limit_bytes.unwrap_or(0),
            ),
            ("spec_memory_swap_limit_bytes", combined_limit),
            ("start_time_seconds", u64::try_from(started_at)? / SECOND),
            ("threads", stats.pids),
            ("threads_max", limit(cgroup, "pids.max")?),
        ] {
            self.add(name, value, &[]);
        }
        for key in ["pgfault", "pgmajfault"] {
            self.add(
                "memory_failures_total",
                field(&memory, key)?,
                &[key, "container"],
            );
        }
        self.filesystem(layer)?;
        self.io(cgroup)?;
        self.processes(cgroup)?;
        Ok(())
    }

    fn filesystem(&mut self, layer: &Path) -> Result<()> {
        let stats = nix::sys::statvfs::statvfs(layer)?;
        let dev = fs::metadata(layer)?.dev();
        let device = format!("{}:{}", libc::major(dev), libc::minor(dev));
        let usage = super::super::image_fs::path_usage(layer)?;
        for (name, value) in [
            ("fs_inodes_free", stats.files_free()),
            ("fs_inodes_total", stats.files()),
            (
                "fs_limit_bytes",
                stats
                    .blocks()
                    .checked_mul(stats.fragment_size())
                    .context("filesystem size overflow")?,
            ),
            (
                "fs_usage_bytes",
                usage
                    .used_bytes
                    .context("missing writable layer bytes")?
                    .value,
            ),
        ] {
            self.add(name, value, &[&device]);
        }
        Ok(())
    }

    fn io(&mut self, cgroup: &Path) -> Result<()> {
        let body = match fs::read_to_string(cgroup.join("io.stat")) {
            Ok(body) => body,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("reading cgroup I/O counters"),
        };
        for line in body.lines() {
            let mut words = line.split_whitespace();
            let device = words.next().context("missing I/O counter device")?;
            let (major, minor) = device
                .split_once(':')
                .context("invalid I/O counter device")?;
            let values = words
                .map(|word| {
                    let (key, value) = word.split_once('=').context("invalid I/O counter")?;
                    Ok((key, value.parse()?))
                })
                .collect::<Result<HashMap<_, _>>>()?;
            for (key, name) in [
                ("rbytes", "fs_reads_bytes_total"),
                ("wbytes", "fs_writes_bytes_total"),
                ("rios", "fs_reads_total"),
                ("wios", "fs_writes_total"),
            ] {
                self.add(name, field(&values, key)?, &[device]);
            }
            for (key, operation) in [("rbytes", "Read"), ("wbytes", "Write")] {
                self.add(
                    "blkio_device_usage_total",
                    field(&values, key)?,
                    &[device, major, minor, operation],
                );
            }
        }
        Ok(())
    }

    fn processes(&mut self, cgroup: &Path) -> Result<()> {
        let mut processes = 0;
        let mut sockets = 0;
        let mut descriptors = 0;
        let mut readable = true;
        for pid in fs::read_to_string(cgroup.join("cgroup.procs"))?.split_whitespace() {
            let pid: i32 = pid.parse()?;
            processes += 1;
            let directory = match fs::read_dir(format!("/proc/{pid}/fd")) {
                Ok(directory) => directory,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    readable = false;
                    continue;
                }
                Err(error) => return Err(error).context("reading container file descriptors"),
            };
            for entry in directory {
                match fs::read_link(entry?.path()) {
                    Ok(target) => {
                        descriptors += 1;
                        sockets += u64::from(
                            target
                                .as_os_str()
                                .as_encoded_bytes()
                                .starts_with(b"socket:["),
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                        readable = false
                    }
                    Err(error) => return Err(error).context("reading container descriptor target"),
                }
            }
        }
        self.add("processes", processes, &[]);
        if readable {
            self.add("file_descriptors", descriptors, &[]);
            self.add("sockets", sockets, &[]);
        }
        Ok(())
    }
}

fn fields(body: &str) -> Result<HashMap<&str, u64>> {
    body.lines()
        .map(|line| {
            let mut columns = line.split_whitespace();
            let key = columns.next().context("missing counter name")?;
            let value = columns.next().context("missing counter value")?.parse()?;
            if columns.next().is_some() {
                bail!("unexpected counter columns");
            }
            Ok((key, value))
        })
        .collect()
}

fn field(values: &HashMap<&str, u64>, key: &str) -> Result<u64> {
    values
        .get(key)
        .copied()
        .with_context(|| format!("missing cgroup counter {key}"))
}

fn number(cgroup: &Path, name: &str) -> Result<u64> {
    Ok(fs::read_to_string(cgroup.join(name))
        .with_context(|| format!("reading {name}"))?
        .trim()
        .parse()?)
}

fn limit(cgroup: &Path, name: &str) -> Result<u64> {
    let value = fs::read_to_string(cgroup.join(name))?;
    match value.trim() {
        "max" => Ok(0),
        value => Ok(value.parse()?),
    }
}
