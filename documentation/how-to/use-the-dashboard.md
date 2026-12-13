# Use the web dashboard

Ring ships with a web dashboard. It lists deployments across all namespaces, with status, runtime, replicas, and image. Authentication uses the same Bearer JWT as the CLI.

There are **two ways to run it**, both serving the same bundled UI:

| Mode | Command | Where the dashboard runs | Where the API runs |
|---|---|---|---|
| Local (proxy) | `ring dashboard` | On your laptop | Anywhere reachable via your `config.toml` context |
| Embedded | `ring server start` with `[server.dashboard] enabled = true` | On the server itself | Same server |

Pick local when you want to monitor a remote cluster from your workstation. Pick embedded when you want a persistent dashboard URL for the whole team.

## Local mode (`ring dashboard`)

Boots a tiny web server on your machine that serves the static UI and reverse-proxies `/api/*` to the API URL of your current context. Your bearer token (from `auth.json` or `RING_TOKEN`) is injected on the way out, so the browser never sees it.

```bash
ring dashboard
# Dashboard:  http://127.0.0.1:3031/?session=Xq3…
# Upstream:   http://prod-ring.internal:3030
```

The browser opens automatically (pass `--no-open` to skip, and open the printed link yourself). There is no login screen: the dashboard acts with your CLI token.

Since anything that reaches the port would act as you, the local dashboard only answers the browser holding this launch's secret. The link carries it once, and the dashboard moves it into a `SameSite=Strict` cookie. A request without it, or from another site (`Origin`), or for another host name (`Host`, which defeats DNS rebinding) is refused with `403`. The secret changes on every launch, so open the new link after restarting `ring dashboard`. The dashboard reads the context the rest of the CLI uses, so to switch clusters you change context first:

```bash
ring -c staging dashboard
```

You can override the listen address if 3031 is taken:

```bash
ring dashboard --listen 127.0.0.1:9999
```

**Prerequisites**:

- `ring login` must have been run for the current context (or `RING_TOKEN` must be set in your environment).
- The remote API must be reachable from your machine (port 3030 open, or an SSH tunnel / VPN in front).

## Embedded mode (server-side dashboard)

There are three ways to enable the embedded dashboard, in order of precedence:

**1. CLI flag**: quickest, no config change:

```bash
ring server start --dashboard
# Dashboard listening on http://127.0.0.1:3031
```

**2. Environment variable**: works with systemd, Docker, CI:

```bash
RING_DASHBOARD=true ring server start
# Optional: override the bind address (useful in containers)
RING_DASHBOARD=true RING_DASHBOARD_LISTEN=0.0.0.0:3031 ring server start
```

Accepted truthy values: `true`, `1`, `yes`, `on`.

**3. `config.toml`**: persistent setup:

```toml
[server.dashboard]
enabled = true
listen_address = "0.0.0.0:3031"
```

After restarting `ring server start`, the dashboard is served on the configured port alongside the API. The UI uses the same `/api/*` prefix; the server proxies it to its own API over loopback, so users authenticate with their normal credentials.

> The default `listen_address` binds to `127.0.0.1:3031`. Set it to `0.0.0.0:3031` only if you intend to expose the dashboard beyond the host, and put HTTPS in front of it (Sozune, Caddy, etc.).

## Browser security

Both modes send a strict Content Security Policy: the pages only run the dashboard's own scripts and only talk to their own origin, so injected markup cannot load or run anything else. The dashboard refuses to be framed (`frame-ancestors 'none'`), which rules out clickjacking its delete buttons, and sends `Referrer-Policy: no-referrer`, so the session link of `ring dashboard` never leaks through a `Referer` header.

## Disabling the dashboard

Embedded mode is **off by default**. If you've enabled it and want to roll back, set `enabled = false` (or remove the `[dashboard]` block) and restart the server.

Local mode is always available; there's nothing to disable, it only runs when you type `ring dashboard`.

## What the dashboard currently shows

- A login screen
- A list of the deployments visible to your account, with namespace / name / runtime / status / replicas / image, plus namespace and status filters. Deleted deployments are listed only when the `deleted` status is picked
- A **New deployment** page (`/deployments/new`): namespace, name, image, runtime, kind, replicas, command (one argument per line), environment variables (plain or from a secret) and ports. **Edit as JSON** opens the whole `POST /deployments` body for the other fields (volumes, health checks, resources…). Using the name of an existing deployment in the namespace rolls out a new version of it
- A deployment **detail page** (`/deployments/{id}`) with:
  - Overview and configured resources
  - Running instances
  - **Live metrics**: per-instance and aggregated CPU, memory, network I/O, disk I/O and PID counts, refreshed every few seconds (sourced from `GET /deployments/{id}/metrics`). The card shows a message instead when the deployment has no live instances.
  - Ports, volumes, environment variables, and configured health checks
  - **Health check history**: recorded probe results over time (time, type, success/failed/timeout status, message), sourced from `GET /deployments/{id}/health-checks`. Shown only when the deployment has health checks configured.
  - Streamed logs (live tail) and a recent-events timeline
  - A **Delete** button that tears the deployment down after an inline confirmation (`DELETE /deployments/{id}`, requires the `deployments:write` scope)
  - A **Terminal** card that opens a shell in a running instance (`GET /deployments/{id}/exec` over a WebSocket). It starts `/bin/sh` unless you type another command, and lets you pick the instance when there are several. Nothing runs until you press **Connect**. It needs `[server.exec] enabled = true` on the server and the `deployments:exec` scope (an admin has it), like `ring deployment exec`
- Resource pages, with a **New** button and row actions confirmed inline:
  - **Secrets** (`/secrets`): create (the value is encrypted and never shown again) and delete. A secret still used by deployments is refused first, naming them, then can be deleted anyway
  - **Configs** (`/configs`): create, edit and delete. Each entry of the config (a file name and its contents) gets its own field, so nothing has to be escaped into JSON by hand
  - **Volumes** (`/volumes`): create (`local` or `directory` backend, optional size) and delete, guarded like secrets
  - **Namespaces** (`/namespaces`): create, delete, and change the security level (admin only). Deleting a namespace that still holds deployments, secrets, configs or volumes is refused
  - **Webhooks** (`/webhooks`): create (the signing secret is shown once) and revoke
  - **Tokens** (`/tokens`): create (scopes, namespaces, expiry; the value is shown once), rotate and revoke
  - **Users** (`/users`): create (new accounts start as `viewer`), change role (which revokes the account's sessions and tokens) and delete
- A **Node** page (`/node`) showing the host the server runs on: hostname, OS, architecture, uptime, CPU cores, memory usage, and load average (sourced from `GET /node/get`, refreshed every few seconds)

A manifest applied with `ring apply` remains the way to keep a whole stack (namespaces, configs, deployments) in one versioned file.
