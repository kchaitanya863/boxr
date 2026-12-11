use super::checkpoint_io::Operation;
use super::*;
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};

pub(super) struct Paused {
    freezers: Vec<File>,
    processes: Vec<File>,
}

impl Paused {
    pub fn all(paths: &[PathBuf], operation: &Operation) -> Result<Self, Status> {
        let mut paused = Self {
            freezers: Vec::new(),
            processes: Vec::new(),
        };
        let result = paused.pause(paths, operation);
        match result {
            Ok(()) => Ok(paused),
            Err(error) => {
                paused.resume().map_err(|cleanup| {
                    Status::internal(format!("{error}; resuming checkpoint processes: {cleanup}"))
                })?;
                Err(error)
            }
        }
    }

    fn pause(&mut self, paths: &[PathBuf], operation: &Operation) -> Result<(), Status> {
        use std::io::{Seek, SeekFrom, Write};
        for path in paths {
            operation.check()?;
            cgroups::validate_path(path).map_err(internal)?;
            if fs::read_to_string(path.join("cgroup.freeze"))
                .map_err(|error| internal(error.into()))?
                .trim()
                != "0"
            {
                return Err(Status::failed_precondition(
                    "checkpoint cgroup is already frozen",
                ));
            }
            let mut freezer = fs::OpenOptions::new()
                .write(true)
                .open(path.join("cgroup.freeze"))
                .map_err(|error| {
                    Status::failed_precondition(format!("opening cgroup freezer: {error}"))
                })?;
            self.freezers.push(
                freezer
                    .try_clone()
                    .map_err(|error| internal(error.into()))?,
            );
            freezer
                .write_all(b"1")
                .map_err(|error| internal(error.into()))?;
        }
        for path in paths {
            loop {
                operation.check()?;
                let events = fs::read_to_string(path.join("cgroup.events"))
                    .map_err(|error| internal(error.into()))?;
                if events.lines().any(|line| line == "frozen 1") {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            self.stop_members(path, operation)?;
        }
        // Job-control stops let CRIU run its parasite while application execution
        // stays stopped; holding an ancestor freezer would prevent CRIU's injection.
        for freezer in &mut self.freezers {
            freezer
                .seek(SeekFrom::Start(0))
                .map_err(|error| internal(error.into()))?;
            freezer
                .write_all(b"0")
                .map_err(|error| internal(error.into()))?;
        }
        for path in paths {
            loop {
                operation.check()?;
                if members_stopped(path).map_err(internal)? {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(())
    }

    fn stop_members(&mut self, path: &Path, operation: &Operation) -> Result<(), Status> {
        for pid in members(path).map_err(internal)? {
            operation.check()?;
            let descriptor = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
            if descriptor < 0 {
                return Err(internal(std::io::Error::last_os_error().into()));
            }
            let handle = unsafe { File::from_raw_fd(descriptor as i32) };
            let state = task_state(pid).map_err(internal)?;
            if state == 't' {
                return Err(Status::failed_precondition(
                    "checkpoint task is already being traced",
                ));
            }
            if state != 'T' {
                self.processes.push(handle);
                signal(self.processes.last().unwrap(), libc::SIGSTOP).map_err(internal)?;
            }
        }
        Ok(())
    }

    pub fn resume(&mut self) -> Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        let mut errors = Vec::new();
        self.freezers.retain_mut(|freezer| {
            let result = freezer
                .seek(SeekFrom::Start(0))
                .and_then(|_| freezer.write_all(b"0"));
            if let Err(error) = result {
                errors.push(format!("unfreezing cgroup: {error}"));
                return true;
            }
            false
        });
        self.processes.retain(|process| {
            if let Err(error) = signal(process, libc::SIGCONT) {
                errors.push(format!("resuming process: {error:#}"));
                return true;
            }
            false
        });
        if !errors.is_empty() {
            bail!("{}", errors.join("; "));
        }
        Ok(())
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        if let Err(error) = self.resume() {
            eprintln!("CRI checkpoint emergency resume failed: {error:#}");
        }
    }
}

fn signal(handle: &File, signal: i32) -> Result<()> {
    if unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            handle.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    } < 0
    {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).context("signalling checkpoint process");
        }
    }
    Ok(())
}

fn members(path: &Path) -> Result<Vec<i32>> {
    let mut result = fs::read_to_string(path.join("cgroup.procs"))?
        .split_whitespace()
        .map(str::parse)
        .collect::<std::result::Result<Vec<i32>, _>>()?;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            result.extend(members(&entry.path())?);
        }
    }
    Ok(result)
}

fn task_state(pid: i32) -> Result<char> {
    let value = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    value
        .rsplit_once(')')
        .and_then(|(_, fields)| fields.trim_start().chars().next())
        .context("invalid checkpoint task state")
}

fn members_stopped(path: &Path) -> Result<bool> {
    for pid in members(path)? {
        if !matches!(task_state(pid)?, 'T' | 't') {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn snapshot(pid: i32, output: &Path, operation: &Operation) -> Result<(), Status> {
    let source = PathBuf::from(format!("/proc/{pid}/root"));
    let mounts = crate::cri::image_fs::parse_mounts(
        &fs::read(format!("/proc/{pid}/mountinfo")).map_err(|error| internal(error.into()))?,
    )
    .map_err(internal)?;
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .map_err(|error| internal(error.into()))?;
    let mut archive = tar::Builder::new(file);
    archive.follow_symlinks(false);
    snapshot_tree(
        &source,
        Path::new(""),
        &mounts,
        &mut archive,
        operation,
        &mut Default::default(),
    )?;
    archive.finish().map_err(|error| internal(error.into()))?;
    archive
        .into_inner()
        .map_err(|error| internal(error.into()))?
        .sync_all()
        .map_err(|error| internal(error.into()))
}

fn snapshot_tree(
    source: &Path,
    relative: &Path,
    mounts: &[PathBuf],
    archive: &mut tar::Builder<File>,
    operation: &Operation,
    links: &mut std::collections::BTreeMap<(u64, u64), PathBuf>,
) -> Result<(), Status> {
    for entry in fs::read_dir(source.join(relative)).map_err(|error| internal(error.into()))? {
        operation.check()?;
        let entry = entry.map_err(|error| internal(error.into()))?;
        let path = relative.join(entry.file_name());
        let absolute = Path::new("/").join(&path);
        if mounts.contains(&absolute) {
            let metadata = fs::metadata(entry.path()).map_err(|error| internal(error.into()))?;
            let mut header = tar::Header::new_gnu();
            header.set_metadata(&metadata);
            header.set_entry_type(if metadata.is_dir() {
                tar::EntryType::Directory
            } else {
                tar::EntryType::Regular
            });
            header.set_size(0);
            archive
                .append_data(&mut header, &path, std::io::empty())
                .map_err(|error| internal(error.into()))?;
            continue;
        }
        let file_type = entry.file_type().map_err(|error| internal(error.into()))?;
        use std::os::unix::fs::MetadataExt;
        let metadata =
            fs::symlink_metadata(entry.path()).map_err(|error| internal(error.into()))?;
        let attributes = attributes(&entry.path()).map_err(internal)?;
        archive
            .append_pax_extensions(
                attributes
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_slice())),
            )
            .map_err(|error| internal(error.into()))?;
        if file_type.is_file() {
            let key = (metadata.dev(), metadata.ino());
            if let Some(target) = links.get(&key) {
                let mut header = tar::Header::new_gnu();
                header.set_metadata(&metadata);
                header.set_entry_type(tar::EntryType::Link);
                header.set_size(0);
                archive
                    .append_link(&mut header, &path, target)
                    .map_err(|error| internal(error.into()))?;
                continue;
            }
            links.insert(key, path.clone());
            let mut header = tar::Header::new_gnu();
            header.set_metadata(&metadata);
            let file = File::open(entry.path()).map_err(|error| internal(error.into()))?;
            let reader = CheckedReader { file, operation };
            if let Err(error) = archive.append_data(&mut header, &path, reader) {
                operation.check()?;
                return Err(internal(error.into()));
            }
        } else {
            archive
                .append_path_with_name(entry.path(), &path)
                .map_err(|error| internal(error.into()))?;
        }
        if file_type.is_dir() {
            snapshot_tree(source, &path, mounts, archive, operation, links)?;
        }
    }

    struct CheckedReader<'a> {
        file: File,
        operation: &'a Operation,
    }

    impl std::io::Read for CheckedReader<'_> {
        fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
            self.operation.check().map_err(std::io::Error::other)?;
            std::io::Read::read(&mut self.file, data)
        }
    }

    fn attributes(path: &Path) -> Result<Vec<(String, Vec<u8>)>> {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        let size = unsafe { libc::llistxattr(path.as_ptr(), std::ptr::null_mut(), 0) };
        if size < 0 {
            return Err(std::io::Error::last_os_error())
                .context("reading checkpoint file attributes");
        }
        let mut names = vec![0u8; size as usize];
        if size != 0 {
            let count =
                unsafe { libc::llistxattr(path.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
            if count < 0 {
                return Err(std::io::Error::last_os_error())
                    .context("listing checkpoint file attributes");
            }
            names.truncate(count as usize);
        }
        let mut result = Vec::new();
        for name in names
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
        {
            let attribute = std::ffi::CString::new(name)?;
            let size = unsafe {
                libc::lgetxattr(path.as_ptr(), attribute.as_ptr(), std::ptr::null_mut(), 0)
            };
            if size < 0 {
                return Err(std::io::Error::last_os_error())
                    .context("reading checkpoint attribute size");
            }
            let mut value = vec![0u8; size as usize];
            if unsafe {
                libc::lgetxattr(
                    path.as_ptr(),
                    attribute.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            } != size
            {
                return Err(std::io::Error::last_os_error())
                    .context("reading checkpoint attribute");
            }
            result.push((
                format!("SCHILY.xattr.{}", std::str::from_utf8(name)?),
                value,
            ));
        }
        Ok(result)
    }
    operation.check()
}
