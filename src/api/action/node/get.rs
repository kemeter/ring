use axum::Json;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::Serialize;
use std::env::consts;
use sysinfo::{LoadAvg, System};
use tracing::error;

// Scope (`deployments:read`) is enforced centrally by the auth middleware:
// node info is host-level and has no dedicated scope, so it shares the
// deployment read scope.
#[utoipa::path(
    get,
    path = "/node/get",
    operation_id = "getNode",
    tag = "server",
    responses(
        (status = 200, description = "The host", body = crate::api::action::node::get::NodeInfo),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
    ),
)]
pub(crate) async fn get() -> impl IntoResponse {
    match get_node_info() {
        Ok(info) => Json(info).into_response(),
        Err(e) => {
            error!("reading the node information failed: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// The host this Ring server runs on.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct NodeInfo {
    hostname: String,
    os: &'static str,
    arch: &'static str,
    /// Time since boot, e.g. `"3600s"`.
    uptime: String,
    cpu_count: i64,
    /// GiB.
    memory_total: f64,
    /// GiB.
    memory_available: f64,
    /// 1, 5 and 15 minute load averages.
    load_average: [f64; 3],
}

fn get_node_info() -> Result<NodeInfo, sysinfo::Error> {
    let mut sys = System::new_all()?;
    sys.refresh_all();

    let load: LoadAvg = System::load_average()?;

    let memory_total_gib = sys.total_memory() as f64 / 1024.0 / 1024.0 / 1024.0; // 3 divisions
    let memory_available_gib = sys.available_memory() as f64 / 1024.0 / 1024.0 / 1024.0;

    Ok(NodeInfo {
        hostname: System::host_name().unwrap_or_default(),
        os: consts::OS,
        arch: consts::ARCH,
        uptime: format!("{}s", System::uptime()?),
        cpu_count: sys.cpus().len() as i64,
        memory_total: memory_total_gib,
        memory_available: memory_available_gib,
        load_average: [load.one, load.five, load.fifteen],
    })
}

#[cfg(test)]
mod tests {
    use crate::api::server::tests::login;
    use crate::api::server::tests::new_test_app;
    use axum::http::StatusCode;
    use axum_test::TestServer;

    #[tokio::test]
    async fn get() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/node/get")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
    }

    #[tokio::test]
    async fn get_without_auth() {
        let app = new_test_app().await;
        let server = TestServer::new(app);
        let response = server.get("/node/get").await;

        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }
}
