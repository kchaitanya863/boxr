use super::*;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

const OUTPUT_LIMIT: usize = 16 * 1024 * 1024;

impl Lifecycle {
    pub async fn exec_sync(&self, request: ExecSyncRequest) -> Result<ExecSyncResponse, Status> {
        validate_command(&request.cmd)?;
        let timeout = if request.timeout < 0 {
            return Err(Status::invalid_argument(
                "exec timeout must not be negative",
            ));
        } else if request.timeout == 0 {
            None
        } else {
            let duration = Duration::from_secs(request.timeout as u64);
            tokio::time::Instant::now()
                .checked_add(duration)
                .ok_or_else(|| Status::invalid_argument("exec timeout is too large"))?;
            Some(duration)
        };
        let Execution {
            mut child,
            mut group,
            setup,
            terminal: _,
        } = self
            .spawn_exec(&request.container_id, &request.cmd, false, false)
            .await?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Status::internal("exec stdout is unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| Status::internal("exec stderr is unavailable"))?;
        let operation = async {
            let wait = async {
                let status = child.wait().await.map_err(|error| internal(error.into()))?;
                cgroups::kill(&group.path).map_err(internal)?;
                Ok::<_, Status>(status)
            };
            let (status, stdout, stderr, setup_error) =
                tokio::try_join!(wait, capture(stdout), capture(stderr), setup_result(setup))?;
            if !setup_error.is_empty() {
                return Err(Status::internal(format!(
                    "container exec setup failed: {}",
                    String::from_utf8_lossy(&setup_error)
                )));
            }
            let exit_code = status
                .code()
                .or_else(|| status.signal().map(|signal| 128 + signal))
                .ok_or_else(|| Status::internal("exec did not report an exit status"))?;
            Ok(ExecSyncResponse {
                stdout,
                stderr,
                exit_code,
            })
        };
        let result = if let Some(duration) = timeout {
            match tokio::time::timeout(duration, operation).await {
                Ok(result) => result,
                Err(_) => Err(Status::deadline_exceeded("container exec timed out")),
            }
        } else {
            operation.await
        };
        let stop = child.kill().await;
        let cleanup = group.finish();
        if let Err(error) = stop {
            return Err(rollback_error(error.into(), cleanup));
        }
        if let Err(error) = cleanup {
            return Err(internal(error.context("cleaning up CRI exec")));
        }
        result
    }

    pub(super) async fn spawn_exec(
        &self,
        id: &str,
        arguments: &[String],
        tty: bool,
        stdin: bool,
    ) -> Result<Execution, Status> {
        validate_command(arguments)?;
        let state = self.state.lock().await;
        let container = state
            .containers
            .get(id)
            .filter(|container| !container.creating)
            .ok_or_else(|| Status::not_found("container not found or creation is incomplete"))?;
        let process = container
            .process
            .as_ref()
            .ok_or_else(|| Status::failed_precondition("container is not running"))?;
        if !process.running().map_err(internal)? {
            return Err(Status::failed_precondition("container is not running"));
        }
        let mut group = ExecGroup::create(&container.cgroup).map_err(internal)?;
        let (reader, writer) = UnixStream::pair().map_err(|error| internal(error.into()))?;
        reader
            .set_nonblocking(true)
            .map_err(|error| internal(error.into()))?;
        let setup =
            tokio::net::UnixStream::from_std(reader).map_err(|error| internal(error.into()))?;
        let descriptor = writer.as_raw_fd();
        let mut command =
            Command::new(std::env::current_exe().map_err(|error| internal(error.into()))?);
        command
            .arg("__internal-cri-exec")
            .arg(self.bundle(&container.id).map_err(internal)?)
            .arg(process.pid.to_string())
            .arg(process.start_time.to_string())
            .arg(&process.boot_id)
            .arg(&group.path)
            .arg(if tty { "tty" } else { "pipe" })
            .args(arguments)
            .env_clear()
            .stdin(if stdin { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let terminal = if tty {
            let (master, slave) = super::pty::Pty::open().map_err(internal)?;
            command
                .stdin(slave.try_clone().map_err(|error| internal(error.into()))?)
                .stdout(slave.try_clone().map_err(|error| internal(error.into()))?)
                .stderr(slave);
            Some(master)
        } else {
            None
        };
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(descriptor, 3) < 0 || libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return Err(rollback_error(error.into(), group.finish())),
        };
        drop(command);
        drop(writer);
        Ok(Execution {
            child,
            group,
            setup,
            terminal,
        })
    }
}

pub(super) struct Execution {
    pub child: tokio::process::Child,
    pub group: ExecGroup,
    pub setup: tokio::net::UnixStream,
    pub terminal: Option<super::pty::Pty>,
}

pub(super) fn validate_command(command: &[String]) -> Result<(), Status> {
    if command.is_empty() || command[0].is_empty() || command.iter().any(|arg| arg.contains('\0')) {
        return Err(Status::invalid_argument(
            "exec command must be nonempty and contain no NUL",
        ));
    }
    Ok(())
}

async fn capture(mut pipe: impl AsyncRead + Unpin) -> Result<Vec<u8>, Status> {
    let mut output = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        let count = pipe
            .read(&mut chunk)
            .await
            .map_err(|error| internal(error.into()))?;
        if count == 0 {
            return Ok(output);
        }
        let retained = count.min(OUTPUT_LIMIT.saturating_sub(output.len()));
        output.extend_from_slice(&chunk[..retained]);
    }
}

pub(super) async fn setup_result(pipe: tokio::net::UnixStream) -> Result<Vec<u8>, Status> {
    let mut result = Vec::new();
    pipe.take(8193)
        .read_to_end(&mut result)
        .await
        .map_err(|error| internal(error.into()))?;
    if result.len() > 8192 {
        return Err(Status::internal("exec setup diagnostic exceeds its limit"));
    }
    Ok(result)
}

pub(super) struct ExecGroup {
    pub path: PathBuf,
    removed: bool,
}

impl ExecGroup {
    pub(super) fn create(parent: &Path) -> Result<Self> {
        cgroups::validate_path(parent)?;
        let path = parent.join(format!("exec_{}", crate::new_container_id()));
        fs::create_dir(&path).context("creating isolated exec cgroup")?;
        Ok(Self {
            path,
            removed: false,
        })
    }

    pub fn finish(&mut self) -> Result<()> {
        if !self.removed {
            cgroups::kill(&self.path)?;
            cgroups::remove(&self.path)?;
            self.removed = true;
        }
        Ok(())
    }
}

impl Drop for ExecGroup {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            eprintln!("CRI exec cleanup failed: {error:#}");
        }
    }
}

pub(super) fn cleanup_pending(state: &State) -> Result<()> {
    for path in state
        .containers
        .values()
        .map(|container| container.cgroup.clone())
        .chain(
            state
                .sandboxes
                .values()
                .map(|sandbox| sandbox.cgroup.join(&sandbox.id)),
        )
    {
        cleanup_parent(&path)?;
    }
    Ok(())
}

pub(super) fn cleanup_parent(path: &Path) -> Result<()> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("reading pending exec cgroups"),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(id) = name.to_str().and_then(|name| name.strip_prefix("exec_")) {
            state::validate_id(id)?;
            cgroups::kill(&entry.path()).context("cleaning up interrupted exec")?;
            cgroups::remove(&entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exec_capture_caps_each_stream_and_drains_excess_without_error() {
        for size in [OUTPUT_LIMIT, OUTPUT_LIMIT + 8192] {
            let mut input = std::io::Cursor::new(vec![b'x'; size]);
            let result = capture(&mut input).await.unwrap();
            assert_eq!(result.len(), OUTPUT_LIMIT);
            assert_eq!(input.position(), size as u64);
            assert!(result.iter().all(|byte| *byte == b'x'));
        }
    }
}
