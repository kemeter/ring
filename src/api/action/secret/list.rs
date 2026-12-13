use crate::api::auth::{Auth, filter_by_namespace};
use crate::api::list_query::{ListQuery, QueryError};
use crate::api::server::Db;
use crate::api::validation::problem_response;
use crate::models::secret as SecretModel;
use axum::extract::{FromRequestParts, State};
use axum::response::Response;
use axum::{Json, response::IntoResponse};
use http::StatusCode;
use http::request::Parts;
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub(crate) struct QueryParameters {
    namespaces: Vec<String>,
}

impl<S> FromRequestParts<S> for QueryParameters
where
    S: Send + Sync,
{
    type Rejection = QueryError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let mut query = ListQuery::parse(parts.uri.query(), &["namespace"])?;
        Ok(QueryParameters {
            namespaces: query.all("namespace"),
        })
    }
}

#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = SecretListItem)]
struct SecretOutput {
    id: String,
    created_at: String,
    updated_at: Option<String>,
    namespace: String,
    name: String,
}

#[utoipa::path(
    get,
    path = "/secrets",
    operation_id = "listSecrets",
    tag = "secrets",
    params(
        ("namespace" = Option<Vec<String>>, Query, description = "Only these namespaces. Repeat it, or use `namespace[]`"),
    ),
    responses(
        (status = 200, description = "The secrets, without their values", body = Vec<crate::api::action::secret::list::SecretOutput>),
        (status = 400, description = "An unknown query parameter, or an empty or invalid value", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 500, description = "The secrets could not be read", body = crate::api::validation::Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn list(
    query_parameters: QueryParameters,
    State(pool): State<Db>,
    auth: Auth,
) -> Response {
    // Scope (`secrets:read`) is enforced centrally. The `?namespace=` filter is
    // a caller convenience, not a security boundary: a namespace-scoped PAT
    // must never see other namespaces' secrets even if it omits the filter, so
    // the result set is filtered through the token's namespace boundary below.
    let mut filters: HashMap<String, Vec<String>> = HashMap::new();

    if !query_parameters.namespaces.is_empty() {
        filters.insert(String::from("namespace"), query_parameters.namespaces);
    }

    let secrets = match SecretModel::find_all(&pool, filters).await {
        Ok(list) => list,
        Err(e) => {
            error!("Failed to list secrets: {}", e);
            return problem_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
                "failed to list secrets",
            );
        }
    };

    let secrets = filter_by_namespace(&auth.source, secrets, |s| s.namespace.as_str());

    let output: Vec<SecretOutput> = secrets
        .into_iter()
        .map(|s| SecretOutput {
            id: s.id,
            created_at: s.created_at,
            updated_at: s.updated_at,
            namespace: s.namespace,
            name: s.name,
        })
        .collect();

    Json(output).into_response()
}

#[cfg(test)]
mod tests {
    use crate::api::server::tests::{login, new_test_app};
    use crate::models::secret::set_test_key;
    use axum::http::StatusCode;
    use axum_test::TestServer;
    use serde_json::json;

    #[tokio::test]
    async fn list_returns_the_secrets_of_the_requested_namespace() {
        set_test_key();
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        for (namespace, name) in [
            ("list-a", "first"),
            ("list-a", "second"),
            ("list-b", "other"),
        ] {
            server
                .post("/namespaces")
                .add_header("Authorization", format!("Bearer {}", token))
                .json(&json!({ "name": namespace }))
                .await;
            let response = server
                .post("/secrets")
                .add_header("Authorization", format!("Bearer {}", token))
                .json(&json!({ "namespace": namespace, "name": name, "value": "v" }))
                .await;
            assert_eq!(response.status_code(), StatusCode::CREATED);
        }

        let response = server
            .get("/secrets?namespace=list-a")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let body: Vec<serde_json::Value> = response.json();
        let mut names: Vec<&str> = body.iter().map(|s| s["name"].as_str().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["first", "second"]);
        assert!(
            body.iter().all(|s| s.get("value").is_none()),
            "values are never listed"
        );
    }
}

/// The filtering contract of `GET /secrets`.
#[cfg(test)]
mod filter_tests {
    use crate::api::testing::TestApp;
    use crate::models::secret::set_test_key;
    use axum::http::StatusCode;
    use axum_test::TestResponse;
    use serde_json::json;
    use std::collections::BTreeSet;

    async fn seeded_admin() -> TestApp {
        set_test_key();
        let app = TestApp::admin().await;
        for namespace in ["sec-a", "sec-b"] {
            app.namespace(namespace).await;
        }
        for (namespace, name) in [("sec-a", "one"), ("sec-a", "two"), ("sec-b", "three")] {
            app.create(
                "/secrets",
                json!({ "namespace": namespace, "name": name, "value": "v" }),
            )
            .await;
        }
        app
    }

    async fn names(app: &TestApp, query: &str) -> BTreeSet<String> {
        let response = app.get(&format!("/secrets?{query}")).await;
        response.assert_status_ok();
        response
            .json::<Vec<serde_json::Value>>()
            .into_iter()
            .map(|s| s["name"].as_str().unwrap().to_string())
            .collect()
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| n.to_string()).collect()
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
        assert_eq!(names(&app, "namespace=sec-a").await, set(&["one", "two"]));
        assert_eq!(
            names(&app, "namespace[]=sec-a&namespace=sec-b").await,
            set(&["one", "two", "three"])
        );
    }

    #[tokio::test]
    async fn an_unknown_key_is_refused_rather_than_ignored() {
        let app = seeded_admin().await;
        for key in ["namespaces", "name"] {
            assert_bad_request(&app.get(&format!("/secrets?{key}=x")).await, key);
        }
    }

    #[tokio::test]
    async fn an_empty_value_is_refused() {
        let app = seeded_admin().await;
        assert_bad_request(&app.get("/secrets?namespace=").await, "namespace");
    }

    #[tokio::test]
    async fn a_database_failure_is_a_500_not_an_empty_list() {
        let app = seeded_admin().await;
        sqlx::query("ALTER TABLE secret RENAME TO secret_gone")
            .execute(&app.pool)
            .await
            .unwrap();
        let response = app.get("/secrets").await;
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
        app.act_as_pat(&["secrets:read"], &["sec-b"]).await;
        assert_eq!(names(&app, "").await, set(&["three"]));
        assert_eq!(names(&app, "namespace=sec-a").await, set(&[]));
        assert_eq!(
            names(&app, "namespace=sec-a&namespace=sec-b").await,
            set(&["three"])
        );
    }
}
