use axum::extract::State;
use axum::response::Response;
use axum::{Json, response::IntoResponse};

use crate::api::dto::namespace::NamespaceOutput;
use crate::api::server::Db;
use crate::api::validation::problem_response;
use crate::models::namespace as NamespaceModel;
use axum::http::StatusCode;

// Scope (`namespaces:read`) is enforced centrally by the auth middleware.
#[utoipa::path(
    get,
    path = "/namespaces",
    operation_id = "listNamespaces",
    tag = "namespaces",
    responses(
        (status = 200, description = "The namespaces", body = Vec<crate::api::dto::namespace::NamespaceOutput>),
        (status = 500, description = "The namespaces could not be read", body = crate::api::validation::Problem, content_type = "application/problem+json"),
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
            return problem_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
                "failed to list namespaces",
            );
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

    /// A 500 answered as a problem, the way every list endpoint answers one.
    fn assert_problem_500(response: &axum_test::TestResponse) {
        response.assert_status(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            response
                .header("content-type")
                .to_str()
                .unwrap()
                .starts_with("application/problem+json")
        );
    }

    #[tokio::test]
    async fn a_database_failure_is_a_500_not_an_empty_list() {
        let app = crate::api::testing::TestApp::admin().await;
        sqlx::query("ALTER TABLE namespace RENAME TO namespace_gone")
            .execute(&app.pool)
            .await
            .unwrap();

        assert_problem_500(&app.get("/namespaces").await);
    }
}
