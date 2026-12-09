use crate::api::action::token::{TokenView, find_owned};
use crate::api::auth::Auth;
use crate::api::server::Db;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

// Route requires the `admin` scope (enforced centrally). Ownership is enforced
// per-token by `find_owned`: a user only ever inspects their own tokens.
#[utoipa::path(
    get,
    path = "/tokens/{id}",
    operation_id = "getToken",
    tag = "tokens",
    params(
        ("id" = String, Path, description = "Token id"),
    ),
    responses(
        (status = 200, description = "The token, without its secret", body = crate::api::action::token::TokenView),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
        (status = 404, description = "Not found"),
    ),
)]
pub(crate) async fn get(Path(id): Path<String>, State(pool): State<Db>, auth: Auth) -> Response {
    match find_owned(&pool, &id, &auth.user.id).await {
        Ok(t) => (StatusCode::OK, Json(TokenView::from(t))).into_response(),
        Err(resp) => resp,
    }
}
