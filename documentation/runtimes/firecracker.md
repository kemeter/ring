# Firecracker

A minimal KVM-backed **micro-VM**, the technology behind AWS Lambda. A tiny device model (virtio-net, virtio-block, virtio-vsock, a serial console) and a ~1 s boot. Status: **experimental**.

## Prerequisites

1. **The `firecracker` binary** in `$PATH` and **KVM enabled**:

   ```bash
   ls -l /dev/kvm                    # must exist and be accessible
   firecracker --version
   ```

2. **A kernel and a rootfs** on the host. Firecracker boots an uncompressed kernel (`vmlinux`) plus an ext4 rootfs directly, with **no image pull**.

   ```bash
   # example assets from the Firecracker CI bucket
   ARCH=x86_64
   BASE=https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.10/$ARCH
   curl -sSL -o /var/lib/ring/firecracker/vmlinux        "$BASE/vmlinux-6.1.102"
   curl -sSL -o /var/lib/ring/firecracker/rootfs.ext4    "$BASE/ubuntu-22.04.ext4"
   ```

3. **`CAP_NET_ADMIN` on `ring`.** Unlike Cloud Hypervisor, Firecracker expects the host TAP to already exist, so Ring creates and deletes it itself:

   ```bash
   sudo setcap cap_net_admin+ep $(command -v ring)
   ```

   The capability goes on the **Ring binary**, not on `firecracker`. This runtime allocates a TAP for *every* microVM, not just those publishing `ports` (Cloud Hypervisor only creates one when ports are declared), so without the capability no Firecracker deployment boots at all — each fails with `could not create tap '…': operation not permitted`. `setcap` does not survive a rebuild or upgrade, so re-run it after replacing the binary.

4. **`mke2fs`**, to build the disk a microVM gets its network, environment and mounts from, and the writable layer of a squashfs image: `apt install e2fsprogs` / `dnf install e2fsprogs`. It has to be on the `$PATH` of the Ring server; some distributions keep it in `/usr/sbin`.

5. **`ring-agent` inside the guest image** (only if you use `health_checks: [{ type: command, ... }]`). See [Command health checks](#command-health-checks) below.

## Enable it

```toml
[server.runtime.firecracker]
enabled = true
kernel_path = "/var/lib/ring/firecracker/vmlinux"
# socket_dir = "/var/lib/ring/firecracker/sockets"   # default
```

## Deploy

```yaml
# app.yaml
deployments:
  app:
    name: app
    namespace: production
    runtime: firecracker
    image: "/var/lib/ring/firecracker/rootfs.ext4"   # a host rootfs file, not a registry ref
    replicas: 1
    ports:
      - { published: 8080, target: 80 }
    resources:
      limits:
        cpu: "1"
        memory: "512Mi"
```

```bash
ring apply -f app.yaml
```

What Ring does: copies the rootfs per instance (or, for a squashfs image, adds a writable layer over it — see [Squashfs images](#squashfs-images)), spawns a `firecracker` process, drives its REST API to set the kernel / rootfs / network / machine config, then boots. Networking is a Ring-owned TAP (a /30 subnet per VM) with `socat` host-port forwarding; outbound NAT lets guests reach external networks. A guest cannot reach another guest, the host or the host's private networks: see [Guest isolation](/documentation/runtimes/cloud-hypervisor#guest-isolation), which both runtimes share.

Before any of that, the deployment's memory ask is admitted against the host's available memory. A microVM reserves its whole RAM at boot, so an over-ask would otherwise die on an opaque allocation failure — and only after a full rootfs copy. The check reads `resources.requests.memory`, falling back to `resources.limits.memory`; a deployment declaring neither is not gated. A refusal backs off with the `insufficient_resources` reason and is checked again within the restart policy's `base`, since memory gets freed, without counting as a restart; each retry is checked again before any rootfs copy or VM spawn.

## Logging in (cloud-init)

A stock cloud image has no password: cloud-init creates its users at first boot. Give the guest a hostname, SSH keys for its default user, extra users and a cloud-config of your own with `config.cloud_init`, and publish port 22 to reach it. A stock cloud-init only reads a vfat seed: set `cidata_format = "vfat"` under `[server.runtime.firecracker]` when the guest kernel has vfat. A squashfs image boots without cloud-init, so `cloud_init` is refused there. See [`cloud_init`](/documentation/reference/manifest#cloud_init-log-in-to-a-vm).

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

Each instance boots on a private copy of `image`, removed with the instance. To keep what the guest writes across crashes, redeploys and a scale to zero, set `config.boot_volume`: the VM boots on that `block` volume of its namespace, which its first boot fills with a copy of `image`. The image must be ext4: a squashfs is read-only and is refused.

```yaml
image: /var/lib/ring/images/debian.ext4
config:
  boot_volume: db-root
```

One VM uses the volume at a time, so the deployment keeps one replica and is recreated rather than rolled on a redeploy. See [`boot_volume`](/documentation/reference/manifest#boot_volume-keep-a-vms-disk).

## Squashfs images

An ext4 image is copied in full for every microVM: ten replicas of a 300 MB image take 3 GB of disk, and each copy is made before its VM boots. A **squashfs** image is shared instead. Ring attaches it read-only to every microVM of the deployment and gives each one its own writable ext4 layer, stacked over it with overlayfs. The layer is sparse, so it only takes the space the guest actually writes to it, and it is removed with its instance.

Ring recognises a squashfs by its content, not its name: point `image:` at one and nothing else changes in the manifest.

```bash
curl -sSL -o /var/lib/ring/firecracker/rootfs.squashfs "$BASE/ubuntu-22.04.squashfs"
```

The layers are stacked inside the guest by `ring-init`, a small static binary Ring boots as the microVM's initramfs before handing over to the image's own `/sbin/init`. Install it on the host once, from the release assets (`ring-init-<version>-x86_64-unknown-linux-musl.tar.gz`) or built from source:

```bash
cargo build --release --target x86_64-unknown-linux-musl -p ring-init
sudo install -m 0755 target/x86_64-unknown-linux-musl/release/ring-init /var/lib/ring/firecracker/ring-init
```

```toml
[server.runtime.firecracker]
enabled = true
init_path = "/var/lib/ring/firecracker/ring-init"   # default: $RING_CONFIG_DIR/firecracker/ring-init
overlay_size_mib = 1024                             # the most a VM can write, sparse on disk
```

What the image and kernel need:

- The kernel must support squashfs (with the image's compression), overlayfs, ext4 and devtmpfs. The CI kernel above does; erofs, for instance, is not in it.
- The image needs nothing from Ring: no cloud-init and no init script. Ring passes the devices on the kernel command line (`ring.lower=/dev/vda ring.upper=/dev/vdb`), so the squashfs is `/dev/vda`, the layer `/dev/vdb`, and volumes start at `/dev/vdc`.
- ring-init also applies the deployment's `environment` and `volumes`, which cloud-init does for an ext4 image. They reach it on a small read-only disk named by `ring.config=` (not on the kernel command line, which any user of the guest can read). The environment is written where cloud-init writes it: `/etc/ring/env` (mode 0600), applied through a drop-in to the systemd services of `config.environment_units`, and `/etc/profile.d/ring-env.sh`, which loads that file into shells that may read it and holds no value itself. The volumes are mounted before the image's init starts.
- What a guest writes lives in its layer only, and is gone when the instance is replaced, as with an ext4 copy. Use a named volume for data that must survive.

`ring doctor` warns when ring-init is missing or not executable, and when the configured kernel lacks squashfs, overlayfs or devtmpfs. These are warnings rather than failures, since a host running ext4 images needs none of it.

If ring-init cannot assemble the root, it prints the reason on the console (`ring-init: …`) and the microVM stops; `ring deployment logs` shows it.

## Logs

The guest serial console (kernel, init, and anything the workload writes to the console) is persisted per instance and readable with the standard commands, same as every other runtime:

```bash
ring deployment logs <deployment-id>            # whole console
ring deployment logs <deployment-id> --tail 50  # last 50 lines
ring deployment logs <deployment-id> --follow   # stream as the guest writes
```

Console logs are rotated once they cross `max_console_log_bytes` (10 MiB by default; see [config reference](/documentation/reference/config-toml)). Because Firecracker holds the log open by inode (it's the VM process' stdout), rotation is done by **copy-truncate**: the content is copied to `<id>.console.log.1` and the live file is truncated in place, so the VM keeps writing to the same path without a sparse hole. `ring deployment logs` reads back through the rotated backups.

## Metrics

Per-instance CPU, memory, network, disk I/O, and thread counts are exposed at `GET /deployments/{id}/metrics`, the same as every other runtime. Ring reads them host-side from the `firecracker` process (`/proc/<pid>/{stat,status,io}`) and the per-VM tap counters, with no in-guest agent required. Memory `usage_percent` is reported against the deployment's memory limit; network counters read zero for deployments that publish no ports (no tap is created).

## Health checks

`tcp` and `http` probe from the host against the guest IP, with nothing needed inside the VM.

### Command health checks

`command` checks have no `docker exec` equivalent on a VM, so they run through **`ring-agent`**, a small static binary you install in the guest image. It listens on AF_VSOCK port 2375; Ring reaches it through the VM's vsock device and runs the command via `/bin/sh -c`.

Each Ring release attaches a static musl build:

```bash
TAG=$(curl -s https://api.github.com/repos/kemeter/ring/releases/latest | grep -oP '"tag_name": "\K[^"]+')
curl -L "https://github.com/kemeter/ring/releases/download/${TAG}/ring-agent-${TAG}-x86_64-unknown-linux-musl.tar.gz" \
  | tar -xz
```

Or build it yourself: `cargo build -p ring-agent --release --target x86_64-unknown-linux-musl`.

Install it into the rootfs at `/usr/local/bin/ring-agent` and start it at boot. Mounting the image on the host is the simplest route:

```bash
sudo mount -o loop rootfs.ext4 /mnt
sudo install -m 0755 ring-agent /mnt/usr/local/bin/ring-agent
sudo tee /mnt/etc/systemd/system/ring-agent.service > /dev/null <<'EOF'
[Unit]
Description=Ring in-guest agent
After=network.target

[Service]
ExecStart=/usr/local/bin/ring-agent
Restart=always

[Install]
WantedBy=multi-user.target
EOF
sudo ln -sf /etc/systemd/system/ring-agent.service \
  /mnt/etc/systemd/system/multi-user.target.wants/ring-agent.service
sudo umount /mnt
```

The symlink is what enables the unit. `sudo systemctl --root=/mnt enable ring-agent.service` does the same thing if the host's systemd is recent enough; the explicit symlink avoids depending on that.

Without root, `debugfs` from `e2fsprogs` writes into the ext4 image directly:

```bash
cat > ring-agent.service <<'EOF'
[Unit]
Description=Ring in-guest agent
After=network.target

[Service]
ExecStart=/usr/local/bin/ring-agent
Restart=always

[Install]
WantedBy=multi-user.target
EOF

debugfs -w rootfs.ext4 <<'EOF'
write ring-agent /usr/local/bin/ring-agent
sif /usr/local/bin/ring-agent mode 0100755
write ring-agent.service /etc/systemd/system/ring-agent.service
symlink /etc/systemd/system/multi-user.target.wants/ring-agent.service /etc/systemd/system/ring-agent.service
EOF
```

`write` doesn't preserve the source's mode, hence the explicit `sif`. Check the result with `debugfs -R "ls -l /usr/local/bin" rootfs.ext4`.

The same binary and unit work on Cloud Hypervisor: the guest side is plain AF_VSOCK on both runtimes, and only the host transport differs.

> **A `command` check added to a running deployment needs a VM restart.** The vsock device is attached at boot, and only when the deployment already declares such a check — Firecracker has no hot-plug path for it. Until the VM restarts, the probe cannot reach the guest. Whether it restarts on its own depends on the check's `on_failure`: `restart` heals itself once the failure threshold is reached, while `alert` and `stop` never reboot the VM. Declaring the check before the first boot avoids the situation entirely.

## Jobs (`kind: job`)

A `kind: job` deployment boots a single microVM (replicas are ignored) and is marked **`completed`** once the guest finishes. Firecracker exposes no VM-state API, so completion is signalled by the **guest rebooting**: with the default `reboot=k` kernel cmdline, a guest `reboot` is trapped by Firecracker and exits the VMM cleanly. Ring's next scheduler tick sees the process gone and finalizes the deployment.

> Your job's workload must end by issuing `reboot` (e.g. `reboot -f` once the work is done), **not** `poweroff`. A `poweroff` only halts the vCPU and leaves the Firecracker process running, so the job would never be observed as complete. Because the guest's exit code isn't surfaced, any clean reboot is treated as success.

A finished job is never rebooted, and its per-instance artifacts (socket, rootfs copy, console log) are reaped; the deployment row stays for inspection. A `firecracker` process that exits non-zero, or a worker VM that stops, counts as a failure on the [restart policy](/documentation/concepts/reconciliation#restart-policy)'s backoff curve.

## Volumes

Firecracker has no virtio-fs (the Cloud Hypervisor mechanism, which its maintainers declined on attack-surface grounds), so a volume is realised as a separate **ext4 image attached as a virtio-block device**. Ring builds the image on the host, attaches it after the root device (`/dev/vdb`, `/dev/vdc`, … in declaration order), and cloud-init in the guest mounts it at the destination (ring-init for a squashfs image).

```yaml
volumes:
  - { type: bind,   source: /srv/assets, destination: /mnt/assets, permission: ro }
  - { type: volume, source: appdata,     destination: /var/lib/app, permission: rw }
  - { type: config, source: nginx-conf, key: nginx.conf, destination: /etc/nginx/nginx.conf }
```

- **bind**: a fresh ext4 image seeded from the host source directory.
- **volume** (named): a persistent ext4 image under `<socket_dir>/volumes/<namespace>/<name>.ext4`, created once (256 MiB) and reused; it survives deployment deletion (it *is* the data).
- **config** / **secret**: a fresh ext4 image holding the rendered file, mounted read-only.

Bind and config/secret images are ephemeral and reaped when the instance stops; only named volumes persist.

> With an ext4 image, volume mounting requires **cloud-init** (and `mount`/`mkdir`) in the guest rootfs. A rootfs without cloud-init attaches the block device but won't mount it. A squashfs image needs none of it: ring-init mounts the volumes (see [Squashfs images](#squashfs-images)).

## Known gaps (experimental)

- `image:` must be a host rootfs file (ext4 or squashfs), with no registry pull.
- `command` health checks need `ring-agent` installed in the guest image, and the vsock device that carries them is attached at boot only (see [Command health checks](#command-health-checks)).
- `labels:` are stored and filterable as Ring metadata, but not applied to the VM.

## See also

- [Runtimes overview](/documentation/runtimes)
- [Cloud Hypervisor](/documentation/runtimes/cloud-hypervisor): the more complete micro-VM runtime
- [Concepts → Runtimes](/documentation/concepts/runtimes)
