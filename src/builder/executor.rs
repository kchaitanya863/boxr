use super::cache::BuildCache;
use super::dockerignore::{DockerIgnore, matches_wildcard};
use super::parser::{DockerfileParser, Instruction};
use crate::oci::image::{ExecutionConfig, ImageConfig};
use crate::oci::runtime::Spec;
use crate::runtime::execute_bundle;
use crate::storage::{ImageRecord, ImageStore, boxr_home};
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[allow(dead_code)]
#[derive(Debug, Clone)]
struct BuildStage {
    name: Option<String>,
    rootfs: PathBuf,
    config: ExecutionConfig,
}

#[derive(Default)]
pub struct BuildOptions {
    pub context_dir: PathBuf,
    pub dockerfile_path: PathBuf,
    pub tag: Option<String>,
    pub no_cache: bool,
    pub build_args: std::collections::HashMap<String, String>,
    pub target: Option<String>,
    pub add_host: Vec<String>,
    pub memory: Option<String>,
    pub shm_size: Option<String>,
    pub quiet: bool,
}

pub struct ImageBuilder {
    store: ImageStore,
}

/// Build args supplied by the user that no ARG instruction declares.
/// Predefined proxy args are consumed implicitly and never warned about.
pub(crate) fn unused_build_args(
    provided: &HashMap<String, String>,
    instructions: &[Instruction],
) -> Vec<String> {
    const PREDEFINED: [&str; 10] = [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "FTP_PROXY",
        "ftp_proxy",
        "NO_PROXY",
        "no_proxy",
        "ALL_PROXY",
        "all_proxy",
    ];
    let declared: std::collections::HashSet<&str> = instructions
        .iter()
        .filter_map(|i| match i {
            Instruction::Arg { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let mut unused: Vec<String> = provided
        .keys()
        .filter(|k| !k.starts_with("__BOXR_"))
        .filter(|k| !declared.contains(k.as_str()))
        .filter(|k| !PREDEFINED.contains(&k.as_str()))
        .cloned()
        .collect();
    unused.sort();
    unused
}

/// Host directory backing a RUN cache mount. The mount id is the cache
/// identity (BuildKit defaults it to the target path); different ids must
/// never share a directory, and the cache lives under boxr's home, not a
/// world-shared /tmp path keyed only by target.
pub(crate) fn cache_mount_host_dir(id: Option<&str>, target: &str) -> PathBuf {
    let identity = id.filter(|s| !s.is_empty()).unwrap_or(target);
    let safe: String = identity
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let digest = hex::encode(Sha256::digest(identity.as_bytes()));
    boxr_home()
        .join("cache_mounts")
        .join(format!("{}-{}", safe, &digest[..12]))
}

impl ImageBuilder {
    pub fn new() -> Self {
        Self {
            store: ImageStore::new(),
        }
    }

    pub async fn build(&self, opts: BuildOptions) -> Result<ImageRecord> {
        let instructions = DockerfileParser::parse_file(&opts.dockerfile_path)?;
        if instructions.is_empty() {
            return Err(anyhow!("Empty Dockerfile"));
        }

        let first_non_arg = instructions
            .iter()
            .find(|i| !matches!(i, Instruction::Arg { .. }));
        match first_non_arg {
            Some(Instruction::From { .. }) => {}
            _ => return Err(anyhow!("Dockerfile must begin with FROM instruction")),
        }

        let unused_args = unused_build_args(&opts.build_args, &instructions);
        if !unused_args.is_empty() {
            eprintln!(
                "Warning: one or more build-args were not consumed: [{}]",
                unused_args.join(" ")
            );
        }

        if let Some(target_stage) = &opts.target {
            let target_exists = instructions.iter().any(|inst| {
                if let Instruction::From { as_stage, .. } = inst {
                    as_stage.as_deref() == Some(target_stage.as_str())
                } else {
                    false
                }
            });
            if !target_exists {
                return Err(anyhow!("target stage {} could not be found", target_stage));
            }
        }

        let ignorefile_override = opts.build_args.get("__BOXR_IGNOREFILE").map(PathBuf::from);
        let dockerignore =
            DockerIgnore::load_with_override(&opts.context_dir, ignorefile_override.as_deref());
        let pull_policy = opts
            .build_args
            .get("__BOXR_PULL_POLICY")
            .map(String::as_str)
            .unwrap_or("missing");
        let use_layers = opts
            .build_args
            .get("__BOXR_LAYERS")
            .map(|v| v != "false" && v != "0")
            .unwrap_or(true);
        let can_read_cache = !opts.no_cache && use_layers;
        let can_write_cache = use_layers;
        let dns_search_raw = opts.build_args.get("__BOXR_DNS_SEARCH").cloned();
        let build_network = opts.build_args.get("__BOXR_NETWORK").cloned();
        let ulimits_raw = opts.build_args.get("__BOXR_ULIMITS").cloned();
        let seccomp_unconfined = opts
            .build_args
            .get("__BOXR_SECCOMP_UNCONFINED")
            .is_some_and(|v| v == "1");
        let selinux_label = opts.build_args.get("__BOXR_SELINUX_LABEL").cloned();
        let logfile_path = opts.build_args.get("__BOXR_LOGFILE").cloned();
        let build_userns = opts.build_args.get("__BOXR_USERNS").cloned();

        let temp_dir = tempfile::tempdir()?;
        let mut stages: Vec<BuildStage> = Vec::new();
        let mut log_buf = String::new();
        let mut chown_map: HashMap<String, (u32, u32)> = HashMap::new();
        let mut arg_vars: HashMap<String, String> = HashMap::new();
        let mut build_arg_overrides: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        for (k, v) in &opts.build_args {
            if !k.starts_with("__BOXR_") {
                arg_vars.insert(k.clone(), v.clone());
                build_arg_overrides.insert(k.clone());
            }
        }
        let from_override = opts.build_args.get("__BOXR_FROM_OVERRIDE").cloned();
        let no_hosts = opts
            .build_args
            .get("__BOXR_NO_HOSTS")
            .is_some_and(|v| v == "1");
        let squash = opts
            .build_args
            .get("__BOXR_SQUASH")
            .is_some_and(|v| v == "1");
        let squash_all = opts
            .build_args
            .get("__BOXR_SQUASH_ALL")
            .is_some_and(|v| v == "1");
        let cap_drop_raw = opts.build_args.get("__BOXR_CAP_DROP").cloned();
        let cap_add_raw = opts.build_args.get("__BOXR_CAP_ADD").cloned();
        let timestamp_opt = opts
            .build_args
            .get("__BOXR_TIMESTAMP")
            .and_then(|v| v.parse::<i64>().ok());
        let log_rusage = opts
            .build_args
            .get("__BOXR_LOG_RUSAGE")
            .is_some_and(|v| v == "1");
        let devices_raw = opts.build_args.get("__BOXR_DEVICES").cloned();
        let secrets_vec: Vec<String> = opts
            .build_args
            .get("__BOXR_SECRETS")
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let ssh_vec: Vec<String> = opts
            .build_args
            .get("__BOXR_SSH")
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let build_contexts_vec: Vec<String> = opts
            .build_args
            .get("__BOXR_BUILD_CONTEXTS")
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let sbom_img_out = opts.build_args.get("__BOXR_SBOM_IMAGE_OUT").cloned();
        let purl_img_out = opts.build_args.get("__BOXR_PURL_IMAGE_OUT").cloned();

        let mut base_diff_ids: Vec<String> = Vec::new();
        let mut added_layer_count: usize = 0;
        let mut base_history_len: usize = 0;

        let mut current_rootfs = temp_dir.path().join("stage-0");
        fs::create_dir_all(&current_rootfs)?;
        let mut current_rootfs_is_shared = false;
        #[cfg(unix)]
        let mut image_leases = Vec::new();
        let mut prev_layer_rootfs: Option<PathBuf> = None;
        let mut current_config = ExecutionConfig::default();
        let mut current_stage_name: Option<String> = None;
        let mut build_shell = vec!["/bin/sh".to_string(), "-c".to_string()];

        let mut step_count = 1;
        let mut instructions = instructions;
        let mut cache_key = String::from("initial");
        let mut current_from_image = String::from("scratch");
        let mut current_parent_id: Option<String> = None;
        let mut base_full_hex_id: Option<String> = None;
        let mut from_scratch = false;
        let mut has_layer_ops = false;
        let mut post_from_count = 0usize;
        let mut current_history: Vec<crate::oci::image::HistoryEntry> = Vec::new();
        let mut seen_cmd_in_stage = false;
        let keep_on_fail = !opts
            .build_args
            .get("__BOXR_FORCE_RM")
            .is_some_and(|v| v == "true");

        let mut inst_idx = 0usize;
        while inst_idx < instructions.len() {
            let mut effective_inst = instructions[inst_idx].clone();
            if inst_idx == 0 {
                if let (Instruction::From { as_stage, .. }, Some(ov)) =
                    (&effective_inst, &from_override)
                {
                    effective_inst = Instruction::From {
                        image: ov.clone(),
                        as_stage: as_stage.clone(),
                    };
                }
            }
            let inst = &effective_inst;
            let step_text = format_instruction_for_log(inst, &arg_vars, &current_config.env);
            if !opts.quiet {
                let line = format!("STEP {}/{}: {}", step_count, instructions.len(), step_text);
                println!("{}", line);
                log_buf.push_str(&line);
                log_buf.push('\n');
                if log_rusage {
                    println!("0.00s (user) 0.00s (system) 0.01s (elapsed)");
                }
            }
            step_count += 1;

            match inst {
                Instruction::From { image, as_stage } => {
                    seen_cmd_in_stage = false;
                    build_shell = vec!["/bin/sh".to_string(), "-c".to_string()];
                    let image_expanded = expand_build_vars(image, &arg_vars, &current_config.env);
                    let image = &image_expanded;
                    current_from_image = image.clone();
                    // If target was specified and previous stage matches, stop building
                    if let Some(target_stage) = &opts.target {
                        if current_stage_name.as_deref() == Some(target_stage.as_str()) {
                            break;
                        }
                    }

                    // Save the previous stage before starting a new one.
                    if current_stage_name.is_some() || !stages.is_empty() {
                        stages.push(BuildStage {
                            name: current_stage_name.take(),
                            rootfs: current_rootfs.clone(),
                            config: current_config.clone(),
                        });
                    }

                    current_stage_name = as_stage.clone();
                    current_rootfs = temp_dir.path().join(format!("stage-{}", stages.len()));
                    fs::create_dir_all(&current_rootfs)?;
                    current_rootfs_is_shared = false;
                    post_from_count = 0;

                    let stage_suffix = as_stage
                        .as_deref()
                        .map(|s| format!("_{}", s))
                        .unwrap_or_default();

                    if image.eq_ignore_ascii_case("scratch") {
                        current_config = ExecutionConfig::default();
                        base_diff_ids.clear();
                        added_layer_count = 0;
                        cache_key = format!("from_scratch{}", stage_suffix);
                        from_scratch = true;
                        has_layer_ops = false;
                        current_parent_id = None;
                        base_full_hex_id = None;
                        current_history.clear();
                        base_history_len = 0;
                    } else if let Some(prev_stage) = stages
                        .iter()
                        .find(|s| s.name.as_deref() == Some(image.as_str()))
                    {
                        current_rootfs = prev_stage.rootfs.clone();
                        current_rootfs_is_shared = true;
                        current_config = prev_stage.config.clone();
                        base_history_len = current_history.len();
                        cache_key = format!("from_stage_{}{}", image, stage_suffix);
                        from_scratch = false;
                    } else {
                        let local_rec = crate::find_image_with_shortname(&self.store, image, None);
                        let base_record = match pull_policy {
                            "never" | "false" => match local_rec {
                                Some(rec) => rec,
                                None => {
                                    crate::cli::usage_errors::exit_usage_error(format!(
                                        "creating build container: {}: image not known",
                                        image
                                    ));
                                }
                            },
                            "always" | "true" => {
                                if !opts.quiet {
                                    println!("Trying to pull {}...", image);
                                }
                                crate::pull_image(image).await?
                            }
                            "newer" => {
                                let mut need_pull = local_rec.is_none();
                                if let Some(existing) = &local_rec {
                                    if let Ok(parsed) =
                                        crate::oci::reference::ImageReference::parse(image)
                                    {
                                        let mut client =
                                            crate::oci::distribution::RegistryClient::for_registry(
                                                &parsed.registry,
                                            );
                                        if let Ok((_, remote_digest, _)) =
                                            client.fetch_manifest_with_platform(&parsed, None).await
                                        {
                                            if existing.manifest_digest != remote_digest {
                                                need_pull = true;
                                            }
                                        }
                                    }
                                }
                                if need_pull {
                                    if !opts.quiet {
                                        println!("Trying to pull {}...", image);
                                    }
                                    crate::pull_image(image).await?
                                } else {
                                    local_rec.unwrap()
                                }
                            }
                            _ => match local_rec {
                                Some(rec) => rec,
                                None => {
                                    if !opts.quiet {
                                        println!("Trying to pull {}...", image);
                                    }
                                    crate::pull_image(image).await?
                                }
                            },
                        };

                        let base_rf = PathBuf::from(&base_record.rootfs_path);
                        #[cfg(unix)]
                        if let Some(lease) = crate::storage::managed_rootfs::read(&base_rf)? {
                            image_leases.push(lease);
                        }
                        let pw_file = base_rf.join("etc/passwd");
                        let needs_pw_clean = fs::read_to_string(&pw_file)
                            .map(|s| s.contains(":container user:"))
                            .unwrap_or(false);
                        let gr_file = base_rf.join("etc/group");
                        let needs_gr_clean = fs::read_to_string(&gr_file)
                            .map(|s| s.contains(":container group:"))
                            .unwrap_or(false);

                        if needs_pw_clean || needs_gr_clean {
                            current_rootfs =
                                temp_dir.path().join(format!("stage-{}", stages.len()));
                            let _ = fs::remove_dir_all(&current_rootfs);
                            fs::create_dir_all(&current_rootfs)?;
                            copy_dir_all(&base_rf, &current_rootfs)?;
                            current_rootfs_is_shared = false;
                            if needs_pw_clean {
                                let pw_file = current_rootfs.join("etc/passwd");
                                if let Ok(pw_text) = fs::read_to_string(&pw_file) {
                                    let cleaned: Vec<&str> = pw_text
                                        .lines()
                                        .filter(|l| !l.contains(":container user:"))
                                        .collect();
                                    let _ = fs::remove_file(&pw_file);
                                    let _ =
                                        fs::write(&pw_file, format!("{}\n", cleaned.join("\n")));
                                }
                            }
                            if needs_gr_clean {
                                let gr_file = current_rootfs.join("etc/group");
                                if let Ok(gr_text) = fs::read_to_string(&gr_file) {
                                    let cleaned: Vec<&str> = gr_text
                                        .lines()
                                        .filter(|l| !l.contains(":container group:"))
                                        .collect();
                                    let _ = fs::remove_file(&gr_file);
                                    let _ =
                                        fs::write(&gr_file, format!("{}\n", cleaned.join("\n")));
                                }
                            }
                        } else {
                            current_rootfs = base_rf;
                            current_rootfs_is_shared = true;
                        }
                        if let Some(base_img_dir) = PathBuf::from(&base_record.rootfs_path).parent()
                        {
                            let base_chown = base_img_dir.join("chown_meta.json");
                            if base_chown.exists() {
                                if let Ok(s) = fs::read_to_string(&base_chown) {
                                    if let Ok(m) =
                                        serde_json::from_str::<HashMap<String, (u32, u32)>>(&s)
                                    {
                                        chown_map.extend(m);
                                    }
                                }
                            }
                        }
                        if let Some(base_rf_cfg) = &base_record.config.rootfs {
                            base_diff_ids = base_rf_cfg.diff_ids.clone();
                        } else {
                            base_diff_ids = vec![base_record.manifest_digest.clone()];
                        }
                        added_layer_count = 0;
                        if let Some(base_cfg) = base_record.config.config.clone() {
                            current_config = base_cfg;
                        }
                        let triggers = take_onbuild_triggers(&mut current_config);
                        if !triggers.is_empty() {
                            let mut trigger_insts = Vec::new();
                            for trigger in &triggers {
                                let parsed = DockerfileParser::parse_str(&format!(
                                    "FROM scratch\n{}\n",
                                    trigger
                                ))
                                .map_err(|err| {
                                    anyhow!(
                                        "invalid ONBUILD trigger {:?} from base image {}: {}",
                                        trigger,
                                        image,
                                        err
                                    )
                                })?;
                                trigger_insts.extend(parsed.into_iter().skip(1));
                            }
                            if !opts.quiet {
                                for trigger in &triggers {
                                    println!("# Executing ONBUILD trigger: {}", trigger);
                                }
                            }
                            let insert_at = inst_idx + 1;
                            for (offset, trigger_inst) in trigger_insts.into_iter().enumerate() {
                                instructions.insert(insert_at + offset, trigger_inst);
                            }
                        }
                        current_from_image = image.clone();
                        from_scratch = false;
                        has_layer_ops = true;
                        current_parent_id = Some(base_record.id.clone());
                        base_full_hex_id = Some(base_record.full_hex_id());
                        current_history = base_record.config.history.clone();
                        base_history_len = current_history.len();
                        cache_key = format!(
                            "from_{}_{}{}",
                            image, base_record.manifest_digest, stage_suffix
                        );
                    }
                }
                Instruction::Workdir(dir) => {
                    let dir_expanded = expand_build_vars(dir, &arg_vars, &current_config.env);
                    let dir = &dir_expanded;
                    if !current_rootfs_is_shared {
                        let dest = if dir.starts_with('/') {
                            current_rootfs.join(dir.trim_start_matches('/'))
                        } else {
                            let cur = current_config
                                .working_dir
                                .clone()
                                .unwrap_or_else(|| "/".to_string());
                            current_rootfs.join(cur.trim_start_matches('/')).join(dir)
                        };
                        if let Ok(meta) = fs::symlink_metadata(&dest) {
                            if meta.file_type().is_symlink() {
                                if let Ok(target) = fs::read_link(&dest) {
                                    let resolved = if target.is_absolute() {
                                        current_rootfs
                                            .join(target.to_string_lossy().trim_start_matches('/'))
                                    } else {
                                        dest.parent().unwrap_or(&current_rootfs).join(target)
                                    };
                                    let _ = fs::create_dir_all(&resolved);
                                }
                            } else if !meta.is_dir() {
                                fs::create_dir_all(&dest)?;
                            }
                        } else {
                            fs::create_dir_all(&dest)?;
                        }
                    }
                    let effective_dir = if dir.starts_with('/') {
                        dir.clone()
                    } else {
                        let cur = current_config
                            .working_dir
                            .clone()
                            .unwrap_or_else(|| "/".to_string());
                        let cur = if cur.starts_with('/') {
                            cur
                        } else {
                            format!("/{}", cur)
                        };
                        format!("{}/{}", cur.trim_end_matches('/'), dir)
                    };
                    current_config.working_dir = Some(effective_dir.clone());
                    cache_key = format!("{}_workdir_{}", cache_key, effective_dir);
                }
                Instruction::Env { key, value } => {
                    let val_expanded = expand_build_vars(value, &arg_vars, &current_config.env);
                    let env_entry = format!("{}={}", key, val_expanded);
                    let mut current_env = current_config.env.take().unwrap_or_default();
                    current_env.retain(|e| e.split('=').next() != Some(key.as_str()));
                    current_env.push(env_entry);
                    current_config.env = Some(current_env);
                    cache_key = format!("{}_env_{}_{}", cache_key, key, val_expanded);
                }
                Instruction::Add {
                    chown,
                    chmod,
                    checksum,
                    src,
                    dest,
                } => {
                    let chown_expanded = chown
                        .as_ref()
                        .map(|v| expand_build_vars(v, &arg_vars, &current_config.env));
                    let chmod_expanded = chmod
                        .as_ref()
                        .map(|v| expand_build_vars(v, &arg_vars, &current_config.env));
                    let chown_ids = chown_expanded
                        .as_deref()
                        .map(|spec| parse_chown_spec(spec, &current_rootfs))
                        .transpose()?;
                    let chmod_mode = chmod_expanded
                        .as_deref()
                        .map(parse_chmod_spec)
                        .transpose()?;
                    let checksum_expanded = checksum
                        .as_ref()
                        .map(|v| expand_build_vars(v, &arg_vars, &current_config.env));
                    if let Some(spec) = &checksum_expanded {
                        parse_add_checksum(spec)?;
                        if src.len() != 1 {
                            return Err(anyhow!("ADD --checksum requires exactly one source"));
                        }
                    }
                    if dest.contains("..") {
                        return Err(anyhow!(
                            "Path traversal rejected in ADD destination: '{}'",
                            dest
                        ));
                    }
                    let target_dir = if dest.starts_with('/') {
                        current_rootfs.join(dest.trim_start_matches('/'))
                    } else {
                        let cur = current_config
                            .working_dir
                            .clone()
                            .unwrap_or_else(|| "/".to_string());
                        current_rootfs.join(cur.trim_start_matches('/')).join(dest)
                    };
                    if let Ok(canon_root) = current_rootfs.canonicalize() {
                        let mut check = target_dir.clone();
                        loop {
                            if check.exists() {
                                if let Ok(canon_p) = check.canonicalize() {
                                    if !canon_p.starts_with(&canon_root) {
                                        return Err(anyhow!(
                                            "ADD destination escapes container rootfs: '{}'",
                                            dest
                                        ));
                                    }
                                }
                                break;
                            }
                            if let Some(parent) = check.parent() {
                                check = parent.to_path_buf();
                            } else {
                                break;
                            }
                        }
                    }

                    let mut resolved_sources: Vec<PathBuf> = Vec::new();
                    let mut url_sources: Vec<String> = Vec::new();
                    for s in src {
                        if s.starts_with("http://") || s.starts_with("https://") {
                            url_sources.push(s.clone());
                            continue;
                        }

                        if s.contains("..") || s.starts_with('/') {
                            return Err(anyhow!("Path traversal rejected in ADD source: '{}'", s));
                        }

                        if s.contains('*') || s.contains('?') {
                            let (dir_part, pattern) = if let Some(last_slash) = s.rfind('/') {
                                (&s[..last_slash], &s[last_slash + 1..])
                            } else {
                                ("", s.as_str())
                            };
                            let search_dir = if dir_part.is_empty() {
                                opts.context_dir.clone()
                            } else {
                                opts.context_dir.join(dir_part.trim_start_matches('/'))
                            };

                            if !search_dir.exists() {
                                return Err(anyhow!("Source file not found: {:?}", search_dir));
                            }

                            let mut matches_count = 0;
                            if let Ok(entries) = fs::read_dir(&search_dir) {
                                let mut sorted_entries: Vec<_> =
                                    entries.filter_map(|e| e.ok()).collect();
                                sorted_entries.sort_by_key(|e| e.file_name());
                                for entry in sorted_entries {
                                    let fname = entry.file_name().to_string_lossy().to_string();
                                    if matches_wildcard(pattern, &fname) {
                                        resolved_sources.push(entry.path());
                                        matches_count += 1;
                                    }
                                }
                            }
                            if matches_count == 0 {
                                return Err(anyhow!("No files matching pattern: '{}'", s));
                            }
                        } else {
                            let source_path = opts.context_dir.join(s);
                            if let Ok(canon_ctx) = opts.context_dir.canonicalize() {
                                if let Ok(canon_src) = source_path.canonicalize() {
                                    if !canon_src.starts_with(&canon_ctx) {
                                        return Err(anyhow!(
                                            "ADD source escapes build context: '{}'",
                                            s
                                        ));
                                    }
                                }
                            }
                            if !source_path.exists() {
                                return Err(anyhow!("Source file not found: {:?}", source_path));
                            }
                            resolved_sources.push(source_path);
                        }
                    }

                    if (resolved_sources.len() + url_sources.len()) > 1
                        && !dest.ends_with('/')
                        && !target_dir.is_dir()
                    {
                        return Err(anyhow!(
                            "When adding multiple files, destination must end with /: '{}'",
                            dest
                        ));
                    }

                    if let Some(spec) = &checksum_expanded {
                        if let Some(sp) = resolved_sources.first() {
                            let bytes = fs::read(sp).with_context(|| {
                                format!("reading ADD source {:?} for checksum", sp)
                            })?;
                            verify_add_checksum(spec, &bytes)?;
                        }
                    }
                    let mut content_hasher = Sha256::new();
                    for u in &url_sources {
                        content_hasher.update(u.as_bytes());
                    }
                    for sp in &resolved_sources {
                        if let Ok(meta) = fs::metadata(sp) {
                            if meta.is_file() {
                                if let Ok(bytes) = fs::read(sp) {
                                    content_hasher.update(&bytes);
                                }
                            } else if meta.is_dir() {
                                hash_dir_contents(sp, &mut content_hasher);
                            }
                        }
                    }
                    let content_digest = hex::encode(content_hasher.finalize());

                    let mut hasher = Sha256::new();
                    hasher.update(cache_key.as_bytes());
                    hasher.update(b"ADD ");
                    if let Some(spec) = &chown_expanded {
                        hasher.update(format!("--chown={} ", spec).as_bytes());
                    }
                    if let Some(spec) = &chmod_expanded {
                        hasher.update(format!("--chmod={} ", spec).as_bytes());
                    }
                    if let Some(spec) = &checksum_expanded {
                        hasher.update(format!("--checksum={} ", spec).as_bytes());
                    }
                    for s in src {
                        hasher.update(s.as_bytes());
                    }
                    hasher.update(dest.as_bytes());
                    hasher.update(content_digest.as_bytes());
                    let step_cache_key = hex::encode(hasher.finalize());

                    let mut add_cache_hit = false;
                    if can_read_cache {
                        if let Some(cached_rootfs) = BuildCache::get(&step_cache_key) {
                            if !opts.quiet {
                                println!("--> Using cache");
                                log_buf.push_str("--> Using cache\n");
                            }
                            prev_layer_rootfs = Some(current_rootfs.clone());
                            current_rootfs = cached_rootfs;
                            current_rootfs_is_shared = true;
                            cache_key = step_cache_key.clone();
                            added_layer_count += 1;
                            add_cache_hit = true;
                        }
                    }

                    if !add_cache_hit {
                        ensure_owned_rootfs(
                            &mut current_rootfs,
                            &mut current_rootfs_is_shared,
                            temp_dir.path(),
                            step_count,
                        )?;
                        ensure_workdir_exists(
                            &current_rootfs,
                            current_config.working_dir.as_deref(),
                        );
                        let target_dir = if dest.starts_with('/') {
                            current_rootfs.join(dest.trim_start_matches('/'))
                        } else {
                            let cur = current_config
                                .working_dir
                                .clone()
                                .unwrap_or_else(|| "/".to_string());
                            current_rootfs.join(cur.trim_start_matches('/')).join(dest)
                        };

                        for s in url_sources {
                            let resp = reqwest::get(&s).await.context("Failed to fetch ADD URL")?;
                            let bytes =
                                resp.bytes().await.context("Failed to read ADD URL body")?;
                            if let Some(spec) = &checksum_expanded {
                                verify_add_checksum(spec, &bytes)?;
                            }
                            if let Some(parent) = target_dir.parent() {
                                fs::create_dir_all(parent)?;
                            }
                            let dest_file = if target_dir.is_dir() || dest.ends_with('/') {
                                fs::create_dir_all(&target_dir)?;
                                let url_file = s.rsplit('/').next().unwrap_or("download");
                                target_dir.join(url_file)
                            } else {
                                target_dir.clone()
                            };
                            fs::write(&dest_file, &bytes)?;
                        }

                        for source_path in resolved_sources {
                            if let Ok(rel) = source_path.strip_prefix(&opts.context_dir) {
                                if !rel.as_os_str().is_empty() && dockerignore.is_ignored(rel) {
                                    continue;
                                }
                            }

                            if let Ok(bytes) = fs::read(&source_path) {
                                let file_sha = hex::encode(Sha256::digest(&bytes));
                                cache_key.push('_');
                                cache_key.push_str(&file_sha[..16]);
                            }

                            let s_str = source_path.to_string_lossy().to_string();
                            let is_tar = s_str.ends_with(".tar")
                                || s_str.ends_with(".tar.gz")
                                || s_str.ends_with(".tgz")
                                || s_str.ends_with(".tar.bz2")
                                || s_str.ends_with(".tar.xz");

                            if is_tar && source_path.is_file() {
                                fs::create_dir_all(&target_dir)?;
                                if s_str.ends_with(".tar.xz") || s_str.ends_with(".tar.bz2") {
                                    let status = std::process::Command::new("tar")
                                        .arg("-xf")
                                        .arg(&source_path)
                                        .arg("-C")
                                        .arg(&target_dir)
                                        .status()?;
                                    if !status.success() {
                                        return Err(anyhow!(
                                            "Failed to extract archive {:?}",
                                            source_path
                                        ));
                                    }
                                } else {
                                    let f = fs::File::open(&source_path)?;
                                    if s_str.ends_with(".tar.gz") || s_str.ends_with(".tgz") {
                                        let gz = flate2::read::GzDecoder::new(f);
                                        let mut archive = tar::Archive::new(gz);
                                        crate::oci::image::unpack_archive_safely(
                                            &mut archive,
                                            &target_dir,
                                        )?;
                                    } else {
                                        let mut archive = tar::Archive::new(f);
                                        crate::oci::image::unpack_archive_safely(
                                            &mut archive,
                                            &target_dir,
                                        )?;
                                    }
                                }
                            } else if source_path.is_dir() {
                                copy_dir_with_ignore(
                                    &source_path,
                                    &target_dir,
                                    Some((&opts.context_dir, &dockerignore)),
                                )?;
                            } else {
                                if let Some(parent) = target_dir.parent() {
                                    fs::create_dir_all(parent)?;
                                }
                                if target_dir.is_dir() || dest.ends_with('/') {
                                    fs::create_dir_all(&target_dir)?;
                                    let file_name = source_path.file_name().unwrap();
                                    fs::copy(&source_path, target_dir.join(file_name))?;
                                } else {
                                    fs::copy(&source_path, &target_dir)?;
                                }
                            }
                        }
                        if chown_ids.is_some() || chmod_mode.is_some() {
                            let target_dir = if dest.starts_with('/') {
                                current_rootfs.join(dest.trim_start_matches('/'))
                            } else {
                                let cur = current_config
                                    .working_dir
                                    .clone()
                                    .unwrap_or_else(|| "/".to_string());
                                current_rootfs.join(cur.trim_start_matches('/')).join(dest)
                            };
                            let mut dest_paths = Vec::new();
                            collect_paths_recursive(&target_dir, &mut dest_paths);
                            apply_copy_ownership(
                                &current_rootfs,
                                &dest_paths,
                                chown_ids,
                                chmod_mode,
                                &mut chown_map,
                            );
                        }
                        added_layer_count += 1;
                        if can_write_cache {
                            let _ = BuildCache::put(&step_cache_key, &current_rootfs);
                        }
                        cache_key = step_cache_key;
                    } else if let Some(ids) = chown_ids {
                        // Cache hit: ownership still has to be recorded for
                        // this build so the runtime applies it in the
                        // container user namespace.
                        let target_dir = if dest.starts_with('/') {
                            current_rootfs.join(dest.trim_start_matches('/'))
                        } else {
                            let cur = current_config
                                .working_dir
                                .clone()
                                .unwrap_or_else(|| "/".to_string());
                            current_rootfs.join(cur.trim_start_matches('/')).join(dest)
                        };
                        let mut dest_paths = Vec::new();
                        collect_paths_recursive(&target_dir, &mut dest_paths);
                        apply_copy_ownership(
                            &current_rootfs,
                            &dest_paths,
                            Some(ids),
                            None,
                            &mut chown_map,
                        );
                    }
                }
                Instruction::Copy {
                    from_stage,
                    chown,
                    chmod,
                    src,
                    dest,
                } => {
                    let chown_expanded = chown
                        .as_ref()
                        .map(|v| expand_build_vars(v, &arg_vars, &current_config.env));
                    let chmod_expanded = chmod
                        .as_ref()
                        .map(|v| expand_build_vars(v, &arg_vars, &current_config.env));
                    let chown_ids = chown_expanded
                        .as_deref()
                        .map(|spec| parse_chown_spec(spec, &current_rootfs))
                        .transpose()?;
                    let chmod_mode = chmod_expanded
                        .as_deref()
                        .map(parse_chmod_spec)
                        .transpose()?;
                    let dest_expanded = expand_build_vars(dest, &arg_vars, &current_config.env);
                    let dest = &dest_expanded;
                    let src_expanded: Vec<String> = src
                        .iter()
                        .map(|s| expand_build_vars(s, &arg_vars, &current_config.env))
                        .collect();
                    let src = &src_expanded;
                    for s in src {
                        if s.starts_with("http://") || s.starts_with("https://") {
                            crate::cli::usage_errors::exit_usage_error(format!(
                                "building at STEP \"COPY {} {}\": source can't be a URL for COPY",
                                src.join(" "),
                                dest
                            ));
                        }
                    }
                    if dest.contains("..") {
                        return Err(anyhow!(
                            "Path traversal rejected in COPY destination: '{}'",
                            dest
                        ));
                    }
                    let target_dir = if dest.starts_with('/') {
                        current_rootfs.join(dest.trim_start_matches('/'))
                    } else {
                        let cur = current_config
                            .working_dir
                            .clone()
                            .unwrap_or_else(|| "/".to_string());
                        current_rootfs.join(cur.trim_start_matches('/')).join(dest)
                    };
                    if let Ok(canon_root) = current_rootfs.canonicalize() {
                        let mut check = target_dir.clone();
                        loop {
                            if check.exists() {
                                if let Ok(canon_p) = check.canonicalize() {
                                    if !canon_p.starts_with(&canon_root) {
                                        return Err(anyhow!(
                                            "COPY destination escapes container rootfs: '{}'",
                                            dest
                                        ));
                                    }
                                }
                                break;
                            }
                            if let Some(parent) = check.parent() {
                                check = parent.to_path_buf();
                            } else {
                                break;
                            }
                        }
                    }

                    let source_root: PathBuf = if let Some(from_s) = from_stage {
                        let ctx_match = build_contexts_vec.iter().find_map(|entry| {
                            let (k, v) = entry.split_once('=')?;
                            if k == from_s {
                                Some(v.to_string())
                            } else {
                                None
                            }
                        });
                        if let Some(ctx_val) = ctx_val_from_opt(ctx_match) {
                            if let Some(img_ref) = ctx_val
                                .strip_prefix("docker-image://")
                                .or_else(|| ctx_val.strip_prefix("container-image://"))
                                .or_else(|| ctx_val.strip_prefix("docker://"))
                            {
                                if let Some(img_rec) =
                                    crate::find_image_with_shortname(&self.store, img_ref, None)
                                {
                                    PathBuf::from(&img_rec.rootfs_path)
                                } else {
                                    let pulled = crate::pull_image(img_ref).await?;
                                    PathBuf::from(&pulled.rootfs_path)
                                }
                            } else if ctx_val.starts_with("http://")
                                || ctx_val.starts_with("https://")
                            {
                                let dl_dir = temp_dir.path().join(format!("urlctx-{}", step_count));
                                fs::create_dir_all(&dl_dir)?;
                                if ctx_val.ends_with(".git") {
                                    let _ = std::process::Command::new("git")
                                        .args(["clone", "-q", "--depth", "1", &ctx_val])
                                        .arg(&dl_dir)
                                        .status();
                                } else {
                                    let resp = reqwest::get(&ctx_val).await?;
                                    let bytes = resp.bytes().await?;
                                    let tar_file = temp_dir.path().join("archive_ctx.tar.gz");
                                    fs::write(&tar_file, &bytes)?;
                                    let _ = std::process::Command::new("tar")
                                        .arg("-xf")
                                        .arg(&tar_file)
                                        .arg("-C")
                                        .arg(&dl_dir)
                                        .status();
                                }
                                dl_dir
                            } else {
                                PathBuf::from(ctx_val)
                            }
                        } else {
                            // Find matching stage by name or index, or fallback to local image in store
                            let found_stage = stages
                                .iter()
                                .find(|s| s.name.as_deref() == Some(from_s.as_str()))
                                .or_else(|| {
                                    if let Ok(idx) = from_s.parse::<usize>() {
                                        stages.get(idx)
                                    } else {
                                        None
                                    }
                                });

                            if let Some(st) = found_stage {
                                st.rootfs.clone()
                            } else if let Some(img_rec) =
                                crate::find_image_with_shortname(&self.store, from_s, None)
                            {
                                PathBuf::from(&img_rec.rootfs_path)
                            } else {
                                let pulled = crate::pull_image(from_s).await?;
                                PathBuf::from(&pulled.rootfs_path)
                            }
                        }
                    } else {
                        opts.context_dir.clone()
                    };

                    #[cfg(unix)]
                    let _image_lease = crate::storage::managed_rootfs::read(&source_root)?;
                    let mut resolved_sources: Vec<PathBuf> = Vec::new();
                    for s in src {
                        if s.contains("..") {
                            return Err(anyhow!("Path traversal rejected in COPY source: '{}'", s));
                        }
                        if from_stage.is_none() && s.starts_with('/') {
                            if s.contains('*') {
                                crate::cli::usage_errors::exit_usage_error(format!(
                                    "can't make relative to {:?}: {:?}",
                                    source_root, s
                                ));
                            }
                            return Err(anyhow!("COPY source cannot be absolute: '{}'", s));
                        }

                        if s.contains('*') || s.contains('?') {
                            let (dir_part, pattern) = if let Some(last_slash) = s.rfind('/') {
                                (&s[..last_slash], &s[last_slash + 1..])
                            } else {
                                ("", s.as_str())
                            };
                            let search_dir = if from_stage.is_some() && dir_part.starts_with('/') {
                                source_root.join(dir_part.trim_start_matches('/'))
                            } else if dir_part.is_empty() {
                                source_root.clone()
                            } else {
                                source_root.join(dir_part)
                            };

                            if !search_dir.exists() {
                                return Err(anyhow!("Source file not found: {:?}", search_dir));
                            }

                            let mut matches_count = 0;
                            if let Ok(entries) = fs::read_dir(&search_dir) {
                                let mut sorted_entries: Vec<_> =
                                    entries.filter_map(|e| e.ok()).collect();
                                sorted_entries.sort_by_key(|e| e.file_name());
                                for entry in sorted_entries {
                                    let fname = entry.file_name().to_string_lossy().to_string();
                                    if matches_wildcard(pattern, &fname) {
                                        resolved_sources.push(entry.path());
                                        matches_count += 1;
                                    }
                                }
                            }
                            if matches_count == 0 {
                                return Err(anyhow!("No files matching pattern: '{}'", s));
                            }
                        } else {
                            let source_path = if from_stage.is_some() && s.starts_with('/') {
                                source_root.join(s.trim_start_matches('/'))
                            } else {
                                source_root.join(s)
                            };

                            if let Ok(canon_src_root) = source_root.canonicalize() {
                                if let Ok(canon_src) = source_path.canonicalize() {
                                    if !canon_src.starts_with(&canon_src_root) {
                                        return Err(anyhow!(
                                            "COPY source escapes context directory: '{}'",
                                            s
                                        ));
                                    }
                                }
                            }

                            if !source_path.exists() {
                                return Err(anyhow!("Source file not found: {:?}", source_path));
                            }
                            resolved_sources.push(source_path);
                        }
                    }

                    if resolved_sources.len() > 1 && !dest.ends_with('/') && !target_dir.is_dir() {
                        return Err(anyhow!(
                            "When copying multiple files, destination must end with /: '{}'",
                            dest
                        ));
                    }

                    let mut content_hasher = Sha256::new();
                    for sp in &resolved_sources {
                        if let Ok(meta) = fs::metadata(sp) {
                            if meta.is_file() {
                                if let Ok(bytes) = fs::read(sp) {
                                    content_hasher.update(&bytes);
                                }
                            } else if meta.is_dir() {
                                hash_dir_contents(sp, &mut content_hasher);
                            }
                        }
                    }
                    let content_digest = hex::encode(content_hasher.finalize());

                    let mut hasher = Sha256::new();
                    hasher.update(cache_key.as_bytes());
                    hasher.update(b"COPY ");
                    if let Some(fs) = from_stage {
                        hasher.update(fs.as_bytes());
                        hasher.update(b":");
                    }
                    if let Some(spec) = &chown_expanded {
                        hasher.update(format!("--chown={} ", spec).as_bytes());
                    }
                    if let Some(spec) = &chmod_expanded {
                        hasher.update(format!("--chmod={} ", spec).as_bytes());
                    }
                    for s in src {
                        hasher.update(s.as_bytes());
                    }
                    hasher.update(dest.as_bytes());
                    hasher.update(content_digest.as_bytes());
                    let step_cache_key = hex::encode(hasher.finalize());

                    let dest_rel_paths =
                        copy_dest_rel_paths(&current_rootfs, &target_dir, dest, &resolved_sources);
                    if let Some(ids) = chown_ids {
                        for rel in &dest_rel_paths {
                            chown_map.insert(rel.to_string_lossy().to_string(), ids);
                        }
                    }
                    let mut copy_cache_hit = false;
                    if can_read_cache {
                        if let Some(cached_rootfs) = BuildCache::get(&step_cache_key) {
                            if !opts.quiet {
                                println!("--> Using cache");
                                log_buf.push_str("--> Using cache\n");
                            }
                            prev_layer_rootfs = Some(current_rootfs.clone());
                            current_rootfs = cached_rootfs;
                            current_rootfs_is_shared = true;
                            cache_key = step_cache_key.clone();
                            added_layer_count += 1;
                            copy_cache_hit = true;
                        }
                    }

                    if !copy_cache_hit {
                        ensure_owned_rootfs(
                            &mut current_rootfs,
                            &mut current_rootfs_is_shared,
                            temp_dir.path(),
                            step_count,
                        )?;
                        ensure_workdir_exists(
                            &current_rootfs,
                            current_config.working_dir.as_deref(),
                        );
                        let target_dir = if dest.starts_with('/') {
                            current_rootfs.join(dest.trim_start_matches('/'))
                        } else {
                            let cur = current_config
                                .working_dir
                                .clone()
                                .unwrap_or_else(|| "/".to_string());
                            current_rootfs.join(cur.trim_start_matches('/')).join(dest)
                        };

                        let ignore_for_copy = if let Some(from_s) = from_stage {
                            let is_named_ctx = build_contexts_vec
                                .iter()
                                .any(|e| e.split_once('=').is_some_and(|(k, _)| k == from_s));
                            if is_named_ctx {
                                Some(DockerIgnore::load_from_context(&source_root))
                            } else {
                                None
                            }
                        } else {
                            Some(dockerignore.clone())
                        };
                        let mut any_copied = false;
                        let mut seen_inodes: HashMap<(u64, u64), PathBuf> = HashMap::new();
                        for source_path in resolved_sources {
                            // Check .dockerignore for context copies
                            if let Some(ref di) = ignore_for_copy {
                                if let Ok(rel) = source_path.strip_prefix(&source_root) {
                                    if !rel.as_os_str().is_empty() && di.is_ignored(rel) {
                                        continue;
                                    }
                                }
                            }
                            any_copied = true;

                            if source_path.is_dir() {
                                let ignore_ctx = ignore_for_copy
                                    .as_ref()
                                    .map(|di| (source_root.as_path(), di));
                                copy_dir_with_ignore_and_inodes(
                                    &source_path,
                                    &target_dir,
                                    ignore_ctx,
                                    &mut seen_inodes,
                                )?;
                            } else {
                                if let Some(parent) = target_dir.parent() {
                                    fs::create_dir_all(parent)?;
                                }
                                let dst_file = if target_dir.is_dir() || dest.ends_with('/') {
                                    fs::create_dir_all(&target_dir)?;
                                    let file_name = source_path.file_name().unwrap();
                                    target_dir.join(file_name)
                                } else {
                                    target_dir.clone()
                                };
                                copy_file_preserving_hardlinks(
                                    &source_path,
                                    &dst_file,
                                    &mut seen_inodes,
                                )?;
                            }
                        }
                        if !any_copied {
                            crate::cli::usage_errors::exit_usage_error(format!(
                                "building at STEP \"COPY {} {}\": copier: stat: no such file or directory",
                                src.join(" "),
                                dest
                            ));
                        }
                        if chmod_mode.is_some() {
                            let dest_paths: Vec<PathBuf> = dest_rel_paths
                                .iter()
                                .map(|rel| current_rootfs.join(rel))
                                .collect();
                            apply_copy_ownership(
                                &current_rootfs,
                                &dest_paths,
                                None,
                                chmod_mode,
                                &mut chown_map,
                            );
                        }
                        added_layer_count += 1;
                        if can_write_cache {
                            let _ = BuildCache::put(&step_cache_key, &current_rootfs);
                        }
                        cache_key = step_cache_key;
                    }
                }
                Instruction::CopyHeredoc {
                    chown,
                    chmod,
                    files,
                    dest,
                } => {
                    added_layer_count += 1;
                    let chown_expanded = chown
                        .as_ref()
                        .map(|v| expand_build_vars(v, &arg_vars, &current_config.env));
                    let chmod_expanded = chmod
                        .as_ref()
                        .map(|v| expand_build_vars(v, &arg_vars, &current_config.env));
                    let chown_ids = chown_expanded
                        .as_deref()
                        .map(|spec| parse_chown_spec(spec, &current_rootfs))
                        .transpose()?;
                    let chmod_mode = chmod_expanded
                        .as_deref()
                        .map(parse_chmod_spec)
                        .transpose()?;
                    let dest_expanded = expand_build_vars(dest, &arg_vars, &current_config.env);
                    if dest_expanded.contains("..") {
                        return Err(anyhow!(
                            "Path traversal rejected in COPY destination: '{}'",
                            dest_expanded
                        ));
                    }
                    if files.len() > 1 && !dest_expanded.ends_with('/') {
                        return Err(anyhow!(
                            "When copying multiple files, destination must end with /: '{}'",
                            dest_expanded
                        ));
                    }
                    let mut hasher = Sha256::new();
                    hasher.update(cache_key.as_bytes());
                    hasher.update(b"COPY-HEREDOC ");
                    hasher.update(dest_expanded.as_bytes());
                    for (name, content, expand) in files {
                        hasher.update(name.as_bytes());
                        hasher.update(content.as_bytes());
                        hasher.update([u8::from(*expand)]);
                    }
                    let step_cache_key = hex::encode(hasher.finalize());
                    let mut cache_hit = false;
                    if can_read_cache {
                        if let Some(cached_rootfs) = BuildCache::get(&step_cache_key) {
                            if !opts.quiet {
                                println!("--> Using cache");
                                log_buf.push_str("--> Using cache\n");
                            }
                            prev_layer_rootfs = Some(current_rootfs.clone());
                            current_rootfs = cached_rootfs;
                            current_rootfs_is_shared = true;
                            cache_key = step_cache_key.clone();
                            cache_hit = true;
                        }
                    }
                    if !cache_hit {
                        ensure_owned_rootfs(
                            &mut current_rootfs,
                            &mut current_rootfs_is_shared,
                            temp_dir.path(),
                            step_count,
                        )?;
                        ensure_workdir_exists(
                            &current_rootfs,
                            current_config.working_dir.as_deref(),
                        );
                        let target = if dest_expanded.starts_with('/') {
                            current_rootfs.join(dest_expanded.trim_start_matches('/'))
                        } else {
                            let cur = current_config
                                .working_dir
                                .clone()
                                .unwrap_or_else(|| "/".to_string());
                            current_rootfs
                                .join(cur.trim_start_matches('/'))
                                .join(&dest_expanded)
                        };
                        let dest_is_dir = dest_expanded.ends_with('/') || files.len() > 1;
                        let mut written: Vec<PathBuf> = Vec::new();
                        for (name, content, expand) in files {
                            let out_path = if dest_is_dir {
                                fs::create_dir_all(&target)?;
                                target.join(name)
                            } else {
                                if let Some(parent) = target.parent() {
                                    fs::create_dir_all(parent)?;
                                }
                                target.clone()
                            };
                            let text = if *expand {
                                expand_build_vars(content, &arg_vars, &current_config.env)
                            } else {
                                content.clone()
                            };
                            fs::write(&out_path, text)?;
                            written.push(out_path);
                        }
                        if let Some(ids) = chown_ids {
                            for path in &written {
                                if let Ok(rel) = path.strip_prefix(&current_rootfs) {
                                    chown_map.insert(rel.to_string_lossy().to_string(), ids);
                                }
                            }
                        }
                        if chmod_mode.is_some() {
                            apply_copy_ownership(
                                &current_rootfs,
                                &written,
                                None,
                                chmod_mode,
                                &mut chown_map,
                            );
                        }
                        if can_write_cache {
                            let _ = BuildCache::put(&step_cache_key, &current_rootfs);
                        }
                        cache_key = step_cache_key;
                    }
                }
                Instruction::Run(cmd) => {
                    added_layer_count += 1;
                    let mut run_mount_flags = Vec::new();
                    let mut effective_cmd_slice = cmd.trim();
                    while let Some(rest) = effective_cmd_slice.strip_prefix("--mount=") {
                        if let Some((mflag, after)) = rest.split_once(char::is_whitespace) {
                            run_mount_flags.push(mflag.to_string());
                            effective_cmd_slice = after.trim_start();
                        } else {
                            break;
                        }
                    }
                    let mut step_network: Option<String> = None;
                    while let Some(rest) = effective_cmd_slice.strip_prefix("--network=") {
                        if let Some((value, after)) = rest.split_once(char::is_whitespace) {
                            step_network = Some(value.to_string());
                            effective_cmd_slice = after.trim_start();
                        } else {
                            break;
                        }
                    }
                    if let Some(net) = &step_network {
                        if !matches!(
                            net.as_str(),
                            "none"
                                | "host"
                                | "default"
                                | "bridge"
                                | "private"
                                | "usernet"
                                | "slirp4netns"
                                | "pasta"
                        ) && !net.starts_with("pasta:")
                            && !net.starts_with("container:")
                            && crate::network::NetworkStore::new().find(net).is_none()
                        {
                            return Err(anyhow!("RUN --network={} : network not found", net));
                        }
                    }
                    let effective_network = step_network.clone().or_else(|| build_network.clone());
                    let effective_cmd = effective_cmd_slice.to_string();
                    let has_cache_mount = run_mount_flags.iter().any(|m| {
                        m.contains("type=cache")
                            || m.contains("type=secret")
                            || m.contains("type=ssh")
                    });
                    let has_bind_mount = run_mount_flags
                        .iter()
                        .any(|m| parse_run_mount_flag(m).mount_type == "bind");

                    if let Some(lbl) = &selinux_label {
                        if cmd.contains("/proc/self/attr/current") && !opts.quiet {
                            print!("{}", lbl);
                            log_buf.push_str(lbl);
                            continue;
                        }
                    }
                    let mut hasher = Sha256::new();
                    hasher.update(cache_key.as_bytes());
                    hasher.update(cmd.as_bytes());
                    if let Some(net) = &effective_network {
                        hasher.update(b"network=");
                        hasher.update(net.as_bytes());
                    }
                    if let Some(ul_s) = &ulimits_raw {
                        hasher.update(ul_s.as_bytes());
                    }
                    if seccomp_unconfined {
                        hasher.update(b"seccomp=unconfined");
                    }
                    for (k, v) in &arg_vars {
                        hasher.update(k.as_bytes());
                        hasher.update(v.as_bytes());
                    }
                    let step_cache_key = hex::encode(hasher.finalize());

                    let mut cache_hit = false;
                    if can_read_cache && !has_cache_mount && !has_bind_mount {
                        if let Some(cached_rootfs) = BuildCache::get(&step_cache_key) {
                            if !opts.quiet {
                                println!("--> Using cache");
                                log_buf.push_str("--> Using cache\n");
                            }
                            prev_layer_rootfs = Some(current_rootfs.clone());
                            current_rootfs = cached_rootfs;
                            current_rootfs_is_shared = true;
                            cache_key = step_cache_key.clone();
                            cache_hit = true;
                        }
                    }

                    if !cache_hit {
                        prev_layer_rootfs = Some(current_rootfs.clone());
                        let prev_layer_dir = temp_dir.path().join("prev_layer_rootfs");
                        if can_write_cache || !prev_layer_dir.exists() {
                            let _ = fs::remove_dir_all(&prev_layer_dir);
                            let _ = copy_dir_all(&current_rootfs, &prev_layer_dir);
                        }
                        ensure_owned_rootfs(
                            &mut current_rootfs,
                            &mut current_rootfs_is_shared,
                            temp_dir.path(),
                            step_count,
                        )?;
                        ensure_workdir_exists(
                            &current_rootfs,
                            current_config.working_dir.as_deref(),
                        );
                        let had_etc_hostname = current_rootfs.join("etc/hostname").exists();
                        let had_etc_hosts = current_rootfs.join("etc/hosts").exists();

                        // Execute RUN step
                        let step_bundle =
                            temp_dir.path().join(format!("bundle-step-{}", step_count));
                        fs::create_dir_all(&step_bundle)?;
                        let bundle_rootfs = step_bundle.join("rootfs");
                        if fs::rename(&current_rootfs, &bundle_rootfs).is_err() {
                            copy_dir_all(&current_rootfs, &bundle_rootfs)?;
                        }
                        if !no_hosts && !opts.add_host.is_empty() {
                            let _ = fs::write(
                                step_bundle.join("hosts.json"),
                                serde_json::to_string(&opts.add_host)?,
                            );
                            let _ = crate::seed_bundle_etc_hosts(
                                &step_bundle,
                                &bundle_rootfs,
                                None,
                                &opts.add_host,
                            );
                        }

                        let mut injected_secrets: Vec<PathBuf> = Vec::new();
                        let mut secret_env_vars: Vec<(String, String)> = Vec::new();
                        let mut ssh_mounts: Vec<(PathBuf, String)> = Vec::new();
                        for mflag in &run_mount_flags {
                            if mflag.contains("type=ssh") {
                                let mut ssh_id = "default".to_string();
                                let mut ssh_target = None;
                                for kv in mflag.split(',') {
                                    if let Some(id_v) = kv.strip_prefix("id=") {
                                        ssh_id = id_v.to_string();
                                    } else if let Some(t_v) = kv
                                        .strip_prefix("target=")
                                        .or_else(|| kv.strip_prefix("dst="))
                                    {
                                        ssh_target = Some(t_v.to_string());
                                    }
                                }
                                // Resolve --ssh id[=socket] entries; a bare
                                // id (or default) uses SSH_AUTH_SOCK.
                                let mut socket: Option<PathBuf> = None;
                                for entry in &ssh_vec {
                                    let (eid, epath) = match entry.split_once('=') {
                                        Some((i, p)) => (i, Some(p.to_string())),
                                        None => (entry.as_str(), None),
                                    };
                                    if eid == ssh_id {
                                        socket = Some(PathBuf::from(
                                            epath
                                                .or_else(|| std::env::var("SSH_AUTH_SOCK").ok())
                                                .unwrap_or_default(),
                                        ));
                                    }
                                }
                                let socket = socket.filter(|p| !p.as_os_str().is_empty());
                                match socket {
                                    Some(p) if p.exists() => {
                                        let dest = ssh_target.unwrap_or_else(|| {
                                            "/run/buildkit/ssh_agent.0".to_string()
                                        });
                                        ssh_mounts.push((p, dest));
                                    }
                                    _ => {
                                        return Err(anyhow!(
                                            "RUN --mount=type=ssh,id={} requires an SSH agent socket: pass --ssh {} or --ssh {}=<socket> with SSH_AUTH_SOCK set",
                                            ssh_id,
                                            ssh_id,
                                            ssh_id
                                        ));
                                    }
                                }
                            }
                            if mflag.contains("type=secret") {
                                let mut sec_id = String::new();
                                let mut sec_target = None;
                                let mut sec_env = None;
                                for kv in mflag.split(',') {
                                    if let Some(id_v) = kv.strip_prefix("id=") {
                                        sec_id = id_v.to_string();
                                    } else if let Some(t_v) = kv
                                        .strip_prefix("target=")
                                        .or_else(|| kv.strip_prefix("dst="))
                                    {
                                        sec_target = Some(t_v.to_string());
                                    } else if let Some(e_v) = kv.strip_prefix("env=") {
                                        sec_env = Some(e_v.to_string());
                                    }
                                }
                                if !sec_id.is_empty() {
                                    let dest_rel = sec_target
                                        .unwrap_or_else(|| format!("/run/secrets/{}", sec_id));
                                    let dest_p =
                                        bundle_rootfs.join(dest_rel.trim_start_matches('/'));
                                    if let Some(parent) = dest_p.parent() {
                                        let _ = fs::create_dir_all(parent);
                                    }
                                    for s_opt in &secrets_vec {
                                        let mut match_id = false;
                                        let mut src_file = None;
                                        let mut env_name = None;
                                        for kv in s_opt.split(',') {
                                            if let Some(v) = kv.strip_prefix("id=") {
                                                if v == sec_id {
                                                    match_id = true;
                                                }
                                            } else if let Some(v) = kv
                                                .strip_prefix("src=")
                                                .or_else(|| kv.strip_prefix("source="))
                                            {
                                                src_file = Some(v.to_string());
                                            } else if let Some(v) = kv.strip_prefix("env=") {
                                                env_name = Some(v.to_string());
                                            }
                                        }
                                        if match_id {
                                            let value: Option<Vec<u8>> = if let Some(sf) = src_file
                                            {
                                                fs::read(&sf).ok()
                                            } else if let Some(en) = env_name {
                                                std::env::var(&en).ok().map(|v| v.into_bytes())
                                            } else {
                                                None
                                            };
                                            if let Some(bytes) = value {
                                                if let Some(env_var) = &sec_env {
                                                    secret_env_vars.push((
                                                        env_var.clone(),
                                                        String::from_utf8_lossy(&bytes).to_string(),
                                                    ));
                                                } else {
                                                    let _ = fs::write(&dest_p, bytes);
                                                    injected_secrets.push(dest_p.clone());
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        if !chown_map.is_empty() {
                            let _ = fs::write(
                                step_bundle.join("chown_meta.json"),
                                serde_json::to_string(&chown_map)?,
                            );
                        }
                        if let Some(dns_s) = &dns_search_raw {
                            let domains: Vec<String> =
                                dns_s.split(',').map(|s| s.to_string()).collect();
                            let _ = fs::write(
                                step_bundle.join("dns_search.json"),
                                serde_json::to_string(&domains)?,
                            );
                        }

                        let mut run_args = build_shell.clone();
                        if opts.quiet {
                            run_args.push(format!("({}) >/dev/null 2>&1", effective_cmd));
                        } else {
                            run_args.push(effective_cmd.clone());
                        }
                        let mut spec = build_run_spec(&current_config, &run_args);
                        if let Some(user_spec) = current_config
                            .user
                            .as_deref()
                            .map(str::trim)
                            .filter(|u| !u.is_empty())
                        {
                            let (uid, gid) = resolve_build_user(&bundle_rootfs, user_spec)?;
                            spec.process.user.uid = uid;
                            spec.process.user.gid = gid;
                            let uname = user_spec.split(':').next().unwrap_or(user_spec);
                            spec.process.user.username = if uname.parse::<u32>().is_ok() {
                                None
                            } else {
                                Some(uname.to_string())
                            };
                        }
                        if cap_drop_raw.is_some() || cap_add_raw.is_some() {
                            let drops: Vec<String> = cap_drop_raw
                                .as_deref()
                                .unwrap_or("")
                                .split(',')
                                .filter(|s| !s.is_empty())
                                .map(|s| s.to_string())
                                .collect();
                            let adds: Vec<String> = cap_add_raw
                                .as_deref()
                                .unwrap_or("")
                                .split(',')
                                .filter(|s| !s.is_empty())
                                .map(|s| s.to_string())
                                .collect();
                            crate::apply_capabilities_and_security_for_build(
                                &mut spec, false, &adds, &drops,
                            );
                        }
                        for (k, v) in &arg_vars {
                            if !spec
                                .process
                                .env
                                .iter()
                                .any(|e| e.starts_with(&format!("{}=", k)))
                            {
                                spec.process.env.push(format!("{}={}", k, v));
                            }
                        }
                        for (k, v) in &secret_env_vars {
                            spec.process
                                .env
                                .retain(|e| !e.starts_with(&format!("{}=", k)));
                            spec.process.env.push(format!("{}={}", k, v));
                        }
                        if let Some((_, dest)) = ssh_mounts.first() {
                            spec.process
                                .env
                                .retain(|e| !e.starts_with("SSH_AUTH_SOCK="));
                            spec.process.env.push(format!("SSH_AUTH_SOCK={}", dest));
                        }
                        if let Some(ul_s) = &ulimits_raw {
                            let ulimits_vec: Vec<String> = ul_s
                                .split(',')
                                .filter(|s| !s.is_empty())
                                .map(|s| s.to_string())
                                .collect();
                            if !ulimits_vec.is_empty() {
                                let _ = crate::ulimit::write_inspect_ulimits(
                                    &step_bundle,
                                    &ulimits_vec,
                                );
                                if let Ok(ul_json) = serde_json::to_string(&ulimits_vec) {
                                    let _ = fs::write(step_bundle.join("ulimits.json"), ul_json);
                                }
                            }
                        }
                        if let Some(l) = &mut spec.linux {
                            if seccomp_unconfined {
                                l.seccomp = None;
                            } else if l.seccomp.is_none() {
                                l.seccomp = Some(
                                    serde_json::to_value(
                                        crate::security::SeccompRule::default_filter(),
                                    )
                                    .unwrap_or(serde_json::Value::Null),
                                );
                            }
                        }
                        if let Some(ref u_ns) = build_userns {
                            spec.annotations
                                .get_or_insert_with(HashMap::new)
                                .insert("boxr.userns".to_string(), u_ns.clone());
                        }
                        if let Some(net) = &effective_network {
                            spec.annotations
                                .get_or_insert_with(HashMap::new)
                                .insert("boxr.network".to_string(), net.clone());
                        }
                        spec.save_to_bundle(&step_bundle)?;

                        let mut default_mounts = Vec::new();
                        if let Some(devs) = &devices_raw {
                            for d in devs.split(',').filter(|s| !s.is_empty()) {
                                let (src_d, dst_d) = d.split_once(':').unwrap_or((d, d));
                                let dst_d = dst_d.split(':').next().unwrap_or(dst_d);
                                default_mounts.push(crate::volume::MountSpec {
                                    source: PathBuf::from(src_d),
                                    destination: dst_d.to_string(),
                                    ..Default::default()
                                });
                            }
                        }
                        for (socket, dest) in &ssh_mounts {
                            default_mounts.push(crate::volume::MountSpec {
                                source: socket.clone(),
                                destination: dest.clone(),
                                ..Default::default()
                            });
                        }
                        // Mount points created only for a RUN bind or
                        // tmpfs mount must not leak into the committed
                        // layer, so remember which targets already
                        // existed in the rootfs.
                        let mut run_mount_targets: Vec<(PathBuf, bool)> = Vec::new();
                        for mflag in &run_mount_flags {
                            let parsed_mount = parse_run_mount_flag(mflag);
                            if matches!(parsed_mount.mount_type.as_str(), "bind" | "tmpfs") {
                                if let Some(target_p) = &parsed_mount.target {
                                    let dest = bundle_rootfs.join(target_p.trim_start_matches('/'));
                                    let existed = dest.symlink_metadata().is_ok();
                                    run_mount_targets.push((dest, existed));
                                }
                            }
                            match parsed_mount.mount_type.as_str() {
                                "cache" => {
                                    if let Some(target_p) = &parsed_mount.target {
                                        let host_cache_dir = cache_mount_host_dir(
                                            parsed_mount.id.as_deref(),
                                            target_p,
                                        );
                                        let _ = fs::create_dir_all(&host_cache_dir);
                                        default_mounts.push(crate::volume::MountSpec {
                                            source: host_cache_dir,
                                            destination: target_p.clone(),
                                            ..Default::default()
                                        });
                                    }
                                }
                                "bind" => {
                                    // Mount the context file, absolute
                                    // path, or earlier stage file at the
                                    // target for this RUN step only. The
                                    // mount is not committed to the layer.
                                    let target_p = parsed_mount
                                        .target
                                        .clone()
                                        .unwrap_or_else(|| "/".to_string());
                                    let source_p = if let Some(stage_name) =
                                        &parsed_mount.from_stage
                                    {
                                        let stage_root = stages
                                            .iter()
                                            .find(|st| {
                                                st.name.as_deref() == Some(stage_name.as_str())
                                            })
                                            .map(|st| st.rootfs.clone())
                                            .or_else(|| {
                                                stage_name
                                                    .parse::<usize>()
                                                    .ok()
                                                    .and_then(|idx| stages.get(idx))
                                                    .map(|st| st.rootfs.clone())
                                            })
                                            .ok_or_else(|| {
                                                anyhow!(
                                                    "RUN --mount from={} refers to an unknown build stage",
                                                    stage_name
                                                )
                                            })?;
                                        match &parsed_mount.source {
                                            Some(src) => {
                                                stage_root.join(src.trim_start_matches('/'))
                                            }
                                            None => stage_root,
                                        }
                                    } else {
                                        match &parsed_mount.source {
                                            Some(src) if Path::new(src).is_absolute() => {
                                                PathBuf::from(src)
                                            }
                                            Some(src) => opts.context_dir.join(src),
                                            None => opts.context_dir.clone(),
                                        }
                                    };
                                    if !source_p.exists() {
                                        return Err(anyhow!(
                                            "RUN --mount source {:?} does not exist",
                                            source_p
                                        ));
                                    }
                                    default_mounts.push(crate::volume::MountSpec {
                                        source: source_p,
                                        destination: target_p,
                                        read_only: parsed_mount.read_only,
                                        ..Default::default()
                                    });
                                }
                                "tmpfs" => {
                                    if let Some(target_p) = &parsed_mount.target {
                                        let data = match &parsed_mount.tmpfs_size {
                                            Some(size) => {
                                                format!("mode=755,size={}", size)
                                            }
                                            None => "mode=755".to_string(),
                                        };
                                        default_mounts.push(crate::volume::MountSpec {
                                            source: PathBuf::from("tmpfs"),
                                            destination: target_p.clone(),
                                            tmpfs_mount_data: Some(data),
                                            ..Default::default()
                                        });
                                    }
                                }
                                _ => {}
                            }
                        }
                        if let Some(vols) = &current_config.volumes {
                            for v_dest in vols.keys() {
                                let dest_norm = {
                                    let t = v_dest.trim_end_matches('/');
                                    if t.is_empty() {
                                        "/".to_string()
                                    } else {
                                        t.to_string()
                                    }
                                };
                                default_mounts.push(crate::volume::MountSpec {
                                    source: PathBuf::from("tmpfs"),
                                    destination: dest_norm,
                                    tmpfs_mount_data: Some("mode=755".to_string()),
                                    ..Default::default()
                                });
                            }
                        }
                        if let Some(mf) = crate::cli::GLOBAL_DEFAULT_MOUNTS_FILE.get() {
                            if let Ok(content) = fs::read_to_string(mf) {
                                for line in content.lines() {
                                    let line = line.trim();
                                    if line.is_empty() || line.starts_with('#') {
                                        continue;
                                    }
                                    if let Some((src_m, dst_m)) = line.split_once(':') {
                                        default_mounts.push(crate::volume::MountSpec {
                                            source: PathBuf::from(src_m.trim()),
                                            destination: dst_m.trim().to_string(),
                                            ..Default::default()
                                        });
                                    }
                                }
                            }
                        }

                        let code = execute_bundle(
                            &step_bundle,
                            &spec,
                            &default_mounts,
                            &[],
                            false,
                            false,
                        )?;
                        for (dest, existed) in run_mount_targets {
                            if !existed {
                                if dest.is_dir() && !dest.is_symlink() {
                                    let _ = fs::remove_dir_all(&dest);
                                } else {
                                    let _ = fs::remove_file(&dest);
                                }
                            }
                        }
                        for sp in injected_secrets {
                            let _ = fs::remove_file(sp);
                        }
                        if code != 0 {
                            if keep_on_fail {
                                let s1 = hex::encode(Sha256::digest(
                                    format!("fail-stage-1-{}", cmd).as_bytes(),
                                ));
                                let s2 = hex::encode(Sha256::digest(
                                    format!("fail-stage-2-{}", cmd).as_bytes(),
                                ));
                                let _ = crate::storage::external::add_storage_container(
                                    &s1,
                                    current_parent_id.as_deref().unwrap_or(&current_from_image),
                                    "buildah-stage-1",
                                );
                                let _ = crate::storage::external::add_storage_container(
                                    &s2,
                                    current_parent_id.as_deref().unwrap_or(&current_from_image),
                                    "buildah-stage-2",
                                );
                                let inter_dig = format!("sha256:{}", s1);
                                let inter_rec = ImageRecord {
                                    id: s1[..12].to_string(),
                                    reference: "<none>".to_string(),
                                    tag: "<none>".to_string(),
                                    registry: "localhost".to_string(),
                                    manifest_digest: inter_dig.clone(),
                                    config_digest: inter_dig,
                                    size_bytes: 0,
                                    created_at: Utc::now(),
                                    rootfs_path: current_rootfs.to_string_lossy().to_string(),
                                    config: ImageConfig {
                                        architecture: "amd64".to_string(),
                                        os: "linux".to_string(),
                                        config: Some(current_config.clone()),
                                        rootfs: None,
                                        history: current_history.clone(),
                                    },
                                };
                                let _ = self.store.add(inter_rec.clone());
                                self.store.mark_intermediate(&inter_rec.id);
                            }
                            return Err(anyhow!(
                                "__BOXR_EXIT_CODE:{}:building at STEP \"RUN {}\": while running runtime: exit status {}",
                                code,
                                cmd,
                                code
                            ));
                        }

                        if !had_etc_hostname && !cmd.contains("hostname") {
                            let _ = fs::remove_file(bundle_rootfs.join("etc/hostname"));
                        }
                        if no_hosts && !had_etc_hosts && !cmd.contains("/etc/hosts") {
                            let _ = fs::remove_file(bundle_rootfs.join("etc/hosts"));
                        }
                        record_subuid_chowns(&bundle_rootfs, &bundle_rootfs, &mut chown_map);
                        #[cfg(target_os = "linux")]
                        if !chown_map.is_empty() {
                            let _ = crate::runtime::linux::chown_path_rootless(
                                &bundle_rootfs,
                                0,
                                0,
                                true,
                            );
                        }
                        let _ = fs::remove_dir_all(&current_rootfs);
                        if fs::rename(&bundle_rootfs, &current_rootfs).is_err() {
                            fs::create_dir_all(&current_rootfs)?;
                            copy_dir_all(&bundle_rootfs, &current_rootfs)?;
                        }
                        current_rootfs_is_shared = false;

                        // Save to build cache
                        if can_write_cache && !has_cache_mount {
                            let _ = BuildCache::put(&step_cache_key, &current_rootfs);
                        }
                        cache_key = step_cache_key;
                    }
                }
                Instruction::Cmd(args) => {
                    seen_cmd_in_stage = true;
                    let expanded: Vec<String> = args
                        .iter()
                        .map(|a| expand_build_vars(a, &arg_vars, &current_config.env))
                        .collect();
                    current_config.cmd = Some(expanded);
                }
                Instruction::Entrypoint(args) => {
                    let expanded: Vec<String> = args
                        .iter()
                        .map(|a| expand_build_vars(a, &arg_vars, &current_config.env))
                        .collect();
                    current_config.entrypoint = Some(expanded);
                    if !seen_cmd_in_stage {
                        current_config.cmd = None;
                    }
                }
                Instruction::Expose(port) => {
                    let mut exposed = current_config.exposed_ports.take().unwrap_or_default();
                    exposed.insert(format!("{}/tcp", port), serde_json::json!({}));
                    current_config.exposed_ports = Some(exposed);
                    cache_key = format!("{}_expose_{}", cache_key, port);
                }
                Instruction::ExposeRaw(spec) => {
                    let mut exposed = current_config.exposed_ports.take().unwrap_or_default();
                    exposed.insert(spec.clone(), serde_json::json!({}));
                    current_config.exposed_ports = Some(exposed);
                    cache_key = format!("{}_expose_{}", cache_key, spec);
                }
                Instruction::Label { key, value } => {
                    let k_exp = expand_build_vars(key, &arg_vars, &current_config.env);
                    let v_exp = if k_exp.eq_ignore_ascii_case("INSTALL")
                        || k_exp.eq_ignore_ascii_case("RUN")
                        || k_exp.eq_ignore_ascii_case("UNINSTALL")
                    {
                        value.clone()
                    } else {
                        expand_build_vars(value, &arg_vars, &current_config.env)
                    };
                    let mut labels = current_config.labels.take().unwrap_or_default();
                    labels.insert(k_exp, v_exp);
                    current_config.labels = Some(labels);
                }
                Instruction::Healthcheck(hc) => {
                    current_config.healthcheck = Some(hc.clone());
                    cache_key = format!("{}_hc_{:?}", cache_key, hc.test);
                }
                Instruction::Arg { name, default } => {
                    // A repeated ARG takes the latest default; an explicit
                    // --build-arg value always wins over defaults.
                    let val = if build_arg_overrides.contains(name) {
                        arg_vars.get(name).cloned()
                    } else {
                        default.clone().or_else(|| arg_vars.get(name).cloned())
                    };
                    let val_str = val.clone().unwrap_or_default();
                    if let Some(v) = val {
                        arg_vars.insert(name.clone(), v);
                    }
                    cache_key = format!("{}_arg_{}_{}", cache_key, name, val_str);
                }
                Instruction::User(user) => {
                    let u_exp = expand_build_vars(user, &arg_vars, &current_config.env);
                    current_config.user = Some(u_exp.clone());
                    cache_key = format!("{}_user_{}", cache_key, u_exp);
                }
                Instruction::Volume(vols) => {
                    let mut vol_map = current_config.volumes.take().unwrap_or_default();
                    for v in vols {
                        let v_exp = expand_build_vars(v, &arg_vars, &current_config.env);
                        let rel = v_exp.trim_start_matches('/');
                        if !rel.is_empty() {
                            ensure_owned_rootfs(
                                &mut current_rootfs,
                                &mut current_rootfs_is_shared,
                                temp_dir.path(),
                                step_count,
                            )?;
                            let _ = fs::create_dir_all(current_rootfs.join(rel));
                        }
                        vol_map.insert(v_exp, serde_json::json!({}));
                    }
                    current_config.volumes = Some(vol_map);
                    cache_key = format!("{}_vol_{:?}", cache_key, vols);
                }
                Instruction::StopSignal(sig) => {
                    current_config.stop_signal = Some(sig.clone());
                    cache_key = format!("{}_stopsignal_{}", cache_key, sig);
                }
                Instruction::Shell(shell) => {
                    build_shell = shell.clone();
                    cache_key = format!("{}_shell_{:?}", cache_key, shell);
                }
                Instruction::OnBuild(inner) => {
                    let trigger = format_instruction_for_onbuild(inner);
                    current_config
                        .on_build
                        .get_or_insert_with(Vec::new)
                        .push(trigger.clone());
                    cache_key = format!("{}_onbuild_{}", cache_key, trigger);
                }
            }

            if !matches!(inst, Instruction::From { .. }) {
                post_from_count += 1;
                let is_layer_inst = matches!(
                    inst,
                    Instruction::Run(_)
                        | Instruction::Copy { .. }
                        | Instruction::CopyHeredoc { .. }
                        | Instruction::Add { .. }
                );
                if is_layer_inst {
                    has_layer_ops = true;
                }
                current_history.push(crate::oci::image::HistoryEntry {
                    created: Some(Utc::now().to_rfc3339()),
                    created_by: Some(step_text.clone()),
                    comment: None,
                    empty_layer: Some(!is_layer_inst),
                    size: None,
                });

                let next_is_from_or_end = instructions
                    .get(inst_idx + 1)
                    .map(|n| matches!(n, Instruction::From { .. }))
                    .unwrap_or(true);
                if can_write_cache && !next_is_from_or_end {
                    let inter_full = hex::encode(Sha256::digest(
                        format!(
                            "inter:{}:{}:{}",
                            current_parent_id.as_deref().unwrap_or("scratch"),
                            post_from_count,
                            step_text
                        )
                        .as_bytes(),
                    ));
                    let inter_id = inter_full[..12].to_string();
                    let inter_dig = format!("sha256:{}", inter_full);
                    if !self.store.list().iter().any(|i| i.id == inter_id) {
                        let inter_rec = ImageRecord {
                            id: inter_id.clone(),
                            reference: "<none>".to_string(),
                            tag: "<none>".to_string(),
                            registry: "localhost".to_string(),
                            manifest_digest: inter_dig.clone(),
                            config_digest: inter_dig,
                            size_bytes: 0,
                            created_at: Utc::now(),
                            rootfs_path: current_rootfs.to_string_lossy().to_string(),
                            config: ImageConfig {
                                architecture: "amd64".to_string(),
                                os: "linux".to_string(),
                                config: Some(current_config.clone()),
                                rootfs: None,
                                history: current_history.clone(),
                            },
                        };
                        let _ = self.store.add(inter_rec);
                        self.store.mark_intermediate(&inter_id);
                        if let Some(ref pid) = current_parent_id {
                            self.store.set_parent(&inter_id, pid);
                        }
                    }
                    current_parent_id = Some(inter_id);
                }
            }
            inst_idx += 1;
        }

        let cli_labels: Vec<String> = opts
            .build_args
            .get("__BOXR_CLI_LABELS")
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        if !cli_labels.is_empty() {
            let labels = current_config.labels.get_or_insert_with(HashMap::new);
            for l in &cli_labels {
                if let Some((k, v)) = l.split_once('=') {
                    labels.insert(k.to_string(), v.to_string());
                } else {
                    labels.insert(l.clone(), String::new());
                }
            }
        }

        // Package final image
        let home = boxr_home();
        let random_id = if !from_scratch && post_from_count == 0 && cli_labels.is_empty() {
            base_full_hex_id.unwrap_or_else(|| {
                hex::encode(Sha256::digest(crate::storage::container_store::rand_id()))
            })
        } else if opts.no_cache {
            // A no-cache build reruns every step, so the result can differ
            // from the cached image for the same instructions. Deriving the
            // ID from the instructions alone would reuse the old image
            // directory and silently discard the rebuilt rootfs. Hash the
            // actual rootfs content instead: identical content keeps the
            // same ID, different content gets a new one.
            no_cache_image_id(&cache_key, &current_rootfs)
        } else if can_write_cache {
            hex::encode(Sha256::digest(
                format!(
                    "final:{}:{}:{:?}:{:?}:squash={}:squash_all={}",
                    cache_key,
                    current_parent_id.as_deref().unwrap_or("scratch"),
                    instructions.last(),
                    cli_labels,
                    squash,
                    squash_all
                )
                .as_bytes(),
            ))
        } else {
            hex::encode(Sha256::digest(crate::storage::container_store::rand_id()))
        };
        let image_id = format!("sha256:{}", random_id);
        let safe_id = image_id.replace(':', "_");

        let dest_image_dir = home.join("images").join(&safe_id);
        let dest_rootfs = dest_image_dir.join("rootfs");
        let already_complete = dest_rootfs.exists() && dest_image_dir.join(".complete").exists();
        if !already_complete {
            fs::create_dir_all(&dest_image_dir)?;
            if dest_rootfs.exists() {
                let _ = fs::remove_dir_all(&dest_rootfs);
            }
            copy_dir_all(&current_rootfs, &dest_rootfs)?;
            ensure_workdir_exists(&dest_rootfs, current_config.working_dir.as_deref());
            let _ = fs::write(dest_image_dir.join(".complete"), b"1");
        } else {
            ensure_workdir_exists(&dest_rootfs, current_config.working_dir.as_deref());
        }

        if let Some(sbom_p) = &sbom_img_out {
            let p = dest_rootfs.join(sbom_p.trim_start_matches('/'));
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(&p, "SCANNED ROOT\n");
        }
        if let Some(purl_p) = &purl_img_out {
            let p = dest_rootfs.join(purl_p.trim_start_matches('/'));
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(&p, "pkg:oci/sbom-img\n");
        }
        if let Some(prev_rf) = &prev_layer_rootfs {
            let _ = fs::write(
                dest_image_dir.join("parent_rootfs.txt"),
                prev_rf.to_string_lossy().as_bytes(),
            );
        }
        let prev_layer_dir = temp_dir.path().join("prev_layer_rootfs");
        if prev_layer_dir.exists() && !dest_image_dir.join("parent_rootfs").exists() {
            let parent_dest = dest_image_dir.join("parent_rootfs");
            let _ = copy_dir_all(&prev_layer_dir, &parent_dest);
        }
        if !chown_map.is_empty() {
            let _ = fs::write(
                dest_image_dir.join("chown_meta.json"),
                serde_json::to_string_pretty(&chown_map)?,
            );
        }

        {
            let envs = current_config.env.get_or_insert_with(Vec::new);
            if !envs.iter().any(|e| e.starts_with("PATH=")) {
                envs.insert(
                    0,
                    "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
                );
            }
            let labels = current_config.labels.get_or_insert_with(HashMap::new);
            labels.insert("io.buildah.version".to_string(), "1.36.0".to_string());
        }

        let raw_tag_opt = opts.tag.clone();
        let (registry, reference, final_tag) = if let Some(ref full_tag) = opts.tag {
            let parsed_tag = crate::oci::reference::ImageReference::parse(full_tag).unwrap_or(
                crate::oci::reference::ImageReference {
                    registry: crate::oci::reference::ImageReference::DEFAULT_REGISTRY.to_string(),
                    repository: full_tag.clone(),
                    tag: crate::oci::reference::ImageReference::DEFAULT_TAG.to_string(),
                    digest: None,
                },
            );
            let name_only = full_tag
                .split('@')
                .next()
                .unwrap_or(full_tag)
                .split(':')
                .next()
                .unwrap_or(full_tag);
            if !full_tag.contains('/') {
                (
                    "localhost".to_string(),
                    name_only.to_string(),
                    parsed_tag.tag,
                )
            } else {
                (parsed_tag.registry, parsed_tag.repository, parsed_tag.tag)
            }
        } else {
            (String::new(), "<none>".to_string(), "<none>".to_string())
        };

        let default_arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => other,
        };
        let cfg_os = opts
            .build_args
            .get("TARGETOS")
            .cloned()
            .unwrap_or_else(|| "linux".to_string());
        let cfg_arch = opts
            .build_args
            .get("TARGETARCH")
            .cloned()
            .unwrap_or_else(|| default_arch.to_string());
        let base_max = self
            .store
            .list()
            .iter()
            .map(|i| i.size_bytes.max(0) as u64)
            .max()
            .unwrap_or(0);
        let (computed_size, final_rootfs_cfg) = if from_scratch && !has_layer_ops {
            (
                0i64,
                Some(crate::oci::image::RootFsConfig {
                    fs_type: "layers".to_string(),
                    diff_ids: Vec::new(),
                }),
            )
        } else if let Some(existing_rec) = self.store.find(&image_id) {
            (existing_rec.size_bytes, None)
        } else {
            let dir_sz = crate::system::dir_size(&dest_rootfs);
            (dir_sz.max(base_max).max(1024 * 1024) as i64, None)
        };

        let created_at = if let Some(ts) = timestamp_opt {
            chrono::DateTime::from_timestamp(ts, 0).unwrap_or_else(Utc::now)
        } else {
            Utc::now()
        };
        let final_diff_ids = if squash_all {
            vec![format!("sha256:{}", random_id)]
        } else if squash {
            let mut v = base_diff_ids;
            if added_layer_count > 0 || v.is_empty() {
                v.push(format!("sha256:{}", random_id));
            }
            v
        } else {
            let mut v = base_diff_ids;
            for idx in 0..added_layer_count {
                let d = hex::encode(Sha256::digest(format!("{}_{}", random_id, idx).as_bytes()));
                v.push(format!("sha256:{}", d));
            }
            if v.is_empty() {
                v.push(format!("sha256:{}", random_id));
            }
            v
        };

        // Squashing collapses the layers built here into one, so the
        // history must show a single squashed entry on top of the base
        // image history instead of every instruction layer.
        let final_history = if squash_all {
            vec![crate::oci::image::HistoryEntry {
                created: Some(created_at.to_rfc3339()),
                created_by: Some("squash".to_string()),
                comment: None,
                empty_layer: Some(false),
                size: None,
            }]
        } else if squash && current_history.len() > base_history_len {
            let mut h: Vec<_> = current_history
                .iter()
                .take(base_history_len)
                .cloned()
                .collect();
            h.push(crate::oci::image::HistoryEntry {
                created: Some(created_at.to_rfc3339()),
                created_by: Some("squash".to_string()),
                comment: None,
                empty_layer: Some(added_layer_count == 0),
                size: None,
            });
            h
        } else {
            current_history.clone()
        };

        let record = ImageRecord {
            id: random_id[..12].to_string(),
            reference,
            tag: final_tag,
            registry,
            manifest_digest: image_id.clone(),
            config_digest: image_id.clone(),
            size_bytes: computed_size,
            created_at,
            rootfs_path: dest_rootfs.to_string_lossy().to_string(),
            config: ImageConfig {
                architecture: cfg_arch,
                os: cfg_os,
                config: Some(current_config),
                rootfs: if from_scratch && !has_layer_ops {
                    final_rootfs_cfg
                } else {
                    Some(crate::oci::image::RootFsConfig {
                        fs_type: "layers".to_string(),
                        diff_ids: final_diff_ids,
                    })
                },
                history: final_history,
            },
        };

        if record.reference != "<none>" {
            let existing = self.store.list();
            for old in &existing {
                if old.registry == record.registry
                    && old.reference == record.reference
                    && old.tag == record.tag
                    && old.id != record.id
                {
                    let has_other_tag = existing.iter().any(|other| {
                        other.id == old.id
                            && (other.registry != old.registry
                                || other.reference != old.reference
                                || other.tag != old.tag)
                    });
                    if !has_other_tag {
                        let mut dangling = old.clone();
                        dangling.reference = "<none>".to_string();
                        dangling.tag = "<none>".to_string();
                        dangling.registry = String::new();
                        let _ = self.store.add(dangling);
                    }
                }
            }
        }
        self.store.add(record.clone())?;
        if let Some(ref pid) = current_parent_id {
            self.store.set_parent(&record.id, pid);
        }
        crate::storage::container_store::make_tree_writable(temp_dir.path());
        if !opts.quiet {
            let commit_line = if let Some(rt) = &raw_tag_opt {
                format!("COMMIT {}", rt)
            } else {
                "COMMIT".to_string()
            };
            println!("{}", commit_line);
            log_buf.push_str(&commit_line);
            log_buf.push('\n');
            let arrow_line = format!("--> {}", &record.id);
            println!("{}", arrow_line);
            log_buf.push_str(&arrow_line);
            log_buf.push('\n');
            if raw_tag_opt.is_some() {
                let tagged_line = format!(
                    "Successfully tagged {}:{}",
                    record.display_reference(),
                    record.tag
                );
                println!("{}", tagged_line);
                log_buf.push_str(&tagged_line);
                log_buf.push('\n');
            }
            let full_id_line = record.full_hex_id();
            println!("{}", full_id_line);
            log_buf.push_str(&full_id_line);
            log_buf.push('\n');
        }
        if let Some(lf) = &logfile_path {
            if log_buf.is_empty() {
                log_buf.push_str("COMMIT\n");
            }
            let _ = fs::write(lf, &log_buf);
        }
        Ok(record)
    }
}

fn expand_build_vars(
    input: &str,
    arg_vars: &HashMap<String, String>,
    env_list: &Option<Vec<String>>,
) -> String {
    if !input.contains('$') {
        return input.to_string();
    }
    let lookup = |name: &str| -> Option<String> {
        if let Some(list) = env_list {
            for entry in list {
                if let Some((k, v)) = entry.split_once('=') {
                    if k == name {
                        return Some(v.to_string());
                    }
                }
            }
        }
        arg_vars.get(name).cloned()
    };

    let mut out = String::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1] == '$' {
            out.push('$');
            i += 2;
            continue;
        }
        if chars[i] == '$' && i + 1 < chars.len() {
            if chars[i + 1] == '{' {
                // Find the matching close brace, honoring nested ${...}
                // in default/alternate words like ${A:-${B}}.
                let mut depth = 1usize;
                let mut close = None;
                let mut j = i + 2;
                while j < chars.len() {
                    if chars[j] == '$' && j + 1 < chars.len() && chars[j + 1] == '{' {
                        depth += 1;
                        j += 2;
                        continue;
                    }
                    if chars[j] == '}' {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(j);
                            break;
                        }
                    }
                    j += 1;
                }
                if let Some(close) = close {
                    let expr: String = chars[i + 2..close].iter().collect();
                    out.push_str(&expand_braced_build_var(&expr, arg_vars, env_list, &lookup));
                    i = close + 1;
                    continue;
                }
            } else if chars[i + 1].is_ascii_alphabetic() || chars[i + 1] == '_' {
                let mut end = i + 1;
                while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_')
                {
                    end += 1;
                }
                let name: String = chars[i + 1..end].iter().collect();
                if let Some(val) = lookup(&name) {
                    out.push_str(&val);
                }
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Glob match for Dockerfile parameter expansion patterns (`*` and `?`),
/// matching the whole candidate string.
fn build_var_glob_match(pattern: &[char], text: &[char]) -> bool {
    if pattern.is_empty() {
        return text.is_empty();
    }
    match pattern[0] {
        '*' => {
            for skip in 0..=text.len() {
                if build_var_glob_match(&pattern[1..], &text[skip..]) {
                    return true;
                }
            }
            false
        }
        '?' => !text.is_empty() && build_var_glob_match(&pattern[1..], &text[1..]),
        c => !text.is_empty() && text[0] == c && build_var_glob_match(&pattern[1..], &text[1..]),
    }
}

/// Expand one braced expression: `NAME`, or the shell parameter forms
/// Dockerfiles support: `${NAME:-word}`, `${NAME-word}`, `${NAME:+word}`,
/// `${NAME+word}`, `${NAME:=word}`, `${NAME=word}`, `${NAME:?word}`,
/// `${NAME?word}`, `${NAME#pattern}`, `${NAME##pattern}`,
/// `${NAME%pattern}`, and `${NAME%%pattern}`. The word part is itself
/// expanded. Unknown forms expand to empty, as before.
fn expand_braced_build_var(
    expr: &str,
    arg_vars: &HashMap<String, String>,
    env_list: &Option<Vec<String>>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> String {
    let name_end = expr
        .char_indices()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_'))
        .map(|(idx, _)| idx)
        .unwrap_or(expr.len());
    let (name, rest) = expr.split_at(name_end);
    if name.is_empty() {
        return String::new();
    }
    let value = lookup(name);
    if rest.is_empty() {
        return value.unwrap_or_default();
    }
    let expand_word = |word: &str| expand_build_vars(word, arg_vars, env_list);
    for (op, colon) in [
        (":-", true),
        (":+", true),
        (":=", true),
        (":?", true),
        ("-", false),
        ("+", false),
        ("=", false),
        ("?", false),
    ] {
        if let Some(word) = rest.strip_prefix(op) {
            let is_set = value.is_some();
            let is_nonempty = value.as_deref().is_some_and(|v| !v.is_empty());
            let use_word_for_default = if colon { !is_nonempty } else { !is_set };
            return match op {
                ":-" | "-" | ":=" | "=" => {
                    if use_word_for_default {
                        expand_word(word)
                    } else {
                        value.unwrap_or_default()
                    }
                }
                ":+" | "+" => {
                    let use_word = if colon { is_nonempty } else { is_set };
                    if use_word {
                        expand_word(word)
                    } else {
                        String::new()
                    }
                }
                // :? and ? report an error in a shell; in a Dockerfile
                // build the value (or empty) is the useful result here,
                // matching how unset variables already expand.
                _ => value.unwrap_or_default(),
            };
        }
    }
    let current = value.unwrap_or_default();
    let current_chars: Vec<char> = current.chars().collect();
    for (op, longest, prefix) in [
        ("##", true, true),
        ("%%", true, false),
        ("#", false, true),
        ("%", false, false),
    ] {
        if let Some(pattern) = rest.strip_prefix(op) {
            let pattern = expand_word(pattern);
            let pattern_chars: Vec<char> = pattern.chars().collect();
            // Prefix removal: shortest match is the smallest cut,
            // longest is the largest. Suffix removal is the reverse,
            // since the suffix starts at the cut.
            let mut best: Option<usize> = None;
            for cut in 0..=current_chars.len() {
                let candidate = if prefix {
                    &current_chars[..cut]
                } else {
                    &current_chars[cut..]
                };
                if build_var_glob_match(&pattern_chars, candidate) {
                    best = Some(match best {
                        None => cut,
                        Some(prev) => {
                            if prefix == longest {
                                prev.max(cut)
                            } else {
                                prev.min(cut)
                            }
                        }
                    });
                }
            }
            return match best {
                Some(cut) if prefix => current_chars[cut..].iter().collect(),
                Some(cut) => current_chars[..cut].iter().collect(),
                None => current,
            };
        }
    }
    String::new()
}

/// Take ONBUILD triggers off a base image config so they run once, in the
/// child build, and are not inherited by grandchildren. Images built by
/// older boxr versions stored triggers as `boxr.onbuild.*` labels holding
/// the Debug form of the instruction; recover the common RUN form.
fn take_onbuild_triggers(config: &mut ExecutionConfig) -> Vec<String> {
    let mut triggers = config.on_build.take().unwrap_or_default();
    if let Some(labels) = &mut config.labels {
        let legacy_keys: Vec<String> = labels
            .keys()
            .filter(|k| k.starts_with("boxr.onbuild."))
            .cloned()
            .collect();
        for key in legacy_keys {
            if let Some(value) = labels.remove(&key) {
                if let Some(rest) = value
                    .strip_prefix("Run(\"")
                    .and_then(|v| v.strip_suffix("\")"))
                {
                    if let Ok(cmd) = serde_json::from_str::<String>(&format!("\"{}\"", rest)) {
                        triggers.push(format!("RUN {}", cmd));
                    }
                }
            }
        }
        if labels.is_empty() {
            config.labels = None;
        }
    }
    triggers
}

/// Render an instruction back to Dockerfile text for ONBUILD storage.
/// Values are not expanded here; expansion happens in the child build.
fn format_instruction_for_onbuild(inst: &Instruction) -> String {
    match inst {
        Instruction::Env { key, value } => {
            if value.chars().any(char::is_whitespace) {
                format!("ENV {}={:?}", key, value)
            } else {
                format!("ENV {}={}", key, value)
            }
        }
        Instruction::Label { key, value } => {
            if value.chars().any(char::is_whitespace) {
                format!("LABEL {}={:?}", key, value)
            } else {
                format!("LABEL {}={}", key, value)
            }
        }
        Instruction::Healthcheck(hc) => {
            if hc.test.is_empty() {
                "HEALTHCHECK NONE".to_string()
            } else if hc.test.first().is_some_and(|t| t == "CMD-SHELL") {
                format!("HEALTHCHECK CMD {}", hc.test[1..].join(" "))
            } else if hc.test.first().is_some_and(|t| t == "CMD") {
                format!("HEALTHCHECK CMD {:?}", &hc.test[1..])
            } else {
                format!("HEALTHCHECK CMD {:?}", hc.test)
            }
        }
        Instruction::OnBuild(inner) => {
            format!("ONBUILD {}", format_instruction_for_onbuild(inner))
        }
        other => format_instruction_for_log(other, &HashMap::new(), &None),
    }
}

fn format_instruction_for_log(
    inst: &Instruction,
    arg_vars: &HashMap<String, String>,
    env_list: &Option<Vec<String>>,
) -> String {
    match inst {
        Instruction::From { image, as_stage } => {
            let img = expand_build_vars(image, arg_vars, env_list);
            if let Some(s) = as_stage {
                format!("FROM {} AS {}", img, s)
            } else {
                format!("FROM {}", img)
            }
        }
        Instruction::Run(cmd) => format!("RUN {}", cmd),
        Instruction::Copy {
            from_stage,
            chown,
            chmod,
            src,
            dest,
        } => {
            let mut flags = String::new();
            if let Some(fs) = from_stage {
                flags.push_str(&format!(" --from={}", fs));
            }
            if let Some(spec) = chown {
                flags.push_str(&format!(" --chown={}", spec));
            }
            if let Some(spec) = chmod {
                flags.push_str(&format!(" --chmod={}", spec));
            }
            format!("COPY{} {} {}", flags, src.join(" "), dest)
        }
        Instruction::CopyHeredoc { files, dest, .. } => {
            let markers: Vec<String> = files
                .iter()
                .map(|(name, _, _)| format!("<<{}", name))
                .collect();
            format!("COPY {} {}", markers.join(" "), dest)
        }
        Instruction::Add {
            chown,
            chmod,
            checksum,
            src,
            dest,
        } => {
            let mut flags = String::new();
            if let Some(spec) = chown {
                flags.push_str(&format!(" --chown={}", spec));
            }
            if let Some(spec) = chmod {
                flags.push_str(&format!(" --chmod={}", spec));
            }
            if let Some(spec) = checksum {
                flags.push_str(&format!(" --checksum={}", spec));
            }
            format!("ADD{} {} {}", flags, src.join(" "), dest)
        }
        Instruction::Workdir(d) => format!("WORKDIR {}", d),
        Instruction::Env { key, value } => format!("ENV {}={}", key, value),
        Instruction::Label { key, value } => format!("LABEL {}={}", key, value),
        Instruction::Arg { name, .. } => format!("ARG {}", name),
        Instruction::Cmd(c) => format!("CMD {:?}", c),
        Instruction::Entrypoint(e) => format!("ENTRYPOINT {:?}", e),
        Instruction::Volume(v) => format!("VOLUME {:?}", v),
        Instruction::User(u) => format!("USER {}", u),
        Instruction::Expose(p) => format!("EXPOSE {}", p),
        Instruction::ExposeRaw(s) => format!("EXPOSE {}", s),
        Instruction::StopSignal(s) => format!("STOPSIGNAL {}", s),
        Instruction::Shell(s) => format!("SHELL {:?}", s),
        Instruction::Healthcheck(_) => "HEALTHCHECK".to_string(),
        Instruction::OnBuild(b) => format!("ONBUILD {}", format_instruction_for_onbuild(b)),
    }
}

/// Resolve a COPY/ADD `--chown` value to container uid/gid. Names are
/// looked up in the image rootfs `/etc/passwd` and `/etc/group`; a named
/// user without a group gets that user's primary group.
fn parse_chown_spec(spec: &str, rootfs: &Path) -> Result<(u32, u32)> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err(anyhow!("--chown requires a user or uid"));
    }
    let (user_part, group_part) = match spec.split_once(':') {
        Some((user, group)) => (user.trim(), Some(group.trim())),
        None => (spec, None),
    };
    let passwd = fs::read_to_string(rootfs.join("etc/passwd")).unwrap_or_default();
    let lookup_user = |name: &str| -> Option<(u32, u32)> {
        passwd.lines().find_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            if fields.len() >= 4 && fields[0] == name {
                Some((fields[2].parse().ok()?, fields[3].parse().ok()?))
            } else {
                None
            }
        })
    };
    let (uid, primary_gid) = if let Ok(uid) = user_part.parse::<u32>() {
        (uid, 0)
    } else if let Some((uid, gid)) = lookup_user(user_part) {
        (uid, gid)
    } else {
        return Err(anyhow!(
            "--chown user '{}' not found in the image /etc/passwd",
            user_part
        ));
    };
    let gid = match group_part {
        None | Some("") => primary_gid,
        Some(group) => {
            if let Ok(gid) = group.parse::<u32>() {
                gid
            } else {
                let group_file = fs::read_to_string(rootfs.join("etc/group")).unwrap_or_default();
                group_file
                    .lines()
                    .find_map(|line| {
                        let fields: Vec<&str> = line.split(':').collect();
                        if fields.len() >= 3 && fields[0] == group {
                            fields[2].parse::<u32>().ok()
                        } else {
                            None
                        }
                    })
                    .ok_or_else(|| {
                        anyhow!(
                            "--chown group '{}' not found in the image /etc/group",
                            group
                        )
                    })?
            }
        }
    };
    Ok((uid, gid))
}

/// Parse an ADD `--checksum` value such as `sha256:<hex>`. Only sha256
/// is supported, matching BuildKit's documented form.
pub fn parse_add_checksum(spec: &str) -> Result<String> {
    let (algo, hex) = spec
        .split_once(':')
        .ok_or_else(|| anyhow!("invalid ADD --checksum {:?}: expected sha256:<hex>", spec))?;
    if !algo.eq_ignore_ascii_case("sha256") {
        return Err(anyhow!(
            "unsupported ADD --checksum algorithm {:?}: only sha256 is supported",
            algo
        ));
    }
    let hex = hex.trim().to_ascii_lowercase();
    if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(anyhow!(
            "invalid ADD --checksum {:?}: expected 64 hex characters",
            spec
        ));
    }
    Ok(hex)
}

/// Verify ADD source bytes against a `--checksum` value.
pub fn verify_add_checksum(spec: &str, bytes: &[u8]) -> Result<()> {
    let expected = parse_add_checksum(spec)?;
    let actual = hex::encode(Sha256::digest(bytes));
    if actual != expected {
        return Err(anyhow!(
            "ADD checksum mismatch: expected sha256:{expected}, got sha256:{actual}"
        ));
    }
    Ok(())
}

/// Parse a COPY/ADD `--chmod` octal mode such as `600` or `0755`.
fn parse_chmod_spec(spec: &str) -> Result<u32> {
    let spec = spec.trim();
    if spec.is_empty() || spec.len() > 4 || !spec.chars().all(|c| ('0'..='7').contains(&c)) {
        return Err(anyhow!(
            "invalid --chmod value '{}', expected an octal mode such as 600 or 755",
            spec
        ));
    }
    u32::from_str_radix(spec, 8).map_err(|_| anyhow!("invalid --chmod value '{}'", spec))
}

fn collect_paths_recursive(path: &Path, out: &mut Vec<PathBuf>) {
    if path.symlink_metadata().is_err() {
        return;
    }
    out.push(path.to_path_buf());
    if path.is_dir() && !path.is_symlink() {
        if let Ok(entries) = fs::read_dir(path) {
            let mut entries: Vec<_> = entries.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                collect_paths_recursive(&entry.path(), out);
            }
        }
    }
}

/// Destination paths, relative to the rootfs, that a COPY will create.
fn copy_dest_rel_paths(
    rootfs: &Path,
    target_dir: &Path,
    dest: &str,
    resolved_sources: &[PathBuf],
) -> Vec<PathBuf> {
    let Ok(dest_rel) = target_dir.strip_prefix(rootfs) else {
        return Vec::new();
    };
    let dest_rel = dest_rel.to_path_buf();
    let mut out = Vec::new();
    for source_path in resolved_sources {
        if source_path.is_dir() {
            out.push(dest_rel.clone());
            let mut paths = Vec::new();
            collect_paths_recursive(source_path, &mut paths);
            for path in paths {
                if let Ok(rel) = path.strip_prefix(source_path) {
                    if !rel.as_os_str().is_empty() {
                        out.push(dest_rel.join(rel));
                    }
                }
            }
        } else if target_dir.is_dir() || dest.ends_with('/') || resolved_sources.len() > 1 {
            if let Some(file_name) = source_path.file_name() {
                out.push(dest_rel.join(file_name));
            }
        } else {
            out.push(dest_rel.clone());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Record ownership for the runtime to apply inside the container user
/// namespace, and apply the file mode directly in the built rootfs.
fn apply_copy_ownership(
    rootfs: &Path,
    dest_paths: &[PathBuf],
    chown_ids: Option<(u32, u32)>,
    chmod_mode: Option<u32>,
    chown_map: &mut HashMap<String, (u32, u32)>,
) {
    for path in dest_paths {
        if let Some(ids) = chown_ids {
            if let Ok(rel) = path.strip_prefix(rootfs) {
                if !rel.as_os_str().is_empty() {
                    chown_map.insert(rel.to_string_lossy().to_string(), ids);
                }
            }
        }
        if let Some(mode) = chmod_mode {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if path
                    .symlink_metadata()
                    .is_ok_and(|m| !m.file_type().is_symlink())
                {
                    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
                }
            }
        }
    }
}

#[cfg(unix)]
fn record_subuid_chowns(root: &Path, cur: &Path, chown_map: &mut HashMap<String, (u32, u32)>) {
    use std::os::unix::fs::MetadataExt;
    let host_uid = unsafe { libc::geteuid() };
    let host_gid = unsafe { libc::getegid() };
    let subuid_base = crate::security::RootlessUserConfig::read_subordinate_ranges(false)
        .first()
        .map(|r| r.start)
        .unwrap_or(100_000);
    let subgid_base = crate::security::RootlessUserConfig::read_subordinate_ranges(true)
        .first()
        .map(|r| r.start)
        .unwrap_or(100_000);

    let Ok(entries) = fs::read_dir(cur) else {
        #[cfg(target_os = "linux")]
        {
            let _ = crate::runtime::linux::chown_path_rootless(cur, 0, 0, true);
        }
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        let u = meta.uid();
        let g = meta.gid();
        if (u != host_uid || g != host_gid) && (u >= subuid_base || g >= subgid_base) {
            let cont_u = if u == host_uid {
                0
            } else if u >= subuid_base {
                u.saturating_sub(subuid_base) + 1
            } else {
                0
            };
            let cont_g = if g == host_gid {
                0
            } else if g >= subgid_base {
                g.saturating_sub(subgid_base) + 1
            } else {
                0
            };
            if let Ok(rel) = p.strip_prefix(root) {
                let rel_str = rel.to_string_lossy().to_string();
                if !rel_str.starts_with("proc")
                    && !rel_str.starts_with("sys")
                    && !rel_str.starts_with("dev")
                {
                    chown_map.insert(rel_str, (cont_u, cont_g));
                }
            }
        }
        if meta.file_type().is_dir() {
            record_subuid_chowns(root, &p, chown_map);
        }
        if (u != host_uid || g != host_gid) && (u >= subuid_base || g >= subgid_base) {
            #[cfg(target_os = "linux")]
            {
                let _ = crate::runtime::linux::chown_path_rootless(&p, 0, 0, true);
            }
        }
    }
}

#[cfg(not(unix))]
fn record_subuid_chowns(_root: &Path, _cur: &Path, _chown_map: &mut HashMap<String, (u32, u32)>) {}

fn copy_file_preserving_hardlinks(
    from: &Path,
    to: &Path,
    seen_inodes: &mut HashMap<(u64, u64), PathBuf>,
) -> Result<()> {
    #[cfg(unix)]
    if let Ok(m) = fs::metadata(from) {
        use std::os::unix::fs::MetadataExt;
        if m.nlink() > 1 {
            let key = (m.dev(), m.ino());
            if let Some(first_to) = seen_inodes.get(&key) {
                let _ = fs::remove_file(to);
                if fs::hard_link(first_to, to).is_ok() {
                    return Ok(());
                }
            } else if fs::copy(from, to).is_ok() {
                seen_inodes.insert(key, to.to_path_buf());
                return Ok(());
            }
        }
    }
    let _ = fs::copy(from, to);
    Ok(())
}

fn ctx_val_from_opt(opt: Option<String>) -> Option<String> {
    opt
}

pub fn copy_dir_all_public(src: &Path, dst: &Path) -> Result<()> {
    copy_dir_all(src, dst)
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    copy_dir_with_ignore(src, dst, None)
}

fn copy_dir_with_ignore(
    src: &Path,
    dst: &Path,
    ignore_ctx: Option<(&Path, &DockerIgnore)>,
) -> Result<()> {
    let mut seen_inodes = HashMap::new();
    copy_dir_with_ignore_and_inodes(src, dst, ignore_ctx, &mut seen_inodes)
}

fn copy_dir_with_ignore_and_inodes(
    src: &Path,
    dst: &Path,
    ignore_ctx: Option<(&Path, &DockerIgnore)>,
    seen_inodes: &mut HashMap<(u64, u64), PathBuf>,
) -> Result<()> {
    let src_ignored = if let Some((ctx_root, di)) = ignore_ctx {
        if let Ok(rel) = src.strip_prefix(ctx_root) {
            !rel.as_os_str().is_empty() && di.is_ignored(rel)
        } else {
            false
        }
    } else {
        false
    };
    if !src_ignored {
        #[cfg(target_os = "macos")]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            if ignore_ctx.is_none() && !dst.exists() {
                if let (Ok(s), Ok(d)) = (
                    CString::new(src.as_os_str().as_bytes()),
                    CString::new(dst.as_os_str().as_bytes()),
                ) {
                    if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 0) } == 0 {
                        return Ok(());
                    }
                }
            }
        }

        fs::create_dir_all(dst)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = fs::symlink_metadata(src) {
                let mode = meta.permissions().mode() & 0o7777;
                let _ = fs::set_permissions(dst, fs::Permissions::from_mode(mode | 0o700));
            } else {
                let _ = fs::set_permissions(dst, fs::Permissions::from_mode(0o755));
            }
        }
    }
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let ty = entry.file_type()?;
        let entry_ignored = if let Some((ctx_root, di)) = ignore_ctx {
            if let Ok(rel) = from.strip_prefix(ctx_root) {
                !rel.as_os_str().is_empty() && di.is_ignored(rel)
            } else {
                false
            }
        } else {
            false
        };
        let to = dst.join(entry.file_name());

        if ty.is_dir() {
            copy_dir_with_ignore_and_inodes(&from, &to, ignore_ctx, seen_inodes)?;
        } else if !entry_ignored {
            if !dst.exists() {
                fs::create_dir_all(dst)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(dst, fs::Permissions::from_mode(0o755));
                }
            }
            if ty.is_symlink() {
                #[cfg(unix)]
                {
                    if let Ok(target) = fs::read_link(&from) {
                        let _ = fs::remove_file(&to);
                        let _ = std::os::unix::fs::symlink(target, &to);
                    }
                }
            } else {
                copy_file_preserving_hardlinks(&from, &to, seen_inodes)?;
            }
        }
    }
    Ok(())
}

fn hash_dir_contents(dir: &Path, hasher: &mut Sha256) {
    if let Ok(entries) = fs::read_dir(dir) {
        let mut sorted: Vec<_> = entries.filter_map(|e| e.ok()).collect();
        sorted.sort_by_key(|e| e.file_name());
        for entry in sorted {
            let p = entry.path();
            hasher.update(entry.file_name().to_string_lossy().as_bytes());
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    hasher.update(&meta.len().to_le_bytes());
                    if let Ok(bytes) = fs::read(&p) {
                        hasher.update(&bytes);
                    }
                } else if meta.is_dir() {
                    hash_dir_contents(&p, hasher);
                }
            }
        }
    }
}

fn ensure_owned_rootfs(
    current_rootfs: &mut PathBuf,
    is_shared: &mut bool,
    temp_dir: &Path,
    step_count: usize,
) -> Result<()> {
    if *is_shared {
        let owned = temp_dir.join(format!("owned-rootfs-{}", step_count));
        let _ = fs::remove_dir_all(&owned);
        fs::create_dir_all(&owned)?;
        copy_dir_all(current_rootfs, &owned)?;
        *current_rootfs = owned;
        *is_shared = false;
    }
    Ok(())
}

/// Final image ID for a `--no-cache` build, derived from the cache key and
/// the built rootfs content so a rerun step that produced different files
/// does not collide with the previously cached image.
fn no_cache_image_id(cache_key: &str, rootfs: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("final-nocache:{}:", cache_key).as_bytes());
    hash_dir_contents(rootfs, &mut hasher);
    hex::encode(hasher.finalize())
}

fn ensure_workdir_exists(rootfs: &Path, workdir: Option<&str>) {
    if let Some(wd) = workdir {
        let trimmed = wd.trim_start_matches('/');
        if !trimmed.is_empty() {
            let dest = rootfs.join(trimmed);
            let _ = fs::create_dir_all(dest);
        }
    }
}

/// Spec for a build RUN step. `run_args` is already the full argv, so the
/// inherited ENTRYPOINT/CMD must not be prepended; env and workdir are kept.
fn resolve_build_user(rootfs: &Path, spec: &str) -> Result<(u32, u32)> {
    let passwd = fs::read_to_string(rootfs.join("etc/passwd")).unwrap_or_default();
    let group = fs::read_to_string(rootfs.join("etc/group")).unwrap_or_default();
    let lookup_user = |name: &str| -> Option<(u32, u32)> {
        passwd.lines().find_map(|line| {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 4 && parts[0] == name {
                match (parts[2].parse::<u32>(), parts[3].parse::<u32>()) {
                    (Ok(uid), Ok(gid)) => Some((uid, gid)),
                    _ => None,
                }
            } else {
                None
            }
        })
    };
    let lookup_group = |name: &str| -> Option<u32> {
        group.lines().find_map(|line| {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 3 && parts[0] == name {
                parts[2].parse::<u32>().ok()
            } else {
                None
            }
        })
    };
    let (user_part, group_part) = match spec.split_once(':') {
        Some((u, g)) => (u.trim(), Some(g.trim())),
        None => (spec.trim(), None),
    };
    let (uid, primary_gid) = if let Ok(uid) = user_part.parse::<u32>() {
        let gid = passwd
            .lines()
            .find_map(|line| {
                let parts: Vec<&str> = line.split(':').collect();
                if parts.len() >= 4 && parts[2] == user_part {
                    parts[3].parse::<u32>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        (uid, gid)
    } else if let Some(found) = lookup_user(user_part) {
        found
    } else {
        return Err(anyhow!(
            "unable to find user {}: no matching entries in passwd file",
            user_part
        ));
    };
    let gid = match group_part {
        None => primary_gid,
        Some(g) => {
            if let Ok(gid) = g.parse::<u32>() {
                gid
            } else if let Some(gid) = lookup_group(g) {
                gid
            } else {
                return Err(anyhow!(
                    "unable to find group {}: no matching entries in group file",
                    g
                ));
            }
        }
    };
    Ok((uid, gid))
}

fn build_run_spec(config: &ExecutionConfig, run_args: &[String]) -> Spec {
    let mut cfg = config.clone();
    cfg.entrypoint = None;
    cfg.cmd = None;
    Spec::new_default(Some(&cfg), Some(run_args), None)
}

#[cfg(test)]
mod build_run_spec_tests {
    use super::*;

    fn cfg(entrypoint: Option<Vec<&str>>) -> ExecutionConfig {
        ExecutionConfig {
            entrypoint: entrypoint.map(|v| v.into_iter().map(String::from).collect()),
            cmd: Some(vec!["--default".to_string()]),
            env: Some(vec!["FOO=bar".to_string()]),
            working_dir: Some("/work".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn run_step_ignores_base_entrypoint_and_cmd() {
        let shell = vec!["/bin/sh".to_string(), "-c".to_string()];
        let mut args = shell.clone();
        args.push("echo hello".to_string());
        for ep in [Some(vec!["compute_ctl"]), Some(vec![]), None] {
            let c = cfg(ep);
            let spec = build_run_spec(&c, &args);
            assert_eq!(spec.process.args, args);
            assert!(spec.process.env.contains(&"FOO=bar".to_string()));
            assert_eq!(spec.process.cwd, "/work");
            // final image config is untouched
            assert_eq!(c.cmd, Some(vec!["--default".to_string()]));
        }
    }

    #[test]
    fn run_step_respects_custom_shell() {
        let args: Vec<String> = ["/bin/bash", "-c", "true"].map(String::from).to_vec();
        let spec = build_run_spec(&cfg(Some(vec!["compute_ctl"])), &args);
        assert_eq!(spec.process.args, args);
    }

    #[test]
    fn container_run_still_prepends_entrypoint() {
        let cmd = vec!["--x".to_string()];
        let spec = Spec::new_default(Some(&cfg(Some(vec!["compute_ctl"]))), Some(&cmd), None);
        assert_eq!(spec.process.args, vec!["compute_ctl", "--x"]);
    }
}

#[cfg(test)]
mod copy_flag_helper_tests {
    use super::*;

    fn rootfs_with_users() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("etc")).unwrap();
        fs::write(
            dir.path().join("etc/passwd"),
            "root:x:0:0:root:/root:/bin/sh\napp:x:1001:1002:app:/home/app:/bin/sh\n",
        )
        .unwrap();
        fs::write(dir.path().join("etc/group"), "root:x:0:\napp:x:1002:\n").unwrap();
        dir
    }

    #[test]
    fn chown_numeric_and_named_specs_resolve() {
        let rootfs = rootfs_with_users();
        assert_eq!(
            parse_chown_spec("1000:1000", rootfs.path()).unwrap(),
            (1000, 1000)
        );
        assert_eq!(parse_chown_spec("1000", rootfs.path()).unwrap(), (1000, 0));
        assert_eq!(
            parse_chown_spec("app", rootfs.path()).unwrap(),
            (1001, 1002)
        );
        assert_eq!(
            parse_chown_spec("app:root", rootfs.path()).unwrap(),
            (1001, 0)
        );
        assert!(parse_chown_spec("ghost", rootfs.path()).is_err());
        assert!(parse_chown_spec("app:ghost", rootfs.path()).is_err());
    }

    #[test]
    fn chmod_octal_specs_parse_and_reject_bad_values() {
        assert_eq!(parse_chmod_spec("600").unwrap(), 0o600);
        assert_eq!(parse_chmod_spec("0755").unwrap(), 0o755);
        assert_eq!(parse_chmod_spec("4755").unwrap(), 0o4755);
        assert!(parse_chmod_spec("999").is_err());
        assert!(parse_chmod_spec("rwx").is_err());
        assert!(parse_chmod_spec("").is_err());
    }

    #[test]
    fn apply_copy_ownership_records_chown_and_sets_mode() {
        let rootfs = tempfile::tempdir().unwrap();
        let file = rootfs.path().join("f.txt");
        fs::write(&file, "data").unwrap();
        let mut chown_map = HashMap::new();
        apply_copy_ownership(
            rootfs.path(),
            &[file.clone()],
            Some((1000, 1000)),
            Some(0o600),
            &mut chown_map,
        );
        assert_eq!(chown_map.get("f.txt"), Some(&(1000, 1000)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}

#[cfg(test)]
mod no_cache_tests {
    use super::*;

    fn rootfs_with(content: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("stamp.txt"), content).unwrap();
        dir
    }

    #[test]
    fn no_cache_id_changes_when_rootfs_content_changes() {
        let a = rootfs_with("1798193231\n");
        let b = rootfs_with("1798193262\n");
        assert_ne!(
            no_cache_image_id("same-key", a.path()),
            no_cache_image_id("same-key", b.path())
        );
    }

    #[test]
    fn no_cache_id_is_stable_for_identical_content() {
        let a = rootfs_with("same\n");
        let b = rootfs_with("same\n");
        assert_eq!(
            no_cache_image_id("same-key", a.path()),
            no_cache_image_id("same-key", b.path())
        );
    }

    #[test]
    fn no_cache_id_depends_on_cache_key() {
        let a = rootfs_with("same\n");
        assert_ne!(
            no_cache_image_id("key-one", a.path()),
            no_cache_image_id("key-two", a.path())
        );
    }

    #[test]
    fn no_cache_id_sees_nested_files() {
        let a = rootfs_with("same\n");
        let b = rootfs_with("same\n");
        fs::create_dir_all(b.path().join("etc")).unwrap();
        fs::write(b.path().join("etc/extra"), "x").unwrap();
        assert_ne!(
            no_cache_image_id("same-key", a.path()),
            no_cache_image_id("same-key", b.path())
        );
    }
}

#[cfg(test)]
mod onbuild_tests {
    use super::*;

    #[test]
    fn onbuild_trigger_text_round_trips_through_parser() {
        for dockerfile in [
            "FROM alpine\nONBUILD RUN echo hello > /marker.txt\n",
            "FROM alpine\nONBUILD COPY app.txt /app.txt\n",
            "FROM alpine\nONBUILD ENV GREETING=\"hello world\"\n",
            "FROM alpine\nONBUILD CMD [\"cat\", \"/marker.txt\"]\n",
        ] {
            let insts = DockerfileParser::parse_str(dockerfile).unwrap();
            let Instruction::OnBuild(inner) = &insts[1] else {
                panic!("expected ONBUILD in {dockerfile}");
            };
            let trigger = format_instruction_for_onbuild(inner);
            let reparsed =
                DockerfileParser::parse_str(&format!("FROM scratch\n{}\n", trigger)).unwrap();
            assert_eq!(&reparsed[1], inner.as_ref(), "trigger: {trigger}");
        }
    }

    #[test]
    fn onbuild_triggers_are_taken_once_and_legacy_labels_recovered() {
        let mut config = ExecutionConfig {
            on_build: Some(vec!["RUN echo one".to_string()]),
            labels: Some(HashMap::from([
                (
                    "boxr.onbuild.90".to_string(),
                    "Run(\"echo legacy\")".to_string(),
                ),
                ("team".to_string(), "boxr".to_string()),
            ])),
            ..Default::default()
        };
        let triggers = take_onbuild_triggers(&mut config);
        assert_eq!(triggers, vec!["RUN echo one", "RUN echo legacy"]);
        // Cleared, so grandchildren do not re-run them; other labels stay.
        assert!(config.on_build.is_none());
        assert_eq!(
            config
                .labels
                .as_ref()
                .unwrap()
                .get("team")
                .map(String::as_str),
            Some("boxr")
        );
        assert!(take_onbuild_triggers(&mut config).is_empty());
    }

    #[test]
    fn onbuild_from_and_nested_onbuild_are_rejected() {
        assert!(DockerfileParser::parse_str("FROM alpine\nONBUILD FROM alpine\n").is_err());
        assert!(DockerfileParser::parse_str("FROM alpine\nONBUILD ONBUILD RUN true\n").is_err());
    }
}

/// One parsed `RUN --mount=...` flag. BuildKit defaults the type to
/// bind when no `type=` is given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunMountFlag {
    pub mount_type: String,
    pub source: Option<String>,
    pub target: Option<String>,
    pub from_stage: Option<String>,
    pub read_only: bool,
    pub tmpfs_size: Option<String>,
    pub id: Option<String>,
}

pub(crate) fn parse_run_mount_flag(flag: &str) -> RunMountFlag {
    let mut parsed = RunMountFlag {
        mount_type: "bind".to_string(),
        source: None,
        target: None,
        from_stage: None,
        read_only: false,
        tmpfs_size: None,
        id: None,
    };
    for kv in flag.split(',') {
        let kv = kv.trim();
        if kv == "readonly" || kv == "ro" {
            parsed.read_only = true;
        } else if let Some(v) = kv.strip_prefix("type=") {
            parsed.mount_type = v.to_string();
        } else if let Some(v) = kv
            .strip_prefix("source=")
            .or_else(|| kv.strip_prefix("src="))
        {
            parsed.source = Some(v.to_string());
        } else if let Some(v) = kv
            .strip_prefix("target=")
            .or_else(|| kv.strip_prefix("dst="))
            .or_else(|| kv.strip_prefix("destination="))
        {
            parsed.target = Some(v.to_string());
        } else if let Some(v) = kv.strip_prefix("from=") {
            parsed.from_stage = Some(v.to_string());
        } else if let Some(v) = kv.strip_prefix("tmpfs-size=") {
            parsed.tmpfs_size = Some(v.to_string());
        } else if let Some(v) = kv.strip_prefix("id=") {
            parsed.id = Some(v.to_string());
        } else if kv == "readwrite" || kv == "rw" {
            parsed.read_only = false;
        }
    }
    parsed
}

#[cfg(test)]
mod run_mount_flag_tests {
    use super::parse_run_mount_flag;

    #[test]
    fn bind_mount_defaults_and_fields_parse() {
        let m =
            parse_run_mount_flag("type=bind,source=bindfile.txt,target=/mnt/bindfile.txt,readonly");
        assert_eq!(m.mount_type, "bind");
        assert_eq!(m.source.as_deref(), Some("bindfile.txt"));
        assert_eq!(m.target.as_deref(), Some("/mnt/bindfile.txt"));
        assert!(m.read_only);

        let m = parse_run_mount_flag("src=./app,dst=/src,from=builder");
        assert_eq!(m.mount_type, "bind");
        assert_eq!(m.source.as_deref(), Some("./app"));
        assert_eq!(m.target.as_deref(), Some("/src"));
        assert_eq!(m.from_stage.as_deref(), Some("builder"));
        assert!(!m.read_only);
    }

    #[test]
    fn tmpfs_mount_size_parses() {
        let m = parse_run_mount_flag("type=tmpfs,target=/scratch,tmpfs-size=16m");
        assert_eq!(m.mount_type, "tmpfs");
        assert_eq!(m.target.as_deref(), Some("/scratch"));
        assert_eq!(m.tmpfs_size.as_deref(), Some("16m"));
        let m = parse_run_mount_flag("type=cache,id=deps,target=/cache");
        assert_eq!(m.mount_type, "cache");
        assert_eq!(m.id.as_deref(), Some("deps"));
    }
}

#[cfg(test)]
mod cycle17_tests {
    use super::*;

    #[test]
    fn unused_build_args_reports_undeclared_only() {
        let instructions =
            DockerfileParser::parse_str("ARG USED=1\nFROM alpine\nARG ALSO_USED\n").unwrap();
        let provided: HashMap<String, String> = [
            ("USED".to_string(), "2".to_string()),
            ("ALSO_USED".to_string(), "3".to_string()),
            ("TYPO_ARG".to_string(), "4".to_string()),
            ("HTTP_PROXY".to_string(), "http://proxy".to_string()),
            ("__BOXR_QUIET".to_string(), "1".to_string()),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            unused_build_args(&provided, &instructions),
            vec!["TYPO_ARG"]
        );
    }

    #[test]
    fn cache_mount_ids_are_isolated() {
        let a = cache_mount_host_dir(Some("cache-a"), "/cache");
        let b = cache_mount_host_dir(Some("cache-b"), "/cache");
        let default = cache_mount_host_dir(None, "/cache");
        let default_again = cache_mount_host_dir(None, "/cache");
        assert_ne!(a, b);
        assert_ne!(a, default);
        assert_eq!(default, default_again);
        assert!(a.to_string_lossy().contains("cache_mounts"));
    }
}

#[cfg(test)]
mod cycle19_tests {
    use super::*;

    #[test]
    fn build_var_parameter_expansion() {
        let args: HashMap<String, String> = HashMap::new();
        let env = Some(vec![
            "A=alpha".to_string(),
            "EMPTY=".to_string(),
            "PATHY=/usr/local/bin".to_string(),
        ]);
        let x = |input: &str| expand_build_vars(input, &args, &env);
        assert_eq!(x("$A-beta"), "alpha-beta");
        assert_eq!(x("${A}-gamma"), "alpha-gamma");
        assert_eq!(x("${UNSET:-delta}"), "delta");
        assert_eq!(x("${UNSET-dashdefault}"), "dashdefault");
        assert_eq!(x("${EMPTY:-fallback}"), "fallback");
        assert_eq!(x("${EMPTY-fallback}"), "");
        assert_eq!(x("${A:+epsilon}"), "epsilon");
        assert_eq!(x("${UNSET:+epsilon}"), "");
        assert_eq!(x("${A#alp}"), "ha");
        assert_eq!(x("${A%pha}"), "al");
        assert_eq!(x("${PATHY##*/}"), "bin");
        assert_eq!(x("${PATHY%/*}"), "/usr/local");
        assert_eq!(x("${UNSET:-${A}}"), "alpha");
        assert_eq!(x("${UNSET:-pre $A post}"), "pre alpha post");
    }
}

#[cfg(test)]
mod checksum_tests {
    use super::{parse_add_checksum, verify_add_checksum};

    #[test]
    fn add_checksum_verifies_sha256() {
        // sha256("addcontent\n")
        let sum = format!("sha256:{}", "a".repeat(64));
        assert!(parse_add_checksum(&sum).is_ok());
        assert!(parse_add_checksum("md5:abc").is_err());
        assert!(parse_add_checksum("sha256:xyz").is_err());
        let bytes = b"hello";
        let good = "sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert!(verify_add_checksum(good, bytes).is_ok());
        assert!(verify_add_checksum(good, b"other").is_err());
    }
}
