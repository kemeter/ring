use axum::extract::State;
use axum::{Json, extract::Path, response::IntoResponse};

use crate::api::dto::namespace::NamespaceOutput;
use crate::api::server::Db;
use crate::models::namespace;
use axum::http::StatusCode;

// Scope (`namespaces:read`) is enforced centrally by the auth middleware.
#[utoipa::path(
    get,
    path = "/namespaces/{id}",
    operation_id = "getNamespace",
    tag = "namespaces",
    params(
        ("id" = String, Path, description = "Namespace name"),
    ),
    responses(
        (status = 200, description = "The namespace", body = crate::api::dto::namespace::NamespaceOutput),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
        (status = 404, description = "Not found"),
    ),
)]
pub(crate) async fn get(
    Path(id): Path<String>,
    State(pool): State<Db>,
    State(configuration): State<std::sync::Arc<crate::config::config::Config>>,
) -> impl IntoResponse {
    match namespace::find(&pool, &id).await {
        Ok(Some(ns)) => {
            let output =
                NamespaceOutput::from_to_model(ns, configuration.server.admission.default_level);
            Json(output).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use crate::api::dto::namespace::NamespaceOutput;
    use crate::api::server::tests::login;
    use crate::api::server::tests::new_test_app;
    use axum::http::StatusCode;
    use axum_test::TestServer;

    #[tokio::test]
    async fn not_found() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/namespaces/nonexistent")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn get_namespace() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        // Create a namespace first
        let create_response = server
            .post("/namespaces")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&serde_json::json!({"name": "test-ns"}))
            .await;

        let created = create_response.json::<NamespaceOutput>();

        let response = server
            .get(&format!("/namespaces/{}", created.id))
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
        let ns = response.json::<NamespaceOutput>();
        assert_eq!(ns.name, "test-ns");
    }
}
