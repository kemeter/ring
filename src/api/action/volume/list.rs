use crate::api::auth::{Auth, filter_by_namespace};
use crate::api::server::Db;
use crate::models::volumes;
use axum::extract::{FromRequestParts, State};
use axum::{Json, response::IntoResponse};
use http::StatusCode;
use http::request::Parts;
use serde::Serialize;
use std::collections::HashMap;
use url::form_urlencoded::parse;

#[derive(Debug, Clone)]
pub(crate) struct QueryParameters {
    namespaces: Vec<String>,
}

impl<S> FromRequestParts<S> for QueryParameters
where
    S: Send + Sync,
{
    type Rejection = (StatusCode, axum::Json<serde_json::Value>);

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let request_uri = parts.uri.clone();
        let query = request_uri.query().unwrap_or("");
        let parsed: Vec<(String, String)> = parse(query.as_bytes()).into_owned().collect();

        let mut namespaces = Vec::new();
        for (key, value) in parsed {
            match key.as_str() {
                "namespace[]" | "namespace" => namespaces.push(value),
                _ => {}
            }
        }

        Ok(QueryParameters { namespaces })
    }
}

#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = VolumeListItem)]
struct VolumeOutput {
    id: String,
    created_at: String,
    updated_at: Option<String>,
    namespace: String,
    name: String,
    size: Option<i64>,
    backend_type: String,
    host_path: String,
    labels: HashMap<String, String>,
}

#[utoipa::path(
    get,
    path = "/volumes",
    operation_id = "listVolumes",
    tag = "volumes",
    params(
        ("namespace" = Option<Vec<String>>, Query, description = "Only these namespaces. Repeat it, or use `namespace[]`"),
    ),
    responses(
        (status = 200, description = "The volumes", body = Vec<crate::api::action::volume::list::VolumeOutput>),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
    ),
)]
pub(crate) async fn list(
    query_parameters: QueryParameters,
    State(pool): State<Db>,
    auth: Auth,
) -> impl IntoResponse {
    let mut filters: HashMap<String, Vec<String>> = HashMap::new();
    if !query_parameters.namespaces.is_empty() {
        filters.insert(String::from("namespace"), query_parameters.namespaces);
    }

    match volumes::find_all(&pool, filters).await {
        Ok(list) => {
            // The `namespace[]` query parameter is the caller's own filter, not
            // a boundary: a namespace-scoped token must not see other
            // namespaces' volumes (host_path included) just by omitting it.
            let list = filter_by_namespace(&auth.source, list, |v| v.namespace.as_str());

            let output: Vec<VolumeOutput> = list
                .into_iter()
                .map(|volume| VolumeOutput {
                    labels: volume.labels_map(),
                    id: volume.id,
                    created_at: volume.created_at,
                    updated_at: volume.updated_at,
                    namespace: volume.namespace,
                    name: volume.name,
                    size: volume.size,
                    backend_type: volume.backend_type,
                    host_path: volume.host_path,
                })
                .collect();
            (StatusCode::OK, Json(output)).into_response()
        }
        Err(e) => {
            error!("Failed to list volumes: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "Failed to list volumes" })),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::api::server::tests::{login, new_test_app};
    use axum::http::StatusCode;
    use axum_test::TestServer;
    use serde_json::json;

    #[tokio::test]
    async fn list_returns_created_volumes() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        server
            .post("/namespaces")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({ "name": "production" }))
            .await;
        server
            .post("/volumes")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({ "namespace": "production", "name": "db-data" }))
            .await;

        let response = server
            .get("/volumes")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
        let body: serde_json::Value = response.json();
        let arr = body.as_array().unwrap();
        assert!(arr.iter().any(|v| v["name"] == "db-data"));
    }
}
