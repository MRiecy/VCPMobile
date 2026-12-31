//! Owner (Agent / Group) and Avatar mutation Outbox op executors.

use super::{classify_client_error, OpExecError, OutboxOpType, OutboxRow, PostSuccessAction};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::transport::HubClient;
use serde_json::{Map, Value};

pub(crate) async fn execute_owner_create(
    client: &HubClient,
    row: &OutboxRow,
    owner_id: &str,
    name: &str,
    config: &Value,
) -> Result<PostSuccessAction, OpExecError> {
    client
        .create_owner(&row.op_id, &row.owner_type, owner_id, name, Some(config))
        .await
        .map(|_| PostSuccessAction::None)
        .map_err(classify_client_error)
}

pub(crate) async fn execute_owner_patch(
    client: &HubClient,
    row: &OutboxRow,
    patch: &Map<String, Value>,
) -> Result<PostSuccessAction, OpExecError> {
    let body = Value::Object(patch.clone());
    client
        .patch_owner(&row.op_id, &row.owner_type, &row.owner_id, &body)
        .await
        .map(|_| PostSuccessAction::None)
        .map_err(classify_client_error)
}

pub(crate) async fn execute_owner_delete(
    client: &HubClient,
    row: &OutboxRow,
) -> Result<PostSuccessAction, OpExecError> {
    let spec = OutboxOpType::OwnerDelete.spec();
    client
        .delete_owner(&row.op_id, &row.owner_type, &row.owner_id)
        .await
        .map(|_| PostSuccessAction::None)
        .or_else(|e| {
            if spec.idempotent_404_ok && e.is_not_found() {
                Ok(PostSuccessAction::None)
            } else {
                Err(classify_client_error(e))
            }
        })
}

pub(crate) async fn execute_avatar_upload(
    db: &DbState,
    client: &HubClient,
    row: &OutboxRow,
) -> Result<PostSuccessAction, OpExecError> {
    // Read raw avatar bytes from `avatars` table on demand (keeps `offline_outbox` tiny).
    let avatar_row: Option<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT mime_type, image_data FROM avatars
         WHERE owner_type = ? AND owner_id = ? AND deleted_at IS NULL",
    )
    .bind(&row.owner_type)
    .bind(&row.owner_id)
    .fetch_optional(&db.pool)
    .await
    .map_err(|e| OpExecError::Retryable(e.to_string()))?;

    let Some((mime_type, bytes)) = avatar_row else {
        // Avatar removed locally before upload -> nothing to push.
        return Ok(PostSuccessAction::None);
    };

    client
        .upload_avatar(
            &row.op_id,
            &row.owner_type,
            &row.owner_id,
            &mime_type,
            bytes,
        )
        .await
        .map(|_| PostSuccessAction::None)
        .map_err(classify_client_error)
}
