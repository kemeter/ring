use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use http::StatusCode;

use crate::api::auth::{Auth, require_namespace};
use crate::api::server::Db;
use crate::models::audit_log;
use crate::models::config as ConfigModel;

#[utoipa::path(
    delete,
    path = "/configs/{id}",
    operation_id = "deleteConfig",
    tag = "configs",
    params(
        ("id" = String, Path, description = "Config id"),
    ),
    responses(
        (status = 204, description = "Deleted"),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
        (status = 404, description = "Not found"),
    ),
)]
pub(crate) async fn delete(Path(id): Path<String>, State(pool): State<Db>, auth: Auth) -> Response {
    // Load the row before deleting so the audit entry carries the real
    // namespace and name (same pattern as deployment/secret delete).
    let config = match ConfigModel::find(&pool, &id).await {
        Ok(Some(c)) => c,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            error!("Failed to look up configuration {}: {}", id, err);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    // Scope (`configs:write`) is enforced centrally; the namespace boundary is
    // checked here against the loaded config.
    if let Err(resp) = require_namespace(&auth.source, &config.namespace) {
        return resp;
    }

    let result = ConfigModel::delete(&pool, &id).await;
    if let Err(ref err) = result {
        error!("Failed to delete configuration with ID {}: {}", id, err);
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let _ = audit_log::record(
        &pool,
        Some(&auth.user.id),
        "delete",
        "config",
        &config.name,
        Some(&config.namespace),
    )
    .await;

    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use crate::api::testing::TestApp;

    use crate::api::server::tests::{login, new_test_app};
    use axum::http::StatusCode;
    use axum_test::TestServer;

    #[tokio::test]
    async fn delete() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response = server
            .delete("/configs/cde7806a-21af-473b-968b-08addc7bf0ba")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::NO_CONTENT);

        let response = server
            .get("/configs/cde7806a-21af-473b-968b-08addc7bf0ba")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn delete_not_found() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response = server
            .delete("/configs/00000000-0000-0000-0000-000000000000")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn pat_limited_to_another_namespace_cannot_delete_it() {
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
        app.act_as_pat(&["configs:write"], &["tenant-a"]).await;
        app.delete(&format!("/configs/{id}"))
            .await
            .assert_status_forbidden();

        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM config WHERE id = ?")
            .bind(&id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
        assert_eq!(left, 1, "a refused delete must leave the config in place");
    }
}
