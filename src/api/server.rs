use axum::{
    Router,
    error_handling::HandleErrorLayer,
    http::{HeaderValue, Method, StatusCode, header},
    middleware::from_fn_with_state,
    routing::get,
};
use axum_macros::FromRef;
use sqlx::SqlitePool;
use std::time::Duration;

use tower::{BoxError, ServiceBuilder};
use tower_http::cors::{AllowOrigin, CorsLayer};
use utoipa::OpenApi;
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::api::action;
use crate::api::openapi::{ApiDoc, complete_document};
use crate::config::config::Config;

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
    // Every route is declared through `routes!`, which reads the path and the
    // method from the handler's `#[utoipa::path]`: the router and the OpenAPI
    // document come from the same declaration, and a handler without one does
    // not compile.
    //
    // Public routes: no auth layer, by construction. Keeping these in their
    // own router (instead of relying on merge() + route_layer scoping, which
    // axum does not document) makes the public surface unambiguous.
    let public_routes = OpenApiRouter::new()
        .routes(routes!(action::login::login))
        .routes(routes!(action::healthz::healthz))
        .routes(routes!(action::metrics::metrics));

    // SSE: protected, but NO timeout layer — a tower Timeout would kill the
    // long-lived stream. The auth middleware only wraps the request→response
    // head, so it doesn't interfere with the streaming body.
    let streaming_routes = OpenApiRouter::new()
        .routes(routes!(action::deployment::logs::logs))
        // Exec is long-lived like logs, so it belongs here rather than under
        // the 10s timeout that wraps the ordinary API routes.
        .routes(routes!(action::deployment::exec::exec))
        // Copying a base image can take longer than the ordinary API timeout.
        .routes(routes!(action::disk::list, action::disk::create))
        .routes(routes!(action::disk::resize, action::disk::delete))
        .route_layer(from_fn_with_state(state.clone(), auth_middleware));

    // All other routes: protected + 10s timeout.
    let api_routes = OpenApiRouter::new()
        .routes(routes!(action::logout::logout))
        .routes(routes!(action::stream_ticket::stream_ticket))
        .routes(routes!(
            action::deployment::list::list,
            action::deployment::create::create
        ))
        .routes(routes!(
            action::deployment::get::get,
            action::deployment::delete::delete
        ))
        .routes(routes!(action::deployment::events::get_deployment_events))
        .routes(routes!(
            action::deployment::health_checks::get_health_checks
        ))
        .routes(routes!(action::deployment::metrics::metrics))
        .routes(routes!(action::node::get::get))
        .routes(routes!(
            action::namespace::list::list,
            action::namespace::create::create
        ))
        .routes(routes!(
            action::namespace::get::get,
            action::namespace::update::update,
            action::namespace::delete::delete
        ))
        .routes(routes!(action::namespace::audit::audit))
        .routes(routes!(
            action::config::list::list,
            action::config::create::create
        ))
        .routes(routes!(
            action::config::get::get,
            action::config::update::update,
            action::config::delete::delete
        ))
        .routes(routes!(
            action::secret::list::list,
            action::secret::create::create
        ))
        .routes(routes!(
            action::secret::get::get,
            action::secret::delete::delete
        ))
        .routes(routes!(
            action::token::list::list,
            action::token::create::create
        ))
        .routes(routes!(
            action::token::get::get,
            action::token::update::update,
            action::token::revoke::revoke
        ))
        .routes(routes!(action::token::rotate::rotate))
        .routes(routes!(
            action::volume::list::list,
            action::volume::create::create
        ))
        .routes(routes!(
            action::volume::get::get,
            action::volume::delete::delete
        ))
        .routes(routes!(
            action::webhook::list::list,
            action::webhook::create::create
        ))
        .routes(routes!(action::webhook::delete::delete))
        .routes(routes!(action::webhook::events::events))
        .routes(routes!(
            action::user::list::list,
            action::user::create::create
        ))
        .routes(routes!(
            action::user::update::update,
            action::user::delete::delete
        ))
        .routes(routes!(action::user::me::me))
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

    let (routes, mut openapi) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .merge(public_routes)
        .merge(streaming_routes)
        .merge(api_routes)
        .split_for_parts();
    complete_document(&mut openapi);
    // Serialized once: the document cannot change while the server runs.
    let openapi_json = axum::body::Bytes::from(
        openapi
            .to_pretty_json()
            .expect("the OpenAPI document serializes"),
    );

    let mut app = routes
        // Public, like the API reference it is.
        .route(
            "/openapi.json",
            get(
                move || async move { ([(header::CONTENT_TYPE, "application/json")], openapi_json) },
            ),
        )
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

    const COMMITTED_OPENAPI: &str = "documentation/reference/openapi.json";

    /// The document `GET /openapi.json` serves, without `info.version`, which
    /// follows the crate's version and would fail every release.
    async fn served_openapi() -> serde_json::Value {
        let server = TestServer::new(new_test_app().await);
        let response = server.get("/openapi.json").await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let mut document: serde_json::Value = response.json();
        document["info"].as_object_mut().unwrap().remove("version");
        document
    }

    #[tokio::test]
    async fn the_openapi_document_matches_the_committed_one() {
        let committed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(COMMITTED_OPENAPI).expect("the committed document"),
        )
        .unwrap();

        assert!(
            served_openapi().await == committed,
            "{COMMITTED_OPENAPI} is out of date: run `cargo test write_the_openapi_document -- --ignored` and commit it"
        );
    }

    #[tokio::test]
    #[ignore = "writes the committed OpenAPI document"]
    async fn write_the_openapi_document() {
        let document = served_openapi().await;
        let json = serde_json::to_string_pretty(&document).unwrap() + "\n";
        std::fs::write(COMMITTED_OPENAPI, json).unwrap();
    }

    #[tokio::test]
    async fn every_schema_reference_of_the_openapi_document_resolves() {
        fn refs(value: &serde_json::Value, found: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    if let Some(serde_json::Value::String(r)) = map.get("$ref") {
                        found.push(r.clone());
                    }
                    map.values().for_each(|v| refs(v, found));
                }
                serde_json::Value::Array(items) => items.iter().for_each(|v| refs(v, found)),
                _ => {}
            }
        }

        let document = served_openapi().await;
        let mut found = Vec::new();
        refs(&document, &mut found);
        let schemas = &document["components"]["schemas"];
        let dangling: Vec<_> = found
            .iter()
            .filter(|r| {
                r.strip_prefix("#/components/schemas/")
                    .is_none_or(|name| schemas.get(name).is_none())
            })
            .collect();
        assert!(dangling.is_empty(), "unresolved references: {dangling:?}");
    }

    #[tokio::test]
    async fn the_openapi_document_lists_every_route_with_auth_where_needed() {
        let document = served_openapi().await;
        let paths = document["paths"].as_object().unwrap();
        assert!(paths.contains_key("/deployments/{id}"));
        assert_eq!(paths.len(), 33);
        // Public routes opt out of the global bearer requirement.
        assert_eq!(paths["/login"]["post"]["security"], serde_json::json!([{}]));
        assert!(paths["/deployments"]["post"].get("security").is_none());
        assert_eq!(document["security"], serde_json::json!([{ "bearer": [] }]));
        // A stream can also be opened with a ticket in the query.
        assert_eq!(
            paths["/deployments/{id}/logs"]["get"]["security"],
            serde_json::json!([{ "bearer": [] }, { "ticket": [] }])
        );

        // The shared errors come from the route's kind: the auth layer's body,
        // the scope `scope_for_route` gives, none on `/logout`, which needs no
        // scope, and the JSON body errors only where there is a body.
        let create = &paths["/deployments"]["post"]["responses"];
        assert_eq!(
            create["401"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/ErrorMessage"
        );
        assert!(
            create["403"]["description"]
                .as_str()
                .unwrap()
                .contains("`deployments:write`")
        );
        assert_eq!(
            create["422"]["content"]["application/problem+json"]["schema"]["$ref"],
            "#/components/schemas/Problem"
        );
        assert!(paths["/logout"]["post"]["responses"].get("403").is_none());
        assert!(
            paths["/deployments"]["get"]["responses"]
                .get("422")
                .is_none()
        );
        // A route's own description of a status wins.
        assert_eq!(
            paths["/login"]["post"]["responses"]["401"]["description"],
            "Unknown user or wrong password"
        );

        // Request bodies refuse unknown keys at any depth.
        let schemas = &document["components"]["schemas"];
        assert_eq!(schemas["DeploymentInput"]["additionalProperties"], false);
        assert_eq!(schemas["DeploymentConfig"]["additionalProperties"], false);
        // The registry password is never returned.
        assert_eq!(
            schemas["DeploymentConfig"]["properties"]["password"]["writeOnly"],
            true
        );

        // Client generators name their methods after these.
        let mut ids: Vec<&str> = paths
            .values()
            .flat_map(|operations| operations.as_object().unwrap().values())
            .map(|operation| operation["operationId"].as_str().unwrap())
            .collect();
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), count, "operationId must be unique");
    }
}
