use crate::api::server as ApiServer;
use crate::cli::style;
use crate::hypervisor::lifecycle_trait::RuntimeLifecycle;
use crate::hypervisor::reconnecting::ReconnectingRuntime;
use crate::runtime::cloud_hypervisor::CloudHypervisorLifecycle;
use crate::runtime::containerd::{ContainerdLifecycle, ContainerdRuntimeConfig};
use crate::runtime::docker;
use crate::runtime::docker::docker_lifecycle::DockerLifecycle;
use crate::runtime::firecracker::{FirecrackerLifecycle, FirecrackerRuntimeConfig};
use crate::runtime::registry_auth::HostAuthSettings;
use clap::ArgMatches;
use clap::{Arg, ArgAction, Command};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task;

use crate::config::config::Config;
use crate::database::{get_database_pool, migrate_from_refinery_if_needed};
use crate::scheduler::docker_events::{DockerEvent, start_event_listener};
use crate::scheduler::intentional_shutdowns::IntentionalShutdowns;
use crate::scheduler::scheduler::schedule;

pub(crate) fn command_config() -> Command {
    Command::new("start").arg(
        Arg::new("dashboard")
            .long("dashboard")
            .help("Enable the embedded web dashboard for this run (overrides config.toml)")
            .action(ArgAction::SetTrue),
    )
}

pub(crate) async fn execute(
    args: &ArgMatches,
    mut configuration: Config,
    telemetry_guard: Option<&mut crate::telemetry::OtelGuard>,
) {
    // Dashboard activation precedence, strongest first:
    //   1. `--dashboard` CLI flag (explicit one-off)
    //   2. `RING_DASHBOARD=true|1|yes` env var (systemd / docker / CI)
    //   3. `[dashboard] enabled = true` in config.toml (persistent)
    // The env var lets operators flip the dashboard on without rewriting
    // the on-disk config — same spirit as `RING_TOKEN` / `RING_SECRET_KEY`.
    if args.get_flag("dashboard") {
        configuration.server.dashboard.enabled = true;
    } else if let Ok(val) = std::env::var("RING_DASHBOARD")
        && matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    {
        configuration.server.dashboard.enabled = true;
    }
    // Address the API listens on, over `[server] bind`: a container has to
    // listen beyond its loopback to be reachable at all.
    if let Ok(bind) = std::env::var("RING_BIND")
        && !bind.trim().is_empty()
    {
        configuration.server.bind = Some(bind);
    }
    if configuration.server.bind_host() != crate::config::server::DEFAULT_BIND {
        warn!(
            "The API listens on {} in plain HTTP: put a TLS reverse proxy in front of it before exposing it beyond this host",
            configuration.server.bind_host()
        );
    }

    // Optional override of the bind address; useful in containers where
    // the default `127.0.0.1:3031` is unreachable from the host.
    if let Ok(addr) = std::env::var("RING_DASHBOARD_LISTEN")
        && !addr.trim().is_empty()
    {
        configuration.server.dashboard.listen_address = addr;
    }

    // Validate the encryption key up front. Anything that touches a
    // secret (deployment env vars with `secretRef`, `POST /secrets`, ...)
    // would panic later on a missing or malformed key; failing here gives
    // operators a single, clear log line and a non-zero exit, instead of
    // a 500 the first time someone applies a manifest.
    if let Err(e) = crate::models::secret::try_load_encryption_key() {
        error!("Refusing to start: {}", e);
        std::process::exit(1);
    }

    // Same reasoning for the restart policy: a typo'd duration must stop the
    // daemon now, not leave the scheduler without a policy later.
    if let Err(e) = configuration.server.restart.policy() {
        error!("Refusing to start: {}", e);
        std::process::exit(1);
    }

    // Before anything touches the database: a second server on it would
    // reconcile every deployment a second time.
    let _server_lock = match crate::database::lock_database(&crate::database::database_path()) {
        Ok(lock) => lock,
        Err(e) => {
            error!("Refusing to start: {}", e);
            std::process::exit(1);
        }
    };

    let pool = get_database_pool().await;

    migrate_from_refinery_if_needed(&pool).await;

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("Could not execute database migrations.");

    let intentional_shutdowns = IntentionalShutdowns::new();

    // Runtimes are opt-in and explicit: each is registered ONLY when enabled in
    // config.toml (`[server.runtime.<name>] enabled = true`). A runtime that
    // isn't enabled is never touched, even if its socket/binary happens to
    // exist. This is what lets Ring run Docker-only, CH-only, or any mix.
    //
    // Best-effort startup: a runtime the operator enabled but that's unreachable
    // at boot is logged and skipped — it does NOT take the node down. A broken
    // (or freshly-added-but-misconfigured) runtime must never knock out the
    // others that are working. We verify ALL enabled runtimes (no short-circuit
    // on the first failure), collect every failure, and report them together.
    // The two hard floors below still hold: zero usable runtime aborts, and an
    // apply targeting an enabled-but-unregistered runtime gets an actionable
    // error (see api::action::create) instead of a confusing "unknown runtime".
    let mut runtimes_map: HashMap<String, Arc<dyn RuntimeLifecycle>> = HashMap::new();
    // Enabled runtimes whose daemon did not answer: registered after the
    // check below, as stand-ins that connect once the daemon answers, so
    // their deployments are reconciled again without restarting Ring.
    let mut reconnecting: Vec<(String, ReconnectingRuntime)> = Vec::new();
    // (runtime name, reason) for every enabled runtime that failed to come up.
    let mut runtime_failures: Vec<(String, String)> = Vec::new();

    // Docker: enabled in config → verify the daemon answers a version
    // negotiation (client construction alone is lazy and always succeeds, so it
    // can't gate this). The event listener gets a clone of the negotiated
    // client, only when Docker is on.
    let docker_for_events = if configuration.server.runtime.docker.enabled {
        let host = configuration.server.runtime.docker.host.clone();
        let host_auth = HostAuthSettings {
            authorized: configuration.server.runtime.docker.use_host_registry_auth,
            config_path: configuration
                .server
                .runtime
                .docker
                .host_registry_config
                .clone(),
        };
        match docker::connect_and_verify(&host).await {
            Ok(docker) => {
                info!("Connected to Docker at {}", host);
                let log_rotation = crate::runtime::docker::log_rotation::resolve(
                    &docker,
                    "docker",
                    configuration.server.runtime.docker.max_log_bytes,
                    configuration.server.runtime.docker.max_log_files,
                )
                .await;
                let events = docker.clone();
                runtimes_map.insert(
                    "docker".to_string(),
                    Arc::new(
                        DockerLifecycle::new(docker, intentional_shutdowns.clone(), host_auth)
                            .with_log_rotation(log_rotation),
                    ),
                );
                Some(events)
            }
            Err(e) => {
                warn!("Docker runtime enabled but unreachable, will retry: {}", e);
                runtime_failures.push(("docker".to_string(), e.to_string()));
                let (shutdowns, auth) = (intentional_shutdowns.clone(), host_auth.clone());
                reconnecting.push((
                    "docker".to_string(),
                    ReconnectingRuntime::new(
                        "docker",
                        Box::new(move || {
                            let (host, shutdowns, auth) =
                                (host.clone(), shutdowns.clone(), auth.clone());
                            Box::pin(async move {
                                docker::connect_and_verify(&host)
                                    .await
                                    .map(|docker| {
                                        Arc::new(DockerLifecycle::new(docker, shutdowns, auth))
                                            as Arc<dyn RuntimeLifecycle>
                                    })
                                    .map_err(|e| e.to_string())
                            })
                        }),
                    ),
                ));
                None
            }
        }
    } else {
        info!("Docker runtime disabled in config, skipping");
        None
    };

    // Podman: enabled in config → verify the daemon answers a version
    // negotiation over its
    // Docker-compatible API. Podman speaks the same wire protocol, so we reuse
    // `DockerLifecycle` (no PodmanLifecycle) and register it under the "podman"
    // key. No event listener yet: Podman's event stream only flows while
    // `podman system service` is up (see runtime::podman docs) — the orphan
    // reaper stays Docker-only for now.
    if configuration.server.runtime.podman.enabled {
        let host = configuration.server.runtime.podman.host.clone();
        let host_auth = HostAuthSettings {
            authorized: configuration.server.runtime.podman.use_host_registry_auth,
            config_path: configuration
                .server
                .runtime
                .podman
                .host_registry_config
                .clone(),
        };
        match docker::connect_and_verify(&host).await {
            Ok(podman) => {
                info!("Connected to Podman at {}", host);
                let log_rotation = crate::runtime::docker::log_rotation::resolve(
                    &podman,
                    "podman",
                    configuration.server.runtime.podman.max_log_bytes,
                    configuration.server.runtime.podman.max_log_files,
                )
                .await;
                runtimes_map.insert(
                    "podman".to_string(),
                    // Podman has no event listener (see below) — use the
                    // reconcile-based crash detector so crash loops are
                    // still counted and backed off.
                    Arc::new(
                        DockerLifecycle::new_podman(
                            podman,
                            intentional_shutdowns.clone(),
                            host_auth,
                        )
                        .with_log_rotation(log_rotation),
                    ),
                );
            }
            Err(e) => {
                warn!("Podman runtime enabled but unreachable, will retry: {}", e);
                runtime_failures.push(("podman".to_string(), e.to_string()));
                let (shutdowns, auth) = (intentional_shutdowns.clone(), host_auth.clone());
                reconnecting.push((
                    "podman".to_string(),
                    ReconnectingRuntime::new(
                        "podman",
                        Box::new(move || {
                            let (host, shutdowns, auth) =
                                (host.clone(), shutdowns.clone(), auth.clone());
                            Box::pin(async move {
                                docker::connect_and_verify(&host)
                                    .await
                                    .map(|podman| {
                                        Arc::new(DockerLifecycle::new_podman(
                                            podman, shutdowns, auth,
                                        ))
                                            as Arc<dyn RuntimeLifecycle>
                                    })
                                    .map_err(|e| e.to_string())
                            })
                        }),
                    ),
                ));
            }
        }
    } else {
        info!("Podman runtime disabled in config, skipping");
    }

    // containerd: enabled in config → verify the gRPC socket answers a Version
    // round-trip. Unlike Podman, containerd speaks its own native API (no Docker
    // daemon in between), so it has its own ContainerdLifecycle registered under
    // the "containerd" key.
    if configuration.server.runtime.containerd.enabled {
        let containerd_config =
            ContainerdRuntimeConfig::from_user_config(&configuration.server.runtime.containerd);
        match ContainerdLifecycle::connect_and_verify(containerd_config.clone()).await {
            Ok(containerd) => {
                runtimes_map.insert("containerd".to_string(), Arc::new(containerd));
                // Lives as long as the server, like the microVM log rotators.
                crate::runtime::containerd::logs::spawn_log_rotator(
                    configuration
                        .server
                        .runtime
                        .containerd
                        .max_log_bytes
                        .unwrap_or(10 * 1024 * 1024),
                    configuration
                        .server
                        .runtime
                        .containerd
                        .max_log_files
                        .unwrap_or(3),
                );
            }
            Err(e) => {
                warn!(
                    "containerd runtime enabled but unreachable, will retry: {}",
                    e
                );
                runtime_failures.push(("containerd".to_string(), e.to_string()));
                reconnecting.push((
                    "containerd".to_string(),
                    ReconnectingRuntime::new(
                        "containerd",
                        Box::new(move || {
                            let config = containerd_config.clone();
                            Box::pin(async move {
                                ContainerdLifecycle::connect_and_verify(config)
                                    .await
                                    .map(|containerd| {
                                        Arc::new(containerd) as Arc<dyn RuntimeLifecycle>
                                    })
                                    .map_err(|e| e.to_string())
                            })
                        }),
                    ),
                ));
            }
        }
    } else {
        info!("containerd runtime disabled in config, skipping");
    }

    // Cloud Hypervisor: enabled in config → its binary must resolve. The
    // config/log-rotator are only built when we'll use it.
    let mut _ch_log_rotator = None;
    if configuration.server.runtime.cloud_hypervisor.enabled {
        let ch_runtime_config =
            crate::runtime::cloud_hypervisor::CloudHypervisorRuntimeConfig::from_user_config(
                &configuration.server.runtime.cloud_hypervisor,
            );
        if ch_runtime_config.is_available() {
            info!(
                "Cloud Hypervisor runtime: binary={}, firmware={}, socket_dir={}, seccomp={:?}",
                ch_runtime_config.binary_path,
                ch_runtime_config.firmware_path,
                ch_runtime_config.socket_dir,
                ch_runtime_config.seccomp,
            );
            let ch_lifecycle = Arc::new(CloudHypervisorLifecycle::new(ch_runtime_config));
            // Before the first pass: an instance started by a Ring without
            // owner files is otherwise seen by no deployment. A pass cut short
            // is retried until one completes; meanwhile such an instance fails
            // the observation of the deployments it may belong to.
            if !ch_lifecycle.adopt_ownerless_instances_from(&pool).await {
                let lifecycle = Arc::clone(&ch_lifecycle);
                let pool = pool.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                        if lifecycle.adopt_ownerless_instances_from(&pool).await {
                            info!("instances started before owner files adopted");
                            break;
                        }
                    }
                });
            }
            _ch_log_rotator = Some(ch_lifecycle.spawn_console_log_rotator());
            runtimes_map.insert("cloud-hypervisor".to_string(), ch_lifecycle);
        } else {
            let reason = format!(
                "binary '{}' could not be found",
                ch_runtime_config.binary_path
            );
            warn!(
                "Cloud Hypervisor runtime enabled but unavailable, skipping: {}",
                reason
            );
            runtime_failures.push(("cloud-hypervisor".to_string(), reason));
        }
    } else {
        info!("Cloud Hypervisor runtime disabled in config, skipping");
    }

    // Firecracker: same opt-in contract. Its binary must resolve when enabled,
    // else the runtime is skipped (best-effort, like the others).
    let mut _fc_log_rotator = None;
    if configuration.server.runtime.firecracker.enabled {
        let fc_runtime_config =
            FirecrackerRuntimeConfig::from_user_config(&configuration.server.runtime.firecracker);
        if fc_runtime_config.is_available() {
            info!(
                "Firecracker runtime: binary={}, kernel={}, socket_dir={}",
                fc_runtime_config.binary_path,
                fc_runtime_config.kernel_path,
                fc_runtime_config.socket_dir,
            );
            let fc_lifecycle = FirecrackerLifecycle::new(fc_runtime_config);
            _fc_log_rotator = Some(fc_lifecycle.spawn_console_log_rotator());
            runtimes_map.insert("firecracker".to_string(), Arc::new(fc_lifecycle));
        } else {
            let reason = format!(
                "binary '{}' could not be found",
                fc_runtime_config.binary_path
            );
            warn!(
                "Firecracker runtime enabled but unavailable, skipping: {}",
                reason
            );
            runtime_failures.push(("firecracker".to_string(), reason));
        }
    } else {
        info!("Firecracker runtime disabled in config, skipping");
    }

    // Aggregate report: surface every enabled-but-skipped runtime in one place so
    // the operator sees the full picture (not just the first failure).
    if !runtime_failures.is_empty() {
        let summary = runtime_failures
            .iter()
            .map(|(name, reason)| format!("{} ({})", name, reason))
            .collect::<Vec<_>>()
            .join(", ");
        warn!(
            "Enabled runtimes that failed to start and were skipped: {}",
            summary
        );
    }

    // Hard floor: if every enabled runtime failed (or none was enabled), Ring
    // can't deploy anything — fail loudly instead of starting a useless server.
    if runtimes_map.is_empty() {
        if runtime_failures.is_empty() {
            error!(
                "Refusing to start: no container runtime is enabled. Enable at least one in \
                 config.toml, e.g. `[server.runtime.docker]` with `enabled = true`."
            );
        } else {
            error!(
                "Refusing to start: every enabled runtime is unreachable. Fix at least one of \
                 the runtimes above, or enable a reachable one in config.toml."
            );
        }
        std::process::exit(1);
    }

    // After the check above: a server needs at least one runtime that works
    // now. The others wait for their daemon.
    for (name, runtime) in reconnecting {
        let runtime = Arc::new(runtime);
        runtime.spawn_reconnect_loop();
        runtimes_map.insert(name, runtime);
    }

    info!(
        "Registered runtimes: {:?}",
        runtimes_map.keys().collect::<Vec<_>>()
    );

    let runtimes = Arc::new(runtimes_map);

    let (event_tx, event_rx) = mpsc::channel::<DockerEvent>(1024);
    // The Docker event listener only runs when Docker is present. Without it the
    // scheduler still drains `event_rx` (it just never receives Docker events) —
    // other runtimes don't depend on this stream.
    let event_listener_handler =
        docker_for_events.map(|docker| task::spawn(start_event_listener(event_tx, docker)));

    // Shared cache of per-deployment runtime resource usage, refreshed in the
    // background and read by `/metrics` so a scrape never blocks on the
    // runtimes. See `scheduler::stats_cache`.
    let stats_cache = crate::scheduler::stats_cache::new_cache();

    // Request duration histogram, recorded by the API middleware and served on
    // `/metrics`; also pushed over OTLP when metrics export is on.
    let http_metrics = crate::api::http_metrics::HttpMetrics::new();

    // OTLP metrics push (opt-in). The meter provider is built here — not in
    // `init_tracing` — because its observable gauges read this stats cache, and
    // it reports the same per-deployment series the Prometheus `/metrics`
    // endpoint serves, so enabling it adds no runtime round-trip. Non-fatal: a
    // failed exporter is logged and the server continues without OTLP metrics.
    if let Some(guard) = telemetry_guard {
        let metrics_cfg = &configuration.server.telemetry.metrics;
        if metrics_cfg.enabled {
            match crate::telemetry::build_meter(metrics_cfg, stats_cache.clone(), &http_metrics) {
                Ok(provider) => {
                    guard.attach_meter(provider);
                    info!(
                        "telemetry: OTLP metrics export enabled ({}, every {}s)",
                        metrics_cfg.endpoint,
                        metrics_cfg.resolved_interval_seconds()
                    );
                }
                Err(e) => error!(
                    "telemetry: failed to initialise metrics exporter, continuing without OTLP metrics: {e}"
                ),
            }
        }
    }
    {
        let cache = stats_cache.clone();
        let cache_pool = pool.clone();
        let cache_runtimes = runtimes.clone();
        let cache_interval = configuration.server.scheduler.interval;
        task::spawn(async move {
            crate::scheduler::stats_cache::run(
                cache,
                cache_pool,
                cache_runtimes,
                cache_interval,
                unix_now,
            )
            .await;
        });
    }

    // The scheduler reads the same snapshot the API serves, so autoscaling
    // decisions use the numbers already being collected rather than issuing a
    // second round of runtime stats calls.
    let scheduler_stats_cache = stats_cache.clone();

    let api_server_handler = task::spawn(ApiServer::start(
        pool.clone(),
        configuration.clone(),
        runtimes.clone(),
        stats_cache,
        http_metrics,
    ));

    // Embedded dashboard — only spawned when explicitly enabled in config,
    // so the default surface stays unchanged for existing users. Proxies
    // to its own API over loopback so the browser sees a single origin.
    if configuration.server.dashboard.enabled {
        let listen = configuration.server.dashboard.listen_address.clone();
        let api_port = configuration.api.port;
        task::spawn(async move {
            let mode = crate::dashboard::Mode::Embedded { api_port };
            if let Err(e) = crate::dashboard::server::serve(mode, &listen).await {
                eprintln!("Dashboard task failed: {}", e);
            }
        });
    }

    // Outbound event delivery worker: drains the events queue and POSTs to
    // subscribed webhooks. Independent of the scheduler so delivery never
    // stalls a reconciliation tick. Polls on the same interval as the
    // scheduler by default.
    let event_worker_pool = pool.clone();
    let event_worker_interval = configuration.server.scheduler.interval;
    task::spawn(async move {
        crate::scheduler::event_worker::run(event_worker_pool, event_worker_interval).await;
    });

    print_startup_banner(&configuration, runtimes.as_ref());

    let scheduler_handler = task::spawn(schedule(
        pool,
        configuration,
        runtimes,
        event_rx,
        intentional_shutdowns,
        scheduler_stats_cache,
    ));

    // The API server owns the shutdown signal (SIGTERM / Ctrl-C): it drains
    // in-flight HTTP requests, then its task returns. That is our cue to bring
    // the whole process down. The scheduler, event worker and Docker listener
    // are daemon loops with no critical buffered state — each reconcile step
    // persists to the DB transactionally, so aborting them between ticks is
    // safe. We abort them rather than awaiting, since their loops never return
    // on their own and would otherwise hang the process after the API is gone.
    match api_server_handler.await {
        Ok(()) => info!("API server task ended, shutting down scheduler"),
        Err(e) => eprintln!("API server task failed: {}", e),
    }

    scheduler_handler.abort();
    if let Some(handler) = event_listener_handler {
        handler.abort();
    }

    info!("ring server stopped");
}

/// Current Unix time in seconds, or `0` if the clock is before the epoch
/// (never in practice). Handed to the stats-cache worker as its timestamp
/// source so the module itself stays free of direct clock access.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Print a concise, human-readable summary of where the server is reachable
/// once it has started: API endpoint, embedded dashboard (if enabled), and the
/// registered runtimes. Goes to stdout (not the logger) so it shows regardless
/// of `RUST_LOG`, and uses the shared `style` palette so colour is dropped in
/// pipes / under `NO_COLOR`.
fn print_startup_banner(
    configuration: &Config,
    runtimes: &HashMap<String, Arc<dyn RuntimeLifecycle>>,
) {
    let version = env!("CARGO_PKG_VERSION");
    let scheme = &configuration.api.scheme;
    let port = configuration.api.port;
    let host = configuration.server.bind_host();

    // Vite-style Local / Network lines. When bound to all interfaces we show
    // both loopback and the machine's LAN IP (the actually-reachable address);
    // a specific bind host shows only that one, on the matching line.
    let url = |h: &str| format!("{}://{}:{}", scheme, h, port);
    let lan_ip = local_ip_address::local_ip().ok().map(|ip| ip.to_string());

    let (local, network): (Option<String>, Option<String>) = match host {
        "0.0.0.0" => (Some(url("127.0.0.1")), lan_ip.map(|ip| url(&ip))),
        "127.0.0.1" | "localhost" => (Some(url(host)), None),
        other => (None, Some(url(other))),
    };

    let mut names: Vec<&String> = runtimes.keys().collect();
    names.sort();
    let runtime_list = names
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(", ");

    let arrow = style::success("➜");
    println!();
    println!("  {} {}  ready", style::success("Ring"), version);
    println!();
    if let Some(u) = &local {
        println!("  {}  Local:     {}", arrow, u);
    }
    if let Some(u) = &network {
        println!("  {}  Network:   {}", arrow, u);
    } else if host == "0.0.0.0" {
        println!("  {}  Network:   (no LAN address detected)", arrow);
    }
    if configuration.server.dashboard.enabled {
        println!(
            "  {}  Dashboard: http://{}",
            arrow, configuration.server.dashboard.listen_address
        );
    } else {
        println!("  {}  Dashboard: disabled (enable with --dashboard)", arrow);
    }
    println!("  {}  Runtimes:  {}", arrow, runtime_list);
    println!();
}
