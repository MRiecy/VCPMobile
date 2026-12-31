//! Per-`TopicKey` serial FIFO commit pipeline for live SSE terminal events (P1-2).
//!
//! Strictly guarantees:
//! 1. `settings_generation` verification before SQLite write (zero old-server dirty writes);
//! 2. `apply_turn_end` DB commit (retrieving `remote_ordinal`/`sync_origin`/`content_hash`/`updated_at`)
//!    -> `StreamEvent::end` (carrying those fields so Vue never re-fetches/redraws)
//!    -> `settled_turns` + `bump_voice_epoch()`
//!    -> subsequent `group_turn(idle)` + `bump_voice_epoch()`;
//! 3. Any `needs_refresh`, `StaleGen`, `SkippedStaleOrShielded`, or missing-message terminal
//!    triggers an on-demand topic refresh so replies are NEVER silently dropped.

use super::turn_pool::{build_turn_context, resolve_speaker_name, SettledTurnRecord, TurnPool};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::runtime::HubRuntime;
use crate::vcp_modules::hub::shield::{global_destructive_gen, DestructiveGenToken};
use crate::vcp_modules::hub::state::WatermarkVersion;
use crate::vcp_modules::hub::storage::{apply_turn_end, TurnEndApplyOutcome};
use crate::vcp_modules::hub::types::{HubGroupRoundDto, HubMessageDto};
use crate::vcp_modules::infra::file_manager;
use crate::vcp_modules::message_repository::compile_render_async;
use crate::vcp_modules::topic_types::{MessageKey, TopicKey};
use crate::vcp_modules::vcp_client::{RequestOutput, StreamEvent};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tauri::{AppHandle, Manager};
use tokio::sync::mpsc;

const COMMITTER_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct DetachedTurnEnd {
    pub session_generation: u64,
    pub key: MessageKey,
    pub topic: TopicKey,
    pub reply_id: String,
    pub entry_id: Option<String>,
    pub question_id: Option<String>,
    pub effective_speaker: Option<String>,
    pub agent_name: Option<String>,
    pub phase: String,
    pub finish_reason: String,
    pub error: Option<String>,
    pub message: Option<HubMessageDto>,
    pub hub_epoch: Option<String>,
    pub history_reset_seq: Option<i64>,
    pub topic_seq: Option<i64>,
    pub expected_gen: DestructiveGenToken,
    pub output: Arc<RequestOutput>,
    pub accumulated: String,
}

pub(crate) enum TopicCommitJob {
    TurnEnd(Box<DetachedTurnEnd>),
    GroupRound {
        session_generation: u64,
        topic: TopicKey,
        round: Option<HubGroupRoundDto>,
    },
}

impl TopicCommitJob {
    fn topic_key(&self) -> &TopicKey {
        match self {
            Self::TurnEnd(d) => &d.topic,
            Self::GroupRound { topic, .. } => topic,
        }
    }
}

/// Strictly serializes `turn_end` and `group_round` commits per `TopicKey` while
/// allowing independent topics to finalize in parallel.
#[derive(Default)]
pub(crate) struct TopicEventCommitter {
    queues: StdMutex<HashMap<TopicKey, mpsc::UnboundedSender<TopicCommitJob>>>,
}

impl TopicEventCommitter {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn submit(
        self: &Arc<Self>,
        app: AppHandle,
        runtime: HubRuntime,
        pool: Arc<TurnPool>,
        mut job: TopicCommitJob,
    ) {
        let topic = job.topic_key().clone();
        let mut map = self.queues.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = map.get(&topic) {
            match tx.send(job) {
                Ok(()) => return,
                Err(mpsc::error::SendError(returned)) => {
                    job = returned;
                    map.remove(&topic);
                }
            }
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<TopicCommitJob>();
        let _ = tx.send(job);
        map.insert(topic.clone(), tx);
        drop(map);

        let committer = self.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                match tokio::time::timeout(COMMITTER_IDLE_TIMEOUT, rx.recv()).await {
                    Ok(Some(next_job)) => {
                        process_commit_job(&app, &runtime, &pool, next_job).await;
                    }
                    Ok(None) => {
                        let mut map = committer.queues.lock().unwrap_or_else(|e| e.into_inner());
                        map.remove(&topic);
                        return;
                    }
                    Err(_) => {
                        // Lock map and check `try_recv` before removing so no concurrent submit is lost.
                        let raced_job = {
                            let mut map =
                                committer.queues.lock().unwrap_or_else(|e| e.into_inner());
                            match rx.try_recv() {
                                Ok(j) => Some(j),
                                Err(_) => {
                                    map.remove(&topic);
                                    return;
                                }
                            }
                        };
                        if let Some(j) = raced_job {
                            process_commit_job(&app, &runtime, &pool, j).await;
                        }
                    }
                }
            }
        });
    }
}

async fn process_commit_job(
    app: &AppHandle,
    runtime: &HubRuntime,
    pool: &Arc<TurnPool>,
    job: TopicCommitJob,
) {
    match job {
        TopicCommitJob::TurnEnd(detached) => {
            finalize_turn_end(app, runtime, pool, *detached).await;
        }
        TopicCommitJob::GroupRound {
            session_generation,
            topic,
            round,
        } => {
            if !runtime.is_generation_current(session_generation) {
                return;
            }
            pool.apply_group_round(app, &topic, round).await;
        }
    }
}

async fn finalize_turn_end(
    app: &AppHandle,
    runtime: &HubRuntime,
    pool: &Arc<TurnPool>,
    detached: DetachedTurnEnd,
) {
    let DetachedTurnEnd {
        session_generation,
        key,
        topic,
        reply_id,
        entry_id,
        question_id,
        effective_speaker,
        agent_name,
        phase,
        finish_reason,
        error,
        message,
        hub_epoch,
        history_reset_seq,
        topic_seq,
        expected_gen,
        output,
        accumulated,
    } = detached;

    let resolved_agent_name = match agent_name {
        Some(name) => Some(name),
        None => resolve_speaker_name(app, &topic, effective_speaker.as_deref()).await,
    };

    // Guard against stale settings/server generation BEFORE touching SQLite.
    if !runtime.is_generation_current(session_generation) {
        let mut ctx = build_turn_context(
            &key,
            effective_speaker.as_deref(),
            resolved_agent_name.as_deref(),
        );
        if let Some(obj) = ctx.as_object_mut() {
            obj.insert("detached".to_string(), json!(true));
        }
        let _ = output.send(StreamEvent::end(
            reply_id,
            Some(ctx),
            Some("detached".to_string()),
            Some(accumulated),
            None,
            None,
            None,
        ));
        pool.remove_finalizing_turn(app, &key).await;
        return;
    }

    let ctx = Some(build_turn_context(
        &key,
        effective_speaker.as_deref(),
        resolved_agent_name.as_deref(),
    ));

    if let Some(hub_msg) = message {
        let incoming_version = match (&hub_epoch, history_reset_seq) {
            (Some(ep), Some(rseq)) => Some(WatermarkVersion::new(ep, rseq)),
            (Some(ep), None) => Some(WatermarkVersion::new(ep, 0)),
            (None, Some(rseq)) if rseq > 0 => Some(WatermarkVersion::new("", rseq)),
            _ => None,
        };

        let db_res = match (runtime.ensure_executor(app), app.try_state::<DbState>()) {
            (Ok(executor), Some(db)) => {
                let att_root = file_manager::get_attachments_root_dir(app).ok();
                apply_turn_end(
                    &executor,
                    &db.pool,
                    att_root.as_deref(),
                    &topic,
                    &hub_msg,
                    incoming_version,
                    topic_seq,
                    Some(expected_gen),
                    global_destructive_gen(),
                )
                .await
            }
            (Err(err), _) => Err(err),
            (_, None) => Err("数据库尚未初始化".to_string()),
        };

        match db_res {
            Ok(TurnEndApplyOutcome::Applied(persisted)) => {
                let mut evt = StreamEvent::end(
                    reply_id.clone(),
                    ctx,
                    Some(finish_reason),
                    Some(hub_msg.content),
                    Some(persisted.blocks),
                    Some(persisted.timestamp),
                    Some(persisted.topic_updated_at),
                );
                evt.remote_ordinal = Some(persisted.remote_ordinal);
                evt.sync_origin = Some(persisted.sync_origin.to_string());
                evt.content_hash = Some(persisted.content_hash);
                evt.updated_at = Some(persisted.updated_at);
                if phase == "failed" {
                    evt.error = error.clone();
                }
                let _ = output.send(evt);
                if persisted.needs_refresh {
                    runtime.refresh_topic_on_demand(app.clone(), topic.clone());
                }
            }
            Ok(TurnEndApplyOutcome::StaleGen | TurnEndApplyOutcome::SkippedStaleOrShielded) => {
                // Never silently drop a real terminal turn_end when StaleGen or version reset
                // caused `apply_turn_end` to skip; emit terminal end and reconcile topic on demand.
                let mut evt = StreamEvent::end(
                    reply_id.clone(),
                    ctx,
                    Some(finish_reason),
                    Some(accumulated),
                    None,
                    None,
                    None,
                );
                if phase == "failed" {
                    evt.error = error.clone();
                }
                let _ = output.send(evt);
                runtime.refresh_topic_on_demand(app.clone(), topic.clone());
            }
            Err(err) => {
                log::warn!("[HubLive] Failed to persist turn_end message {reply_id}: {err}");
                let blocks = compile_render_async(hub_msg.content.clone()).await.ok();
                let mut evt = StreamEvent::end(
                    reply_id.clone(),
                    ctx,
                    Some(finish_reason),
                    Some(hub_msg.content),
                    blocks,
                    Some(hub_msg.timestamp.max(0) as u64),
                    None,
                );
                if phase == "failed" {
                    evt.error = error.clone();
                }
                let _ = output.send(evt);
                runtime.refresh_topic_on_demand(app.clone(), topic.clone());
            }
        }
    } else if phase == "failed" {
        let blocks = if !accumulated.is_empty() {
            compile_render_async(accumulated.clone()).await.ok()
        } else {
            None
        };
        let mut evt = StreamEvent::end(
            reply_id,
            ctx,
            Some("error".to_string()),
            Some(accumulated),
            blocks,
            None,
            None,
        );
        evt.error = Some(
            error
                .clone()
                .unwrap_or_else(|| "桌面端回复失败".to_string()),
        );
        let _ = output.send(evt);
        runtime.refresh_topic_on_demand(app.clone(), topic.clone());
    } else {
        let blocks = if !accumulated.is_empty() {
            compile_render_async(accumulated.clone()).await.ok()
        } else {
            None
        };
        let _ = output.send(StreamEvent::end(
            reply_id,
            ctx,
            Some(finish_reason),
            Some(accumulated),
            blocks,
            None,
            None,
        ));
        runtime.refresh_topic_on_demand(app.clone(), topic.clone());
    }

    // Step 4 of P1-2: retire `finalizing_turns`, update `settled_turns`, and bump `voice_epoch`
    // strictly AFTER SQLite commit + `StreamEvent::end` emission.
    pool.finish_finalizing_turn(
        app,
        &key,
        SettledTurnRecord {
            topic,
            entry_id,
            question_id,
            phase,
            error,
        },
    )
    .await;
}
