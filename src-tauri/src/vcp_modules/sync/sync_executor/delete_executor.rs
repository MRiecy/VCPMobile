use crate::vcp_modules::chat::{chat_focus::DeleteScope, chat_navigation::observe_target_deletion};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::sync_types::{MessageDeleteDecision, SYNC_TOMBSTONE_HASH};
use crate::vcp_modules::topic_types::{MessageKey, TopicKey};
use tauri::{AppHandle, Manager, Runtime};

pub struct DeleteExecutor;

async fn soft_delete_topic_data(
    db_state: &DbState,
    key: &TopicKey,
    now: i64,
) -> Result<Vec<MessageKey>, String> {
    Ok(
        crate::vcp_modules::topic_service::delete_topic_data(db_state, key, now)
            .await?
            .map(|result| result.active_messages)
            .unwrap_or_default(),
    )
}

impl DeleteExecutor {
    pub async fn soft_delete_agent<R: Runtime>(
        app: &AppHandle<R>,
        agent_id: &str,
        deleted_at: i64,
    ) -> Result<(), String> {
        if deleted_at < 0 {
            return Err("Agent delete requires a non-negative deletedAt".to_string());
        }
        let state = app.state::<crate::vcp_modules::agent_service::AgentConfigState>();
        crate::vcp_modules::agent_service::delete_agent_internal(
            app,
            &state,
            agent_id,
            Some(deleted_at),
        )
        .await
        .map(|_| ())
    }

    pub async fn soft_delete_group<R: Runtime>(
        app: &AppHandle<R>,
        group_id: &str,
        deleted_at: i64,
    ) -> Result<(), String> {
        if deleted_at < 0 {
            return Err("Group delete requires a non-negative deletedAt".to_string());
        }
        let state = app.state::<crate::vcp_modules::group_service::GroupManagerState>();
        crate::vcp_modules::group_service::delete_group_internal(
            app,
            &state,
            group_id,
            Some(deleted_at),
        )
        .await
        .map(|_| ())
    }

    pub async fn soft_delete_topic<R: Runtime>(
        app: &AppHandle<R>,
        key: &TopicKey,
        deleted_at: i64,
    ) -> Result<(), String> {
        if deleted_at < 0 {
            return Err("Topic delete requires a non-negative deletedAt".to_string());
        }
        let db = app.state::<DbState>();

        let active_ids = soft_delete_topic_data(&db, key, deleted_at).await?;
        observe_target_deletion(app, &DeleteScope::Topic(key.clone())).await;

        if let Some(turns) = app.try_state::<crate::vcp_modules::vcp_client::ActiveGroupTurns>() {
            turns.cancel(key);
        }

        // Cancellation is intentionally post-commit: late finalizers already require the
        // active row, so the durable tombstone remains the authority if cancellation races.
        for key in active_ids {
            crate::vcp_modules::vcp_client::discard_deleted_generation(app, &key).await;
        }

        Ok(())
    }

    pub async fn soft_delete_messages<R: Runtime>(
        app: &AppHandle<R>,
        key: &TopicKey,
        tombstones: &[MessageDeleteDecision],
    ) -> Result<(), String> {
        if key.topic_id.is_empty()
            || key.owner_id.is_empty()
            || !matches!(key.owner_type.as_str(), "agent" | "group")
            || tombstones.is_empty()
            || tombstones
                .iter()
                .any(|tombstone| tombstone.msg_id.is_empty() || tombstone.deleted_at < 0)
        {
            return Err(
                "Message delete requires topic identity, ids, and non-negative deletedAt"
                    .to_string(),
            );
        }
        let db = app.state::<DbState>();
        let writes = tombstones
            .iter()
            .map(|tombstone| (tombstone.msg_id.clone(), tombstone.deleted_at))
            .collect::<Vec<_>>();
        let active_ids =
            crate::vcp_modules::message_service::apply_sync_message_tombstones(&db, key, &writes)
                .await?;
        if let Some(turns) = app.try_state::<crate::vcp_modules::vcp_client::ActiveGroupTurns>() {
            turns.notify_history_changed(key);
        }
        for active_id in active_ids {
            crate::vcp_modules::vcp_client::discard_deleted_generation(
                app,
                &MessageKey::new(key.clone(), &active_id),
            )
            .await;
        }
        Ok(())
    }

    pub async fn soft_delete_avatar<R: Runtime>(
        app: &AppHandle<R>,
        owner_type: &str,
        owner_id: &str,
        deleted_at: i64,
    ) -> Result<(), String> {
        if deleted_at < 0
            || !crate::vcp_modules::sync_types::is_valid_avatar_owner(owner_type, owner_id)
        {
            return Err(format!("Invalid avatar owner {owner_type}/{owner_id}"));
        }
        let db = app.state::<DbState>();
        let mut tx = db.write_transaction("sync.delete.avatar").await?;
        sqlx::query(
            "INSERT INTO avatars (
                owner_type, owner_id, avatar_hash, mime_type, image_data,
                dominant_color, updated_at, deleted_at
             ) VALUES (?, ?, ?, 'application/octet-stream', ?, NULL, ?, ?)
             ON CONFLICT(owner_type, owner_id) DO UPDATE SET
                avatar_hash = excluded.avatar_hash,
                mime_type = excluded.mime_type,
                image_data = excluded.image_data,
                dominant_color = NULL,
                updated_at = MAX(avatars.updated_at, excluded.updated_at),
                deleted_at = CASE
                    WHEN avatars.deleted_at IS NULL
                      OR avatars.deleted_at < excluded.deleted_at
                    THEN excluded.deleted_at
                    ELSE avatars.deleted_at
                END",
        )
        .bind(owner_type)
        .bind(owner_id)
        .bind(SYNC_TOMBSTONE_HASH)
        .bind(Vec::<u8>::new())
        .bind(deleted_at)
        .bind(deleted_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;

        Ok(())
    }

    pub async fn cleanup_old_deleted_records<R: Runtime>(
        app: &AppHandle<R>,
        days: i64,
    ) -> Result<(), String> {
        let db = app.state::<DbState>();
        let threshold = chrono::Utc::now().timestamp_millis() - days * 24 * 60 * 60 * 1000;
        let mut tx = db
            .write_transaction("maintenance.tombstone-cleanup")
            .await?;

        // 1. 物理强清除已删除超过安全期（30天）的消息的预渲染缓存
        let render_cache = sqlx::query(
            "DELETE FROM render_cache
                WHERE (owner_type, owner_id, topic_id, msg_id) IN (
                    SELECT owner_type, owner_id, topic_id, msg_id FROM messages
                    WHERE deleted_at IS NOT NULL AND deleted_at < ?
                )",
        )
        .bind(threshold)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        // 2. 仅清空已删除超过安全期（30天）的消息的正文内容，保留消息的主键、角色与墓碑时间戳（防止多端同步幽灵复活，并释放大文本空间）
        let messages =
            sqlx::query("UPDATE messages SET content = '[已清空]' WHERE deleted_at IS NOT NULL AND deleted_at < ? AND content != '[已清空]'")
                .bind(threshold)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;

        log::info!(
            "[DeleteExecutor] Completed safety-period cleanup (older than {} days): cleared_messages_content={}, deleted_render_caches={}",
            days,
            messages.rows_affected(),
            render_cache.rows_affected()
        );

        Ok(())
    }
}
