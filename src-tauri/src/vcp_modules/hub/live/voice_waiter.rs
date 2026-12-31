//! Lightweight read-only completion observer used exclusively by D5 Voice Call
//! (`reply_policy.is_some()`). Never invoked on interactive text chat paths.

use super::turn_pool::TurnPool;
use crate::vcp_modules::hub::runtime::HubRuntime;
use crate::vcp_modules::hub::shield::global_destructive_gen;
use crate::vcp_modules::hub::types::{HubChatStopRequest, HubChatWithdrawRequest, HubTopicRef};
use crate::vcp_modules::topic_types::TopicKey;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub enum HubVoiceTurnOutcome {
    Settled,
    Cancelled,
    Failed(String),
    Detached,
}

pub(crate) async fn wait_for_voice_turn(
    pool: &TurnPool,
    runtime: &HubRuntime,
    topic: &TopicKey,
    entry_id: Option<&str>,
    origin_user_msg_id: Option<&str>,
    replayed: bool,
    cancel: &CancellationToken,
) -> HubVoiceTurnOutcome {
    if replayed {
        return HubVoiceTurnOutcome::Settled;
    }
    let mut rx = pool.subscribe_voice_epoch();
    let mut saw_active = false;
    let mut idle_grace_deadline: Option<Instant> = None;

    loop {
        rx.mark_unchanged();
        let (matched_settled, topic_active, cds_ready) = {
            let st = pool.state().lock().await;
            let matched_settled = st
                .settled_turns
                .iter()
                .rev()
                .find(|rec| {
                    &rec.topic == topic
                        && (entry_id.is_some_and(|e| rec.entry_id.as_deref() == Some(e))
                            || origin_user_msg_id
                                .is_some_and(|q| rec.question_id.as_deref() == Some(q)))
                })
                .cloned();
            let topic_active = st.live_turns.keys().any(|k| &k.topic == topic)
                || st.finalizing_turns.keys().any(|k| &k.topic == topic)
                || st.active_group_rounds.contains_key(topic)
                || st.topic_has_remote_activity(topic);
            (matched_settled, topic_active, st.cds_ready)
        };

        if topic_active {
            saw_active = true;
            idle_grace_deadline = None;
        }
        if topic.owner_type != "group" {
            if let Some(rec) = matched_settled {
                return match rec.phase.as_str() {
                    "cancelled" | "retracted" => HubVoiceTurnOutcome::Cancelled,
                    "failed" => HubVoiceTurnOutcome::Failed(
                        rec.error.unwrap_or_else(|| "桌面端回复失败".to_string()),
                    ),
                    _ => HubVoiceTurnOutcome::Settled,
                };
            }
        } else if saw_active && !topic_active {
            return HubVoiceTurnOutcome::Settled;
        }

        if !cds_ready && saw_active {
            return HubVoiceTurnOutcome::Detached;
        }
        if !saw_active && idle_grace_deadline.is_none() {
            idle_grace_deadline = Some(Instant::now() + Duration::from_secs(12));
        }

        let timeout_fut = async {
            match idle_grace_deadline {
                Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                if let Some(lease) = runtime.session_lease() {
                    if let Some(eid) = entry_id {
                        global_destructive_gen().bump_topic(topic);
                        let withdraw = HubChatWithdrawRequest {
                            topic: HubTopicRef::from(topic),
                            entry_id: eid.to_string(),
                        };
                        if lease.client.chat_withdraw(&withdraw).await.is_ok() {
                            return HubVoiceTurnOutcome::Cancelled;
                        }
                    }
                    let _ = lease
                        .client
                        .chat_stop(&HubChatStopRequest {
                            topic: HubTopicRef::from(topic),
                            scope: if topic.owner_type == "group" {
                                Some("all".to_string())
                            } else {
                                None
                            },
                            round: None,
                            reply: None,
                            retract_within_ms: None,
                        })
                        .await;
                }
                return HubVoiceTurnOutcome::Cancelled;
            }
            _ = timeout_fut => {
                return HubVoiceTurnOutcome::Detached;
            }
            res = rx.changed() => {
                if res.is_err() {
                    return HubVoiceTurnOutcome::Detached;
                }
            }
        }
    }
}
