use super::exec::ExecGroup;
use super::*;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::process::Stdio;
use tokio::process::{Child, Command};

pub(super) struct Forward {
    pub child: Child,
    pub group: ExecGroup,
    pub socket: tokio::net::UnixStream,
}

impl Lifecycle {
    pub(super) async fn forward(&self, id: &str, port: u16) -> Result<Forward> {
        let state = self.state.lock().await;
        let sandbox = state.sandboxes.get(id).context("sandbox not found")?;
        if !sandboxes::sandbox_ready(sandbox)? {
            bail!("sandbox is not ready");
        }
        let process = sandbox
            .process
            .as_ref()
            .context("missing sandbox process")?;
        let mut group = ExecGroup::create(&sandbox.cgroup.join(&sandbox.id))?;
        let (reader, writer) = UnixStream::pair()?;
        let (local, remote) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        local.set_nonblocking(true)?;
        let setup = tokio::net::UnixStream::from_std(reader)?;
        let socket = tokio::net::UnixStream::from_std(local)?;
        let status_channel = reserve(&writer)?;
        let data_channel = reserve(&remote)?;
        drop((writer, remote));
        let status_fd = status_channel.as_raw_fd();
        let data_fd = data_channel.as_raw_fd();
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("__internal-cri-forward")
            .arg(self.bundle(id)?)
            .arg(process.pid.to_string())
            .arg(process.start_time.to_string())
            .arg(&process.boot_id)
            .arg(&group.path)
            .arg(port.to_string())
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(status_fd, 3) < 0 || libc::dup2(data_fd, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command
            .spawn()
            .context("spawning native pod forwarding helper")?;
        drop((status_channel, data_channel, command, state));
        let ready = tokio::time::timeout(Duration::from_secs(10), exec::setup_result(setup)).await;
        let failure = match ready {
            Ok(Ok(message)) if message.is_empty() => None,
            Ok(Ok(message)) => Some(anyhow::anyhow!(
                "forwarding setup failed: {}",
                String::from_utf8_lossy(&message)
            )),
            Ok(Err(error)) => Some(error.into()),
            Err(error) => Some(error.into()),
        };
        if let Some(error) = failure {
            child
                .kill()
                .await
                .context("stopping failed forwarding helper")?;
            group.finish()?;
            return Err(error);
        }
        Ok(Forward {
            child,
            group,
            socket,
        })
    }
}

fn reserve(source: &impl AsRawFd) -> Result<fs::File> {
    let fd = unsafe { libc::fcntl(source.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("reserving forwarding descriptor");
    }
    Ok(unsafe { fs::File::from_raw_fd(fd) })
}
