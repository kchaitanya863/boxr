use super::{Spec, setns_file_path};
use anyhow::{Context, Result, bail};
use nix::sched::CloneFlags;
use nix::sys::wait::{WaitStatus, waitpid};
use nix::unistd::{
    ForkResult, Gid, Uid, chdir, chroot, execvp, fork, setgroups, setresgid, setresuid,
};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;

pub(super) fn run(args: &[String]) -> Result<i32> {
    let flags = unsafe { libc::fcntl(3, libc::F_GETFD) };
    if flags < 0 {
        bail!("missing CRI execution status channel");
    }
    let mut status = Some(unsafe { File::from_raw_fd(3) });
    let result = (|| {
        if unsafe { libc::fcntl(3, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error()).context("protecting exec status channel");
        }
        execute(args, &mut status)
    })();
    if let Err(error) = &result {
        if let Some(channel) = &mut status {
            channel
                .write_all(format!("{error:#}\n").as_bytes())
                .context("reporting CRI execution failure")?;
        }
    }
    result
}

fn execute(args: &[String], status: &mut Option<File>) -> Result<i32> {
    if args.len() < 7 || !matches!(args[5].as_str(), "pipe" | "tty") {
        bail!("CRI exec requires bundle, process identity, cgroup, I/O mode, and command");
    }
    let bundle = Path::new(&args[0]);
    let pid: i32 = args[1].parse().context("invalid CRI exec PID")?;
    let start_time: u64 = args[2]
        .parse()
        .context("invalid CRI exec process identity")?;
    if pid <= 0 {
        bail!("invalid CRI exec PID");
    }
    let spec: Spec = serde_json::from_slice(&fs::read(bundle.join("config.json"))?)?;
    let group = Path::new(&args[4]);
    let container_group = validate_group(&spec, group)?;
    let terminal = args[5] == "tty";
    let command = args[6..]
        .iter()
        .map(|arg| CString::new(arg.as_str()))
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("command contains NUL")?;
    if command[0].as_bytes().is_empty() {
        bail!("empty exec command");
    }

    // Pin /proc before checking identity so PID reuse cannot redirect namespace or root opens.
    let process = File::open(format!("/proc/{pid}"))?;
    let proc_path = format!("/proc/self/fd/{}", process.as_raw_fd());
    verify_process(&proc_path, start_time, &args[3], container_group)?;
    let status_text = fs::read_to_string(format!("{proc_path}/status"))?;
    let oom_score = fs::read_to_string(format!("{proc_path}/oom_score_adj"))?;
    fs::write("/proc/self/oom_score_adj", oom_score.trim())
        .context("preserving exec OOM score adjustment")?;
    let caps = Capabilities::read(&status_text)?;
    let no_new_privileges = spec.process.no_new_privileges == Some(true)
        || status_field(&status_text, "NoNewPrivs:")? == "1";
    let max_cap: u32 = fs::read_to_string("/proc/sys/kernel/cap_last_cap")?
        .trim()
        .parse()?;
    if max_cap >= 64 {
        bail!("unsupported kernel capability width");
    }
    let root = File::open(format!("{proc_path}/root")).context("opening container root")?;
    let mut namespaces = Vec::new();
    for (name, flag) in [
        ("user", CloneFlags::CLONE_NEWUSER),
        ("pid", CloneFlags::CLONE_NEWPID),
        ("cgroup", CloneFlags::CLONE_NEWCGROUP),
        ("ipc", CloneFlags::CLONE_NEWIPC),
        ("uts", CloneFlags::CLONE_NEWUTS),
        ("net", CloneFlags::CLONE_NEWNET),
        ("mnt", CloneFlags::CLONE_NEWNS),
    ] {
        namespaces.push((
            name,
            flag,
            File::open(format!("{proc_path}/ns/{name}"))
                .with_context(|| format!("opening exec {name} namespace"))?,
        ));
    }
    verify_process(&proc_path, start_time, &args[3], container_group)?;
    crate::ulimit::apply_ulimits_from_bundle(bundle)?;
    crate::cgroups::CgroupV2Manager::from_path(group.to_path_buf())
        .add_process_strict(std::process::id() as i32)?;
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error())
            .context("supervising container exec descendants");
    }
    let (mut parent_gate, mut child_gate) = UnixStream::pair()?;
    let (mut parent_pid, mut child_pid) = UnixStream::pair()?;
    match unsafe { fork() }.context("forking the exec namespace worker")? {
        ForkResult::Parent { child } => {
            drop(child_gate);
            drop(child_pid);
            drop(root);
            drop(namespaces);
            drop(process);
            let mut identity = String::new();
            parent_pid.read_to_string(&mut identity)?;
            if wait_exit(child)? != 0 {
                bail!("exec namespace worker failed");
            }
            let command_pid: i32 = identity
                .trim()
                .parse()
                .context("missing exec command identity")?;
            if command_pid <= 0 {
                bail!("invalid exec command identity");
            }
            // Release the command only after its privileged namespace worker has exited.
            parent_gate.write_all(&[1])?;
            drop(status.take());
            return wait_exit(nix::unistd::Pid::from_raw(command_pid));
        }
        ForkResult::Child => {
            drop(parent_gate);
            drop(parent_pid);
        }
    }
    for (name, flag, file) in &namespaces {
        setns_file_path(&format!("/proc/self/fd/{}", file.as_raw_fd()), name, *flag)
            .with_context(|| format!("joining exec {name} namespace"))?;
    }
    if unsafe { libc::fchdir(root.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error()).context("entering pinned container root");
    }
    chroot(".").context("isolating exec filesystem root")?;
    chdir("/").context("entering container root directory")?;
    drop(root);
    drop(namespaces);
    drop(process);
    let cwd = if spec.process.cwd.is_empty() {
        "/"
    } else {
        &spec.process.cwd
    };
    chdir(cwd).context("entering container working directory")?;
    setresgid(Gid::from_raw(0), Gid::from_raw(0), Gid::from_raw(0))?;
    setresuid(Uid::from_raw(0), Uid::from_raw(0), Uid::from_raw(0))?;
    let groups = spec
        .process
        .user
        .additional_gids
        .clone()
        .filter(|groups| !groups.is_empty())
        .unwrap_or_else(|| vec![spec.process.user.gid]);
    let groups = groups.into_iter().map(Gid::from_raw).collect::<Vec<_>>();
    if let Err(error) = setgroups(&groups) {
        let mut actual = nix::unistd::getgroups()?;
        let mut requested = groups.clone();
        actual.sort_unstable_by_key(|gid| gid.as_raw());
        requested.sort_unstable_by_key(|gid| gid.as_raw());
        if actual != requested {
            return Err(error).context("applying exec supplemental groups");
        }
    }
    caps.drop_bounding(max_cap)?;
    if spec.process.user.uid != 0 && unsafe { libc::prctl(libc::PR_SET_KEEPCAPS, 1, 0, 0, 0) } != 0
    {
        return Err(std::io::Error::last_os_error())
            .context("retaining configured exec capabilities");
    }
    let gid = Gid::from_raw(spec.process.user.gid);
    let uid = Uid::from_raw(spec.process.user.uid);
    setresgid(gid, gid, gid).context("applying exec GID")?;
    setresuid(uid, uid, uid).context("applying exec UID")?;
    caps.apply(max_cap)?;
    if no_new_privileges && unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error()).context("applying exec no-new-privileges");
    }
    unsafe {
        libc::umask(spec.process.umask.unwrap_or(0o022) as libc::mode_t);
    }
    for (key, _) in std::env::vars_os() {
        unsafe {
            std::env::remove_var(key);
        }
    }
    for entry in &spec.process.env {
        CString::new(entry.as_str()).context("container environment contains NUL")?;
        let (key, value) = entry
            .split_once('=')
            .context("invalid container environment")?;
        if key.is_empty() {
            bail!("empty container environment name");
        }
        unsafe {
            std::env::set_var(key, value);
        }
    }
    match unsafe { fork() }.context("forking into the container PID namespace")? {
        ForkResult::Parent { child } => {
            writeln!(child_pid, "{}", child.as_raw())?;
            std::process::exit(0);
        }
        ForkResult::Child => {
            drop(child_pid);
            let mut ready = [0];
            child_gate
                .read_exact(&mut ready)
                .context("waiting for exec worker isolation")?;
            if ready != [1] {
                bail!("invalid exec worker synchronization");
            }
            drop(child_gate);
            if terminal {
                nix::unistd::setsid().context("creating exec terminal session")?;
                if unsafe { libc::ioctl(0, libc::TIOCSCTTY, 0) } != 0 {
                    return Err(std::io::Error::last_os_error())
                        .context("setting exec controlling terminal");
                }
            }
            if unsafe { libc::syscall(libc::SYS_close_range, 4u32, u32::MAX, 0u32) } != 0 {
                return Err(std::io::Error::last_os_error())
                    .context("closing inherited host descriptors");
            }
            if let Some(seccomp) = spec.linux.as_ref().and_then(|linux| linux.seccomp.as_ref()) {
                crate::security::apply_seccomp_spec(seccomp)
                    .context("applying exec seccomp filter")?;
            }
            execvp(&command[0], &command).context("executing container command")?;
            unreachable!()
        }
    }
}

fn wait_exit(pid: nix::unistd::Pid) -> Result<i32> {
    loop {
        match waitpid(pid, None) {
            Ok(WaitStatus::Exited(_, code)) => return Ok(code),
            Ok(WaitStatus::Signaled(_, signal, _)) => return Ok(128 + signal as i32),
            Err(nix::errno::Errno::EINTR) => continue,
            Err(error) => return Err(error).context("waiting for CRI exec"),
            _ => {}
        }
    }
}

fn status_field<'a>(status: &'a str, key: &str) -> Result<&'a str> {
    status
        .lines()
        .find_map(|line| line.strip_prefix(key))
        .map(str::trim)
        .with_context(|| format!("missing process status field {key}"))
}

pub(super) fn validate_group<'a>(spec: &'a Spec, group: &Path) -> Result<&'a str> {
    let container_group = spec
        .annotations
        .as_ref()
        .and_then(|annotations| annotations.get("boxr.cri.cgroup"))
        .context("target is not a CRI workload")?;
    if group.parent() != Some(Path::new(container_group))
        || !group.starts_with("/sys/fs/cgroup")
        || !group
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("exec_"))
            .is_some_and(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        bail!("execution cgroup is not owned by the target workload");
    }
    Ok(container_group)
}

pub(super) fn verify_process(proc_path: &str, start: u64, boot: &str, group: &str) -> Result<()> {
    if fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim() != boot.trim() {
        bail!("exec target belongs to another boot");
    }
    let stat = fs::read_to_string(format!("{proc_path}/stat"))?;
    let (_, fields) = stat.rsplit_once(')').context("invalid exec target stat")?;
    let fields = fields.split_whitespace().collect::<Vec<_>>();
    if fields
        .get(19)
        .context("missing exec target start time")?
        .parse::<u64>()?
        != start
        || fields
            .first()
            .is_none_or(|state| matches!(*state, "Z" | "X" | "x"))
    {
        bail!("exec target process identity has expired");
    }
    let expected = Path::new(group)
        .strip_prefix("/sys/fs/cgroup")?
        .to_str()
        .context("non-UTF-8 cgroup")?;
    if !fs::read_to_string(format!("{proc_path}/cgroup"))?
        .lines()
        .any(|line| line.strip_prefix("0::/") == Some(expected))
    {
        bail!("exec target is outside its container cgroup");
    }
    Ok(())
}

struct Capabilities {
    bounding: u64,
    effective: u64,
    permitted: u64,
    inheritable: u64,
    ambient: u64,
}

impl Capabilities {
    fn read(status: &str) -> Result<Self> {
        let value =
            |key| -> Result<u64> { Ok(u64::from_str_radix(status_field(status, key)?, 16)?) };
        Ok(Self {
            bounding: value("CapBnd:")?,
            effective: value("CapEff:")?,
            permitted: value("CapPrm:")?,
            inheritable: value("CapInh:")?,
            ambient: value("CapAmb:")?,
        })
    }

    fn drop_bounding(&self, max: u32) -> Result<()> {
        for cap in 0..=max {
            if self.bounding & (1u64 << cap) == 0
                && unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0) } != 0
            {
                return Err(std::io::Error::last_os_error())
                    .context("restricting exec capability bounding set");
            }
        }
        Ok(())
    }

    fn apply(&self, max: u32) -> Result<()> {
        #[repr(C)]
        struct Header {
            version: u32,
            pid: i32,
        }
        #[repr(C)]
        struct Data {
            effective: u32,
            permitted: u32,
            inheritable: u32,
        }
        let header = Header {
            version: 0x2008_0522,
            pid: 0,
        };
        let data = [
            Data {
                effective: self.effective as u32,
                permitted: self.permitted as u32,
                inheritable: self.inheritable as u32,
            },
            Data {
                effective: (self.effective >> 32) as u32,
                permitted: (self.permitted >> 32) as u32,
                inheritable: (self.inheritable >> 32) as u32,
            },
        ];
        if unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error()).context("applying exec capability sets");
        }
        if unsafe {
            libc::prctl(
                libc::PR_CAP_AMBIENT,
                libc::PR_CAP_AMBIENT_CLEAR_ALL,
                0,
                0,
                0,
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error())
                .context("clearing exec ambient capabilities");
        }
        for cap in 0..=max {
            if self.ambient & (1u64 << cap) != 0
                && unsafe {
                    libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_RAISE, cap, 0, 0)
                } != 0
            {
                return Err(std::io::Error::last_os_error())
                    .context("applying exec ambient capabilities");
            }
        }
        Ok(())
    }
}
