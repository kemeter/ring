use crate::api::action::token::find_owned;
use crate::api::auth::Auth;
use crate::api::server::Db;
use crate::api::validation::problem_response;
use crate::models::audit_log;
use crate::models::token;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

// Route requires the `admin` scope (enforced centrally). Ownership is enforced
// per-token by `find_owned`: a user only ever revokes their own tokens.
#[utoipa::path(
    delete,
    path = "/tokens/{id}",
    operation_id = "revokeToken",
    tag = "tokens",
    params(
        ("id" = String, Path, description = "Token id"),
    ),
    responses(
        (status = 204, description = "Revoked"),
        (status = 401, description = "Missing, invalid or revoked token", body = crate::api::validation::Problem, content_type = "application/problem+json"),
        (status = 403, description = "The token lacks the scope, or the namespace, this needs"),
        (status = 404, description = "Not found"),
    ),
)]
pub(crate) async fn revoke(Path(id): Path<String>, State(pool): State<Db>, auth: Auth) -> Response {
    let existing = match find_owned(&pool, &id, &auth.user.id).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    match token::revoke(&pool, &existing.id).await {
        Ok(_) => {
            let _ = audit_log::record(
                &pool,
                Some(&auth.user.id),
                "revoke",
                "token",
                &existing.name,
                None,
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            error!("Failed to revoke token: {}", e);
            problem_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
                "failed to revoke token",
            )
        }
    }
}
