use super::{FilesystemIdentifier, FilesystemUsage, UInt64Value};
use crate::storage::ImageStore;
#[cfg(target_os = "linux")]
use anyhow::bail;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub(super) fn usage(store: &ImageStore) -> Result<Vec<FilesystemUsage>> {
    let records = store.list_primary_checked()?;
    fs::create_dir_all(store.home())?;
    let home = store.home().canonicalize()?;
    let mounts = mounts(&home)?;
    let mut totals = BTreeMap::<PathBuf, (u64, u64)>::new();
    totals.insert(find_mount(&home, &mounts)?, (0, 0));
    let mut pending = Vec::new();
    for path in [home.join("images"), home.join("layers")] {
        if path.exists() {
            let mount = find_mount(&path, &mounts)?;
            pending.push((path, mount));
        }
    }
    for record in records {
        let path = PathBuf::from(&record.rootfs_path)
            .canonicalize()
            .with_context(|| format!("reading image rootfs {}", record.rootfs_path))?;
        let mount = find_mount(&path, &mounts)?;
        pending.push((path, mount));
    }

    let mut seen = HashSet::new();
    while let Some((path, root_mount)) = pending.pop() {
        let mount = find_mount(&path, &mounts)?;
        if mount != root_mount {
            continue;
        }
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("reading image storage {}", path.display()))?;
        if !seen.insert((metadata.dev(), metadata.ino())) {
            continue;
        }
        let total = totals.entry(mount).or_default();
        total.0 = total
            .0
            .checked_add(
                metadata
                    .blocks()
                    .checked_mul(512)
                    .context("image size overflow")?,
            )
            .context("image size overflow")?;
        total.1 = total
            .1
            .checked_add(1)
            .context("image inode count overflow")?;
        if metadata.is_dir() {
            for entry in fs::read_dir(&path)
                .with_context(|| format!("listing image storage {}", path.display()))?
            {
                pending.push((entry?.path(), root_mount.clone()));
            }
        }
    }
    let timestamp = chrono::Utc::now()
        .timestamp_nanos_opt()
        .filter(|value| *value > 0)
        .context("invalid image filesystem timestamp")?;
    totals
        .into_iter()
        .map(|(mountpoint, (bytes, inodes))| {
            Ok(FilesystemUsage {
                timestamp,
                fs_id: Some(FilesystemIdentifier {
                    mountpoint: mountpoint
                        .to_str()
                        .context("image filesystem mountpoint is not UTF-8")?
                        .to_owned(),
                }),
                used_bytes: Some(UInt64Value { value: bytes }),
                inodes_used: Some(UInt64Value { value: inodes }),
            })
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn mounts(_: &Path) -> Result<Vec<PathBuf>> {
    let data = fs::read("/proc/self/mountinfo").context("reading mount information")?;
    parse_mounts(&data)
}

#[cfg(target_os = "linux")]
pub(super) fn parse_mounts(data: &[u8]) -> Result<Vec<PathBuf>> {
    use std::os::unix::ffi::OsStringExt;
    let mut result = Vec::new();
    for line in data.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let encoded = line
            .split(|byte| *byte == b' ')
            .nth(4)
            .context("invalid mount information")?;
        let mut decoded = Vec::with_capacity(encoded.len());
        let mut pos = 0;
        while pos < encoded.len() {
            if encoded[pos] == b'\\' {
                if pos + 3 >= encoded.len()
                    || !(b'0'..=b'7').contains(&encoded[pos + 1])
                    || !(b'0'..=b'7').contains(&encoded[pos + 2])
                    || !(b'0'..=b'7').contains(&encoded[pos + 3])
                {
                    bail!("invalid escaped mountpoint");
                }
                let value = (encoded[pos + 1] - b'0') as u16 * 64
                    + (encoded[pos + 2] - b'0') as u16 * 8
                    + (encoded[pos + 3] - b'0') as u16;
                decoded.push(u8::try_from(value).context("invalid escaped mountpoint")?);
                pos += 4;
            } else {
                decoded.push(encoded[pos]);
                pos += 1;
            }
        }
        result.push(PathBuf::from(std::ffi::OsString::from_vec(decoded)));
    }
    Ok(result)
}

#[cfg(not(target_os = "linux"))]
fn mounts(home: &Path) -> Result<Vec<PathBuf>> {
    let mut path = home.to_path_buf();
    loop {
        let Some(parent) = path.parent() else { break };
        if fs::metadata(parent)?.dev() != fs::metadata(&path)?.dev() {
            break;
        }
        path = parent.to_path_buf();
    }
    Ok(vec![path])
}

fn find_mount(path: &Path, mounts: &[PathBuf]) -> Result<PathBuf> {
    mounts
        .iter()
        .filter(|mount| path.starts_with(mount))
        .max_by_key(|mount| mount.as_os_str().len())
        .cloned()
        .with_context(|| format!("no filesystem mountpoint for {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_image_inodes_once_without_following_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let images = dir.path().join("images");
        fs::create_dir(&images).unwrap();
        fs::write(images.join("file"), b"image data").unwrap();
        fs::hard_link(images.join("file"), images.join("second-name")).unwrap();
        let external = tempfile::tempdir().unwrap();
        fs::write(external.path().join("not-image-data"), b"outside").unwrap();
        std::os::unix::fs::symlink(external.path(), images.join("link")).unwrap();
        let result = usage(&ImageStore::with_home(dir.path().to_path_buf())).unwrap();
        assert_eq!(
            result
                .iter()
                .map(|fs| fs.inodes_used.as_ref().unwrap().value)
                .sum::<u64>(),
            3
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn identifies_nested_mounts_and_decodes_escaped_names() {
        let mounts = parse_mounts(
            b"1 0 0:1 / / rw - ext4 /dev/x rw\n2 1 0:2 / /data\\040space rw - ext4 /dev/y rw\n",
        )
        .unwrap();
        assert_eq!(
            find_mount(Path::new("/data space/image"), &mounts).unwrap(),
            Path::new("/data space")
        );
        assert_eq!(
            find_mount(Path::new("/database"), &mounts).unwrap(),
            Path::new("/")
        );
        assert!(parse_mounts(b"1 0 0:1 / /bad\\999 rw - ext4 /dev/x rw\n").is_err());
    }
}
