use axum::extract::State;
use axum::response::Response;
use axum::{Json, response::IntoResponse};

use crate::api::dto::namespace::NamespaceOutput;
use crate::api::server::Db;
use crate::models::namespace as NamespaceModel;

// Scope (`namespaces:read`) is enforced centrally by the auth middleware.
#[utoipa::path(
    get,
    path = "/namespaces",
    operation_id = "listNamespaces",
    tag = "namespaces",
    responses(
        (status = 200, description = "The namespaces", body = Vec<crate::api::dto::namespace::NamespaceOutput>),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
    ),
)]
pub(crate) async fn list(
    State(pool): State<Db>,
    State(configuration): State<std::sync::Arc<crate::config::config::Config>>,
) -> Response {
    let mut namespaces: Vec<NamespaceOutput> = Vec::new();

    let list_namespaces = match NamespaceModel::find_all(&pool).await {
        Ok(list) => list,
        Err(e) => {
            error!("Failed to list namespaces: {}", e);
            return Json(namespaces).into_response();
        }
    };

    for namespace in list_namespaces.into_iter() {
        let output =
            NamespaceOutput::from_to_model(namespace, configuration.server.admission.default_level);
        namespaces.push(output);
    }

    Json(namespaces).into_response()
}

#[cfg(test)]
mod tests {
    use crate::api::dto::namespace::NamespaceOutput;
    use crate::api::server::tests::login;
    use crate::api::server::tests::new_test_app;
    use axum::http::StatusCode;
    use axum_test::TestServer;

    #[tokio::test]
    async fn list_all_namespaces() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        // Create some namespaces first
        server
            .post("/namespaces")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&serde_json::json!({"name": "production"}))
            .await;

        server
            .post("/namespaces")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&serde_json::json!({"name": "staging"}))
            .await;

        let response = server
            .get("/namespaces")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let namespaces = response.json::<Vec<NamespaceOutput>>();
        assert_eq!(2, namespaces.len());
    }
}
