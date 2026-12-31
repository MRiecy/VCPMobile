//! Topic lifecycle mutation Outbox op executors.

use super::{classify_client_error, OpExecError, OutboxOpType, OutboxRow, PostSuccessAction};
use crate::vcp_modules::hub::transport::HubClient;
use crate::vcp_modules::topic_types::TopicKey;
use serde_json::{Map, Value};

pub(crate) async fn execute_topic_create(
    client: &HubClient,
    row: &OutboxRow,
    topic_id: &str,
    title: &str,
) -> Result<PostSuccessAction, OpExecError> {
    client
        .create_topic(&row.op_id, &row.owner_type, &row.owner_id, topic_id, title)
        .await
        .map(|_| {
            PostSuccessAction::MarkTopicRemoteCreated(TopicKey::new(
                &row.owner_type,
                &row.owner_id,
                topic_id,
            ))
        })
        .map_err(classify_client_error)
}

pub(crate) async fn execute_topic_patch(
    client: &HubClient,
    row: &OutboxRow,
    key: &TopicKey,
    patch: &Map<String, Value>,
) -> Result<PostSuccessAction, OpExecError> {
    let body = Value::Object(patch.clone());
    client
        .patch_topic(&row.op_id, key, &body)
        .await
        .map(|_| PostSuccessAction::None)
        .map_err(classify_client_error)
}

pub(crate) async fn execute_topic_delete(
    client: &HubClient,
    row: &OutboxRow,
    key: &TopicKey,
) -> Result<PostSuccessAction, OpExecError> {
    let spec = OutboxOpType::TopicDelete.spec();
    client
        .delete_topic(&row.op_id, key)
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

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_topic_branch(
    client: &HubClient,
    row: &OutboxRow,
    source_topic_id: &str,
    up_to_msg_id: &str,
    new_topic_id: &str,
    title: &str,
) -> Result<PostSuccessAction, OpExecError> {
    client
        .branch_topic(
            &row.op_id,
            &row.owner_type,
            &row.owner_id,
            source_topic_id,
            up_to_msg_id,
            new_topic_id,
            title,
        )
        .await
        .map(|resp| PostSuccessAction::MarkTopicBranched {
            key: TopicKey::new(&row.owner_type, &row.owner_id, new_topic_id),
            msg_count: resp.msg_count,
        })
        .map_err(classify_client_error)
}

pub(crate) async fn execute_topic_archive(
    client: &HubClient,
    row: &OutboxRow,
    key: &TopicKey,
) -> Result<PostSuccessAction, OpExecError> {
    client
        .archive_topic(&row.op_id, key)
        .await
        .map(|resp| PostSuccessAction::MarkTopicArchived {
            key: key.clone(),
            archived_at: resp.archived_at,
        })
        .map_err(classify_client_error)
}

pub(crate) async fn execute_topic_unarchive(
    client: &HubClient,
    row: &OutboxRow,
    key: &TopicKey,
) -> Result<PostSuccessAction, OpExecError> {
    client
        .unarchive_topic(&row.op_id, key)
        .await
        .map(|_| PostSuccessAction::None)
        .map_err(classify_client_error)
}
