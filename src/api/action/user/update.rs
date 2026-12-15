use crate::api::action::user::validation::{
    PASSWORD_MAX, PASSWORD_MIN, USERNAME_MAX, USERNAME_MIN, USERNAME_PATTERN,
};
use crate::api::auth::{Auth, AuthSource, require_scope};
use crate::api::json::ApiJson;
use crate::api::server::Db;
use crate::api::validation::{ViolationList, problem_response};
use crate::models::token::TokenKind;
use crate::models::users as users_model;
use crate::models::users::Role;
use axum::extract::State;
use axum::{Json, extract::Path, response::IntoResponse};
use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use validator::Validate;

// Same as `create`: the error is an axum `Response` and is large by nature.
#[allow(clippy::result_large_err)]
#[utoipa::path(
    put,
    path = "/users/{id}",
    operation_id = "updateUser",
    tag = "users",
    params(
        ("id" = String, Path, description = "User id"),
    ),
    request_body = crate::api::action::user::create::UserInput,
    responses(
        (status = 200, description = "Updated"),
        (status = 404, description = "Not found"),
        (status = 500, description = "The user could not be read", body = crate::api::validation::Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn update(
    State(pool): State<Db>,
    Path(id): Path<String>,
    auth: Auth,
    ApiJson(input): ApiJson<UserInput>,
) -> Result<impl IntoResponse, impl IntoResponse> {
    // Authorization has two tiers.
    //
    // Acting on your OWN account (changing your password or username) is
    // self-service: every role may do it, which is why the route only requires
    // `users:read`.
    //
    // Acting on ANOTHER account additionally requires `users:write` ON THE
    // PRESENTED TOKEN, not merely an admin owner. Checking `is_admin()` alone
    // would break PAT attenuation: `auth.user` comes from the user row, so a
    // PAT deliberately minted with just `users:read` by an admin would inherit
    // full account-management power. `require_scope` reads the token's own
    // scopes, so a restricted PAT stays restricted.
    let is_self = auth.user.id == id;
    if !is_self {
        if !auth.user.is_admin() {
            return Err((StatusCode::FORBIDDEN, "Forbidden").into_response());
        }
        require_scope(&auth.source, "users:write").map_err(|r| r.into_response())?;
    }

    // Self-service covers the owner's login credentials, and those are only
    // ever changed from a login session, never from a PAT. A PAT is a delegated,
    // attenuated credential: letting it rewrite the password would let it mint,
    // through `/login`, a session carrying the owner's full role, shedding
    // every scope and namespace restriction it was issued with. That holds
    // whatever the PAT's scopes, `users:write` included.
    //
    // The session id is kept so the password change below can revoke the
    // account's other sessions without logging the caller out.
    let credentials_changed = input.username.is_some() || input.password.is_some();
    let self_session = match &auth.source {
        AuthSource::Token {
            token_id,
            kind: TokenKind::Session,
            ..
        } if is_self => Some(token_id.clone()),
        _ => None,
    };
    if is_self && credentials_changed && self_session.is_none() {
        return Err(problem_response(
            StatusCode::FORBIDDEN,
            "Forbidden",
            "your own username and password can only be changed from a login session, not with an API token",
        ));
    }

    // `Validate` skips fields that are `None`, so an empty body falls
    // through cleanly. Whatever the user passes gets the same rules as
    // create — the regex / length attributes are declared once and shared
    // via constants in `validation.rs`.
    if let Err(errs) = input.validate() {
        let violations: ViolationList = errs.into();
        return Err(violations.into_response());
    }

    // Scope (`users:write`) is enforced centrally by the auth middleware; the
    // self/admin authorization above is an additional, finer-grained check.
    let mut user = match users_model::find(&pool, &id).await {
        Ok(Some(user)) => user,
        Ok(None) => return Err((StatusCode::NOT_FOUND, "User not found").into_response()),
        Err(e) => {
            error!("Failed to find user {}: {}", id, e);
            return Err(problem_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
                "failed to read the user",
            ));
        }
    };

    if let Some(username) = input.username {
        user.username = username;
    }

    // A session alone does not prove who is at the keyboard: changing your own
    // password also requires the current one, so a session left open or lifted
    // from a browser cannot lock its owner out. An admin resetting ANOTHER
    // account does not know that password, and needs `users:write` instead
    // (checked above).
    if is_self && input.password.is_some() {
        let Some(current) = input.current_password.as_deref() else {
            return Err(problem_response(
                StatusCode::BAD_REQUEST,
                "Bad Request",
                "current_password is required to change your own password",
            ));
        };
        let matches = argon2::verify_encoded(&user.password, current.as_bytes()).map_err(|_| {
            problem_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
                "credential verification failed",
            )
        })?;
        if !matches {
            return Err(problem_response(
                StatusCode::FORBIDDEN,
                "Forbidden",
                "current password is incorrect",
            ));
        }
    }

    let new_password_hash = match input.password {
        Some(password) => Some(users_model::hash_password(&password).map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "errors": ["Password hashing failed"] })),
            )
                .into_response()
        })?),
        None => None,
    };

    // Changing a role is an administrative act, never self-service: a viewer
    // must not be able to promote itself by PUTing its own account. This is
    // checked even on one's own record (unlike a password change), and demands
    // `users:write` on the presented token so a read-only PAT cannot grant
    // privileges to anyone, including its own owner.
    let requested_role = match input.role {
        Some(ref requested) if *requested != user.role => {
            if !auth.user.is_admin() {
                return Err((StatusCode::FORBIDDEN, "Forbidden").into_response());
            }
            require_scope(&auth.source, "users:write").map_err(|r| r.into_response())?;

            Some(Role::parse(requested).map_err(|_| {
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "errors": ["Unknown role"] })),
                )
                    .into_response()
            })?)
        }
        _ => None,
    };

    if let Err(e) = users_model::update(&pool, &user).await {
        if crate::api::action::user::create::is_unique_violation(&e) {
            return Err(problem_response(
                StatusCode::CONFLICT,
                "Conflict",
                format!("a user named '{}' already exists", user.username),
            ));
        }
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "errors": ["Failed to update user"] })),
        )
            .into_response());
    }

    // The new hash and the revocation of the account's sessions commit
    // together. On a self-service change the caller's own session survives; an
    // admin reset of another account logs that account out everywhere.
    if let Some(hash) = new_password_hash {
        match users_model::change_password(&pool, &user.id, &hash, self_session.as_deref()).await {
            Ok(revoked) => {
                info!(user_id = %user.id, revoked, "password changed: revoked the account's other sessions");
            }
            Err(err) => {
                error!(user_id = %user.id, error = %err, "failed to change password");
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "errors": ["Failed to change password"] })),
                )
                    .into_response());
            }
        }
    }

    // The role change and the credential revocation commit together, and the
    // last-admin guard is evaluated inside that same transaction. Splitting
    // them would let a demoted account keep tokens carrying its former scopes
    // (they are frozen at mint time and never re-evaluated), and would let two
    // concurrent demotions each see another admin and remove the last one.
    if let Some(role) = requested_role {
        match users_model::change_role(&pool, &user.id, role).await {
            Ok(users_model::RoleChange::Changed { revoked }) => {
                info!(
                    user_id = %user.id,
                    role = role.as_str(),
                    revoked,
                    "role changed: revoked the account's credentials"
                );
            }
            Ok(users_model::RoleChange::WouldRemoveLastAdmin) => {
                return Err((
                    StatusCode::CONFLICT,
                    Json(json!({ "errors": ["Cannot demote the last admin"] })),
                )
                    .into_response());
            }
            Ok(users_model::RoleChange::UserNotFound) => {
                return Err((StatusCode::NOT_FOUND, "User not found").into_response());
            }
            Err(err) => {
                // Fail loudly: reporting success here would leave the operator
                // believing a demotion took effect while the old privileges
                // remain usable.
                error!(user_id = %user.id, error = %err, "failed to change role");
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "errors": ["Failed to change role"] })),
                )
                    .into_response());
            }
        }
    }

    Ok(StatusCode::OK.into_response())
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
    username: Option<String>,
    #[validate(length(
        min = "PASSWORD_MIN",
        max = "PASSWORD_MAX",
        code = "user.password.length",
        message = "must be 8 to 128 characters"
    ))]
    password: Option<String>,
    /// The account's current password, required when changing your OWN
    /// password. Not length-validated: it is compared, never stored.
    current_password: Option<String>,
    /// Target role (`admin`, `operator`, `viewer`). Admin-only, and validated
    /// against the known roles in the handler rather than by a length rule.
    role: Option<String>,
}

#[cfg(test)]
mod tests {
    use crate::api::server::tests::{login, new_test_app, new_test_app_with_pool};
    use crate::models::users as users_model;
    use axum_test::{TestResponse, TestServer};
    use http::StatusCode;
    use serde_json::json;

    const JOHN_ID: &str = "6c6d481b-debf-5gb5-937f-2ffa5e9f8e58";
    const ADMIN_ID: &str = "1c5a5fe9-84e0-4a18-821e-8058232c2c23";

    /// Count an account's live credentials, sessions included.
    ///
    /// `token::find_all_for_user` deliberately hides sessions (it backs
    /// `ring token list`, which only shows PATs), so it cannot answer "is this
    /// user still logged in?" -- exactly what a revocation-on-demotion test
    /// needs to assert.
    async fn live_credentials(pool: &sqlx::SqlitePool, user_id: &str) -> i64 {
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM token WHERE user_id = ? AND revoked_at IS NULL")
                .bind(user_id)
                .fetch_one(pool)
                .await
                .unwrap();

        count
    }

    #[tokio::test]
    async fn admin_can_change_a_role_and_it_revokes_the_account_credentials() {
        // The point of the commit: scopes are frozen into each token row at
        // mint time, so a role change is only enforceable if the account's
        // existing credentials are revoked.
        let (pool, app) = new_test_app_with_pool().await;
        let admin_token = login(app.clone(), "admin", "changeme").await;
        // john.doe logs in, so there is a live session to invalidate.
        let john_token = login(app.clone(), "john.doe", "changeme").await;
        let server = TestServer::new(app);

        assert!(!john_token.is_empty());
        assert!(
            live_credentials(&pool, JOHN_ID).await > 0,
            "john.doe should hold a live session before the demotion"
        );

        let response: TestResponse = server
            .put(&format!("/users/{JOHN_ID}"))
            .add_header("Authorization", format!("Bearer {}", admin_token))
            .json(&json!({ "role": "operator" }))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);

        let user = users_model::find(&pool, JOHN_ID).await.unwrap().unwrap();
        assert_eq!(user.role, "operator", "the new role must be persisted");

        assert_eq!(
            live_credentials(&pool, JOHN_ID).await,
            0,
            "every credential of the account must be revoked on a role change"
        );
    }

    #[tokio::test]
    async fn unchanged_role_does_not_revoke_credentials() {
        // Only an actual change revokes: re-sending the current role (or
        // updating another field) must not log the user out.
        let (pool, app) = new_test_app_with_pool().await;
        let admin_token = login(app.clone(), "admin", "changeme").await;
        login(app.clone(), "john.doe", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put(&format!("/users/{JOHN_ID}"))
            .add_header("Authorization", format!("Bearer {}", admin_token))
            .json(&json!({ "role": "viewer", "username": "john.doe" }))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);

        assert!(
            live_credentials(&pool, JOHN_ID).await > 0,
            "an unchanged role must not revoke the account's session"
        );
    }

    #[tokio::test]
    async fn a_read_only_pat_owned_by_an_admin_cannot_write_to_another_account() {
        // PAT attenuation. The route sits at `users:read` so self-service can
        // reach it, which means the cross-account guard cannot rely on the
        // OWNER's role: `auth.user` is loaded from the user row, so `is_admin()`
        // is true for every token an admin holds. A PAT deliberately minted
        // read-only must stay read-only.
        let app = new_test_app().await;
        let session = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let mint: TestResponse = server
            .post("/tokens")
            .add_header("Authorization", format!("Bearer {}", session))
            .json(&json!({ "name": "ro", "scopes": ["users:read"], "namespaces": [] }))
            .await;
        assert_eq!(mint.status_code(), StatusCode::CREATED);
        let pat = mint.json::<serde_json::Value>()["token"]
            .as_str()
            .expect("minted token")
            .to_string();

        // Reading another account is within the PAT's scope.
        let read = server
            .get("/users")
            .add_header("Authorization", format!("Bearer {}", pat))
            .await;
        assert_eq!(read.status_code(), StatusCode::OK);

        // Writing to another account is not, despite the owner being an admin.
        let write: TestResponse = server
            .put(&format!("/users/{JOHN_ID}"))
            .add_header("Authorization", format!("Bearer {}", pat))
            .json(&json!({ "password": "pwned-by-a-readonly-pat" }))
            .await;
        assert_eq!(
            write.status_code(),
            StatusCode::FORBIDDEN,
            "a users:read PAT must not write to another account"
        );

        // Neither is promoting anyone.
        let promote: TestResponse = server
            .put(&format!("/users/{JOHN_ID}"))
            .add_header("Authorization", format!("Bearer {}", pat))
            .json(&json!({ "role": "admin" }))
            .await;
        assert_eq!(promote.status_code(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn non_admin_cannot_change_its_own_role() {
        // Self-service must not become a promotion path.
        let app = new_test_app().await;
        let token = login(app.clone(), "john.doe", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put(&format!("/users/{JOHN_ID}"))
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({ "role": "admin" }))
            .await;

        assert_eq!(response.status_code(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn unknown_role_is_rejected() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put(&format!("/users/{JOHN_ID}"))
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({ "role": "root" }))
            .await;

        assert_eq!(response.status_code(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn the_last_admin_cannot_be_demoted() {
        // Demoting the only admin would leave the instance unadministrable
        // with no way back in through the API.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put(&format!("/users/{ADMIN_ID}"))
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({ "role": "viewer" }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn update_not_found() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put("/users/non-existent-id")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "username": "newname"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn renaming_to_a_taken_username_is_refused() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put(&format!("/users/{JOHN_ID}"))
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({ "username": "admin" }))
            .await;

        assert_eq!(response.status_code(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn update_username() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put("/users/1c5a5fe9-84e0-4a18-821e-8058232c2c23")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "username": "newadmin"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let me_response = server
            .get("/users/me")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        let user = me_response.json::<serde_json::Value>();
        assert_eq!(user["username"], "newadmin");
    }

    #[tokio::test]
    async fn update_password() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put("/users/1c5a5fe9-84e0-4a18-821e-8058232c2c23")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "password": "newpassword",
                "current_password": "changeme"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
    }

    /// Mint a PAT for `session`'s owner and return its clear value.
    async fn mint_pat(server: &TestServer, session: &str, scopes: &[&str]) -> String {
        let mint: TestResponse = server
            .post("/tokens")
            .add_header("Authorization", format!("Bearer {}", session))
            .json(&json!({ "name": "pat", "scopes": scopes, "namespaces": [] }))
            .await;
        assert_eq!(mint.status_code(), StatusCode::CREATED);
        mint.json::<serde_json::Value>()["token"]
            .as_str()
            .expect("minted token")
            .to_string()
    }

    /// Whether `username` / `password` is accepted by `/login`.
    async fn can_log_in(server: &TestServer, username: &str, password: &str) -> bool {
        server
            .post("/login")
            .json(&json!({ "username": username, "password": password }))
            .await
            .status_code()
            == StatusCode::OK
    }

    #[tokio::test]
    async fn a_pat_cannot_change_its_owners_own_password() {
        // A PAT must never be exchangeable, via a new password and `/login`,
        // for a session carrying the owner's full role. Whatever its scopes:
        // `users:write` does not make it a self-service credential either.
        let app = new_test_app().await;
        let session = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        for scopes in [&["users:read"][..], &["users:write"][..], &["admin"][..]] {
            let pat = mint_pat(&server, &session, scopes).await;

            let response: TestResponse = server
                .put(&format!("/users/{ADMIN_ID}"))
                .add_header("Authorization", format!("Bearer {}", pat))
                .json(&json!({ "password": "taken-over", "current_password": "changeme" }))
                .await;
            assert_eq!(
                response.status_code(),
                StatusCode::FORBIDDEN,
                "a PAT scoped {scopes:?} must not change its owner's password"
            );

            let rename: TestResponse = server
                .put(&format!("/users/{ADMIN_ID}"))
                .add_header("Authorization", format!("Bearer {}", pat))
                .json(&json!({ "username": "renamed" }))
                .await;
            assert_eq!(
                rename.status_code(),
                StatusCode::FORBIDDEN,
                "a PAT scoped {scopes:?} must not rename its owner"
            );
        }

        assert!(
            can_log_in(&server, "admin", "changeme").await,
            "credentials must be unchanged"
        );
        assert!(!can_log_in(&server, "admin", "taken-over").await);
    }

    #[tokio::test]
    async fn changing_your_own_password_requires_the_current_one() {
        let app = new_test_app().await;
        let token = login(app.clone(), "john.doe", "changeme").await;
        let server = TestServer::new(app);

        let missing: TestResponse = server
            .put(&format!("/users/{JOHN_ID}"))
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({ "password": "new-password" }))
            .await;
        assert_eq!(missing.status_code(), StatusCode::BAD_REQUEST);

        let wrong: TestResponse = server
            .put(&format!("/users/{JOHN_ID}"))
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({ "password": "new-password", "current_password": "not-it" }))
            .await;
        assert_eq!(wrong.status_code(), StatusCode::FORBIDDEN);

        assert!(
            can_log_in(&server, "john.doe", "changeme").await,
            "password must be unchanged"
        );
    }

    #[tokio::test]
    async fn changing_your_own_password_revokes_your_other_sessions_only() {
        let (pool, app) = new_test_app_with_pool().await;
        let current = login(app.clone(), "john.doe", "changeme").await;
        let other = login(app.clone(), "john.doe", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put(&format!("/users/{JOHN_ID}"))
            .add_header("Authorization", format!("Bearer {}", current))
            .json(&json!({ "password": "new-password", "current_password": "changeme" }))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);

        let me = |token: String| {
            server
                .get("/users/me")
                .add_header("Authorization", format!("Bearer {}", token))
        };
        assert_eq!(
            me(current).await.status_code(),
            StatusCode::OK,
            "caller stays logged in"
        );
        assert_eq!(
            me(other).await.status_code(),
            StatusCode::UNAUTHORIZED,
            "other session revoked"
        );
        assert_eq!(live_credentials(&pool, JOHN_ID).await, 1);

        assert!(can_log_in(&server, "john.doe", "new-password").await);
        assert!(!can_log_in(&server, "john.doe", "changeme").await);
    }

    #[tokio::test]
    async fn an_admin_reset_needs_no_current_password_and_logs_the_account_out() {
        let (pool, app) = new_test_app_with_pool().await;
        let admin = login(app.clone(), "admin", "changeme").await;
        login(app.clone(), "john.doe", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put(&format!("/users/{JOHN_ID}"))
            .add_header("Authorization", format!("Bearer {}", admin))
            .json(&json!({ "password": "reset-by-admin" }))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);

        assert_eq!(live_credentials(&pool, JOHN_ID).await, 0);
        assert!(can_log_in(&server, "john.doe", "reset-by-admin").await);
    }

    #[tokio::test]
    async fn update_with_short_username_returns_violations() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put("/users/1c5a5fe9-84e0-4a18-821e-8058232c2c23")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "username": "a"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = response.json::<serde_json::Value>();
        let v = &body["violations"];
        assert_eq!(v.as_array().unwrap().len(), 1);
        assert_eq!(v[0]["property_path"], "username");
        assert_eq!(v[0]["code"], "user.username.length");
    }

    #[tokio::test]
    async fn update_with_invalid_username_chars_returns_violations() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put("/users/1c5a5fe9-84e0-4a18-821e-8058232c2c23")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
                "username": "john doe"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = response.json::<serde_json::Value>();
        let v = &body["violations"];
        assert_eq!(v[0]["code"], "user.username.format");
    }

    #[tokio::test]
    async fn update_with_short_password_returns_violations() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put("/users/1c5a5fe9-84e0-4a18-821e-8058232c2c23")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({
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
    async fn update_accumulates_all_violations() {
        // Both fields invalid → response must list everything in one shot.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put("/users/1c5a5fe9-84e0-4a18-821e-8058232c2c23")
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
        assert!(codes.contains(&"user.username.length".to_string()));
        assert!(codes.contains(&"user.username.format".to_string()));
        assert!(codes.contains(&"user.password.length".to_string()));
    }

    #[tokio::test]
    async fn update_empty_body_is_a_noop_with_ok() {
        // PUT with neither username nor password: no validation triggers,
        // no field changes, and the existing user comes back unchanged.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put("/users/1c5a5fe9-84e0-4a18-821e-8058232c2c23")
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({}))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
    }

    #[tokio::test]
    async fn non_admin_cannot_update_another_user() {
        // IDOR regression: john.doe (role=user) must NOT be able to change
        // the admin account's credentials. Expect 403, before validation.
        let app = new_test_app().await;
        let token = login(app.clone(), "john.doe", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put("/users/5b5c370a-cdbf-4fa4-826e-1eea4d8f7d47") // admin's id
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({ "password": "pwned-by-john" }))
            .await;

        assert_eq!(response.status_code(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn non_admin_can_update_own_account() {
        // Self-service: a viewer must be able to change its own password and
        // username. The route sits at `users:read` so this call reaches the
        // handler, which then only demands `users:write` for cross-account
        // writes and role changes.
        let app = new_test_app().await;
        let token = login(app.clone(), "john.doe", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put("/users/6c6d481b-debf-5gb5-937f-2ffa5e9f8e58") // john.doe's id
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({ "username": "john.doe2" }))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
    }

    #[tokio::test]
    async fn admin_can_update_another_user() {
        // Admin retains the ability to manage other accounts.
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put("/users/6c6d481b-debf-5gb5-937f-2ffa5e9f8e58") // john.doe's id
            .add_header("Authorization", format!("Bearer {}", token))
            .json(&json!({ "username": "john.renamed" }))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);
    }

    #[tokio::test]
    async fn update_unauthenticated_does_not_validate() {
        // No bearer token: the auth middleware must short-circuit with
        // 401 before validation runs — we don't want validation behavior
        // to leak field names to unauthenticated callers.
        let app = new_test_app().await;
        let server = TestServer::new(app);

        let response: TestResponse = server
            .put("/users/1c5a5fe9-84e0-4a18-821e-8058232c2c23")
            .json(&json!({
                "username": "@"
            }))
            .await;

        assert_eq!(response.status_code(), StatusCode::UNAUTHORIZED);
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

    /// A user row the database cannot read back is a failure, not a missing
    /// user.
    #[tokio::test]
    async fn a_database_failure_is_a_500_not_a_404() {
        let app = crate::api::testing::TestApp::admin().await;
        sqlx::query("UPDATE user SET created_at = x'00' WHERE id = ?")
            .bind(JOHN_ID)
            .execute(&app.pool)
            .await
            .unwrap();

        assert_problem_500(
            &app.put(&format!("/users/{JOHN_ID}"))
                .json(&json!({ "role": "operator" }))
                .await,
        );
    }
}
