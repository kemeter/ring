# Manifest reference

The complete schema for the YAML / JSON files you pass to `ring apply -f`. Every field, what Ring expects in it, and what happens if you omit it.

A manifest has three top-level keys: `namespaces:` (optional), `configs:` (optional) and `deployments:` (required).

> **Runtime parity.** Most fields below are honored by both runtimes. A handful are Docker-only: they are declared in the manifest, accepted by the API, and either silently ignored or rejected by the Cloud Hypervisor runtime. Each affected section flags this inline; the cross-cutting list lives on [Cloud Hypervisor → Limitations](/documentation/runtimes/cloud-hypervisor#limitations-parity-with-docker).

```yaml
namespaces:
  production:
    name: production

deployments:
  api:
    name: api
    namespace: production
    runtime: docker
    image: "myapp:v1.2.3"
    replicas: 3
```

## Top level

### `namespaces:` (optional)

A map of namespace declarations. When present, Ring creates them before processing deployments. Already-existing namespaces are silently skipped. Namespaces are also auto-created the first time a deployment lands in them, so this section is purely cosmetic, useful when you want all namespaces in a manifest to be self-documenting.

```yaml
namespaces:
  production:
    name: production
  staging:
    name: staging
```

### `configs:` (optional)

A map of config declarations. When present, Ring creates them after namespaces and before deployments, so a deployment that mounts one via a [`type: config` volume](#volumes) can resolve it on first apply. An already-existing config (same `name` + `namespace`) is updated in place with the manifest's content, so editing a config and applying again reaches the server; re-applying an unchanged manifest leaves it as it was. What an update does to the deployments mounting the config is set by their [`on_change`](#on_change-when-a-config-changes). The map key is internal; Ring keys the config by its `name` + `namespace`.

```yaml
configs:
  nginx-config:
    namespace: production
    name: "nginx-config"
    data: '{"site.conf":"server { listen 80; }"}'
    # labels: "tier=frontend"   # optional
```

| Field | Type | Required | Description |
| --- | --- | --- | --- |
| `namespace` | string | yes | Namespace the config lives in. Must match the namespace of any deployment mounting it. |
| `name` | string | yes | Config name. This is what a `type: config` volume's `source` references. |
| `data` | string | conditional | JSON object mapping keys to payloads, e.g. `{"site.conf":"..."}`. A `type: config` volume's `key` selects which entry to mount. Subject to `$VAR` interpolation by default (see `interpolate`). Required unless `files` is set. |
| `files` | map | conditional | Map of `key -> path`. Each referenced file is read at apply time and its raw contents become the value for `key` in the config's JSON payload. Paths are relative to the manifest. File contents are **verbatim** by default (not interpolated). Required unless `data` is set. |
| `interpolate` | bool | no | Controls `$VAR` interpolation on this config's payload. Unset: inline `data` is interpolated, `files` contents stay verbatim. `true`: both are interpolated. `false`: the whole payload (inline + files) is verbatim. |
| `labels` | string | no | Free-form labels. |

At least one of `data` or `files` must be present; a config with neither is rejected.

#### `files:` for keeping large payloads in their own file

Inlining a big config (an Nginx site, a full `config.yaml`, an HTML error page) into `data` means hand-escaping a string-of-JSON-inside-YAML, where newlines become `\n`, quotes get doubled, and the manifest becomes unreadable. `files:` avoids that: keep the payload as a normal file next to the manifest and reference it.

```yaml
configs:
  sozune-config:
    namespace: proxy
    name: "sozune-config"
    files:
      config.yaml: ./sozune/config.yaml   # relative to this manifest
```

At apply time Ring reads `./sozune/config.yaml` verbatim and builds `data = {"config.yaml": "<file contents>"}`. The file stays a real, editable YAML file, with no escaping.

`data` and `files` can be combined to merge an inline entry with file-backed ones:

```yaml
configs:
  app-config:
    namespace: production
    name: "app-config"
    data: '{"feature.flag":"on"}'   # small inline entry
    files:
      config.yaml: ./config.yaml     # large file-backed entry
```

The two are merged into a single JSON object. Defining the **same key** in both `data` and `files` is an error, and when `files` is used a non-object `data` (anything that isn't a `{...}` JSON object) is rejected.

#### `$VAR` interpolation and file contents

By default, `$VAR` interpolation runs on inline `data` (it's a template you write by hand) but **not** on `files` contents. This matters: an Nginx site, a Prometheus rule, or a Grafana dashboard is full of literal `$host`, `$labels`, `$remote_addr`, and interpolating them would silently mangle the file (or worse, splice a host env var's value into the payload). So a referenced file ships verbatim.

The `interpolate` field overrides this per config:

| `interpolate` | inline `data` | `files` contents |
| --- | --- | --- |
| unset (default) | interpolated | verbatim |
| `true` | interpolated | interpolated |
| `false` | verbatim | verbatim |

```yaml
configs:
  nginx:
    namespace: proxy
    name: "nginx"
    files:
      site.conf: ./site.conf      # $host etc. kept verbatim

  templated:
    namespace: proxy
    name: "templated"
    interpolate: true             # opt in: $VAR substituted in the file too
    files:
      app.conf: ./app.conf
```

> A manifest carrying its own `configs:` is self-sufficient: `ring apply -f manifest.yaml` creates the configs and the deployments that reference them in one pass, with no out-of-band `ring config create` needed.

### `deployments:` (optional)

A map of deployment declarations. A manifest may carry `configs:` alone, to update configs without redeploying anything: applying a deployment always redeploys it, which a config mounted with `on_change: live` exists to avoid. The map key is internal; Ring keys the deployment by its `name` + `namespace` fields, not by the YAML key. By convention the YAML key matches the `name`.

## Deployment fields

### Required

| Field | Type | Description |
|---|---|---|
| `name` | string | Deployment name. Together with `namespace` forms the unique identity. 1 to 63 letters, digits, `_`, `.` or `-`, starting with a letter or digit (what a container name allows). |
| `namespace` | string | Namespace the deployment belongs to. Auto-created if missing, so it follows the rules of `ring namespace create`: 2 to 63 lowercase letters, digits or `-`, starting and ending with a letter or digit. |
| `runtime` | enum | `docker` (default runtime) or `cloud-hypervisor` (alpha microVM runtime). |
| `image` | string | Docker image reference (Docker runtime, e.g. `nginx:1.25`) **or** absolute path to a raw disk image (Cloud Hypervisor runtime, e.g. `/var/lib/ring/images/ubuntu-focal.raw`). The API rejects a Docker-style reference on the CH runtime up front. |

### Optional

| Field | Type | Default | Description |
|---|---|---|---|
| `kind` | enum | `worker` | `worker` (long-running) or `job` (one-shot). On CH, a job moves to `completed` when the guest powers off cleanly; the workload's exit code is not surfaced. See [how-to: run a job](/documentation/how-to/run-a-job). |
| `replicas` | integer | `1` | Number of instances. Jobs always run a single instance regardless. When `autoscale` is set, this is the starting count, not a fixed one. At most `1000`, like `autoscale.max`. `0` keeps a worker without any instance, to pause it without deleting it: `ring apply` warns about it, and the deployment gets a `zero_replicas` warning event. |
| `autoscale` | object | unset | Adjust the instance count from observed CPU. Opt-in: without it the count never changes on its own. See [autoscale](#autoscale). |
| `restart` | object | unset | How this deployment is restarted after a failure, over the server's `[server.restart]`. See [restart](#restart). |
| `command` | string list | `[]` | Override the image's entrypoint/CMD. **Docker only**, rejected at the API on the CH runtime. |
| `environment` | map | `{}` | Environment variables, either plain values or `secretRef` references. See [environment](#environment). |
| `volumes` | object list | `[]` | Volume mounts. See [volumes](#volumes). |
| `ports` | object list | `[]` | Host-port publishings. See [ports](#ports). |
| `labels` | map | `{}` | Key/value labels. **Docker only**: forwarded to Docker container labels. CH silently ignores them. |
| `resources` | object | unset | CPU / memory limits and requests. Semantics differ between runtimes. See [resources](#resources). |
| `health_checks` | object list | `[]` | TCP / HTTP / command health probes. See [health checks](#health-checks). |
| `config` | object | `{}` | Runtime config: image pull policy, registry credentials. **Container runtimes only**: every field of `config` is silently ignored on the CH runtime, since there is no image to pull. |
| `network` | object | `{ mode: bridge }` | Network mode. See [network](#network). **Docker only.** |

## `environment`

Map of environment variables passed to the container. Values come in **two forms**:

- **Plain string**: passed verbatim.
- **Secret reference**: an object `{ secretRef: <name> }` that resolves to an encrypted secret in the same namespace at deployment time.

```yaml
environment:
  LOG_LEVEL: "info"                  # plain
  DATABASE_PORT: "5432"              # plain (must be a string in YAML)
  DATABASE_PASSWORD:
    secretRef: "database-password"   # encrypted
  JWT_SECRET:
    secretRef: "jwt-secret"
```

If a `secretRef` cannot be resolved, the deployment is marked `failed` and an `error` event is emitted (`reason: SecretResolutionError`). See [how-to: deploy with secrets](/documentation/how-to/deploy-with-secrets).

### Variable interpolation

`ring apply` interpolates `$VAR` references in **string** values from your shell environment, or from a file passed with `--env-file`. This happens client-side, **before** the manifest is sent to the API:

```yaml
environment:
  IMAGE_TAG: "$IMAGE_TAG"
  DEPLOY_USER: "$USER"
```

```bash
export IMAGE_TAG="v1.2.3"
ring apply -f deployment.yaml
```

Interpolation also applies to `image`, `name`, `namespace`, and `command` arguments, anywhere a string lives in the manifest.

## `volumes`

A list of volume objects. **Four** types are supported:

| `type` | Source | Description |
|---|---|---|
| `bind` | host path | Mount a directory or file from the host into the container. Refused unless the namespace's [security level](/documentation/concepts/namespace-security-levels) is `privileged`, or the path lies under `[server.admission] allowed_host_paths`. |
| `volume` | volume name | Mount a named Docker volume (driver `local` or `nfs`). |
| `config` | config name | Mount a file rendered from a `ring config` entry in the same namespace. |
| `secret` | secret name | Mount a file rendered from a `ring secret` entry in the same namespace. Always read-only. |

### Schema

| Field | Required | Used by | Description |
|---|---|---|---|
| `type` | yes | all | `bind`, `volume`, `config`, or `secret`. |
| `source` | yes | all | Host path (bind), volume name (volume), config name (config), or secret name (secret). |
| `key` | yes for `config`, ignored otherwise | `config` only | Selects which key inside the named config to mount. A config can carry multiple key/value entries; `key` picks one. The API rejects a `config` volume without `key` (or with empty `key`). Not used for `secret`, which has a single opaque value. |
| `destination` | yes | all | Path inside the container. For `config` and `secret` volumes, this is the file path the payload will be written to. |
| `driver` | no (default `local`) | `volume` (otherwise informational) | `local` or `nfs`. Only meaningful for `volume`. |
| `permission` | no | `bind` and `volume` | `ro` or `rw`. Defaults to `rw` for `bind` and `volume`. **For `config` and `secret`, the API forces `ro`** regardless of what you write. |
| `on_change` | no (default `none`) | `config` only | What happens to the running instances when the config changes: `none`, `live` or `rollout`. See [`on_change`](#on_change-when-a-config-changes). |
| `reload_signal` | no | `config` with `on_change: live` | Signal sent to each instance's main process after a live rewrite: `SIGHUP`, `SIGUSR1` or `SIGUSR2`. |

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
    source: nginx-config            # name of an existing `ring config`
    key: site.conf                  # which entry inside the config to mount
    destination: /etc/nginx/conf.d/site.conf
    driver: local
    permission: ro

  - type: secret
    source: api-bearer-token        # name of an existing `ring secret`
    destination: /run/secrets/api-token
    driver: local
    permission: ro
```

For `config` and `secret` volumes, the `source` is the config's or secret's `name` (not its UUID), and the resource must live in the **same namespace** as the deployment. See [Cloud Hypervisor → Volumes](/documentation/runtimes/cloud-hypervisor#volumes-virtiofs) for runtime-specific lifecycle details.

For `secret` volumes specifically:
- The whole decrypted value becomes the file contents (no `key:` field).
- Containers should treat the path as read-only, since Ring forces `ro`.
- If you update the underlying `ring secret`, the running container keeps the old value until it is restarted. Trigger a redeploy to pick up the new value.

> **Wire-format vs `ring apply`.** The API DTO requires `driver` and `permission` to be present (no defaults at deserialization time). The `ring apply` CLI fills them in client-side before posting (`local` and `rw` respectively, except for `config` which becomes `ro`). If you `POST /deployments` directly with raw JSON, include both fields explicitly.

> **A writable named volume cannot be shared across replicas.** A `type: volume` mount with `permission: rw` and `replicas > 1` is rejected at validation (`deployment.volumes.shared_rw_replicas`): every replica would mount the same volume read-write with no cross-writer coordination, which silently corrupts data (e.g. a database). Either drop `replicas` to `1`, or mount the volume `ro`, since read-only sharing is allowed.

### `on_change`: when a config changes

A `config` volume chooses what an update of its config (`PUT /configs/{id}`, or `ring apply` with the config edited) does to the deployments already running:

| `on_change` | Effect | For |
|---|---|---|
| `none` (default) | Nothing. The running instances keep the content they started with; the next deployment gets the new one. | Choosing when a change goes out. |
| `rollout` | The deployment is redeployed with the same spec, as if its manifest were applied again: a rolling update when it has health checks and publishes no host port, a replacement otherwise. | Applications that read their configuration at startup, which is most of them. |
| `live` | The mounted file is rewritten under the running instances, which are neither restarted nor replaced. With `reload_signal`, Ring then sends that signal to the main process of every running instance. | Applications that watch their file (Envoy, Traefik, Vector with `--watch-config`, …) or reload on a signal (nginx on `SIGHUP`). |

```yaml
volumes:
  - type: config
    source: nginx-conf
    key: default.conf
    destination: /etc/nginx/conf.d/default.conf
    on_change: live
    reload_signal: SIGHUP
```

Things to know before choosing:

- **`live` changes every instance at once.** There is no rollout, no health check and no way back: a broken config reaches every instance an application reloads it in. `rollout` keeps the protection of a rolling update.
- **`live` rewrites the file in place**, so the instances keep seeing the same file. The rewrite is not atomic: an application reading the file at that very moment can see it partly written.
- **`live` is supported on `docker`, `podman` and `containerd`.** On `firecracker` and `cloud-hypervisor` a config reaches the guest as a disk image, which cannot change under a running VM. Use `rollout` there.
- **A change is never lost.** It is recorded with the config, and if the update request is cut short (the client hangs up, the server stops), the scheduler finishes it on its next pass.
- **Only a content change counts.** Renaming a config does not touch the deployments mounting it, which reference it by its former name.
- **`ring apply` does not redeploy twice.** When the manifest also carries the deployments mounting the config, they are redeployed by the apply itself, and the config update leaves them out of their `on_change`.
- Each action is recorded in the deployment's events: `config_reloaded` for a rewrite, `config_reload_signal` for a signal, `config_rollout` for a redeploy.

Named volumes a deployment mounts are auto-registered as first-class [volumes](/documentation/reference/api#volumes), so they are traceable and can be managed via the `/volumes` API. Anonymous volumes (from an image's `VOLUME` directive) are removed with their container; named volumes are never deleted by a deployment's deletion.

A named volume belongs to the namespace that first mounted it. On Docker and Podman, a deployment in another namespace that names the same volume is refused (`spec_rejected`, with an event naming the owning namespace), so one namespace cannot read or write another's data. A Docker volume Ring did not create is still mounted as before.

## `ports`

Host-port publishings. Each entry maps a host port to a container port:

```yaml
ports:
  - { published: 8080, target: 80 }
  - { published: 3000, target: 3000 }
  - { published: 5432, target: 5432, host_ip: 127.0.0.1 }
```

A host port is published by one deployment at a time: `ring apply` refuses a port that another active deployment already publishes, in any namespace and on any runtime, with the same protocol on an overlapping address (`0.0.0.0` overlaps every address). Redeploying the deployment that holds it is fine.

| Field | Type | Description |
|---|---|---|
| `published` | integer | Host port |
| `target` | integer | Container port |
| `host_ip` | string | Optional. Host interface to bind `published` on. Defaults to `0.0.0.0` (all interfaces). Set to `127.0.0.1` to expose the port on loopback only, which is useful for a database that should reach a local reverse proxy but stay off the public network. Must be a valid IP address or `ring apply` rejects it. |
| `protocol` | string | Optional. `tcp` (default) or `udp`. The same `published` port may be declared once for each protocol. |

Ring forwards these to Docker's `HostConfig.PortBindings` (Docker runtime) or to a `socat` forwarder (Cloud Hypervisor runtime); `host_ip` and `protocol` are honored by both runtimes. If `published` is already in use on the host, the start fails, and the conflict is surfaced as an `error` event on the deployment, not at `ring apply` time. Note that the same `published` port number is a valid, non-conflicting pair across two **different** `host_ip` values (e.g. `0.0.0.0:8080` and `127.0.0.1:8080`) or across the two **protocols** (`8080/tcp` and `8080/udp`), since both are distinct bindings to the kernel.

If you do **not** publish a port, the container is reachable only from inside its namespace. See [how-to: isolate namespaces and route traffic](/documentation/how-to/isolate-namespaces-network).

## `network`

Selects the container's network namespace.

```yaml
network:
  mode: host
```

| Field | Type | Default | Description |
|---|---|---|---|
| `mode` | enum | `bridge` | `bridge` (default) or `host`. |

**`bridge`**: the deployment is attached to a per-namespace bridge network (`ring_{namespace}`). This is the standard Docker behavior and matches what Ring did before this field existed.

**`host`**: the container shares the host's network namespace directly. It can bind to host ports without `ports:` mapping, sees real client IPs, and can use multicast / broadcast. Useful for L4/L7 reverse proxies (HAProxy, Nginx as edge), packet-capture sidecars, VPN gateways (WireGuard, Tailscale), and service-discovery agents (mDNS, Consul gossip). Refused unless the namespace's [security level](/documentation/concepts/namespace-security-levels) is `privileged`.

When `mode: host`, the API rejects the deployment if:

- `ports:` is non-empty, because host networking bypasses Docker's port bindings, so the mapping would be silently ignored. Remove `ports:` and let the container bind directly.
- `replicas: > 1`, because all replicas would compete for the same host ports.
- `runtime: cloud-hypervisor` or `runtime: firecracker`, because host mode is available only on the container runtimes (Docker, Podman). The microVM runtimes have their own network model.

See [how-to: use host network mode](/documentation/how-to/use-host-network) for the full walk-through.

## `labels`

A free-form key/value map forwarded to Docker container labels. Useful for service discovery (Traefik), monitoring (Prometheus relabel rules), or filtering (`docker ps --filter "label=key=value"`).

> **Cloud Hypervisor:** the field is parsed but **silently ignored**, since there is no equivalent of Docker container labels in the VM model.

```yaml
labels:
  app: api
  tier: backend
  version: v1.2.3
  "traefik.enable": "true"
  "traefik.http.routers.api.rule": "Host(`api.example.com`)"
```

Quote keys that contain dots, since YAML treats them as strings only when quoted.

In addition to user-supplied labels, Ring adds `ring_deployment=<deployment-id>` to every container. **Do not remove this label**: Ring uses it to discover the containers it owns. On containerd, Ring also records `ring.stop_timeout` from `config.stop_timeout`. Both names are reserved: a user label with either name is replaced by Ring's value, or dropped.

## `resources`

CPU and memory limits and requests:

```yaml
resources:
  limits:
    cpu: "500m"        # 500 millicores = 0.5 CPU
    memory: "512Mi"
  requests:
    cpu: "100m"
    memory: "128Mi"
```

| Field | Docker behavior | Cloud Hypervisor behavior |
|---|---|---|
| `limits.cpu` | Sets `HostConfig.NanoCpus` (a hard cap, CPU is throttled when exceeded). Fractional values OK (`"500m"` = 0.5 core). | Number of vCPU at boot (`max(1, floor(cpu))`). Fractional values are rounded **down** to whole vCPU, with a floor of 1. `"500m"` becomes 1 vCPU. |
| `limits.memory` | Sets `HostConfig.Memory` (a hard cap, overage triggers an OOM kill). | Sets the VM's RAM size (`max(128, bytes / 1MiB)` MiB). Allocation, not a cap: the guest OS sees exactly this much RAM. |
| `requests.cpu` | **Silently ignored.** The doc previously claimed it set Docker CPU shares; the code never sets `cpu_shares`. | **Silently ignored.** |
| `requests.memory` | Sets `HostConfig.MemoryReservation`, a soft minimum (kernel tries to keep this much available, but doesn't enforce it strictly). | **Silently ignored.** |

Both `limits` and `requests` are optional. Within each, `cpu` and `memory` are also optional.

> **Memory admission control.** Before creating a container or booting a VM, Ring checks the deployment's requested memory against the host's currently-available memory. The figure it admits against is `requests.memory` if set, otherwise `limits.memory` (and, on Cloud Hypervisor, the 256 MiB default when neither is set). If the host can't hold it, the deployment goes to `backing_off` with the reason `insufficient_resources` and an event naming the gap (`needs X MiB but only Y MiB is available`), and is checked again every few seconds since memory gets freed (a refusal is not a restart: it does not raise `restart_count` or use up `max_attempts`), instead of starting and getting OOM-killed (Docker) or failing the VM spawn opaquely (CH). Each admitted instance reserves its memory for 60 seconds, the time to actually allocate it, and later admissions subtract those reservations, so replicas started one after the other cannot all be admitted on the same free memory (`… 300 MiB reserved by instances started in the last 60s`). A deployment never holds more reservations than its `replicas`, so a crash loop does not stack them, and a start that does not get its instance running (an image still being pulled, a failed create) gives its reservation back. The check is still best-effort (workloads Ring did not start are only seen once they allocate), and it is *not* applied to CPU, since CPU overcommit is non-fatal. A deployment that declares no memory request or limit is not gated.

> **Cloud Hypervisor sizing.** When `resources` is not set on a CH deployment, the VM defaults to 1 vCPU and 256 MiB of RAM. Resizing is at-boot only; Ring does not use Cloud Hypervisor's `vm.resize` API to live-resize a running VM, so changing `resources` requires a redeploy.

> **Firecracker sizing.** Reads `limits` (falling back to `requests`): the memory becomes the microVM's RAM and the CPU becomes its vCPU count, **rounded up** to whole vCPUs (Firecracker can't allocate fractional cores) with a floor of 1. When neither is set, a microVM defaults to **1 vCPU and 512 MiB**, enough headroom to boot systemd plus a real service rather than OOMing at boot. Sizing is at-boot only; changing `resources` requires a redeploy.

### CPU values

- Millicores: `"500m"` (= 0.5 cores), `"1500m"` (= 1.5 cores)
- Whole or fractional cores: `"1"`, `"0.5"`, `"2"`

### Memory values

- Raw bytes: `"536870912"`
- IEC suffixes: `"512Mi"`, `"1Gi"`, `"2Gi"`

> **Cloud Hypervisor:** `resources.limits.cpu` becomes the VM's vCPU count (minimum 1) and `resources.limits.memory` becomes the VM's RAM (minimum 128 MiB). `requests` is ignored on the CH runtime.

## `autoscale`

Let Ring pick the instance count from observed CPU instead of holding `replicas` fixed:

```yaml
replicas: 2          # starting count
autoscale:
  min: 2
  max: 10
  target_cpu: 70     # aim for 70% CPU per instance
```

| Field | Type | Description |
|---|---|---|
| `min` | integer | Never scale below this. Must be at least 1 — scaling to zero is not supported. |
| `max` | integer | Never scale above this. Must be greater than or equal to `min`. |
| `target_cpu` | number | Average CPU percentage **per instance** to aim for, between 0 and 100 (exclusive). |

**Opt-in.** Without an `autoscale` block a deployment holds exactly `replicas` and Ring never changes it on its own. That is what lets an external controller (a CI job, a platform on top of Ring) own the count for its own deployments while Ring autoscales only what was explicitly handed to it.

`replicas` keeps meaning "what this manifest asked for" and is never rewritten by the scheduler, so re-running `ring apply` does not fight the autoscaler. On a rolling update the current capacity carries over to the new deployment, so a redeploy under load does not drop you back to the starting count.

### How it decides

- **One instance at a time.** A decision moves the count by ±1, never straight to a computed target.
- **A dead band.** CPU within 10 points of `target_cpu` counts as on-target, so ordinary jitter decides nothing.
- **Asymmetric cooldowns.** At least 60s between adding instances, 300s before removing one. Shedding capacity slowly is what stops a load that oscillates around the target from driving the count up and down with it.
- **No measurement means no decision.** If the runtime is unreachable, nothing is running yet, or the stats are stale (older than 120s), Ring holds the current count rather than scaling blind.

### Limits

> **Ring is single-node.** Autoscaling multiplies instances on **one machine**: it divides that machine's CPU more finely, it does not add capacity. It is meant to absorb spikes on a host with headroom, and to release resources when load drops. It cannot rescue a saturated host — if the machine is already at its limit, adding instances only increases contention. Size `max` against what the host can actually carry.
>
> Memory is still admitted per instance (see [resources](#resources)), so an autoscaled deployment that outgrows the host backs off with the reason `insufficient_resources` rather than taking the machine down.

Rejected combinations, reported at `ring apply` time:

- **`kind: job`** — a job runs once and exits, it has no steady-state CPU to aim at.
- **`network.mode: host` with `max` above 1** — every instance would compete for the same host ports.
- **the `containerd` runtime on a cgroup v1 host** — containerd reports CPU from cgroup v2 only, so a CPU target would be measured against a constant zero and walk the deployment down to `min`.

## `restart`

Tune how Ring restarts this deployment after a failure. Every key is optional and falls back to the server's [`[server.restart]`](/documentation/reference/config-toml#server-restart):

```yaml
restart:
  cap: 30s            # a critical worker that should come back quickly
  stable_after: 30m   # a slow starter, reset its counter later
```

| Field | Applies to | Description |
|---|---|---|
| `base` | all | Upper bound of the delay before the first retry, e.g. `10s` |
| `cap` | all | Upper bound of the delay between two retries. Must not be lower than `base`, whether `base` comes from this block or from the server |
| `stable_after` | workers | Uninterrupted running time after which the attempt counter resets, once the worker is `running` |
| `on_exhaustion` | workers | `backoff` (default) keeps retrying at `cap` forever; `fail` marks the worker `failed` once its failures exceed `max_attempts` |
| `max_attempts` | workers | Read when `on_exhaustion` is `fail` |
| `backoff_limit` | jobs | How many times a run that exited non-zero is run again. Default `0`: a failed job is not run again |

Durations take `s`, `m`, `h` and `d` units (`"90s"`, `"1h30m"`), up to `365d`. Ring rejects at `ring apply` time a block that does not parse, a `cap` below the effective `base`, an unknown key, `backoff_limit` on a worker and `on_exhaustion`, `max_attempts` or `stable_after` on a job.

A job that cannot even start (an image that cannot be pulled, a missing config, not enough memory) is retried without limit on the backoff curve: nothing ran, so nothing can be run twice. `backoff_limit` only counts runs that exited non-zero.

## `health_checks`

A list of probe definitions. Each probe runs independently with its own counter and its own failure action. Three types: `tcp`, `http`, `command`.

```yaml
health_checks:
  - type: http
    url: "http://localhost:8080/health"
    interval: "30s"
    timeout: "5s"
    threshold: 3
    on_failure: restart

  - type: tcp
    port: 5432
    interval: "10s"
    timeout: "2s"
    on_failure: alert

  - type: command
    command: "pg_isready -U postgres"
    interval: "15s"
    timeout: "3s"
    on_failure: restart
```

### Common fields

| Field | Required | Description |
|---|---|---|
| `type` | yes | `tcp`, `http`, or `command`. |
| `interval` | yes | Currently advisory (see [health checks (design) → the probe cycle](/documentation/concepts/health-checks-design#the-probe-cycle)). Only `ms` and `s` suffixes parse. |
| `timeout` | yes | Probe timeout, `ms` or `s` (`500ms`, `5s`). The checks of every instance run one after the other in the scheduler, so a deployment takes at most 16 checks whose timeouts add up to at most 60s. |
| `threshold` | no (default `3`) | Consecutive failures before `on_failure` triggers. |
| `on_failure` | yes | `restart` (recreate the instance), `stop` (delete the deployment), or `alert` (log only). |
| `readiness` | no (default `false`) | When `true`, this check gates rolling updates and (for `command` on Docker) is translated into a native `HEALTHCHECK`. See [health checks (design) → the readiness gate](/documentation/concepts/health-checks-design#the-readiness-gate). |
| `min_healthy_time` | no (default `10s`) | Anti-flap window for the readiness gate: the check must be green for this long before the parent is drained. Per-check; the scheduler takes the maximum across readiness checks. Ignored when `readiness: false`. Same syntax as `interval` / `timeout`. |
| `start_period` | no (default none) | Build/boot grace period during which readiness failures don't count. The rollout deadline (`RING_ROLLOUT_DEADLINE`) only starts *after* this window, and it is forwarded to Docker's native `HEALTHCHECK start_period`. Per-check; the scheduler takes the maximum across readiness checks. A malformed value logs a warning and is ignored. Ignored when `readiness: false`. Same syntax as `interval` / `timeout`. |

### Type-specific fields

| Type | Field | Description |
|---|---|---|
| `tcp` | `port` | TCP port inside the container/VM. Probe succeeds if the kernel accepts the SYN within `timeout`. |
| `http` | `url` | Full URL. `localhost` is rewritten to the instance's runtime-private IP. Probe succeeds on a 2xx response within `timeout`. Redirects (3xx) are not followed and count as failures. |
| `command` | `command` | Shell-tokenized command run **inside** the container via `docker exec`. **Current behavior:** the probe succeeds as soon as `docker exec` *starts the command without an API error*; the command's actual **exit code is not checked**. So a command that runs but exits non-zero will report `success`. This is a known limitation; track the [code source](https://github.com/kemeter/ring/blob/main/src/runtime/docker/health_check.rs) for the fix. |

**Cloud Hypervisor caveat:** `tcp` and `http` are supported (probes run from the host against the VM's deterministic guest IP). `command` is supported via the in-guest `ring-agent` daemon. See [Cloud Hypervisor → Health checks](/documentation/runtimes/cloud-hypervisor#health-checks).

See [how-to: configure health checks](/documentation/how-to/configure-health-checks) for tuning and recipes, and [health checks (design)](/documentation/concepts/health-checks-design) for the rolling-update interaction.

## `config`

Runtime-level configuration: image pull policy, registry credentials.

> **Container runtimes, except `boot_volume`, `cloud_init` and `environment_units`.** Every other field of `config` is consumed by the container runtimes (Docker, Podman, containerd). On Cloud Hypervisor and Firecracker there is no image to pull, and the disk image at `image:` is read from the local filesystem; `boot_volume`, `cloud_init` and `environment_units` are their only fields.

```yaml
config:
  image_pull_policy: "Always"        # "Always" or "IfNotPresent"
  server: "registry.company.com"     # private-registry hostname
  username: "registry-user"
  password: "$REGISTRY_PASSWORD"     # interpolated from shell env
```

| Field | Description |
|---|---|
| `image_pull_policy` | `Always` (default) or `IfNotPresent`. The third historical value `Never` skips the pull entirely. |
| `server` | Private-registry hostname (only for non-Docker-Hub registries). |
| `username`, `password` | Registry credentials. Sent to the runtime on `pull`. The API never returns `password`: it reads back as `null`. |
| `use_host_auth` | `true` to resolve registry credentials from the **host's** Docker config instead of inlining them. Mutually exclusive with `server`/`username`/`password`. See below. |
| `image_pull_secret` | Name of a `Secret` (same namespace) holding registry credentials as a `dockerconfigjson` payload. Resolved and decrypted server-side before the pull. Mutually exclusive with inline credentials and `use_host_auth`. See below. |
| `user.id` | Numeric UID the container runs as (forwarded to `User` in Docker config). Optional, except in a `restricted` namespace, which requires a value other than `0`. |
| `user.group` | Numeric GID. Optional. |
| `user.privileged` | Boolean. If `true`, the container is started with `HostConfig.Privileged = true`. Default `false`. Refused unless the namespace's [security level](/documentation/concepts/namespace-security-levels) is `privileged`. |
| `stop_timeout` | Seconds an instance is given to exit after the stop signal before it is killed. Default: the runtime's own (10s). Docker, Podman and containerd. See below. |
| `restart_interval` | Age after which Ring replaces an instance, one at a time, e.g. `24h` or `1h30m`. At least `5m`, at most `365d`. Workers on `docker`, `podman` and `containerd`. See below. |
| `boot_volume` | The `block` volume the VM boots on instead of a private copy of `image`, filled from `image` on the first boot and kept when the instance goes. One instance at a time. `cloud-hypervisor` and `firecracker`. See below. |
| `cloud_init` | Hostname, SSH keys, users and a cloud-config of your own for the guest. `cloud-hypervisor` and `firecracker`. See below. |
| `environment_units` | The guest's systemd services that get `environment`, e.g. `["app.service"]`. At most 32. `cloud-hypervisor` and `firecracker`. See below. |

On Docker and Podman, an image pull runs in the background. A start waits up to 2 seconds for it; a longer pull leaves the deployment `pending`, with an `image_pull_started` event, and the start goes ahead on the pass after it ends. A slow or unreachable registry therefore never holds up the other deployments. A pull still running after 10 minutes is reported as failed (`image_pull`).

The `password` field is **not** an encrypted secret; it lives in the deployment row in the database. The API never returns it. To avoid committing credentials, interpolate from the shell with `$VAR` and pass them via `ring apply --env-file`, or use `use_host_auth` to keep the secret on the host entirely.

### `stop_timeout`: time to shut down

When Ring stops an instance — a redeploy, a scale-down, a rolling update draining the old version — the runtime sends the stop signal, waits, then kills whatever is still running. The wait is 10 seconds unless you say otherwise.

```yaml
config:
  stop_timeout: 120          # seconds
```

Raise it for a workload that has real work to do on the way out. A database flushing to disk is the usual case: killed mid-shutdown, it restarts on a data directory that was not closed cleanly and has to recover first.

The value is recorded on the container when it is created, so it applies to the instances of the deployment that declares it. Changing it on a running workload takes one redeploy to reach the instances, and that first replacement still stops the old ones with their previous grace period.

Two limits are enforced at apply time:

- It must be shorter than the scheduler's apply timeout (`RING_APPLY_TIMEOUT`, 300s by default). An apply that times out is abandoned, and Ring would move on to the replacement while the old instance is still shutting down.
- It is refused on runtimes that do not carry a per-instance grace period (cloud-hypervisor, firecracker), rather than accepted and ignored.

### `boot_volume`: keep a VM's disk

A VM normally boots on a private copy of `image`, made when the instance starts and removed with it: whatever the guest wrote is gone after a crash, a redeploy or a scale to zero. With `boot_volume`, the VM boots on a `block` volume of its namespace instead, so its writes land in the volume and stay there.

```yaml
deployments:
  db:
    runtime: cloud-hypervisor
    image: /var/lib/ring/images/ubuntu-24.04.raw
    config:
      boot_volume: db-root
```

- The first boot fills the volume with a copy of `image`, grown to the volume's `size` when it declares one (`POST /volumes` with `"backend_type": "block"`). A volume no one created is registered on first use and keeps the size of the image. Later boots find the volume as the guest left it and never read `image` again.
- The volume is a file of the runtime's `socket_dir`, at `block-volumes/<namespace>/<name>.raw` (`.ext4` on Firecracker), apart from the named volumes a VM mounts. Removing an instance or the deployment leaves it in place; `DELETE /volumes/{id}` deletes it, once no VM boots on it.
- One VM uses a volume at a time. `replicas` must be `1` and `autoscale` is refused. Another deployment of the namespace booting on the same volume is refused. A redeploy replaces the running VM instead of rolling, also when it drops `boot_volume` (the old VM stops before the new one boots, a brief downtime, with a `force_replace` event naming the reason). An instance that would start while another still holds the volume waits for it (`disk_in_use`), without using up its restart attempts.
- The name is a volume name of at most 200 characters, and a volume of that name must be a `block` volume. A start waits while the volume cannot be read, rather than fill it at a size it may not have. On Firecracker `image` must be an ext4 image: a squashfs is read-only and is refused.
- Below the `privileged` [security level](/documentation/concepts/namespace-security-levels), `image` must lie under `[server.admission] allowed_image_paths`, as for any VM image.
- The environment is rewritten at every boot, so a variable removed from the manifest is removed from the guest too.
- `environment` and volumes still work: cloud-init runs at each boot from its own disk.

Refused on the container runtimes, which keep data in [volumes](#volumes).

### `cloud_init`: log in to a VM

A stock cloud image (Ubuntu, Debian, ...) has no password and no user ready to log in: cloud-init creates them at first boot from what the platform hands it. `cloud_init` says what Ring hands it, next to the environment, mounts and network it already configures.

```yaml
deployments:
  db:
    name: db
    namespace: default
    runtime: cloud-hypervisor
    image: /var/lib/ring/images/ubuntu-24.04.raw
    ports:
      - published: 2222
        target: 22
    config:
      cloud_init:
        hostname: db-1
        ssh_authorized_keys:            # for the image's default user (ubuntu, debian, ...)
          - "<your public key, as in ~/.ssh/id_ed25519.pub>"
        users:
          - name: deploy
            ssh_authorized_keys:
              - "<a public key>"
            sudo: true                  # passwordless sudo
        user_data: |
          #cloud-config
          packages: [htop]
```

| Field | Description |
|---|---|
| `hostname` | The guest's hostname: labels of letters, digits and `-`, separated by `.`. Defaults to the instance id. |
| `ssh_authorized_keys` | Public keys allowed to log in as the image's default user. One key per entry, of a type OpenSSH accepts (`ssh-ed25519`, `ssh-rsa`, `ecdsa-sha2-*`, `sk-*`). At most 64. |
| `users` | Users to create next to the default one. Each has a `name` (a Unix user name, not `root` nor `default`, cloud-init's name for the image's own user), `ssh_authorized_keys`, and `sudo: true` for passwordless sudo. Their password is locked: they log in with their keys. At most 32. |
| `user_data` | A cloud-config of your own: a first line `#cloud-config`, then a YAML mapping, at most 16 KiB, without `merge_how` or `merge_type`. It is merged after Ring's: its lists are appended to Ring's (`packages`, `runcmd`, `write_files`, `users`) and its other keys are kept only where Ring sets none. It runs as root in the guest, so it can still change what Ring set up there (rewrite `/etc/ring/env`, unmount a volume); it never reaches the host. |

- Keys are checked to be real public keys (the type they declare is the one they encode), and all the keys of a deployment add up to at most 256 KiB.
- Removing a key, a user or `sudo` revokes it at the next boot of a new instance: once per instance, before cloud-init sets the current keys and sudo rules, Ring has it remove the ones Ring gave before (they carry `ring-managed-key` at the end of their comment) and `/etc/sudoers.d/90-cloud-init-users`. Keys added by hand in the guest are left alone. A removed user's account stays, with a locked password and no Ring key.
- The guest needs cloud-init, which every standard cloud image ships. On Firecracker, set `cidata_format = "vfat"` under `[server.runtime.firecracker]` for a stock cloud-init to read the seed, and a squashfs image boots without cloud-init, so `cloud_init` is refused there.
- The settings apply at every boot of a new instance; with a [`boot_volume`](#boot_volume-keep-a-vms-disk), that is every start.
- Publish port 22 to reach the guest over SSH from the host's network.

### `environment_units`: the services that get the environment

In a VM, `environment` lands in `/etc/ring/env` (mode 0600). Root shells load it, and so do the systemd services `environment_units` names, through a drop-in `EnvironmentFile=-/etc/ring/env` in `/etc/systemd/system/<service>.d/ring-env.conf`:

```yaml
deployments:
  app:
    runtime: cloud-hypervisor
    image: /var/lib/ring/images/app.raw
    environment:
      DATABASE_PASSWORD:
        secretRef: database-password
    config:
      environment_units: ["app.service"]
```

- No other service gets the environment. A service holds it in its own environment, readable by the user it runs as, so a secret given to every service would reach the image's unprivileged daemons too.
- Each name is one systemd service, ending in `.service` (`app.service`, `worker@1.service`), of at most 253 bytes. A template (`worker@.service`) or a name ending in `-` before `.service` (`worker-.service`) is refused: systemd applies such a drop-in to every instance of the template, or to every service whose name starts with `worker-`. A service can also read `/etc/ring/env` itself with its own `EnvironmentFile=`.
- A service removed from the list loses its drop-in at the next boot of a new instance.
- With cloud-init (an ext4 image), the drop-ins are written while the guest boots, after systemd has read its units. At the end of the first boot of each instance, Ring's cloud-config has systemd reload them and restarts, if it already runs, each listed service and each one whose drop-in was removed, so none keeps the environment of the previous instance or runs without its own. A squashfs image on Firecracker gets its drop-ins from `ring-init`, before systemd starts.

### `restart_interval`: replace instances on a schedule

Some processes slowly leak memory without ever failing a health check: log shippers, monitoring agents, small proxies. They keep answering, so nothing marks them unhealthy, until the host runs short. `restart_interval` replaces their instances once they reach a given age.

```yaml
config:
  restart_interval: 24h      # also 30m, 1h30m, 2d
```

How the replacement happens:

- **One instance at a time.** Ring removes the oldest instance past the interval, and the next cycle creates its replacement. Before taking the next one, it waits until every expected instance is present and unchanged for a whole cycle, the replacement has run for its anti-flap window (10s, or the readiness checks' `min_healthy_time`), and no health check has failed since the replacement started; with readiness checks, one must also have passed since. Several replicas are never down at once; a single replica is, briefly, while its replacement starts.
- **Not a crash.** The removal goes through the same path as a failed health check, so it does not count toward `restart_count` and never leads to `CrashLoopBackOff`.
- **The age comes from the runtime**, not from Ring's own records, so restarting Ring does not reset it.
- **Never during a rolling update**, on either the deployment being replaced or its replacement, nor while the instance count is changing (a scale up or down, a crashed instance being recreated).
- Each replacement is recorded in the deployment's events with the reason `scheduled_restart`, the instance and its uptime.

It is refused below `5m`, which would be a restart loop rather than a maintenance schedule, on `kind: job`, which runs once, and on runtimes that do not report an instance's start time (cloud-hypervisor, firecracker).

### `use_host_auth`: credentials from the host

Instead of inlining `server`/`username`/`password`, a deployment can pull using the credentials the operator already configured on the host (e.g. via `docker login`). The secret then never reaches the deployment manifest, the database, or the API.

```yaml
config:
  image_pull_policy: "Always"
  use_host_auth: true        # read ~/.docker/config.json on the host
```

It is a **two-flag handshake**:

1. The **server** must authorize it by setting `use_host_registry_auth = true` under the runtime's `[server.runtime.*]` section (see [config-toml](/documentation/reference/config-toml)).
2. The **deployment** activates it with `use_host_auth: true`.

If a deployment sets `use_host_auth` on a runtime that did not authorize it, the deployment fails fast with an actionable error (no silent fallback to an anonymous pull). Combining `use_host_auth` with inline `server`/`username`/`password` is rejected at apply time.

Supported on Docker, Podman and containerd. The host config follows the standard Docker resolution (`$DOCKER_CONFIG`, then `~/.docker/config.json`), honoring `credHelpers`/`credsStore`. When the Ring daemon runs as a different user than the one who logged in (or for a Podman `containers/auth.json`), pin the file explicitly with `host_registry_config` in the server config.

### `image_pull_secret`: credentials from an encrypted Secret

The portable, declarative alternative to `use_host_auth`: store the registry credentials in an **encrypted `Secret`** (AES-256-GCM at rest) and reference it by name. The credentials never appear in the manifest, the database row, or the API response; only the secret's name does.

The Secret's value is a Docker `config.json` payload (`dockerconfigjson`), the exact format `docker login` writes. The simplest way to create it is to log in once and store the resulting file:

```bash
docker login rg.fr-par.scw.cloud
ring secret create scaleway-registry -n production \
  --value "$(cat ~/.docker/config.json)"
```

```yaml
# deployment: references the Secret by name, no credentials inline
config:
  image_pull_policy: "Always"
  image_pull_secret: "scaleway-registry"
```

> **Credential helpers.** This works when `docker login` stores the credential **inline** in `config.json` (an `"auth": "..."` entry, the common case on Linux servers). If Docker is configured with a credential helper (`credsStore`/`credHelpers`, e.g. Docker Desktop), the file holds no usable credential, because it's in the OS keychain instead. In that case either write the `auths` entry by hand, or use [`use_host_auth`](#use_host_auth-credentials-from-the-host), which resolves helpers on the host.

At deploy time the scheduler decrypts the Secret, picks the `auths` entry matching the image's registry host, and pulls with it. If the Secret is missing or has no entry for the registry, no new instance is started: the deployment backs off with `config_missing` and an `image_pull_secret_resolution_error` event (the value is never logged), and is retried until the Secret is fixed. It must reference a Secret in the **same namespace** as the deployment, and is mutually exclusive with inline `server`/`username`/`password` and with `use_host_auth`.

Supported on Docker, Podman and containerd.

## Full example

```yaml
namespaces:
  production:
    name: production

deployments:
  api:
    name: api
    namespace: production
    runtime: docker
    kind: worker
    image: "registry.company.com/myapp:v1.2.3"
    replicas: 3

    command:
      - "node"
      - "server.js"

    environment:
      NODE_ENV: "production"
      PORT: "8080"
      LOG_LEVEL: "info"
      DATABASE_URL:
        secretRef: "database-url"
      JWT_SECRET:
        secretRef: "jwt-secret"

    volumes:
      - type: bind
        source: /var/log/api
        destination: /var/log/app
        driver: local
        permission: rw

      - type: config
        source: api-config
        destination: /etc/app/config.json
        driver: local
        permission: ro

    ports:
      - { published: 8080, target: 8080 }

    labels:
      app: api
      tier: backend
      version: "v1.2.3"
      "traefik.enable": "true"
      "traefik.http.routers.api.rule": "Host(`api.example.com`)"

    resources:
      limits:
        cpu: "1"
        memory: "1Gi"
      requests:
        cpu: "200m"
        memory: "256Mi"

    health_checks:
      - type: http
        url: "http://localhost:8080/health"
        interval: "10s"
        timeout: "5s"
        threshold: 3
        on_failure: restart

    config:
      image_pull_policy: "Always"
      server: "registry.company.com"
      username: "registry-user"
      password: "$REGISTRY_PASSWORD"
```

## JSON form

The same shape, sent directly to the API:

```json
{
  "name": "api",
  "namespace": "production",
  "runtime": "docker",
  "kind": "worker",
  "image": "registry.company.com/myapp:v1.2.3",
  "replicas": 3,
  "command": ["node", "server.js"],
  "environment": {
    "NODE_ENV": "production",
    "DATABASE_URL": { "secretRef": "database-url" }
  },
  "volumes": [
    {
      "type": "bind",
      "source": "/var/log/api",
      "destination": "/var/log/app",
      "driver": "local",
      "permission": "rw"
    }
  ],
  "ports": [
    { "published": 8080, "target": 8080 }
  ],
  "labels": { "app": "api" },
  "resources": {
    "limits": { "cpu": "1", "memory": "1Gi" },
    "requests": { "cpu": "200m", "memory": "256Mi" }
  },
  "health_checks": [
    {
      "type": "http",
      "url": "http://localhost:8080/health",
      "interval": "10s",
      "timeout": "5s",
      "threshold": 3,
      "on_failure": "restart"
    }
  ],
  "config": {
    "image_pull_policy": "Always"
  }
}
```

## See also

- [CLI → ring apply](/documentation/reference/cli#ring-apply)
- [REST API → POST /deployments](/documentation/reference/api#post-deployments)
- [How-to: configure health checks](/documentation/how-to/configure-health-checks)
- [How-to: deploy with secrets](/documentation/how-to/deploy-with-secrets)
- [Health checks (design)](/documentation/concepts/health-checks-design)
