use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize, Debug, Clone, utoipa::ToSchema)]
pub(crate) struct UserOutput {
    pub(crate) id: String,
    pub(crate) username: String,
    pub(crate) created_at: String,
    pub(crate) updated_at: Option<String>,
    pub(crate) status: String,
    pub(crate) login_at: Option<String>,
}
