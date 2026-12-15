use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{
        IntoResponse,
        sse::{KeepAlive, Sse},
    },
};
use chrono::Utc;
use regex::Regex;
use serde::Deserialize;
use std::sync::LazyLock;

use crate::api::auth::{Auth, AuthSource, require_namespace};
use crate::api::server::{Db, RuntimeMap};
use crate::api::validation::problem_response;
use crate::models::deployments;

/// Scope string used to bind a stream ticket to a specific deployment's log
/// endpoint. Keep this in sync with the client that mints the ticket.
pub(crate) fn logs_scope(deployment_id: &str) -> String {
    format!("deployment:logs:{}", deployment_id)
}

#[derive(Debug, Deserialize)]
pub struct LogsQuery {
    #[serde(default = "default_tail")]
    tail: Option<u64>,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    container: Option<String>,
    #[serde(default)]
    follow: bool,
    // NOTE: the dashboard still appends `?ticket=<t>` here (EventSource can't
    // set headers). It's consumed upstream by `api::auth::auth_middleware`;
    // `serde_urlencoded` ignores the unknown key, so it's intentionally absent
    // from this struct.
}

fn default_tail() -> Option<u64> {
    Some(100)
}

static SINCE_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d+)(s|m|h)$").unwrap());

fn parse_since(since: &str) -> Option<i32> {
    let re = &*SINCE_REGEX;
    if let Some(caps) = re.captures(since) {
        let value: i64 = caps[1].parse().ok()?;
        let seconds = match &caps[2] {
            "s" => value,
            "m" => value * 60,
            "h" => value * 3600,
            _ => return None,
        };
        let timestamp = Utc::now().timestamp() - seconds;
        return Some(timestamp as i32);
    }

    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(since) {
        return Some(dt.timestamp() as i32);
    }

    None
}

#[utoipa::path(
    get,
    path = "/deployments/{id}/logs",
    operation_id = "getDeploymentLogs",
    tag = "deployments",
    security(("bearer" = []), ("ticket" = [])),
    params(
        ("id" = String, Path, description = "Deployment id"),
        ("tail" = Option<u64>, Query, description = "Last lines per instance"),
        ("since" = Option<String>, Query, description = "A duration such as `10m`"),
        ("container" = Option<String>, Query, description = "One instance only"),
        ("follow" = Option<bool>, Query, description = "Stream new lines as server-sent events"),
    ),
    responses(
        (status = 200, description = "The log lines; with `follow=true`, a stream of server-sent events whose `data` is one `Log` each", content(
            (Vec<crate::hypervisor::lifecycle_trait::Log> = "application/json"),
            (String = "text/event-stream"),
        )),
        (status = 404, description = "Not found"),
        (status = 500, description = "The deployment could not be read", body = crate::api::validation::Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn logs(
    Path(id): Path<String>,
    Query(params): Query<LogsQuery>,
    auth: Auth,
    State(pool): State<Db>,
    State(runtimes): State<RuntimeMap>,
) -> impl IntoResponse {
    // Auth is enforced upstream by `api::auth::auth_middleware`: the scope
    // (`deployments:read`) is checked centrally, and a stream ticket is bound to
    // this exact `deployment:logs:<id>` before reaching here. A PAT, however,
    // also carries a namespace boundary that the middleware can't check (the
    // deployment's namespace isn't known until it's loaded), so we enforce it
    // here for `Token` identities. A `Ticket` is already pinned to this single
    // deployment id, and a `Bearer` is full-access, so neither needs the check.
    match deployments::find(&pool, &id).await {
        Ok(Some(deployment)) => {
            if matches!(auth.source, AuthSource::Token { .. })
                && let Err(resp) = require_namespace(&auth.source, &deployment.namespace)
            {
                return resp.into_response();
            }
            let runtime = match runtimes.get(&deployment.runtime) {
                Some(rt) => rt,
                None => return StatusCode::NOT_FOUND.into_response(),
            };

            let tail = params.tail.map(|t| t.to_string());
            let since = params.since.as_deref().and_then(parse_since);

            if params.follow {
                let stream = runtime
                    .stream_logs(
                        &deployment.id,
                        tail.as_deref(),
                        since,
                        params.container.as_deref(),
                    )
                    .await;

                // Prevent the ticket from leaking via Referer if the page
                // ever links externally. Defense in depth on top of the
                // short TTL.
                let mut response = Sse::new(stream)
                    .keep_alive(KeepAlive::default())
                    .into_response();
                response.headers_mut().insert(
                    header::REFERRER_POLICY,
                    HeaderValue::from_static("no-referrer"),
                );
                response
            } else {
                let logs = runtime
                    .get_logs(
                        &deployment.id,
                        tail.as_deref(),
                        since,
                        params.container.as_deref(),
                    )
                    .await;
                Json(logs).into_response()
            }
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            error!("Failed to find deployment {}: {}", id, e);
            problem_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
                "failed to read the deployment",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_since_relative_seconds() {
        let result = parse_since("30s");
        assert!(result.is_some());
        let now = Utc::now().timestamp() as i32;
        assert!((result.unwrap() - (now - 30)).abs() <= 1);
    }

    #[test]
    fn test_parse_since_relative_minutes() {
        let result = parse_since("10m");
        assert!(result.is_some());
        let now = Utc::now().timestamp() as i32;
        assert!((result.unwrap() - (now - 600)).abs() <= 1);
    }

    #[test]
    fn test_parse_since_relative_hours() {
        let result = parse_since("2h");
        assert!(result.is_some());
        let now = Utc::now().timestamp() as i32;
        assert!((result.unwrap() - (now - 7200)).abs() <= 1);
    }

    #[test]
    fn test_parse_since_invalid() {
        assert!(parse_since("invalid").is_none());
        assert!(parse_since("5d").is_none());
        assert!(parse_since("").is_none());
    }

    #[test]
    fn test_parse_since_rfc3339() {
        let result = parse_since("2024-01-15T10:30:00Z");
        assert!(result.is_some());
        let expected = chrono::DateTime::parse_from_rfc3339("2024-01-15T10:30:00Z")
            .unwrap()
            .timestamp() as i32;
        assert_eq!(result.unwrap(), expected);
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
    async fn a_database_failure_is_a_500_not_empty_logs() {
        let app = crate::api::testing::TestApp::admin().await;
        sqlx::query("ALTER TABLE deployment RENAME TO deployment_gone")
            .execute(&app.pool)
            .await
            .unwrap();

        assert_problem_500(&app.get("/deployments/any/logs").await);
    }

    #[tokio::test]
    async fn an_unknown_deployment_is_a_404_not_empty_logs() {
        let app = crate::api::testing::TestApp::admin().await;

        app.get("/deployments/unknown/logs")
            .await
            .assert_status(axum::http::StatusCode::NOT_FOUND);
    }
}
