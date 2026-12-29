# boxr 📦

[![Status](https://img.shields.io/badge/status-beta-orange.svg)](https://github.com/kchaitanya863/boxr)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![CI](https://github.com/kchaitanya863/boxr/actions/workflows/ci.yml/badge.svg)](https://github.com/kchaitanya863/boxr/actions/workflows/ci.yml)

A fast, lightweight, production-grade **Open Container Initiative (OCI)** compliant container engine, image builder, compose orchestrator, and runtime written in **Rust**.

> **Note**: `boxr` is currently in **Beta**. We are actively hardening features, testing parity workloads, and welcoming community contributions and feedback!

## Demo

![boxr demo: pull, run, and manage rootless containers](docs/demo.gif)

*Pull, run, and manage rootless containers — no daemon, no sudo. Recorded with `boxr` 0.1.43 on Linux.*

`boxr` is designed to be **rootless by default** and built from scratch with custom implementations:
1. **Rootless by Default**: User namespaces (`CLONE_NEWUSER`) with `uid_map` and `gid_map` mapping the unprivileged user to container root (UID 0), capability dropping (dropping `CAP_SYS_ADMIN`, `CAP_SYS_RAWIO`, etc.), and default seccomp profiles without requiring `sudo`/root.
2. **Copy-on-Write / OverlayFS Driver**: Native OverlayFS (`lowerdir`, `upperdir`, `workdir`, `merged`) with custom fast hardlink CoW trees for instant sub-millisecond container startup and near-zero disk usage.
3. **cgroups v2 Resource Controllers**: Memory limits (`--memory`), CPU quota & period (`--cpus`), and task limits (`--pids-limit`) managed via the cgroupfs v2 hierarchy.
4. **Image Export & Import (`save` / `load`)**: Standard multi-layer Docker/OCI tar archives (`boxr save -o image.tar <image>` and `boxr load -i image.tar`).
5. **Registry Authentication & Push**: `boxr login`, `boxr logout`, and `boxr push` using base64 encoded credentials in `~/.boxr/config.json`.
6. **Interactive PTY / Terminal**: Raw mode terminal guards (`-it`), window resize (`TIOCGWINSZ`), and clean terminal state restoration.
7. **Volume Management (`boxr volume`)**: Local named persistent volumes, host directory bind mounts (`-v /host:/container:ro`), volume inspection, and lifecycle management.
8. **Network Management (`boxr network`, `usernet`, & `pasta`)**: Bridge networks, IPAM address allocation, embedded pure-Rust user-mode network stack (`usernet`) with zero external dependencies, native `pasta` integration, and user-space rootless port forwarding proxy.
9. **Dockerfile Builder (`boxr build`)**: Multi-step build engine supporting `FROM`, `RUN`, `COPY`, `ADD`, `WORKDIR`, `ENV`, `CMD`, `ENTRYPOINT`, `EXPOSE`, and `LABEL`.
10. **Compose Orchestrator (`boxr compose`)**: Parsing `docker-compose.yml`, topological dependency graph resolution (`depends_on`), multi-container deployment, teardown, and log streaming.
11. **Daemon REST API (`boxr daemon` & `boxr system service`)**: Unix Domain Socket (`boxr.sock`) and TCP/TLS server implementing Docker Engine and Podman API endpoints (`/_ping`, `/version`, `/info`, `/containers`, `/images`, `/networks`, `/volumes`), systemd socket activation (`LISTEN_FDS`), and `sd_notify`.
12. **Container & Pod Lifecycle**: Background detached mode (`-d`), `stop`, `start`, `restart`, `pause`, `unpause`, `logs`, `exec`, `inspect`, `checkpoint`/`restore`, Podman-compatible pods (`boxr pod`), Quadlet systemd units (`boxr quadlet`), and multi-node build farms (`boxr farm`).
13. **100% Docker & Podman CLI & API Parity**: Full drop-in compatibility verified against all **77/77 upstream Podman BATS suites**, **141/141 portable upstream Podman Ginkgo E2E suites**, **14/14 Compose suites**, **28 `.at` + 15 Python APIv2 suites**, **9 Python Docker (`docker-py`) suites**, **1/1 Farm BATS suite**, and **325/325 Docker CLI options**.

---

## Architecture & Comprehensive Documentation

Product documentation:
- **[Introduction](docs/introduction.mdx)**: What boxr is, its current beta status, and the default runtime model.
- **[Install](docs/install.mdx)** and **[Quickstart](docs/quickstart.mdx)**: Installation options and first commands.
- **[Compatibility](docs/compatibility.mdx)**: Docker, Podman, and experimental CRI compatibility scope.
- **[Compose](docs/compose.mdx)**, **[Networking](docs/networking.mdx)**, and **[Volumes](docs/volumes.mdx)**: Common workflows.
- **[Rootless security](docs/security-rootless.mdx)** and **[Sentry](docs/sentry.mdx)**: Isolation model and optional error reporting.
- **[Neon demo](docs/neon-demo.mdx)** and **[FAQ](docs/faq.mdx)**.
- **[Contributing](docs/contributing.mdx)** and **[Code of Conduct](docs/code-of-conduct.mdx)**.

Comprehensive engineering guides, architectural diagrams, and command manuals:
- **[Architecture & Runtime Internals Guide](docs/ARCHITECTURE.md)**: Deep dive into the trampoline, storage hierarchy, and multi-platform hypervisor bridge.
- **[Enterprise Runtimes & Hardening Guide](docs/ENTERPRISE_RUNTIMES.md)**: Privilege dropping, `/tmp` sticky `1777` permissions, POSIX `/dev/shm`, PID 1 init, and cgroups v2.
- **[Rootless Container Isolation](docs/ROOTLESS.md)**: Kernel namespaces, single-threaded trampoline, subordinate ID mapping, and capabilities.
- **[Container Networking & UserNet Stack](docs/NETWORKING.md)**: Pure-Rust embedded TAP network stack, `pasta` integration, and IPAM.
- **[CLI Command Reference Manual](docs/CLI_REFERENCE.md)**: Exhaustive syntax, flags, and options for all 38+ CLI subcommands.
- **[Kubernetes Pods & Compose Orchestration](docs/KUBERNETES_AND_COMPOSE.md)**: Podman-style pods, `play kube`, and Docker Compose DAGs.
- **[Podman Parity Matrix](docs/PODMAN_PARITY.md)**: Domain-by-domain Podman & Docker compatibility matrix and P0 black-box verification gates.
- **[Podman BATS & Ginkgo E2E Conformance](docs/PODMAN_BATS_CONFORMANCE.md)**: Reproducible harness and status for all 77 upstream Podman BATS suites, 141 Ginkgo E2E suites, Compose, APIv2, Python Docker, and Farm suites.

```
boxr/
├── src/
│   ├── main.rs                 # CLI entrypoint, unshare, and single-threaded trampolines
│   ├── lib.rs                  # Library crate root and command orchestration
│   ├── cli/                    # Clap CLI arguments, options, and command definitions
│   │   ├── mod.rs              # Top-level Cli and Commands enum
│   │   ├── container/          # Container domain flags (run, lifecycle, ops)
│   │   ├── artifact.rs         # Artifact subcommands (add, extract, inspect, ls, pull, push, rm)
│   │   ├── farm.rs             # Multi-architecture build farm subcommands (build, create, ls, rm, update)
│   │   ├── image.rs            # Image flags (BuildArgs, ImagesArgs, PullArgs, Save/Load, Diff, Scp)
│   │   ├── kube.rs             # Modern Kubernetes command tree (play, down, generate, apply)
│   │   ├── machine.rs          # Virtual machine commands (inspect, set, os, reset, restart, ssh, cp)
│   │   ├── manifest.rs         # Multi-arch manifest list commands (create, add, annotate, inspect, push, rm)
│   │   ├── podman_globals.rs   # Global Podman storage/runtime/remote flag preprocessing
│   │   ├── quadlet.rs          # Quadlet unit file subcommands (ls, install, print, rm)
│   │   ├── secret.rs           # Secret subcommands (create, ls, inspect, rm, exists)
│   │   ├── system.rs           # System flags (DaemonArgs, EventsArgs, ServiceArgs, Pods, Connection, Check)
│   │   ├── trust.rs            # Container image trust policy subcommands (show, set)
│   │   └── volumes_networks.rs # VolumeSubcommands and NetworkSubcommands
│   ├── artifact/
│   │   └── mod.rs              # Content-addressable OCI artifact store with SHA-256 digests
│   ├── completions/
│   │   ├── mod.rs              # Shell completion generator (bash, zsh, fish, powershell) & docker wrapper
│   │   └── cobra.rs            # Cobra-compatible __complete / __completeNoDesc dynamic completion engine
│   ├── farm/
│   │   └── mod.rs              # Multi-node build farm & system connection manager (PODMAN_CONNECTIONS_CONF)
│   ├── guardrails/
│   │   └── mod.rs              # Log rotation, port collision guard, disk space check, and zombie reaper
│   ├── logging/
│   │   └── mod.rs              # CRI k8s-file log formatting, partial-line reassembly, and time filters
│   ├── quadlet/
│   │   └── mod.rs              # Podman Quadlet unit file manager (.container, .kube, .volume, .network, .pod)
│   ├── service/
│   │   └── mod.rs              # Background service autostart manager (launchd, systemd --user, Windows service)
│   ├── specgen/
│   │   └── mod.rs              # Podman Specgen (SpecGenerator JSON) serializer for containers and pods
│   ├── oci/
│   │   ├── mod.rs              # OCI module definitions
│   │   ├── reference.rs        # Image reference parsing (e.g. library/hello-world:latest)
│   │   ├── distribution.rs     # OCI Distribution Spec / Registry v2 HTTP client & ImageDistribution trait
│   │   ├── image.rs            # OCI Image Spec: manifests, configs, layer unpacker & whiteouts
│   │   └── runtime.rs          # OCI Runtime Spec: config.json bundle generator
│   ├── security/
│   │   └── mod.rs              # Rootless user namespaces, UID/GID maps, capabilities, seccomp
│   ├── cgroups/
│   │   └── mod.rs              # cgroups v2 resource limit controllers & ResourceManager trait
│   ├── storage/
│   │   ├── mod.rs              # Local storage manager (~/.boxr/)
│   │   ├── traits.rs           # ISP storage traits (ContainerReader/Writer, ImageReader/Writer)
│   │   ├── overlay.rs          # OverlayFS & Copy-on-Write storage driver
│   │   ├── image_store.rs      # Local image index & content-addressable layer store
│   │   └── container_store.rs  # Container lifecycle & state tracking
│   ├── auth/
│   │   ├── mod.rs              # Credential store, authfile validation, and registry push
│   │   └── archive.rs          # Multi-image Docker & OCI tar archiver (save/load)
│   ├── terminal/
│   │   └── mod.rs              # Raw terminal PTY guard and window size detection
│   ├── builder/
│   │   ├── mod.rs              # Builder module exports and regression contracts
│   │   ├── parser.rs           # Multi-stage Dockerfile parser & Instruction AST
│   │   ├── executor.rs         # Build stage executor and containerized step runner
│   │   ├── cache.rs            # Content-addressed build cache manager (disk_usage, prune)
│   │   └── dockerignore.rs     # .dockerignore pattern matcher and wildcard resolver
│   ├── compose/
│   │   └── mod.rs              # Compose YAML parser, dependency graph, and orchestrator
│   ├── network/
│   │   ├── mod.rs              # Bridge networks, IPAM, and NetworkReader/Writer traits
│   │   ├── pasta.rs            # Pasta user-mode tap rootless network driver
│   │   ├── usernet/            # Pure-Rust native user-mode L2/L3/L4 network stack
│   │   │   ├── mod.rs          # UserNet exports and TAP packet loop integration
│   │   │   ├── packets.rs      # Ethernet, ARP, IPv4, UDP, and TCP header serializers & checksums
│   │   │   └── engine.rs       # In-memory ARP, ICMP echo, and TCP NAT proxy engine
│   │   └── rootless.rs         # Rootless user-space TCP/UDP port forwarder proxy
│   ├── pod/
│   │   ├── mod.rs              # Podman pod lifecycle and namespace sharing (PodReader/Writer)
│   │   └── ops.rs              # Pod cloning and aggregated container logging
│   ├── kube/
│   │   └── mod.rs              # Multi-resource Kubernetes YAML (Pod, Deployment, DaemonSet, Job, Service, PVC)
│   ├── health/
│   │   └── mod.rs              # Container healthcheck probes (HealthProbe trait) and restart supervisor
│   ├── stats/
│   │   └── mod.rs              # Real-time resource usage collector (CPU %, RAM, PIDs)
│   ├── events/
│   │   └── mod.rs              # Real-time JSONL lifecycle events recorder (EventSink & EventFilter)
│   ├── system/
│   │   └── mod.rs              # Disk space auditing (df_with_readers) and automated pruning
│   ├── volume/
│   │   ├── mod.rs              # Named volume storage and bind mount resolver (VolumeReader/Writer)
│   │   └── ops.rs              # Volume export, import, reload, rename, and mount operations
│   ├── daemon/
│   │   ├── mod.rs              # Unix domain socket / TCP / TLS server & router dispatcher
│   │   ├── containers.rs       # Container lifecycle REST endpoints (create, inspect, wait, logs)
│   │   ├── images.rs           # Image management REST endpoints (list, create, tag, inspect)
│   │   ├── system.rs           # Daemon health and system info endpoints (_ping, version, info)
│   │   ├── prune.rs            # Resource cleanup endpoints (containers, images, volumes, networks)
│   │   └── volumes_networks.rs # Volume & network REST CRUD endpoints
│   └── runtime/
│       ├── mod.rs              # Execution runtime traits (ContainerRuntime & ProcessKiller)
│       ├── checkpoint.rs       # Container checkpoint and restore runtime engine
│       ├── traits.rs           # Container runtime engine abstractions
│       ├── kill.rs             # Process termination & signal parsing
│       ├── cp.rs               # Container-to-host and host-to-container copy engine
│       ├── diff.rs             # Container filesystem diff engine
│       ├── top.rs              # Process inspection inside container and pod bundles
│       ├── linux.rs            # Native Linux execution (unshare, pivot_root, mounts)
│       └── darwin.rs           # macOS container execution bridge (Virtualization.framework)
└── tests/
    ├── podman_bats/            # Vendored upstream Podman BATS catalog (77 suites) & Ginkgo E2E manifest (141 suites)
    ├── podman_upstream/        # Vendored upstream Podman e2e, apiv2, compose, python, and farm suites
    ├── docker_parity_test.rs   # Upstream Docker and Podman CLI parity tests (325/325 options)
    ├── podman_parity_test.rs   # Podman parity unit & integration tests
    ├── podman_parity_blackbox_test.rs # Podman P0 black-box E2E tests
    ├── podman_upstream_parity_test.rs # Upstream Podman behavioral smoke tests
    ├── e2e_test.rs             # End-to-end container, network, and compose tests
    ├── enterprise_scenarios_test.rs # Enterprise workload and security isolation tests
    ├── integration_test.rs     # Integration test suite
    ├── issues_*_test.rs        # Regression suites covering issues #47 through #448
    └── qa_*.rs                 # Edge-case, negative, and breaking test matrices
```

---

## Quick Start

### Installation

#### Universal One-Liner (Linux, macOS & Windows)

Install precompiled `boxr` binaries, shell completions, and environment PATH configurations with a single command:

- **Linux & macOS**:
  ```bash
  # Install latest release automatically:
  curl -fsSL https://raw.githubusercontent.com/kchaitanya863/boxr/main/install.sh | sh

  # Install a specific version:
  curl -fsSL https://raw.githubusercontent.com/kchaitanya863/boxr/main/install.sh | sh -s -- -v 0.1.74
  ```

- **Windows PowerShell**:
  ```powershell
  # Install latest release automatically:
  irm https://raw.githubusercontent.com/kchaitanya863/boxr/main/install.ps1 | iex

  # Install a specific version:
  $env:VERSION="0.1.74"; irm https://raw.githubusercontent.com/kchaitanya863/boxr/main/install.ps1 | iex
  ```

#### Homebrew (macOS & Linux)

```bash
# Add the official tap (central hub for all formulae)
brew tap kchaitanya863/tap

# Install boxr (installs precompiled binary + bash/zsh/fish completions)
brew install boxr

# (Optional) Run daemon as an always-on background service with autostart on login:
brew services start boxr
```

#### Debian / Ubuntu (`.deb`)

Download and install the native `.deb` package. These examples pin [Boxr v0.1.74](https://github.com/kchaitanya863/boxr/releases/tag/v0.1.74):

```bash
# x86_64 / amd64:
curl -fsSLO https://github.com/kchaitanya863/boxr/releases/download/v0.1.74/boxr_0.1.74_amd64.deb
sudo dpkg -i boxr_0.1.74_amd64.deb

# ARM64 / aarch64:
curl -fsSLO https://github.com/kchaitanya863/boxr/releases/download/v0.1.74/boxr_0.1.74_arm64.deb
sudo dpkg -i boxr_0.1.74_arm64.deb
```

#### Fedora / RHEL / CentOS (`.rpm` / YUM / DNF)

Install the native `.rpm` package from the same pinned release:

```bash
# x86_64:
sudo dnf install https://github.com/kchaitanya863/boxr/releases/download/v0.1.74/boxr-0.1.74-1.x86_64.rpm

# ARM64 / aarch64:
sudo dnf install https://github.com/kchaitanya863/boxr/releases/download/v0.1.74/boxr-0.1.74-1.aarch64.rpm
```

#### Windows (Chocolatey & Winget)

Install via Chocolatey:

```powershell
choco install boxr
```

Or extract the precompiled Windows `.zip` package from the [latest release](https://github.com/kchaitanya863/boxr/releases/latest):

```powershell
Invoke-WebRequest -Uri https://github.com/kchaitanya863/boxr/releases/latest/download/boxr-windows-x86_64.zip -OutFile boxr.zip
Expand-Archive boxr.zip -DestinationPath C:\ProgramData\boxr
[Environment]::SetEnvironmentVariable("Path", $env:Path + ";C:\ProgramData\boxr\bin", "Machine")
```

#### Cross-Platform Container Execution

`boxr` provides consistent, native performance across major operating systems:

- **Linux**: Direct kernel execution via native namespaces (`CLONE_NEWUSER`, `CLONE_NEWPID`, `CLONE_NEWNET`, `CLONE_NEWNS`, `CLONE_NEWIPC`, `CLONE_NEWUTS`), cgroups v2 resource controllers, and native OverlayFS with copy-on-write trees. Zero daemon overhead and 100% rootless security by default.
- **macOS**: High-performance micro-VM container execution powered by Apple's native `Virtualization.framework` (`boxr-vz`). Unprivileged and owned by the logged-in user without running root daemons or requiring `sudo`.
- **Windows**: Native Windows container isolation for Windows container images, or transparent rootless Linux container execution via native Windows container isolation or WSL2 backend.

#### (Optional) Docker & Podman Drop-in Alias
If you would like existing `docker` or `podman` commands to transparently run with `boxr`, you can choose to configure an alias or wrapper:

- **Option A (Recommended wrapper)**: Install a standalone wrapper binary at `~/.boxr/bin/docker`:
  ```bash
  boxr alias --install
  ```
- **Option B (Shell alias)**: Add an alias to your shell profile (`~/.zshrc`, `~/.bashrc`, or `~/.config/fish/config.fish`):
  ```bash
  # Bash / Zsh
  alias docker="boxr"
  alias podman="boxr"

  # Fish
  alias docker "boxr"
  alias podman "boxr"
  ```
- **Option C (Windows PowerShell)**: Add an alias in your PowerShell profile:
  ```powershell
  Set-Alias -Name docker -Value boxr
  Set-Alias -Name podman -Value boxr
  ```
*If you already have Docker or Podman installed side-by-side or prefer explicit names, simply invoke `boxr` directly without creating any alias.*

#### Manual Build (From Source)

```bash
cargo install --path .
# Or build a release binary at target/release/boxr:
cargo build --release
```

#### Development & Git Hooks

To automatically verify and enforce code formatting before every commit:

```bash
# Configure git to use repo-provided pre-commit hooks
git config core.hooksPath .githooks
```

---

## Command Reference

### Containers & Execution

```bash
# Run hello-world
boxr run hello-world

# Run with resource constraints and rootless mode
boxr run --memory 512m --cpus 1.5 --pids-limit 100 --rm alpine /bin/echo "Resource limits enforced"

# Run with Podman-style pasta rootless network namespace isolation
boxr run --network pasta -p 8080:80 nginx:latest

# Run with zero-dependency pure-Rust user-mode network stack (usernet)
boxr run --network usernet -p 8080:80 nginx:latest

# Run with isolated loopback-only private network namespace
boxr run --network none alpine ifconfig

# Run in background with port forwarding, volumes, and auto-cleanup
boxr run -d --name web -p 8080:80 -v my-data:/data alpine /bin/sh -c "echo 'ready' > /data/status.txt; sleep 60"

# View logs (with live following, timestamps, and line tailing)
boxr logs -f -t -n 50 web

# Send Unix signals to container process (default: SIGKILL)
boxr kill -s SIGHUP web
boxr kill web

# Execute command inside running container
boxr exec web /bin/cat /data/status.txt

# Inspect container metadata
boxr inspect web

# Inspect container filesystem diff (Added, Changed, Deleted files)
boxr diff web

# View running container processes
boxr top web

# Pause and unpause container
boxr pause web
boxr unpause web

# Rename container
boxr rename web production-web

# Wait for container to exit and print exit code
boxr wait production-web

# Copy files between host and container
boxr cp web:/app/config.json ./local-config.json
boxr cp ./updated-config.json web:/app/config.json

# Dynamically update container resource limits without restarting
boxr update --memory 1g --cpus 2.0 --pids-limit 200 web

# Attach local terminal streams to running container
boxr attach web

# Stop, start, and remove
boxr stop production-web
boxr start production-web
boxr rm production-web
```

### Images, Commit & Registry Auth

```bash
# Pull image
boxr pull alpine:latest

# Build image from Dockerfile
boxr build -t my-app:v1 .

# Commit container changes into a new image
boxr commit -m "added custom configs" my-container new-app:v1

# Save image to tar archive
boxr save -o my-app.tar my-app:v1

# Load image from tar archive
boxr load -i my-app.tar

# Log in to registry
boxr login -u myuser -p mysecret

# Push image
boxr push my-app:v1

# Log out
boxr logout
```

### Volumes

```bash
# Create named volume
boxr volume create app-db

# List volumes
boxr volume ls

# Inspect volume
boxr volume inspect app-db

# Remove volume
boxr volume rm app-db
```

### Networks

```bash
# Create custom bridge network
boxr network create my-net --subnet 172.30.0.0/16

# List networks
boxr network ls

# Inspect network and attached endpoints
boxr network inspect my-net

# Connect container to network
boxr network connect my-net my-container

# Remove network
boxr network rm my-net
```

### Compose

```bash
# Start multi-container application
boxr compose -f docker-compose.yml up -d

# Check service status
boxr compose ps

# Stream logs
boxr compose logs

# Stop and remove containers and networks
boxr compose down
```

### Podman Pods & Kubernetes Workloads

```bash
# Create a multi-container pod sharing network/IPC
boxr pod create --name web-pod -p 8080:80

# List pods
boxr pod ps

# Inspect pod configuration
boxr pod inspect web-pod

# Play a Kubernetes Pod YAML directly
boxr play kube pod.yaml

# Generate a Kubernetes Pod YAML from an existing container or pod
boxr generate kube my-container

# Run a command inside a new user namespace
boxr unshare whoami

# Remove pod and member containers
boxr pod rm web-pod
```

### Daemon REST API & Background Service

```bash
# Start daemon listening on Unix domain socket (or TCP on Windows)
boxr daemon --socket ~/.boxr/boxr.sock

# Query Docker Engine API
curl --unix-socket ~/.boxr/boxr.sock http://localhost/_ping
curl --unix-socket ~/.boxr/boxr.sock http://localhost/version
curl --unix-socket ~/.boxr/boxr.sock http://localhost/containers/json

# Manage as an always-on background service with autostart on login:
boxr service install
boxr service start
boxr service status
boxr service stop
boxr service uninstall
```

### Experimental CRI endpoint (Linux)

`boxr cri --socket PATH` exposes the CRI v1 gRPC services on a Unix socket.
Version, capability-based readiness, image filesystem usage, and image list/stream/status
and pull/removal from the primary local image index are implemented; alternate image stores
are not included. Pulls use per-request credentials and verify manifests, image
configs, layer digests and uncompressed layer IDs. Schema 1 and zstd-compressed
layers are not yet supported. Removal drops all aliases but retains image data on
disk to avoid disrupting existing containers; garbage collection is not yet implemented.
Linux sandbox and container create/start/stop/remove/status/list operations use
the native runtime, persist state across server restarts, and recover pending
starts only after verifying process identity and cgroup ownership. They require
a dedicated writable cgroup v2 scope with delegated CPU, memory, and pids controllers,
unprivileged user namespaces, and `/dev/net/tun` for pod networking.
Removing a container with subordinate-UID-owned files also requires usable
subordinate UID/GID mappings.
Sandbox cgroup-parent names are scoped beneath that delegated runtime root;
explicit `/sys/fs/cgroup/...` parents must already lie within it.
Unsupported security and resource options are rejected rather than ignored.
Kubelet's default user-namespace option does not disable Boxr's rootless
isolation. Kubernetes-managed pod user namespaces (`hostUsers: false`) are not supported.
CRI containers accept kubelet's standard masked and read-only system paths;
custom system paths are rejected.
Mount SELinux relabel requests are a no-op only when the kernel reports SELinux
inactive; active SELinux relabeling is not yet supported.
Container stats report actual cgroup CPU/memory/fault counters and physical writable-layer
storage usage. Pod stats report aggregate cgroup CPU/memory counters, running container
stats, and network interface counters for live, non-host-network sandboxes; process
and I/O usage are not yet reported. Sandboxes, containers, container and pod stats, and
pod metrics support filtered streaming where applicable, with one item per response.
Container event streams report create, start, stop (including observed process exits),
and deletion with sandbox and container status snapshots. Events are live-only;
slow subscribers receive an error if their bounded queue overflows.
Runtime network configuration selects a persistent IPv4 pod CIDR for new sandboxes;
changing it requires existing networked sandboxes to be stopped. IPv6 and CIDRs
overlapping existing or reserved Boxr networks or the usernet DNS address are
rejected. The opt-in host TAP bridge supports prefixes /16 through /30 and must
be provisioned for the selected subnet separately.
Live updates support memory limits, CPU quota/period/shares, and permitted OOM
adjustments, plus combined memory and swap limits. Pod resource updates apply supported
limits to the pod cgroup and sandbox-overhead leaf; pod OOM score changes are rejected.
CRI also accepts the cgroup v2
`memory.oom.group` and `memory.swap.max` controls; omitted controls are preserved.
HugeTLB per-page-size limits are enforced when the controller is delegated; requests
fail if the corresponding control is unavailable.
CRI metric descriptors and pod metric listings expose cgroup, filesystem, process and
network counters. I/O and file descriptor samples are omitted when unavailable.
Failed multi-control updates can be
partially applied, and return errors. RuntimeConfig reports the cgroupfs driver.
ExecSync runs inside the actual container namespaces and root with its configured
identity, environment, capabilities, no-new-privileges, and seccomp filter. Output is
limited to 16 MiB per stream; excess bytes are discarded without stopping the command.
Timeouts and cancelled requests clean up their private execution cgroups.
Streaming exec supports the Kubernetes SPDY transport, including real terminal resize,
binary stdin/stdout/stderr, and v4 exit status. It uses loopback HTTP with random,
single-use URLs that expire after 60 seconds. Inbound SPDY streams are limited to
4 MiB of unread data; exceeding that limit resets the affected port-forward stream
or closes an exec/attach session rather than silently discarding input.
Attach uses the running init process's actual pipes or terminal, preserves logging,
honors `stdin_once`, and supports reattachment without replaying log history.
Its native I/O broker survives CRI server restarts and serializes live container
log reopening with writes after rotation; reopening a stopped container returns an
error. Containers created before these broker features must be recreated to use
them. WebSocket streaming is not yet supported.
Experimental SPDY port forwarding connects to TCP ports in the sandbox network
namespace. A failed connection is reported on its error stream; clients may close
the entire forwarding session when they receive that error.
The embedded rootless pod network does not automatically make pod IPs routable
from the host or other nodes. On a dedicated Linux test host, an administrator
can use `sh scripts/cri_test_bridge.sh up USER` to provision a host-only IPv4 bridge
and TAPs for `10.88.0.2` through `10.88.0.127`. Start the unprivileged CRI server
with `BOXR_CRI_HOST_TAP_PREFIX=boxrcrt` and a fresh Boxr home. Pod and host traffic
within `10.88.0.0/16` uses the bridge; off-subnet traffic still uses user-mode
networking. This test fixture does not provide multi-node networking. Stop its
containers and server before running `sh scripts/cri_test_bridge.sh down`.
This is not yet a Kubernetes-ready or CRI-conformant runtime.
Experimental CRI process checkpoint/restore uses optional CRIU, preserves actual
process memory, and defers restored application execution until `StartContainer`.
See [CRI checkpoints](docs/CRI_CHECKPOINTS.md) for prerequisites, transactional
behavior, supported namespaces, and explicit limitations.
The default socket is `/run/boxr/cri.sock`;
its parent directory must already exist, be owned by the current user, and be
inaccessible to group and others. Existing socket paths are never replaced: remove
a stale socket explicitly after stopping its owner.

### Stats & Events Monitoring

```bash
# Display live streaming container resource stats (CPU, Memory, PIDs)
boxr stats

# Snapshot stats without streaming
boxr stats --no-stream

# Stream real-time container lifecycle events (create, start, die, stop)
boxr events
```

### System & Disk Usage

```bash
# Show disk space used by containers, images, volumes, and build cache
boxr system df

# Reclaim space by removing stopped containers, unused networks, and build cache
boxr system prune

# Comprehensive prune (including all unused images and volumes)
boxr system prune --all --volumes
```

### Shell Completions & Docker/Podman Drop-in Alias

```bash
# Generate shell autocompletion script (bash, zsh, fish)
boxr completion zsh > ~/.zfunc/_boxr
boxr completion bash > /etc/bash_completion.d/boxr

# Generate shell alias command
boxr alias

# Install Docker drop-in wrapper script in ~/.boxr/bin/docker
boxr alias --install
```

---

## Performance Benchmarks: Boxr vs Podman vs Docker

Run the automated 3-way benchmark suite:

```bash
# Linux / macOS
./benchmark.sh

# Windows (PowerShell)
.\scripts\benchmark_windows.ps1
```

### Linux x86_64 Benchmark Results (`boxr v0.1.70` vs `Podman 4.9.3` vs `Docker 29.1.3`)

**Test Environment Specifications:**
- **Host**: AWS EC2 `m5.large` instance (`us-east-1`, AMI: `ami-0d6dd9e8265d48906`)
- **OS**: Ubuntu 24.04.5 LTS (Noble Numbat), Linux Kernel `7.0.0-1014-aws` (x86_64)
- **CPU**: Intel(R) Xeon(R) Platinum 8175M CPU @ 2.50GHz (2 vCPUs: 1 core, 2 threads, Skylake-SP)
- **Memory**: 8.0 GB RAM (7.6 GiB visible), 0B Swap
- **Storage**: 40 GB NVMe AWS gp3 SSD (`/dev/sda1`, rootfs mounted `ext4` with `noatime,rw`)
- **Runtimes Evaluated**: `boxr v0.1.70` (Rust, standalone static musl), `Podman 4.9.3` (Go + crun 1.14.1 + conmon 2.1.10), `Docker 29.1.3` (Go, build 29.1.3-0ubuntu3~24.04.2, containerd 1.7.12, runc 1.1.12-0ubuntu3)

| Benchmark Metric | BOXR (Rust) `v0.1.70` | PODMAN (Go) `4.9.3` | DOCKER `29.1.3` | BOXR vs PODMAN / DOCKER |
| :--- | :--- | :--- | :--- | :--- |
| **Startup Latency (Median)** | **248.3 ms** | 300.8 ms | 494.2 ms | **1.21x faster than Podman / 1.99x faster than Docker** 🚀 |
| **Startup Latency (Min)** | **239.6 ms** | 283.6 ms | 433.4 ms | **1.18x faster than Podman / 1.81x faster than Docker** 🚀 |
| **Startup Latency (Mean ± SD)** | **253.9 ± 16.0 ms** | 317.2 ± 34.1 ms | 505.3 ± 45.9 ms | **1.25x faster than Podman / 1.99x faster than Docker** 🚀 |
| **5 Concurrent Containers Spawn** | **561.2 ms** | 2107.2 ms | 1426.4 ms | **3.75x faster than Podman / 2.54x faster than Docker** ⚡ |
| **Dockerfile Build (Cold, `--no-cache`)** | **296.8 ms** | 1050.4 ms | 1635.3 ms | **3.54x faster than Podman / 5.51x faster than Docker** 🚀 |
| **Dockerfile Build (Cached, In-Memory DAG)** | **10.8 ms** | 359.7 ms | 115.8 ms | **33.30x faster than Podman / 10.72x faster than Docker** 🚀 |
| **Volume I/O (10MB Write+Read)** | **264.6 ms** | 358.8 ms | 504.0 ms | **1.36x faster than Podman / 1.90x faster than Docker** ⚡ |
| **CLI Binary Size on Disk** | **15.5 MB** (6.1M stripped) | 35.6 MB | 29.9 MB | **2.29x smaller than Podman / 1.93x smaller than Docker** 📦 |
| **Full Runtime Suite Disk Size** | **15.5 MB** (single binary) | 45.3 MB (`podman`+`crun`+`conmon`+`netavark`) | 174.5 MB (`docker`+`dockerd`+`containerd`+`runc`) | **2.91x smaller than Podman / 11.23x smaller than Docker** 📦 |
| **CLI Peak RAM Usage (RSS)** | **11.9 MB** | 38.2 MB | 28.3 MB | **3.21x less RAM than Podman / 2.38x less than Docker** ⚡ |
| **Service / Daemon Idle Memory** | **10.5 MB** | 39.0 MB | 152.0 MB | **3.71x lighter than Podman / 14.48x lighter than Docker** 🍃 |

---

### Windows Server 2022 Benchmark Results (`boxr v0.1.70` vs `Podman 5.2.5` vs `Docker 27.3.1`)

**Test Environment Specifications:**
- **Host**: AWS EC2 `m5.large` instance (`us-east-1`, AMI: `ami-0bb49139514a40253`)
- **OS**: Microsoft Windows Server 2022 Datacenter, Build `10.0.20348` (x86_64)
- **CPU**: Intel(R) Xeon(R) Platinum 8175M CPU @ 2.50GHz (2 vCPUs: 1 core, 2 threads)
- **Memory**: 8.0 GB RAM (7892 MB visible)
- **Storage**: 40 GB NVMe AWS gp3 SSD (`C:`, NTFS format)
- **Runtimes Evaluated**: `boxr v0.1.70` (Rust Windows standalone x86_64), `Podman 5.2.5` (Go Windows remote CLI), `Docker 27.3.1` (Go Windows CLI client, build `ce12230`)

| Benchmark Metric | BOXR (Rust) `v0.1.70` | PODMAN (Go) `v5.2.5` | DOCKER `v27.3.1` | BOXR vs PODMAN / DOCKER |
| :--- | :--- | :--- | :--- | :--- |
| **CLI Peak RAM Usage (RSS)** | **9.4 MB** | 24.7 MB | 16.6 MB | **2.63x less RAM than Podman / 1.77x less than Docker** ⚡ |
| **CLI Binary Size on Disk** | **14.8 MB** (6.1M stripped) | 44.6 MB | 37.7 MB | **3.01x smaller than Podman / 2.55x smaller than Docker** 📦 |
| **CLI Startup Latency (Median)** | **14.6 ms** | 135.5 ms | 33.5 ms | **9.28x faster than Podman / 2.29x faster than Docker** 🚀 |
| **CLI Startup Latency (Min)** | **14.3 ms** | 126.7 ms | 31.6 ms | **8.86x faster than Podman / 2.21x faster than Docker** 🚀 |
| **CLI Startup Latency (Mean ± SD)** | **16.0 ± 4.0 ms** | 134.5 ± 4.4 ms | 32.9 ± 1.1 ms | **8.41x faster than Podman / 2.06x faster than Docker** 🚀 |
| **Command Execution Latency (`--help` Median)** | **13.4 ms** | 129.7 ms | 48.7 ms | **9.68x faster than Podman / 3.63x faster than Docker** ⚡ |
| **Command Execution Latency (`--help` Min)** | **12.8 ms** | 119.8 ms | 45.9 ms | **9.36x faster than Podman / 3.59x faster than Docker** ⚡ |

### Benchmark Analysis
- **Zero-Dependency Single Binary Footprint**: `boxr` packages the CLI, OCI runtime, rootless user-namespace trampoline, image builder, compose orchestrator, and user-mode network stack (`usernet`) into a single **15.5 MB** binary (**6.1 MB** stripped). By comparison, Podman requires **45.3 MB** across `podman`, `conmon`, `crun`, `netavark`, `aardvark-dns`, `pasta`, `fuse-overlayfs`, and `catatonit`, while Docker requires **174.5 MB** across `docker`, `dockerd`, `containerd`, `containerd-shim-runc-v2`, and `runc` (**11.23x larger** on Linux; **2.1 GB** on macOS Docker Desktop).
- **Sub-15ms In-Memory Cached Builds**: With the in-memory layer cache registry and fast-path layer digest trees, cached `Dockerfile` builds complete in just **10.8 ms** — **33.3x faster than Podman** (359.7 ms) and **10.7x faster than Docker** (115.8 ms).
- **Minimal Memory Overhead**: `boxr` consumes **11.9 MB** peak CLI RSS (**3.21x less** than Podman's Go runtime at 38.2 MB and **2.38x less** than Docker CLI at 28.3 MB). In background API service mode, `boxr daemon` idles at **10.5 MB** vs **39.0 MB** for `podman system service` and **152.0 MB** for `dockerd` + `containerd` (**14.48x lighter**).
- **Cold Build & Container Execution Speed**: `boxr` executes cold multi-step `Dockerfile` builds in **296.8 ms** — **3.54x faster** than Podman (`buildah`, 1050.4 ms) and **5.51x faster** than Docker (`1635.3 ms`). For single-container startup (`run --rm alpine /bin/echo test`), `boxr` runs in **248.3 ms** (**1.21x faster than Podman** and **1.99x faster than Docker**).
- **Windows Server 2022 & WSL2 Native Performance**: `boxr` demonstrates ultra-low startup overhead on Windows x86_64 (**14.6 ms** median CLI startup vs **135.5 ms** for Podman and **33.5 ms** for Docker — **9.28x faster** and **2.29x faster**), while consuming only **9.4 MB** peak RAM (**2.63x less** than Podman and **1.77x less** than Docker) with transparent WSL2 engine execution for Linux OCI containers.

---

## Testing

Run the verification and conformance suites:

```bash
# 1. 600+ Rust unit, integration, and regression tests
cargo test -- --test-threads=1

# 2. Podman P0 CLI audit (14/14) & black-box E2E gate
./scripts/run_podman_blackbox_e2e.sh

# 3. Upstream Podman BATS conformance (all 77/77 upstream suites passing)
./scripts/run_podman_bats_all_upstream.sh

# 4. Upstream Podman Ginkgo E2E conformance (all 141/141 portable suites passing)
PODMAN_E2E_STRICT=1 ./scripts/run_podman_e2e_conformance.sh

# 5. Upstream Podman Compose conformance (all 14/14 scenario suites passing)
./scripts/run_podman_compose_conformance.sh

# 6. Upstream Podman REST API v2 conformance (28 .at bash suites + 15 Python suites passing)
./scripts/run_podman_apiv2_conformance.sh

# 7. Upstream Podman Python Docker (docker-py) conformance (all 9/9 suites passing)
./scripts/run_podman_python_conformance.sh

# 8. Upstream Podman Farm BATS conformance (test/farm/001-farm.bats passing)
bats tests/podman_upstream/farm/001-farm.bats
```

### Test Coverage Highlights
- **77/77 Upstream Podman BATS Suites**: 100% pass rate across all 77 vendored upstream `test/system/*.bats` suites (images, build, rootless userns/ipcns/netns, cgroups, SELinux, healthchecks, quadlet, systemd socket activation, pods, kube play, compose, checkpoint/restore, and Cobra shell completions).
- **141/141 Portable Upstream Podman Ginkgo E2E Suites**: Verified against all 141 portable upstream `test/e2e/*_test.go` suites covering container create/run/lifecycle, exec, logs, cp, events, inspect, namespaces, cgroups/resources, networking (`pasta`/`usernet`/`aardvark`), pods, `play kube`, quadlet, systemd, images, manifests, OCI artifacts, `farm`, and `image trust`.
- **14/14 Upstream Podman Compose Suites**: Full multi-container orchestration verified across all 14 `test/compose/*` scenarios (`env_and_volume`, `etc_hosts`, `mount_and_label`, `port_map_diff_port`, `simple_port_map`, `two_networks`, `uptwice`, `cdi_device`, `config_Map`, `slirp4netns_opts`, `test_21799`, `ulimits`, etc.).
- **28 `.at` + 15 Python Upstream REST API v2 Suites & 9 Python Docker (`docker-py`) Suites**: Complete Libpod v5 and Docker Engine REST API compatibility verified against `test/apiv2/` and `test/python/docker/`.
- **1/1 Upstream Farm BATS Suite**: Multi-node build farm (`001-farm.bats`, 7/7 tests) verified end-to-end.
- **325/325 Docker CLI Options & 14/14 Podman P0 Audit**: 100% option-level parity with Docker and Podman CLI surfaces (`docker_parity_test`, `podman_parity_audit.py`).
- **600+ Rust Unit, Integration & Regression Tests**:
  - **OCI Image References**: Positive canonical specs, custom registries/ports, tags with symbols, sha256 digest pins, and negative/malformed inputs.
  - **Dockerfile & Multi-Stage**: Named stages (`AS builder`), multi-stage artifact extraction (`COPY --from=`), `.dockerignore` negation (`!exception`) and globbing, line continuations, and malformed instruction detection.
  - **Compose Orchestrator**: Multi-service dependency graphs, circular dependency detection (`A -> B -> A`, `A -> B -> C -> A`), and undefined dependency validation.
  - **Volumes & Networking**: Host bind mounts, read-only modes, collision rejection, default `boxr0` bridge deletion protection, IPAM sequence allocation, and invalid port boundary checks.
  - **Security & Cgroups**: Custom Base64 roundtrip fuzzing across all byte lengths, default seccomp critical syscall blocking, cgroups memory unit multipliers, and Unix signal matrix.

## Sponsors

<a href="https://sentry.io/"><img src="assets/sentry-wordmark.svg" alt="Sentry" height="36"></a>

boxr is supported by a [Sentry](https://sentry.io/) for Good sponsored account, approved in December 2026. Thank you to Sentry for supporting open source projects.

### Optional error reporting

Sentry reporting is off by default, and boxr does not bundle a DSN. To opt in,
set `BOXR_SENTRY_DSN` to your Sentry project DSN. An unset, empty, or invalid
DSN disables reporting. Only panics and top-level errors are reported; there is
no tracing, performance monitoring, or replay.

Events contain a generic error or panic label, the boxr release, and the OS.
Before sending, boxr discards error details, paths, environment values,
container and image names, usernames, hostnames, stack traces, breadcrumbs,
and other event data. Sentry's default PII collection is disabled. Your Sentry
server can still see the connection's IP address.

To send one diagnostic event and exit without running a command:

```bash
BOXR_SENTRY_DSN="https://YOUR_KEY@YOUR_SENTRY_HOST/PROJECT_ID" BOXR_SENTRY_TEST_EVENT=1 boxr
```

The diagnostic flag has no effect unless the DSN is valid.

## Contributing

Contributions are welcome! Please see [CONTRIBUTING.md](CONTRIBUTING.md) for architectural invariants, coding conventions, development setup, and pull request guidelines.

## License

This project is licensed under the [MIT License](LICENSE).
