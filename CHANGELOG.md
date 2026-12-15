# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Breaking
- **`GET /deployments` leaves out `deleted` deployments unless a `status` asks for them**, and so does `ring deployment list`: a deleted deployment is on its way out and used to crowd the listing until purged. `status=deleted` (`--status deleted`) lists them. See `UPGRADE.md`
- **List endpoints refuse a query parameter they do not know**, and an empty or invalid value, with a `400` problem naming it. `GET /deployments`, `/configs`, `/secrets` and `/volumes` used to ignore such a parameter, so a typo like `?namespaces=prod` listed every namespace and `?status=runing` listed nothing. `instances` takes only `true` or `false`. A database failure on `/deployments`, `/configs` or `/secrets` is now a `500` rather than an empty list, and every one of the four answers it as a problem (`detail`), `/volumes` included, which used to answer `{"error": …}`. See `UPGRADE.md`
- **The API refuses a request body with a key it does not know**, at any depth, with a `422` naming each one (`code: "body.unknown_field"`). Such a key used to be dropped silently, so a typo like `config.persistent_disc` deployed without the setting. `ring apply` no longer sends its own keys (`files`, `interpolate`, a config's `namespace` on update), which an older CLI does. See `UPGRADE.md`
- **A VM's image must lie under the new `[server.admission] allowed_image_paths` below the `privileged` level.** Any namespace could boot a VM on any host file Ring could read, a copy of another namespace's disk included. The list is separate from `allowed_host_paths`, so an image directory never becomes bindable. Namespaces running a VM on the server default level are set to `privileged` on upgrade. See `UPGRADE.md`
- **A VM's environment reaches only the systemd services listed in `config.environment_units`.** It used to reach every service of the guest, secrets included, through a global drop-in, so any unprivileged daemon of the image could read them. A listed service already running when cloud-init writes the drop-ins, or one whose drop-in was removed, is restarted once at the end of the first boot of each instance, so it holds the environment it is given now. A template (`worker@.service`) or a name ending in `-.service` is refused, since its drop-in would reach services that are not listed. See `UPGRADE.md`
- **A VM with a network is not started when Ring cannot isolate it** from the other guests and the host (no `CAP_NET_ADMIN`). It used to start anyway, with a warning. `allow_unisolated_guests = true` keeps the old behavior on a development host. See `UPGRADE.md`
- **The API listens on `127.0.0.1` by default.** It used to listen on the context's `host`, which `ring init` set to the machine's LAN IP, exposing plain-HTTP API to the network. The new `[server] bind` setting (or `RING_BIND`) chooses the address, and Ring warns when it listens beyond loopback. `ring init` now writes `127.0.0.1` as the context's `host`. See `UPGRADE.md`
- **A namespace refuses deployments that reach the host by default.** Each namespace has a security level, after Kubernetes' Pod Security Standards: `privileged` allows everything, `baseline` refuses privileged containers, host networking and `bind` volumes, and `restricted` also refuses containers running as root. Namespaces follow `[server.admission] default`, `baseline` unless set. The level is checked on `POST /deployments` and before each new instance. Namespaces already running such a deployment are set to `privileged` on upgrade. See `UPGRADE.md`

### Added
- `ring config inspect <name> --namespace <namespace>` inspects a config by its name. With an id, `--namespace` checks the config is in that namespace
- `GET /volumes` filters by `name`, like `GET /configs`
- `GET /healthz` reports the Ring `version`, so a client such as Kaptain can tell which fields the API knows before sending them
- `ring deployment list`, `ring config list` and `ring secret list` take `--namespace` more than once, for any of several namespaces. Giving it twice used to be refused
- **`GET /openapi.json`** serves an OpenAPI 3.1 document of the API, built from the same declarations as the routes, with the body of every request and success response. It needs no token. `documentation/reference/openapi.json` holds the copy of the current source
- A VM can be logged in to: `config.cloud_init` gives Cloud Hypervisor and Firecracker guests a hostname, SSH keys for the image's default user, extra users (with passwordless sudo if asked) and a cloud-config of your own, merged after Ring's. Removing a key, a user or sudo revokes it at the next boot. A stock cloud image used to boot with no way to log in
- A VM can keep its disk: with `config.boot_volume`, Cloud Hypervisor and Firecracker boot on a `block` volume of the namespace instead of a private copy of `image`, so the guest's data survives a crash, a redeploy or a scale to zero. The first boot fills the volume with a copy of `image`, grown to the volume's `size` (`POST /volumes` with `"backend_type": "block"`); a volume no one created is registered on first use. One VM uses a volume at a time: such a deployment takes one replica, is recreated rather than rolled, and another deployment booting on the same volume is refused. `DELETE /volumes/{id}` deletes the disk once no VM boots on it. A deployment stored with the former `config.persistent_disk` no longer starts new instances, and the API refuses the key (`deployment.config.persistent_disk.removed`): redeploy it with a `boot_volume`
- `/metrics` exposes the API's request duration, `ring_http_server_request_duration_seconds`, a histogram per method, route template and status code, for p50/p95/p99 per route in Prometheus. With `[server.telemetry.metrics]` enabled it is also pushed over OTLP as `http.server.request.duration`
- containerd publishes `ports`, through the CNI `portmap` plugin chained after `bridge`. A containerd deployment with published ports used to be accepted while the ports never opened. A port a host process already listens on is refused, as on Docker
- A deployment that keeps instances serving while another went down (a crash, a liveness check) or cannot start says why: it stays `running`, and its new `waiting` field gives the reason and message of the last failure until it has all its instances. `ring deployment list` shows `2 waiting: insufficient_resources` in the `Reason` column, `ring deployment inspect` adds a `Waiting` line, and the dashboard shows it beside the status
- `[server.admission] allowed_host_paths` lets `bind` volumes mount host directories under the listed paths at every security level, for storage a platform manages for its tenants
- An admin changes a namespace's security level with `ring namespace update <namespace> --security-level`, `PATCH /namespaces/{name}` or the dashboard's Namespaces page. Namespaces now report their `security_level`, and `ring namespace list` shows it
- A `deployments:exec` scope opens a shell with `ring deployment exec` or the dashboard's terminal. Exec used to require `admin`, so giving someone a shell gave them the whole server; the new scope can be limited to namespaces like the others
- The dashboard can create a deployment, from a form or as the raw `POST /deployments` body
- The dashboard can delete a deployment from its detail page, after an inline confirmation
- The dashboard's deployment page has a terminal that opens a shell in a running instance, like `ring deployment exec`
- The dashboard can create and delete secrets, and says which deployments still use one before deleting it anyway
- The dashboard can create, edit and delete configs, one field per file
- The dashboard can create and delete volumes
- The dashboard can create and delete namespaces
- The dashboard can create and revoke webhooks
- The dashboard can create, rotate and revoke personal access tokens
- The dashboard can create users, change their role and delete them

### Changed
- **Every request body error is an `application/problem+json` response.** Malformed JSON (`400`), an oversized body (`413`), a wrong `Content-Type` (`415`) and a body of the wrong shape (`422`) used to answer in plain text. A `422` now names the offending field in `violations[].property_path`. An unknown path answers a problem+json `404` instead of an empty body.
- `POST /deployments` refuses health checks that could hold the scheduler or never work: a `timeout` that does not parse (`1m` made every probe fail), more than 16 checks, or timeouts adding up to more than 60s, since the checks of every instance run one after the other and a hanging probe holds every other deployment for its whole timeout
- A start refused because the host is short on memory (`insufficient_resources`) no longer counts as a restart: it left `restart_count` growing while nothing ran, and with `on_exhaustion = "fail"` a busy host was enough to give a deployment up for good after `max_attempts`. It is now checked again within the restart policy's `base`, and its event is recorded once instead of on every check
- Docker and Podman container logs rotate: 3 files of 10 MiB per container by default. Docker never rotated them, so one chatty container could fill the host's disk. Set it with `max_log_bytes` and `max_log_files` under `[server.runtime.docker]` or `[server.runtime.podman]`, or `max_log_bytes = 0` to keep the daemon's own log settings. A daemon logging to `journald` or another driver that does not write files is left alone
- `POST /deployments` (and `ring apply`) now refuses what could only fail later: more than 1000 `replicas` (`4294967295` was stored as `-1` and started a container every pass until the host ran out), a name a container cannot carry, a namespace `ring namespace create` would refuse (the deployment used to create it anyway), and a host port another active deployment already publishes, which used to leave the second one backing off
- Ring uses rustls for HTTPS instead of the system's OpenSSL, and still trusts the system's certificate authorities. The binary no longer links `libssl`, so one built on a machine with a different OpenSSL version runs anywhere, and building it no longer needs the OpenSSL headers

### Security
- A list request limited to some namespaces, by a token's boundary or by `namespace`, now reads only those namespaces from the database. Every row used to be read, and filtered afterwards. Listing secrets no longer reads their values
- A VM image is opened once, and the file opened is the one admission allowed. Ring checked the image's real path, then opened it again by path to probe, copy or boot on it: a link swapped in between made it copy, or boot on, a file outside `allowed_image_paths`, another namespace's disk included. The copy and the squashfs probe now read the checked file, and a VMM booting on the disk itself (a boot volume, a squashfs root) inherits it open, so a guest reboot cannot reach another file either. The API's squashfs probe checks the file it opens against the same decision, after the caller was found allowed to create the namespace. A copy is written under a temporary name and linked into place once complete: it never overwrites, nor removes, an existing file, another instance's disk included, and a copy cut short leaves no file named like an instance's disk, nor removes another copy's temporary file. A boot volume's holder is recorded by the identity of the disk opened, so renaming a held disk and putting another file at its path no longer lets a second VM attach it. A holder record that cannot be read or parsed, or a socket directory entry that cannot be inspected, refuses the attachment with an error naming it, since it may hold the disk
- `POST /deployments` reads a Firecracker image (to refuse a squashfs with `cloud_init` or to fill a boot volume) only once the caller may deploy into the namespace and use the image. It read any host path first, telling a caller without access what the file held. A squashfs block device is now recognised too, and refused for a boot volume. An image the probe cannot open as admitted (missing, or swapped since the check) is refused with `deployment.image.unavailable`, instead of passing as an image that is not a squashfs: a boot volume redeploy would have removed the working deployment for one that cannot boot
- Two Cloud Hypervisor deployments whose ids share their first 8 characters could see each other's VMs, across namespaces: one listed the other's instances, logs and metrics, and its teardown stopped the other's VM. Ring found a deployment's VMs by that prefix; each instance now records the full id of its deployment. At startup, an instance started by an earlier version goes to the one deployment, deleted or not, whose id starts with its prefix; when several could own it, Ring leaves it alone for good, records the candidates in `<instance>.owner-ambiguous` so that purging one of them never hands the VM to another, and logs a warning naming the `<instance>.owner` file to write (surrounding whitespace is ignored). A startup pass that could not finish (the database or the socket directory unreadable, an owner that could not be written) is retried every 30 seconds, and until one finishes an instance without an owner fails the pass of the deployments it may belong to. An owner file Ring cannot read, an empty one, or a socket directory it cannot list fails the deployment's pass instead of hiding its VMs, which would have started others. Owner files are written whole or not at all
- Cloud Hypervisor disks are declared raw: left to autodetection, a QCOW2 image could make the VMM open a backing file anywhere on the host
- A stored deployment from before the stricter checks could still carry a relative or control-character mount destination, or a namespace usable as a path: both are now checked when its volumes are resolved. Volume names valid before keep working
- A Cloud Hypervisor VM with a volume made `GET /deployments` and the metrics endpoints hang until their 10 second timeout, for every user including admins: Ring mistook the VM's virtio-fs socket for its API socket and waited forever for an answer. Only API sockets are now taken for VMs, and calls to the Cloud Hypervisor API give up after 10 seconds for a query and 120 seconds for an action
- A VM `image` that is a FIFO or another special file blocked the scheduler for up to the apply timeout on each attempt. Both VM runtimes now refuse anything but a regular file or a block device before reading it
- A named volume whose name held a `/` or `..` reached outside the namespace's volume directory on Cloud Hypervisor, Firecracker and containerd: the API now refuses it, and the runtimes refuse such a name already stored
- The VM environment, secrets included, was also written in clear to `/etc/profile.d/ring-env.sh`, readable by every user of the guest, by cloud-init and by `ring-init` alike. The profile now loads `/etc/ring/env` (mode 0600) only when the shell may read it
- A mount destination with a quote or a backslash could break out of its field in the generated cloud-config. Values are now escaped, and a destination must be an absolute path without control characters
- A VM start cut short by the apply timeout could leave the cloud-init seed staging, user-data in clear, in the socket directory. Seeds are built under a temporary name and their leftovers are removed with the instance
- A token whose stored namespace list could not be read was let into every namespace, since an empty list means unrestricted. It is now granted nothing, as a token with an unreadable expiry already was
- A deployment could mount another namespace's named volume on Docker and Podman, and read or write its data, just by naming it: volume names are shared by the whole host. A volume Ring created for one namespace is now refused to the others (`spec_rejected`)
- A token limited to namespaces could mint a stream ticket for a deployment outside them and open its logs or a shell with it, since a ticket is not checked against namespaces when used. `POST /auth/stream-ticket` now authorises the stream it opens: the scope it needs and the deployment's namespace
- The dashboard sends a strict Content Security Policy, with the hash of its inline script, refuses to be framed, and sends `Referrer-Policy: no-referrer`, `X-Content-Type-Options: nosniff` and `Cross-Origin-Opener-Policy: same-origin`
- Any web page open in the browser could send requests through `ring dashboard`, which signed them with the operator's token. The local dashboard now answers only the browser that opened the link it prints, which holds a secret generated at each launch, and refuses requests from another origin or for another host name. It no longer has a login screen, and no longer adds the operator's token to `/login` and `/logout`
- The decrypted content of `secret` and `config` volumes was written to `/tmp/ring_configs`, readable by every user of the host. It now goes to a directory only Ring's user can enter: `$RUNTIME_DIRECTORY/configs` under systemd's `RuntimeDirectory=`, else `$XDG_RUNTIME_DIR/ring/configs`, else `/var/lib/ring/configs`. The Cloud Hypervisor and Firecracker `socket_dir`, which stages the same files for the guests, is restricted to `0700` as well. Add `RuntimeDirectory=ring` to a systemd unit to keep these files in memory
- A Cloud Hypervisor or Firecracker guest could reach every other guest, the host through its gateway, the host's private networks and link-local addresses such as `169.254.169.254`, and send packets with another guest's address. Guests now reach the Internet only: Ring installs the `RING-GUEST-FORWARD` and `RING-GUEST-INPUT` iptables chains with outbound NAT, and filters each tap's source address. Replies to the host's connections (health checks, published ports) and DNS still flow
- `GET /deployments` and `GET /deployments/{id}` returned the registry `config.password` to any token allowed to read deployments. The API no longer returns it; it reads back as `null`

### Fixed
- A Cloud Hypervisor or Firecracker job could run again after finishing: when the scheduler failed to store its `completed` or `failed` status, it removed the job's VM anyway, and the next cycle, still reading the job as progressing and seeing no instance, started a new one. The VM is now kept until the status is stored
- `GET /namespaces`, `GET /namespaces/{id}/audit` and `GET /deployments/{id}/logs` answered a database failure with an empty list, which read as "nothing there". They now answer a `500` problem. `GET /deployments/{id}/logs` also answers `404` for a deployment that does not exist, as documented, instead of an empty list, and `PUT /users/{id}` answers a database failure with a `500` instead of a `404`
- `ring config inspect --namespace` was accepted and ignored: it inspected the config of the id given, whatever its namespace
- The CLI encodes the values it puts in a list request: a namespace, status or reason holding `#`, `&` or `+` used to cut the query short, add a parameter or turn into a space, so `ring deployment list --namespace 'prod#old' --status failed` listed every status. `ring apply` looked its configs up the same way. `ring namespace audit --limit` takes a number only
- `ring server` without a subcommand shows its help. It used to fall back to `start` and panic while reading `--dashboard`, an option only `start` declares. `ring server start` is unchanged
- A VM start cut short, by the apply timeout or a Ring stop, no longer leaves a VMM without a guest counted as a running replica, nor a half-copied disk counted as an instance that exited (a job then read as succeeded). Each start is marked until it finishes; the next pass stops and removes what an unfinished one left. A Firecracker start that failed after spawning its VMM (a network slot claim) also stops the VMM now. The cleanup of a failed or abandoned Firecracker start deletes a tap only when the instance holds its network slot: it used to delete the tap of the slot its id hashes to, which could be another VM's, live. A stop no longer waits on a VMM API that never answers: the graceful shutdown is bounded to 3s, then the process is killed. `socat` and `virtiofsd` are killed when a start is cut short while waiting on them, and those a crashed server left are killed with their instance. Ring records each helper it spawns in `<instance>.<role>.helper`, with its pid and start time, and kills only the recorded process, so an operator's own `socat` to a guest, or a process that reused the pid, is never signalled. On Firecracker re-adoption, a forwarder from a Ring without records is killed only when its whole command line, listen address and guest address together, is the one Ring builds. A Firecracker instance whose start has not finished is no longer listed nor re-adopted, and a start whose marker cannot be removed is stopped and reported as failed instead of being stopped by the next pass
- A reboot from inside a VM no longer removes the SSH keys and sudo rules `config.cloud_init` gave it. Ring had cloud-init revoke them at every boot, while cloud-init sets them up once per instance; the revocation now runs once per instance too
- Cloud Hypervisor guests with stock cloud-init (Ubuntu, Debian cloud images) now get their environment, network and mounts. Ring built the cloud-init seed as ext4, which cloud-init's NoCloud datasource ignores: it only reads vfat or iso9660. The seed is now vfat, built by Ring itself, so `mke2fs` is no longer needed on Cloud Hypervisor hosts. `cidata_format = "ext4"` under `[server.runtime.cloud_hypervisor]` keeps the old format for guest kernels without vfat
- A containerd instance could fail to start when something deleted an object from the same containerd during its creation (Ring itself, `nerdctl`, a Kubernetes node on the host): the garbage collector removed its fresh snapshot before the container referenced it, and the task failed on `no such file or directory`. Ring now holds the snapshot under a lease, expiring after 10 minutes, until the container exists
- A deployment on the host's network (`network.mode: host`) with health checks was rolled: the new container could not bind the ports the old one held, died on `address in use` and was retried while the old one kept running, so the update never landed. It is now recreated, as a deployment publishing a host port already was
- An instance whose image was still being pulled kept the memory admitted for it reserved: the next pass refused that very instance on its own reservation, and any other deployment needing the memory, until the pull ended or the reservation expired. A start that does not get its instance running now gives its reservation back
- A config update whose request was cut short after the config was stored (a client that hung up, a server stopped) left the deployments mounting it on the old content: `live` files were not rewritten and `rollout` deployments not redeployed, and nothing caught up. The change is now recorded with the update and the scheduler finishes it
- After the disk filled up during a database write, Ring failed every later write with `database is locked` until it was restarted, and lost writes it had already confirmed. Writes now resume once there is room again
- Replicas started one after the other could all be admitted on the same free memory, before the first had allocated its own, and the OOM killer settled it later. Each admitted instance now reserves its memory for 60 seconds, and later admissions count those reservations
- A server stopped while upgrading a database created before the sqlx migrations could never start again: it ran the first migration against the existing schema. The upgrade is now done in one transaction, and a database left in that state is repaired on the next start
- On Cloud Hypervisor and Firecracker, a job that finished just before Ring stopped could run again on restart: its VM was removed before the job's end was stored. The end is now stored first
- A token rotation that failed half-way revoked the old token without creating the new one, leaving the caller with no working token. The old token is now revoked only when its replacement is stored
- A redeploy that replaces its predecessor at once (`force`, a job, no health checks, a published host port) marked it deleted before storing the new deployment: when that failed, the service was gone with nothing in its place. Both now happen together or not at all, and two redeploys of the same name sent at once can no longer start two competing rollouts
- A wall clock stepping back (NTP correcting at boot) stretched every pending restart backoff by the size of the jump. A retry is no longer delayed beyond the restart policy's `cap`
- When the runtime refused to remove an instance whose health check failed, Ring counted a restart anyway and forgot the instance, which kept serving unhealthy. It is now kept, and its removal retried
- A rolling update whose runtime failed to list the old version's containers, even once, took that failure for an empty old version: it was deleted with its containers still running, and Ring never removed them. The drain now waits for the next cycle
- One image pull that hung stopped Ring from reconciling every other deployment until Docker gave up, up to 2 minutes with a registry that answers slowly: a crashed instance elsewhere stayed down meanwhile. On Docker and Podman, pulls now run in the background, and the deployment waits as `pending` with an `image_pull_started` event
- Deleting a namespace that held only volumes was allowed, leaving them orphaned and handed to whoever recreated the name. A namespace holding volumes is now refused like one holding deployments, secrets or configs
- A rolling update whose new version had been ready, then started failing its readiness check, still drained the old version at the rollout deadline, leaving only the broken one. The old version now keeps serving while the new one fails
- Two readiness checks of the same type (a cheap and a deep `http` probe) never let a deployment become ready, so its rollout never finished; and one ready instance could stand for another that had not been probed yet. Readiness is now tracked per check and per instance, and every running instance must pass every readiness check
- On containerd, an instance whose CNI plugin failed still started, and counted as running while nothing could reach it; a plugin that hung held a thread forever, on every retry. A failing plugin now fails the start with the `network` reason, and a plugin is killed after 30 seconds
- containerd instance logs were never rotated and could fill the disk. They now rotate past 10 MiB, 3 files kept, set with `max_log_bytes` and `max_log_files` under `[server.runtime.containerd]`, and `ring deployment logs` reads the rotated files
- On containerd, removing an instance reported success even when containerd had not removed it (containerd restarting mid-way): a rolling update then finished with the old instance still running and nothing left to remove it. An instance is now reported gone only once containerd confirms it, and is retried otherwise
- On containerd, a deployment mounting a named volume failed to start unless its host directory had been created by hand, and two namespaces naming the same volume shared it. Ring now creates it, one directory per namespace: `/var/lib/ring/volumes/<namespace>/<name>`. See `UPGRADE.md`
- A Docker, Podman or containerd daemon that did not answer when Ring started was left out until Ring was restarted: its deployments were never reconciled (Docker coming up after Ring at boot left every Docker workload down), while `/healthz` said `UP`. Ring now retries it every 30 seconds and picks its deployments up once it answers, and `/healthz` reports `DEGRADED` with the runtime `DOWN` meanwhile
- Creating a user with a taken username made a second account that could never log in, and the response showed the first account's id. A taken username is now refused with `409 Conflict`, on creation and on rename. Duplicates already stored keep their accounts, all but the oldest renamed `<name>-<start of id>`
- Two servers pointed at the same database both reconciled every deployment, starting replicas twice over and delivering every webhook twice. A second server now refuses to start, naming the process that holds the database
- Following logs live in the dashboard needed an `admin` token, since it goes through a stream ticket that only `admin` could mint. Any token that can read the deployment can now follow its logs
- `POST /configs` accepted any `data`, such as plain text, that no `type: config` volume could mount, and that every later `PUT` (`ring apply` included) then refused. Both now require a JSON object mapping keys to string contents, and `PUT` no longer accepts other JSON values such as arrays or numbers. Configs already stored in another shape can still be read and deleted; updating one requires fixing its `data`
- The dashboard lost its font: it loaded Inter from `rsms.me`, which its new Content Security Policy blocks. The font is now served by the dashboard itself, so the browser no longer contacts a third party either
- The dashboard's live log tail showed nothing: its proxy waited for a response to end before passing it on, which a followed log stream never does, and cut every request after 60 seconds. Responses are now streamed through as they come, with only a connect timeout, and WebSocket connections are relayed too
- Two Cloud Hypervisor VMs whose instance IDs hashed to the same subnet silently shared one tap and one host IP, and tearing one down cut the other's network; on Firecracker the second one failed to boot. A VM now claims a free /30 when it boots, kept under `<config dir>/net-slots` so a restarted server finds it again. VMs booted by an earlier version keep their subnet
- `ring apply` gave a deployment that leaves out `replicas` zero instances instead of the documented one, so it stayed `pending` without a word. It now defaults to `1`. A worker with an explicit `replicas: 0` gets a warning from `ring apply` and a `zero_replicas` warning event
- A port published by a Cloud Hypervisor or Firecracker VM stopped answering after a few hundred connections: `socat` logged each one to a pipe nobody read, and blocked once it was full. Its output, and that of `virtiofsd`, is now read and logged at debug level
- A rolling update of a deployment with `replicas` of 2 or more never finished: the old deployment started a new instance each time the rollout removed one, so it never reached zero and both versions kept running. The old deployment now starts no instance while it is being drained
- A deployment whose secret or config could not be resolved was no longer reconciled at all: its crashes were not counted, its extra instances were not stopped and its health checks were suspended, while an error event was written on every scheduler cycle. Only the start of a new instance is now held back, as `backing_off` with `config_missing`, and the error is reported on the restart delays
- A deployment replacing another one was started while the one it replaces still had instances, when their teardown failed or timed out: both could mount the same volume at once. It now waits until the instances it replaces are gone
- Deleting a secret without `force` succeeded while active deployments still used it. It is now refused with `409 Conflict` when the secret is used in a deployment's `environment`, a `secret` volume or `config.image_pull_secret`

## [0.13.0] - 2026-11-04

### Breaking
- **A deployment's status is split into a status and a failure.** `status` now only says where a deployment is in its lifecycle: `pending`, `progressing`, `running`, `backing_off`, `completed`, `failed` or `deleted`. A new `failure` object gives why it is backing off or failed, as a `reason` (`crash_loop`, `run_failed`, `image_pull`, `spec_rejected`, `config_missing`, `insufficient_resources`, `network`, `file_system`, `readiness_timeout`, `error`) and a `message`; it is `null` in any other status. Consequences when upgrading:
  - the former error statuses (`crash_loop_back_off`, `image_pull_back_off`, `create_container_error`, `config_error`, `insufficient_resources`, `network_error`, `file_system_error`, `error`) become `backing_off` with the matching reason. A client, script or alert matching them must match `status` and `reason` instead; the API and `ring deployment list` filter on both
  - the `deployment.status_changed` webhook carries `old` and `new` as a `status` and a `failure` each, with `schema_version` 2
  - `ring_unhealthy_deployments` gains a `reason` label, and its `status` label takes the new values
  - a CLI and a server from either side of this release still work together, except for what the older side doesn't know: a v0.12 server keeps its former statuses, reports no `failure` and silently ignores a manifest's `restart:`, and a v0.12 CLI can't filter on `reason`
  - **workers are retried on the first scheduler tick after the upgrade**: those left `failed` (a readiness deadline, a missing firmware) and those left `completed` after exiting 0 were never reconciled again, and every deployment landing in `backing_off` starts over with a fresh counter. A `failed` job stays failed
- **A failing worker is no longer given up after 5 restarts.** By default it keeps being retried, at most every 5 minutes, until it runs. Set `on_exhaustion = "fail"` in `[server.restart]`, or in a deployment's `restart` block, to mark it `failed` after `max_attempts` failures as before
- **A worker that exits 0 is restarted** like one that fails, instead of being marked `completed` and left down: a service that shuts down cleanly on `SIGTERM` (host reboot, runtime restart) came back only on the next `ring apply`. Only a job can be `completed`

### Added
- A restart policy, set by `[server.restart]` and applied the same way on every runtime: a failed worker is restarted after a random delay below a bound that doubles from `base` (`10s`) up to `cap` (`5m`), and its attempt counter resets once it has run for `stable_after` (`10m`). The restart state is stored, so restarting the server no longer resets the delays
- A deployment's `restart` block overrides `[server.restart]` key by key, and is checked at `ring apply` time: an unknown key, a key that means nothing for the deployment's kind or a `cap` below `base` is refused. Durations go up to `365d`
- A job's `backoff_limit` (default `0`) sets how many times a run that exited non-zero is run again. A job that cannot start (image, config, memory) is retried without limit, since nothing ran. A finished job keeps its instance and logs on Docker, Podman and containerd
- `ring deployment inspect` shows a deployment's status and failure
- `config.restart_interval` replaces a deployment's instances once they reach a given age (e.g. `24h`), for processes that leak memory without ever failing a health check. One instance at a time, never during a rolling update, and without counting toward `restart_count`. Docker, Podman and containerd workers, at least `5m`. Each replacement is recorded as a `scheduled_restart` event, and `ring deployment inspect` shows the interval
- containerd supports `on_change: live` and `reload_signal`, which were refused on it
- containerd honours `config.stop_timeout`, which was refused on it: the grace period is recorded on the container when it is created and waited for when the instance is stopped
- containerd reports CPU usage, from each task's cgroup v2 CPU time between two readings, so its deployments can be autoscaled on cgroup v2 hosts; `autoscale` was refused on it. On a cgroup v1 host the metrics stay empty rather than being read with the v2 layout, which reported wrong memory figures, and `autoscale` is still refused
- Firecracker boots squashfs images: the image is shared read-only by every microVM of the deployment, each with its own sparse writable layer stacked over it by `ring-init`, a static binary booted as the initramfs and published with the release. A squashfs is recognised by its content; ext4 images keep being copied per instance. Configured with `init_path` and `overlay_size_mib` under `[server.runtime.firecracker]`
- A Firecracker microVM booted from a squashfs image gets its `environment` and `volumes` from `ring-init`, on a small read-only disk, instead of from cloud-init, which the squashfs images of the Firecracker CI do not ship. The environment lands in the same files cloud-init writes. ext4 images keep using cloud-init
- `ring doctor` warns when the Firecracker runtime lacks what squashfs images need: `ring-init` at `init_path`, or squashfs, overlayfs and devtmpfs in the kernel
- Health check results record the instance they probed, returned as `instance_id` by `GET /deployments/{id}/health-checks`. `restart_interval` uses it: a failure from an instance that is already gone no longer holds the next replacement back, and the readiness that lets it proceed has to come from the replacement itself

### Changed
- `GET /node/get` answers `500` when the host's information cannot be read
- A Docker container in the `stopping` state counts neither as live nor as ended, like one being removed
- A readiness deadline no longer fails a worker: its instances are recreated on the restart delays, `backing_off` with `readiness_timeout`, and the deadline counts from the start of the current run
- `insufficient_resources` and a crash loop are retried on the restart delays instead of leaving the deployment as it is
- A replica that fails to start while others still serve keeps the deployment `running`: only the next start waits. The new deployment of a rolling update still backs off, so the one it replaces is not drained meanwhile
- A job always replaces its predecessor immediately, even with health checks: a job runs once, so a rolling update has nothing to hand over

### Fixed
- A Docker container was also attached to Docker's default bridge network, which every namespace shares. It is now attached to its namespace's network only
- **The Docker network of an unused namespace is released.** It used to stay forever, holding a subnet from the daemon's address pools, until no new network could be created. Ring now removes it once no deployment is left in the namespace, and at startup for those a previous run left behind.
- `ring doctor` failed on a host without `xorriso`, which Ring no longer uses, and did not check `mke2fs`, without which a Cloud Hypervisor or Firecracker microVM cannot start. It now checks `mke2fs` on both runtimes
- Bump `rustls-webpki` to 0.103.16 for RUSTSEC-2026-0382, and `tokio` to 1.54.1 for RUSTSEC-2026-0386
- A Cloud Hypervisor or Firecracker microVM that crashed kept its socket and was never restarted; it is now counted and restarted like a crashed container. Stopping a microVM also stops its VMM process
- When a runtime cannot list a deployment's instances, the scheduler skips the deployment for that pass instead of starting duplicates, and a deleted deployment is kept until its instances are really gone
- Stopping a Firecracker microVM, or cleaning up after it failed to boot, could signal another process that had since been given the pid of a Firecracker process already gone
- Bump `rustls` to 0.23.46 for RUSTSEC-2026-0346, RUSTSEC-2026-0347, RUSTSEC-2026-0348 and RUSTSEC-2026-0349
- Replace dependencies that are no longer maintained: `serde_yaml`, deprecated and archived along with its `unsafe-libyaml` parser, by `serde_norway`, a maintained fork with the same API that reads `ring apply` manifests; `inquire` 0.9 drops `fxhash`; newer `validator_derive` and `getset` drop `proc-macro-error2`
- A user label named `ring_deployment` replaced the label Ring uses to find a deployment's containers (Docker, Podman and containerd), so Ring lost track of them. Ring's own labels now take precedence over the user's
- `ring doctor` checked the network capabilities of the Firecracker runtime on the `firecracker` binary, reporting a failure and suggesting a `setcap` on the wrong file: Ring creates the microVMs' taps itself, so it is `cap_net_admin` on the Ring binary that is checked now
- On containerd 2.x, Ring did not see a deployment's running instances and created a new one on every scheduler cycle: `ListTasks` no longer fills a task's container id, which the instances were matched on. They are now matched on the task's own id when the container id is empty
- The per-deployment resource totals overflowed when instances report an unlimited memory limit (`u64::MAX`, as containerd does), panicking the stats refresh in debug builds and reporting a wrong total otherwise. Totals now saturate
- A config mounted with `on_change: live` could be put back to its previous content: an instance created while the config was being updated wrote the content the scheduler had read before the update over the new one. Only the first instance now creates the file, and updates of the config are applied one at a time from the stored config, so two updates in quick succession leave the latest content
- A deployment deleted while the scheduler was handling it no longer gets a status change announced (deployment event and webhook) for a status it never took
- Deleting a deployment no longer writes back its image digest and rolling parent from the copy the delete loaded, which could undo a change the scheduler had just made, such as the end of a rolling update

## [0.12.0] - 2026-10-02

### Added
- `on_change` on `config` volumes sets what an update of the config does to the running deployments: `none` (the default, and the behaviour so far) leaves them alone, `rollout` redeploys them as a re-applied manifest would (rolling when the deployment allows it), and `live` rewrites the mounted file under the running instances without restarting them (Docker and Podman). With `live`, `reload_signal` (`SIGHUP`, `SIGUSR1` or `SIGUSR2`) is then sent to each instance's main process, for applications that reload on a signal. Each action is recorded in the deployment's events
- `PUT /configs/{id}` accepts `skip_deployments`, the deployments the caller redeploys itself; `ring apply` sets it so a manifest carrying both a config and the deployments mounting it rolls them once instead of replacing them
- A `ring apply` manifest may carry `configs:` alone, to update configs without redeploying anything

### Fixed
- Deleting a deployment could be silently undone: the scheduler writes back the deployment it loaded at the start of its cycle, and a `DELETE` landing during that cycle was overwritten by the stale status, leaving the deployment running after the API had answered that it was deleted. A deleted deployment can no longer change status
- `POST /deployments` answers `503` when the requested runtime is not loaded on this node (disabled, or unreachable when the server started), instead of accepting a deployment the scheduler would never run, which stayed `creating` with no explanation

### Changed
- Building from source uses the Rust version pinned in `rust-toolchain.toml` (1.99.0), which rustup installs on the first build, so a new stable release can no longer break the build or its lints without a code change

## [0.11.0] - 2026-10-01

### Breaking
- **Role-based access control replaces the flat user/admin model.** Accounts now hold `admin`, `operator` or `viewer`, and a login session is issued the scopes of its role. Previously every login was minted with full-access scopes, so any authenticated user could do anything regardless of their role. Consequences when upgrading:
  - accounts that were `user` become `viewer` (read-only); promote them with `PUT /users/{id}` `{"role":"operator"}`
  - **every existing session and API token is revoked** by the migration, since a token carries the scopes it was minted with and is never re-evaluated. Everyone must log in again and re-issue their tokens
  - **changing your own password now requires `current_password`** (`ring user update --current-password`), and your own username and password can only be changed from a login session: an API token is refused with `403`, whatever its scopes. A password change signs out the account's other sessions, and an admin reset signs out all of them; API tokens are kept
  - **deploying into a namespace that does not exist now requires `namespaces:write`.** Ring still auto-creates the namespace, but only for a caller allowed to create one; a token holding `deployments:write` alone returns `403` instead of provisioning one implicitly. Roles are unaffected (`operator` and `admin` both hold the scope); add `namespaces:write` to any narrow PAT that relied on implicit creation, or create the namespace up front

### Added
- `config.stop_timeout` sets how many seconds an instance is given to exit after the stop signal before it is killed (Docker and Podman). The runtime default of 10s was the only option, which is short for a database that flushes on shutdown. Refused when it reaches `RING_APPLY_TIMEOUT`, and on runtimes that would ignore it.
- `ring deployment exec` runs a command, or opens an interactive shell, inside a running instance (Docker runtime; other runtimes report that they do not support it). Opt-in via `[server.exec] enabled = true`, and a server with it off answers `501`. Full terminal behaviour: raw mode, live resize, and the command's exit code becomes the CLI's, so `ring deployment exec app --no-tty -- test -f /ready && …` composes like a local command. Sessions are bounded by a concurrency limit and by duration and idle timeouts, because a container runtime offers no way to kill an exec once started: past those limits Ring stops relaying and frees the slot. Exec reaches only instances Ring manages (the container's ownership label is re-checked before the session opens), and an exec stream ticket cannot be replayed against logs, or the reverse. Requires an `admin` token rather than `deployments:write`, since a shell reads every mounted secret, and each opened session is written to the namespace audit trail
- Horizontal autoscaling, opt-in per deployment via an `autoscale` block (`min`, `max`, `target_cpu`): Ring adjusts the instance count from the average CPU per instance instead of holding `replicas` fixed. A deployment without the block never has its count changed by Ring, so an external controller can keep owning the count for its own deployments. `replicas` stays as the manifest declared it (the decision lives beside it), so re-running `ring apply` does not fight the autoscaler, and a rolling update carries the current capacity over to the new deployment. Decisions move one instance at a time, ignore CPU within 10 points of the target, wait 60s before adding and 300s before removing, and hold entirely when metrics are missing or older than 120s. Rejected for `kind: job`, for host networking with `max` above 1, and on the containerd runtime, which does not report CPU usage yet
- Role-based access control: `admin` (full access), `operator` (read everything, write deployments, configs, secrets, volumes, webhooks and namespaces) and `viewer` (read-only). Changing an account's role revokes its sessions and tokens so the change takes effect immediately, and the last remaining admin can be neither demoted nor deleted (`409 Conflict`)
- `volumes:read` and `volumes:write` scopes: the `/volumes` routes were not mapped to any scope, so deny-by-default made them admin-only and an `operator` could not manage the volumes of the workloads it administers
- OpenTelemetry distributed tracing (opt-in) via `[server.telemetry.traces]`: `ring server start` exports spans over OTLP/gRPC — one per HTTP request (stable HTTP-server semantic-convention attributes) and one per productive scheduler cycle. Endpoint, `service.name` and sampler are configurable, standard `OTEL_*` env vars override the TOML, and an unreachable collector degrades gracefully instead of failing the server
- OpenTelemetry metric export (opt-in, push) via `[server.telemetry.metrics]`: periodically pushes the per-deployment resource gauges (CPU, memory, network, disk, PIDs, instance and restart counts, labelled `{deployment, namespace, runtime}`) over OTLP/gRPC, read from the same stats cache the Prometheus `/metrics` endpoint uses so no extra runtime round-trip is added. Endpoint, `service.name` and push interval are configurable
- OpenTelemetry log export (opt-in, push) via `[server.telemetry.logs]`: bridges the server's log events to an OTLP/gRPC collector in addition to the console. Each telemetry signal (traces, metrics, logs) is independently toggled; all three degrade gracefully when the collector is unreachable
- `network.mode: host` is now accepted on the Podman runtime, not just Docker: Podman shares the Docker-compatible lifecycle and honours `NetworkMode: host`, so the container binds the host's network stack directly (Cloud Hypervisor and Firecracker still reject host mode)
- `RING_LOG_FORMAT=json` switches the console logger to structured JSON (one object per line) for log shippers and structured ingestion; the default stays human-readable text. Independent of OTLP log export
- `ring completions <bash|zsh|fish>` prints a shell completion script, so `<TAB>` completes commands, subcommands and flags. Generated from Ring's own command tree, so it never drifts from the CLI it ships with; regenerate after upgrading to pick up new commands

### Fixed
- The scheduler now reconciles deployments oldest first by explicit order. A replaced deployment has to lose its containers before its successor's are created, since both may mount the same volume; that ordering only held because an unordered query happened to return rows as inserted, and an index on `status` would have started the successor first.
- Webhook delivery now checks every address the subscriber's host name resolves to, and refuses to connect when any of them is loopback, link-local or unspecified. IPv4-mapped IPv6 addresses are held to the IPv4 rules, and delivery no longer goes through an HTTP proxy
- Bump `rustls` to 0.23.45 and `rustls-webpki` to 0.103.15 to pick up the fix for RUSTSEC-2026-0285
- The `/volumes` handlers never enforced a namespace boundary. This was masked while the routes were unreachable except by `admin`; with `volumes:*` scopes now granted to roles, a namespace-scoped token could otherwise have listed, read, created or deleted volumes in namespaces it was not allowed into (`host_path` included). `create`, `get`, `delete` now check the boundary and `list` filters by it, matching the deployments/configs/secrets handlers

### Changed
- `ring server start` shuts down gracefully on `SIGTERM` / `Ctrl-C`: it stops accepting new API connections, drains in-flight HTTP requests, tears down the scheduler, and exits on its own instead of being killed abruptly. Managed workloads keep running and are reconciled again on restart

## [0.10.0] - 2026-07-04

### Added
- Readiness health checks accept a `start_period` grace window: readiness failures during a slow build/boot no longer trip the rollout deadline (effective budget becomes `start_period + RING_ROLLOUT_DEADLINE`), and the value is forwarded to Docker's native `HEALTHCHECK start_period` (#183)
- containerd runtime over native gRPC: index/entrypoint resolution for multi-arch images, CNI networking, logs, command health checks (#144)
- Podman runtime, opt-in under `[server.runtime.podman]` (#139)
- Firecracker microVM runtime (experimental): boot, networking, outbound NAT, restart reconciliation (#142, #146, #147)
- Firecracker reaches Cloud Hypervisor parity for observability: serial console log read/stream (#167), per-instance CPU/memory/network/disk/pid metrics (#168), and copy-truncate console-log rotation (#169)
- Firecracker `kind: job`: boot one VM, mark `completed` when the guest reboots (which exits the VMM); artifacts reaped, terminal status sticky (#170)
- Firecracker volumes via virtio-block: bind/named/config/secret mounts realised as ext4 images attached as extra drives and mounted by cloud-init; named volumes persist, ephemeral ones are reaped
- Public Prometheus `/metrics` endpoint exposing inventory and queue gauges, plus background-refreshed per-deployment runtime resource usage (#164)
- `ring_unhealthy_deployments` metric broken down by namespace and status (#179)
- Pull private images using the server host's Docker credentials via `use_host_auth`, gated by a server-side `use_host_registry_auth` flag and `host_registry_config` path; resolved for Docker and containerd (#173)
- Pull private images via `image_pull_secret`, resolving a stored secret into registry credentials at schedule time; mutually exclusive with other credential sources (#174)
- `apply`: reference a config payload from an external file with `files:`, kept verbatim unless `interpolate` is set (#172)
- Scoped API tokens (PAT) with per-scope and per-namespace enforcement, plus `ring token` CLI (#134)
- Outbound webhooks with HMAC-signed delivery and a durable event queue, plus `ring webhook` CLI (#135)
- First-class Volume entity: `/volumes` CRUD and `ring volume` CLI (#112)
- `ring logout` and `POST /logout` to revoke the session; login now prompts for username/password when flags are omitted (#150, #154)
- `ring init` runs `ring doctor` pre-flight checks for the selected runtime; `--runtime firecracker` now supported (#148)
- Filter deployments by label (#129)
- UDP port forwarding via `ports[].protocol` (#133)
- Load `config.toml` from `--config` or `RING_CONFIG_FILE` (#145)

### Changed
- Runtimes are opt-in via a top-level `[server]` table; Docker is no longer enabled by default (#138)
- An instance only reaches `running` once its readiness checks pass (#136)
- Login session unified into the token table (`user.token` dropped) (#150)
- `apply` warns on fields the Cloud Hypervisor runtime silently ignores (#130)
- Extracted `auth` into its own config module (#137)
- Split `runtime`/`hypervisor` modules, migrated to `tracing`, dropped dead deps (#141, #143)
- `deployment list` resolves instances in one bulk runtime call instead of one per deployment (#180)

### Fixed
- A host-network worker stuck in `Creating` with a live container has its `restart_count` reset instead of being counted against the crash-loop bound (#185)
- A worker that exits 0 is marked `Completed` instead of being recreated indefinitely (#181)
- `deployment list` reports all container states so finished jobs remain visible (#182)
- Docker workers honour `MAX_RESTART_COUNT` and stop restarting once the bound is reached instead of looping indefinitely (#177)
- Health-check phase is keyed on the pre-cycle status so liveness checks run on the right instance state (#175)
- Firecracker allocates guest networking unconditionally (not only when a port is published) and connects to the base vsock socket for host-to-guest calls (#171)
- `apply` updates existing configs instead of skipping them
- Podman crash loops are now detected via reconciliation and reach `CrashLoopBackOff`; no more `event channel disconnected` log spam every tick (#159)
- `apply` manifests can set `user`/`group` again (deployment config typed as a struct) (#161)
- `Always` pull policy is honoured for credential-less (public) images (#162)
- Docker CPU percentage no longer reports near-zero from one-shot stats (#156)
- containerd probes CNI plugin dirs instead of assuming `/opt/cni/bin` (#158)
- `user list` renders rows with null `updated_at`/`login_at` instead of an empty table (#155)
- A server-only `config.toml` without `[contexts]` is now accepted (#153)
- Firecracker re-adopts instance networking and re-spawns port-forwarders across `ring-server` restarts (#151)
- Host-port deployments now recreate instead of rolling, avoiding the `port already allocated` loop (#140)
- Actionable error when a Cloud Hypervisor `command` health check can't reach `ring-agent` (#131)
- Cloud Hypervisor VMs survive a `ring-server` restart instead of being orphaned (#132)

## [0.9.0] - 2026-06-03

### Added
- Web dashboard (SvelteKit): overview, deployment detail with live metrics, health-check history, streamed logs and events, node page, read-only namespaces/secrets/configs, theme toggle (#91, #92, #117, #122, #123, #124, #127, #128)
- Host-memory admission control — deployments that don't fit go to a terminal `insufficient_resources` status instead of being OOM-killed
- `volumes: type: secret` — mount a secret as a read-only file (#107)
- `configs:` block inline in `ring apply`; publishable ports with `host_ip` (Docker + CH) (#105, #106)
- `ring init` — interactive setup (runtime + port, generates `RING_SECRET_KEY`), scriptable via `--runtime` / `--port` (#83, #125)
- `ring node get` — host information for the server's machine
- Delete multiple deployments in one command (#114)
- Startup banner showing API/dashboard URLs and registered runtimes (#121)
- Semantic CLI colours and aligned tables (ANSI dropped in pipes / `NO_COLOR` / `--output json`) (#101)

### Changed (breaking)
- All write endpoints (`/deployments`, `/users`, `/namespaces`, `/secrets`, `/configs`, `/login`) now return RFC 7807 `application/problem+json` with a `violations[]` array and stable `code` slugs; every failure is reported in one pass. Replaces the legacy `{"message"|"error"|"errors": …}` shapes (#88, #89, #90)
- `DeploymentStatus` is now snake_case everywhere in the JSON API and DB (e.g. `CrashLoopBackOff` → `crash_loop_back_off`); migration `20220101000015` rewrites existing rows. Update scripts matching the old PascalCase values (#85)
- CLI commands exit non-zero on failure with a categorised code (auth/connection/not-found/conflict) instead of silently exiting 0 (#99, #100, #116)

### Changed
- `ring apply` / `ring namespace create` / `ring secret create` render RFC 7807 violations with their property paths instead of a raw status line (#89)
- Failed Docker image pulls surface an actionable reason (auth refused / registry unreachable / not found) instead of a raw daemon dump (#95)

### Fixed
- Scheduler no longer gets stuck cleaning up a deleted deployment whose referenced secret/config/volume was removed (#118)
- `CreateContainerError` converges to `CrashLoopBackOff` instead of looping forever; orphan containers cleaned up on create/connect-network failure; `kind: job` create errors converge to `Failed` (#84, #86, #87)
- Secret names accept env-style uppercase + underscore (#103)

### Security
- IDOR fix on `PUT`/`DELETE /users/{id}` — a user could modify or delete another (#94)
- Unique random salt per password hash (was deterministic — identical passwords produced identical hashes) (#97)
- Single fail-closed auth middleware at the router; namespace-scoped audit log for create/update/delete (#96, #98)
- Dependency bumps closing OpenSSL CVEs (#115)

### Internal
- CI: clippy is now blocking (`-D warnings`); added a dashboard lint job (biome + svelte-check) (#119)
- Presentation helpers (`style`, `output`, `problem_json`) moved into a `cli` module; shared `OutputFormat` for `--output` (#126)

## [0.8.0] - 2026-05-12

### Added
- Cloud Hypervisor readiness gate: rolling updates wait for the new instance to be ready before draining the parent, with Docker `HEALTHCHECK` translation so the gate applies to both runtimes (#72, #73)
- Cloud Hypervisor `kind: job`: boot one VM, mark `Completed` on guest shutdown (#67)
- Cloud Hypervisor command health checks via in-guest `ring-agent` over vsock (real exit code) (#69)
- Cloud Hypervisor full stats parity: CPU, memory, network, threads and disk I/O (disk I/O degrades to zero on hardened hosts) (#70, #78)
- Cloud Hypervisor console log rotation (size-based, configurable) (#77)
- Cloud Hypervisor host-port conflict detection before VM boot (#74)
- Cloud Hypervisor `ring doctor` socat check (#68)
- Docker host network mode (`network_mode: host`) (#79)
- Configurable anti-flap window (`min_healthy_time`) per health check (#76)
- Filter configs by name (`GET /configs?name=...`)
- `ForceReplace` event when a rolling update is skipped (#71)
- Log level classification for kernel, cloud-init/systemd and firmware markers (#80)
- E2E coverage for Docker and Cloud Hypervisor scenarios (#66)
- Documentation restructured to Diátaxis; Sozune added as recommended HTTP proxy
- Pre-built release binaries (`ring` + `ring-agent`) attached to each tagged release (#81)

### Changed
- Health checks (Docker + CH) migrated to a shared `probe` module
- E2E tests split into `tests/e2e/docker/` and `tests/e2e/cloud-hypervisor/`
- Cloud Hypervisor stats and logs marked **Supported** in the parity table

### Fixed
- Cloud Hypervisor cleans up half-created VMs on boot failure and retries transient failures with exponential backoff
- Anti-flap window no longer re-arms every scheduler cycle; Docker `command` health check now honours the exit code (#72)
- `handle_rolling_update` no longer spawns/kills in a loop when the parent finishes draining (#72)
- `RING_SECRET_KEY` validated at startup and surfaced in `ring doctor`
- Config loader falls back to the `current = true` context when the requested name doesn't match
- OpenSSL CVEs (Dependabot) addressed

## [0.7.0] - 2026-04-17

### Added
- **Cloud Hypervisor runtime**: experimental lightweight VM runtime alongside Docker, with per-instance sparse disk copies, TAP networking managed via `CAP_NET_ADMIN`, socket-based instance discovery, logs, health checks, and stats.
- `runtime.cloud_hypervisor` configuration section with `firmware_path`.
- `ring doctor` command to check runtime dependencies.
- `ring deployment health-checks` CLI command.
- `--output json` flag on `deployment list` and `deployment inspect`.
- Multi-runtime scheduler dispatch.
- E2E test scenarios: shell-based create/delete, bind volume, TCP health check, rolling update, replicas convergence, Cloud Hypervisor boot/delete.

### Changed
- Unified `RuntimeInterface` into a single `RuntimeLifecycle` trait.
- Removed Docker from `AppState`; API now uses `RuntimeMap` for instance listing.
- API defaults to binding `0.0.0.0`.
- Cloud Hypervisor uses pre-built raw disk images instead of Docker-to-rootfs conversion.
- Cloud Hypervisor data directories moved to `~/.config/kemeter/ring`.

### Fixed
- Dropping a deployment now removes its containers regardless of status (including `exited`, `dead`, etc.).
- API bind errors are handled gracefully instead of panicking.
- Health check removal is runtime-aware.
- Per-instance disk copies, qcow2 fallback, VM state refresh.
- Instance discovery by scanning sockets instead of relying on in-memory state.
- Volumes and command health checks are rejected on the Cloud Hypervisor runtime (not yet supported).

## [0.6.0] - 2026-04-10

### Added
- Configurable CORS origins allowlist.
- Marketing site and documentation portal (`website/`) built with aplos.
- `RING_TOKEN` env var to bypass `auth.json`.
- Granular CLI exit codes (auth, connection, not-found, conflict).
- `--follow`, `--tail`, `--since`, `--container` flags on `deployment logs`.
- `command`, `resources`, `health_checks` fields supported in `apply`.
- `namespace prune` only removes inactive deployments by default, with `--all` flag.

### Changed
- Scheduler abstracted behind `RuntimeLifecycle` trait.
- Config volumes resolved in scheduler and passed as `ResolvedMount` to the runtime.
- Single injected Docker instance instead of reconnecting in every function.
- Async I/O for temp files; `&str` in model queries instead of `String`.

### Fixed
- Scheduler no longer overwrites `deleted` status set by the API.
- `user update` requires at least one field.

## [0.5.0] - 2026-04-07

### Added
- Rolling update strategy with `parent_id` coordination.
- CI workflow with clippy and formatting checks.
- Input validation on username and password.
- Prevent users from deleting their own account.

### Changed
- Scheduler loop split into smaller focused functions.
- Duplicated SQL filter logic extracted into `models::query` helper.
- Errors propagated via `thiserror` instead of being silently swallowed.
- `SCHEDULER_INTERVAL` env var renamed to `RING_SCHEDULER_INTERVAL`.

### Fixed
- Named volumes cleaned up on deployment delete, with driver config passed through.
- Unknown volume types rejected instead of silently falling back to config.
- Config volume temp files cleaned up; duplicates avoided.
- Container removal failures during rolling update handled.
- Containers of `CrashLoopBackOff` deployments deleted when removed.

## [0.4.0] - 2026-03-16

### Added
- Secrets management with AES-256-GCM encryption, `secretRef` support in deployment environment, warning when deleting a referenced secret.
- Namespace as a first-class resource with auto-creation on deployment; `namespaces` section supported in YAML config files.
- Real-time container resource usage metrics (API + CLI).
- K8s-style `limits`/`requests` structure for resource limits.
- `image_digest` field on Deployment, captured on image pull.
- Docker integration tests for the health checker.
- Migration from `rusqlite` to `sqlx` with async connection pooling.

### Changed
- Deployment `secrets` column renamed to `environment`.
- Status magic strings replaced by `DeploymentStatus` enum.
- `docker.rs` split into focused modules; error handling deduplicated.
- Apply timeout, health checker outcome pattern, and time-based cleanup in the scheduler.

### Fixed
- Separate SQLite connections for API and scheduler to prevent mutex contention freeze.
- Filter columns whitelisted; internal errors hidden from API responses.
- Server bind uses config host/port instead of hardcoded `0.0.0.0:3030`.
- Panic prevented when `--password` is omitted in `user update`.
- Incorrect `restart_count` increment on successful scale-up removed; HTTP health check timeout added.
- Namespace filter params actually sent by `config list`.
- Panic prevented on short container IDs in `list_instances_with_names`.

## [0.3.0] - 2026-02-19

Initial public release. Core feature set: Docker runtime, deployments (worker and job kinds), scheduler, API server, CLI, authentication, configs, volumes, HTTP/TCP health checks, container logs, resource limits (CPU/memory), and documentation.
