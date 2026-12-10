use axum::{
    Router,
    error_handling::HandleErrorLayer,
    http::{HeaderValue, Method, StatusCode, header},
    middleware::from_fn_with_state,
    routing::{delete, get, post, put},
};
use axum_macros::FromRef;
use sqlx::SqlitePool;
use std::time::Duration;

use tower::{BoxError, ServiceBuilder};
use tower_http::cors::{AllowOrigin, CorsLayer};

use crate::api::action::login::login;
use crate::api::action::logout::logout;
use crate::api::action::stream_ticket::stream_ticket;
use crate::config::config::Config;

use crate::api::action::deployment::create as deployment_create;
use crate::api::action::deployment::delete as deployment_delete;
use crate::api::action::deployment::exec as deployment_exec;
use crate::api::action::deployment::get as deployment_get;
use crate::api::action::deployment::get_deployment_events;
use crate::api::action::deployment::get_deployment_metrics;
use crate::api::action::deployment::get_health_checks;
use crate::api::action::deployment::list as deployment_list;
use crate::api::action::deployment::logs as deployment_logs;

use crate::api::action::config::create as config_create;
use crate::api::action::config::delete as config_delete;
use crate::api::action::config::get as config_get;
use crate::api::action::config::list as config_list;
use crate::api::action::config::update as config_update;
use crate::api::action::node::get as node_get;

use crate::api::action::namespace::audit as namespace_audit;
use crate::api::action::namespace::create as namespace_create;
use crate::api::action::namespace::delete as namespace_delete;
use crate::api::action::namespace::get as namespace_get;
use crate::api::action::namespace::list as namespace_list;
use crate::api::action::namespace::update as namespace_update;

use crate::api::action::user::create::create as user_create;
use crate::api::action::user::delete::delete as user_delete;
use crate::api::action::user::list::list as user_list;
use crate::api::action::user::me::me as user_current;
use crate::api::action::user::update::update as user_update;

use crate::api::action::secret::create as secret_create;
use crate::api::action::secret::delete as secret_delete;
use crate::api::action::secret::get as secret_get;
use crate::api::action::secret::list as secret_list;

use crate::api::action::token::create as token_create;
use crate::api::action::token::get as token_get;
use crate::api::action::token::list as token_list;
use crate::api::action::token::revoke as token_revoke;
use crate::api::action::token::rotate as token_rotate;
use crate::api::action::token::update as token_update;

use crate::api::action::volume::create as volume_create;
use crate::api::action::volume::delete as volume_delete;
use crate::api::action::volume::get as volume_get;
use crate::api::action::volume::list as volume_list;

use crate::api::action::webhook::create as webhook_create;
use crate::api::action::webhook::delete as webhook_delete;
use crate::api::action::webhook::events as webhook_events;
use crate::api::action::webhook::list as webhook_list;

use crate::api::action::healthz::healthz;
use crate::api::action::metrics::metrics;

use crate::api::auth::auth_middleware;

pub(crate) type Db = SqlitePool;

// Authentication lives in `crate::api::auth`: a single middleware resolves the
// caller and the `User` extractor just reads the resulting `AuthContext` from
// request extensions.

pub(crate) type RuntimeMap = std::sync::Arc<
    std::collections::HashMap<
        String,
        std::sync::Arc<dyn crate::hypervisor::lifecycle_trait::RuntimeLifecycle>,
    >,
>;

pub(crate) type TicketStoreState = crate::api::stream_tickets::TicketStore;

pub(crate) type StatsCacheState = crate::scheduler::stats_cache::StatsCache;

pub(crate) type ExecLimiterState = crate::api::exec_sessions::ExecSessionLimiter;

pub(crate) type HttpMetricsState = crate::api::http_metrics::HttpMetrics;

#[derive(Clone, FromRef)]
pub(crate) struct AppState {
    pub(crate) connection: SqlitePool,
    /// Shared rather than owned: axum clones the state for every extractor
    /// and middleware of every request, and a deep copy of the whole config
    /// showed up as several percent of the API's CPU time.
    pub(crate) configuration: std::sync::Arc<Config>,
    pub(crate) runtimes: RuntimeMap,
    pub(crate) ticket_store: TicketStoreState,
    pub(crate) stats_cache: StatsCacheState,
    pub(crate) exec_limiter: ExecLimiterState,
    pub(crate) http_metrics: HttpMetricsState,
}

pub(crate) fn router(state: AppState) -> Router {
    // Public routes: no auth layer, by construction. Keeping these in their
    // own router (instead of relying on merge() + route_layer scoping, which
    // axum does not document) makes the public surface unambiguous.
    let public_routes = Router::new()
        .route("/login", post(login))
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics));

    // SSE: protected, but NO timeout layer — a tower Timeout would kill the
    // long-lived stream. The auth middleware only wraps the request→response
    // head, so it doesn't interfere with the streaming body.
    let streaming_routes = Router::new()
        .route("/deployments/{id}/logs", get(deployment_logs))
        // Exec is long-lived like logs, so it belongs here rather than under
        // the 10s timeout that wraps the ordinary API routes.
        .route("/deployments/{id}/exec", get(deployment_exec))
        // Copying a base image can take longer than the ordinary API timeout.
        .route(
            "/disks/{namespace}",
            get(crate::api::action::disk::list).post(crate::api::action::disk::create),
        )
        .route(
            "/disks/{namespace}/{name}",
            axum::routing::patch(crate::api::action::disk::resize)
                .delete(crate::api::action::disk::delete),
        )
        .route_layer(from_fn_with_state(state.clone(), auth_middleware));

    // All other routes: protected + 10s timeout.
    let api_routes = Router::new()
        .route("/logout", post(logout))
        .route("/auth/stream-ticket", post(stream_ticket))
        .route("/deployments", get(deployment_list).post(deployment_create))
        .route(
            "/deployments/{id}",
            get(deployment_get).delete(deployment_delete),
        )
        .route("/deployments/{id}/events", get(get_deployment_events))
        .route("/deployments/{id}/health-checks", get(get_health_checks))
        .route("/deployments/{id}/metrics", get(get_deployment_metrics))
        .route("/node/get", get(node_get))
        .route("/namespaces", get(namespace_list).post(namespace_create))
        .route(
            "/namespaces/{id}",
            get(namespace_get)
                .patch(namespace_update)
                .delete(namespace_delete),
        )
        .route("/namespaces/{id}/audit", get(namespace_audit))
        .route("/configs", get(config_list).post(config_create))
        .route(
            "/configs/{id}",
            get(config_get).put(config_update).delete(config_delete),
        )
        .route("/secrets", get(secret_list).post(secret_create))
        .route("/secrets/{id}", get(secret_get).delete(secret_delete))
        .route("/tokens", get(token_list).post(token_create))
        .route(
            "/tokens/{id}",
            get(token_get).patch(token_update).delete(token_revoke),
        )
        .route("/tokens/{id}/rotate", post(token_rotate))
        .route("/volumes", get(volume_list).post(volume_create))
        .route("/volumes/{id}", get(volume_get).delete(volume_delete))
        .route("/webhooks", get(webhook_list).post(webhook_create))
        .route("/webhooks/{id}", delete(webhook_delete))
        .route("/webhooks/{id}/events", get(webhook_events))
        .route("/users", get(user_list).post(user_create))
        .route("/users/{id}", put(user_update))
        .route("/users/{id}", delete(user_delete))
        .route("/users/me", get(user_current))
        // Auth via route_layer: runs only when a route matches (so a 404
        // stays a 404, not a 401) and is scoped to this router's routes.
        .route_layer(from_fn_with_state(state.clone(), auth_middleware))
        .layer(
            ServiceBuilder::new()
                .layer(HandleErrorLayer::new(|error: BoxError| async move {
                    if error.is::<tower::timeout::error::Elapsed>() {
                        Ok(StatusCode::REQUEST_TIMEOUT)
                    } else {
                        Err((
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Internal server error".to_string(),
                        ))
                    }
                }))
                .timeout(Duration::from_secs(10))
                .into_inner(),
        );

    let cors_origins = state.configuration.api.cors_origins.clone();
    let http_metrics = state.http_metrics.clone();

    let mut app = Router::new()
        .merge(public_routes)
        .merge(streaming_routes)
        .merge(api_routes)
        // An unknown path gets the problem+json envelope every other error
        // uses. The fallback runs no auth layer, so it stays a 404, never a 401.
        .fallback(not_found)
        .with_state(state)
        // One tracing span and one duration measurement per request (OTel
        // HTTP-server semconv). Outermost so it wraps every route, auth and
        // timeout included.
        .layer(from_fn_with_state(
            http_metrics,
            crate::telemetry::http_trace_middleware,
        ));

    if !cors_origins.is_empty() {
        let origins: Vec<HeaderValue> = cors_origins
            .iter()
            .filter_map(|o| match HeaderValue::from_str(o) {
                Ok(value) => Some(value),
                Err(err) => {
                    warn!("Ignoring invalid CORS origin '{}': {}", o, err);
                    None
                }
            })
            .collect();

        let cors = CorsLayer::new()
            .allow_origin(AllowOrigin::list(origins))
            .allow_methods([
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::PATCH,
                Method::DELETE,
                Method::OPTIONS,
            ])
            .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, header::ACCEPT]);

        app = app.layer(cors);
    }

    app
}

async fn not_found() -> axum::response::Response {
    crate::api::validation::problem_response(
        StatusCode::NOT_FOUND,
        "Not Found",
        "no route matches this path",
    )
}

pub(crate) async fn start(
    pool: SqlitePool,
    configuration: Config,
    runtimes: RuntimeMap,
    stats_cache: StatsCacheState,
    http_metrics: HttpMetricsState,
) {
    let bind_addr = format!(
        "{}:{}",
        configuration.server.bind_host(),
        configuration.api.port
    );
    info!(
        "Starting server on {}://{}",
        configuration.api.scheme, bind_addr
    );

    let exec_limiter = ExecLimiterState::new(&configuration.server.exec);

    let state = AppState {
        connection: pool,
        configuration: std::sync::Arc::new(configuration),
        runtimes,
        ticket_store: TicketStoreState::new(),
        stats_cache,
        exec_limiter,
        http_metrics,
    };

    let app = router(state);
    let listener = match tokio::net::TcpListener::bind(&bind_addr).await {
        Ok(listener) => listener,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            error!(
                "Cannot start API server: address {} is already in use. Is another ring instance running?",
                bind_addr
            );
            return;
        }
        Err(e) => {
            error!(
                "Cannot start API server: failed to bind to {}: {}",
                bind_addr, e
            );
            return;
        }
    };
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        error!("API server stopped unexpectedly: {}", e);
    }
    info!("API server shut down gracefully");
}

/// Resolves when the process receives a shutdown signal: Ctrl-C (SIGINT) on any
/// platform, or SIGTERM on Unix (what `systemctl stop` and container runtimes
/// send). Handing this to `axum::serve(...).with_graceful_shutdown(...)` stops
/// accepting new connections and lets in-flight requests finish before the
/// server returns, instead of dropping them on an abrupt exit.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            error!("failed to install Ctrl-C handler: {}", e);
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => error!("failed to install SIGTERM handler: {}", e),
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }

    info!("shutdown signal received, draining in-flight requests");
}

#[cfg(test)]
pub(crate) mod tests {
    use crate::api::server::{AppState, ExecLimiterState, RuntimeMap, TicketStoreState, router};
    use crate::config::config::Config;
    use axum::Router;
    use axum::http::StatusCode;
    use axum_test::TestServer;
    use serde::Deserialize;
    use serde_json::json;
    use sqlx::sqlite::SqlitePoolOptions;

    #[derive(Debug, Deserialize)]
    pub(crate) struct ResponseBody {
        pub(crate) token: String,
    }

    pub(crate) async fn new_test_app() -> Router {
        let (_, router) = new_test_app_with_pool().await;
        router
    }

    pub(crate) async fn new_test_app_with_pool() -> (sqlx::SqlitePool, Router) {
        new_test_app_with_config(Config::default()).await
    }

    /// Like [`new_test_app_with_pool`], with the server running `configuration`.
    pub(crate) async fn new_test_app_with_config(
        configuration: Config,
    ) -> (sqlx::SqlitePool, Router) {
        // Every runtime registered, as on a node where all of them are up:
        // `POST /deployments` refuses a runtime the node did not load.
        let mut runtimes: std::collections::HashMap<
            String,
            std::sync::Arc<dyn crate::hypervisor::lifecycle_trait::RuntimeLifecycle>,
        > = std::collections::HashMap::new();
        for name in [
            "docker",
            "podman",
            "containerd",
            "cloud-hypervisor",
            "firecracker",
        ] {
            runtimes.insert(
                name.to_string(),
                std::sync::Arc::new(crate::hypervisor::mock::MockRuntime::healthy()),
            );
        }
        new_test_app_with(std::sync::Arc::new(runtimes), configuration).await
    }

    /// Like [`new_test_app_with_pool`], with the given runtimes registered, for
    /// routes that act on running instances.
    pub(crate) async fn new_test_app_with_runtimes(
        runtimes: RuntimeMap,
    ) -> (sqlx::SqlitePool, Router) {
        new_test_app_with(runtimes, Config::default()).await
    }

    async fn new_test_app_with(
        runtimes: RuntimeMap,
        configuration: Config,
    ) -> (sqlx::SqlitePool, Router) {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("Could not create test database pool");

        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("Could not execute database migrations.");

        load_fixtures(&pool).await;

        // Exec on in tests: the interesting assertions are about what the
        // route refuses (auth, namespace, missing instance), and a disabled
        // limiter would answer 501 before reaching any of them.
        let exec_config = crate::config::server::ExecConfig {
            enabled: true,
            ..Default::default()
        };

        let state = AppState {
            connection: pool.clone(),
            configuration: std::sync::Arc::new(configuration),
            runtimes,
            ticket_store: TicketStoreState::new(),
            stats_cache: crate::scheduler::stats_cache::new_cache(),
            exec_limiter: ExecLimiterState::new(&exec_config),
            http_metrics: crate::api::http_metrics::HttpMetrics::new(),
        };

        (pool, router(state))
    }

    pub(crate) async fn login(app: Router, username: &str, password: &str) -> String {
        let server = TestServer::new(app);
        let response = server
            .post("/login")
            .json(&json!({
                "username": username,
                "password": password
            }))
            .await;

        response.json::<ResponseBody>().token
    }

    async fn load_fixtures(pool: &sqlx::SqlitePool) {
        crate::fixtures::load_all_fixtures(pool).await;
    }

    #[tokio::test]
    async fn test_health_checks_api_endpoint() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let create_response = server
            .post("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "runtime": "docker",
                "name": "test-health",
                "namespace": "test",
                "image": "nginx:latest",
                "health_checks": [
                    {
                        "type": "tcp",
                        "port": 8080,
                        "interval": "10s",
                        "timeout": "5s",
                        "threshold": 2,
                        "on_failure": "restart"
                    }
                ]
            }))
            .await;

        assert_eq!(create_response.status_code(), StatusCode::CREATED);

        let deployment: crate::api::dto::deployment::DeploymentOutput = create_response.json();
        let deployment_id = deployment.id;

        let health_response = server
            .get(&format!("/deployments/{}/health-checks", deployment_id))
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(health_response.status_code(), StatusCode::OK);

        let health_results: Vec<serde_json::Value> = health_response.json();
        assert!(health_results.is_empty());
    }

    #[tokio::test]
    async fn test_health_checks_api_unauthorized() {
        let app = new_test_app().await;
        let server = TestServer::new(app);

        let response = server.get("/deployments/some-id/health-checks").await;

        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_health_checks_api_deployment_not_found() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response = server
            .get("/deployments/non-existent-id/health-checks")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn an_unknown_path_is_a_404_problem_without_auth() {
        let app = new_test_app().await;
        let server = TestServer::new(app);

        let response = server.get("/no-such-route").await;

        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
        assert_eq!(response.header("content-type"), "application/problem+json");
        let body: serde_json::Value = response.json();
        assert_eq!(body["status"], 404);
    }

    #[tokio::test]
    async fn a_malformed_body_is_a_problem_on_a_real_route() {
        let app = new_test_app().await;
        let server = TestServer::new(app);

        let response = server
            .post("/login")
            .content_type("application/json")
            .bytes("{\"username\":".into())
            .await;

        assert_eq!(response.status_code(), StatusCode::BAD_REQUEST);
        assert_eq!(response.header("content-type"), "application/problem+json");
    }
}
