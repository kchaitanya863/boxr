use anyhow::{Context, Result, bail};
use nix::sched::{CloneFlags, unshare};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

pub(crate) fn remove_bundle(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        bail!("CRI bundle is not a directory");
    }
    let (mut parent, child_channel) = UnixStream::pair()?;
    parent.set_read_timeout(Some(Duration::from_secs(10)))?;
    parent.set_write_timeout(Some(Duration::from_secs(10)))?;
    let reserved = unsafe { libc::fcntl(child_channel.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
    if reserved < 0 {
        return Err(std::io::Error::last_os_error()).context("reserving cleanup descriptor");
    }
    let reserved = unsafe { File::from_raw_fd(reserved) };
    drop(child_channel);
    let descriptor = reserved.as_raw_fd();
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("__internal-cri-cleanup")
        .arg(path)
        .arg(metadata.dev().to_string())
        .arg(metadata.ino().to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(descriptor, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().context("starting CRI cleanup helper")?;
    drop((command, reserved));
    let setup = (|| -> Result<()> {
        let mut ready = [0];
        parent
            .read_exact(&mut ready)
            .context("waiting for cleanup user namespace")?;
        if ready != [1] {
            bail!("invalid cleanup helper handshake");
        }
        crate::security::RootlessUserConfig::setup_child_mappings(child.id() as i32)
            .context("mapping cleanup user namespace")?;
        parent.write_all(&[1]).context("releasing cleanup helper")?;
        Ok(())
    })();
    drop(parent);
    if let Err(error) = setup {
        if child.try_wait()?.is_none() {
            child.kill().context("stopping failed cleanup helper")?;
        }
        let output = child.wait_with_output().context("reaping cleanup helper")?;
        return Err(error.context(format!(
            "cleanup helper diagnostics: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    let output = child
        .wait_with_output()
        .context("waiting for cleanup helper")?;
    if !output.status.success() {
        bail!(
            "cleanup helper failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

pub(super) fn run(args: &[String]) -> Result<i32> {
    if args.len() != 3 || unsafe { libc::fcntl(3, libc::F_GETFD) } < 0 {
        bail!("cleanup requires a bundle identity and synchronization channel");
    }
    let path = Path::new(&args[0]);
    if !path.is_absolute() {
        bail!("cleanup bundle path must be absolute");
    }
    let device: u64 = args[1].parse()?;
    let inode: u64 = args[2].parse()?;
    let mut channel = unsafe { UnixStream::from_raw_fd(3) };
    channel.set_read_timeout(Some(Duration::from_secs(10)))?;
    unshare(CloneFlags::CLONE_NEWUSER).context("creating cleanup user namespace")?;
    channel.write_all(&[1])?;
    let mut mapped = [0];
    channel.read_exact(&mut mapped)?;
    if mapped != [1] {
        bail!("invalid cleanup mapping handshake");
    }
    nix::unistd::setresgid(
        nix::unistd::Gid::from_raw(0),
        nix::unistd::Gid::from_raw(0),
        nix::unistd::Gid::from_raw(0),
    )?;
    nix::unistd::setresuid(
        nix::unistd::Uid::from_raw(0),
        nix::unistd::Uid::from_raw(0),
        nix::unistd::Uid::from_raw(0),
    )?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.dev() != device || metadata.ino() != inode {
        bail!("CRI bundle changed before cleanup");
    }
    fs::remove_dir_all(path).context("removing mapped CRI bundle")?;
    Ok(0)
}
