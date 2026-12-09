use crate::api::json::ApiJson;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::{Json, http::StatusCode};
use serde::Deserialize;
use validator::Validate;

use crate::api::action::config::on_change;
use crate::api::action::config::validation::{
    CONFIG_DATA_MAX, CONFIG_LABELS_MAX, CONFIG_NAME_MAX, CONFIG_NAME_MIN, CONFIG_NAME_PATTERN,
    data_violation,
};
use crate::api::auth::{Auth, require_namespace};
use crate::api::dto::config::ConfigOutput;
use crate::api::server::{Db, RuntimeMap};
use crate::api::validation::{ViolationList, problem_response};
use crate::models::audit_log;
use crate::models::config as ConfigModel;

#[derive(Deserialize, Debug, Validate, utoipa::ToSchema)]
pub(crate) struct UpdateConfigRequest {
    #[validate(
        length(
            min = "CONFIG_NAME_MIN",
            max = "CONFIG_NAME_MAX",
            code = "config.name.length",
            message = "must be 1 to 253 characters"
        ),
        regex(
            path = *CONFIG_NAME_PATTERN,
            code = "config.name.format",
            message = "must contain only lowercase letters, digits, '.' and '-', and start and end with an alphanumeric character"
        )
    )]
    pub name: String,

    #[validate(length(
        min = 1,
        max = "CONFIG_DATA_MAX",
        code = "config.data.length",
        message = "must be 1 to 1048576 bytes (1 MiB)"
    ))]
    pub data: String,

    #[validate(length(
        max = "CONFIG_LABELS_MAX",
        code = "config.labels.length",
        message = "must be at most 1000 characters"
    ))]
    #[serde(default)]
    pub labels: Option<String>,
}

#[derive(Deserialize, Debug, Default)]
pub(crate) struct UpdateConfigParams {
    /// Comma-separated names of deployments, in the config's namespace, that
    /// the caller is about to redeploy itself. Their `on_change` is skipped:
    /// redeploying them twice in a row would turn a rolling update into a
    /// replacement. `ring apply` sets it for the deployments of its manifest.
    #[serde(default)]
    skip_deployments: Option<String>,
}

#[utoipa::path(
    put,
    path = "/configs/{id}",
    operation_id = "updateConfig",
    tag = "configs",
    params(
        ("id" = String, Path, description = "Config id"),
        ("skip_deployments" = Option<String>, Query, description = "Comma-separated deployments whose `on_change` is skipped, because the caller redeploys them"),
    ),
    request_body = crate::api::action::config::update::UpdateConfigRequest,
    responses(
        (status = 200, description = "The config", body = crate::api::dto::config::ConfigOutput),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
        (status = 404, description = "Not found"),
        (status = 400, description = "The body is not JSON", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 413, description = "The body is over 2 MiB", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 415, description = "The `Content-Type` is not JSON", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 422, description = "A field is missing, invalid or unknown", body = crate::api::validation::Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn update(
    Path(id): Path<String>,
    Query(params): Query<UpdateConfigParams>,
    State(pool): State<Db>,
    State(runtimes): State<RuntimeMap>,
    auth: Auth,
    ApiJson(request): ApiJson<UpdateConfigRequest>,
) -> Response {
    let mut violations: ViolationList = match request.validate() {
        Ok(()) => ViolationList::new(),
        Err(errs) => errs.into(),
    };

    if let Some(violation) = data_violation(&request.data) {
        violations.push(violation);
    }

    if !violations.is_empty() {
        return violations.into_response();
    }

    match ConfigModel::find(&pool, &id).await {
        Ok(Some(mut config)) => {
            // Scope (`configs:write`) is enforced centrally; the namespace
            // boundary is checked here against the loaded config.
            if let Err(resp) = require_namespace(&auth.source, &config.namespace) {
                return resp;
            }
            // Deployments mount a config by name, so a rename leaves them
            // pointing at a config that no longer exists: there is nothing to
            // carry over to them, only content changes are.
            let propagate = config.name == request.name && config.data != request.data;
            config.name = request.name;
            config.data = request.data;
            config.labels = request.labels.unwrap_or_default();
            config.updated_at = Some(chrono::Utc::now().to_rfc3339());

            let skip: Vec<String> = params
                .skip_deployments
                .as_deref()
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect();

            match ConfigModel::update(&pool, config.clone(), propagate.then_some(&skip[..])).await {
                Ok(_) => {
                    let _ = audit_log::record(
                        &pool,
                        Some(&auth.user.id),
                        "update",
                        "config",
                        &config.name,
                        Some(&config.namespace),
                    )
                    .await;
                    if propagate {
                        on_change::propagate(&pool, &runtimes, &config.id).await;
                    }
                    let output = ConfigOutput::from_to_model(config);
                    (StatusCode::OK, Json(output)).into_response()
                }
                Err(_) => problem_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal Server Error",
                    "failed to update configuration",
                ),
            }
        }
        Ok(None) => problem_response(
            StatusCode::NOT_FOUND,
            "Not Found",
            format!("configuration '{}' does not exist", id),
        ),
        Err(_) => problem_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error",
            "database error",
        ),
    }
}

#[cfg(test)]
mod tests {
    use crate::api::testing::TestApp;

    use crate::api::dto::config::ConfigOutput;
    use crate::api::server::tests::login;
    use crate::api::server::tests::new_test_app;
    use axum::http::StatusCode;
    use axum_test::TestServer;
    use serde_json::json;

    #[tokio::test]
    async fn update_config_name() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response = server
            .put("/configs/cde7806a-21af-473b-968b-08addc7bf0ba")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "name": "updated-config-name",
                "data": "{\"key\": \"value\"}"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let config = response.json::<ConfigOutput>();
        assert_eq!(config.name, "updated-config-name");
        assert_eq!(config.data, "{\"key\": \"value\"}");
        assert!(config.updated_at.is_some());
    }

    #[tokio::test]
    async fn update_config_invalid_json_data_returns_422_violation() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response = server
            .put("/configs/cde7806a-21af-473b-968b-08addc7bf0ba")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "name": "my-config",
                "data": "invalid json"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = response.json::<serde_json::Value>();
        let codes: Vec<String> = body["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["code"].as_str().unwrap().to_string())
            .collect();
        assert!(codes.contains(&"config.data.invalid_json".to_string()));
    }

    #[tokio::test]
    async fn update_nonexistent_config_returns_problem_json_not_found() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response = server
            .put("/configs/nonexistent")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "name": "new-name",
                "data": "{\"test\": \"true\"}"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
        let body = response.json::<serde_json::Value>();
        assert_eq!(body["title"], "Not Found");
        assert!(body["detail"].as_str().unwrap().contains("nonexistent"));
    }

    #[tokio::test]
    async fn update_config_multiple_fields() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response = server
            .put("/configs/cde7806a-21af-473b-968b-08addc7bf0ba")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "name": "multi-update",
                "data": "{\"env\": \"production\"}",
                "labels": "{\"team\": \"backend\"}"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let config = response.json::<ConfigOutput>();
        assert_eq!(config.name, "multi-update");
        assert_eq!(config.data, "{\"env\": \"production\"}");
        assert_eq!(config.labels, "{\"team\": \"backend\"}");
    }

    #[tokio::test]
    async fn pat_limited_to_another_namespace_cannot_update_it() {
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
        app.put(&format!("/configs/{id}"))
            .json(&serde_json::json!({ "name": "app", "data": "{\"app.conf\": \"port=81\"}" }))
            .await
            .assert_status_forbidden();

        let data: String = sqlx::query_scalar("SELECT data FROM config WHERE id = ?")
            .bind(&id)
            .fetch_one(&app.pool)
            .await
            .unwrap();
        assert_eq!(
            data, "{\"app.conf\": \"port=80\"}",
            "a refused update must not write"
        );
    }
}
