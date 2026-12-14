# Cloud Hypervisor

The Cloud Hypervisor runtime is **alpha**. It runs each deployment as a dedicated microVM with full kernel isolation, a stronger security boundary than containers, at the cost of a narrower feature set. This page walks through the setup and the gotchas.

For why you might want it instead of Docker, see [Runtimes](/documentation/concepts/runtimes).

## Prerequisites

You need all of these on the host:

1. **The `cloud-hypervisor` binary** in `$PATH`:

   ```bash
   curl -L https://github.com/cloud-hypervisor/cloud-hypervisor/releases/latest/download/cloud-hypervisor \
     -o /usr/local/bin/cloud-hypervisor
   chmod +x /usr/local/bin/cloud-hypervisor
   ```

2. **KVM enabled.** Verify with `ls -l /dev/kvm` and `sudo usermod -aG kvm $USER` if needed (log out / back in after).

3. **Network capabilities on the binary.** Cloud Hypervisor creates a TAP per VM, which needs `CAP_NET_ADMIN`:

   ```bash
   sudo setcap cap_net_admin,cap_net_raw+ep $(which cloud-hypervisor)
   getcap $(which cloud-hypervisor)
   ```

   Re-run after every CH upgrade, since `setcap` doesn't survive a new binary. `ring doctor` flags this and prints the exact command if missing.

4. **EFI firmware** at the default location:

   ```bash
   mkdir -p ~/.config/kemeter/ring/cloud-hypervisor
   curl -L https://github.com/cloud-hypervisor/rust-hypervisor-firmware/releases/latest/download/hypervisor-fw \
     -o ~/.config/kemeter/ring/cloud-hypervisor/vmlinux
   ```

   Despite the filename `vmlinux`, this is the EFI firmware, not a Linux kernel.

5. **`mke2fs`** (only with `cidata_format = "ext4"`, see below): `apt install e2fsprogs` / `dnf install e2fsprogs`. It has to be on the `$PATH` of the Ring server; some distributions keep it in `/usr/sbin`. The default vfat seed is built by Ring itself.

6. **`socat`** (only if you publish ports): `apt install socat` / `dnf install socat`.

7. **`virtiofsd`** (only if you use `volumes:`): `apt install virtiofsd`. Ring looks for it at `/usr/libexec/virtiofsd` then `/usr/lib/qemu/virtiofsd`. Override with `RING_VIRTIOFSD=/path/to/virtiofsd`.

8. **`ring-agent` inside the guest image** (only if you use `health_checks: [{ type: command, ... }]`). Each Ring release attaches a static musl build:

   ```bash
   TAG=$(curl -s https://api.github.com/repos/kemeter/ring/releases/latest | grep -oP '"tag_name": "\K[^"]+')
   curl -L "https://github.com/kemeter/ring/releases/download/${TAG}/ring-agent-${TAG}-x86_64-unknown-linux-musl.tar.gz" \
     | tar -xz
   # then copy the extracted ring-agent into the guest image at /usr/local/bin/ring-agent
   ```

   If you'd rather build it yourself: `cargo build -p ring-agent --release --target x86_64-unknown-linux-musl`. Either way, install it at `/usr/local/bin/ring-agent` in the guest and run it at boot via a systemd unit. It listens on AF_VSOCK port 2375.

   The [Firecracker page](/documentation/runtimes/firecracker#command-health-checks) has a step-by-step recipe for installing the binary and its systemd unit into a disk image; it applies unchanged here, since the guest side is plain AF_VSOCK on both runtimes.

Run `ring doctor` to verify everything is in place; it checks each item and prints the missing pieces.

## Configure Ring

Enable the Cloud Hypervisor runtime under the `[server]` table in `~/.config/kemeter/ring/config.toml` (runtimes are opt-in, so `enabled = true` is required):

```toml
[contexts.default]
current = true
host = "127.0.0.1"
api.scheme = "http"
api.port = 3030

[server.runtime.cloud_hypervisor]
enabled = true
firmware_path = "/path/to/hypervisor-fw"      # optional, defaults to ~/.config/kemeter/ring/cloud-hypervisor/vmlinux
binary_path = "/usr/local/bin/cloud-hypervisor" # optional, defaults to $PATH lookup
socket_dir = "/var/lib/ring/cloud-hypervisor/sockets"
# seccomp = "false"                            # only if VMs die with SIGSYS on boot
```

Apart from `enabled`, all fields under `server.runtime.cloud_hypervisor` are optional; the table shows the defaults Ring uses when omitted. If `enabled = true` but the `cloud-hypervisor` binary can't be found, Ring fails fast at startup.

### Seccomp escape hatch

If VMs die with `signal: 31 (SIGSYS)` and `==== Possible seccomp violation ====` in the Ring log, set `seccomp = "false"` (kill-on-violation disabled) or `seccomp = "log"` (filter active, only log violations). This happens on some recent kernels where CH's default seccomp filter doesn't whitelist a syscall the boot path needs. For production, leave `seccomp` unset unless you've actually hit the issue.

## Prepare a disk image

The CH runtime needs a bootable raw disk image with an EFI partition (required by `hypervisor-fw`).

### Fedora Cloud (quickest)

```bash
curl -LO https://archives.fedoraproject.org/pub/archive/fedora/linux/releases/36/Cloud/x86_64/images/Fedora-Cloud-Base-36-1.5.x86_64.raw.xz
xz -d Fedora-Cloud-Base-36-1.5.x86_64.raw.xz
mv Fedora-Cloud-Base-36-1.5.x86_64.raw /var/lib/ring/images/fedora-36.raw
```

### Ubuntu Focal

```bash
curl -LO https://cloud-images.ubuntu.com/focal/current/focal-server-cloudimg-amd64.img
qemu-img convert -p -f qcow2 -O raw focal-server-cloudimg-amd64.img /var/lib/ring/images/ubuntu-focal.raw
```

> Ubuntu Jammy (22.04) and Noble (24.04) have known boot issues with `hypervisor-fw`. Use Focal (20.04) for best compatibility.

## Deploy a VM

```yaml
# my-vm.yaml
deployments:
  my-app:
    name: my-app
    namespace: production
    runtime: cloud-hypervisor
    image: "/var/lib/ring/images/ubuntu-focal.raw"
    replicas: 1
    resources:
      limits:
        cpu: "2"            # → 2 vCPUs (allocation, not cap; floor 1)
        memory: "512Mi"     # → VM RAM size (minimum 128 MiB)
    health_checks:
      - type: tcp
        port: 8080
        interval: 10s
        timeout: 5s
        threshold: 3
        on_failure: restart
```

```bash
ring apply -f my-vm.yaml
```

What Ring does:

1. Creates a sparse copy of the base image for each instance
2. Spawns a `cloud-hypervisor` process with the configured firmware
3. Boots the VM via Cloud Hypervisor's HTTP API
4. Reconciles from the instance disks in `socket_dir` (no event stream from CH, so crash detection is bounded by the scheduler tick). A VM whose `cloud-hypervisor` process exits, or whose guest powers off, has ended: it is restarted on the [restart policy](/documentation/concepts/reconciliation#restart-policy)'s backoff curve, like a crashed container

## Logging in (cloud-init)

A stock cloud image has no password: cloud-init creates its users at first boot. Give the guest a hostname, SSH keys for its default user, extra users and a cloud-config of your own with `config.cloud_init`, and publish port 22 to reach it. See [`cloud_init`](/documentation/reference/manifest#cloud_init-log-in-to-a-vm).

## Where images may live

A VM boots on a file of the host. Below the `privileged` [security level](/documentation/concepts/namespace-security-levels), its real path must lie under `[server.admission] allowed_image_paths`, the directories the platform keeps images in; otherwise a deployment could boot a copy of another namespace's disk. The list is separate from `allowed_host_paths`, so an image directory never becomes one a container may bind and write to.

```toml
[server.admission]
allowed_image_paths = ["/var/lib/ring/images"]
```

## Network isolation

A VM with a network (Firecracker always, Cloud Hypervisor when it publishes ports) is isolated from the other guests, from the host and from its private networks, and cannot spoof its source address. Ring sets this up with iptables and needs `CAP_NET_ADMIN` for it. When it cannot, the VM is not started (`guest_isolation_unavailable`): a guest that reaches its neighbours is not a safe default. On a development host where Ring runs without the capability, accept running guests without isolation:

```toml
allow_unisolated_guests = true   # under this runtime's [server.runtime.*] table
```

## Boot volume

Each instance boots on a private copy of `image`, removed with the instance. To keep what the guest writes across crashes, redeploys and a scale to zero, set `config.boot_volume`: the VM boots on that `block` volume of its namespace, which its first boot fills with a copy of `image`.

```yaml
image: /var/lib/ring/images/ubuntu-24.04.raw
config:
  boot_volume: db-root
```

One VM uses the volume at a time, so the deployment keeps one replica and is recreated rather than rolled on a redeploy. See [`boot_volume`](/documentation/reference/manifest#boot_volume-keep-a-vms-disk).

## Environment variables (cloud-init)

`environment:` entries are delivered via cloud-init's NoCloud datasource. Ring builds a small disk image with the env vars and attaches it as a second drive: a FAT filesystem labelled `CIDATA`, the format stock cloud-init reads. For a guest kernel without vfat, set `cidata_format = "ext4"` under `[server.runtime.cloud_hypervisor]`; stock cloud-init ignores an ext4 seed, so the guest then needs its own way to read it. At boot, cloud-init writes:

- `/etc/ring/env`: `KEY=value` lines, mode 0600
- `/etc/profile.d/ring-env.sh`: loads `/etc/ring/env` into interactive shells that may read it (root and sudo). It holds no value itself, so a guest user without root does not see the environment, secrets included
- `/etc/systemd/system/<service>.d/ring-env.conf`: a drop-in with `EnvironmentFile=-/etc/ring/env`, for each service of [`config.environment_units`](/documentation/reference/manifest#environment_units-the-services-that-get-the-environment) only

Systemd reads its units before cloud-init writes these files, so at the end of the first boot of each instance Ring's cloud-config runs `systemctl daemon-reload`, then restarts each listed service, and each one whose drop-in was removed, if it already runs.

**Requires** a guest image with cloud-init (every standard cloud image ships it). Custom images from scratch (e.g. Buildroot) won't pick the variables up unless you add cloud-init or read `/etc/ring/env` yourself.

The disk image is regenerated on every VM start and removed on stop, so changes to `environment` are picked up the next time the deployment is re-applied.

## Volumes (virtiofs)

All three volume types work, exported from the host over a Unix socket via `virtiofsd`:

```yaml
volumes:
  - type: bind
    source: /var/lib/ring/postgres
    destination: /var/lib/postgresql/data
    driver: local
    permission: rw

  - type: volume
    source: app-data
    destination: /data
    driver: local
    permission: rw

  - type: config
    source: nginx-config
    key: nginx.conf
    destination: /etc/nginx/nginx.conf
    driver: local
    permission: ro
```

- **`bind`**: `virtiofsd --shared-dir <source>`, tagged `bind-<idx>`
- **`volume`**: Ring creates `<socket_dir>/volumes/<namespace>/<name>` on first use and persists it across restarts/deletes. Tagged `vol-<idx>`.
- **`config`**: Ring renders the config payload to `<socket_dir>/<instance>.shares/cfg-<idx>/<basename>` and shares the directory read-only. Tagged `cfg-<idx>`.

**Requires** `virtiofsd` on the host, `CONFIG_VIRTIO_FS=y` in the guest kernel (every standard cloud image has it), and cloud-init in the guest to apply the mounts at boot.

## Port mapping (socat)

```yaml
ports:
  - { published: 8080, target: 80 }
  - { published: 5432, target: 5432 }
  - { published: 5353, target: 53, protocol: udp }
```

Each entry spawns one `socat` userspace process forwarding `0.0.0.0:<published>` → `<guest_ip>:<target>`. The guest IP is in the VM's own /30 under `10.42.0.0/16` (see [Network slots](#network-slots)).

If `published` is already taken on the host, Ring **refuses to start the VM** and emits a `port_allocation_failed` event. The start is retried on the [restart policy](/documentation/concepts/reconciliation#restart-policy)'s backoff curve until the port is free.

Both `tcp` (default) and `udp` are supported via the port's `protocol` field; `socat` uses a `UDP4-LISTEN`/`UDP4` pair for UDP.

Each `socat` logs its connections, and `virtiofsd` its own messages, at debug level under the `ring::hypervisor::child_output` target: run Ring with `RUST_LOG=ring::hypervisor::child_output=debug` to see them.

### Network slots

`10.42.0.0/16` holds 16384 /30 subnets, or slots, each with its tap `ring-<slot in hex>`. A VM claims a free slot when it boots, starting from the one its instance ID hashes to, and releases it when it stops. Two VMs therefore never share a tap or an IP. The claims live under `<config dir>/net-slots`, so a restarted Ring finds the slot of every running VM again. Firecracker VMs draw from the same slots.

A slot is also skipped while its tap exists on the host. A claim left by a boot that failed is taken over once its tap has been missing for 10 minutes.

### Outbound access

The per-VM /30 lets the guest reach the host, but reaching *external* networks (package installs, `git clone`, …) needs the host to masquerade the guest subnet. Ring installs that itself — a single idempotent rule set covering `10.42.0.0/16`, so it is set up once and re-asserted for free on later boots. The operator never touches `iptables`.

This requires `CAP_NET_ADMIN` on the Ring binary (`setcap cap_net_admin+ep $(command -v ring)`). Without it the rules are skipped: the VM still boots and serves inbound traffic, but outbound calls fail to resolve. The failure is logged at warn on the first VM start.

Note that the guest network is only allocated when the deployment publishes at least one port; a VM with no `ports:` has no network at all.

### Guest isolation

A guest reaches the Internet and nothing else on the host's side. Ring drops, for traffic coming out of a guest tap:

- any destination in `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16` and `169.254.0.0/16`: the other guests, the host's private networks, and cloud metadata endpoints such as `169.254.169.254`;
- any new connection to the host itself, its gateway address included;
- a source address that is not the guest's own, so a guest cannot pose as another one.

Replies still flow: health checks and published ports, opened from the host, keep working. DNS (port 53) is allowed to any address, since a guest image often points at a resolver on the host's LAN.

The rules live in two iptables chains, `RING-GUEST-FORWARD` and `RING-GUEST-INPUT`, jumped to from the top of `FORWARD` and `INPUT` for the `ring-*` interfaces. Ring installs them with outbound NAT on the first VM start, under the same `CAP_NET_ADMIN` requirement, and refills them on every server start. The same rules apply to Firecracker guests.

## Health checks

`tcp`, `http`, `command` all work. `tcp` and `http` probe from the host against the guest IP (no agent required). `command` goes through the in-guest `ring-agent` over AF_VSOCK port 2375, so install the agent in the guest image. If the agent isn't reachable (missing from the image, or not started yet), the `command` probe fails with an explicit message naming ring-agent rather than a bare connection error.

> **A `command` check added to a running deployment needs a VM restart.** The vsock device is attached at boot, and only when the deployment already declares a `command` check — cloud-hypervisor has no hot-plug path for it. Until the VM restarts, the probe cannot reach the guest at all. The failure message names this cause alongside a missing agent, so it isn't mistaken for one.
>
> Whether the VM ever restarts on its own is up to the check's `on_failure`: `restart` heals itself once the failure threshold is reached, but `alert` and `stop` never reboot the VM, so the check stays red until you restart the deployment yourself. Declaring the `command` check before the first boot avoids the whole situation.

The readiness gate (`readiness: true`) works exactly as on Docker, since the scheduler-side drain logic is runtime-agnostic. **But there is no CH equivalent of the native Docker `HEALTHCHECK` translation**, so a `readiness: true` check gates the Ring drain but is not exposed to external proxies.

## Logs

`ring deployment logs <id>` reads from the per-instance serial console capture at `<socket_dir>/<instance>.console.log`. Kernel boot, cloud-init progress, and anything redirected to `/dev/console` end up there.

To get application logs into the stream, redirect them to `/dev/console` from inside the guest (systemd: `StandardOutput=tty TTYPath=/dev/console`).

### Rotation

Ring rotates the console log automatically. A background task sweeps the socket directory every 60 seconds and, for each `<instance>.console.log` whose size has crossed the threshold, shifts the existing backups (`.1` → `.2`, `.2` → `.3`, ...) and renames the live file to `.1`. Anything past the configured backup count is dropped.

The defaults (10 MiB per file, 3 backups kept) give roughly 40 MiB of history per VM and survive a typical noisy boot without churning. Override them in `config.toml` if you need more or less:

```toml
[runtime.cloud_hypervisor]
max_console_log_bytes = 10485760    # 10 MiB; set to 0 to disable rotation
max_console_log_backups = 3
```

`ring deployment logs` reads through every backup so `--tail N` keeps working across rotation boundaries. `--follow` attaches to the live file; if a rotation happens during a follow session, the stream resets to the new file (no missed lines, the prior content is already streamed).

Rotated files are cleaned up with the rest of the instance artifacts when a VM stops.

### Log levels

Each line is tagged with a best-effort level (`error`, `warning`, `info`, `debug`, `unknown`) when you request the structured API response (`GET /deployments/{id}/logs` returns JSON; the CLI rendering currently shows the message body only). The classifier recognises:

- **Kernel**: the `<N>` syslog priority prefix (`<0>`..`<3>` → error, `<4>` → warning, `<5>`/`<6>` → info, `<7>` → debug) and crash markers (`BUG:`, `Oops:`, `Kernel panic`).
- **cloud-init / systemd**: uppercase level words (`ERROR`, `CRITICAL`, `WARNING`, `WARN`, `NOTICE`, `INFO`, `DEBUG`) as they appear in the journal stream piped to the console.
- **Web apps & boot firmware**: bracketed markers in either case (`[error]` / `[ERROR]`, `[warning]` / `[WARN]`, `[notice]` / `[NOTICE]`, `[info]` / `[INFO]`, `[DEBUG]`, `info:`). `hypervisor-fw`'s own boot lines (`[INFO] Page tables setup`) fall under this rule.

Anything that doesn't match falls back to `unknown`.

## Limitations (parity with Docker)

This is the canonical parity table. Other pages link here rather than restate it.

| Feature | Status on Cloud Hypervisor |
|---|---|
| `tcp` / `http` health checks | **Supported.** Probes from the host against the VM's deterministic guest IP |
| `command` health checks | **Supported** via in-guest `ring-agent` over AF_VSOCK port 2375. Requires the agent in the guest image. |
| Custom `command: [...]` field | **Rejected at the API**, since the VM boots whatever its image is configured to run |
| Docker image references | **Rejected at the API**: `image:` must be an absolute path to a raw disk image |
| `labels:` | **Stored and usable.** Not applied to the VM (no container-label equivalent), but persisted as Ring metadata (shown in `inspect` and filterable with `ring deployment list --label key=value`), same as Docker |
| `resources.limits.cpu` | Honored as **allocation, not cap**: rounded down to whole vCPU, floor 1 (`"500m"` → 1 vCPU) |
| `resources.limits.memory` | Honored as **allocation, not cap**: VM RAM size, minimum 128 MiB |
| `resources.requests.*` | Not used to **size** the VM (that comes from `limits`); a **warning event** is recorded at create so it isn't silent. `requests.memory` is still read for host-memory admission control, where it takes precedence over `limits.memory` |
| `config.image_pull_policy` / `server` / `username` / `password` | Ignored (no image to pull); a **warning event** is recorded at create |
| `config.user` (privileged / id / group) | Ignored; a **warning event** is recorded at create |
| `kind: job` | **Supported, coarser signal.** Clean guest shutdown → `completed`; a `cloud-hypervisor` process that exits non-zero → a failed run. CH does not expose the workload's exit code, so Ring sees VM state only. The finished VM's artifacts are reaped. |
| Inter-VM networking | Each VM is isolated, with no shared bridge and no DNS between siblings. A guest cannot reach another guest, even through its published ports on the host's private addresses (see [Guest isolation](#guest-isolation)) |
| Environment variables | **Supported** via cloud-init NoCloud (requires cloud-init in guest) |
| Volumes (bind / volume / config) | **Supported** via virtio-fs (requires `virtiofsd` + `CONFIG_VIRTIO_FS=y` guest kernel) |
| Port mapping | **Supported** via `socat` userspace forwarders, for both `tcp` and `udp` |
| Deployment logs | **Supported** via serial console with size-based rotation (10 MiB × 3 backups by default, configurable) |
| Deployment metrics | **Supported.** CPU% and memory from `/proc/<vmm-pid>/{stat,status}`, network from `/sys/class/net/<tap>/statistics/*` (swapped host↔guest), threads from `/proc/<vmm-pid>/status`. Disk I/O reads `/proc/<vmm-pid>/io` when accessible but reports zeros on hardened hosts: CH clears `PR_SET_DUMPABLE` and `kernel.yama.ptrace_scope >= 1` then denies even the parent. PID `limit` reports as 0 (CH has no equivalent of cgroup `pids.max`) |
| Runtime event stream | None. CH has no live event stream; crash detection is tick-bound |
| Container DNS aliases between replicas | Not applicable, since there is no shared bridge and no DNS |

## See also

- [Runtimes](/documentation/concepts/runtimes): Docker vs CH trade-offs
- [Architecture](/documentation/concepts/architecture): where the runtime adapter sits
- [Manifest reference](/documentation/reference/manifest): per-field per-runtime behavior
