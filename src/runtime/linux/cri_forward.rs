use super::{Spec, cri_exec, setns_file_path};
use anyhow::{Context, Result, bail};
use nix::sched::CloneFlags;
use std::fs::{self, File};
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

pub(super) fn run(args: &[String]) -> Result<i32> {
    if unsafe { libc::fcntl(3, libc::F_GETFD) } < 0 || unsafe { libc::fcntl(4, libc::F_GETFD) } < 0
    {
        bail!("missing port-forward setup or data channel");
    }
    let mut status = Some(unsafe { File::from_raw_fd(3) });
    let result = forward(args, &mut status);
    if let Err(error) = &result
        && let Some(status) = &mut status
    {
        status.write_all(format!("{error:#}").as_bytes())?;
    }
    result.map(|()| 0)
}

fn forward(args: &[String], status: &mut Option<File>) -> Result<()> {
    if args.len() != 6 {
        bail!("port forwarding requires a sandbox identity, cgroup, and port");
    }
    let pid: i32 = args[1].parse()?;
    if pid <= 0 {
        bail!("invalid sandbox PID");
    }
    let start: u64 = args[2].parse()?;
    let port: u16 = args[5].parse()?;
    if port == 0 {
        bail!("invalid destination port");
    }
    let spec: Spec = serde_json::from_slice(&fs::read(Path::new(&args[0]).join("config.json"))?)?;
    let group = Path::new(&args[4]);
    let parent = cri_exec::validate_group(&spec, group)?;
    let process = File::open(format!("/proc/{pid}"))?;
    let proc_path = format!("/proc/self/fd/{}", process.as_raw_fd());
    cri_exec::verify_process(&proc_path, start, &args[3], parent)?;
    let user = File::open(format!("{proc_path}/ns/user"))?;
    let network = File::open(format!("{proc_path}/ns/net"))?;
    let same_user = user.metadata()?.ino() == fs::metadata("/proc/self/ns/user")?.ino();
    let same_network = network.metadata()?.ino() == fs::metadata("/proc/self/ns/net")?.ino();
    cri_exec::verify_process(&proc_path, start, &args[3], parent)?;
    crate::cgroups::CgroupV2Manager::from_path(group.to_path_buf())
        .add_process_strict(std::process::id() as i32)?;
    if !same_user {
        setns_file_path(
            &format!("/proc/self/fd/{}", user.as_raw_fd()),
            "user",
            CloneFlags::CLONE_NEWUSER,
        )?;
    }
    if !same_network {
        setns_file_path(
            &format!("/proc/self/fd/{}", network.as_raw_fd()),
            "net",
            CloneFlags::CLONE_NEWNET,
        )?;
    }
    cri_exec::verify_process(&proc_path, start, &args[3], parent)?;
    drop((user, network, process));
    drop_capabilities()?;
    let target = TcpStream::connect_timeout(
        &SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into(),
        Duration::from_secs(5),
    )
    .context("connecting to pod port")?;
    target.set_nonblocking(true)?;
    let local = unsafe { std::os::unix::net::UnixStream::from_raw_fd(4) };
    local.set_nonblocking(true)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut target = tokio::net::TcpStream::from_std(target)?;
        let mut local = tokio::net::UnixStream::from_std(local)?;
        drop(status.take());
        tokio::io::copy_bidirectional(&mut local, &mut target).await?;
        Ok::<(), anyhow::Error>(())
    })
}

fn drop_capabilities() -> Result<()> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let header = Header {
        version: 0x20080522,
        pid: 0,
    };
    let data = [Data {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    }; 2];
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } < 0
        || unsafe { libc::syscall(libc::SYS_capset, &header as *const _, data.as_ptr()) } < 0
    {
        return Err(std::io::Error::last_os_error())
            .context("dropping forwarding helper privileges");
    }
    Ok(())
}
