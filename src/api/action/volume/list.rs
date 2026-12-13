use crate::api::auth::{Auth, filter_by_namespace};
use crate::api::list_query::{ListQuery, QueryError};
use crate::api::server::Db;
use crate::api::validation::problem_response;
use crate::models::volumes;
use axum::extract::{FromRequestParts, State};
use axum::{Json, response::IntoResponse};
use http::StatusCode;
use http::request::Parts;
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub(crate) struct QueryParameters {
    namespaces: Vec<String>,
    names: Vec<String>,
}

impl<S> FromRequestParts<S> for QueryParameters
where
    S: Send + Sync,
{
    type Rejection = QueryError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let mut query = ListQuery::parse(parts.uri.query(), &["namespace", "name"])?;
        Ok(QueryParameters {
            namespaces: query.all("namespace"),
            names: query.all("name"),
        })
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
        ("name" = Option<Vec<String>>, Query, description = "Only these names. Repeat it, or use `name[]`"),
    ),
    responses(
        (status = 200, description = "The volumes", body = Vec<crate::api::action::volume::list::VolumeOutput>),
        (status = 400, description = "An unknown query parameter, or an empty or invalid value", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 500, description = "The volumes could not be read", body = crate::api::validation::Problem, content_type = "application/problem+json"),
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
    if !query_parameters.names.is_empty() {
        filters.insert(String::from("name"), query_parameters.names);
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
            problem_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
                "failed to list volumes",
            )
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

/// The filtering contract of `GET /volumes`.
#[cfg(test)]
mod filter_tests {
    use crate::api::testing::TestApp;
    use axum::http::StatusCode;
    use axum_test::TestResponse;
    use serde_json::json;
    use std::collections::BTreeSet;

    async fn seeded_admin() -> TestApp {
        let app = TestApp::admin().await;
        for namespace in ["vol-a", "vol-b"] {
            app.namespace(namespace).await;
        }
        for (namespace, name) in [
            ("vol-a", "db-data"),
            ("vol-a", "cache"),
            ("vol-b", "db-data"),
        ] {
            app.create("/volumes", json!({ "namespace": namespace, "name": name }))
                .await;
        }
        app
    }

    async fn pairs(app: &TestApp, query: &str) -> BTreeSet<(String, String)> {
        let response = app.get(&format!("/volumes?{query}")).await;
        response.assert_status_ok();
        response
            .json::<Vec<serde_json::Value>>()
            .into_iter()
            .map(|v| {
                (
                    v["namespace"].as_str().unwrap().to_string(),
                    v["name"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    fn set(pairs: &[(&str, &str)]) -> BTreeSet<(String, String)> {
        pairs
            .iter()
            .map(|(n, v)| (n.to_string(), v.to_string()))
            .collect()
    }

    fn assert_bad_request(response: &TestResponse, mentions: &str) {
        response.assert_status(StatusCode::BAD_REQUEST);
        assert!(
            response
                .header("content-type")
                .to_str()
                .unwrap()
                .starts_with("application/problem+json")
        );
        let detail = response.json::<serde_json::Value>()["detail"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(
            detail.contains(mentions),
            "detail {detail:?} should mention {mentions:?}"
        );
    }

    #[tokio::test]
    async fn namespace_keeps_exactly_that_namespace() {
        let app = seeded_admin().await;
        assert_eq!(
            pairs(&app, "namespace=vol-a").await,
            set(&[("vol-a", "db-data"), ("vol-a", "cache")])
        );
    }

    #[tokio::test]
    async fn name_is_a_filter() {
        // The model already filters on `name`; the endpoint used to drop it
        // and answer every volume.
        let app = seeded_admin().await;
        assert_eq!(
            pairs(&app, "name=db-data").await,
            set(&[("vol-a", "db-data"), ("vol-b", "db-data")])
        );
        assert_eq!(
            pairs(&app, "namespace=vol-b&name[]=db-data").await,
            set(&[("vol-b", "db-data")])
        );
    }

    #[tokio::test]
    async fn an_unknown_key_is_refused_rather_than_ignored() {
        let app = seeded_admin().await;
        for key in ["namespaces", "names", "label"] {
            assert_bad_request(&app.get(&format!("/volumes?{key}=x")).await, key);
        }
    }

    #[tokio::test]
    async fn an_empty_value_is_refused() {
        let app = seeded_admin().await;
        for key in ["namespace", "name"] {
            assert_bad_request(&app.get(&format!("/volumes?{key}=")).await, key);
        }
    }

    #[tokio::test]
    async fn a_database_failure_is_a_500_problem() {
        let app = seeded_admin().await;
        sqlx::query("ALTER TABLE volumes RENAME TO volumes_gone")
            .execute(&app.pool)
            .await
            .unwrap();
        let response = app.get("/volumes").await;
        response.assert_status(StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            response
                .header("content-type")
                .to_str()
                .unwrap()
                .starts_with("application/problem+json")
        );
    }

    #[tokio::test]
    async fn a_restricted_token_sees_only_its_namespaces() {
        let mut app = seeded_admin().await;
        app.act_as_pat(&["volumes:read"], &["vol-b"]).await;
        assert_eq!(pairs(&app, "").await, set(&[("vol-b", "db-data")]));
        assert_eq!(pairs(&app, "namespace=vol-a").await, set(&[]));
        assert_eq!(
            pairs(&app, "namespace=vol-a&namespace=vol-b&name=db-data").await,
            set(&[("vol-b", "db-data")])
        );
    }
}
