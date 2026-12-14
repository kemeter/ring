# Namespace security levels

A deployment can ask for more than its own container: a privileged container, the host's network, a directory of the host. Any of these gives it the host, and with it every other namespace. A namespace's **security level** decides whether its deployments may ask for them. The levels follow Kubernetes' [Pod Security Standards](https://kubernetes.io/docs/concepts/security/pod-security-standards/).

| Level | What it refuses |
|---|---|
| `privileged` | Nothing. |
| `baseline` | `config.user.privileged: true`, `network.mode: host`, `bind` volumes, and a VM (`cloud-hypervisor`, `firecracker`) whose `image` lies outside the allowed image paths. |
| `restricted` | What `baseline` refuses, and a container running as root: `config.user.id` must be set to a user other than `0`. |

`baseline` is the default. Named volumes, configs, secrets and published `ports` are allowed at every level. A named volume is only mounted from the namespace it belongs to, whatever the level (see [volumes](/documentation/reference/manifest#volumes)).

`restricted` checks the user on the container runtimes only (Docker, Podman, containerd). A Cloud Hypervisor or Firecracker guest runs its own kernel, so its user says nothing about the host. Ring cannot read the user an image declares, so `config.user.id` is required even when the image already runs as a non-root user.

## Where a namespace gets its level

A namespace without a level of its own follows the server's default, `[server.admission] default` in [`config.toml`](/documentation/reference/config-toml#server-admission).

```toml
[server.admission]
default = "baseline"
```

An admin sets a namespace's own level, or resets it to the default:

```bash
ring namespace update production --security-level privileged
ring namespace update production --security-level default
```

The dashboard's **Namespaces** page does the same, and `ring namespace list` shows each namespace's level. Only an admin can change a level, and only from a session or a token valid for every namespace: a token limited to `tenant-a` cannot open `tenant-a` to the host.

## Host paths a platform manages

A platform that mounts storage it manages into its tenants, such as a shared filesystem with one directory per tenant, can allow those paths without making the tenants' namespaces `privileged`:

```toml
[server.admission]
allowed_host_paths = ["/mnt/zerofs"]
```

A `bind` volume whose source is one of these directories, or lies below one, is then allowed at every level.

A VM boots on a copy of a host file, private to the instance or in its `config.boot_volume`, so below `privileged` its image must come from a directory the platform controls: otherwise a deployment could boot a copy of another namespace's disk. `[server.admission] allowed_image_paths` lists those directories, and the image's real path (links resolved) must lie below one. It is kept apart from `allowed_host_paths`, so allowing an image directory never lets a container bind it.

```toml
[server.admission]
allowed_image_paths = ["/var/lib/ring/images"]
``` Any other host path is still refused. A source with `..` is always refused, and paths are compared directory by directory, so `/mnt/zerofsx` is not under `/mnt/zerofs`.

Ring compares the path as written and does not follow symbolic links. Allow only directories whose content the platform controls: a symbolic link inside one that points elsewhere on the host would be followed when the container starts.

Upgrading to the version that introduced levels pins every namespace already running a privileged container, a host-network deployment or a bind volume to `privileged`, so nothing stops. See [UPGRADE.md](https://github.com/kemeter/ring/blob/main/UPGRADE.md).

## When the level is checked

**On submission.** `ring apply` and `POST /deployments` refuse a deployment its namespace does not allow, with a `422` naming each field at fault. Nothing is stored, and a namespace that did not exist is not created.

```
$ ring apply -f agent.yaml
Processing deployment 'agent'
Unable to apply deployment 'agent': Validation failed (422)
  * volumes[0].type: a bind volume mounts a path of the host, which the baseline level of namespace 'tenant-a' does not allow; use a named volume instead
```

**Before each new instance.** When a namespace's level is lowered, its deployments keep their running instances, but none of them starts a new instance the level no longer allows. Such a deployment backs off with the reason `spec_rejected` and an `admission_denied` event. It is retried at most every 5 minutes, so raising the level again is picked up without a new `ring apply`.

## See also

- [Manifest reference: `config`](/documentation/reference/manifest#config)
- [Manifest reference: `volumes`](/documentation/reference/manifest#volumes)
- [How-to: use host network mode](/documentation/how-to/use-host-network)
