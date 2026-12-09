use axum::extract::State;
use axum::{Json, extract::Path, response::IntoResponse};

use crate::api::auth::{Auth, require_namespace};
use crate::api::dto::config::ConfigOutput;
use crate::api::server::Db;
use crate::models::config;
use axum::http::StatusCode;

#[utoipa::path(
    get,
    path = "/configs/{id}",
    operation_id = "getConfig",
    tag = "configs",
    params(
        ("id" = String, Path, description = "Config id"),
    ),
    responses(
        (status = 200, description = "The config", body = crate::api::dto::config::ConfigOutput),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
        (status = 404, description = "Not found"),
    ),
)]
pub(crate) async fn get(
    Path(id): Path<String>,
    auth: Auth,
    State(pool): State<Db>,
) -> impl IntoResponse {
    match config::find(&pool, &id).await {
        Ok(Some(config)) => {
            // Scope (`configs:read`) is enforced centrally; the namespace
            // boundary is checked here against the loaded config.
            if let Err(resp) = require_namespace(&auth.source, &config.namespace) {
                return resp;
            }
            let output = ConfigOutput::from_to_model(config);
            Json(output).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use crate::api::testing::TestApp;

    use crate::api::server::tests::login;
    use crate::api::server::tests::new_test_app;
    use axum::http::StatusCode;
    use axum_test::TestServer;

    #[tokio::test]
    async fn not_fount() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/configs/1")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn get() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/configs/cde7806a-21af-473b-968b-08addc7bf0ba")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
    }

    #[tokio::test]
    async fn pat_limited_to_another_namespace_cannot_read_it() {
        let mut app = TestApp::admin().await;
        let id = app
            .create(
                "/configs",
                serde_json::json!({
                    "namespace": "tenant-b",
                    "name": "app",
                    "data": "{\"app.conf\": \"port=80\"}"
                }),
            )
            .await;
        app.act_as_pat(&["configs:read"], &["tenant-a"]).await;
        app.get(&format!("/configs/{id}"))
            .await
            .assert_status_forbidden();
    }
}
