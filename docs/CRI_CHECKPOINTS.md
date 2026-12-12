# Experimental CRI process checkpoints

The Linux CRI endpoint implements `CheckpointContainer`, `CheckpointPod`, and
`RestorePod` using **optional CRIU 4.3 or later**. These APIs save actual process
memory and kernel state. They do not use the CLI's separate metadata/filesystem
checkpoint fallback. Normal Boxr operation does not require CRIU or a daemon.

CRIU must be available on the server's `PATH`. Its kernel checks, namespace and
ptrace permissions, seccomp suspension, and required capabilities must succeed.
Boxr does not install CRIU, invoke privilege escalation, or weaken container
security. Missing CRIU and unsupported host prerequisites return explicit
errors. Installing CRIU alone does not make an unprivileged or restricted kernel
capable of process restoration.

## API behavior

`CheckpointPod` requires a caller deadline, an existing empty absolute output
directory, and a nonempty selection of unique RUNNING containers belonging to
that sandbox. Selected container names must also be nonempty and unique.
Directory components cannot be symlinks. The runtime first freezes all selected
containers, establishes job-control stops so CRIU can execute its parasite, and
keeps every selected application stopped until all captures finish. Originals
are resumed on success, capture failure, cancellation, and deadline expiry.
Unselected applications are not part of this consistent cut.

Successful output is published without replacing an existing destination:

```text
OUTPUT/
  checkpoint/
    manifest.json
    ORIGINAL_CONTAINER_ID/
      rootfs.tar
      external/
      images/
        inventory.img
        ...
```

The caller-owned output directory is never deleted. Failed operations remove
their staging data; cleanup failures are returned explicitly. Concurrently
created caller files are not overwritten.

`CheckpointContainer.location` names a new absolute tar archive. Its parent
directory must already exist, and an existing archive is never overwritten.
`timeout: 0` selects 60 seconds; a positive timeout is capped by any shorter
transport deadline. The archive contains the same `checkpoint/` layout for one
container. Extract it into an empty directory before passing that directory to
`RestorePod`.

`RestorePod` also requires a caller deadline. `checkpoint_path` names the parent
of `checkpoint/`, not `images/`. Its container configs must have exactly the
checkpoint's unique names. Images, commands, arguments, environment, filesystem,
namespace and security settings must match. Node-local metadata, labels,
annotations, log paths, cgroup parents, and supported resource allocations may
change. Unknown runtime handlers, runtime-specific options, incompatible
architecture/format, and missing CRIU inventory are rejected.

Restore creates a new sandbox and copies the checkpoint into private container
bundles without changing the input. All returned containers are **CREATED**:
their restored application processes do not exist yet. `StartContainer` performs
the actual CRIU restoration, reconnects the new I/O broker, joins the new sandbox
namespaces, and resumes the saved process tree in its new resource cgroup.
Failures and cancelled restores roll back their created resources. Persisted
incomplete transactions are rolled back when the CRI server reopens its state.
Committed CREATED restores and running restored workloads survive daemon
replacement; empty prepared cgroups are recreated with their resource settings
when necessary.

## Current supported subset

- Per-container PID namespaces and pod IPC namespaces are required. Shared,
  host, and TARGET PID namespace restoration is not implemented.
- Caller-provided mounts and devices, populated `/dev/shm`, saved SysV IPC
  objects, shared-memory images, and memfds are rejected rather than silently
  restored with broken sharing.
- Boxr-generated file mounts such as `/run/.containerenv` are preserved,
  including when their bind sources share a filesystem with the container rootfs.
- Established network connections are not migrated. CRIU reports unsupported
  socket and kernel state as errors; the runtime does not substitute a restart.
- CRIU images are architecture/kernel dependent, not portable OCI images.
  Treat both process images and filesystem archives as sensitive workload data.
- The default runtime remains rootless. The validated checkpoint fixture uses
  an explicitly privileged isolated host because its CRIU/kernel combination
  requires those permissions. General unprivileged checkpoint support and TTY
  restoration have not been established by the live fixture.

## Verification

Build Linux artifacts locally when running tests on another host:

```bash
cargo zigbuild --target x86_64-unknown-linux-musl --bin boxr --tests
```

`tests/cri_checkpoint_test.rs` has ordinary gRPC validation and an opt-in real
two-container test. The live test needs an isolated delegated server, cached
Busybox/pause images, and these environment variables:
`BOXR_CRI_TEST_SOCKET`, `BOXR_CRI_TEST_DIR`, `BOXR_CRI_TEST_HOME`,
`BOXR_CRI_TEST_CONTROL`, `BOXR_CRI_TEST_UNIT`, and `BOXR_CRI_TEST_RESTART`.
The directory must be on a filesystem usable by CRIU, not WSL's `/tmp` tmpfs.

For fault injection, install `tests/fixtures/criu-checkpoint.sh` as `criu` ahead
of the real binary on the fixture server's `PATH`, and set the server variables
`BOXR_CRI_TEST_CONTROL` and `BOXR_CRI_REAL_CRIU`. The wrapper normally execs real
CRIU; test-owned controls delay a dump or explicitly fail it, never fake success.
The restart script `tests/fixtures/cri-checkpoint-restart.sh` requires a disposable
systemd fixture with `Delegate=yes` and `KillMode=process`. It replaces only that
fixture daemon in fresh units while leaving its workload hierarchy intact.
This avoids systemd trying to put a new process into a delegated internal cgroup.
Always remove fixture pods and stop every generated unit after testing.

The live test exercises actual in-memory counters, a multi-container consistent
cut, paused deadline/cancellation/failure cleanup, archive export/non-overwrite,
partial restore rollback, interrupted transactions, CREATED-before-start,
immutable input, UID/GID/capability/seccomp preservation, sandbox IPC/network
membership, new memory limits/cgroups, stdout/stderr, and daemon recovery.
