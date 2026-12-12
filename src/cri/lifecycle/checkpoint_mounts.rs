use super::checkpoint_io::Operation;
use super::*;
use crate::runtime::linux::cri_checkpoint::ExternalMount;
use std::collections::BTreeSet;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::process::Command;

pub(super) fn capture(
    pid: i32,
    directory: &Path,
    command: &mut Command,
    operation: &Operation,
) -> Result<Vec<ExternalMount>, Status> {
    let data = fs::read_to_string(format!("/proc/{pid}/mountinfo"))
        .map_err(|error| internal(error.into()))?;
    let mut mounts = Vec::new();
    let mut rooted = BTreeSet::new();
    for line in data.lines() {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        if fields.len() < 7 || fields[3].contains('\\') || fields[4].contains('\\') {
            return Err(Status::unimplemented(
                "checkpoint mount path encoding is unsupported",
            ));
        }
        if fields[3] == "/" {
            rooted.insert(fields[2].to_owned());
        }
        let separator = fields
            .iter()
            .position(|field| *field == "-")
            .ok_or_else(|| Status::internal("invalid checkpoint mount information"))?;
        let filesystem = fields
            .get(separator + 1)
            .ok_or_else(|| Status::internal("missing checkpoint filesystem type"))?;
        mounts.push((
            fields[2].to_owned(),
            fields[3].to_owned(),
            fields[4].to_owned(),
            filesystem.to_string(),
            fields[0]
                .parse::<u64>()
                .map_err(|error| internal(error.into()))?,
        ));
    }
    let (root_device, root_mount, ..) = mounts
        .iter()
        .find(|(_, _, path, _, _)| path == "/")
        .context("checkpoint has no root mount")
        .map_err(internal)?;
    let external = directory.join("external");
    fs::create_dir(&external).map_err(|error| internal(error.into()))?;
    let mut result = Vec::new();
    for (device, mount_root, path, filesystem, mount_id) in &mounts {
        operation.check()?;
        let source = PathBuf::from(format!("/proc/{pid}/root")).join(path.trim_start_matches('/'));
        if !visible(&source, *mount_id)
            .with_context(|| format!("checking checkpoint mount {path}"))
            .map_err(internal)?
            && mounts
                .iter()
                .filter(|(_, _, other, _, _)| other == path)
                .count()
                == 1
        {
            // Hidden mounts beneath a security overmount are not part of the
            // application's filesystem view and must not be re-exposed on restore.
            command.arg("--skip-mnt").arg(path);
            continue;
        }
        let host_pseudo = path.starts_with("/sys/")
            && [
                "efivarfs",
                "securityfs",
                "debugfs",
                "tracefs",
                "pstore",
                "bpf",
                "configfs",
                "fusectl",
            ]
            .contains(&filesystem.as_str());
        // A bind source on the rootfs device can still be outside its subtree,
        // notably bundle files such as /run/.containerenv on a copied rootfs.
        let rooted_in_container = rooted.contains(device)
            || device == root_device && Path::new(mount_root).starts_with(root_mount);
        if path == "/" || !host_pseudo && path != "/dev/shm" && rooted_in_container {
            continue;
        }
        let metadata = fs::metadata(&source)
            .with_context(|| format!("reading external checkpoint mount {path}"))
            .map_err(internal)?;
        let label = format!("boxr-mount-{}", result.len());
        let mapping = if host_pseudo {
            format!("host-sys:{path}")
        } else if path == "/sys/fs/cgroup" {
            "container-cgroup".to_owned()
        } else if path == "/dev/shm" {
            if fs::read_dir(&source)
                .map_err(|error| internal(error.into()))?
                .next()
                .is_some()
            {
                return Err(Status::unimplemented(
                    "checkpointing populated shared /dev/shm requires pod-wide shared-memory support",
                ));
            }
            "sandbox-shm".to_owned()
        } else if metadata.file_type().is_char_device() {
            let candidates = [
                "/dev/null",
                "/dev/zero",
                "/dev/full",
                "/dev/random",
                "/dev/urandom",
                "/dev/tty",
            ];
            candidates
                .into_iter()
                .find(|candidate| {
                    fs::metadata(candidate)
                        .is_ok_and(|candidate| candidate.rdev() == metadata.rdev())
                })
                .ok_or_else(|| {
                    Status::unimplemented("checkpoint contains an unsupported external device")
                })?
                .to_owned()
        } else if metadata.is_file() {
            let name = result.len().to_string();
            let destination = external.join(&name);
            fs::copy(&source, &destination).map_err(|error| internal(error.into()))?;
            nix::unistd::chown(
                &destination,
                Some(nix::unistd::Uid::from_raw(metadata.uid())),
                Some(nix::unistd::Gid::from_raw(metadata.gid())),
            )
            .map_err(|error| internal(error.into()))?;
            format!("external/{name}")
        } else {
            return Err(Status::unimplemented(format!(
                "checkpoint contains unsupported external directory {path}"
            )));
        };
        command
            .arg("--external")
            .arg(format!("mnt[{path}]:{label}"));
        result.push(ExternalMount {
            label,
            source: mapping,
        });
    }
    Ok(result)
}

fn visible(path: &Path, mount_id: u64) -> Result<bool> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let descriptor = unsafe {
        libc::syscall(
            libc::SYS_openat,
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::O_PATH | libc::O_CLOEXEC,
            0,
        )
    };
    if descriptor < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(error).context("checking checkpoint mount visibility");
    }
    let file = unsafe { fs::File::from_raw_fd(descriptor as i32) };
    let information = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    let visible: u64 = information
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .context("kernel does not expose checkpoint mount identity")?
        .trim()
        .parse()?;
    Ok(visible == mount_id)
}
