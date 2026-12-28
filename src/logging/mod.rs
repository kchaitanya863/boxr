use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, FixedOffset, TimeZone, Utc};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub fn is_file_log_driver(driver: Option<&str>) -> bool {
    matches!(driver, Some("k8s-file") | Some("json-file"))
}

fn log_rotation_limits(path: &Path) -> Option<(u64, u32)> {
    let sidecar = format!("{}.rotation.json", path.display());
    let raw = fs::read_to_string(sidecar).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let max_size = val.get("max_size_bytes")?.as_u64()?;
    let max_file = val.get("max_file").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
    if max_size == 0 {
        return None;
    }
    Some((max_size, max_file.max(1)))
}

fn rotated_log_path(path: &Path, index: u32) -> PathBuf {
    PathBuf::from(format!("{}.{}", path.display(), index))
}

/// Rotate `path` keeping at most `max_file` files in total (the current
/// file plus numbered backups), matching Docker json-file semantics.
fn rotate_log_file(path: &Path, max_file: u32) {
    if max_file <= 1 {
        let _ = fs::remove_file(path);
        return;
    }
    let oldest = rotated_log_path(path, max_file - 1);
    let _ = fs::remove_file(&oldest);
    for index in (1..max_file - 1).rev() {
        let _ = fs::rename(
            rotated_log_path(path, index),
            rotated_log_path(path, index + 1),
        );
    }
    let _ = fs::rename(path, rotated_log_path(path, 1));
}

pub fn append_k8s_log_chunk(path: &Path, stream: &str, data: &[u8]) -> Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    if let Some((max_size, max_file)) = log_rotation_limits(path) {
        let current = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        // Record framing adds a timestamp header; approximate with the
        // payload plus a generous header allowance.
        if current > 0 && current + data.len() as u64 + 64 > max_size {
            rotate_log_file(path, max_file);
        }
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let ts = chrono::Local::now()
        .format("%Y-%m-%dT%H:%M:%S%.9f%:z")
        .to_string();
    let flag = if data.ends_with(b"\n") { "F" } else { "P" };
    let clean_data = data.strip_suffix(b"\n").unwrap_or(data);
    let mut record = format!("{} {} {} ", ts, stream, flag).into_bytes();
    record.extend_from_slice(clean_data);
    record.push(b'\n');
    file.write_all(&record)?;
    let _ = file.flush();
    #[cfg(unix)]
    if let Some(bundle_dir) = path.parent() {
        let jmeta = bundle_dir.join("journald_meta.json");
        if jmeta.exists() {
            if let Ok(raw) = fs::read_to_string(&jmeta) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    let cid_full = val
                        .get("container_id_full")
                        .or_else(|| val.get("container_id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let cname = val
                        .get("container_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let ctag = val
                        .get("container_tag")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let short_id = &cid_full[..12.min(cid_full.len())];
                    let text = String::from_utf8_lossy(data);
                    if let Ok(sock) = std::os::unix::net::UnixDatagram::unbound() {
                        for line in text.lines() {
                            let payload = format!(
                                "MESSAGE={}\nSYSLOG_IDENTIFIER={}\nCONTAINER_ID={}\nCONTAINER_ID_FULL={}\nCONTAINER_NAME={}\nCONTAINER_TAG={}\nPRIORITY=6\n",
                                line,
                                if ctag.is_empty() { cname } else { ctag },
                                short_id,
                                cid_full,
                                cname,
                                ctag
                            );
                            let _ = sock.send_to(payload.as_bytes(), "/run/systemd/journal/socket");
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn format_tty_crlf(chunk: &[u8], prev_was_cr: &mut bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(chunk.len() + 8);
    for &b in chunk {
        if b == b'\n' && !*prev_was_cr {
            out.push(b'\r');
        }
        out.push(b);
        *prev_was_cr = b == b'\r';
    }
    out
}

pub fn tee_k8s_stream<R: Read>(
    mut reader: R,
    log_path: std::path::PathBuf,
    stream: &'static str,
    attach: bool,
) {
    tee_k8s_stream_with_tty(reader, log_path, stream, attach, false);
}

pub fn tee_k8s_stream_with_tty<R: Read>(
    mut reader: R,
    log_path: std::path::PathBuf,
    stream: &'static str,
    attach: bool,
    tty: bool,
) {
    let mut buf = [0u8; 8192];
    let mut attach_out: Box<dyn Write + Send> = if attach {
        if stream == "stderr" {
            Box::new(std::io::stderr())
        } else {
            Box::new(std::io::stdout())
        }
    } else {
        Box::new(std::io::sink())
    };
    let mut prev_cr = false;
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 {
            break;
        }
        if stream == "stderr" {
            std::thread::sleep(Duration::from_millis(5));
        }
        let chunk = &buf[..n];
        for (i, part) in chunk.split_inclusive(|&b| b == b'\n').enumerate() {
            if i > 0 {
                let _ = append_k8s_log_chunk(&log_path, stream, part);
            } else {
                let _ = append_k8s_log_chunk(&log_path, stream, part);
            }
        }
        if tty && stream == "stdout" {
            let formatted = format_tty_crlf(chunk, &mut prev_cr);
            let _ = attach_out.write_all(&formatted);
        } else {
            let _ = attach_out.write_all(chunk);
        }
        let _ = attach_out.flush();
    }
}

#[derive(Debug, Clone)]
pub struct K8sLogEntry {
    pub timestamp: DateTime<FixedOffset>,
    pub stream: String,
    pub is_stderr: bool,
    pub partial: bool,
    pub payload: Vec<u8>,
}

pub fn parse_logs_time_filter(value: &str) -> Result<DateTime<FixedOffset>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("empty logs time filter"));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(dt);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_str(trimmed, "%+") {
        return Ok(dt);
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%z",
        "%Y-%m-%d %H:%M:%S%z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
    ] {
        if let Ok(dt) = chrono::DateTime::parse_from_str(trimmed, fmt) {
            return Ok(dt);
        }
    }
    if trimmed.starts_with('-') {
        let dur = parse_duration_value(&trimmed[1..])?;
        let dt = Utc::now() - dur;
        return Ok(dt.with_timezone(&FixedOffset::east_opt(0).unwrap()));
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        let secs = trimmed
            .parse::<i64>()
            .context("parse unix timestamp for logs filter")?;
        let dt = Utc
            .timestamp_opt(secs, 0)
            .single()
            .context("invalid unix time")?;
        return Ok(dt.with_timezone(&FixedOffset::east_opt(0).unwrap()));
    }
    let dur = parse_duration_value(trimmed)?;
    let dt = Utc::now() - dur;
    Ok(dt.with_timezone(&FixedOffset::east_opt(0).unwrap()))
}

fn parse_duration_value(value: &str) -> Result<Duration> {
    let trimmed = value.trim();
    if let Some(num) = trimmed.strip_suffix("ms") {
        return Ok(Duration::from_secs_f64(num.parse::<f64>()? / 1000.0));
    }
    if let Some(num) = trimmed.strip_suffix('s') {
        return Ok(Duration::from_secs_f64(num.parse()?));
    }
    if let Some(num) = trimmed.strip_suffix('m') {
        return Ok(Duration::from_secs(num.parse::<u64>()? * 60));
    }
    if let Some(num) = trimmed.strip_suffix('h') {
        return Ok(Duration::from_secs(num.parse::<u64>()? * 3600));
    }
    Ok(Duration::from_secs(trimmed.parse()?))
}

fn parse_duration_seconds(value: &str) -> Result<u64> {
    Ok(parse_duration_value(value)?.as_secs())
}

/// Wall-clock follow timeout for values like `3s` / `500ms` (not RFC3339 timestamps).
pub fn parse_follow_until_timeout(until: &str) -> Option<Duration> {
    let trimmed = until.trim();
    if trimmed.is_empty() || trimmed.contains('T') {
        return None;
    }
    if trimmed.starts_with('-') {
        return None;
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) && trimmed.len() > 6 {
        return None;
    }
    parse_duration_value(trimmed).ok()
}

fn drop_k8s_payload(payload: &[u8]) -> bool {
    std::str::from_utf8(payload)
        .ok()
        .is_some_and(|s| s.trim() == "Terminated")
}

fn filter_k8s_entries(
    mut entries: Vec<K8sLogEntry>,
    since: Option<DateTime<FixedOffset>>,
    until: Option<DateTime<FixedOffset>>,
) -> Vec<K8sLogEntry> {
    entries.retain(|e| !drop_k8s_payload(&e.payload));
    if let Some(dt) = since {
        entries.retain(|e| e.timestamp >= dt);
    }
    if let Some(dt) = until {
        entries.retain(|e| e.timestamp <= dt);
    }
    entries
}

fn filter_k8s_entries_opts(
    entries: Vec<K8sLogEntry>,
    since: Option<&str>,
    until: Option<&str>,
) -> Vec<K8sLogEntry> {
    let since_dt = since.and_then(|s| parse_logs_time_filter(s).ok());
    let until_dt = until.and_then(|u| {
        if parse_follow_until_timeout(u).is_some() {
            None
        } else {
            parse_logs_time_filter(u).ok()
        }
    });
    filter_k8s_entries(entries, since_dt, until_dt)
}

pub fn write_log_text(text: &str, timestamps: bool) -> Result<()> {
    write_log_text_opts(text, timestamps, false)
}

pub fn write_log_text_opts(text: &str, timestamps: bool, follow_chunk: bool) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let mut out = std::io::stdout();
    if timestamps {
        for line in text.split('\n') {
            writeln!(out, "{} {}", Utc::now().to_rfc3339(), line)?;
        }
    } else {
        out.write_all(text.as_bytes())?;
        if follow_chunk && !text.ends_with('\n') {
            out.write_all(b"\n")?;
        } else if !follow_chunk
            && text.contains('\n')
            && !text.ends_with('\n')
            && !text.ends_with('\r')
        {
            out.write_all(b"\n")?;
        }
    }
    out.flush()?;
    Ok(())
}

fn parse_k8s_log_line(line: &[u8]) -> Option<K8sLogEntry> {
    if line.is_empty() {
        return None;
    }
    let s = std::str::from_utf8(line).ok()?;
    for stream in ["stdout", "stderr"] {
        for (flag, partial) in [("F", false), ("P", true)] {
            let needle = format!(" {stream} {flag} ");
            if let Some(pos) = s.find(&needle) {
                let ts_str = s[..pos].trim();
                let mut payload = s[pos + needle.len()..].as_bytes().to_vec();
                if let Some((next_idx, _)) =
                    s[pos + needle.len()..]
                        .match_indices("\n20")
                        .find(|(idx, _)| {
                            looks_like_k8s_record_start(
                                s[pos + needle.len() + idx + 1..].as_bytes(),
                            )
                        })
                {
                    payload.truncate(next_idx);
                }
                let timestamp = DateTime::parse_from_rfc3339(ts_str)
                    .or_else(|_| chrono::DateTime::parse_from_str(ts_str, "%+"))
                    .ok()?;
                return Some(K8sLogEntry {
                    timestamp,
                    stream: stream.to_string(),
                    is_stderr: stream == "stderr",
                    partial,
                    payload,
                });
            }
        }
    }
    None
}

fn looks_like_k8s_record_start(line: &[u8]) -> bool {
    line.len() >= 5
        && line[0].is_ascii_digit()
        && line[1].is_ascii_digit()
        && line[2].is_ascii_digit()
        && line[3].is_ascii_digit()
        && line[4] == b'-'
}

pub fn read_k8s_log_entries(path: &Path) -> Result<Vec<K8sLogEntry>> {
    // Include rotated backups oldest first so `logs` shows everything
    // rotation retained, not only the current file (issue #559).
    let mut files: Vec<PathBuf> = Vec::new();
    for index in (1..=100u32).rev() {
        let rotated = rotated_log_path(path, index);
        if rotated.exists() {
            files.push(rotated);
        }
    }
    files.push(path.to_path_buf());
    let mut bytes = Vec::new();
    for file in &files {
        match fs::read(file) {
            Ok(b) => bytes.extend_from_slice(&b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let mut entries = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    for line in bytes.split(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        if looks_like_k8s_record_start(line) {
            if !current.is_empty() {
                if let Some(entry) = parse_k8s_log_line(&current) {
                    entries.push(entry);
                }
                current.clear();
            }
            current.extend_from_slice(line);
        } else if !current.is_empty() {
            current.push(b'\n');
            current.extend_from_slice(line);
        }
    }
    if !current.is_empty() {
        if let Some(entry) = parse_k8s_log_line(&current) {
            entries.push(entry);
        }
    }
    Ok(entries)
}

pub fn reconstruct_k8s_lines(entries: &[K8sLogEntry]) -> Vec<Vec<u8>> {
    reconstruct_k8s_lines_opts(entries, true)
}

pub fn reconstruct_k8s_lines_opts(
    entries: &[K8sLogEntry],
    include_trailing_partial: bool,
) -> Vec<Vec<u8>> {
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut partial: Vec<u8> = Vec::new();
    for e in entries {
        if e.partial {
            partial.extend_from_slice(&e.payload);
            continue;
        }
        let mut line = partial.clone();
        partial.clear();
        line.extend_from_slice(&e.payload);
        lines.push(line);
    }
    if include_trailing_partial && !partial.is_empty() {
        lines.push(partial);
    }
    lines
}

pub fn reconstruct_k8s_lines_with_ts(
    entries: &[K8sLogEntry],
) -> Vec<(DateTime<FixedOffset>, Vec<u8>)> {
    let mut lines: Vec<(DateTime<FixedOffset>, Vec<u8>)> = Vec::new();
    let mut partial: Vec<u8> = Vec::new();
    for e in entries {
        if e.partial {
            partial.extend_from_slice(&e.payload);
            continue;
        }
        let mut line = partial.clone();
        partial.clear();
        line.extend_from_slice(&e.payload);
        lines.push((e.timestamp, line));
    }
    if !partial.is_empty() {
        if let Some(ts) = entries.last().map(|e| e.timestamp) {
            lines.push((ts, partial));
        }
    }
    lines
}

fn tail_log_lines_with_ts(
    mut lines: Vec<(DateTime<FixedOffset>, Vec<u8>)>,
    tail: Option<usize>,
) -> Vec<(DateTime<FixedOffset>, Vec<u8>)> {
    let Some(n) = tail else {
        return lines;
    };
    if n == 0 {
        return Vec::new();
    }
    if lines.len() <= n {
        return lines;
    }
    lines.split_off(lines.len() - n)
}

/// Reconstruct log lines keeping each line's stream and timestamp, in
/// stored order. Partial records accumulate per stream, so an interleaved
/// partial stdout record and stderr line do not merge into one line.
pub fn reconstruct_k8s_lines_with_stream(
    entries: &[K8sLogEntry],
    include_trailing_partial: bool,
) -> Vec<(bool, DateTime<FixedOffset>, Vec<u8>)> {
    let mut lines: Vec<(bool, DateTime<FixedOffset>, Vec<u8>)> = Vec::new();
    let mut partial_out: Vec<u8> = Vec::new();
    let mut partial_err: Vec<u8> = Vec::new();
    for e in entries {
        let partial = if e.is_stderr {
            &mut partial_err
        } else {
            &mut partial_out
        };
        if e.partial {
            partial.extend_from_slice(&e.payload);
            continue;
        }
        let mut line = std::mem::take(partial);
        line.extend_from_slice(&e.payload);
        for part in line.split(|b| *b == b'\n') {
            if part.is_empty() && line.contains(&b'\n') {
                continue;
            }
            lines.push((e.is_stderr, e.timestamp, part.to_vec()));
        }
    }
    if include_trailing_partial {
        if !partial_out.is_empty() {
            if let Some(ts) = entries
                .iter()
                .rev()
                .find(|e| !e.is_stderr)
                .map(|e| e.timestamp)
            {
                lines.push((false, ts, partial_out));
            }
        }
        if !partial_err.is_empty() {
            if let Some(ts) = entries
                .iter()
                .rev()
                .find(|e| e.is_stderr)
                .map(|e| e.timestamp)
            {
                lines.push((true, ts, partial_err));
            }
        }
    }
    lines
}

fn write_stream_lines(
    lines: &[(bool, DateTime<FixedOffset>, Vec<u8>)],
    timestamps: bool,
    details_prefix: &str,
) -> Result<()> {
    // Write line by line, flushing each, so stdout and stderr lines keep
    // their stored interleaving when both go to the same terminal or file,
    // while still landing on their own streams when separated.
    for (is_stderr, ts, line) in lines {
        let mut text = String::new();
        if timestamps {
            text.push_str(&ts.to_rfc3339_opts(chrono::SecondsFormat::Nanos, false));
            text.push(' ');
        }
        text.push_str(details_prefix);
        text.push_str(&String::from_utf8_lossy(line));
        text.push('\n');
        if *is_stderr {
            let mut err = std::io::stderr();
            err.write_all(text.as_bytes())?;
            err.flush()?;
        } else {
            let mut out = std::io::stdout();
            out.write_all(text.as_bytes())?;
            out.flush()?;
        }
    }
    Ok(())
}

pub fn format_log_lines_timestamped(lines: &[(DateTime<FixedOffset>, Vec<u8>)]) -> String {
    let mut out = String::new();
    for (i, (ts, line)) in lines.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&ts.to_rfc3339_opts(chrono::SecondsFormat::Nanos, false));
        out.push(' ');
        out.push_str(&String::from_utf8_lossy(line));
    }
    out
}

pub fn format_log_lines(lines: &[Vec<u8>]) -> String {
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(&String::from_utf8_lossy(line));
    }
    out
}

fn expand_embedded_newlines(lines: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for line in lines {
        let mut parts = line.split(|b| *b == b'\n').peekable();
        while let Some(part) = parts.next() {
            if part.is_empty() && parts.peek().is_none() {
                continue;
            }
            out.push(part.to_vec());
        }
    }
    out
}

fn expand_embedded_newlines_ts(
    lines: Vec<(DateTime<FixedOffset>, Vec<u8>)>,
) -> Vec<(DateTime<FixedOffset>, Vec<u8>)> {
    let mut out = Vec::new();
    for (ts, line) in lines {
        for part in line.split(|b| *b == b'\n') {
            if part.is_empty() {
                continue;
            }
            out.push((ts, part.to_vec()));
        }
    }
    out
}

pub fn tail_log_lines(mut lines: Vec<Vec<u8>>, tail: Option<usize>) -> Vec<Vec<u8>> {
    let Some(n) = tail else {
        return lines;
    };
    if n == 0 {
        return Vec::new();
    }
    if lines.len() <= n {
        return lines;
    }
    lines.split_off(lines.len() - n)
}

/// Extract user-visible log payload from k8s-file / CRI log lines (legacy flat decode).
pub fn decode_k8s_log_file(path: &Path) -> Result<String> {
    let entries = read_k8s_log_entries(path)?;
    Ok(format_log_lines(&reconstruct_k8s_lines(&entries)))
}

pub fn resolve_container_log_path(
    bundle_path: &Path,
    annotations: &std::collections::HashMap<String, String>,
) -> Option<PathBuf> {
    if annotations
        .get("boxr.log_driver")
        .is_some_and(|d| d == "journald")
    {
        return annotations
            .get("boxr.journald_capture")
            .map(PathBuf::from)
            .filter(|p| p.exists());
    }
    if let Some(p) = annotations
        .get("boxr.log_path")
        .map(PathBuf::from)
        .filter(|p| p.exists())
    {
        return Some(p);
    }
    if annotations
        .get("boxr.log_driver")
        .is_some_and(|d| is_file_log_driver(Some(d.as_str())))
    {
        if let Some(name) = bundle_path.file_name().and_then(|s| s.to_str()) {
            let ctr = bundle_path.join(format!("{name}-ctr.log"));
            if ctr.exists() {
                return Some(ctr);
            }
        }
    }
    let logs_txt = bundle_path.join("logs.txt");
    if logs_txt.exists() {
        return Some(logs_txt);
    }
    let rootfs_logs = bundle_path.join("rootfs/logs.txt");
    if rootfs_logs.exists() {
        return Some(rootfs_logs);
    }
    if annotations
        .get("boxr.log_driver")
        .is_some_and(|d| is_file_log_driver(Some(d.as_str())))
    {
        if let Some(name) = bundle_path.file_name().and_then(|s| s.to_str()) {
            return Some(bundle_path.join(format!("{name}-ctr.log")));
        }
    }
    None
}

pub fn is_k8s_log_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.contains("ctr.log") || s.contains("journald")
}

pub fn read_log_output(
    path: &Path,
    since: Option<&str>,
    until: Option<&str>,
    tail: Option<usize>,
) -> Result<String> {
    read_log_output_opts(path, since, until, tail, false)
}

/// Reject unparseable `--since` / `--until` values. Silently ignoring a
/// typo would print the full log as if no time filter was given.
pub fn validate_logs_time_filters(since: Option<&str>, until: Option<&str>) -> Result<()> {
    if let Some(s) = since {
        parse_logs_time_filter(s)
            .map_err(|_| anyhow!("invalid --since value {:?}: not a timestamp or duration", s))?;
    }
    if let Some(u) = until {
        if parse_follow_until_timeout(u).is_none() && parse_logs_time_filter(u).is_err() {
            return Err(anyhow!(
                "invalid --until value {:?}: not a timestamp or duration",
                u
            ));
        }
    }
    Ok(())
}

pub fn read_log_output_opts(
    path: &Path,
    since: Option<&str>,
    until: Option<&str>,
    tail: Option<usize>,
    timestamps: bool,
) -> Result<String> {
    validate_logs_time_filters(since, until)?;
    if is_k8s_log_path(path) || path.to_string_lossy().contains("-ctr.log") {
        let entries = filter_k8s_entries_opts(read_k8s_log_entries(path)?, since, until);
        if timestamps {
            let lines = tail_log_lines_with_ts(
                expand_embedded_newlines_ts(reconstruct_k8s_lines_with_ts(&entries)),
                tail,
            );
            return Ok(format_log_lines_timestamped(&lines));
        }
        let mut lines = expand_embedded_newlines(reconstruct_k8s_lines(&entries));
        lines = tail_log_lines(lines, tail);
        return Ok(format_log_lines(&lines));
    }
    let content = fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<&str> = content
        .lines()
        .filter(|l| l.trim() != "Terminated")
        .filter(|l| !looks_like_k8s_record_start(l.as_bytes()))
        .filter(|l| {
            !l.contains(" stdout F ") && !l.contains(" stderr F ") && !l.contains(" stdout P ")
        })
        .collect();
    if let Some(t) = tail {
        if t == 0 {
            lines.clear();
        } else if lines.len() > t {
            lines = lines[lines.len() - t..].to_vec();
        }
    }
    Ok(lines.join("\n"))
}

/// After SIGTERM/stop, conmon may still be flushing trap handlers into the k8s log file.
pub fn wait_k8s_log_quiescent(bundle_path: &Path) {
    let Some(name) = bundle_path.file_name().and_then(|s| s.to_str()) else {
        return;
    };
    let path = bundle_path.join(format!("{name}-ctr.log"));
    if !path.exists() {
        return;
    }
    let start = Instant::now();
    let mut last_len = 0u64;
    let mut stable = 0u32;
    while start.elapsed() < Duration::from_millis(2500) {
        let len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if len == last_len {
            stable += 1;
            if stable >= 4 {
                break;
            }
        } else {
            stable = 0;
            last_len = len;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Prefix every line of log text with the `--details` prefix.
fn prefix_log_text(text: &str, prefix: &str) -> String {
    if prefix.is_empty() || text.is_empty() {
        return text.to_string();
    }
    let trailing_newline = text.ends_with('\n');
    let mut out = text
        .trim_end_matches('\n')
        .split('\n')
        .map(|line| format!("{prefix}{line}"))
        .collect::<Vec<_>>()
        .join("\n");
    if trailing_newline {
        out.push('\n');
    }
    out
}

pub fn stream_k8s_container_logs(
    path: &Path,
    since: Option<&str>,
    until: Option<&str>,
    tail: Option<usize>,
    follow: bool,
    timestamps: bool,
    details_prefix: &str,
    mut is_running: impl FnMut() -> bool,
) -> Result<()> {
    validate_logs_time_filters(since, until)?;
    let print_lines = |lines: &[(bool, DateTime<FixedOffset>, Vec<u8>)]| -> Result<()> {
        write_stream_lines(lines, timestamps, details_prefix)
    };

    if !follow {
        if is_k8s_log_path(path) {
            let entries = filter_k8s_entries_opts(read_k8s_log_entries(path)?, since, until);
            let mut lines = reconstruct_k8s_lines_with_stream(&entries, true);
            if let Some(n) = tail {
                if n == 0 {
                    lines.clear();
                } else if lines.len() > n {
                    lines = lines.split_off(lines.len() - n);
                }
            }
            return write_stream_lines(&lines, timestamps, details_prefix);
        }
        let text = read_log_output_opts(path, since, until, tail, timestamps)?;
        // With timestamps each line already starts with its timestamp;
        // the details prefix goes after it, like Docker.
        let text = if timestamps && !details_prefix.is_empty() {
            text.lines()
                .map(|line| match line.split_once(' ') {
                    Some((ts, rest)) => format!("{ts} {details_prefix}{rest}"),
                    None => format!("{details_prefix}{line}"),
                })
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            prefix_log_text(&text, details_prefix)
        };
        return write_log_text_opts(&text, false, false);
    }

    let follow_started = Instant::now();
    let since_cutoff = since.and_then(|s| parse_logs_time_filter(s).ok());
    let until_cutoff = until.and_then(|u| {
        if parse_follow_until_timeout(u).is_some() {
            None
        } else {
            parse_logs_time_filter(u).ok()
        }
    });
    let timeout_deadline = std::env::var("PODMAN_TIMEOUT")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| *v > 0.0)
        .map(|secs| follow_started + Duration::from_secs_f64(secs));
    let follow_timeout = until.and_then(parse_follow_until_timeout);
    let initial_entry_count = read_k8s_log_entries(path).map(|e| e.len()).unwrap_or(0);

    let mut printed_lines = 0usize;
    let mut printed_since_lines = 0usize;

    loop {
        if let Some(limit) = follow_timeout {
            if follow_started.elapsed() >= limit {
                break;
            }
        }
        if let Some(deadline) = timeout_deadline {
            if Instant::now() >= deadline {
                eprintln!("timeout: sending signal TERM to command 'podman logs'");
                std::process::exit(124);
            }
        }

        let running = is_running();
        if !running {
            std::thread::sleep(Duration::from_millis(50));
        }
        let entries = filter_k8s_entries(read_k8s_log_entries(path)?, since_cutoff, until_cutoff);
        if since.is_some() {
            let new_entries: Vec<K8sLogEntry> =
                entries.into_iter().skip(initial_entry_count).collect();
            let mut new_lines = reconstruct_k8s_lines_with_stream(&new_entries, !running);
            if let Some(n) = tail {
                if n == 0 {
                    new_lines.clear();
                } else if new_lines.len() > n {
                    new_lines = new_lines.split_off(new_lines.len() - n);
                }
            }
            if printed_since_lines < new_lines.len() {
                print_lines(&new_lines[printed_since_lines..])?;
                printed_since_lines = new_lines.len();
            }
        } else {
            let mut lines = reconstruct_k8s_lines_with_stream(&entries, !running);
            if let Some(n) = tail {
                if n == 0 {
                    lines.clear();
                } else if lines.len() > n {
                    lines = lines.split_off(lines.len() - n);
                }
            }
            if printed_lines < lines.len() {
                print_lines(&lines[printed_lines..])?;
                printed_lines = lines.len();
            }
        }

        if !running {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    Ok(())
}
#[cfg(test)]
mod tests {
    #[test]
    fn prefix_log_text_prefixes_every_line() {
        assert_eq!(super::prefix_log_text("a\nb\n", "k=v "), "k=v a\nk=v b\n");
        assert_eq!(super::prefix_log_text("a", "k=v "), "k=v a");
        assert_eq!(super::prefix_log_text("a\n", ""), "a\n");
        assert_eq!(super::prefix_log_text("", "k=v "), "");
    }
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_reconstruct_partial_k8s_lines() {
        let mut f = NamedTempFile::new().unwrap();
        let ts = "2026-10-28T16:03:41.284873688+00:00";
        write!(
            f,
            "{ts} stdout F podman1\r\n{ts} stdout P podman2\n{ts} stdout F \r\n{ts} stdout F podman3\r\n"
        )
        .unwrap();
        let entries = read_k8s_log_entries(f.path()).unwrap();
        let lines = reconstruct_k8s_lines(&entries);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], b"podman1\r");
        assert_eq!(lines[1], b"podman2\r");
        assert_eq!(lines[2], b"podman3\r");
        let t2 = tail_log_lines(lines, Some(2));
        assert_eq!(format_log_lines(&t2), "podman2\r\npodman3\r");
    }

    #[test]
    fn test_reconstruct_boxr_timestamp_partial() {
        let ts = "2026-10-28T16:30:20.802135813+00:00";
        let content = format!(
            "{ts} stdout F podman1\r\n{ts} stdout P podman2\n{ts} stdout F \r\n{ts} stdout F podman3\r\n"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-ctr.log");
        std::fs::write(&path, content).unwrap();
        let out = read_log_output(&path, None, None, Some(2)).unwrap();
        assert_eq!(out, "podman2\r\npodman3\r");
    }

    #[test]
    fn test_log_rotation_max_size_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-ctr.log");
        fs::write(
            format!("{}.rotation.json", path.display()),
            r#"{"max_size_bytes": 300, "max_file": 2}"#,
        )
        .unwrap();
        for i in 0..30 {
            append_k8s_log_chunk(
                &path,
                "stdout",
                format!("line-{i:02}-aaaaaaaaaaaaaaaaaaaa\n").as_bytes(),
            )
            .unwrap();
        }
        let current = fs::metadata(&path).unwrap().len();
        assert!(
            current <= 400,
            "current log {current} exceeds rotation bound"
        );
        assert!(rotated_log_path(&path, 1).exists(), "backup file retained");
        assert!(
            !rotated_log_path(&path, 2).exists(),
            "max_file=2 keeps one backup"
        );
        let entries = read_k8s_log_entries(&path).unwrap();
        let lines = reconstruct_k8s_lines(&entries);
        assert!(lines.len() < 30, "old lines rotated away: {}", lines.len());
        assert!(
            String::from_utf8_lossy(lines.last().unwrap()).contains("line-29"),
            "newest line retained"
        );
    }

    #[test]
    fn test_reconstruct_lines_with_stream_keeps_interleaving() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-ctr.log");
        let ts = "2026-10-28T16:03:41.284873688+00:00";
        std::fs::write(
            &path,
            format!(
                "{ts} stdout F out1\n{ts} stderr F err1\n{ts} stdout F out2\n{ts} stderr F err2\n"
            ),
        )
        .unwrap();
        let entries = read_k8s_log_entries(&path).unwrap();
        let lines = reconstruct_k8s_lines_with_stream(&entries, true);
        let got: Vec<(bool, String)> = lines
            .iter()
            .map(|(is_err, _, l)| (*is_err, String::from_utf8_lossy(l).to_string()))
            .collect();
        assert_eq!(
            got,
            vec![
                (false, "out1".to_string()),
                (true, "err1".to_string()),
                (false, "out2".to_string()),
                (true, "err2".to_string()),
            ]
        );
    }

    #[test]
    fn test_reconstruct_lines_with_stream_partial_per_stream() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-ctr.log");
        let ts = "2026-10-28T16:03:41.284873688+00:00";
        std::fs::write(
            &path,
            format!("{ts} stdout P part\n{ts} stderr F err\n{ts} stdout F ial\n"),
        )
        .unwrap();
        let entries = read_k8s_log_entries(&path).unwrap();
        let lines = reconstruct_k8s_lines_with_stream(&entries, true);
        let got: Vec<(bool, String)> = lines
            .iter()
            .map(|(is_err, _, l)| (*is_err, String::from_utf8_lossy(l).to_string()))
            .collect();
        assert_eq!(
            got,
            vec![(true, "err".to_string()), (false, "partial".to_string())]
        );
    }

    #[test]
    fn test_parse_logs_relative_since() {
        let dt = parse_logs_time_filter("-1s").unwrap();
        assert!(dt < Utc::now());
    }

    #[test]
    fn test_validate_logs_time_filters_rejects_garbage() {
        assert!(validate_logs_time_filters(Some("bogus"), None).is_err());
        assert!(validate_logs_time_filters(None, Some("bogus")).is_err());
        assert!(validate_logs_time_filters(Some("1h"), None).is_ok());
        assert!(validate_logs_time_filters(None, Some("2999-01-01T00:00:00Z")).is_ok());
        assert!(validate_logs_time_filters(None, Some("3s")).is_ok());
        assert!(validate_logs_time_filters(None, None).is_ok());
    }
}
