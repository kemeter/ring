# REST API reference

Ring is API-driven. Every CLI command is a thin client over this REST API; anything the CLI can do, you can do over HTTP.

## Base URL

```
http://localhost:3030
```

The bind address and port are configurable per-context in `config.toml`.

## OpenAPI

The server describes this API as an [OpenAPI 3.1](https://spec.openapis.org/oas/v3.1.0) document, built from the same declarations as its routes:

```bash
curl http://localhost:3030/openapi.json
```

It needs no token. Load it into Swagger UI, Postman or a client generator. The copy in the repository, [`openapi.json`](openapi.json), is that of the current source.

## Authentication

All requests except `POST /login`, `GET /healthz`, `GET /metrics` and `GET /openapi.json` require a Bearer token.

```bash
curl -H "Authorization: Bearer $TOKEN" http://localhost:3030/deployments
```

There is a single token format and a single auth path. The Bearer token is either a **login session** (from `POST /login`) or a **scoped API token / PAT** (from `ring token create`). Both are rows in the same `token` table, both are `ring_pat_…` values hashed at rest, and both travel in the same `Authorization: Bearer` header. The two are distinguished by a `kind` column (`session` vs `pat`), not by their name. A login session is a token of kind `session` scoped `admin` (full access) with no namespace restriction; a PAT is limited to its scopes and namespaces (see [Tokens](#tokens)). Sessions do not appear in the token list, cannot be managed by id, and are revoked with `POST /logout`.

### Get a token

```
POST /login
Content-Type: application/json

{
  "username": "admin",
  "password": "changeme"
}
```

**Response:**

```json
{
  "token": "ring_pat_3f9a…"
}
```

Every login mints a **new** session token (they are not shared across logins), so the value differs each time. The clear token is returned once and only its SHA-256 hash is stored. The CLI saves it in `~/.config/kemeter/ring/auth.json` after `ring login`. The session has no expiry; it lives until revoked with `POST /logout`.

**Errors** (all in `application/problem+json`):

- `401 Unauthorized`: `{"title": "Unauthorized", "detail": "invalid credentials"}` for both unknown username and wrong password.
- `500 Internal Server Error`: session persistence or credential verification failure.

### Log out

```
POST /logout
Authorization: Bearer <token>
```

Revokes the token presented in the `Authorization` header; a caller can only revoke the credential it is currently holding. Always returns `204 No Content`, whether or not the token existed (it never reveals token state). After logout the token is rejected with `401`. This works for any token, but is primarily how a login session is ended; to revoke a PAT, use `DELETE /tokens/{id}` or `ring token revoke`.

## CORS

If `cors_origins` is configured in `config.toml`, the API serves the listed origins with `GET`, `POST`, `PUT`, `DELETE`, `OPTIONS` and the headers `Authorization`, `Content-Type`, `Accept`. Browser clients require this to be set explicitly.

## Timeouts

Most endpoints are wrapped in a 10-second timeout, returning `408 Request Timeout` if the handler runs longer. The streaming endpoints `GET /deployments/{id}/logs` (used with `?follow=true`) and `GET /deployments/{id}/exec` are mounted in a separate router with **no** timeout, so SSE and WebSocket connections can stay open indefinitely.

## Validation errors

Endpoints that accept a JSON body validate it before applying any side effect. If the body is structurally valid (parses as JSON, matches the expected shape) but contains values that violate Ring's rules, the response is `422 Unprocessable Entity` in [RFC 7807 `application/problem+json`](https://datatracker.ietf.org/doc/html/rfc7807):

```
HTTP/1.1 422 Unprocessable Entity
Content-Type: application/problem+json

{
  "type": "about:blank",
  "title": "Validation failed",
  "status": 422,
  "detail": "username: must be 2 to 50 characters\npassword: must be 8 to 128 characters",
  "violations": [
    { "property_path": "username", "message": "must be 2 to 50 characters", "code": "user.username.length" },
    { "property_path": "password", "message": "must be 8 to 128 characters", "code": "user.password.length" }
  ]
}
```

Key points for clients:

- **All violations are reported.** Every rule that applies to the input is evaluated; the response lists every failure in one shot rather than stopping at the first. A single field can produce multiple violations (e.g. `username: "@"` trips both length and format).
- **Stable `code` slugs.** `user.username.length`, `user.username.format`, `user.password.length`, etc. Branch on `code` rather than parsing `message`, which is human text and may change for clarity.
- **`detail`** mirrors what a CLI tool prints: one line per violation, `<property_path>: <message>`. Useful for logging without parsing the structured `violations` array.
- A body of the wrong shape (missing field, wrong type, unknown enum value) is also a `422`, with a single violation whose `property_path` names the field (`config.user.id`, `volumes[0].type`) and whose `code` is `body.required` or `body.invalid`.
- **Unknown keys are refused.** A key the endpoint does not know, at any depth, is a `422` with one violation per key, `code: "body.unknown_field"` and the key's path (`config.persistent_disc`). Keys inside a health check or an environment value are not checked yet.

Requests the API cannot read at all get the same `application/problem+json` envelope, with an empty `violations` array:

| Status | When |
|--------|------|
| `400 Bad Request` | The body is not valid JSON (syntax error, truncated) |
| `404 Not Found` | No route matches the path |
| `413 Payload Too Large` | The body is over 2 MiB |
| `415 Unsupported Media Type` | The `Content-Type` is not `application/json` (or `application/*+json`) |

The endpoints that produce validation errors are flagged in their sections below with a "Validation" callout.

## System

### `GET /healthz`

Check the server is up. Does not require authentication.

**Response:** always `200` while the server runs. `state` is `DEGRADED` while a runtime whose daemon was unreachable at startup has not answered yet: its deployments wait, and new ones are refused, until it does. `version` is the Ring version, so a client can tell which fields this API knows.

```json
{ "state": "DEGRADED", "version": "0.14.0", "runtimes": { "docker": "DOWN", "podman": "UP" } }
```

### `GET /metrics`

Prometheus metrics for the whole node. Does not require authentication (Prometheus scrapers send none; front it with TLS / a network ACL).

Content negotiation by `Accept`:

- default (or any non-JSON `Accept`) → Prometheus text exposition `version=0.0.4`
- `Accept: application/json` → the same values as a JSON object

Three families of series are exposed:

- **Inventory** (read from the database on each scrape): `ring_deployments`, `ring_deployments_by_status{status=…}`, `ring_deployments_by_runtime{runtime=…}`, `ring_events_by_status{status=…}` (`pending` is the outbound-queue depth, `dead` the dead-letter count), `ring_health_checks_by_status{status=…}`, and counts for `ring_namespaces` / `ring_secrets` / `ring_volumes` / `ring_users` / `ring_webhooks` / `ring_configs`. Every known status is emitted even at `0`, so a series never disappears between scrapes (which would break alerts written against it).
- **Per-deployment resource usage** (labelled `deployment` / `namespace` / `runtime`): gauges `ring_deployment_instances`, `ring_deployment_cpu_usage_percent`, `ring_deployment_memory_usage_bytes`, `ring_deployment_memory_limit_bytes`, `ring_deployment_pids`; counters `ring_deployment_network_rx_bytes_total`, `ring_deployment_network_tx_bytes_total`, `ring_deployment_disk_read_bytes_total`, `ring_deployment_disk_write_bytes_total`, `ring_deployment_restarts_total`.

- **API request duration** (recorded in memory as requests are served): histogram `ring_http_server_request_duration_seconds`, labelled `method` / `route` / `status_code`, with `_bucket{le=…}`, `_sum` and `_count` series. `route` is the matched route template (`/deployments/{id}`), never the raw path, and is empty when no route matched; a non-standard method is recorded as `_OTHER`. The duration runs until the response head is ready, so for `/deployments/{id}/logs` and `/deployments/{id}/exec` it is the time to open the stream. Buckets run from 5 ms to 10 s. The series appear after the first request and restart from zero when the server restarts. In the JSON form they are the `http_requests` array, with cumulative `buckets`.

Resource usage is refreshed in the background on the scheduler interval, not at request time, so a scrape never blocks on the runtimes. `ring_runtime_last_refresh_seconds` carries the Unix time of the last successful refresh; alert on `time() - ring_runtime_last_refresh_seconds` to catch a stalled refresh. Values are therefore at most one interval stale; for a fresh point-in-time read of one deployment use [`GET /deployments/{id}/metrics`](#get-deploymentsidmetrics).

The per-deployment series carry one time series per running deployment (`deployment` / `namespace` labels). Series count grows with the number of deployments, so on nodes that churn through many short-lived deployments keep an eye on your Prometheus cardinality.

## Deployments

### `GET /deployments`

List deployments.

**Query parameters:**

- `namespace` or `namespace[]`: filter by one or more namespaces
- `status` or `status[]`: filter by one or more statuses (values below). Without it, `deleted` deployments are left out; `status=deleted` lists them
- `reason` or `reason[]`: filter by one or more failure reasons (values below)
- `kind` or `kind[]`: filter by `worker` or `job` (the CLI flag `--type` maps to this)
- `label` or `label[]`: `key=value` (percent-encode the `=`), or `key` for any value; a deployment must match every selector
- `instances`: `true` to resolve the address of each running instance; instance ids are listed either way

Repeating `namespace`, `status`, `reason` or `kind` widens it (any of the values); repeated `label` selectors must all match; different parameters must all match; `instances` is given at most once. An unknown parameter, an empty value, a value that is not UTF-8 once decoded, an unknown `status`, `reason` or `kind`, or an `instances` other than `true` or `false` is refused with a `400` problem naming it, rather than ignored. `GET /configs`, `/secrets` and `/volumes` refuse their query parameters the same way.

**`status` values.** Every deployment carries a `status`, and a `failure` that is `null` unless it is backing off or failed, and then gives the `reason` (`snake_case`) and a human-readable `message`. A deployment that keeps instances serving while another went down (a crash, a liveness check) or cannot start stays in its status, with `failure: null`; its `waiting` field then gives the `reason` and `message` of the last failure, and is `null` once every instance runs. See [Deployment statuses and reasons](/documentation/concepts/deployment-status-lifecycle) for transitions and meaning.

| Status | Meaning | Terminal? |
|---|---|---|
| `pending` | Accepted, no instance started yet (short-lived) | No |
| `progressing` | Instances coming up, or held by the readiness gate until ready | No |
| `running` | Up, and ready when readiness checks are declared | No |
| `backing_off` | The last attempt failed; waiting for the next one (see `failure`) | No |
| `completed` | Job exited `0` (jobs only) | Yes |
| `failed` | Job past its `backoff_limit`, or worker under `on_exhaustion = "fail"` | Yes |
| `deleted` | Marked for teardown; instances being removed, then purged | No |

**`reason` values:** `crash_loop`, `run_failed`, `image_pull`, `spec_rejected`, `config_missing`, `insufficient_resources`, `network`, `file_system`, `readiness_timeout`, `error`.

**Examples:**

```bash
curl -H "Authorization: Bearer $TOKEN" \
  http://localhost:3030/deployments

curl -H "Authorization: Bearer $TOKEN" \
  "http://localhost:3030/deployments?namespace[]=production&namespace[]=staging"

curl -H "Authorization: Bearer $TOKEN" \
  "http://localhost:3030/deployments?status[]=running&kind=worker"
```

**Response:**

```json
[
  {
    "id": "f3a8b2c4-...",
    "created_at": "2026-04-15T10:30:00Z",
    "updated_at": "2026-04-15T10:30:05Z",
    "status": "running",
    "failure": null,
    "waiting": null,
    "restart_count": 0,
    "name": "nginx-demo",
    "runtime": "docker",
    "kind": "worker",
    "namespace": "default",
    "image": "nginx:1.25",
    "command": [],
    "config": {},
    "replicas": 1,
    "ports": [],
    "labels": { "app": "nginx" },
    "instances": [{ "id": "abc123def456...", "address": "10.42.1.6" }],
    "environment": { "ENV": "production" },
    "volumes": [],
    "image_digest": "sha256:..."
  }
]
```

Each entry in `instances` is an object with the instance `id` and, when the
instance has a reachable network, its routable guest `address`. The `address`
field is **omitted** when the instance has no reachable endpoint, for example a
deployment with no published ports, where no network is allocated. This mirrors
the Nomad/Consul "service instance = address" model, so service-discovery
providers and proxies can route to a specific instance.

### `POST /deployments`

Create a new deployment, or trigger a rolling update if one with the same `name`+`namespace` already exists.

**Query parameters:**

- `force=true`: bypass the rolling-update path; immediately replace existing instances even when health checks are configured.

**Body:**

```json
{
  "name": "my-app",
  "runtime": "docker",
  "namespace": "production",
  "kind": "worker",
  "replicas": 3,
  "autoscale": {
    "min": 2,
    "max": 10,
    "target_cpu": 70
  },
  "image": "nginx:1.25",
  "labels": {
    "app": "nginx",
    "version": "1.25"
  },
  "environment": {
    "ENV": "production",
    "DEBUG": "false",
    "DATABASE_PASSWORD": { "secretRef": "database-password" }
  },
  "volumes": [
    {
      "type": "bind",
      "source": "/host/data",
      "destination": "/app/data",
      "driver": "local",
      "permission": "rw"
    }
  ],
  "ports": [
    { "published": 8080, "target": 80 },
    { "published": 3000, "target": 3000 }
  ]
}
```

Each port entry maps a host port (`published`) to a container port (`target`). Omit the field or pass `[]` to keep the container unpublished. Bindings are forwarded to Docker's `HostConfig.PortBindings`; a publish conflict is reported by Docker at start time.

`autoscale` is optional and opt-in: omit it and the deployment holds exactly `replicas`, which Ring never changes on its own. When present, the response and `GET /deployments/{id}` also carry `desired_replicas`, the count the autoscaler is currently targeting — `replicas` keeps reporting what was declared. See [the manifest reference](/documentation/reference/manifest#autoscale) for the decision rules and limits.

Environment values support two forms:

- **Plain value**: `"KEY": "value"`, passed as-is to the container.
- **Secret reference**: `"KEY": { "secretRef": "secret-name" }`, looks up an encrypted secret in the same namespace and injects it at deployment time. If the secret does not exist, the deployment is marked failed and an `error` event is emitted.

**Job example:**

```json
{
  "name": "migration",
  "runtime": "docker",
  "namespace": "production",
  "kind": "job",
  "replicas": 1,
  "image": "myapp:latest",
  "command": ["npm", "run", "migrate"]
}
```

**Response:** `201 Created` with the full deployment object (same shape as `GET /deployments/{id}`).

**Validation** (see [Validation errors](#validation-errors) for the response shape):

| Rule                                                                         | Code                                                       |
|------------------------------------------------------------------------------|------------------------------------------------------------|
| `runtime` must be `docker`, `podman`, `containerd`, `cloud-hypervisor` or `firecracker` | `deployment.runtime.unsupported`              |
| Cloud Hypervisor refuses custom `command`                                    | `deployment.command.cloud_hypervisor_unsupported`          |
| Cloud Hypervisor needs an absolute path image                                | `deployment.image.cloud_hypervisor_requires_absolute_path` |
| `network.mode=host` is docker-only                                           | `deployment.network.host_runtime_unsupported`              |
| `network.mode=host` forbids `ports`                                          | `deployment.ports.host_network_conflict`                   |
| `network.mode=host` forbids `replicas > 1`                                   | `deployment.replicas.host_network_conflict`                |
| `ports[i].published` / `target` must be 1-65535                              | `deployment.ports.published.out_of_range` / `target...`    |
| `ports` must not declare the same `published` twice                          | `deployment.ports.published.duplicate`                     |
| `ports` set with `replicas > 1` would race; surfaces on both fields          | `deployment.ports.replicas_conflict` + `deployment.replicas.ports_conflict` |
| `kind: job` requires `replicas: 1`                                           | `deployment.replicas.job_must_be_one`                      |
| `kind: job` doesn't take readiness checks                                    | `deployment.health_checks.job_readiness_unsupported`       |
| `health_checks[i].timeout` must be a positive `ms` or `s` duration           | `deployment.health_checks.timeout.invalid`                 |
| At most 16 `health_checks`                                                   | `deployment.health_checks.too_many`                        |
| The `health_checks` timeouts add up to at most 60s                           | `deployment.health_checks.timeouts_too_long`               |
| `kind: job` cannot be autoscaled                                             | `deployment.autoscale.job_unsupported`                     |
| `autoscale` on containerd needs a cgroup v2 host                              | `deployment.autoscale.runtime_unsupported`                 |
| `autoscale` needs `min >= 1`, `max >= min`, `0 < target_cpu < 100`           | `deployment.autoscale.invalid`                             |
| `network.mode=host` forbids `autoscale.max > 1`                              | `deployment.autoscale.host_network_conflict`               |
| Environment keys must match `[A-Za-z_][A-Za-z0-9_]*`                         | `deployment.environment.key.invalid`                       |
| `resources.{limits,requests}.{cpu,memory}` must parse                        | `deployment.resources.{limits,requests}.{cpu,memory}.invalid` |
| `config.image_pull_policy` must be `Always`, `IfNotPresent`, or `Never`      | `deployment.config.image_pull_policy.unsupported`          |
| `volumes[i].on_change` applies only to `config` volumes                       | `unsupported_volume_type`                                  |
| `volumes[i].reload_signal` requires `on_change: live`                         | `requires_live`                                            |
| `volumes[i].on_change: live` is docker/podman/containerd-only                 | `deployment.volumes.on_change.runtime_unsupported`         |
| `config.restart_interval` must parse (e.g. `24h`, `1h30m`)                    | `deployment.config.restart_interval.invalid`               |
| `config.user.privileged: true` needs a `privileged` namespace                 | `deployment.config.user.privileged.forbidden`              |
| `network.mode=host` needs a `privileged` namespace                            | `deployment.network.mode.forbidden`                        |
| `volumes[i].type: bind` needs a `privileged` namespace                        | `deployment.volumes.bind.forbidden`                        |
| A `restricted` namespace needs `config.user.id`, other than `0`, on a container runtime | `deployment.config.user.id.required` / `deployment.config.user.id.root_forbidden` |
| `config.restart_interval` must be at least `5m`                               | `deployment.config.restart_interval.too_short`             |
| `config.persistent_disk` is cloud-hypervisor/firecracker-only                 | `deployment.config.persistent_disk.runtime_unsupported`    |
| `config.persistent_disk` needs `replicas: 1` and no `autoscale`               | `deployment.replicas.persistent_disk_conflict` / `deployment.autoscale.persistent_disk_conflict` |
| `config.persistent_disk` refuses a disk another active VM deployment uses     | `deployment.image.persistent_disk_in_use`                  |
| `config.persistent_disk` refuses a squashfs image on firecracker              | `deployment.image.persistent_disk_read_only`               |
| A VM `image` below `privileged` must lie under `allowed_image_paths` (real path) | `deployment.image.forbidden`                         |
| `volumes[i].source` of a named volume must be a volume name (no `/`, no `..`) | `invalid_volume_name`                                       |
| `volumes[i].destination` must be an absolute path without control characters | `invalid_destination`                                       |
| `config.cloud_init` is cloud-hypervisor/firecracker-only, and not on a firecracker squashfs image | `deployment.config.cloud_init.runtime_unsupported` |
| `config.cloud_init.hostname` must be a hostname                               | `deployment.config.cloud_init.hostname.invalid`            |
| `config.cloud_init` keys must be valid public keys on one line, at most 64, 256 KiB in all | `deployment.config.cloud_init.ssh_authorized_keys.invalid` / `.too_many` / `.too_large` |
| `config.cloud_init.users[i].name` must be a Unix user name, not `root` nor `default`, unique | `deployment.config.cloud_init.users.name.invalid` / `.reserved` / `.duplicate` |
| `config.cloud_init.user_data` must be a `#cloud-config` YAML mapping of at most 16 KiB, without `merge_how` or `merge_type` | `deployment.config.cloud_init.user_data.invalid` / `.too_large` / `.merge_forbidden` |
| `config.restart_interval` is docker/podman/containerd-only                    | `deployment.config.restart_interval.runtime_unsupported`   |
| `kind: job` cannot take a `config.restart_interval`                           | `deployment.config.restart_interval.job_unsupported`       |

**Errors** (in `application/problem+json`):

- `503 Service Unavailable`: the requested `runtime` is not loaded on this node, because it is disabled or was unreachable when the server started. Nothing is stored.

### `GET /deployments/{id}`

Retrieve a deployment by UUID.

**Response:**

```json
{
  "id": "f3a8b2c4-...",
  "created_at": "2026-04-15T10:30:00Z",
  "updated_at": "2026-04-15T10:30:05Z",
  "status": "running",
  "failure": null,
  "waiting": null,
  "restart_count": 0,
  "name": "nginx-demo",
  "runtime": "docker",
  "kind": "worker",
  "namespace": "default",
  "image": "nginx:1.25",
  "command": [],
  "config": {},
  "replicas": 1,
  "ports": [],
  "labels": { "app": "nginx" },
  "instances": [{ "id": "abc123def456..." }],
  "environment": { "ENV": "production" },
  "volumes": [
    {
      "type": "bind",
      "source": "/host/data",
      "destination": "/app/data",
      "driver": "local",
      "permission": "rw"
    }
  ],
  "image_digest": "sha256:...",
  "parent_id": null
}
```

During a rolling update, the new (child) deployment carries a `parent_id` field referencing the old deployment id (a UUID string). On a fresh deployment with no rolling update in progress the field is omitted (or `null` depending on the client).

### `DELETE /deployments/{id}`

Delete a deployment. The deployment is marked `deleted`; its containers are removed by the scheduler on the next tick.

**Response:** `204 No Content`

### `GET /deployments/{id}/logs`

Tail or stream container logs.

**Query parameters:**

- `tail`: last N lines (default: 100)
- `since`: relative duration (`30s`, `10m`, `2h`) or RFC3339 timestamp
- `container`: filter to one container/instance name
- `follow=true`: return a Server-Sent Events (SSE) stream instead of a JSON array

**Examples:**

```bash
curl -H "Authorization: Bearer $TOKEN" \
  "http://localhost:3030/deployments/$ID/logs?tail=50"

curl -H "Authorization: Bearer $TOKEN" \
  "http://localhost:3030/deployments/$ID/logs?since=10m"

curl -H "Authorization: Bearer $TOKEN" \
  "http://localhost:3030/deployments/$ID/logs?follow=true"
```

**Response (default):**

```json
[
  {
    "instance": "default_nginx-demo_a1b2c3d4",
    "message": "nginx: starting server",
    "level": "info",
    "timestamp": "2026-04-15T10:30:00Z"
  }
]

The `instance` field is the Docker container name (`<namespace>_<name>_<8-hex>`) for Docker deployments, or the CH instance ID (`ch-<8-hex>-<8-hex>`) for Cloud Hypervisor deployments. The `level` is a heuristic: Ring infers it from substring matches on the line (`[error]`, `[warning]`, `[info]`, `[notice]`, `info:`); structured-log levels are not preserved.
```

When `follow=true`, the response is an SSE stream (`Content-Type: text/event-stream`) where each `data:` line carries the same JSON shape as a single log entry.

This route is mounted without the 10-second API timeout so streams can stay open.

### `GET /deployments/{id}/exec`

Open an interactive exec session over a **WebSocket**. Requires `[server.exec]
enabled = true`; a server with exec off answers `501`.

**Query parameters:**

- `command`: the command to run, **repeated once per argument**
  (`?command=/bin/sh&command=-c&command=echo%20hi`). Repetition is what keeps
  argv a list: joining on spaces would make an argument containing a space
  unrepresentable
- `tty`: allocate a PTY (default: `true`)
- `cols` / `rows`: initial terminal size, both or neither
- `container`: instance to enter (default: the first running one)

**Frames.** Both directions carry JSON. Payload bytes are base64-encoded,
because terminal output is not text: a UTF-8 sequence can be split across
reads and control bytes are not characters.

Client to server:

```json
{"type": "stdin",        "data": "<base64>"}
{"type": "stdin_close"}
{"type": "resize",       "cols": 120, "rows": 40}
```

`stdin_close` says "no more input", which is not the same as closing the
socket: a command reading until EOF (`cat`, `sort`, a shell receiving Ctrl-D)
needs its stdin closed while its stdout stays open long enough to deliver the
result. Closing the WebSocket instead ends the whole session and loses that
output.

Server to client:

```json
{"type": "stdout", "data": "<base64>"}
{"type": "stderr", "data": "<base64>"}
{"type": "exit",   "code": 0}
{"type": "error",  "message": "session idle timeout"}
```

With `tty=true` the runtime folds stderr into `stdout`, which is what a
terminal does. Ask for `tty=false` when you need the two apart.

**Authentication.** Requires the `deployments:exec` scope, and a token limited
to namespaces only reaches deployments in them. The scope is separate from
`deployments:write`, which lets a caller redeploy a service without entering
it, and from `admin`, so a shell in one namespace can be granted without the
rest of the server:

```bash
ring token create tenant-a-shell \
  --scope deployments:read --scope deployments:exec --namespace tenant-a
```

A WebSocket handshake is a normal HTTP request, so a Bearer token works.
Browsers cannot set headers on `WebSocket`, so they mint a stream ticket
(`POST /auth/stream-ticket` with scope `deployment:exec:<id>`) and pass it as
`?ticket=`. An exec ticket is bound to that scope alone: a ticket minted for
logs cannot open a shell, and vice versa. Minting one asks what opening the
stream directly would: `deployments:exec` for `deployment:exec:<id>`,
`deployments:read` for `deployment:logs:<id>`, and the deployment's namespace
for a token limited to namespaces (`403` otherwise, `404` for an unknown
deployment, `400` for any other scope).

**Status codes:**

| Code | Meaning |
|---|---|
| `101` | Session open |
| `400` | No command, or nonsensical `cols`/`rows` |
| `401` / `403` | Missing credentials, or a token outside the deployment's namespace |
| `404` | Unknown deployment, or no such running instance |
| `501` | Exec disabled on this server, or a runtime with no exec support |
| `503` | `max_concurrent_sessions` reached |

Like the logs route, this one is mounted without the 10-second API timeout.

Only instances Ring manages are reachable: the runtime re-checks the
container's `ring_deployment` label before starting an exec, so an id naming
someone else's container is refused exactly like a non-existent one.

### `GET /deployments/{id}/events`

Retrieve scheduler events for a deployment. **Not a stream**: only `/logs?follow=true` supports SSE today; this endpoint is plain JSON. Poll periodically if you need to forward events into another system.

**Query parameters:**

- `level`: filter by `info`, `warning`, or `error`
- `limit`: maximum number of events (default: 50)

**Response:**

```json
[
  {
    "id": "event-uuid",
    "deployment_id": "f3a8b2c4-...",
    "timestamp": "2026-04-15T10:30:00Z",
    "level": "info",
    "component": "docker",
    "reason": "ScaleUp",
    "message": "Container default_nginx-demo_a1b2c3d4 started successfully"
  }
]
```

### `GET /deployments/{id}/health-checks`

Retrieve recent health-check results.

**Query parameters:**

- `limit`: maximum number of results
- `latest=true`: only the most recent result per check

**Response:**

```json
[
  {
    "id": "550e8400-e29b-41d4-a716-446655440000",
    "deployment_id": "f3a8b2c4-...",
    "instance_id": "ring-e2e_nginx_3f2a9c1b",
    "check_type": "tcp",
    "status": "success",
    "message": null,
    "created_at": "2026-04-15T10:30:00Z",
    "started_at": "2026-04-15T10:30:00Z",
    "finished_at": "2026-04-15T10:30:01Z"
  }
]
```

`instance_id` is the instance the check probed. It is absent from results recorded before Ring stored it.

### `GET /deployments/{id}/metrics`

Live resource usage for a deployment and each of its instances.

Coverage by runtime:

- **Docker**: every field populated from the Docker stats endpoint (CPU, memory, network, disk I/O, PIDs).
- **containerd**: `cpu_usage_percent` from the task's cgroup v2 CPU time between two readings, `memory` and `pids` from its cgroup. `network` and `disk_io` are reported as zero. On a cgroup v1 host, every field is zero, and `autoscale` is refused on containerd.
- **Cloud Hypervisor**: `cpu_usage_percent` and `memory.usage_bytes` / `memory.limit_bytes` are populated by sampling `/proc/<pid>/stat` and `/proc/<pid>/status` of the cloud-hypervisor process. `network`, `disk_io` and `pids` are reported as zero in this first pass; full parity with Docker is tracked separately.

**Response:**

```json
{
  "deployment_id": "f3a8b2c4-...",
  "deployment_name": "nginx-demo",
  "instance_count": 3,
  "total_cpu_usage_percent": 2.5,
  "total_memory": {
    "usage_bytes": 52428800,
    "limit_bytes": 536870912,
    "usage_percent": 9.8
  },
  "total_network": {
    "rx_bytes": 1024000,
    "tx_bytes": 512000,
    "rx_packets": 1500,
    "tx_packets": 800
  },
  "total_disk_io": {
    "read_bytes": 2048000,
    "write_bytes": 1024000
  },
  "total_pids": 12,
  "instances": [
    {
      "instance_id": "abc123",
      "instance_name": "default_nginx-demo_a1b2c3d4",
      "cpu_usage_percent": 0.8,
      "memory": {
        "usage_bytes": 17476267,
        "limit_bytes": 178956970,
        "usage_percent": 9.8
      },
      "network": {
        "rx_bytes": 341333,
        "tx_bytes": 170667,
        "rx_packets": 500,
        "tx_packets": 267
      },
      "disk_io": {
        "read_bytes": 682667,
        "write_bytes": 341333
      },
      "pids": {
        "current": 4,
        "limit": 1024
      },
      "restart_count": 0
    }
  ]
}
```

## Secrets

Secrets are AES-256-GCM-encrypted values stored per-namespace. The API never exposes the decrypted value; only metadata is returned.

`RING_SECRET_KEY` (a base64-encoded 32-byte key) must be set before `ring server start`; the server refuses to start without it. `ring doctor` validates the variable.

### `POST /secrets`

```json
{
  "namespace": "production",
  "name": "database-password",
  "value": "my-secret-value"
}
```

**Response:** `201 Created`

```json
{
  "id": "550e8400-e29b-41d4-a716-446655440000",
  "created_at": "2026-04-15T10:30:00Z",
  "namespace": "production",
  "name": "database-password"
}
```

**Validation** (see [Validation errors](#validation-errors) for the response shape):

| Field | Rule | Code |
| --- | --- | --- |
| `namespace` | 2-63 lowercase DNS-label characters | `secret.namespace.length`, `secret.namespace.format` |
| `name` | 2-253 characters: letters (any case), digits, `_`, `.`, `-`; must start and end with an alphanumeric character | `secret.name.length`, `secret.name.format` |
| `value` | 1 byte to 1 MiB | `secret.value.length` |

**Errors** (all in `application/problem+json`):

- `404 Not Found`: the namespace doesn't exist yet (POST /secrets does not auto-create it).
- `409 Conflict`: a secret with this name already exists in this namespace.
- `500 Internal Server Error`: encryption failed (typically a misconfigured `RING_SECRET_KEY` somehow surviving startup validation).

### `GET /secrets`

**Query parameters:**

- `namespace` or `namespace[]`

**Response:**

```json
[
  {
    "id": "550e8400-e29b-41d4-a716-446655440000",
    "created_at": "2026-04-15T10:30:00Z",
    "updated_at": null,
    "namespace": "production",
    "name": "database-password"
  }
]
```

### `GET /secrets/{id}`

Returns the same shape as a list entry. Values are never returned.

### `DELETE /secrets/{id}`

**Query parameters:**

- `force=true`: delete even if referenced by active deployments

**Response:** `204 No Content`

**Errors:**

- `404 Not Found`: secret does not exist
- `409 Conflict`: secret is referenced by active deployments. Body lists them:

```json
{
  "error": "Secret is referenced by deployments",
  "deployments": ["production/web-app", "production/worker"],
  "hint": "Use ?force=true to delete anyway"
}
```

## VM disks

Configure [VM disk storage](/documentation/reference/config-toml#serverdisks) before using these endpoints. A PAT needs `disks:read` for listing and `disks:write` for changes, in addition to access to the namespace in the URL.

| Request | Body | Result |
|---|---|---|
| `GET /disks/{namespace}` | | List disks by name with their host path, size in bytes and IDs of deployments referencing them in the namespace |
| `POST /disks/{namespace}` | `{"name":"guest","size_bytes":8589934592}` | Create an empty sparse raw disk and return it with status 201 |
| `PATCH /disks/{namespace}/{name}` | `{"size_bytes":17179869184}` | Grow a detached raw disk and return its updated size |
| `DELETE /disks/{namespace}/{name}` | | Delete a detached, unreferenced disk and return status 204 |

Pass `"base_image":"ubuntu"` on creation to copy `ubuntu.raw` from the configured base image directory. The requested size must be at least as large as the image. Use the returned `path` as the deployment's `image` and set `config.persistent_disk` to `true`. Only a deployment in the disk's namespace can use a managed disk. Ring returns 409 for conflicting changes such as shrinking a disk, growing an attached disk or deleting one still referenced by a deployment.

## Volumes

Volumes are first-class, per-namespace storage entities. A deployment that mounts a named volume auto-registers it, so every volume is traceable to the namespace and deployment that own it. Volumes are provisioned with Ring labels (`ring.managed`, `ring.namespace`, `ring.deployment`) on the underlying driver.

Durability of a named volume is a property of the host filesystem (for the Docker `local` driver, `/var/lib/docker/volumes`) and the workload's own fsync discipline, since Ring sets no per-volume sync option. On Cloud Hypervisor, a writable named volume is served by virtiofsd with `--cache never` so guest writes are not held in the daemon cache.

### `POST /volumes`

```json
{
  "namespace": "production",
  "name": "db-data",
  "backend_type": "local",
  "size": null,
  "labels": {}
}
```

`backend_type` defaults to `local` (the Docker named-volume driver); `directory` selects the Cloud Hypervisor virtiofs directory backend. `size` is an optional byte hint and is not enforced as a quota today.

**Response:** `201 Created`

```json
{
  "id": "550e8400-e29b-41d4-a716-446655440000",
  "created_at": "2026-04-15T10:30:00Z",
  "namespace": "production",
  "name": "db-data",
  "backend_type": "local"
}
```

**Validation** (see [Validation errors](#validation-errors) for the response shape):

| Field | Rule | Code |
| --- | --- | --- |
| `namespace` | 2-63 lowercase DNS-label characters | `volume.namespace.length`, `volume.namespace.format` |
| `name` | 2-253 characters: lowercase letters, digits, `_`, `.`, `-`; must start and end with an alphanumeric character | `volume.name.length`, `volume.name.format` |
| `backend_type` | one of `local`, `directory` | (`422` with a plain problem+json message) |

**Errors** (`application/problem+json`):

- `404 Not Found`: the namespace doesn't exist yet (POST /volumes does not auto-create it).
- `409 Conflict`: a volume with this name already exists in this namespace.

### `GET /volumes`

**Query parameters:**

- `namespace` or `namespace[]`
- `name` or `name[]`

**Response:**

```json
[
  {
    "id": "550e8400-e29b-41d4-a716-446655440000",
    "created_at": "2026-04-15T10:30:00Z",
    "updated_at": null,
    "namespace": "production",
    "name": "db-data",
    "backend_type": "local",
    "size": null
  }
]
```

### `GET /volumes/{id}`

Returns the same shape as a list entry.

### `DELETE /volumes/{id}`

**Query parameters:**

- `force=true`: delete even if referenced by active deployments

**Response:** `204 No Content`

**Errors:**

- `404 Not Found`: volume does not exist
- `409 Conflict`: volume is referenced by active deployments. Body lists them:

```json
{
  "error": "Volume is referenced by deployments",
  "deployments": ["production/web-app"],
  "hint": "Use ?force=true to delete anyway"
}
```

## Users

### `GET /users`

```json
[
  {
    "id": "550e8400-e29b-41d4-a716-446655440000",
    "username": "admin",
    "created_at": "2026-04-15T10:00:00Z"
  }
]
```

### `POST /users`

```json
{
  "username": "alice",
  "password": "secretpassword"
}
```

**Response:** `201 Created`. `409 Conflict` when another user already has that username; renaming a user to a taken name with `PUT /users/{id}` is refused the same way.

**Validation** (see [Validation errors](#validation-errors) for the response shape):

| Field      | Rule                                                                            | Code                    |
|------------|---------------------------------------------------------------------------------|-------------------------|
| `username` | 2-50 characters                                                                 | `user.username.length`  |
| `username` | starts with a letter or digit, then `[a-zA-Z0-9._-]`                            | `user.username.format`  |
| `password` | 8-128 characters                                                                | `user.password.length`  |

### `GET /users/me`

Returns the user attached to the bearer token.

```json
{
  "id": "550e8400-e29b-41d4-a716-446655440000",
  "username": "admin",
  "created_at": "2026-04-15T10:00:00Z",
  "updated_at": null,
  "status": "active",
  "login_at": "2026-04-15T14:30:00Z"
}
```

### `PUT /users/{id}`

Update a user. Every field is optional, so sending an empty body is a no-op that returns `200 OK`.

```json
{
  "username": "alice",
  "password": "newpassword",
  "current_password": "oldpassword"
}
```

**Response:** `200 OK`

Any account may update its own `username` and `password`, but only from a login session: an API token is refused with `403`, whatever its scopes. Changing your own password also requires `current_password` (`400` when missing, `403` when wrong). Updating **another** account requires the `admin` role and `users:write` on the presented token, and needs no `current_password`.

A password change revokes the account's login sessions, except the one that made a self-service change. API tokens are not revoked. Changing `role` is admin-only and revokes every session and token of the account.

**Validation** (see [Validation errors](#validation-errors)): same rules as `POST /users` applied to whichever fields are present in the body. Omitted fields are skipped.

### `DELETE /users/{id}`

**Response:** `204 No Content`

## Tokens

Scoped API tokens (Personal Access Tokens). A token authenticates like a session (`Authorization: Bearer ring_pat_…`) but is limited to its scopes and namespaces, can expire, and is individually revocable. The clear value is returned **once**, by `POST /tokens` and `POST /tokens/{id}/rotate`; every other response carries only the prefix.

**Scopes** (`verb:resource`): `deployments:read`, `deployments:write`, `deployments:exec`, `secrets:read`, `secrets:write`, `configs:read`, `configs:write`, `volumes:read`, `volumes:write`, `namespaces:read`, `namespaces:write`, `users:read`, `users:write`, `webhooks:read`, `webhooks:write`, and `admin` (all of the above).

Every endpoint maps to a required scope, enforced centrally before the request reaches the handler: a token must hold the matching scope (or `admin`), otherwise `403 Forbidden`. The mapping is deny-by-default, so a route with no scope mapping is unreachable by a token. When the action targets a namespace, the token must also be scoped to it: this namespace boundary is checked against the resource's *actual* namespace (e.g. reading or deleting by id verifies the loaded resource's namespace, not just the request body), and list endpoints only ever return resources in the token's namespaces. A login session (a human Bearer token) is unscoped and reaches everything, so this is fully backward compatible.

All token-management routes (`POST/GET /tokens`, `GET/PATCH/DELETE /tokens/{id}`, `POST /tokens/{id}/rotate`) require the `admin` scope. Rotation in particular mints a fresh clear secret carrying the existing token's scopes, so it is gated identically to creation: a lesser-scoped token cannot rotate an `admin` token into a new admin secret.

### `POST /tokens`

Creates a token. Requires a full-access session or an `admin`-scoped token.

```json
{
  "name": "ci-read",
  "scopes": ["deployments:read"],
  "namespaces": ["production"],
  "expire_at": "2026-09-01T00:00:00Z"
}
```

`namespaces` may be omitted or `[]` (all namespaces). `expire_at` is an optional RFC 3339 timestamp (omit for no expiry).

**Response:** `201 Created`, the only response that includes the clear `token`:

```json
{
  "id": "9f1c…",
  "name": "ci-read",
  "token": "ring_pat_3a7f…",
  "token_prefix": "ring_pat_3a7f9b",
  "scopes": ["deployments:read"],
  "namespaces": ["production"],
  "created_at": "2026-06-03T10:00:00Z",
  "expire_at": "2026-09-01T00:00:00Z",
  "message": "Copy this token now — it will not be shown again."
}
```

**Validation** (see [Validation errors](#validation-errors)):

| Field        | Rule                                              | Code                    |
|--------------|---------------------------------------------------|-------------------------|
| `name`       | 2-63 characters                                   | `token.name.length`     |
| `name`       | letters/digits/`_`/`.`/`-`, alphanumeric ends     | `token.name.format`     |
| `scopes`     | non-empty                                         | `token.scopes.empty`    |
| `scopes`     | every entry is a known scope                      | `token.scopes.unknown`  |
| `expire_at`  | RFC 3339 timestamp                                | `token.expire_at.format`|

### `GET /tokens`

Lists the caller's own tokens (never the secret).

```json
[
  {
    "id": "9f1c…",
    "name": "ci-read",
    "token_prefix": "ring_pat_3a7f9b",
    "scopes": ["deployments:read"],
    "namespaces": ["production"],
    "created_at": "2026-06-03T10:00:00Z",
    "expire_at": "2026-09-01T00:00:00Z",
    "last_used_at": "2026-06-03T11:22:00Z",
    "revoked_at": null
  }
]
```

### `GET /tokens/{id}`

Returns a single token you own (without the secret). A token you don't own returns `404 Not Found`, since the endpoint never confirms another user's token exists.

### `PATCH /tokens/{id}`

Replaces the scopes of a token you own, keeping its value: every holder of the token gets the new scopes on its next request, with no secret to redistribute. The scopes are validated as at creation, and replace the old ones entirely.

**Request body:**

```json
{ "scopes": ["deployments:read", "volumes:read"] }
```

**Response:** `200 OK` with the token (without the secret). An unknown scope returns `422`, a token you don't own `404`, and a revoked token `409 Conflict`.

### `DELETE /tokens/{id}`

Revokes a token. **Response:** `204 No Content`. A revoked token is rejected with `401` on its next use and shows a non-null `revoked_at` in listings.

### `POST /tokens/{id}/rotate`

Revokes the token and mints a new one carrying the same name, scopes, namespaces and expiry. **Response:** `201 Created` with the new clear `token` (shown once), same shape as `POST /tokens`.

## Webhooks

Webhook subscribers receive Ring events by HTTP POST. Ring publishes events to a durable queue; a worker delivers each to every webhook subscribed to its kind, with exponential backoff and dead-lettering after repeated failures. Deliveries are **at-least-once**, so receivers must be idempotent.

Management routes require the `webhooks:write` scope (`webhooks:read` for `GET`).

### Event kinds

| Kind                            | When                                                                 |
|---------------------------------|----------------------------------------------------------------------|
| `deployment.status_changed`      | A deployment changes status, or reason within its status               |
| `deployment.health_check_failed`| A health check fails enough to trigger its `on_failure` action       |
| `deployment.rolling_update`     | A rolling update progresses (instance drained / complete / failed)   |
| `deployment.scaled`             | The reconciler added or removed an instance to reach the target count |
| `deployment.error`              | The runtime failed to bring a deployment up (image, network, …)      |

Every payload shares a common envelope (`schema_version`, `deployment_id`, `namespace`, `name`, `kind`) plus the per-kind fields below.

### Delivery format

Each delivery is a POST with `content-type: application/json`, an `X-Ring-Event: <kind>` header, and (when the webhook has a secret) `X-Ring-Signature: sha256=<hmac>` (HMAC-SHA256 of the raw body).

`deployment.status_changed`, where `failure` is `null` unless the deployment is backing off or failed:

```json
{
  "schema_version": 2,
  "deployment_id": "f3a8b2c4-...",
  "namespace": "production",
  "name": "web",
  "kind": "worker",
  "old": { "status": "running", "failure": null },
  "new": {
    "status": "backing_off",
    "failure": { "reason": "crash_loop", "message": "Instance 3f2a9c1d4b5e exited with code 1" }
  },
  "restart_count": 1
}
```

For `deployment.health_check_failed`, `action` is the `on_failure` that fired (`restart` / `stop` / `alert`):

```json
{
  "schema_version": 2,
  "deployment_id": "f3a8b2c4-...",
  "namespace": "production",
  "name": "web",
  "kind": "worker",
  "instance_id": "abc123...",
  "action": "restart",
  "message": "Health check failed for instance abc123... (connection refused), triggering instance restart"
}
```

For `deployment.rolling_update`, `status` is `step` / `complete` / `failed`, and `drained_instance_id` is set on `step`:

```json
{
  "schema_version": 2,
  "deployment_id": "f3a8b2c4-...",
  "namespace": "production",
  "name": "web",
  "kind": "worker",
  "parent_id": "0b1c2d3e-...",
  "status": "step",
  "drained_instance_id": "old456..."
}
```

For `deployment.scaled`, `direction` is `up` / `down`, and `instance_count` is the live count after the change:

```json
{
  "schema_version": 2,
  "deployment_id": "f3a8b2c4-...",
  "namespace": "production",
  "name": "web",
  "kind": "worker",
  "direction": "up",
  "instance_count": 3,
  "replicas": 3
}
```

For `deployment.error`, `reason` is the runtime discriminant and `category` its triage class (`user` / `host` / `transient`):

```json
{
  "schema_version": 2,
  "deployment_id": "f3a8b2c4-...",
  "namespace": "production",
  "name": "web",
  "kind": "worker",
  "reason": "image_pull_back_off",
  "category": "user",
  "message": "Image 'web:bad-tag' not found: manifest unknown"
}
```

### `POST /webhooks`

```json
{
  "url": "https://hooks.example.com/ring",
  "events": ["deployment.status_changed"],
  "secret": "optional-shared-secret"
}
```

`events` may be omitted or `[]` to subscribe to all kinds. Each entry is an exact kind (`deployment.scaled`), a family wildcard (`deployment.*`, meaning every kind in that family), or `*` (every kind). `secret` is optional; when omitted, Ring generates one. **Response:** `201 Created`, the only response carrying the `secret` (shown once).

A malformed filter is rejected at creation rather than silently never matching: `deployment*` (missing dot), `deployement.*` (unknown family), or an unknown exact kind all return a `422` with a message pointing at the correct form.

The secret keys the HMAC signature your receiver verifies, so its strength is your security boundary: **use a long, high-entropy value** (a random 32+ character string). Ring does not impose a minimum, and a weak secret is forgeable, so unless you need to match an existing secret on the receiver, omit `secret` and let Ring generate a strong one for you.

**Validation** (see [Validation errors](#validation-errors)):

| Field    | Rule                              | Code                     |
|----------|-----------------------------------|--------------------------|
| `url`    | must be an http/https URL that does not target loopback (`localhost`, `127.0.0.1`, `::1`) or link-local (`169.254.0.0/16`, incl. `169.254.169.254`) | `webhook.url.format`     |
| `events` | every entry is a known event kind | `webhook.events.unknown` |

The URL restriction is an SSRF guard: Ring POSTs to the URL server-side, so a subscriber cannot point it at the host's own admin services or the cloud metadata endpoint. Private/internal cluster addresses (RFC-1918, e.g. `10.x`, `192.168.x`, `172.16–31.x`) **are** allowed, since they're the normal target for an internal subscriber. The same rules apply at delivery time to every address the URL's host name resolves to: a delivery is refused before connecting when any of them is loopback, link-local or unspecified, including an IPv4-mapped IPv6 form such as `::ffff:127.0.0.1`. Redirects are not followed and no HTTP proxy is used during delivery, so a subscriber can't route the request to a blocked target either.

### `GET /webhooks`

Lists all webhooks (without secrets): `id`, `url`, `events`, `created_at`, `revoked_at`.

### `DELETE /webhooks/{id}`

Revokes a webhook (soft delete). **Response:** `204 No Content`. A revoked webhook receives no further deliveries.

## Configs

A config is a named blob (typically a config file or JSON document) attached to a namespace. Configs can be mounted into a deployment via a volume of `type: config`.

### `GET /configs`

**Query parameters:**

- `namespace` or `namespace[]`
- `name` or `name[]`

**Response:**

```json
[
  {
    "id": "config-uuid",
    "name": "app-config",
    "namespace": "production",
    "data": "{\"database\":{\"host\":\"localhost\"}}"
  }
]
```

### `POST /configs`

```json
{
  "name": "app-config",
  "namespace": "production",
  "data": "{\"database\":{\"host\":\"localhost\",\"port\":5432}}"
}
```

**Response:** `201 Created`

**Validation** (see [Validation errors](#validation-errors) for the response shape):

| Field | Rule | Code |
| --- | --- | --- |
| `namespace` | 2-63 lowercase DNS-label characters | `config.namespace.length`, `config.namespace.format` |
| `name` | 1-253 lowercase DNS-subdomain characters | `config.name.length`, `config.name.format` |
| `data` | 1 byte to 1 MiB, a JSON object mapping keys to string contents (what a `type: config` volume mounts by `key`) | `config.data.length`, `config.data.invalid_json` |
| `labels` | at most 1000 characters | `config.labels.length` |

**Errors** (all in `application/problem+json`):

- `409 Conflict`: a configuration with the same name already exists in this namespace.

### `GET /configs/{id}`

```json
{
  "id": "config-uuid",
  "name": "app-config",
  "namespace": "production",
  "data": "{\"database\":{\"host\":\"localhost\",\"port\":5432}}",
  "labels": ""
}
```

### `PUT /configs/{id}`

Full replacement (not partial). All fields must be provided.

When `data` changes and `name` does not, the deployments of the namespace that mount the config react as their volume's [`on_change`](/documentation/reference/manifest#on_change-when-a-config-changes) says: nothing, a live rewrite of the file, or a redeploy. This happens before the response is returned; a failure is reported in the deployment's events and never undoes the update. The change is recorded with the update: if the request is cut short after the config is stored (the client hangs up, the server stops), the scheduler carries it to the deployments on its next pass.

| Query parameter | Description |
| --- | --- |
| `skip_deployments` | Comma-separated names of deployments, in the config's namespace, to leave out of `on_change` because the caller redeploys them itself. `ring apply` sets it for the deployments of its manifest. |

```json
{
  "name": "app-config",
  "data": "{\"database\":{\"host\":\"new-host\",\"port\":5432}}",
  "labels": "env=production"
}
```

**Response:** `200 OK`

**Validation** (see [Validation errors](#validation-errors)):

| Field | Rule | Code |
| --- | --- | --- |
| `name` | 1-253 lowercase DNS-subdomain characters | `config.name.length`, `config.name.format` |
| `data` | 1 byte to 1 MiB, a JSON object mapping keys to string contents (what a `type: config` volume mounts by `key`) | `config.data.length`, `config.data.invalid_json` |
| `labels` | at most 1000 characters | `config.labels.length` |

**Errors** (all in `application/problem+json`):

- `404 Not Found`: no configuration with that id.

### `DELETE /configs/{id}`

**Response:** `204 No Content`

## Namespaces

### `GET /namespaces`

```json
[
  {
    "id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
    "name": "default",
    "created_at": "2026-04-15T10:00:00Z",
    "updated_at": null,
    "security_level": "baseline"
  }
]
```

### `GET /namespaces/{id}`

```json
{
  "id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
  "name": "production",
  "created_at": "2026-04-15T09:00:00Z",
  "updated_at": null,
  "security_level": "baseline"
}
```

**Errors:** `404 Not Found` if the namespace doesn't exist.

### `POST /namespaces`

```json
{ "name": "staging" }
```

**Response:** `201 Created`

```json
{
  "id": "c3d4e5f6-...",
  "name": "staging",
  "created_at": "2026-04-15T14:00:00Z",
  "updated_at": null,
  "security_level": "baseline"
}
```

**Validation** (see [Validation errors](#validation-errors)):

| Field | Rule | Code |
| --- | --- | --- |
| `name` | 2-63 characters | `namespace.name.length` |
| `name` | lowercase DNS-label (`a-z0-9` plus `-`, no leading/trailing dash) | `namespace.name.format` |

**Errors** (all in `application/problem+json`):

- `409 Conflict`: a namespace with the same name already exists.

> Namespaces are also auto-created when a deployment is applied to a non-existent namespace; calling `POST /namespaces` upfront is optional.

`security_level` is the level the namespace's deployments are held to: its own, else `[server.admission] default`. See [Namespace security levels](/documentation/concepts/namespace-security-levels).

### `PATCH /namespaces/{name}`

Sets the namespace's security level: `privileged`, `baseline` or `restricted`, or `null` to follow `[server.admission] default` again. Requires `admin`, from a session or a token valid for every namespace: a token limited to some namespaces is refused, as it could open the host to itself.

```json
{ "security_level": "privileged" }
```

**Response:** `200 OK` with the namespace.

**Validation:**

| Rule | Code |
| --- | --- |
| `security_level` is required | `namespace.security_level.required` |
| `security_level` is `privileged`, `baseline`, `restricted` or `null` | `namespace.security_level.unknown` |

**Errors:** `403 Forbidden` without `admin` or with a token limited to some namespaces, `404 Not Found` if the namespace doesn't exist.

## Node

### `GET /node/get`

Returns information about the host running the Ring server.

```json
{
  "hostname": "ring-server",
  "os": "linux",
  "arch": "x86_64",
  "uptime": "428000s",
  "cpu_count": 8,
  "memory_total": 16.0,
  "memory_available": 11.2,
  "load_average": [0.42, 0.51, 0.55]
}
```

`memory_total` and `memory_available` are in GiB. `load_average` is `[1m, 5m, 15m]`.

## HTTP status codes

- `200 OK`: successful request returning a body
- `201 Created`: resource created
- `204 No Content`: successful `DELETE`
- `400 Bad Request`: invalid request body or query parameters
- `401 Unauthorized`: missing or invalid bearer token
- `403 Forbidden`: authenticated but not allowed
- `404 Not Found`: resource does not exist
- `408 Request Timeout`: handler exceeded the 10-second API timeout
- `409 Conflict`: duplicate resource or conflicting state
- `500 Internal Server Error`: server-side failure (database, runtime communication)

## Error format

Ring's error responses are [RFC 7807 `application/problem+json`](https://datatracker.ietf.org/doc/html/rfc7807). Validation failures carry a `violations[]` array (see [Validation errors](#validation-errors)); non-validation problems (conflicts, not-found, server errors) carry the same envelope without the array:

```
HTTP/1.1 409 Conflict
Content-Type: application/problem+json

{
  "type": "about:blank",
  "title": "Conflict",
  "status": 409,
  "detail": "namespace 'production' already exists",
  "violations": []
}
```

The `401` and `403` of the auth layer, the errors of `exec`, and a few read endpoints (e.g. `GET` lookups, `DELETE` referenced-secret checks) still serve the legacy `{"error": "..."}` body in `application/json`; those will move next. The [OpenAPI document](#openapi) says which body each status has. Clients should branch on the `Content-Type` header to pick the parser.

## Examples

### CI deployment via raw API

```bash
TOKEN=$(curl -s -X POST "$RING_URL/login" \
  -H "Content-Type: application/json" \
  -d "{\"username\":\"$RING_USER\",\"password\":\"$RING_PASSWORD\"}" \
  | jq -r '.token')

curl -X POST "$RING_URL/deployments" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d @deployment.json
```

### Stream events into stdout

```bash
curl -N -H "Authorization: Bearer $TOKEN" \
  "$RING_URL/deployments/$ID/logs?follow=true"
```

`-N` disables curl's output buffering so SSE lines are flushed immediately.
