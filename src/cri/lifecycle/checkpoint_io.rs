use super::*;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

#[derive(Clone)]
pub(super) struct Operation {
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
}

pub(super) struct Cancel(Arc<AtomicBool>);

pub(super) struct Checked<'a, T> {
    pub inner: T,
    pub operation: &'a Operation,
}

impl<T: Read> Read for Checked<'_, T> {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        self.operation.check().map_err(std::io::Error::other)?;
        self.inner.read(data)
    }
}

impl<T: Write> Write for Checked<'_, T> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.operation.check().map_err(std::io::Error::other)?;
        self.inner.write(data)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.operation.check().map_err(std::io::Error::other)?;
        self.inner.flush()
    }
}

impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Operation {
    pub fn new<T>(
        request: &tonic::Request<T>,
        default: Option<Duration>,
    ) -> Result<(Self, Cancel), Status> {
        let duration = match request.metadata().get("grpc-timeout") {
            Some(value) => timeout(
                value
                    .to_str()
                    .map_err(|_| Status::invalid_argument("invalid grpc-timeout"))?,
            )?,
            None => default.ok_or_else(|| {
                Status::invalid_argument("checkpoint and restore pod calls require a deadline")
            })?,
        };
        let duration = default.map_or(duration, |limit| duration.min(limit));
        let deadline = Instant::now()
            .checked_add(duration)
            .ok_or_else(|| Status::invalid_argument("deadline is too large"))?;
        let cancelled = Arc::new(AtomicBool::new(false));
        Ok((
            Self {
                deadline,
                cancelled: cancelled.clone(),
            },
            Cancel(cancelled),
        ))
    }

    pub fn check(&self) -> Result<(), Status> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(Status::cancelled("checkpoint or restore call cancelled"));
        }
        if Instant::now() >= self.deadline {
            return Err(Status::deadline_exceeded(
                "checkpoint or restore deadline expired",
            ));
        }
        Ok(())
    }

    pub fn command(&self, command: &mut Command) -> Result<(), Status> {
        self.output(command).map(|_| ())
    }

    fn output(&self, command: &mut Command) -> Result<String, Status> {
        use std::os::unix::process::CommandExt;
        self.check()?;
        let log = tempfile::tempfile().map_err(|error| internal(error.into()))?;
        command
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|error| internal(error.into()))?)
            .stderr(log.try_clone().map_err(|error| internal(error.into()))?);
        let mut child = command.spawn().map_err(|error| {
            Status::failed_precondition(format!("starting optional CRIU: {error}"))
        })?;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    use std::io::{Seek, SeekFrom};
                    let mut log = log;
                    log.seek(SeekFrom::Start(0))
                        .map_err(|error| internal(error.into()))?;
                    let mut output = String::new();
                    log.take(16384)
                        .read_to_string(&mut output)
                        .map_err(|error| internal(error.into()))?;
                    self.check()?;
                    if status.success() {
                        return Ok(output);
                    }
                    return Err(Status::failed_precondition(format!(
                        "CRIU {status}: {}",
                        output.trim()
                    )));
                }
                Ok(None) => {}
                Err(error) => {
                    return Err(rollback_error(error.into(), terminate(&mut child)));
                }
            }
            if let Err(error) = self.check() {
                terminate(&mut child).map_err(internal)?;
                return Err(error);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn prerequisites(&self) -> Result<(), Status> {
        let version =
            self.output(Command::new("criu").args(["--version", "--no-default-config"]))?;
        let version = version
            .trim()
            .strip_prefix("Version:")
            .map(str::trim)
            .ok_or_else(|| Status::failed_precondition("unrecognized CRIU version"))?;
        let mut components = version.split('.');
        let major = components
            .next()
            .and_then(|value| value.parse::<u32>().ok());
        let minor = components
            .next()
            .and_then(|value| value.parse::<u32>().ok());
        if !matches!((major, minor), (Some(5..), _) | (Some(4), Some(3..))) {
            return Err(Status::failed_precondition(format!(
                "CRI checkpoint requires optional CRIU 4.3 or later; found {version}"
            )));
        }
        self.command(Command::new("criu").args(["check", "--no-default-config"]))
    }
}

fn terminate(child: &mut std::process::Child) -> Result<()> {
    if unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) } < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).context("terminating cancelled CRIU process group");
        }
    }
    child.wait().context("reaping cancelled CRIU")?;
    Ok(())
}

fn timeout(value: &str) -> Result<Duration, Status> {
    let invalid = || Status::invalid_argument("invalid grpc-timeout");
    if !(2..=9).contains(&value.len()) {
        return Err(invalid());
    }
    let (number, unit) = value.split_at(value.len() - 1);
    if !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    let count: u64 = number.parse().map_err(|_| invalid())?;
    let nanos = match unit {
        "H" => 3_600_000_000_000,
        "M" => 60_000_000_000,
        "S" => 1_000_000_000,
        "m" => 1_000_000,
        "u" => 1_000,
        "n" => 1,
        _ => return Err(invalid()),
    };
    Ok(Duration::from_nanos(
        count.checked_mul(nanos).ok_or_else(invalid)?,
    ))
}

pub(super) struct Directory {
    file: File,
}

impl Directory {
    pub fn open(path: &str, empty: bool) -> Result<Self, Status> {
        use std::path::Component;
        if !Path::new(path).is_absolute() {
            return Err(Status::invalid_argument("checkpoint path must be absolute"));
        }
        let mut directory = File::open("/").map_err(|error| internal(error.into()))?;
        for component in Path::new(path).components().skip(1) {
            let Component::Normal(name) = component else {
                return Err(Status::invalid_argument(
                    "invalid checkpoint path component",
                ));
            };
            use std::os::unix::ffi::OsStrExt;
            let name = std::ffi::CString::new(name.as_bytes())
                .map_err(|_| Status::invalid_argument("invalid checkpoint path"))?;
            let fd = unsafe {
                libc::openat(
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(Status::invalid_argument(format!(
                    "opening checkpoint directory without following symlinks: {}",
                    std::io::Error::last_os_error()
                )));
            }
            directory = unsafe { File::from_raw_fd(fd) };
        }
        let this = Self { file: directory };
        if empty
            && fs::read_dir(this.path())
                .map_err(|error| internal(error.into()))?
                .next()
                .is_some()
        {
            return Err(Status::invalid_argument(
                "checkpoint output directory must be empty",
            ));
        }
        Ok(this)
    }

    pub fn path(&self) -> PathBuf {
        PathBuf::from(format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            self.file.as_raw_fd()
        ))
    }

    pub fn sync(&self) -> Result<(), Status> {
        self.file.sync_all().map_err(|error| internal(error.into()))
    }

    pub fn publish(&self, staging: &Path) -> Result<PathBuf, Status> {
        use std::os::unix::ffi::OsStrExt;
        let staging = std::ffi::CString::new(staging.as_os_str().as_bytes())
            .map_err(|_| Status::invalid_argument("invalid checkpoint staging path"))?;
        let name = c"checkpoint";
        const RENAME_NOREPLACE: u32 = 1;
        if unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                staging.as_ptr(),
                self.file.as_raw_fd(),
                name.as_ptr(),
                RENAME_NOREPLACE,
            )
        } < 0
        {
            let error = std::io::Error::last_os_error();
            return Err(if error.kind() == std::io::ErrorKind::AlreadyExists {
                Status::already_exists("checkpoint output changed during capture")
            } else {
                internal(error.into())
            });
        }
        Ok(self.path().join("checkpoint"))
    }
}

pub(super) fn sync_tree(path: &Path, operation: &Operation) -> Result<(), Status> {
    for entry in fs::read_dir(path).map_err(|error| internal(error.into()))? {
        operation.check()?;
        let entry = entry.map_err(|error| internal(error.into()))?;
        if entry
            .file_type()
            .map_err(|error| internal(error.into()))?
            .is_dir()
        {
            sync_tree(&entry.path(), operation)?;
        } else {
            File::open(entry.path())
                .and_then(|file| file.sync_all())
                .map_err(|error| internal(error.into()))?;
        }
    }
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| internal(error.into()))
}

pub(super) fn cleanup_error(error: Status, cleanup: std::io::Result<()>) -> Status {
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => Status::internal(format!(
            "{error}; cleaning partial checkpoint also failed: {cleanup}"
        )),
    }
}

pub(super) fn write_json(path: &Path, value: &impl serde::Serialize) -> Result<(), Status> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|error| internal(error.into()))?;
    file.write_all(&serde_json::to_vec(value).map_err(|error| internal(error.into()))?)
        .map_err(|error| internal(error.into()))?;
    file.sync_all().map_err(|error| internal(error.into()))
}

pub(super) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, Status> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| {
            Status::invalid_argument(format!("reading checkpoint metadata: {error}"))
        })?;
    serde_json::from_reader(file.take(16 * 1024 * 1024))
        .map_err(|error| Status::invalid_argument(format!("decoding checkpoint metadata: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadlines_are_required_and_units_are_validated() {
        let request = tonic::Request::new(());
        assert_eq!(
            Operation::new(&request, None).err().unwrap().code(),
            tonic::Code::InvalidArgument
        );
        for value in ["", "S", "-1S", "123456789S", "1x", "99999999H"] {
            assert!(timeout(value).is_err(), "{value}");
        }
        assert_eq!(timeout("25m").unwrap(), Duration::from_millis(25));
        assert_eq!(timeout("0n").unwrap(), Duration::ZERO);
    }

    #[test]
    fn directories_reject_symlinks_nonempty_and_relative_paths() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        fs::create_dir(&target).unwrap();
        assert!(Directory::open(target.to_str().unwrap(), true).is_ok());
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(Directory::open(link.to_str().unwrap(), false).is_err());
        assert!(Directory::open("relative", false).is_err());
        fs::write(target.join("caller-file"), "keep").unwrap();
        assert!(Directory::open(target.to_str().unwrap(), true).is_err());
        assert_eq!(
            fs::read_to_string(target.join("caller-file")).unwrap(),
            "keep"
        );
    }

    #[test]
    fn publication_never_replaces_a_concurrent_destination() {
        let root = tempfile::tempdir().unwrap();
        let directory = Directory::open(root.path().to_str().unwrap(), true).unwrap();
        let staging = tempfile::tempdir_in(root.path()).unwrap();
        fs::create_dir(root.path().join("checkpoint")).unwrap();
        fs::write(root.path().join("checkpoint/caller"), "keep").unwrap();
        assert_eq!(
            directory.publish(staging.path()).unwrap_err().code(),
            tonic::Code::AlreadyExists
        );
        assert_eq!(
            fs::read_to_string(root.path().join("checkpoint/caller")).unwrap(),
            "keep"
        );
        assert!(staging.path().exists());
    }

    #[test]
    fn container_timeout_caps_the_transport_deadline() {
        let mut request = tonic::Request::new(());
        request.set_timeout(Duration::from_secs(60));
        let (operation, _cancel) =
            Operation::new(&request, Some(Duration::from_millis(10))).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(
            operation.check().unwrap_err().code(),
            tonic::Code::DeadlineExceeded
        );
    }

    #[test]
    fn cancellation_and_deadline_kill_and_reap_the_command() {
        let mut request = tonic::Request::new(());
        request.set_timeout(Duration::from_millis(100));
        let (operation, _cancel) = Operation::new(&request, None).unwrap();
        let error = operation
            .command(Command::new("/bin/sleep").arg("30"))
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::DeadlineExceeded);
        let (operation, cancel) = Operation::new(&request, None).unwrap();
        drop(cancel);
        assert_eq!(
            operation.check().unwrap_err().code(),
            tonic::Code::Cancelled
        );
        let (operation, _cancel) = Operation::new(&request, None).unwrap();
        assert_eq!(
            operation
                .command(&mut Command::new("/no-such-boxr-optional-criu"))
                .unwrap_err()
                .code(),
            tonic::Code::FailedPrecondition
        );
    }
}
