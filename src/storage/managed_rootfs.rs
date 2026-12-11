use anyhow::{Context, Result, ensure};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub(crate) const PREFIX: &str = ".cri-managed-";
const LEASE: &str = ".cri-image-lease";
const READY: &str = ".cri-image-ready";

fn is_generation_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(PREFIX))
}

fn generation(rootfs: &Path) -> Option<&Path> {
    let dir = rootfs.parent()?;
    (rootfs.file_name()? == "rootfs"
        && is_generation_name(dir)
        && dir.parent()?.file_name()? == "images")
        .then_some(dir)
}

fn lock(file: &File, operation: libc::c_int) -> io::Result<()> {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn open(dir: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(LEASE))
}

pub(crate) fn stage(dir: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(dir.join(LEASE))?;
    lock(&file, libc::LOCK_EX)?;
    File::create(dir.join(READY))?;
    Ok(file)
}

pub(super) fn check_publish(rootfs: &Path, home: &Path) -> Result<()> {
    let Some(dir) = generation(rootfs) else {
        return Ok(());
    };
    if dir
        .parent()
        .context("missing image directory")?
        .canonicalize()?
        != home.join("images").canonicalize()?
    {
        keep_external(rootfs)?;
    }
    ensure!(
        rootfs.is_dir() && dir.join(READY).is_file(),
        "cannot publish a removed image rootfs"
    );
    Ok(())
}

pub(super) fn is_managed(rootfs: &Path) -> bool {
    generation(rootfs).is_some()
}

/// Keep the rootfs available for a reader that started before image removal.
pub(crate) fn read(rootfs: &Path) -> Result<Option<File>> {
    let Some(dir) = generation(rootfs) else {
        return Ok(None);
    };
    let file = open(dir).with_context(|| format!("opening image lease at {}", dir.display()))?;
    lock(&file, libc::LOCK_SH)?;
    let held = file.metadata()?;
    let current = fs::symlink_metadata(dir.join(LEASE))?;
    ensure!(
        held.dev() == current.dev() && held.ino() == current.ino() && rootfs.is_dir(),
        "image was removed before its rootfs could be opened"
    );
    Ok(Some(file))
}

/// A view outside the primary index cannot be enumerated during collection.
/// Record that conservatively before exposing a persistent path to it.
pub(crate) fn keep_external(rootfs: &Path) -> Result<()> {
    let Some(dir) = generation(rootfs) else {
        return Ok(());
    };
    let _lease = read(rootfs)?;
    match fs::hard_link(dir.join(LEASE), dir.join("external-lease")) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error).context("preserving image used outside its owning index"),
    }
}

/// The caller must hold the owning image index lock. Only process generations
/// created with lease tracking; older rootfs directories may have untracked users.
pub(super) fn collect<'a>(home: &Path, rootfs: impl Iterator<Item = &'a Path>) -> Result<()> {
    let images = home.join("images");
    let entries = match fs::read_dir(&images) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("listing managed images"),
    };
    ensure!(
        fs::symlink_metadata(&images)?.is_dir(),
        "managed image directory must not be a symlink"
    );
    let referenced = rootfs
        .map(|path| match path.canonicalize() {
            Ok(path) => Ok(Some(path)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        })
        .collect::<io::Result<Vec<_>>>()?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if !is_generation_name(&path)
            || !entry.file_type()?.is_dir()
            || !path.join(READY).try_exists()?
        {
            continue;
        }
        let dir = match path.canonicalize() {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("resolving retired image directory"),
        };
        if referenced
            .iter()
            .flatten()
            .any(|rootfs| rootfs.starts_with(&dir))
        {
            continue;
        }
        let file = match open(&dir) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("opening retired image lease"),
        };
        match lock(&file, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error).context("checking retired image lease"),
        }
        let lease = file.metadata()?;
        ensure!(
            lease.is_file(),
            "managed image lease must be a regular file"
        );
        if lease.nlink() == 1 {
            super::container_store::make_tree_writable(&dir);
            // Delete the payload before its lease so a partial failure can be retried.
            match fs::remove_dir_all(dir.join("rootfs")) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("reclaiming image rootfs {}", dir.display()));
                }
            }
            match fs::remove_dir_all(&dir) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("reclaiming unused image {}", dir.display()));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_waits_for_publication_and_readers() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("images").join(format!("{PREFIX}test"));
        let rootfs = dir.join("rootfs");
        fs::create_dir_all(&rootfs).unwrap();
        let writer = stage(&dir).unwrap();
        fs::write(rootfs.join("data"), b"image").unwrap();

        collect(home.path(), std::iter::empty()).unwrap();
        assert!(dir.is_dir());
        drop(writer);

        collect(home.path(), std::iter::once(rootfs.as_path())).unwrap();
        assert!(dir.is_dir());
        let reader = read(&rootfs).unwrap().unwrap();
        collect(home.path(), std::iter::empty()).unwrap();
        assert_eq!(fs::read(rootfs.join("data")).unwrap(), b"image");
        drop(reader);
        collect(home.path(), std::iter::empty()).unwrap();
        assert!(!dir.exists());
        assert!(read(&rootfs).is_err());
    }
}
