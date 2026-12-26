use anyhow::{Result, anyhow};
use std::fmt;

/// An image reference parsed into its constituent parts according to OCI conventions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageReference {
    pub registry: String,
    pub repository: String,
    pub tag: String,
    pub digest: Option<String>,
}

impl ImageReference {
    /// Default registry for unqualified images.
    pub const DEFAULT_REGISTRY: &'static str = "registry-1.docker.io";
    /// Default tag if none is specified.
    pub const DEFAULT_TAG: &'static str = "latest";

    /// Parse a string reference such as "hello-world", "alpine:3.19", or "ghcr.io/org/repo:tag".
    pub fn parse(input: &str) -> Result<Self> {
        let mut input = input.trim();
        for prefix in ["docker://", "containers-storage:"] {
            if let Some(stripped) = input.strip_prefix(prefix) {
                input = stripped;
                break;
            }
        }
        if input.is_empty() {
            return Err(anyhow!("Empty image reference"));
        }
        // A reference never legitimately ends with a slash; accepting one
        // creates un-addressable image records (issue #402).
        if input.ends_with('/') {
            return Err(anyhow!(
                "Invalid image reference '{}': trailing slash",
                input
            ));
        }

        // Check for digest first: name@sha256:xxx
        let (remainder, digest) = if let Some(idx) = input.find('@') {
            let (name, digest_part) = input.split_at(idx);
            let digest_str = &digest_part[1..];
            if digest_str.is_empty() {
                return Err(anyhow!("Invalid image reference '{}': empty digest", input));
            }
            (name, Some(digest_str.to_string()))
        } else {
            (input, None)
        };

        // Check for tag: name:tag
        // Note: A port in the registry (e.g., localhost:5000/repo:tag) must not be confused with a tag
        let (name_part, tag) = if let Some(colon_idx) = remainder.rfind(':') {
            // If the colon is before the first slash, it's a port, not a tag
            if let Some(slash_idx) = remainder.find('/') {
                if colon_idx < slash_idx {
                    (remainder, Self::DEFAULT_TAG.to_string())
                } else {
                    (
                        &remainder[..colon_idx],
                        remainder[colon_idx + 1..].to_string(),
                    )
                }
            } else {
                (
                    &remainder[..colon_idx],
                    remainder[colon_idx + 1..].to_string(),
                )
            }
        } else {
            (remainder, Self::DEFAULT_TAG.to_string())
        };

        // Reject empty repository names and empty tags (issue #406):
        // ":latest" and "alpine:" must not parse.
        if name_part.is_empty() {
            return Err(anyhow!(
                "Invalid image reference '{}': repository name cannot be empty",
                input
            ));
        }
        if tag.is_empty() {
            return Err(anyhow!("Invalid image reference '{}': empty tag", input));
        }

        // Parse registry and repository
        let (registry, repository) = if let Some(slash_idx) = name_part.find('/') {
            let potential_registry = &name_part[..slash_idx];
            if potential_registry == "docker.io"
                || potential_registry == "index.docker.io"
                || potential_registry == "registry-1.docker.io"
            {
                (
                    Self::DEFAULT_REGISTRY.to_string(),
                    name_part[slash_idx + 1..].to_string(),
                )
            } else if potential_registry.contains('.')
                || potential_registry.contains(':')
                || potential_registry == "localhost"
            {
                (
                    potential_registry.to_string(),
                    name_part[slash_idx + 1..].to_string(),
                )
            } else {
                // Docker Hub official/user repo like "library/hello-world" or "myuser/myimage"
                (Self::DEFAULT_REGISTRY.to_string(), name_part.to_string())
            }
        } else {
            // Official library image on Docker Hub
            (
                Self::DEFAULT_REGISTRY.to_string(),
                format!("library/{}", name_part),
            )
        };

        // If repository still doesn't have a slash and registry is docker.io, prefix with library/
        let repository = if registry == Self::DEFAULT_REGISTRY && !repository.contains('/') {
            format!("library/{}", repository)
        } else {
            repository
        };
        let (registry, repository) =
            Self::apply_registries_conf_rewrite(input, registry, repository);

        // Reject empty path components (issue #406 follow-up):
        // "ghcr.io/:latest", "ghcr.io//repo:latest" and "org//repo:tag"
        // must not parse.
        if repository.split('/').any(|component| component.is_empty()) {
            return Err(anyhow!(
                "Invalid image reference '{}': repository path contains an empty component",
                input
            ));
        }

        // Repository components are lowercase alphanumeric separated by
        // single dots, single or double underscores, or runs of dashes
        // (Docker distribution reference grammar). Uppercase, spaces, and
        // other punctuation must not create un-addressable records
        // (issue #557).
        for component in repository.split('/') {
            if !valid_repository_component(component) {
                return Err(anyhow!(
                    "Invalid image reference '{}': invalid repository name component '{}': repository name must be lowercase",
                    input,
                    component
                ));
            }
        }
        if !valid_image_tag(&tag) {
            return Err(anyhow!(
                "Invalid image reference '{}': invalid tag '{}'",
                input,
                tag
            ));
        }
        if !valid_registry_host(&registry) {
            return Err(anyhow!(
                "Invalid image reference '{}': invalid registry '{}'",
                input,
                registry
            ));
        }

        Ok(Self {
            registry,
            repository,
            tag,
            digest,
        })
    }

    /// Full canonical name (e.g. "registry-1.docker.io/library/hello-world:latest")
    #[allow(dead_code)]
    pub fn canonical(&self) -> String {
        format!("{}/{}:{}", self.registry, self.repository, self.tag)
    }

    /// Short human-readable display name (e.g. "hello-world:latest").
    /// Digest-pinned references keep their digest (issue #405), e.g.
    /// "alpine@sha256:abc..." instead of collapsing to "alpine:latest".
    pub fn display_name(&self) -> String {
        let name = if self.registry == Self::DEFAULT_REGISTRY {
            if let Some(stripped) = self.repository.strip_prefix("library/") {
                stripped.to_string()
            } else {
                self.repository.clone()
            }
        } else {
            format!("{}/{}", self.registry, self.repository)
        };
        match &self.digest {
            Some(d) if self.tag == Self::DEFAULT_TAG => format!("{}@{}", name, d),
            Some(d) => format!("{}:{}@{}", name, self.tag, d),
            None => format!("{}:{}", name, self.tag),
        }
    }

    fn apply_registries_conf_rewrite(
        raw_input: &str,
        registry: String,
        repository: String,
    ) -> (String, String) {
        let Ok(conf_path) = std::env::var("CONTAINERS_REGISTRIES_CONF") else {
            return (registry, repository);
        };
        let Ok(content) = std::fs::read_to_string(&conf_path) else {
            return (registry, repository);
        };
        // Check if docker.io/library -> quay.io/libpod rewrite is configured
        if registry == Self::DEFAULT_REGISTRY {
            let has_quay_libpod = content.contains("quay.io/libpod");
            let is_unqualified = !raw_input.contains('/');
            if has_quay_libpod {
                if let Some(short) = repository.strip_prefix("library/") {
                    if is_unqualified || raw_input.starts_with("docker.io/library/") {
                        return ("quay.io".to_string(), format!("libpod/{}", short));
                    }
                }
            }
        }
        (registry, repository)
    }
}

fn valid_repository_component(component: &str) -> bool {
    // [a-z0-9]+ (([._]|__|[-]*) [a-z0-9]+)*
    let bytes = component.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_lowercase() || bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        // Separator run: one dot, one or two underscores, or dashes.
        let start = i;
        while i < bytes.len() && matches!(bytes[i], b'.' | b'_' | b'-') {
            i += 1;
        }
        let sep = &component[start..i];
        let valid_sep = sep == "."
            || sep == "_"
            || sep == "__"
            || (!sep.is_empty() && sep.bytes().all(|b| b == b'-'));
        if !valid_sep || i >= bytes.len() {
            return false;
        }
        if !(bytes[i].is_ascii_lowercase() || bytes[i].is_ascii_digit()) {
            return false;
        }
    }
    true
}

fn valid_image_tag(tag: &str) -> bool {
    // [\w][\w.-]{0,127}
    !tag.is_empty()
        && tag.len() <= 128
        && tag
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && tag
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn valid_registry_host(registry: &str) -> bool {
    if registry.is_empty() {
        return false;
    }
    let host = match registry.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty() => h,
        _ => registry,
    };
    !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '-'))
        && host
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
}

impl fmt::Display for ImageReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.display_name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_simple() {
        let r = ImageReference::parse("hello-world").unwrap();
        assert_eq!(r.registry, ImageReference::DEFAULT_REGISTRY);
        assert_eq!(r.repository, "library/hello-world");
        assert_eq!(r.tag, "latest");
    }

    #[test]
    fn test_parse_with_tag() {
        let r = ImageReference::parse("alpine:3.19").unwrap();
        assert_eq!(r.registry, ImageReference::DEFAULT_REGISTRY);
        assert_eq!(r.repository, "library/alpine");
        assert_eq!(r.tag, "3.19");
    }

    #[test]
    fn test_parse_custom_registry() {
        let r = ImageReference::parse("ghcr.io/org/repo:v1.0").unwrap();
        assert_eq!(r.registry, "ghcr.io");
        assert_eq!(r.repository, "org/repo");
        assert_eq!(r.tag, "v1.0");
    }

    #[test]
    fn test_parse_digest() {
        let r = ImageReference::parse("alpine@sha256:abcdef").unwrap();
        assert_eq!(r.digest.as_deref(), Some("sha256:abcdef"));
    }

    #[test]
    fn test_parse_docker_io_normalization() {
        let r1 = ImageReference::parse("docker.io/library/alpine:latest").unwrap();
        assert_eq!(r1.registry, ImageReference::DEFAULT_REGISTRY);
        assert_eq!(r1.repository, "library/alpine");

        let r2 = ImageReference::parse("docker.io/alpine:latest").unwrap();
        assert_eq!(r2.registry, ImageReference::DEFAULT_REGISTRY);
        assert_eq!(r2.repository, "library/alpine");

        let r3 = ImageReference::parse("index.docker.io/user/app:v1").unwrap();
        assert_eq!(r3.registry, ImageReference::DEFAULT_REGISTRY);
        assert_eq!(r3.repository, "user/app");
    }

    // Issue #402: trailing-slash references must be rejected, not stored.
    #[test]
    fn test_issue_402_rejects_trailing_slash() {
        assert!(ImageReference::parse("alpine:latest/").is_err());
        assert!(ImageReference::parse("alpine/").is_err());
        assert!(ImageReference::parse("ghcr.io/org/repo:1.0/").is_err());
        assert!(ImageReference::parse("localhost:5000/my-image:v1/").is_err());
        // Sanity: the same references without the slash still parse.
        assert!(ImageReference::parse("alpine:latest").is_ok());
        assert!(ImageReference::parse("alpine").is_ok());
    }

    // Issue #406: empty repository names and empty tags must be rejected.
    #[test]
    fn test_issue_406_rejects_empty_name_and_tag() {
        assert!(ImageReference::parse(":latest").is_err());
        assert!(ImageReference::parse("alpine:").is_err());
        assert!(ImageReference::parse("@sha256:abcdef").is_err());
        assert!(ImageReference::parse("alpine@").is_err());
        assert!(ImageReference::parse("").is_err());
        assert!(ImageReference::parse("   ").is_err());
        // Sanity: valid references still parse.
        assert!(ImageReference::parse("alpine:latest").is_ok());
        assert!(ImageReference::parse("alpine@sha256:abcdef").is_ok());
    }

    // Issue #406 follow-up: empty path components must be rejected.
    #[test]
    fn test_issue_406_rejects_empty_path_components() {
        assert!(ImageReference::parse("ghcr.io/:latest").is_err());
        assert!(ImageReference::parse("ghcr.io//repo:latest").is_err());
        assert!(ImageReference::parse("ghcr.io/org//repo:latest").is_err());
        assert!(ImageReference::parse("docker.io//alpine:latest").is_err());
        assert!(ImageReference::parse("localhost:5000/:latest").is_err());
        assert!(ImageReference::parse("myuser//myimage:latest").is_err());
        // Sanity: valid references still parse.
        assert!(ImageReference::parse("ghcr.io/org/repo:latest").is_ok());
        assert!(ImageReference::parse("localhost:5000/my-image:v1").is_ok());
        assert!(ImageReference::parse("myuser/myimage:latest").is_ok());
    }

    // Issue #557: invalid repository names and tags must be rejected.
    #[test]
    fn test_issue_557_rejects_invalid_names_and_tags() {
        assert!(ImageReference::parse("INVALID TAG!!").is_err());
        assert!(ImageReference::parse("UPPER/Case:Tag").is_err());
        assert!(ImageReference::parse("myuser/MyImage:latest").is_err());
        assert!(ImageReference::parse("alpine:bad tag!").is_err());
        assert!(ImageReference::parse("-alpine:latest").is_err());
        assert!(ImageReference::parse("alpine-:latest").is_err());
        // Sanity: valid spellings still parse, including uppercase tags.
        assert!(ImageReference::parse("alpine:Tag_1.2-3").is_ok());
        assert!(ImageReference::parse("myuser/my__image--x.y:latest").is_ok());
        assert!(ImageReference::parse("localhost:5000/my-image:v1").is_ok());
        assert!(ImageReference::parse("ghcr.io/org/repo:1.0").is_ok());
    }

    // Issue #405: digest-pinned pulls must keep the digest in display output.
    #[test]
    fn test_issue_405_display_name_preserves_digest() {
        let r = ImageReference::parse("alpine@sha256:abcdef123456").unwrap();
        assert_eq!(r.display_name(), "alpine@sha256:abcdef123456");

        let r = ImageReference::parse("alpine:3.19@sha256:abcdef123456").unwrap();
        assert_eq!(r.display_name(), "alpine:3.19@sha256:abcdef123456");

        let r = ImageReference::parse("ghcr.io/org/repo@sha256:abcdef123456").unwrap();
        assert_eq!(r.display_name(), "ghcr.io/org/repo@sha256:abcdef123456");

        // Non-digest references are unchanged.
        let r = ImageReference::parse("alpine").unwrap();
        assert_eq!(r.display_name(), "alpine:latest");
        let r = ImageReference::parse("ghcr.io/org/repo:1.0").unwrap();
        assert_eq!(r.display_name(), "ghcr.io/org/repo:1.0");
    }
}
