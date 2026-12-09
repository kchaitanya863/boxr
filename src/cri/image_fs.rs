use super::{FilesystemIdentifier, FilesystemUsage, UInt64Value};
use crate::storage::ImageStore;
#[cfg(target_os = "linux")]
use anyhow::bail;
use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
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
    collect_usage(pending, totals, &mounts)
}

#[cfg(target_os = "linux")]
pub(super) fn path_usage(path: &Path) -> Result<FilesystemUsage> {
    let path = path.canonicalize().context("resolving writable layer")?;
    let mounts = mounts(&path)?;
    let mount = find_mount(&path, &mounts)?;
    collect_usage(
        vec![(path, mount.clone())],
        BTreeMap::from([(mount, (0, 0))]),
        &mounts,
    )?
    .pop()
    .context("missing writable layer filesystem")
}

fn collect_usage(
    roots: Vec<(PathBuf, PathBuf)>,
    mut totals: BTreeMap<PathBuf, (u64, u64)>,
    mounts: &[PathBuf],
) -> Result<Vec<FilesystemUsage>> {
    let mut roots = roots.into_iter();
    let mut directories = Vec::<UsageDirectory>::new();
    let mut seen = HashSet::new();
    loop {
        let (path, root_mount, mut metadata, directory) =
            if let Some(parent) = directories.last_mut() {
                let Some(entry) = parent.entries.next() else {
                    directories.pop();
                    continue;
                };
                let entry = entry?;
                let path = parent.path.join(entry.file_name());
                if find_mount(&path, mounts)? != parent.root_mount {
                    continue;
                }
                let metadata = entry.metadata()?;
                let directory = if metadata.is_dir() {
                    let name = CString::new(entry.file_name().as_bytes())?;
                    let fd = unsafe {
                        libc::openat(
                            parent.file.as_raw_fd(),
                            name.as_ptr(),
                            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                        )
                    };
                    if fd < 0 {
                        return Err(std::io::Error::last_os_error())
                            .context("opening storage directory without following symlinks");
                    }
                    Some(unsafe { fs::File::from_raw_fd(fd) })
                } else {
                    None
                };
                (path, parent.root_mount.clone(), metadata, directory)
            } else {
                let Some((path, root_mount)) = roots.next() else {
                    break;
                };
                let metadata = fs::symlink_metadata(&path)?;
                let directory = if metadata.is_dir() {
                    Some(
                        fs::OpenOptions::new()
                            .read(true)
                            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                            .open(&path)?,
                    )
                } else {
                    None
                };
                (path, root_mount, metadata, directory)
            };
        if let Some(file) = &directory {
            metadata = file.metadata()?;
        }
        let mount = find_mount(&path, &mounts)?;
        if mount != root_mount {
            continue;
        }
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
        if let Some(directory) = directory {
            #[cfg(target_os = "linux")]
            let descriptor_path = format!("/proc/self/fd/{}", directory.as_raw_fd());
            #[cfg(not(target_os = "linux"))]
            let descriptor_path = path.clone();
            // Pin parents and reject symlink replacement while walking writable container data.
            let entries = fs::read_dir(&descriptor_path)
                .with_context(|| format!("listing storage {}", path.display()))?;
            directories.push(UsageDirectory {
                path,
                root_mount,
                file: directory,
                entries,
            });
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

struct UsageDirectory {
    path: PathBuf,
    root_mount: PathBuf,
    file: fs::File,
    entries: fs::ReadDir,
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
