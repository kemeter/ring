use crate::api::action::user::validation::{
    PASSWORD_MAX, PASSWORD_MIN, USERNAME_MAX, USERNAME_MIN, USERNAME_PATTERN,
};
use crate::api::dto::user::UserOutput;
use crate::api::json::ApiJson;
use crate::api::server::Db;
use crate::api::validation::ViolationList;
use crate::models::users as users_model;
use axum::response::{IntoResponse, Response};
use axum::{Json, extract::State, http::StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use validator::Validate;

// Scope (`users:write`) is enforced centrally by the auth middleware.
// The error type is an axum `Response`, which is large by construction;
// boxing it here would only move the allocation, as `require_scope` and the
// token handlers already concluded.
#[allow(clippy::result_large_err)]
#[utoipa::path(
    post,
    path = "/users",
    operation_id = "createUser",
    tag = "users",
    request_body = crate::api::action::user::create::UserInput,
    responses(
        (status = 201, description = "The user", body = crate::api::dto::user::UserOutput),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
        (status = 409, description = "The username is taken"),
        (status = 400, description = "The body is not JSON", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 413, description = "The body is over 2 MiB", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 415, description = "The `Content-Type` is not JSON", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 422, description = "A field is missing, invalid or unknown", body = crate::api::validation::Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn create(
    State(pool): State<Db>,
    ApiJson(input): ApiJson<UserInput>,
) -> Result<(StatusCode, Json<UserOutput>), Response> {
    if let Err(errs) = input.validate() {
        let violations: ViolationList = errs.into();
        return Err(violations.into_response());
    }

    let password_hash = users_model::hash_password(&input.password).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "errors": ["Password hashing failed"] })),
        )
            .into_response()
    })?;

    users_model::create(&pool, &input.username, &password_hash)
        .await
        .map_err(|e| {
            if is_unique_violation(&e) {
                return crate::api::validation::problem_response(
                    StatusCode::CONFLICT,
                    "Conflict",
                    format!("a user named '{}' already exists", input.username),
                );
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "errors": ["User creation failed"] })),
            )
                .into_response()
        })?;

    let user = users_model::find_by_username(&pool, &input.username)
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "errors": ["Failed to retrieve created user"] })),
            )
                .into_response()
        })?
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "errors": ["Created user not found"] })),
            )
                .into_response()
        })?;

    let output = UserOutput {
        id: user.id,
        username: user.username,
        created_at: user.created_at,
        updated_at: user.updated_at,
        status: user.status,
        login_at: user.login_at,
    };

    Ok((StatusCode::CREATED, Json(output)))
}

#[derive(Deserialize, Serialize, Debug, Clone, Validate, utoipa::ToSchema)]
pub(crate) struct UserInput {
    #[validate(
        length(
            min = "USERNAME_MIN",
            max = "USERNAME_MAX",
            code = "user.username.length",
            message = "must be 2 to 50 characters"
        ),
        regex(
            path = *USERNAME_PATTERN,
            code = "user.username.format",
            message = "must start with a letter or digit and contain only letters, digits, '.', '-', '_'"
        )
    )]
    username: String,
    #[validate(length(
        min = "PASSWORD_MIN",
        max = "PASSWORD_MAX",
        code = "user.password.length",
        message = "must be 8 to 128 characters"
    ))]
    password: String,
}

/// Whether `error` is the database refusing a duplicate (a taken username).
pub(crate) fn is_unique_violation(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .is_some_and(|e| e.is_unique_violation())
}

#[cfg(test)]
mod tests {
    use crate::api::server::tests::{login, new_test_app};
    use axum_test::{TestResponse, TestServer};
    use http::StatusCode;
    use serde_json::json;

    #[tokio::test]
    async fn create() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/users")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "username": "ring",
                "password": "ringring"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CREATED);
    }

    /// A taken username is refused, instead of a second account that can
    /// never log in, answered with the first account's id.
    #[tokio::test]
    async fn a_taken_username_is_refused() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let body = json!({ "username": "dup.user", "password": "ringring" });

        let first = server
            .post("/users")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&body)
            .await;
        assert_eq!(first.status_code(), StatusCode::CREATED);

        for username in ["dup.user", "admin"] {
            let response = server
                .post("/users")
                .add_header("Authorization", format!("Bearer {}", token))
                .json(&json!({ "username": username, "password": "ringring" }))
                .await;
            assert_eq!(response.status_code(), StatusCode::CONFLICT, "{username}");
        }
    }

    #[tokio::test]
    async fn create_with_short_username() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/users")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "username": "a",
                "password": "validpassword"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = response.json::<serde_json::Value>();
        assert_eq!(body["status"], 422);
        assert_eq!(body["title"], "Validation failed");
        let v = &body["violations"];
        assert_eq!(v.as_array().unwrap().len(), 1);
        assert_eq!(v[0]["property_path"], "username");
        assert_eq!(v[0]["code"], "user.username.length");
    }

    #[tokio::test]
    async fn create_with_short_password() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/users")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "username": "validuser",
                "password": "short"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = response.json::<serde_json::Value>();
        let v = &body["violations"];
        assert_eq!(v.as_array().unwrap().len(), 1);
        assert_eq!(v[0]["property_path"], "password");
        assert_eq!(v[0]["code"], "user.password.length");
    }

    #[tokio::test]
    async fn create_accumulates_all_violations() {
        // Both username and password invalid → the response must list both
        // violations in one shot, not stop at the first.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/users")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "username": "@",
                "password": "x"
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
        // username "@" trips both length and format; password "x" trips length.
        // That's three violations in total for a single request.
        assert!(codes.contains(&"user.username.length".to_string()));
        assert!(codes.contains(&"user.username.format".to_string()));
        assert!(codes.contains(&"user.password.length".to_string()));
    }

    #[tokio::test]
    async fn create_with_invalid_username_chars() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/users")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "username": "john doe",
                "password": "validpassword"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = response.json::<serde_json::Value>();
        let v = &body["violations"];
        assert_eq!(v[0]["code"], "user.username.format");
    }

    #[tokio::test]
    async fn create_with_long_username() {
        // 51 chars → exceeds max of 50. Trips length only, not format.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/users")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "username": "a".repeat(51),
                "password": "validpassword"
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
        assert!(codes.contains(&"user.username.length".to_string()));
        assert!(!codes.contains(&"user.username.format".to_string()));
    }

    #[tokio::test]
    async fn create_unauthenticated_does_not_validate() {
        // Auth middleware must short-circuit before validation runs —
        // protects against unauthenticated callers fingerprinting our
        // field rules.
        let app = new_test_app().await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/users")
            .json(&json!({
                "username": "@",
                "password": "x"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn create_response_uses_problem_json_content_type() {
        // The 422 must carry `application/problem+json` so clients that
        // branch on Content-Type can parse the body as an RFC 7807
        // payload without sniffing.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .post("/users")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({ "username": "a", "password": "short" }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let content_type = response
            .header("content-type")
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            content_type.starts_with("application/problem+json"),
            "got content-type: {}",
            content_type
        );
    }
}
