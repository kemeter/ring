# Upgrade

What to change when moving from one Ring version to the next. Only the steps that need action are listed here; [`CHANGELOG.md`](CHANGELOG.md) lists every change.

## Upgrade to 0.14

### Unknown keys in request bodies

The API used to drop any key of a JSON body it did not know, at any depth: a typo such as `config.persistent_disc` was accepted and ignored. Such a body is now refused with `422`, one violation per unknown key (`code: "body.unknown_field"`, `property_path: "config.persistent_disc"`).

- Update the CLI along with the server: an older `ring apply` sends keys of its own (`files`, `interpolate`, and `namespace` on a config update).
- Scripts and integrations calling the API directly must send only the documented fields.

### Deleted deployments in listings

`GET /deployments` and `ring deployment list` no longer list `deleted` deployments unless asked: pass `status=deleted` (`--status deleted`), alongside the other statuses you want. `GET /deployments/{id}` still returns a deleted deployment until it is purged.

### Strict list filters

`GET /deployments`, `/configs`, `/secrets` and `/volumes` used to ignore a query parameter they did not know, and to accept any value: a typo such as `?namespaces=prod` listed every namespace, and `?status=runing` listed nothing. They now answer `400` (`application/problem+json`, the parameter or value in `detail`) for an unknown parameter, an empty value, an unknown `status`, `reason` or `kind`, and an `instances` other than `true` or `false`.

- Scripts that pass `instances=1` must pass `instances=true`.
- Integrations that add parameters of their own to these URLs must drop them.

### API listen address

The server used to listen on the `host` of the current context, which `ring init` set to the machine's LAN IP. It now listens on `[server] bind`, `127.0.0.1` by default, so the API is no longer reachable from other machines until you choose to expose it.

- If clients reach Ring from other machines, put a TLS reverse proxy in front of `127.0.0.1:3030` (see the [FAQ](documentation/help/faq.md#how-do-i-manage-tls)), or set `bind = "0.0.0.0"` under `[server]` (or `RING_BIND=0.0.0.0`) to keep the previous exposure.
- If the `host` of your context is your LAN IP, the CLI on the same machine no longer reaches the server: set it to `127.0.0.1`.

### Namespace security levels

A privileged container, host networking or a `bind` volume gives a deployment the host, and with it every namespace. They are now refused unless the deployment's namespace is at the `privileged` security level (see [Namespace security levels](documentation/concepts/namespace-security-levels.md)). Namespaces without a level of their own follow `[server.admission] default`, which is `baseline`.

The upgrade sets every namespace that holds such a deployment to `privileged`, so nothing stops. `ring namespace list` shows them: lower the ones that should not reach the host with `ring namespace update <namespace> --security-level baseline`. To keep the previous behavior everywhere instead, set:

```toml
[server.admission]
default = "privileged"
```

### VM images

A Cloud Hypervisor or Firecracker deployment boots on a file of the host, which any namespace could pick, down to another namespace's disk. Below the `privileged` level, a VM's `image` must now lie under the new `[server.admission] allowed_image_paths` (its real path, links resolved), kept apart from `allowed_host_paths` so an image directory is never bindable by a container. The upgrade sets to `privileged` every namespace running a VM that follows the server default, so nothing stops; a namespace whose level you set yourself keeps it, and its VMs stop starting until their images are allowed.

Keep your VM images in a directory of their own, allow it, and lower the pinned namespaces:

```toml
[server.admission]
allowed_image_paths = ["/var/lib/ring/images"]
```

```bash
ring namespace update <namespace> --security-level baseline
```

### VM network isolation

A VM with a network used to start even when Ring could not isolate it from the other guests and the host (without `CAP_NET_ADMIN`, the iptables rules failed with a warning). It is now refused with `guest_isolation_unavailable`. Run Ring with `CAP_NET_ADMIN` (see the runtime pages), or, on a development host only, set `allow_unisolated_guests = true` under `[server.runtime.cloud_hypervisor]` or `[server.runtime.firecracker]`.

### Firecracker squashfs guests

`ring-init` no longer writes environment values into the world-readable `/etc/profile.d/ring-env.sh`, and gives the environment only to the services of `config.environment_units`. Install the `ring-init` of this release in `init_path`.

### VM environment and systemd services

A VM's environment, secrets included, used to reach every systemd service of the guest through a global drop-in (`/etc/systemd/system/service.d/ring-env.conf`), unprivileged daemons included. Only the services named in `config.environment_units` get it now, and the global drop-in is removed at the next boot of a new instance (a persistent disk included). If your application runs as a systemd service and reads its configuration from the environment, list it:

```yaml
config:
  environment_units: ["app.service"]
```

### containerd named volumes

On containerd, a named volume is now a directory per namespace, `/var/lib/ring/volumes/<namespace>/<name>`, which Ring creates. It used to be `/var/lib/ring/volumes/<name>`, shared by every namespace naming it, and Ring never created it: a deployment mounting one only started once the directory was made by hand. If you made such directories, move each one under the namespace of the deployments that mount it before upgrading:

```bash
mkdir -p /var/lib/ring/volumes/<namespace>
mv /var/lib/ring/volumes/<name> /var/lib/ring/volumes/<namespace>/<name>
```

### Secret and config files

The decrypted content of `secret` and `config` volumes moves out of `/tmp/ring_configs` to a directory only Ring's user can enter (see [Mount a secret as a file](documentation/how-to/deploy-with-secrets.md#mount-a-secret-as-a-file)). Under systemd, add to the unit:

```ini
RuntimeDirectory=ring
RuntimeDirectoryMode=0700
RuntimeDirectoryPreserve=yes
```

Containers started before the upgrade still mount their files from `/tmp/ring_configs`. A config with `on_change: live` updated after the upgrade no longer reaches them: redeploy those deployments once, then delete `/tmp/ring_configs`.

## Upgrade to 0.13

The database migrates on the first start of the new server, and a 0.12 server refuses to start on a migrated database. Back up the database file before upgrading to be able to go back.

### Deployment status

A deployment's status is split into a `status` and a `failure`. `status` only says where a deployment is in its lifecycle: `pending`, `progressing`, `running`, `backing_off`, `completed`, `failed` or `deleted`. `failure` gives a `reason` and a `message` while it is backing off or failed, and is `null` otherwise.

| 0.12 status | 0.13 status | 0.13 reason |
|---|---|---|
| `creating` | `progressing` | |
| `crash_loop_back_off` | `backing_off` | `crash_loop` |
| `image_pull_back_off` | `backing_off` | `image_pull` |
| `create_container_error` | `backing_off` | `spec_rejected` |
| `config_error` | `backing_off` | `config_missing` |
| `insufficient_resources` | `backing_off` | `insufficient_resources` |
| `network_error` | `backing_off` | `network` |
| `file_system_error` | `backing_off` | `file_system` |
| `error` | `backing_off` | `error` |
| `failed` (worker) | `backing_off` | `readiness_timeout` |
| `failed` (job) | `failed` | `run_failed` |

Scripts and alerts matching a former status must match the status and the reason instead.

**API**

Before:

```
GET /deployments?status=crash_loop_back_off
```

After:

```
GET /deployments?status=backing_off&reason=crash_loop
```

**CLI**

Before:

```bash
ring deployment list --status crash_loop_back_off
```

After:

```bash
ring deployment list --status backing_off --reason crash_loop
```

**Prometheus**

`ring_unhealthy_deployments` gains a `reason` label, and the `status` label of it and of `ring_deployments_by_status` takes the new values.

Before:

```promql
ring_unhealthy_deployments{status="crash_loop_back_off"} > 0
```

After:

```promql
ring_unhealthy_deployments{status="backing_off",reason="crash_loop"} > 0
```

### Webhooks

Every payload moves to `schema_version` 2. In `deployment.status_changed`, `old_status` and `new_status` are replaced by `old` and `new`, each a `status` and a `failure`; the other fields are unchanged and left out below.

Before:

```json
{
  "schema_version": 1,
  "old_status": "running",
  "new_status": "crash_loop_back_off"
}
```

After:

```json
{
  "schema_version": 2,
  "old": { "status": "running", "failure": null },
  "new": {
    "status": "backing_off",
    "failure": { "reason": "crash_loop", "message": "Instance 3f2a9c1d4b5e exited with code 1" }
  }
}
```

A receiver can read `schema_version` to accept both formats during the upgrade.

### Restarts

- A failing worker is no longer given up after 5 restarts: it is retried without limit, at most every 5 minutes. To mark it `failed` after `max_attempts` failures as before:

  ```toml
  [server.restart]
  on_exhaustion = "fail"
  max_attempts = 5
  ```

  A deployment can set the same keys in its manifest's `restart` block.
- A worker that exits 0 is restarted instead of being left `completed`. Use `kind: job` for a process meant to run once.
- On the first scheduler tick after the upgrade, workers left `failed` or `completed` by 0.12 are started again, and every deployment that lands in `backing_off` starts with a fresh counter. Scale a permanently broken worker to zero, or delete it, before upgrading if it must stay down. A `failed` job stays failed.

### Docker networking

A Docker container is attached to its namespace's network only, no longer also to Docker's default bridge. Anything that reached a Ring container through the default bridge must go through a published port or join the namespace network instead.

### Mixed versions

A 0.13 CLI works with a 0.12 server and the other way round, except for what the older side does not know: a 0.12 server keeps its former statuses, reports no `failure` and ignores a manifest's `restart` block, and a 0.12 CLI cannot filter on `reason`. Upgrade the server first.
