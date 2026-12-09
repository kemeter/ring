use crate::api::dto::user::UserOutput;
use crate::models::users::User;
use axum::{Json, response::IntoResponse};

#[utoipa::path(
    get,
    path = "/users/me",
    operation_id = "getCurrentUser",
    tag = "users",
    responses(
        (status = 200, description = "The caller", body = crate::api::dto::user::UserOutput),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
    ),
)]
pub(crate) async fn me(user: User) -> impl IntoResponse {
    let output = UserOutput {
        id: user.id,
        username: user.username,
        created_at: user.created_at,
        updated_at: user.updated_at,
        status: user.status,
        login_at: user.login_at,
    };

    Json(output)
}

#[cfg(test)]
mod tests {
    use crate::api::server::tests::login;
    use crate::api::server::tests::new_test_app;
    use axum::http::StatusCode;
    use axum_test::TestServer;

    #[tokio::test]
    async fn me() {
        let app = new_test_app().await;
        let token = login(app.clone(), "admin", "changeme").await;
        let server = TestServer::new(app);
        let response = server
            .get("/users/me")
            .add_header("Authorization", format!("Bearer {}", token))
            .await;

        assert_eq!(response.status_code(), StatusCode::OK);

        let user = response.json::<serde_json::Value>();

        assert_eq!(user["id"], "1c5a5fe9-84e0-4a18-821e-8058232c2c23");
        assert_eq!(user["username"], "admin");
        assert_eq!(user["status"], "active");
    }
}
