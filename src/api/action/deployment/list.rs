use axum::extract::{FromRequestParts, State};
use axum::{Json, response::IntoResponse};
use std::collections::HashMap;
use std::str::FromStr;

use http::request::Parts;

use crate::api::auth::{Auth, filter_by_namespace, namespace_scope};
use crate::api::dto::deployment::{DeploymentInstance, DeploymentOutput};
use crate::api::list_query::{ListQuery, QueryError};
use crate::api::server::{Db, RuntimeMap};
use crate::api::validation::problem_response;
use crate::models::deployments::{self, DeploymentStatus, Reason};
use http::StatusCode;

#[derive(Debug, Clone)]
pub(crate) struct QueryParameters {
    namespaces: Vec<String>,
    status: Vec<DeploymentStatus>,
    reason: Vec<Reason>,
    kind: Vec<String>,
    /// `key` or `key=value` label selectors. A deployment matches only if it
    /// satisfies every one. Labels are stored as JSON in the `labels` column,
    /// so they are matched in memory rather than in SQL.
    labels: Vec<(String, Option<String>)>,
    /// When true, resolve the address of each running instance from the
    /// runtime. That costs one inspect per instance, so it is opt-in; the
    /// instance ids themselves are always listed.
    instances: bool,
}

const KINDS: &[&str] = &["worker", "job"];

impl<S> FromRequestParts<S> for QueryParameters
where
    S: Send + Sync,
{
    type Rejection = QueryError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let mut query = ListQuery::parse(
            parts.uri.query(),
            &[
                "namespace",
                "status",
                "reason",
                "kind",
                "label",
                "instances",
            ],
        )?;

        let labels = query
            .all("label")
            .into_iter()
            .map(|selector| {
                let (key, value) = match selector.split_once('=') {
                    Some((k, v)) => (k.to_string(), Some(v.to_string())),
                    None => (selector.clone(), None),
                };
                if key.is_empty() {
                    return Err(QueryError(format!(
                        "label selector `{selector}` has no key"
                    )));
                }
                Ok((key, value))
            })
            .collect::<Result<_, _>>()?;

        Ok(QueryParameters {
            namespaces: query.all("namespace"),
            status: query.all_parsed("status", |v| DeploymentStatus::from_str(v).ok())?,
            reason: query.all_parsed("reason", |v| Reason::from_str(v).ok())?,
            kind: query.all_parsed("kind", |v| KINDS.contains(&v).then(|| v.to_string()))?,
            labels,
            instances: query.flag("instances")?,
        })
    }
}

#[utoipa::path(
    get,
    path = "/deployments",
    operation_id = "listDeployments",
    tag = "deployments",
    params(
        ("namespace" = Option<Vec<String>>, Query, description = "Only these namespaces. Repeat it, or use `namespace[]`"),
        ("status" = Option<Vec<crate::models::deployments::DeploymentStatus>>, Query, description = "Only these statuses. Repeat it for any of several. Without it, every status but `deleted`"),
        ("reason" = Option<Vec<crate::models::deployments::Reason>>, Query, description = "Only these failure reasons. Repeat it for any of several"),
        ("kind" = Option<Vec<crate::api::action::deployment::create::DeploymentKind>>, Query, description = "Only these kinds"),
        ("label" = Option<Vec<String>>, Query, description = "`key=value`, or `key` for any value; a deployment must match every one, so repeating it narrows the list"),
        ("instances" = Option<bool>, Query, description = "`true` to resolve the address of each running instance. Instance ids are listed either way. Give it at most once"),
    ),
    responses(
        (status = 200, description = "The deployments", body = Vec<crate::api::dto::deployment::DeploymentOutput>),
        (status = 400, description = "An unknown query parameter, or an empty or invalid value", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 500, description = "The deployments could not be read", body = crate::api::validation::Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn list(
    query_parameters: QueryParameters,
    State(pool): State<Db>,
    State(runtimes): State<RuntimeMap>,
    auth: Auth,
) -> axum::response::Response {
    // Scope (`deployments:read`) is enforced centrally. The result set is
    // filtered through the token's namespace boundary below so a
    // namespace-scoped PAT never sees deployments outside its namespaces.
    let mut deployments: Vec<DeploymentOutput> = Vec::new();

    // The token's namespace boundary goes into the query, so the database
    // never reads another namespace's deployments; `filter_by_namespace`
    // below stays as a second guard. Without a `status`, deleted deployments
    // are left out: they are on their way out, and `status=deleted` lists them.
    let filter = deployments::DeploymentFilter {
        namespaces: namespace_scope(&auth.source, query_parameters.namespaces),
        hide_deleted: query_parameters.status.is_empty(),
        statuses: (!query_parameters.status.is_empty()).then_some(query_parameters.status),
        reasons: (!query_parameters.reason.is_empty()).then_some(query_parameters.reason),
        kinds: (!query_parameters.kind.is_empty()).then_some(query_parameters.kind),
    };

    let list_deployments = match deployments::find_all(&pool, &filter).await {
        Ok(list) => list,
        Err(e) => {
            error!("Failed to list deployments: {}", e);
            return problem_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
                "failed to list deployments",
            );
        }
    };

    let list_deployments =
        filter_by_namespace(&auth.source, list_deployments, |d| d.namespace.as_str());

    let label_selectors = &query_parameters.labels;

    let matches_labels = |deployment: &deployments::Deployment| {
        label_selectors.iter().all(|(k, want)| match want {
            Some(v) => deployment.labels.get(k).is_some_and(|got| got == v),
            None => deployment.labels.contains_key(k),
        })
    };

    let retained: Vec<deployments::Deployment> = list_deployments
        .into_iter()
        .filter(matches_labels)
        .collect();

    // Resolve running instances per runtime in a single bulk call each, rather
    // than one runtime roundtrip per deployment. This keeps the instance count
    // (the `x/y` replicas column) in the default listing without the previous
    // N-deployments fan-out that timed out on busy hosts.
    let mut ids_by_runtime: HashMap<String, Vec<String>> = HashMap::new();
    for deployment in &retained {
        ids_by_runtime
            .entry(deployment.runtime.clone())
            .or_default()
            .push(deployment.id.clone());
    }

    let mut instance_ids: HashMap<String, Vec<String>> = HashMap::new();
    for (runtime_name, ids) in &ids_by_runtime {
        if let Some(rt) = runtimes.get(runtime_name) {
            instance_ids.extend(rt.list_running_instances_grouped(ids).await);
        }
    }

    for deployment in retained.into_iter() {
        let id = deployment.id.clone();
        let runtime_name = deployment.runtime.clone();
        let mut output = DeploymentOutput::from_to_model(deployment);

        if let Some(ids) = instance_ids.get(&id) {
            let mut instances = Vec::with_capacity(ids.len());
            for instance_id in ids {
                // Addresses require a per-instance inspect, so only resolve them
                // when the caller explicitly asked (`?instances=true`). The
                // default listing carries instance ids (hence the count) without
                // that extra cost.
                let address = if query_parameters.instances {
                    if let Some(rt) = runtimes.get(&runtime_name) {
                        rt.instance_address(instance_id)
                            .await
                            .map(|ip| ip.to_string())
                    } else {
                        None
                    }
                } else {
                    None
                };
                instances.push(DeploymentInstance {
                    id: instance_id.clone(),
                    address,
                });
            }
            output.instances = instances;
        }

        deployments.push(output);
    }

    Json(deployments).into_response()
}

#[cfg(test)]
mod tests {
    use crate::api::dto::deployment::DeploymentOutput;
    use crate::api::server::tests::login;
    use crate::api::server::tests::new_test_app;
    use axum::http::StatusCode;
    use axum_test::TestServer;

    #[tokio::test]
    async fn list() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/deployments?status=running")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let deployments = response.json::<Vec<DeploymentOutput>>();
        assert_eq!(2, deployments.len());
    }

    #[tokio::test]
    async fn list_by_namespace() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/deployments?namespace=kemeter")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let deployments = response.json::<Vec<DeploymentOutput>>();
        assert_eq!(1, deployments.len());
    }

    #[tokio::test]
    async fn list_by_kind() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/deployments?kind=worker")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let deployments = response.json::<Vec<DeploymentOutput>>();
        assert!(!deployments.is_empty());
    }
}

/// The filtering contract of `GET /deployments`: exact results for each
/// filter, a 400 for a filter it cannot honour rather than a silently wider or
/// empty list, a 500 when the database fails, and the token's namespace
/// boundary applied whatever the query asks for.
#[cfg(test)]
mod filter_tests {
    use crate::api::testing::TestApp;
    use axum::http::StatusCode;
    use axum_test::TestResponse;
    use std::collections::BTreeSet;

    struct Seed {
        id: &'static str,
        namespace: &'static str,
        status: &'static str,
        kind: &'static str,
        reason: Option<&'static str>,
        labels: &'static str,
    }

    /// Deployments in namespaces of their own, so the shared fixtures never
    /// match a query that names these namespaces.
    const SEEDS: &[Seed] = &[
        Seed {
            id: "f-a-web",
            namespace: "flt-a",
            status: "running",
            kind: "worker",
            reason: None,
            labels: r#"{"tier":"web","env":"prod"}"#,
        },
        Seed {
            id: "f-a-api",
            namespace: "flt-a",
            status: "failed",
            kind: "worker",
            reason: Some("crash_loop"),
            labels: r#"{"tier":"api","env":"prod"}"#,
        },
        Seed {
            id: "f-a-job",
            namespace: "flt-a",
            status: "completed",
            kind: "job",
            reason: None,
            labels: r#"{"env":"staging"}"#,
        },
        Seed {
            id: "f-b-web",
            namespace: "flt-b",
            status: "running",
            kind: "worker",
            reason: None,
            labels: r#"{"tier":"web","env":"staging"}"#,
        },
        // Deleted: left out unless a `status` asks for it, so every test that
        // does not would see it if it leaked.
        Seed {
            id: "f-b-gone",
            namespace: "flt-b",
            status: "deleted",
            kind: "worker",
            reason: None,
            labels: r#"{"tier":"web","env":"staging"}"#,
        },
        Seed {
            id: "f-b-pull",
            namespace: "flt-b",
            status: "backing_off",
            kind: "worker",
            reason: Some("image_pull"),
            labels: r#"{}"#,
        },
        Seed {
            id: "f-c-job",
            namespace: "flt-c",
            status: "failed",
            kind: "job",
            reason: Some("run_failed"),
            labels: r#"{"tier":"web"}"#,
        },
    ];

    async fn seeded_admin() -> TestApp {
        let app = TestApp::admin().await;
        seed(&app).await;
        app
    }

    async fn seed(app: &TestApp) {
        for s in SEEDS {
            sqlx::query(
                "INSERT INTO deployment (id, created_at, status, reason, namespace, name, image, replicas, runtime, kind, labels, environment, volumes) \
                 VALUES (?, ?, ?, ?, ?, ?, 'nginx', 1, 'docker', ?, ?, '{}', '[]')",
            )
            .bind(s.id)
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(s.status)
            .bind(s.reason)
            .bind(s.namespace)
            .bind(s.id)
            .bind(s.kind)
            .bind(s.labels)
            .execute(&app.pool)
            .await
            .expect("seed a deployment");
        }
    }

    async fn ids(app: &TestApp, query: &str) -> BTreeSet<String> {
        let response = app.get(&format!("/deployments?{query}")).await;
        response.assert_status_ok();
        response
            .json::<Vec<serde_json::Value>>()
            .into_iter()
            .map(|d| d["id"].as_str().expect("an id").to_string())
            .collect()
    }

    fn set(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    /// A 400 problem+json whose detail names what was refused.
    fn assert_bad_request(response: &TestResponse, mentions: &str) {
        response.assert_status(StatusCode::BAD_REQUEST);
        let content_type = response.header("content-type");
        assert!(
            content_type
                .to_str()
                .unwrap()
                .starts_with("application/problem+json"),
            "got content-type {content_type:?}"
        );
        let body: serde_json::Value = response.json();
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains(mentions),
            "detail {detail:?} should mention {mentions:?}"
        );
    }

    // --- Exact results -----------------------------------------------------

    #[tokio::test]
    async fn namespace_keeps_exactly_that_namespace() {
        let app = seeded_admin().await;
        assert_eq!(
            ids(&app, "namespace=flt-b").await,
            set(&["f-b-web", "f-b-pull"])
        );
    }

    #[tokio::test]
    async fn bracketed_and_bare_keys_are_the_same_filter() {
        let app = seeded_admin().await;
        assert_eq!(
            ids(&app, "namespace[]=flt-a&namespace=flt-c").await,
            set(&["f-a-web", "f-a-api", "f-a-job", "f-c-job"])
        );
    }

    #[tokio::test]
    async fn repeated_values_of_one_filter_are_a_union() {
        let app = seeded_admin().await;
        assert_eq!(
            ids(
                &app,
                "namespace=flt-a&namespace=flt-b&status=running&status=completed"
            )
            .await,
            set(&["f-a-web", "f-a-job", "f-b-web"])
        );
    }

    #[tokio::test]
    async fn different_filters_must_all_match() {
        let app = seeded_admin().await;
        assert_eq!(
            ids(&app, "namespace=flt-a&status=failed&kind=worker").await,
            set(&["f-a-api"])
        );
    }

    #[tokio::test]
    async fn kind_keeps_only_that_kind() {
        let app = seeded_admin().await;
        let ns = "namespace=flt-a&namespace=flt-b&namespace=flt-c";
        assert_eq!(
            ids(&app, &format!("{ns}&kind=job")).await,
            set(&["f-a-job", "f-c-job"])
        );
        assert_eq!(
            ids(&app, &format!("{ns}&kind=worker")).await,
            set(&["f-a-web", "f-a-api", "f-b-web", "f-b-pull"])
        );
    }

    #[tokio::test]
    async fn reason_keeps_only_that_reason() {
        let app = seeded_admin().await;
        assert_eq!(
            ids(&app, "reason=crash_loop&reason=image_pull").await,
            set(&["f-a-api", "f-b-pull"])
        );
    }

    #[tokio::test]
    async fn label_key_value_must_match() {
        let app = seeded_admin().await;
        assert_eq!(
            ids(
                &app,
                "namespace=flt-a&namespace=flt-b&namespace=flt-c&label=tier%3Dweb"
            )
            .await,
            set(&["f-a-web", "f-b-web", "f-c-job"])
        );
    }

    #[tokio::test]
    async fn bare_label_key_means_the_label_exists() {
        let app = seeded_admin().await;
        assert_eq!(
            ids(
                &app,
                "namespace=flt-a&namespace=flt-b&namespace=flt-c&label=tier"
            )
            .await,
            set(&["f-a-web", "f-a-api", "f-b-web", "f-c-job"])
        );
    }

    #[tokio::test]
    async fn every_label_selector_must_match() {
        let app = seeded_admin().await;
        assert_eq!(
            ids(
                &app,
                "namespace=flt-a&namespace=flt-b&label[]=tier%3Dweb&label[]=env%3Dprod"
            )
            .await,
            set(&["f-a-web"])
        );
    }

    #[tokio::test]
    async fn labels_combine_with_column_filters() {
        let app = seeded_admin().await;
        assert_eq!(
            ids(
                &app,
                "namespace=flt-a&namespace=flt-b&status=running&label=env%3Dstaging"
            )
            .await,
            set(&["f-b-web"])
        );
    }

    #[tokio::test]
    async fn a_namespace_with_no_deployment_is_an_empty_list() {
        let app = seeded_admin().await;
        assert_eq!(ids(&app, "namespace=nowhere").await, set(&[]));
    }

    #[tokio::test]
    async fn instances_accepts_true_and_false() {
        let app = seeded_admin().await;
        for value in ["true", "false"] {
            app.get(&format!("/deployments?namespace=flt-a&instances={value}"))
                .await
                .assert_status_ok();
        }
    }

    #[tokio::test]
    async fn deleted_deployments_are_left_out_without_a_status() {
        let app = seeded_admin().await;
        assert_eq!(
            ids(&app, "namespace=flt-b").await,
            set(&["f-b-web", "f-b-pull"])
        );
        assert!(!ids(&app, "").await.contains("f-b-gone"));
    }

    #[tokio::test]
    async fn status_deleted_lists_deleted_deployments() {
        let app = seeded_admin().await;
        assert_eq!(ids(&app, "status=deleted").await, set(&["f-b-gone"]));
        assert_eq!(
            ids(&app, "namespace=flt-b&status=deleted&status=running").await,
            set(&["f-b-web", "f-b-gone"])
        );
    }

    // --- Refused filters ---------------------------------------------------

    #[tokio::test]
    async fn an_unknown_key_is_refused_rather_than_ignored() {
        let app = seeded_admin().await;
        // A typo would otherwise list every deployment.
        for key in ["namespaces", "stauts", "type", "labels"] {
            let response = app.get(&format!("/deployments?{key}=x")).await;
            assert_bad_request(&response, key);
        }
    }

    #[tokio::test]
    async fn an_unknown_status_is_refused() {
        let app = seeded_admin().await;
        let response = app.get("/deployments?status=runing").await;
        assert_bad_request(&response, "runing");
    }

    #[tokio::test]
    async fn an_unknown_kind_is_refused() {
        let app = seeded_admin().await;
        let response = app.get("/deployments?kind=wroker").await;
        assert_bad_request(&response, "wroker");
    }

    #[tokio::test]
    async fn an_unknown_reason_is_refused() {
        let app = seeded_admin().await;
        let response = app.get("/deployments?reason=crashloop").await;
        assert_bad_request(&response, "crashloop");
    }

    #[tokio::test]
    async fn an_empty_value_is_refused() {
        let app = seeded_admin().await;
        for key in ["namespace", "status", "kind", "reason", "label"] {
            let response = app.get(&format!("/deployments?{key}=")).await;
            assert_bad_request(&response, key);
        }
    }

    #[tokio::test]
    async fn a_label_selector_without_a_key_is_refused() {
        let app = seeded_admin().await;
        let response = app.get("/deployments?label=%3Dweb").await;
        assert_bad_request(&response, "label");
    }

    #[tokio::test]
    async fn instances_refuses_anything_but_a_boolean() {
        let app = seeded_admin().await;
        for value in ["tru", "yes", "TRUE", ""] {
            let response = app.get(&format!("/deployments?instances={value}")).await;
            assert_bad_request(&response, "instances");
        }
    }

    #[tokio::test]
    async fn instances_given_twice_is_refused() {
        let app = seeded_admin().await;
        let response = app.get("/deployments?instances=true&instances=false").await;
        assert_bad_request(&response, "instances");
    }

    #[tokio::test]
    async fn a_value_that_is_not_utf8_is_refused() {
        let app = seeded_admin().await;
        let response = app.get("/deployments?namespace=%FF").await;
        assert_bad_request(&response, "namespace");
    }

    // --- Failures ----------------------------------------------------------

    #[tokio::test]
    async fn a_database_failure_is_a_500_not_an_empty_list() {
        let app = seeded_admin().await;
        sqlx::query("ALTER TABLE deployment RENAME TO deployment_gone")
            .execute(&app.pool)
            .await
            .unwrap();
        let response = app.get("/deployments").await;
        response.assert_status(StatusCode::INTERNAL_SERVER_ERROR);
        let content_type = response.header("content-type");
        assert!(
            content_type
                .to_str()
                .unwrap()
                .starts_with("application/problem+json"),
            "got content-type {content_type:?}"
        );
    }

    // --- Namespace-restricted tokens --------------------------------------

    async fn seeded_pat(namespaces: &[&str]) -> TestApp {
        let mut app = seeded_admin().await;
        app.act_as_pat(&["deployments:read"], namespaces).await;
        app
    }

    #[tokio::test]
    async fn a_restricted_token_without_filter_lists_exactly_its_namespaces() {
        let app = seeded_pat(&["flt-a", "flt-c"]).await;
        assert_eq!(
            ids(&app, "").await,
            set(&["f-a-web", "f-a-api", "f-a-job", "f-c-job"])
        );
    }

    #[tokio::test]
    async fn a_restricted_token_asking_for_another_namespace_gets_nothing() {
        let app = seeded_pat(&["flt-a"]).await;
        assert_eq!(ids(&app, "namespace=flt-b").await, set(&[]));
    }

    #[tokio::test]
    async fn a_restricted_token_asking_for_mixed_namespaces_gets_only_its_own() {
        let app = seeded_pat(&["flt-a"]).await;
        assert_eq!(
            ids(&app, "namespace=flt-a&namespace=flt-b&status=running").await,
            set(&["f-a-web"])
        );
    }

    #[tokio::test]
    async fn a_restricted_token_keeps_its_boundary_under_every_filter() {
        let app = seeded_pat(&["flt-b"]).await;
        assert_eq!(ids(&app, "label=tier").await, set(&["f-b-web"]));
        assert_eq!(ids(&app, "kind=job").await, set(&[]));
        assert_eq!(
            ids(&app, "reason=crash_loop&reason=image_pull").await,
            set(&["f-b-pull"])
        );
    }
}
