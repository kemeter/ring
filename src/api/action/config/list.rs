use axum::extract::{FromRequestParts, State};
use axum::{Json, response::IntoResponse};
use std::collections::HashMap;

use http::request::Parts;

use crate::api::auth::{Auth, filter_by_namespace};
use crate::api::dto::config::ConfigOutput;
use crate::api::list_query::{ListQuery, QueryError};
use crate::api::server::Db;
use crate::api::validation::problem_response;
use crate::models::config as ConfigModel;
use axum::response::Response;
use http::StatusCode;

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

#[utoipa::path(
    get,
    path = "/configs",
    operation_id = "listConfigs",
    tag = "configs",
    params(
        ("namespace" = Option<Vec<String>>, Query, description = "Only these namespaces. Repeat it, or use `namespace[]`"),
        ("name" = Option<Vec<String>>, Query, description = "Only these names. Repeat it, or use `name[]`"),
    ),
    responses(
        (status = 200, description = "The configs", body = Vec<crate::api::dto::config::ConfigOutput>),
        (status = 400, description = "An unknown query parameter, or an empty or invalid value", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 500, description = "The configs could not be read", body = crate::api::validation::Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn list(
    query_parameters: QueryParameters,
    State(pool): State<Db>,
    auth: Auth,
) -> Response {
    // Scope (`configs:read`) is enforced centrally. The result is filtered
    // through the token's namespace boundary so a namespace-scoped PAT never
    // sees configs outside its namespaces, regardless of the `?namespace=`
    // filter it supplies.
    let mut configs: Vec<ConfigOutput> = Vec::new();

    let mut filters: HashMap<String, Vec<String>> = HashMap::new();

    if !query_parameters.namespaces.is_empty() {
        filters.insert(String::from("namespace"), query_parameters.namespaces);
    }

    if !query_parameters.names.is_empty() {
        filters.insert(String::from("name"), query_parameters.names);
    }

    let list_configs = match ConfigModel::find_all(&pool, filters).await {
        Ok(list) => list,
        Err(e) => {
            error!("Failed to list configs: {}", e);
            return problem_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
                "failed to list configs",
            );
        }
    };

    let list_configs = filter_by_namespace(&auth.source, list_configs, |c| c.namespace.as_str());

    for config in list_configs.into_iter() {
        let output = ConfigOutput::from_to_model(config.clone());
        configs.push(output);
    }

    Json(configs).into_response()
}

#[cfg(test)]
mod tests {
    use crate::api::dto::config::ConfigOutput;
    use crate::api::server::tests::login;
    use crate::api::server::tests::new_test_app;
    use axum::http::StatusCode;
    use axum_test::TestServer;

    #[tokio::test]
    async fn list_all_configs() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/configs")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let configs = response.json::<Vec<ConfigOutput>>();
        assert_eq!(4, configs.len()); // Should have 4 configs from fixtures
    }

    #[tokio::test]
    async fn list_configs_filter_by_namespace_production() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/configs?namespace=production")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let configs = response.json::<Vec<ConfigOutput>>();
        assert_eq!(2, configs.len()); // Should have 2 configs in production namespace

        // Verify all configs are in production namespace
        for config in configs {
            assert_eq!(config.namespace, "production");
        }
    }

    #[tokio::test]
    async fn list_configs_filter_by_namespace_staging() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/configs?namespace=staging")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let configs = response.json::<Vec<ConfigOutput>>();
        assert_eq!(1, configs.len()); // Should have 1 config in staging namespace
        assert_eq!(configs[0].namespace, "staging");
        assert_eq!(configs[0].name, "app.properties");
    }

    #[tokio::test]
    async fn list_configs_filter_by_multiple_namespaces() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/configs?namespace=kemeter&namespace=staging")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let configs = response.json::<Vec<ConfigOutput>>();
        assert_eq!(2, configs.len()); // Should have 2 configs (1 from kemeter + 1 from staging)

        // Verify configs are from the right namespaces
        let namespaces: Vec<String> = configs.iter().map(|c| c.namespace.clone()).collect();
        assert!(namespaces.contains(&"kemeter".to_string()));
        assert!(namespaces.contains(&"staging".to_string()));
    }

    #[tokio::test]
    async fn list_configs_filter_by_nonexistent_namespace() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/configs?namespace=nonexistent")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let configs = response.json::<Vec<ConfigOutput>>();
        assert_eq!(0, configs.len()); // Should have no configs
    }

    #[tokio::test]
    async fn list_configs_filter_by_name() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/configs?name=app.properties")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let configs = response.json::<Vec<ConfigOutput>>();
        assert_eq!(2, configs.len()); // production + staging both have app.properties
        for config in configs {
            assert_eq!(config.name, "app.properties");
        }
    }

    #[tokio::test]
    async fn list_configs_filter_by_namespace_and_name() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/configs?namespace=staging&name=app.properties")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let configs = response.json::<Vec<ConfigOutput>>();
        assert_eq!(1, configs.len());
        assert_eq!(configs[0].namespace, "staging");
        assert_eq!(configs[0].name, "app.properties");
    }

    #[tokio::test]
    async fn list_configs_filter_by_nonexistent_name() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/configs?name=nonexistent")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let configs = response.json::<Vec<ConfigOutput>>();
        assert_eq!(0, configs.len());
    }
}

/// The filtering contract of `GET /configs`, on the shared config fixtures:
/// `kemeter/nginx.conf`, `production/app.properties`,
/// `production/redis.conf` and `staging/app.properties`.
#[cfg(test)]
mod filter_tests {
    use crate::api::testing::TestApp;
    use axum::http::StatusCode;
    use axum_test::TestResponse;
    use std::collections::BTreeSet;

    async fn pairs(app: &TestApp, query: &str) -> BTreeSet<(String, String)> {
        let response = app.get(&format!("/configs?{query}")).await;
        response.assert_status_ok();
        response
            .json::<Vec<serde_json::Value>>()
            .into_iter()
            .map(|c| {
                (
                    c["namespace"].as_str().unwrap().to_string(),
                    c["name"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    fn set(pairs: &[(&str, &str)]) -> BTreeSet<(String, String)> {
        pairs
            .iter()
            .map(|(n, c)| (n.to_string(), c.to_string()))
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
    async fn namespace_and_name_must_both_match() {
        let app = TestApp::admin().await;
        assert_eq!(
            pairs(&app, "namespace=production&name=app.properties").await,
            set(&[("production", "app.properties")])
        );
    }

    #[tokio::test]
    async fn repeated_names_are_a_union() {
        let app = TestApp::admin().await;
        assert_eq!(
            pairs(&app, "name[]=nginx.conf&name=redis.conf").await,
            set(&[("kemeter", "nginx.conf"), ("production", "redis.conf")])
        );
    }

    #[tokio::test]
    async fn an_unknown_key_is_refused_rather_than_ignored() {
        let app = TestApp::admin().await;
        // `names` would otherwise list every config.
        for key in ["names", "namespaces", "label"] {
            assert_bad_request(&app.get(&format!("/configs?{key}=x")).await, key);
        }
    }

    #[tokio::test]
    async fn an_empty_value_is_refused() {
        let app = TestApp::admin().await;
        for key in ["namespace", "name"] {
            assert_bad_request(&app.get(&format!("/configs?{key}=")).await, key);
        }
    }

    #[tokio::test]
    async fn a_database_failure_is_a_500_not_an_empty_list() {
        let app = TestApp::admin().await;
        sqlx::query("ALTER TABLE config RENAME TO config_gone")
            .execute(&app.pool)
            .await
            .unwrap();
        let response = app.get("/configs").await;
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
        let mut app = TestApp::admin().await;
        app.act_as_pat(&["configs:read"], &["production"]).await;
        assert_eq!(
            pairs(&app, "").await,
            set(&[
                ("production", "app.properties"),
                ("production", "redis.conf")
            ])
        );
        assert_eq!(pairs(&app, "namespace=staging").await, set(&[]));
        assert_eq!(
            pairs(
                &app,
                "namespace=staging&namespace=production&name=app.properties"
            )
            .await,
            set(&[("production", "app.properties")])
        );
    }
}
