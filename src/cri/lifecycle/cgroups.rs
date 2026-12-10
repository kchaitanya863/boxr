use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub(super) fn initialise(saved: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = saved {
        validate_path(path)?;
        if path.is_dir() {
            enable(path)?;
            return Ok(path.to_path_buf());
        }
    }
    let membership = fs::read_to_string("/proc/self/cgroup")?;
    let relative = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .context("CRI requires a delegated cgroup v2 scope")?;
    let scope = Path::new("/sys/fs/cgroup").join(relative);
    validate_path(&scope)?;
    let processes = fs::read_to_string(scope.join("cgroup.procs"))?;
    let own_pid = std::process::id().to_string();
    if processes.split_whitespace().any(|pid| pid != own_pid) {
        bail!("CRI requires its own delegated scope; refusing to alter a shared cgroup");
    }
    let supervisor = scope.join("boxr-cri-supervisor");
    fs::create_dir_all(&supervisor).context("creating CRI supervisor cgroup")?;
    fs::write(supervisor.join("cgroup.procs"), own_pid)
        .context("moving CRI server into its supervisor cgroup")?;
    enable(&scope)?;
    let root = scope.join("boxr-cri");
    fs::create_dir_all(&root).context("creating CRI cgroup hierarchy")?;
    enable(&root)?;
    Ok(root)
}

pub(super) fn pod_path(root: &Path, id: &str, parent: &str) -> Result<PathBuf> {
    super::state::validate_id(id)?;
    let parent = Path::new(parent);
    let relative = if parent.starts_with("/sys/fs/cgroup") {
        parent
            .strip_prefix(root)
            .context("sandbox cgroup parent is outside the delegated CRI root")?
    } else {
        parent.strip_prefix("/").unwrap_or(parent)
    };
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        bail!("invalid sandbox cgroup parent");
    }
    let path = root.join(relative).join(format!("pod_{id}"));
    validate_path(&path)?;
    Ok(path)
}

pub(super) fn create_pod(root: &Path, id: &str, parent: &str) -> Result<PathBuf> {
    let path = pod_path(root, id, parent)?;
    let mut hierarchy = root.to_path_buf();
    for component in path
        .parent()
        .context("missing pod cgroup parent")?
        .strip_prefix(root)?
        .components()
    {
        hierarchy.push(component);
        match fs::create_dir(&hierarchy) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("creating sandbox cgroup parent"),
        }
        enable(&hierarchy)?;
    }
    fs::create_dir(&path).context("creating pod cgroup")?;
    enable(&path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_cgroup_parents_stay_inside_the_delegated_runtime_root() {
        let root = Path::new("/sys/fs/cgroup/test.scope/boxr-cri");
        let id = "a".repeat(64);
        assert_eq!(
            pod_path(root, &id, "/cri-test-pod").unwrap(),
            root.join("cri-test-pod").join(format!("pod_{id}"))
        );
        assert_eq!(
            pod_path(root, &id, root.join("nested").to_str().unwrap()).unwrap(),
            root.join("nested").join(format!("pod_{id}"))
        );
        assert!(pod_path(root, &id, "../other").is_err());
        assert!(pod_path(root, &id, "/sys/fs/cgroup/other.scope").is_err());
    }
}

pub(super) fn create_container(pod: &Path, id: &str) -> Result<PathBuf> {
    super::state::validate_id(id)?;
    let path = pod.join(id);
    fs::create_dir(&path).context("creating container cgroup")?;
    for controller in ["memory.max", "cpu.max", "pids.max"] {
        fs::metadata(path.join(controller))
            .with_context(|| format!("CRI requires delegated controller {controller}"))?;
    }
    Ok(path)
}

pub(super) fn kill(path: &Path) -> Result<()> {
    validate_path(path)?;
    if !path.exists() {
        return Ok(());
    }
    // cgroup.kill avoids PID-reuse races and includes processes that fork during teardown.
    fs::write(path.join("cgroup.kill"), "1")
        .with_context(|| format!("terminating processes in {}", path.display()))?;
    for _ in 0..100 {
        let events = fs::read_to_string(path.join("cgroup.events"))?;
        if events.lines().any(|line| line == "populated 0") {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    bail!("processes did not exit from cgroup {}", path.display())
}

pub(super) fn remove(path: &Path) -> Result<()> {
    validate_path(path)?;
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing cgroup {}", path.display())),
    }
}

fn enable(path: &Path) -> Result<()> {
    let controllers = fs::read_to_string(path.join("cgroup.controllers"))?;
    for required in ["cpu", "memory", "pids"] {
        if !controllers
            .split_whitespace()
            .any(|value| value == required)
        {
            bail!("CRI requires the delegated '{required}' cgroup v2 controller");
        }
    }
    let controls = if controllers
        .split_whitespace()
        .any(|value| value == "hugetlb")
    {
        "+cpu +memory +pids +hugetlb"
    } else {
        "+cpu +memory +pids"
    };
    fs::write(path.join("cgroup.subtree_control"), controls)
        .context("enabling delegated CRI cgroup controllers")
}

pub(super) fn validate_path(path: &Path) -> Result<()> {
    if !path.starts_with("/sys/fs/cgroup")
        || path == Path::new("/sys/fs/cgroup")
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        bail!("invalid delegated CRI cgroup path");
    }
    Ok(())
}
