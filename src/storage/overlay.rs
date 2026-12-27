#![allow(dead_code, unused_imports)]

use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct OverlayBundle {
    pub lower_dir: PathBuf,
    pub upper_dir: PathBuf,
    pub work_dir: PathBuf,
    pub merged_dir: PathBuf,
    pub is_mounted: bool,
}

pub struct OverlayDriver;

impl OverlayDriver {
    /// Initialize a Copy-On-Write layer for a container using base image rootfs.
    pub fn create_cow_layer(bundle_dir: &Path, base_rootfs: &Path) -> Result<OverlayBundle> {
        #[cfg(unix)]
        let _image_lease = super::managed_rootfs::read(base_rootfs)?;
        let upper_dir = bundle_dir.join("upper");
        let work_dir = bundle_dir.join("work");
        let merged_dir = bundle_dir.join("rootfs");

        fs::create_dir_all(&upper_dir)?;
        fs::create_dir_all(&work_dir)?;
        fs::create_dir_all(&merged_dir)?;

        if let Some(img_dir) = base_rootfs.parent() {
            let src_chown = img_dir.join("chown_meta.json");
            if src_chown.exists() {
                let _ = fs::copy(&src_chown, bundle_dir.join("chown_meta.json"));
            }
        }

        // Try mounting native OverlayFS if on Linux
        #[cfg(target_os = "linux")]
        {
            // Managed CRI images can be reclaimed after the bundle gets its own snapshot.
            if _image_lease.is_none()
                && let Ok(()) = Self::mount_overlay(base_rootfs, &upper_dir, &work_dir, &merged_dir)
            {
                return Ok(OverlayBundle {
                    lower_dir: base_rootfs.to_path_buf(),
                    upper_dir,
                    work_dir,
                    merged_dir,
                    is_mounted: true,
                });
            }
        }

        // Try native APFS Copy-On-Write clonefile on macOS
        #[cfg(target_os = "macos")]
        {
            if Self::clonefile_cow(base_rootfs, &merged_dir).is_ok() {
                return Ok(OverlayBundle {
                    lower_dir: base_rootfs.to_path_buf(),
                    upper_dir,
                    work_dir,
                    merged_dir,
                    is_mounted: false,
                });
            }
        }

        // Fallback: safe CoW copy tree isolating container writes from base image layers
        Self::create_hardlink_tree(base_rootfs, &merged_dir)?;
        Ok(OverlayBundle {
            lower_dir: base_rootfs.to_path_buf(),
            upper_dir,
            work_dir,
            merged_dir,
            is_mounted: false,
        })
    }

    #[cfg(target_os = "macos")]
    fn clonefile_cow(src: &Path, dst: &Path) -> Result<()> {
        use std::ffi::CString;
        unsafe extern "C" {
            fn clonefile(
                src: *const libc::c_char,
                dst: *const libc::c_char,
                flags: u32,
            ) -> libc::c_int;
        }

        if dst.exists() {
            let _ = fs::remove_dir_all(dst);
        }

        let src_c = CString::new(src.to_str().ok_or_else(|| anyhow::anyhow!("Invalid src"))?)?;
        let dst_c = CString::new(dst.to_str().ok_or_else(|| anyhow::anyhow!("Invalid dst"))?)?;

        let res = unsafe { clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) };
        if res == 0 {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "clonefile failed with error: {}",
                std::io::Error::last_os_error()
            ))
        }
    }

    #[cfg(target_os = "linux")]
    fn mount_overlay(lower: &Path, upper: &Path, work: &Path, merged: &Path) -> Result<()> {
        use nix::mount::{MsFlags, mount};
        use std::ffi::CString;

        let opts = format!(
            "lowerdir={},upperdir={},workdir={}",
            lower.display(),
            upper.display(),
            work.display()
        );
        let opts_c = CString::new(opts)?;

        mount(
            Some("overlay"),
            merged,
            Some("overlay"),
            MsFlags::empty(),
            Some(opts_c.as_c_str()),
        )
        .context("Failed to mount overlayfs")?;

        Ok(())
    }

    /// CoW fallback: copies files and reproduces directory structure, ensuring container
    /// writes never modify the base image layer inodes.
    pub fn create_hardlink_tree(src: &Path, dst: &Path) -> Result<()> {
        if src == dst {
            return Ok(());
        }
        if let (Ok(cs), Ok(cd)) = (src.canonicalize(), dst.canonicalize()) {
            if cs == cd {
                return Ok(());
            }
        }
        let mut seen_inodes = std::collections::HashMap::new();
        Self::create_hardlink_tree_inner(src, dst, &mut seen_inodes)
    }

    fn create_hardlink_tree_inner(
        src: &Path,
        dst: &Path,
        seen_inodes: &mut std::collections::HashMap<(u64, u64), PathBuf>,
    ) -> Result<()> {
        fs::create_dir_all(dst)?;
        let entries = fs::read_dir(src)?;
        for entry in entries {
            let entry = entry?;
            let ty = entry.file_type()?;
            let from = entry.path();
            let to = dst.join(entry.file_name());

            if ty.is_dir() {
                Self::create_hardlink_tree_inner(&from, &to, seen_inodes)?;
                #[cfg(unix)]
                {
                    if let Ok(m) = fs::symlink_metadata(&from) {
                        use std::os::unix::fs::MetadataExt;
                        use std::os::unix::fs::PermissionsExt;
                        let mode = (m.permissions().mode() & 0o7777) | 0o700;
                        let _ = fs::set_permissions(&to, fs::Permissions::from_mode(mode));
                        if let Ok(c_to) = std::ffi::CString::new(to.to_string_lossy().as_bytes()) {
                            let times = [
                                libc::timespec {
                                    tv_sec: m.atime(),
                                    tv_nsec: m.atime_nsec(),
                                },
                                libc::timespec {
                                    tv_sec: m.mtime(),
                                    tv_nsec: m.mtime_nsec(),
                                },
                            ];
                            unsafe {
                                let _ = libc::utimensat(
                                    libc::AT_FDCWD,
                                    c_to.as_ptr(),
                                    times.as_ptr(),
                                    0,
                                );
                            }
                        }
                    }
                }
            } else if ty.is_symlink() {
                #[cfg(unix)]
                {
                    if let Ok(target) = fs::read_link(&from) {
                        let _ = std::os::unix::fs::symlink(target, &to);
                    }
                }
                #[cfg(windows)]
                {
                    if let Ok(target) = fs::read_link(&from) {
                        let target_is_dir = if target.is_absolute() {
                            target.is_dir()
                        } else {
                            from.parent()
                                .map(|p| p.join(&target).is_dir())
                                .unwrap_or(false)
                        };
                        let linked = if target_is_dir {
                            std::os::windows::fs::symlink_dir(&target, &to).is_ok()
                        } else {
                            std::os::windows::fs::symlink_file(&target, &to).is_ok()
                        };
                        if !linked {
                            let resolved = if target.is_absolute() {
                                let clean = target.to_string_lossy();
                                let trimmed =
                                    clean.trim_start_matches('/').trim_start_matches('\\');
                                dst.join(trimmed)
                            } else {
                                from.parent()
                                    .map(|p| p.join(&target))
                                    .unwrap_or_else(|| target.clone())
                            };
                            if resolved.is_file() {
                                let _ = fs::copy(&resolved, &to);
                            }
                        }
                    }
                }
            } else if !ty.is_file() {
                // Sockets, fifos, and device nodes cannot be copied as
                // regular files. A running container rootfs contains
                // internal sockets (for example the exec socket); skip
                // special files like Docker and Podman do on commit.
                continue;
            } else {
                let meta = fs::metadata(&from)?;
                match fs::remove_file(&to) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error).context("replacing rootfs file"),
                }
                #[cfg(unix)]
                let mut linked = false;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let key = (meta.dev(), meta.ino());
                    if meta.nlink() > 1 {
                        if let Some(first_to) = seen_inodes.get(&key) {
                            fs::hard_link(first_to, &to)
                                .context("preserving container-local hardlink")?;
                        } else {
                            Self::copy_rootfs_file(&from, &to, &meta)?;
                            Self::preserve_file_timestamps(&from, &to, &meta);
                            seen_inodes.insert(key, to.clone());
                        }
                        linked = true;
                    }
                }
                #[cfg(unix)]
                if !linked {
                    Self::copy_rootfs_file(&from, &to, &meta)?;
                    Self::preserve_file_timestamps(&from, &to, &meta);
                }
                #[cfg(not(unix))]
                {
                    Self::copy_rootfs_file(&from, &to, &meta)?;
                    Self::preserve_file_timestamps(&from, &to, &meta);
                }
            }
        }
        #[cfg(unix)]
        if let Ok(meta) = fs::metadata(src) {
            use std::os::unix::fs::PermissionsExt;
            let mut mode = meta.permissions().mode();
            mode |= 0o700;
            let _ = fs::set_permissions(dst, fs::Permissions::from_mode(mode));
        }
        Ok(())
    }

    /// Copy a regular rootfs file into a private inode. Image files such as
    /// `etc/shadow` can have mode 0000, which the rootless owner cannot read,
    /// so owner read is added to the source only for the duration of the copy
    /// and the exact original mode is restored afterwards.
    #[cfg(unix)]
    fn copy_rootfs_file(from: &Path, to: &Path, meta: &fs::Metadata) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let original_mode = meta.permissions().mode() & 0o7777;
        let widened = original_mode & 0o400 == 0;
        if widened {
            // Best effort: if it fails, the copy below reports the real error.
            let _ = fs::set_permissions(from, fs::Permissions::from_mode(original_mode | 0o400));
        }
        let copied = fs::copy(from, to);
        let restored = if widened {
            fs::set_permissions(from, fs::Permissions::from_mode(original_mode))
        } else {
            Ok(())
        };
        copied.with_context(|| {
            format!("copying rootfs file {} to {}", from.display(), to.display())
        })?;
        restored.with_context(|| format!("restoring mode of rootfs file {}", from.display()))?;
        if widened {
            fs::set_permissions(to, fs::Permissions::from_mode(original_mode))
                .with_context(|| format!("setting mode of rootfs file {}", to.display()))?;
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn copy_rootfs_file(from: &Path, to: &Path, _meta: &fs::Metadata) -> Result<()> {
        fs::copy(from, to).with_context(|| {
            format!("copying rootfs file {} to {}", from.display(), to.display())
        })?;
        Ok(())
    }

    /// Tear down and cleanup OverlayFS/CoW bundle
    #[cfg(unix)]
    fn preserve_file_timestamps(_from: &Path, to: &Path, meta: &fs::Metadata) {
        use std::ffi::CString;
        use std::os::unix::fs::MetadataExt;
        let times = [
            libc::timespec {
                tv_sec: meta.atime(),
                tv_nsec: meta.atime_nsec(),
            },
            libc::timespec {
                tv_sec: meta.mtime(),
                tv_nsec: meta.mtime_nsec(),
            },
        ];
        if let Ok(path) = CString::new(to.as_os_str().as_encoded_bytes()) {
            unsafe {
                libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0);
            }
        }
    }

    #[cfg(not(unix))]
    fn preserve_file_timestamps(_from: &Path, _to: &Path, _meta: &fs::Metadata) {}

    pub fn cleanup(bundle: &OverlayBundle) -> Result<()> {
        #[cfg(target_os = "linux")]
        if bundle.is_mounted {
            use nix::mount::{MntFlags, umount2};
            let _ = umount2(&bundle.merged_dir, MntFlags::MNT_DETACH);
        }

        if bundle.upper_dir.exists() {
            let _ = fs::remove_dir_all(&bundle.upper_dir);
        }
        if bundle.work_dir.exists() {
            let _ = fs::remove_dir_all(&bundle.work_dir);
        }
        if bundle.merged_dir.exists() {
            let _ = fs::remove_dir_all(&bundle.merged_dir);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn repeated_rootfs_copy_never_shares_writable_image_inodes() -> Result<()> {
        let temp = tempdir()?;
        let source = temp.path().join("image");
        let destination = temp.path().join("container");
        fs::create_dir_all(source.join("usr/bin"))?;
        let payload = vec![b'x'; 300_000];
        for path in ["pause", "usr/bin/tool"] {
            fs::write(source.join(path), &payload)?;
        }
        OverlayDriver::create_hardlink_tree(&source, &destination)?;
        OverlayDriver::create_hardlink_tree(&source, &destination)?;
        for path in ["pause", "usr/bin/tool"] {
            assert_eq!(fs::read(destination.join(path))?, payload);
            fs::write(destination.join(path), b"container changes")?;
            assert_eq!(fs::read(source.join(path))?, payload);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rootfs_hardlinks_are_preserved_only_inside_the_container() -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let temp = tempdir()?;
        let source = temp.path().join("image");
        let destination = temp.path().join("container");
        fs::create_dir(&source)?;
        fs::write(source.join("one"), b"image content")?;
        fs::hard_link(source.join("one"), source.join("two"))?;
        OverlayDriver::create_hardlink_tree(&source, &destination)?;
        assert_eq!(
            fs::metadata(destination.join("one"))?.ino(),
            fs::metadata(destination.join("two"))?.ino()
        );
        assert_ne!(
            fs::metadata(source.join("one"))?.ino(),
            fs::metadata(destination.join("one"))?.ino()
        );
        fs::write(destination.join("two"), b"container changes")?;
        assert_eq!(fs::read(source.join("one"))?, b"image content");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rootfs_copy_handles_mode_zero_files() -> Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let temp = tempdir()?;
        let source = temp.path().join("image");
        let destination = temp.path().join("container");
        fs::create_dir_all(source.join("etc"))?;
        let shadow = source.join("etc/shadow");
        fs::write(&shadow, b"root:*:::\n")?;
        fs::set_permissions(&shadow, fs::Permissions::from_mode(0o000))?;

        let result = OverlayDriver::create_hardlink_tree(&source, &destination);
        let dest_shadow = destination.join("etc/shadow");
        let src_mode = fs::metadata(&shadow)?.permissions().mode() & 0o7777;
        let dest_meta = fs::metadata(&dest_shadow);
        // Make both readable so assertions and tempdir cleanup work.
        fs::set_permissions(&shadow, fs::Permissions::from_mode(0o600))?;
        result?;
        let dest_meta = dest_meta?;
        assert_eq!(src_mode, 0o000, "source mode must be restored");
        assert_eq!(dest_meta.permissions().mode() & 0o7777, 0o000);
        assert_ne!(dest_meta.ino(), fs::metadata(&shadow)?.ino());

        fs::set_permissions(&dest_shadow, fs::Permissions::from_mode(0o600))?;
        assert_eq!(fs::read(&dest_shadow)?, b"root:*:::\n");
        fs::write(&dest_shadow, b"changed")?;
        assert_eq!(fs::read(&shadow)?, b"root:*:::\n");
        Ok(())
    }

    #[test]
    fn test_hardlink_cow_tree() -> Result<()> {
        let temp = tempdir().unwrap();
        let src = temp.path().join("base");
        let bundle = temp.path().join("bundle");

        fs::create_dir_all(src.join("sub"))?;
        fs::write(src.join("file1.txt"), b"original content")?;
        fs::write(src.join("sub").join("file2.txt"), b"sub content")?;

        let overlay = OverlayDriver::create_cow_layer(&bundle, &src).unwrap();
        assert!(overlay.merged_dir.exists());

        let file1 = overlay.merged_dir.join("file1.txt");
        assert!(file1.exists());
        assert_eq!(fs::read_to_string(&file1).unwrap(), "original content");

        // Mutating container file in merged dir does not affect base
        fs::write(&file1, b"modified content")?;
        assert_eq!(fs::read_to_string(&file1).unwrap(), "modified content");
        assert_eq!(
            fs::read_to_string(src.join("file1.txt")).unwrap(),
            "original content",
            "Base image layer must not be modified when container writes to file"
        );

        OverlayDriver::cleanup(&overlay).unwrap();
        assert!(!overlay.merged_dir.exists());

        Ok(())
    }
}
