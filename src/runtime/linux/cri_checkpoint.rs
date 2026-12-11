use super::*;
use serde::{Deserialize, Serialize};
use std::os::fd::{AsRawFd, FromRawFd};

#[derive(Serialize, Deserialize)]
pub(crate) struct ExternalMount {
    pub label: String,
    pub source: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Recipe {
    pub version: u32,
    pub stdio: Vec<(u32, String)>,
    pub mounts: Vec<ExternalMount>,
}

pub(super) fn restore(bundle: &Path, spec: &Spec) -> Result<i32> {
    let recipe: Recipe = serde_json::from_slice(&fs::read(bundle.join("cri-restore.json"))?)
        .context("reading prepared CRI process checkpoint")?;
    if recipe.version != 1 {
        anyhow::bail!("unsupported CRI checkpoint version");
    }
    let namespaces = open_target_namespace_fds(bundle, spec)?;
    if namespaces.pid.is_some() {
        anyhow::bail!(
            "restoring into a shared PID namespace is unsupported by this CRIU integration"
        );
    }
    nix::sched::unshare(CloneFlags::CLONE_NEWNS).context("creating CRIU mount namespace")?;
    mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
        None::<&str>,
    )
    .context("isolating CRIU restore mounts")?;
    let root = bundle.join(&spec.root.path);
    mount(
        Some(&root),
        &root,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    )
    .context("preparing CRIU restore root")?;
    let images = bundle.join("cri-restore/images");
    let work = bundle.join("cri-restore/work");
    fs::create_dir(&work).context("creating private CRIU restore work directory")?;
    let pidfile = work.join("restored.pid");
    let mut command = std::process::Command::new("criu");
    command
        .args([
            "restore",
            "--no-default-config",
            "--restore-detached",
            "--restore-sibling",
            "--leave-stopped",
            "--shell-job",
            "--manage-cgroups=ignore",
            "--mntns-compat-mode",
        ])
        .arg("--images-dir")
        .arg(&images)
        .arg("--work-dir")
        .arg(&work)
        .arg("--pidfile")
        .arg(&pidfile)
        .arg("--root")
        .arg(&root);
    let mut inherited = Vec::new();
    for (name, file) in [
        ("user", &namespaces.user),
        ("ipc", &namespaces.ipc),
        ("uts", &namespaces.uts),
        ("net", &namespaces.net),
    ] {
        if let Some(file) = file {
            let fd = file.as_raw_fd();
            if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } < 0 {
                return Err(std::io::Error::last_os_error()).context("inheriting CRIU namespace");
            }
            command
                .arg("--join-ns")
                .arg(format!("{name}:/proc/self/fd/{fd}"));
            inherited.push(fd);
        }
    }
    for (fd, resource) in &recipe.stdio {
        if *fd > 2 || !(resource.starts_with("pipe:[") || resource.starts_with("tty[")) {
            anyhow::bail!("invalid checkpoint stdio resource");
        }
        command
            .arg("--inherit-fd")
            .arg(format!("fd[{fd}]:{resource}"));
    }
    for mapping in &recipe.mounts {
        if !mapping.label.starts_with("boxr-mount-") || mapping.label.contains(['[', ']', ':', '/'])
        {
            anyhow::bail!("invalid checkpoint external mount label");
        }
        let source = if let Some(path) = mapping.source.strip_prefix("host-sys:") {
            let path = Path::new(path);
            if !path.starts_with("/sys")
                || path.components().any(|component| {
                    !matches!(
                        component,
                        std::path::Component::RootDir | std::path::Component::Normal(_)
                    )
                })
            {
                anyhow::bail!("invalid checkpoint host sysfs mount");
            }
            path.to_path_buf()
        } else if mapping.source == "container-cgroup" {
            PathBuf::from(
                spec.annotations
                    .as_ref()
                    .and_then(|annotations| annotations.get("boxr.cri.cgroup"))
                    .context("missing restore cgroup")?,
            )
        } else if mapping.source == "sandbox-shm" {
            let target = spec
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.get("boxr.ipc"))
                .and_then(|value| value.strip_prefix("container:"))
                .context("missing restore IPC sandbox")?;
            let home = bundle
                .parent()
                .and_then(Path::parent)
                .context("missing restore home")?;
            let sandbox = home.join("containers").join(target);
            let pid = crate::pod::read_container_pid_from_bundle(&sandbox)
                .context("restore IPC sandbox is not running")?;
            let source = PathBuf::from(format!("/proc/{pid}/root/dev/shm"));
            let destination = bundle.join("cri-restore/sandbox-shm");
            fs::create_dir(&destination)?;
            pin_mount(bundle, target, &source, &destination)
                .context("pinning sandbox shared-memory mount for CRIU")?;
            destination
        } else if [
            "/dev/null",
            "/dev/zero",
            "/dev/full",
            "/dev/random",
            "/dev/urandom",
            "/dev/tty",
        ]
        .contains(&mapping.source.as_str())
        {
            PathBuf::from(&mapping.source)
        } else if mapping
            .source
            .strip_prefix("external/")
            .is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
            })
        {
            bundle.join("cri-restore").join(&mapping.source)
        } else {
            anyhow::bail!("unsupported checkpoint external mount");
        };
        command
            .arg("--external")
            .arg(format!("mnt[{}]:{}", mapping.label, source.display()));
    }
    let status = command.status().context("starting optional CRIU restore")?;
    for descriptor in inherited {
        if unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error()).context("protecting namespace descriptor");
        }
    }
    if !status.success() {
        anyhow::bail!("CRIU restore failed with {status}");
    }
    let pid: i32 = fs::read_to_string(&pidfile)?
        .trim()
        .parse()
        .context("invalid CRIU restored PID")?;
    if pid <= 0 {
        anyhow::bail!("invalid CRIU restored PID");
    }
    if nix::sys::wait::waitpid(
        nix::unistd::Pid::from_raw(pid),
        Some(nix::sys::wait::WaitPidFlag::WNOHANG),
    )? != nix::sys::wait::WaitStatus::StillAlive
    {
        anyhow::bail!("CRIU restored init is not a stopped child");
    }
    let mut restored = RestoredProcess {
        pid,
        handle: pidfd(pid)?,
        armed: true,
    };
    fs::write(bundle.join("container.pid"), pid.to_string())?;
    let mut tasks = Vec::new();
    stopped_tree(pid, &mut tasks)?;
    for task in tasks {
        signal(&task, libc::SIGCONT).context("starting restored process tree")?;
    }
    fs::write(bundle.join("cri-restore.started"), b"1")?;
    let code = match nix::sys::wait::waitpid(nix::unistd::Pid::from_raw(pid), None)? {
        nix::sys::wait::WaitStatus::Exited(_, code) => code,
        nix::sys::wait::WaitStatus::Signaled(_, signal, _) => 128 + signal as i32,
        status => anyhow::bail!("unexpected restored process status: {status:?}"),
    };
    restored.armed = false;
    publish_container_exit_code(bundle, code)?;
    Ok(code)
}

struct RestoredProcess {
    pid: i32,
    handle: fs::File,
    armed: bool,
}

impl Drop for RestoredProcess {
    fn drop(&mut self) {
        if self.armed {
            if let Err(error) = signal(&self.handle, libc::SIGKILL).and_then(|_| {
                nix::sys::wait::waitpid(nix::unistd::Pid::from_raw(self.pid), None)
                    .map(|_| ())
                    .map_err(Into::into)
            }) {
                eprintln!("cleaning failed CRIU restore: {error:#}");
            }
        }
    }
}

fn pidfd(pid: i32) -> Result<fs::File> {
    let descriptor = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if descriptor < 0 {
        return Err(std::io::Error::last_os_error()).context("opening restored process identity");
    }
    Ok(unsafe { fs::File::from_raw_fd(descriptor as i32) })
}

fn signal(handle: &fs::File, signal: i32) -> Result<()> {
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
            return Err(error.into());
        }
    }
    Ok(())
}

fn stopped_tree(pid: i32, tasks: &mut Vec<fs::File>) -> Result<()> {
    let handle = pidfd(pid)?;
    for child in fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))?.split_whitespace()
    {
        stopped_tree(child.parse()?, tasks)?;
    }
    tasks.push(handle);
    Ok(())
}

fn pin_mount(bundle: &Path, target: &str, source: &Path, destination: &Path) -> Result<()> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;
    let own = fs::File::open("/proc/self/ns/mnt")?;
    let sandbox = open_container_target_ns(bundle, target, "mnt")?;
    let source = std::ffi::CString::new(source.as_os_str().as_bytes())?;
    let source_fd = unsafe {
        libc::syscall(
            libc::SYS_openat,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::O_PATH | libc::O_CLOEXEC,
            0,
        )
    };
    if source_fd < 0 {
        return Err(std::io::Error::last_os_error()).context("opening sandbox shared-memory mount");
    }
    let source = unsafe { fs::File::from_raw_fd(source_fd as i32) };
    let empty = c"";
    const OPEN_TREE_CLONE: u32 = 1;
    const MOVE_MOUNT_F_EMPTY_PATH: u32 = 4;
    // Clone while inside the owning namespace; foreign /proc roots cannot be imported directly.
    nix::sched::setns(&sandbox, CloneFlags::CLONE_NEWNS)?;
    let descriptor = unsafe {
        libc::syscall(
            libc::SYS_open_tree,
            source.as_raw_fd(),
            empty.as_ptr(),
            OPEN_TREE_CLONE | libc::O_CLOEXEC as u32 | libc::AT_EMPTY_PATH as u32,
        )
    };
    let failure = (descriptor < 0).then(std::io::Error::last_os_error);
    nix::sched::setns(&own, CloneFlags::CLONE_NEWNS)
        .context("returning from sandbox mount namespace")?;
    if let Some(error) = failure {
        return Err(error).context("cloning sandbox shared-memory mount");
    }
    let mount = unsafe { fs::File::from_raw_fd(descriptor as i32) };
    let destination = std::ffi::CString::new(destination.as_os_str().as_bytes())?;
    if unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            mount.as_raw_fd(),
            empty.as_ptr(),
            libc::AT_FDCWD,
            destination.as_ptr(),
            MOVE_MOUNT_F_EMPTY_PATH,
        )
    } < 0
    {
        return Err(std::io::Error::last_os_error())
            .context("attaching sandbox shared-memory mount");
    }
    Ok(())
}
