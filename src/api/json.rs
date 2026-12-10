//! `ApiJson<T>`: the JSON body extractor of every Ring endpoint.
//!
//! It accepts exactly what axum's `Json<T>` accepts (same `Content-Type`
//! check, same `DefaultBodyLimit`), but every rejection is an RFC 7807
//! `application/problem+json` body, like the rest of the API, instead of
//! axum's `text/plain` reason:
//!
//! - no or non-JSON `Content-Type` → `415`
//! - body over the size limit → `413`
//! - malformed or truncated JSON → `400`
//! - well-formed JSON of the wrong shape (missing field, wrong type, unknown
//!   enum value, a key the endpoint does not know) → `422`, with one violation whose `property_path` names the
//!   offending field (`config.user.id`, `volumes[0].type`)

use axum::body::Bytes;
use axum::extract::{FromRequest, Request};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::de::DeserializeOwned;
use serde_json::error::Category;

use crate::api::validation::{Violation, ViolationList, problem_response};

pub(crate) struct ApiJson<T>(pub(crate) T);

impl<S, T> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        if !has_json_content_type(&req) {
            return Err(problem_response(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Unsupported Media Type",
                "expected a request with `Content-Type: application/json`",
            ));
        }

        let bytes = Bytes::from_request(req, state).await.map_err(|rejection| {
            let status = rejection.status();
            problem_response(
                status,
                status.canonical_reason().unwrap_or("Bad Request"),
                rejection.body_text(),
            )
        })?;

        parse(&bytes)
            .map(ApiJson)
            .map_err(IntoResponse::into_response)
    }
}

/// Why a body could not be turned into a `T`.
#[derive(Debug)]
pub(crate) enum BodyError {
    /// Not JSON at all: `400`.
    Syntax(String),
    /// JSON of the wrong shape: `422` on that path.
    Data { path: String, message: String },
    /// Keys `T` does not know, by path: `422` with one violation each.
    Unknown(Vec<String>),
}

/// Decode `bytes` into `T`, refusing any key `T` would silently drop, at
/// any depth. Done here rather than with `#[serde(deny_unknown_fields)]` on
/// every struct: the models are also read back from the database, where a
/// field removed since must keep loading.
///
/// Keys inside an internally tagged or untagged enum (a health check, an
/// environment value) go through serde's buffering and are not seen.
pub(crate) fn parse<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, BodyError> {
    let mut unknown = Vec::new();
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let mut record = |path: serde_ignored::Path| unknown.push(ignored_path(&path));
    let tracked = serde_ignored::Deserializer::new(&mut deserializer, &mut record);
    let value = serde_path_to_error::deserialize(tracked).map_err(|err| {
        let path = err.path().to_string();
        let inner = err.into_inner();
        if inner.classify() == Category::Data {
            BodyError::Data {
                path,
                message: without_position(&inner.to_string()).to_string(),
            }
        } else {
            BodyError::Syntax(inner.to_string())
        }
    })?;
    // Trailing characters after the value are a syntax error too, as with `Json`.
    deserializer
        .end()
        .map_err(|e| BodyError::Syntax(e.to_string()))?;
    if unknown.is_empty() {
        Ok(value)
    } else {
        Err(BodyError::Unknown(unknown))
    }
}

impl IntoResponse for BodyError {
    fn into_response(self) -> Response {
        match self {
            BodyError::Syntax(message) => {
                problem_response(StatusCode::BAD_REQUEST, "Bad Request", message)
            }
            BodyError::Data { path, message } => {
                let mut violations = ViolationList::new();
                violations.push(data_violation(&path, message));
                violations.into_response()
            }
            BodyError::Unknown(paths) => {
                let mut violations = ViolationList::new();
                for path in paths {
                    violations.push(Violation::new(path, "unknown field", "body.unknown_field"));
                }
                violations.into_response()
            }
        }
    }
}

/// `volumes[0].sourse`, the notation `serde_path_to_error` uses too.
fn ignored_path(path: &serde_ignored::Path) -> String {
    use serde_ignored::Path;
    match path {
        Path::Root => String::new(),
        Path::Seq { parent, index } => format!("{}[{index}]", ignored_path(parent)),
        Path::Map { parent, key } => join(&ignored_path(parent), key),
        Path::Some { parent }
        | Path::NewtypeStruct { parent }
        | Path::NewtypeVariant { parent } => ignored_path(parent),
    }
}

/// Turn a serde data error into a violation. serde reports a missing field
/// at the struct that lacks it, so its name is appended to the path.
fn data_violation(path: &str, message: String) -> Violation {
    let parent = if path == "." { "" } else { path };
    if let Some(field) = backquoted_after(&message, "missing field ") {
        return Violation::new(join(parent, field), message.clone(), "body.required");
    }
    let property_path = if parent.is_empty() { "body" } else { parent };
    Violation::new(property_path, message, "body.invalid")
}

fn join(parent: &str, field: &str) -> String {
    if parent.is_empty() {
        field.to_string()
    } else {
        format!("{parent}.{field}")
    }
}

/// `missing field `name`` → `name`.
fn backquoted_after<'a>(message: &'a str, prefix: &str) -> Option<&'a str> {
    message
        .strip_prefix(prefix)?
        .strip_prefix('`')?
        .split('`')
        .next()
}

/// serde_json appends ` at line L column C` to its messages: a client reads
/// the field from `property_path`, so the position only adds noise.
fn without_position(message: &str) -> &str {
    match message.rsplit_once(" at line ") {
        Some((head, tail)) if tail.split(" column ").all(|n| n.parse::<u64>().is_ok()) => head,
        _ => message,
    }
}

/// Same rule as axum's `Json`: `application/json` or any `application/*+json`.
fn has_json_content_type(req: &Request) -> bool {
    let Some(value) = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let essence = value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match essence.split_once('/') {
        Some(("application", subtype)) => subtype == "json" || subtype.ends_with("+json"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::extract::DefaultBodyLimit;
    use axum::routing::post;
    use serde::Deserialize;
    use tower::ServiceExt;

    #[allow(dead_code)]
    #[derive(Deserialize)]
    struct Input {
        name: String,
        user: User,
        #[serde(default)]
        kind: Option<Kind>,
    }

    #[allow(dead_code)]
    #[derive(Deserialize)]
    struct User {
        id: u32,
    }

    #[allow(dead_code)]
    #[derive(Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Kind {
        Worker,
        Job,
    }

    async fn handler(ApiJson(input): ApiJson<Input>) -> String {
        input.name
    }

    fn app() -> Router {
        Router::new()
            .route("/", post(handler))
            .layer(DefaultBodyLimit::max(64))
    }

    async fn send(
        content_type: Option<&str>,
        body: &str,
    ) -> (StatusCode, Option<String>, serde_json::Value) {
        let mut request = Request::builder().method("POST").uri("/");
        if let Some(content_type) = content_type {
            request = request.header(header::CONTENT_TYPE, content_type);
        }
        let response = app()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, content_type, body)
    }

    #[tokio::test]
    async fn a_valid_body_reaches_the_handler() {
        let (status, _, _) =
            send(Some("application/json"), r#"{"name":"a","user":{"id":1}}"#).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_missing_content_type_is_a_415_problem() {
        let (status, content_type, body) = send(None, r#"{"name":"a","user":{"id":1}}"#).await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(content_type.as_deref(), Some("application/problem+json"));
        assert_eq!(body["status"], 415);
    }

    #[tokio::test]
    async fn a_json_suffix_content_type_is_accepted() {
        let (status, _, _) = send(
            Some("application/merge-patch+json; charset=utf-8"),
            r#"{"name":"a","user":{"id":1}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_body_over_the_limit_is_a_413_problem() {
        let name = "x".repeat(100);
        let (status, content_type, body) = send(
            Some("application/json"),
            &format!(r#"{{"name":"{name}","user":{{"id":1}}}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(content_type.as_deref(), Some("application/problem+json"));
        assert_eq!(body["status"], 413);
    }

    #[tokio::test]
    async fn malformed_json_is_a_400_problem() {
        let (status, content_type, body) = send(Some("application/json"), r#"{"name":"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(content_type.as_deref(), Some("application/problem+json"));
        assert_eq!(body["status"], 400);
    }

    #[tokio::test]
    async fn trailing_characters_are_a_400_problem() {
        let (status, _, _) = send(
            Some("application/json"),
            r#"{"name":"a","user":{"id":1}} x"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_missing_field_is_a_422_naming_the_field() {
        let (status, content_type, body) = send(Some("application/json"), r#"{"user":{}}"#).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(content_type.as_deref(), Some("application/problem+json"));
        let violation = &body["violations"][0];
        // serde stops at the first error: `user.id` is reached before `name`.
        assert_eq!(violation["property_path"], "user.id");
        assert_eq!(violation["code"], "body.required");
    }

    #[tokio::test]
    async fn a_missing_top_level_field_names_the_field_alone() {
        let (_, _, body) = send(Some("application/json"), r#"{"user":{"id":1}}"#).await;
        assert_eq!(body["violations"][0]["property_path"], "name");
    }

    #[tokio::test]
    async fn a_wrong_type_is_a_422_on_the_nested_path() {
        let (status, _, body) = send(
            Some("application/json"),
            r#"{"name":"a","user":{"id":"one"}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let violation = &body["violations"][0];
        assert_eq!(violation["property_path"], "user.id");
        assert_eq!(violation["code"], "body.invalid");
        assert!(!violation["message"].as_str().unwrap().contains(" at line "));
    }

    #[tokio::test]
    async fn an_unknown_enum_value_is_a_422() {
        let (status, _, body) = send(
            Some("application/json"),
            r#"{"name":"a","user":{"id":1},"kind":"daemon"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["violations"][0]["property_path"], "kind");
    }

    #[tokio::test]
    async fn unknown_keys_are_a_422_listing_each_path() {
        let (status, _, body) = send(
            Some("application/json"),
            r#"{"name":"a","nmae":"b","user":{"id":1,"uid":2}}"#,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let mut paths: Vec<_> = body["violations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                assert_eq!(v["code"], "body.unknown_field");
                v["property_path"].as_str().unwrap().to_string()
            })
            .collect();
        paths.sort();
        assert_eq!(paths, ["nmae", "user.uid"]);
    }

    #[test]
    fn an_unknown_key_in_a_list_item_is_indexed() {
        #[allow(dead_code)]
        #[derive(Deserialize, Debug)]
        struct Item {
            id: u32,
        }
        let err = parse::<Vec<Item>>(br#"[{"id":1},{"id":2,"x":0}]"#).unwrap_err();
        match err {
            BodyError::Unknown(paths) => assert_eq!(paths, ["[1].x"]),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn a_free_form_map_accepts_any_key() {
        let parsed = parse::<serde_json::Map<String, serde_json::Value>>(br#"{"any":1}"#);
        assert!(parsed.is_ok());
    }

    #[test]
    fn the_position_suffix_is_stripped_only_when_it_is_one() {
        assert_eq!(without_position("bad at line 1 column 9"), "bad");
        assert_eq!(
            without_position("arrived at line one"),
            "arrived at line one"
        );
    }
}
