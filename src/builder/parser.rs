use crate::health::HealthConfig;
use anyhow::{Context, Result, anyhow};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Instruction {
    From {
        image: String,
        as_stage: Option<String>,
    },
    Run(String),
    Copy {
        from_stage: Option<String>,
        chown: Option<String>,
        chmod: Option<String>,
        src: Vec<String>,
        dest: String,
    },
    Add {
        chown: Option<String>,
        chmod: Option<String>,
        checksum: Option<String>,
        src: Vec<String>,
        dest: String,
    },
    /// COPY <<EOF /dest heredoc: (name, content, expand_vars) per file.
    CopyHeredoc {
        chown: Option<String>,
        chmod: Option<String>,
        files: Vec<(String, String, bool)>,
        dest: String,
    },
    Workdir(String),
    Env {
        key: String,
        value: String,
    },
    Cmd(Vec<String>),
    Entrypoint(Vec<String>),
    Expose(u16),
    ExposeRaw(String),
    Label {
        key: String,
        value: String,
    },
    Healthcheck(HealthConfig),
    Arg {
        name: String,
        default: Option<String>,
    },
    User(String),
    Volume(Vec<String>),
    StopSignal(String),
    Shell(Vec<String>),
    OnBuild(Box<Instruction>),
}

pub fn valid_signal_name(raw: &str) -> bool {
    let t = raw.trim();
    if let Ok(n) = t.parse::<i64>() {
        return (1..=64).contains(&n);
    }
    let name = t.to_ascii_uppercase();
    let name = name.strip_prefix("SIG").unwrap_or(&name);
    matches!(
        name,
        "HUP"
            | "INT"
            | "QUIT"
            | "ILL"
            | "TRAP"
            | "ABRT"
            | "IOT"
            | "BUS"
            | "FPE"
            | "KILL"
            | "USR1"
            | "SEGV"
            | "USR2"
            | "PIPE"
            | "ALRM"
            | "TERM"
            | "STKFLT"
            | "CHLD"
            | "CONT"
            | "STOP"
            | "TSTP"
            | "TTIN"
            | "TTOU"
            | "URG"
            | "XCPU"
            | "XFSZ"
            | "VTALRM"
            | "PROF"
            | "WINCH"
            | "IO"
            | "POLL"
            | "LOST"
            | "PWR"
            | "SYS"
            | "UNUSED"
            | "RTMIN"
            | "RTMAX"
    ) || name
        .strip_prefix("RTMIN+")
        .is_some_and(|n| n.parse::<u32>().is_ok_and(|v| v <= 30))
        || name
            .strip_prefix("RTMAX-")
            .is_some_and(|n| n.parse::<u32>().is_ok_and(|v| v <= 30))
}

fn parse_health_duration_secs(flag: &str, val: &str) -> Result<u64> {
    let v = val.trim();
    let (num, mult) = if let Some(n) = v.strip_suffix("ms") {
        (n, 0.001f64)
    } else if let Some(n) = v.strip_suffix('s') {
        (n, 1.0)
    } else if let Some(n) = v.strip_suffix('m') {
        (n, 60.0)
    } else if let Some(n) = v.strip_suffix('h') {
        (n, 3600.0)
    } else {
        (v, 1.0)
    };
    match num.trim().parse::<f64>() {
        Ok(n) if n > 0.0 => Ok((n * mult).ceil() as u64),
        _ => Err(anyhow!(
            "invalid HEALTHCHECK {} value {:?}: expected a positive duration such as 30s",
            flag,
            val
        )),
    }
}

pub struct DockerfileParser;

impl DockerfileParser {
    pub fn parse_file(path: &Path) -> Result<Vec<Instruction>> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read Dockerfile at {:?}", path))?;
        Self::parse_str(&content)
    }

    pub fn parse_str(content: &str) -> Result<Vec<Instruction>> {
        let mut instructions = Vec::new();
        let mut current_line = String::new();
        let raw_lines: Vec<&str> = content.lines().collect();
        let mut index = 0;

        while index < raw_lines.len() {
            let raw_line = raw_lines[index];
            index += 1;
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            if let Some(stripped) = line.strip_suffix('\\') {
                current_line.push_str(stripped.trim());
                current_line.push(' ');
                continue;
            } else {
                current_line.push_str(line);
            }

            let full_line = current_line.trim().to_string();
            current_line.clear();
            if full_line.is_empty() {
                continue;
            }
            // Heredocs (issue #560): COPY/RUN <<EOF consume raw body lines
            // until each delimiter, in order. Bodies are not instructions.
            let heredocs = detect_heredocs(&full_line);
            if heredocs.is_empty() {
                instructions.extend(Self::parse_line(&full_line)?);
                continue;
            }
            let mut bodies: Vec<(String, String, bool)> = Vec::new();
            for spec in &heredocs {
                let mut body = String::new();
                let mut terminated = false;
                while index < raw_lines.len() {
                    let body_line = raw_lines[index];
                    index += 1;
                    let candidate = if spec.strip_tabs {
                        body_line.trim_start_matches('\t')
                    } else {
                        body_line
                    };
                    if candidate.trim_end() == spec.delimiter {
                        terminated = true;
                        break;
                    }
                    if spec.strip_tabs {
                        body.push_str(body_line.trim_start_matches('\t'));
                    } else {
                        body.push_str(body_line);
                    }
                    body.push('\n');
                }
                if !terminated {
                    return Err(anyhow!(
                        "unterminated heredoc: delimiter {} not found",
                        spec.delimiter
                    ));
                }
                bodies.push((spec.delimiter.clone(), body, !spec.quoted));
            }
            instructions.extend(Self::parse_heredoc_line(&full_line, bodies)?);
        }

        Ok(instructions)
    }

    fn parse_heredoc_line(
        line: &str,
        bodies: Vec<(String, String, bool)>,
    ) -> Result<Vec<Instruction>> {
        let trimmed = line.trim();
        let (keyword, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((k, r)) => (k.to_uppercase(), r.trim()),
            None => (trimmed.to_uppercase(), ""),
        };
        match keyword.as_str() {
            "RUN" => {
                // Keep leading --mount flags, replace the heredoc marker
                // with the script body for the shell to execute.
                let mut prefix = String::new();
                let mut remainder = rest;
                while let Some(after) = remainder.strip_prefix("--mount=") {
                    match after.split_once(char::is_whitespace) {
                        Some((flag, tail)) => {
                            prefix.push_str(&format!("--mount={} ", flag));
                            remainder = tail.trim_start();
                        }
                        None => break,
                    }
                }
                let script = bodies
                    .into_iter()
                    .map(|(_, body, _)| body)
                    .collect::<Vec<_>>()
                    .join("");
                Ok(vec![Instruction::Run(format!("{}{}", prefix, script))])
            }
            "COPY" => {
                let flags = parse_copy_flags(rest, true)?;
                let parts: Vec<String> = parse_array_or_words(&flags.remainder)
                    .into_iter()
                    .filter(|p| !is_heredoc_marker(p))
                    .collect();
                if parts.len() != 1 {
                    return Err(anyhow!("COPY heredoc requires exactly one destination"));
                }
                Ok(vec![Instruction::CopyHeredoc {
                    chown: flags.chown,
                    chmod: flags.chmod,
                    files: bodies,
                    dest: parts[0].clone(),
                }])
            }
            other => Err(anyhow!(
                "heredocs are only supported for COPY and RUN, not {}",
                other
            )),
        }
    }

    fn parse_line(line: &str) -> Result<Vec<Instruction>> {
        let trimmed = line.trim();
        let (keyword, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((k, r)) => (k.to_uppercase(), r.trim()),
            None => (trimmed.to_uppercase(), ""),
        };

        match keyword.as_str() {
            "FROM" => {
                let mut parts: Vec<&str> = rest.split_whitespace().collect();
                while parts.first().is_some_and(|p| p.starts_with("--")) {
                    let flag = parts.remove(0);
                    if !flag.contains('=') && !parts.is_empty() {
                        parts.remove(0);
                    }
                }
                if parts.is_empty() {
                    return Err(anyhow!("FROM instruction requires an image name"));
                }
                let image = parts[0].to_string();
                let as_stage = if parts.len() >= 3 && parts[1].eq_ignore_ascii_case("AS") {
                    Some(parts[2].to_string())
                } else {
                    None
                };
                Ok(vec![Instruction::From { image, as_stage }])
            }
            "RUN" => Ok(vec![Instruction::Run(rest.to_string())]),
            "COPY" => {
                let flags = parse_copy_flags(rest, true)?;
                let parts = parse_array_or_words(&flags.remainder);
                if parts.len() < 2 {
                    return Err(anyhow!(
                        "COPY requires at least one source and a destination"
                    ));
                }
                let dest = parts.last().unwrap().clone();
                let src = parts[..parts.len() - 1].to_vec();
                Ok(vec![Instruction::Copy {
                    from_stage: flags.from_stage,
                    chown: flags.chown,
                    chmod: flags.chmod,
                    src,
                    dest,
                }])
            }
            "ADD" => {
                let flags = parse_copy_flags(rest, false)?;
                let parts = parse_array_or_words(&flags.remainder);
                if parts.len() < 2 {
                    return Err(anyhow!(
                        "ADD requires at least one source and a destination"
                    ));
                }
                let dest = parts.last().unwrap().clone();
                let src = parts[..parts.len() - 1].to_vec();
                Ok(vec![Instruction::Add {
                    chown: flags.chown,
                    chmod: flags.chmod,
                    checksum: flags.checksum,
                    src,
                    dest,
                }])
            }
            "WORKDIR" => Ok(vec![Instruction::Workdir(rest.to_string())]),
            "ENV" => {
                let pairs = parse_key_value_pairs(rest);
                if pairs.is_empty()
                    || rest.trim_start().starts_with('=')
                    || pairs.iter().any(|(k, _)| k.trim().is_empty())
                {
                    return Err(anyhow!(
                        "invalid ENV instruction {:?}: environment variable name must not be empty",
                        rest
                    ));
                }
                let mut insts = Vec::new();
                for (k, v) in pairs {
                    insts.push(Instruction::Env { key: k, value: v });
                }
                Ok(insts)
            }
            "ARG" => {
                if rest.trim().is_empty() || rest.trim_start().starts_with('=') {
                    return Err(anyhow!(
                        "invalid ARG instruction {:?}: argument name must not be empty",
                        rest
                    ));
                }
                if let Some((name, default)) = rest.split_once('=') {
                    Ok(vec![Instruction::Arg {
                        name: name.trim().to_string(),
                        default: Some(default.trim().to_string()),
                    }])
                } else {
                    Ok(vec![Instruction::Arg {
                        name: rest.trim().to_string(),
                        default: None,
                    }])
                }
            }
            "CMD" => {
                let trimmed = rest.trim();
                let cmd = if trimmed.starts_with('[') {
                    parse_array_or_words(trimmed)
                } else {
                    vec!["/bin/sh".to_string(), "-c".to_string(), trimmed.to_string()]
                };
                Ok(vec![Instruction::Cmd(cmd)])
            }
            "ENTRYPOINT" => {
                let trimmed = rest.trim();
                let ep = if trimmed.starts_with('[') {
                    parse_array_or_words(trimmed)
                } else {
                    vec!["/bin/sh".to_string(), "-c".to_string(), trimmed.to_string()]
                };
                Ok(vec![Instruction::Entrypoint(ep)])
            }
            "EXPOSE" => {
                let parts = parse_words(rest);
                if parts.is_empty() {
                    return Err(anyhow!("Invalid EXPOSE port"));
                }
                let mut insts = Vec::new();
                for raw in parts {
                    let (port_part, proto_part) = match raw.split_once('/') {
                        Some((p, proto)) => (p, Some(proto.to_lowercase())),
                        None => (raw.as_str(), None),
                    };
                    let is_valid_port_or_range = port_part.starts_with('$')
                        || port_part.parse::<u16>().is_ok()
                        || port_part.split_once('-').is_some_and(|(a, b)| {
                            a.parse::<u16>().is_ok() && b.parse::<u16>().is_ok()
                        });
                    if !is_valid_port_or_range {
                        return Err(anyhow!("Invalid EXPOSE port number: {}", raw));
                    }
                    if proto_part.is_none() || proto_part.as_deref() == Some("tcp") {
                        if let Ok(port) = port_part.parse::<u16>() {
                            insts.push(Instruction::Expose(port));
                            continue;
                        }
                    }
                    let spec = match proto_part {
                        Some(proto) => format!("{}/{}", port_part, proto),
                        None => format!("{}/tcp", port_part),
                    };
                    insts.push(Instruction::ExposeRaw(spec));
                }
                Ok(insts)
            }
            "LABEL" => {
                if rest.trim_start().starts_with('=') {
                    return Err(anyhow!("LABEL key must not be empty"));
                }
                let pairs = parse_key_value_pairs(rest);
                if rest.trim_start().starts_with('=')
                    || pairs.iter().any(|(k, _)| k.trim().is_empty())
                {
                    return Err(anyhow!(
                        "invalid LABEL instruction {:?}: label key must not be empty",
                        rest
                    ));
                }
                let mut insts = Vec::new();
                for (k, v) in pairs {
                    if k.trim().is_empty() {
                        return Err(anyhow!("LABEL key must not be empty"));
                    }
                    insts.push(Instruction::Label { key: k, value: v });
                }
                Ok(insts)
            }
            "HEALTHCHECK" => {
                let trimmed_rest = rest.trim();
                if trimmed_rest.eq_ignore_ascii_case("NONE") {
                    Ok(vec![Instruction::Healthcheck(HealthConfig {
                        test: Vec::new(),
                        ..Default::default()
                    })])
                } else {
                    let mut config = HealthConfig::default();
                    let mut current = trimmed_rest;
                    while current.starts_with("--") {
                        if let Some((flag, rem)) = current.split_once(char::is_whitespace) {
                            if let Some((name, val)) = flag.split_once('=') {
                                match name {
                                    "--interval" => {
                                        config.interval_secs =
                                            parse_health_duration_secs(name, val)?;
                                    }
                                    "--timeout" => {
                                        config.timeout_secs =
                                            parse_health_duration_secs(name, val)?;
                                    }
                                    "--start-period" => {
                                        config.start_period_secs =
                                            parse_health_duration_secs(name, val)?;
                                    }
                                    "--start-interval" => {
                                        let _ = parse_health_duration_secs(name, val)?;
                                    }
                                    "--retries" => match val.parse::<i64>() {
                                        Ok(r) if r >= 1 => config.retries = r as u32,
                                        _ => {
                                            return Err(anyhow!(
                                                "invalid HEALTHCHECK --retries value {:?}: expected a positive integer",
                                                val
                                            ));
                                        }
                                    },
                                    other => {
                                        return Err(anyhow!(
                                            "unknown HEALTHCHECK flag {:?}",
                                            other
                                        ));
                                    }
                                }
                            }
                            current = rem.trim();
                        } else {
                            break;
                        }
                    }

                    let cmd = if let Some(stripped) = current.strip_prefix("CMD ") {
                        let s = stripped.trim();
                        if s.starts_with('[') && s.ends_with(']') {
                            let mut v = vec!["CMD".to_string()];
                            v.extend(parse_array_or_words(s));
                            v
                        } else {
                            vec!["CMD-SHELL".to_string(), s.to_string()]
                        }
                    } else {
                        parse_array_or_words(current)
                    };
                    config.test = cmd;
                    Ok(vec![Instruction::Healthcheck(config)])
                }
            }
            "USER" => Ok(vec![Instruction::User(rest.to_string())]),
            "VOLUME" => {
                let vols = if rest.starts_with('[') && rest.ends_with(']') {
                    serde_json::from_str::<Vec<String>>(rest)
                        .map_err(|e| anyhow!("VOLUME requires a JSON array of paths: {}", e))?
                } else {
                    parse_array_or_words(rest)
                };
                for v in &vols {
                    if !v.starts_with('/') && !v.starts_with('$') {
                        return Err(anyhow!("VOLUME path {:?} must be an absolute path", v));
                    }
                }
                Ok(vec![Instruction::Volume(vols)])
            }
            "STOPSIGNAL" => {
                if !valid_signal_name(rest) {
                    return Err(anyhow!(
                        "invalid STOPSIGNAL {:?}: not a known signal",
                        rest.trim()
                    ));
                }
                Ok(vec![Instruction::StopSignal(rest.trim().to_string())])
            }
            "SHELL" => {
                let trimmed = rest.trim();
                let shell: Vec<String> = serde_json::from_str(trimmed).map_err(|_| {
                    anyhow!("SHELL requires a JSON array, for example SHELL [\"/bin/sh\", \"-c\"]")
                })?;
                if shell.is_empty() || shell.iter().any(|s| s.trim().is_empty()) {
                    return Err(anyhow!("SHELL requires a non-empty JSON array"));
                }
                Ok(vec![Instruction::Shell(shell)])
            }
            "ONBUILD" => {
                let insts = Self::parse_line(rest)?;
                if insts.len() != 1 {
                    return Err(anyhow!("ONBUILD requires exactly one instruction"));
                }
                match &insts[0] {
                    Instruction::From { .. } => {
                        return Err(anyhow!("ONBUILD FROM is not allowed"));
                    }
                    Instruction::OnBuild(_) => {
                        return Err(anyhow!("ONBUILD ONBUILD is not allowed"));
                    }
                    _ => {}
                }
                Ok(vec![Instruction::OnBuild(Box::new(insts[0].clone()))])
            }
            other => Err(anyhow!("Unsupported Dockerfile instruction: {}", other)),
        }
    }
}

struct HeredocSpec {
    delimiter: String,
    strip_tabs: bool,
    quoted: bool,
}

fn is_heredoc_marker(token: &str) -> bool {
    parse_heredoc_marker(token).is_some()
}

fn parse_heredoc_marker(token: &str) -> Option<HeredocSpec> {
    let rest = token.strip_prefix("<<")?;
    let (strip_tabs, rest) = match rest.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, rest),
    };
    let (quoted, name) = if rest.len() >= 2
        && ((rest.starts_with('\'') && rest.ends_with('\''))
            || (rest.starts_with('"') && rest.ends_with('"')))
    {
        (true, &rest[1..rest.len() - 1])
    } else {
        (false, rest)
    };
    if name.is_empty()
        || !name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    Some(HeredocSpec {
        delimiter: name.to_string(),
        strip_tabs,
        quoted,
    })
}

fn detect_heredocs(line: &str) -> Vec<HeredocSpec> {
    let trimmed = line.trim();
    let keyword = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    if keyword != "COPY" && keyword != "RUN" {
        return Vec::new();
    }
    trimmed
        .split_whitespace()
        .filter_map(parse_heredoc_marker)
        .collect()
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CopyFlags {
    pub from_stage: Option<String>,
    pub chown: Option<String>,
    pub chmod: Option<String>,
    pub checksum: Option<String>,
    pub link: bool,
    pub remainder: String,
}

/// Parse leading COPY/ADD flags (`--from=`, `--chown=`, `--chmod=`) in any
/// order. Unknown flags are an error naming the flag, instead of being
/// treated as a source file that does not exist.
pub fn parse_copy_flags(rest: &str, allow_from: bool) -> Result<CopyFlags> {
    let instruction = if allow_from { "COPY" } else { "ADD" };
    let mut flags = CopyFlags::default();
    let mut current = rest.trim();
    while let Some(stripped) = current.strip_prefix("--") {
        let (flag, remainder) = match stripped.split_once(char::is_whitespace) {
            Some((flag, remainder)) => (flag, remainder.trim()),
            None => (stripped, ""),
        };
        let name = flag.split('=').next().unwrap_or(flag);
        let known = name == "chown"
            || name == "chmod"
            || (!allow_from && name == "checksum")
            || (allow_from && (name == "from" || name == "link"));
        if !known {
            return Err(anyhow!("unknown {} flag: --{}", instruction, name));
        }
        if name == "link" {
            // BuildKit --link copies into an independent layer; copying
            // normally gives the same resulting filesystem.
            let value = flag.split_once('=').map(|(_, v)| v).unwrap_or("true");
            flags.link = !matches!(value, "false" | "0");
            current = remainder;
            continue;
        }
        let (_, value) = flag
            .split_once('=')
            .ok_or_else(|| anyhow!("{} flag --{} requires a value", instruction, flag))?;
        if value.is_empty() {
            return Err(anyhow!(
                "{} flag --{} requires a non-empty value",
                instruction,
                name
            ));
        }
        match name {
            "from" => flags.from_stage = Some(value.to_string()),
            "chown" => flags.chown = Some(value.to_string()),
            "chmod" => flags.chmod = Some(value.to_string()),
            "checksum" => flags.checksum = Some(value.to_string()),
            _ => unreachable!(),
        }
        current = remainder;
    }
    flags.remainder = current.to_string();
    Ok(flags)
}

pub fn parse_words(s: &str) -> Vec<String> {
    s.split_whitespace()
        .map(|w| w.trim_matches('"').to_string())
        .collect()
}

pub fn parse_array_or_words(s: &str) -> Vec<String> {
    if s.starts_with('[') && s.ends_with(']') {
        if let Ok(vec) = serde_json::from_str::<Vec<String>>(s) {
            return vec;
        }
    }
    parse_words(s)
}

pub fn parse_key_value_pairs(rest: &str) -> Vec<(String, String)> {
    let first_token = rest.split_whitespace().next().unwrap_or("");
    if !first_token.contains('=') {
        if let Some((k, v)) = rest.split_once(char::is_whitespace) {
            let key = k.trim().to_string();
            let val = v
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .replace("\\$", "$");
            return vec![(key, val)];
        }
        return Vec::new();
    }

    let mut pairs = Vec::new();
    let chars: Vec<char> = rest.chars().collect();
    let mut i = 0;
    let n = chars.len();

    while i < n {
        while i < n && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }

        let mut key = String::new();
        while i < n && chars[i] != '=' && !chars[i].is_whitespace() {
            key.push(chars[i]);
            i += 1;
        }

        while i < n && chars[i].is_whitespace() {
            i += 1;
        }
        if i < n && chars[i] == '=' {
            i += 1;
        }

        while i < n && chars[i].is_whitespace() {
            i += 1;
        }

        let mut val = String::new();
        if i < n && (chars[i] == '"' || chars[i] == '\'') {
            let quote = chars[i];
            i += 1;
            while i < n && chars[i] != quote {
                if chars[i] == '\\' && i + 1 < n {
                    i += 1;
                }
                val.push(chars[i]);
                i += 1;
            }
            if i < n && chars[i] == quote {
                i += 1;
            }
        } else {
            while i < n && !chars[i].is_whitespace() {
                val.push(chars[i]);
                i += 1;
            }
        }

        if !key.is_empty() {
            pairs.push((key, val));
        }
    }
    pairs
}

#[cfg(test)]
mod copy_flag_tests {
    use super::*;

    #[test]
    fn copy_chown_and_chmod_flags_parse_in_any_order() {
        let insts = DockerfileParser::parse_str(
            "FROM alpine\nCOPY --chmod=600 --chown=1000:1000 f.txt /f.txt\n",
        )
        .unwrap();
        assert_eq!(
            insts[1],
            Instruction::Copy {
                from_stage: None,
                chown: Some("1000:1000".to_string()),
                chmod: Some("600".to_string()),
                src: vec!["f.txt".to_string()],
                dest: "/f.txt".to_string(),
            }
        );
    }

    #[test]
    fn copy_from_with_chown_and_json_array_form() {
        let insts = DockerfileParser::parse_str(
            "FROM alpine AS build\nFROM alpine\nCOPY --from=build --chown=app:app [\"/out/server\", \"/server\"]\n",
        )
        .unwrap();
        assert_eq!(
            insts[2],
            Instruction::Copy {
                from_stage: Some("build".to_string()),
                chown: Some("app:app".to_string()),
                chmod: None,
                src: vec!["/out/server".to_string()],
                dest: "/server".to_string(),
            }
        );
    }

    #[test]
    fn add_chown_chmod_flags_parse() {
        let insts =
            DockerfileParser::parse_str("FROM alpine\nADD --chown=1000 --chmod=755 a.tar /app/\n")
                .unwrap();
        assert_eq!(
            insts[1],
            Instruction::Add {
                chown: Some("1000".to_string()),
                chmod: Some("755".to_string()),
                checksum: None,
                src: vec!["a.tar".to_string()],
                dest: "/app/".to_string(),
            }
        );
    }

    #[test]
    fn add_checksum_flag_parses() {
        let sum = "a".repeat(64);
        let insts = DockerfileParser::parse_str(&format!(
            "FROM alpine\nADD --checksum=sha256:{sum} add.txt /add.txt\n"
        ))
        .unwrap();
        assert!(matches!(
            &insts[1],
            Instruction::Add { checksum: Some(c), src, dest, .. }
                if c == &format!("sha256:{sum}") && src == &vec!["add.txt".to_string()] && dest == "/add.txt"
        ));
        // --checksum is ADD-only, like BuildKit.
        assert!(
            DockerfileParser::parse_str("FROM alpine\nCOPY --checksum=sha256:abc f.txt /f.txt\n")
                .is_err()
        );
    }

    #[test]
    fn copy_link_flag_is_accepted() {
        let parsed =
            DockerfileParser::parse_str("FROM alpine\nCOPY --link f.txt /f.txt\n").unwrap();
        assert!(matches!(
            &parsed[1],
            Instruction::Copy { src, dest, .. } if src == &vec!["f.txt".to_string()] && dest == "/f.txt"
        ));
        let flags = parse_copy_flags("--link=true --chown=1000 f.txt /f.txt", true).unwrap();
        assert!(flags.link);
        assert_eq!(flags.chown.as_deref(), Some("1000"));
    }

    #[test]
    fn unknown_copy_flag_errors_as_flag_not_source() {
        let err =
            DockerfileParser::parse_str("FROM alpine\nCOPY --bogus f.txt /f.txt\n").unwrap_err();
        assert!(
            err.to_string().contains("unknown COPY flag: --bogus"),
            "{err}"
        );
        let err =
            DockerfileParser::parse_str("FROM alpine\nCOPY --chown f.txt /f.txt\n").unwrap_err();
        assert!(err.to_string().contains("--chown"), "{err}");
    }

    #[test]
    fn heredoc_copy_and_run_parse() {
        let insts = DockerfileParser::parse_str(
            "FROM alpine:latest\nCOPY <<EOF /hello.txt\nhello-heredoc\nEOF\nRUN <<SCRIPT\necho hi > /hi.txt\nSCRIPT\nCMD [\"cat\",\"/hello.txt\"]\n",
        )
        .unwrap();
        assert!(matches!(
            &insts[1],
            Instruction::CopyHeredoc { files, dest, .. }
                if dest == "/hello.txt" && files[0].1 == "hello-heredoc\n"
        ));
        assert!(matches!(
            &insts[2],
            Instruction::Run(cmd) if cmd.contains("echo hi > /hi.txt")
        ));
    }

    #[test]
    fn heredoc_multiple_quoted_and_strip_tabs() {
        let insts = DockerfileParser::parse_str(
            "FROM alpine:latest\nCOPY <<-'EOF1' <<EOF2 /dir/\n\tfirst\nEOF1\nsecond $VAR\nEOF2\n",
        )
        .unwrap();
        match &insts[1] {
            Instruction::CopyHeredoc { files, dest, .. } => {
                assert_eq!(dest, "/dir/");
                assert_eq!(files.len(), 2);
                assert_eq!(files[0].1, "first\n");
                assert!(!files[0].2, "quoted delimiter disables expansion");
                assert!(files[1].2);
            }
            other => panic!("expected CopyHeredoc, got {other:?}"),
        }
    }

    #[test]
    fn heredoc_unterminated_errors() {
        let err = DockerfileParser::parse_str(
            "FROM alpine:latest\nCOPY <<EOF /hello.txt\nnever closed\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("unterminated heredoc"), "{err}");
    }
}
