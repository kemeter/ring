use axum::extract::State;
use axum::{Json, extract::Path, response::IntoResponse};

use crate::api::auth::{Auth, require_namespace};
use crate::api::dto::deployment::{DeploymentInstance, DeploymentOutput};
use crate::api::server::{Db, RuntimeMap};
use crate::models::deployments;
use axum::http::StatusCode;

#[utoipa::path(
    get,
    path = "/deployments/{id}",
    operation_id = "getDeployment",
    tag = "deployments",
    params(
        ("id" = String, Path, description = "Deployment id"),
    ),
    responses(
        (status = 200, description = "The deployment, with its instances", body = crate::api::dto::deployment::DeploymentOutput),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
        (status = 404, description = "Not found"),
    ),
)]
pub(crate) async fn get(
    Path(id): Path<String>,
    auth: Auth,
    State(pool): State<Db>,
    State(runtimes): State<RuntimeMap>,
) -> impl IntoResponse {
    match deployments::find(&pool, &id).await {
        Ok(Some(deployment)) => {
            // Scope (`deployments:read`) is enforced centrally; the namespace
            // boundary is checked here against the loaded deployment.
            if let Err(resp) = require_namespace(&auth.source, &deployment.namespace) {
                return resp;
            }
            let mut output = DeploymentOutput::from_to_model(deployment.clone());
            if let Some(rt) = runtimes.get(&deployment.runtime) {
                let ids = rt.list_instances(deployment.id, "running").await;
                let mut instances = Vec::with_capacity(ids.len());
                for instance_id in ids {
                    let address = rt
                        .instance_address(&instance_id)
                        .await
                        .map(|ip| ip.to_string());
                    instances.push(DeploymentInstance {
                        id: instance_id,
                        address,
                    });
                }
                output.instances = instances;
            }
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
    use crate::api::server::tests::{new_test_app, new_test_app_with_pool};
    use axum::http::StatusCode;
    use axum_test::TestServer;

    #[tokio::test]
    async fn not_fount() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/deployments/1")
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
            .get("/deployments/658c0199-85a2-49da-86d6-1ecd2e427118")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
    }

    #[tokio::test]
    async fn get_deployment_with_image_digest() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/deployments/a71f2492-b7c5-42ef-98f8-4hg2527gh451")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
        let body: serde_json::Value = response.json();
        assert_eq!(body["image_digest"], "sha256:abc123def456789");
    }

    #[tokio::test]
    async fn get_deployment_without_image_digest() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/deployments/658c0199-85a2-49da-86d6-1ecd2e427118")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
        let body: serde_json::Value = response.json();
        assert!(body.get("image_digest").is_none() || body["image_digest"].is_null());
    }

    #[tokio::test]
    async fn never_returns_the_registry_password() {
        let (pool, app) = new_test_app_with_pool().await;
        sqlx::query("UPDATE deployment SET config = ? WHERE id = ?")
            .bind(r#"{"image_pull_policy":"Always","server":"registry.example.com","username":"ci","password":"hunter2"}"#)
            .bind("658c0199-85a2-49da-86d6-1ecd2e427118")
            .execute(&pool)
            .await
            .unwrap();
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response = server
            .get("/deployments/658c0199-85a2-49da-86d6-1ecd2e427118")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;
        response.assert_status_ok();
        assert!(!response.text().contains("hunter2"));
        let body: serde_json::Value = response.json();
        assert_eq!(body["config"]["username"], "ci");
        assert!(body["config"]["password"].is_null());

        let list = server
            .get("/deployments")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;
        list.assert_status_ok();
        assert!(!list.text().contains("hunter2"));
    }

    #[tokio::test]
    async fn pat_limited_to_another_namespace_cannot_read_it() {
        let mut app = TestApp::admin().await;
        let id = app
            .create(
                "/deployments",
                serde_json::json!({
                    "runtime": "docker",
                    "namespace": "tenant-b",
                    "name": "web",
                    "image": "nginx:alpine"
                }),
            )
            .await;
        app.act_as_pat(&["deployments:read"], &["tenant-a"]).await;
        app.get(&format!("/deployments/{id}"))
            .await
            .assert_status_forbidden();
    }
}
