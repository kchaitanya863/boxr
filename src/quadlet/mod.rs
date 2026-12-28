//! Podman Quadlet unit file management (.container, .kube, .volume, .network, .artifact).

use crate::storage::boxr_home;
use anyhow::{Result, anyhow};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, serde::Serialize)]
pub struct QuadletUnit {
    pub name: String,
    pub unit_type: String,
    pub path: String,
}

pub struct QuadletManager;

impl QuadletManager {
    pub fn quadlet_dir() -> PathBuf {
        if let Ok(dirs) = std::env::var("QUADLET_UNIT_DIRS") {
            if let Some(first) = dirs.split(':').find(|s| !s.is_empty()) {
                let p = PathBuf::from(first);
                let _ = fs::create_dir_all(&p);
                return p;
            }
        }
        let dir = boxr_home().join("quadlets");
        let _ = fs::create_dir_all(&dir);
        dir
    }

    pub fn systemd_quadlet_dir() -> PathBuf {
        if let Ok(dirs) = std::env::var("QUADLET_UNIT_DIRS") {
            if let Some(first) = dirs.split(':').find(|s| !s.is_empty()) {
                let p = PathBuf::from(first);
                let _ = fs::create_dir_all(&p);
                return p;
            }
        }
        #[cfg(unix)]
        let is_rootless = unsafe { libc::geteuid() != 0 };
        #[cfg(not(unix))]
        let is_rootless = false;
        let p = if is_rootless {
            let cfg = std::env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| {
                let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
                format!("{}/.config", home)
            });
            PathBuf::from(cfg).join("containers").join("systemd")
        } else {
            PathBuf::from("/etc/containers/systemd")
        };
        let _ = fs::create_dir_all(&p);
        p
    }

    pub fn list() -> Result<Vec<QuadletUnit>> {
        let dir = Self::quadlet_dir();
        let mut units = Vec::new();
        if dir.exists() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_file() {
                    let ext = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_string();
                    let name = entry.file_name().to_string_lossy().to_string();
                    if matches!(
                        ext.as_str(),
                        "container" | "kube" | "volume" | "network" | "artifact" | "image"
                    ) {
                        units.push(QuadletUnit {
                            name,
                            unit_type: ext,
                            path: path.to_string_lossy().to_string(),
                        });
                    }
                }
            }
        }
        Ok(units)
    }

    /// Reject files that can never become a working systemd unit:
    /// no sections, malformed lines, unknown sections, a missing
    /// type section, or a container/kube/image unit without the key
    /// that names what to run.
    pub fn validate_unit_content(ext: &str, content: &str) -> Result<()> {
        let type_section = match ext {
            "container" => "Container",
            "kube" => "Kube",
            "volume" => "Volume",
            "network" => "Network",
            "artifact" => "Artifact",
            "image" => "Image",
            "pod" => "Pod",
            "build" => "Build",
            other => {
                return Err(anyhow!(
                    "unsupported Quadlet file extension {:?}: expected .container, .kube, .volume, .network, .artifact, .image, .pod, or .build",
                    other
                ));
            }
        };
        let known_sections = [
            "Unit",
            "Install",
            "Service",
            "Container",
            "Kube",
            "Volume",
            "Network",
            "Artifact",
            "Image",
            "Pod",
            "Build",
        ];
        let mut section = String::new();
        let mut seen_sections: Vec<String> = Vec::new();
        let mut type_keys: Vec<String> = Vec::new();
        for (idx, raw_line) in content.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') {
                if !line.ends_with(']') || line.len() < 3 {
                    return Err(anyhow!(
                        "invalid Quadlet unit: malformed section header on line {}: {:?}",
                        idx + 1,
                        line
                    ));
                }
                section = line[1..line.len() - 1].trim().to_string();
                if !known_sections.contains(&section.as_str()) {
                    return Err(anyhow!(
                        "invalid Quadlet unit: unknown section [{}] on line {}",
                        section,
                        idx + 1
                    ));
                }
                seen_sections.push(section.clone());
                continue;
            }
            if section.is_empty() {
                return Err(anyhow!(
                    "invalid Quadlet unit: line {} is outside any section: {:?}",
                    idx + 1,
                    line
                ));
            }
            let Some((key, _value)) = line.split_once('=') else {
                return Err(anyhow!(
                    "invalid Quadlet unit: line {} is not a key=value setting: {:?}",
                    idx + 1,
                    line
                ));
            };
            if section == type_section {
                type_keys.push(key.trim().to_string());
            }
        }
        if seen_sections.is_empty() {
            return Err(anyhow!(
                "invalid Quadlet unit: no sections found, expected a [{}] section",
                type_section
            ));
        }
        if !seen_sections.iter().any(|s| s == type_section) {
            return Err(anyhow!(
                "invalid Quadlet unit: missing [{}] section for a .{} file",
                type_section,
                ext
            ));
        }
        let required: &[&str] = match ext {
            "container" => &["Image", "Rootfs"],
            "kube" => &["Yaml"],
            "image" => &["Image"],
            "artifact" => &["Artifact"],
            "build" => &["ImageTag", "File"],
            _ => &[],
        };
        if !required.is_empty() && !required.iter().any(|k| type_keys.iter().any(|t| t == k)) {
            return Err(anyhow!(
                "invalid Quadlet unit: [{}] section must set {}",
                type_section,
                required.join(" or ")
            ));
        }
        Ok(())
    }

    pub fn install(src: &Path) -> Result<QuadletUnit> {
        if !src.exists() {
            return Err(anyhow!("Quadlet source file '{}' not found", src.display()));
        }
        let ext = src
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_string();
        let content = fs::read_to_string(src)?;
        Self::validate_unit_content(&ext, &content)?;
        let fname = src
            .file_name()
            .ok_or_else(|| anyhow!("Invalid file path"))?;
        let dir = Self::quadlet_dir();
        let dest = dir.join(fname);
        fs::copy(src, &dest)?;
        let sys_dir = Self::systemd_quadlet_dir();
        if sys_dir != dir {
            let _ = fs::copy(src, sys_dir.join(fname));
        }

        let ext = dest
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("container")
            .to_string();

        Ok(QuadletUnit {
            name: fname.to_string_lossy().to_string(),
            unit_type: ext,
            path: dest.to_string_lossy().to_string(),
        })
    }

    pub fn print(name_or_path: &str) -> Result<String> {
        let dir = Self::quadlet_dir();
        let sys_dir = Self::systemd_quadlet_dir();
        let direct_path = PathBuf::from(name_or_path);
        let target = if direct_path.exists() {
            direct_path
        } else if dir.join(name_or_path).exists() {
            dir.join(name_or_path)
        } else {
            sys_dir.join(name_or_path)
        };

        if !target.exists() {
            return Err(anyhow!("Quadlet unit '{}' not found", name_or_path));
        }

        let content = fs::read_to_string(&target)?;
        Ok(content)
    }

    pub fn remove(name: &str) -> Result<()> {
        let dir = Self::quadlet_dir();
        let sys_dir = Self::systemd_quadlet_dir();
        let path = dir.join(name);
        let sys_path = sys_dir.join(name);
        if path.exists() {
            let _ = fs::remove_file(&path);
        }
        if sys_path.exists() {
            let _ = fs::remove_file(&sys_path);
        }
        if let Ok(entries) = fs::read_dir(&sys_dir) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    let sub = entry.path().join(name);
                    if sub.exists() {
                        let _ = fs::remove_file(sub);
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycle21_quadlet_unit_validation() {
        assert!(QuadletManager::validate_unit_content(
            "container",
            "[Container]\nImage=alpine:latest\nExec=sleep 1\n\n[Install]\nWantedBy=default.target\n"
        )
        .is_ok());
        assert!(QuadletManager::validate_unit_content("volume", "[Volume]\n").is_ok());
        // No sections at all.
        assert!(
            QuadletManager::validate_unit_content("container", "garbage no sections\n").is_err()
        );
        // Container without an image.
        assert!(
            QuadletManager::validate_unit_content("container", "[Container]\nExec=sleep 1\n")
                .is_err()
        );
        // Unknown section only.
        assert!(QuadletManager::validate_unit_content("container", "[Bogus]\nFoo=bar\n").is_err());
        // Missing type section.
        assert!(
            QuadletManager::validate_unit_content("container", "[Unit]\nDescription=x\n").is_err()
        );
        // Malformed setting line.
        assert!(
            QuadletManager::validate_unit_content(
                "container",
                "[Container]\nImage=alpine\nnot a setting\n"
            )
            .is_err()
        );
        // Unsupported extension.
        assert!(QuadletManager::validate_unit_content("bogus", "[Container]\nImage=x\n").is_err());
    }
}
