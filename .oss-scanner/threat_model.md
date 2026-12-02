# Ring threat model

## Project and scope

Ring is a container and microVM orchestrator: a single Rust binary (`ring`) that is both the
CLI and the server. The server exposes a REST API (axum), stores desired state in SQLite, and
runs a reconciliation loop that drives Docker, Podman, containerd, Cloud Hypervisor or
Firecracker. `ARCHITECTURE.md` maps the modules.

In scope, by priority:

- `src/api/`: authentication (`auth.rs`), sessions, personal access tokens and their scopes,
  request validation, exec sessions over WebSocket and stream tickets for logs and events.
- `src/models/security_level.rs` and the admission checks: namespace security levels
  (`privileged`, `baseline`, `restricted`), `[server.admission]` allowed host and image paths.
- `src/models/secret.rs`, `src/models/config.rs`: secrets encrypted with AES-256-GCM, configs.
- `src/runtime/` and `src/hypervisor/`: how a deployment spec becomes a container or a VM
  (mounts, networking, tap devices, NAT, virtio-fs, cloud-init, registry credentials).
- `crates/ring-agent` (vsock exec helper inside a guest) and `crates/ring-init` (guest init):
  the guest is untrusted, the host side of the vsock must not trust what it sends back.
- `src/webhook.rs`, `src/events/`: outbound webhook delivery and HMAC signatures.

Out of scope: `dashboard/` (a SvelteKit front end served as static files; report a server-side
flaw it reaches instead), `website/`, `documentation/`, `bench/`, `tests/e2e/`, and bugs in
Docker, containerd, Cloud Hypervisor, Firecracker or the images users deploy.

## Trust boundaries

- An unauthenticated network client can reach the API listener. Every route except login and
  health checks must require a valid session or token.
- An authenticated user is untrusted beyond their role (`admin`, `operator`, read-only) and,
  for a token, beyond its scopes and its namespace restriction. A token limited to one
  namespace must not read or change another namespace.
- A deployment's manifest is attacker controlled: names, labels, image references, volumes,
  ports, environment, health check commands, user ids, VM images and disks.
- A running workload (container or VM guest) is hostile. It must not reach the host, another
  namespace, or Ring's own data directory, below the `privileged` level.
- A webhook endpoint and a container registry are remote parties that can send arbitrary
  responses.
- The operator, `config.toml` and the host are trusted.

## Security goals and priority areas

- No authentication or authorization bypass: role checks, token scopes, namespace limits,
  session and stream ticket handling, password and token comparison.
- Admission cannot be bypassed: a `baseline` or `restricted` namespace must refuse privileged
  containers, host networking, bind mounts outside `allowed_host_paths`, VM images outside
  `allowed_image_paths` (with links resolved), and root users under `restricted`. Check path
  normalization, `..`, symbolic links, and every field that ends up as a mount or a flag.
- No path or argument injection from a manifest into runtime calls, file paths built on the
  host (VM disks, cloud-init seeds, virtio-fs shares, console logs), or tap and NAT setup.
- Secrets never leave encrypted storage except to a deployment of their namespace and to a
  user allowed to read them; no leak through logs, events, errors, audit log or API responses.
- A guest cannot make the host side of the vsock exec channel crash, hang or misbehave.
- Remote parties (webhook targets, registries) cannot crash the server or exhaust memory.
- Unauthenticated or low-privileged requests cannot stop the reconciliation loop.

## How to exercise it

The image has the workspace built in `/src/target/debug`. Most API behaviour is covered by
Rust tests that start the axum app in process (see `new_test_app()` and the tests next to each
handler). Run `cargo test --locked --workspace` from `/src`; tests that need a Docker daemon
fail in this sandbox and can be ignored. Prefer an in-process API test as a reproduction.

## How we rate severity

- Critical: unauthenticated access to the API, or escape from a `baseline`/`restricted`
  namespace or a VM guest to the host.
- High: crossing a namespace boundary, acting beyond a role or a token's scopes, reading
  another namespace's secrets.
- Medium: remote denial of service of the server or the scheduler, information leaks that do
  not include secrets.
- Low: hardening issues without a demonstrated impact.

## Anything to leave alone

Documented risks are out of scope: a namespace at the `privileged` level,
`allow_unisolated_guests = true`, exposing the API without TLS (Ring is meant to sit behind a
reverse proxy that terminates TLS), and an admin doing what an admin may do.
