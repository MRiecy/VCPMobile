//! Message & attachment mutation Outbox op executors.

use super::{classify_client_error, OpExecError, OutboxOpType, OutboxRow, PostSuccessAction};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::transport::{
    HubAttachmentCoordinator, HubAttachmentUploadError, HubClient,
};
use crate::vcp_modules::topic_types::TopicKey;
use tauri::AppHandle;

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_attachment_upload(
    app: &AppHandle,
    db: &DbState,
    attachments: &HubAttachmentCoordinator,
    client: &HubClient,
    hub_epoch: &str,
    hash: &str,
    name: &str,
    mime_type: Option<&str>,
) -> Result<PostSuccessAction, OpExecError> {
    match attachments
        .upload_cas_attachment(
            app,
            db,
            Some(client.clone()),
            Some(hub_epoch),
            hash,
            name,
            mime_type,
            false,
        )
        .await
    {
        Ok(_) => Ok(PostSuccessAction::None),
        Err(HubAttachmentUploadError::Client(err)) => Err(classify_client_error(err)),
        Err(err) => {
            if err.is_permanent_rejection() {
                Err(OpExecError::Reject(err.to_string()))
            } else {
                Err(OpExecError::Retryable(err.to_string()))
            }
        }
    }
}

pub(crate) async fn execute_message_patch(
    client: &HubClient,
    row: &OutboxRow,
    key: &TopicKey,
    msg_id: &str,
    content: &str,
    updated_at: i64,
) -> Result<PostSuccessAction, OpExecError> {
    client
        .patch_message(&row.op_id, key, msg_id, content, Some(updated_at))
        .await
        .map(|_| PostSuccessAction::None)
        .map_err(classify_client_error)
}

pub(crate) async fn execute_message_delete(
    client: &HubClient,
    row: &OutboxRow,
    key: &TopicKey,
    msg_ids: &[String],
) -> Result<PostSuccessAction, OpExecError> {
    if msg_ids.is_empty() {
        return Ok(PostSuccessAction::None);
    }
    let spec = OutboxOpType::MessageDelete.spec();
    client
        .delete_messages(&row.op_id, key, msg_ids)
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

pub(crate) async fn execute_truncate_after(
    client: &HubClient,
    row: &OutboxRow,
    key: &TopicKey,
    anchor_msg_id: &str,
) -> Result<PostSuccessAction, OpExecError> {
    client
        .truncate_after(&row.op_id, key, anchor_msg_id)
        .await
        .map(|_| PostSuccessAction::None)
        .map_err(classify_client_error)
}

pub(crate) async fn execute_attachment_set_hidden(
    client: &HubClient,
    row: &OutboxRow,
    key: &TopicKey,
    msg_id: &str,
    hash: &str,
    attachment_order: i32,
    hidden: bool,
) -> Result<PostSuccessAction, OpExecError> {
    client
        .set_attachment_hidden(
            &row.op_id,
            key,
            msg_id,
            hash,
            hidden,
            Some(attachment_order),
        )
        .await
        .map(|_| PostSuccessAction::None)
        .map_err(classify_client_error)
}

pub(crate) async fn execute_attachment_delete(
    client: &HubClient,
    row: &OutboxRow,
    key: &TopicKey,
    msg_id: &str,
    hash: &str,
    attachment_order: i32,
) -> Result<PostSuccessAction, OpExecError> {
    let spec = OutboxOpType::AttachmentDelete.spec();
    client
        .delete_attachment(&row.op_id, key, msg_id, hash, Some(attachment_order))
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
