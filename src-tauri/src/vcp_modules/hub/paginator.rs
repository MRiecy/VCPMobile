//! Single-flight deduplicated continuous-range paginator for VChat Hub.
//!
//! Designed to be invoked directly by `chat_window.rs::window_projection` (all 6
//! `WindowRead` modes), `chat_navigation.rs::resolve_target` (anchor hydration),
//! and `HubConnectionManager` (active topic catch-up on `/hub/changes`).

use super::apply::{apply_topic_messages_page, HubPageApplyMode, PageApplyOutcome};
use super::client::{HubClient, HubClientError, HubMessagesQuery};
use super::outbox::current_destructive_outbox_epoch;
use super::types::{parse_loaded_ranges, segment_containing, tail_range, LoadedRange};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::topic_types::TopicKey;
use sqlx::Row;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::sync::{watch, Mutex};

/// Default HTTP page size amortizing frontend 5/10 micro-scroll steps.
pub const DEFAULT_PAGE_LIMIT: usize = 30;
/// Bounded retry cap when `projector.rs` filters out every message in a raw CDS window.
pub const MAX_EMPTY_FILTER_PAGES: usize = 5;
/// Bounded retry cap when a destructive Outbox op lands mid-fetch (`MOB-G4`).
const MAX_STALE_EPOCH_RETRIES: usize = 2;
/// Re-opening a cached topic uses lightweight `since_seq` only when missing <= 30 tail msgs.
const SINCE_SEQ_MAX_GAP: i64 = 30;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FlightKey {
    Latest(TopicKey),
    Older(TopicKey, i64),
    Newer(TopicKey, i64),
    Around(TopicKey, String),
    SinceSeq(TopicKey, i64),
}

type FlightWaiter = watch::Receiver<Option<Result<EnsureOutcome, String>>>;

/// High-level request corresponding to all 6 `WindowRead` branches in `chat_window.rs`.
#[derive(Debug, Clone)]
pub enum WindowEnsureMode {
    Open {
        anchor_id: Option<String>,
        limit: usize,
    },
    Latest {
        limit: usize,
    },
    Older {
        before_ordinal: Option<i64>,
        limit: usize,
    },
    Newer {
        after_ordinal: Option<i64>,
        limit: usize,
    },
    Around {
        anchor_id: String,
        before: usize,
        after: usize,
    },
    Reconcile {
        follow_latest: bool,
        pinned: bool,
        anchor_id: Option<String>,
        limit: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureOutcome {
    LocalOnly,
    AlreadySatisfied,
    SkippedMidHistory,
    Fetched {
        pages: usize,
        written_messages: usize,
        history_reset: bool,
    },
    AnchorNotFound,
}

#[derive(Default)]
pub struct HubPaginator {
    flights: Mutex<HashMap<FlightKey, FlightWaiter>>,
}

struct TopicPaginationRow {
    remote_msg_count: Option<i64>,
    loaded_ranges: Vec<LoadedRange>,
    remote_change_seq: i64,
    last_synced_seq: i64,
}

impl HubPaginator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Hydrate an anchor message into SQLite before `chat_navigation.rs::resolve_target`
    /// queries `messages` (prevents returning `NavigationResult::Missing` on uncached search hits).
    pub async fn ensure_anchor_hydrated(
        &self,
        db: &DbState,
        client: &HubClient,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        anchor_msg_id: &str,
    ) -> Result<bool, String> {
        if anchor_msg_id.is_empty() {
            return Ok(false);
        }
        let exists_locally: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM messages
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
                   AND deleted_at IS NULL
             )",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .bind(anchor_msg_id)
        .fetch_one(&db.pool)
        .await
        .map_err(|e| e.to_string())?;
        if exists_locally {
            return Ok(true);
        }

        let Some(topic) = read_topic_pagination_row(db, key).await? else {
            return Ok(false);
        };
        if topic.remote_msg_count.is_none() {
            return Ok(false);
        }

        let outcome = self
            .fetch_around_dedup(db, client, attachments_root, key, anchor_msg_id, 12, 8)
            .await?;
        if matches!(outcome, EnsureOutcome::AnchorNotFound) {
            return Ok(false);
        }
        let exists_after: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                 SELECT 1 FROM messages
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
                   AND deleted_at IS NULL
             )",
        )
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .bind(anchor_msg_id)
        .fetch_one(&db.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(exists_after)
    }

    /// Ensure the SQLite local window has the required remote range cached for any of
    /// the 6 `WindowRead` modes. Single-flight deduplicates concurrent callers.
    pub async fn ensure_window_ready(
        &self,
        db: &DbState,
        client: &HubClient,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        mode: WindowEnsureMode,
    ) -> Result<EnsureOutcome, String> {
        let Some(topic) = read_topic_pagination_row(db, key).await? else {
            return Ok(EnsureOutcome::LocalOnly);
        };
        let Some(remote_count) = topic.remote_msg_count else {
            return Ok(EnsureOutcome::LocalOnly);
        };
        let remote_count = remote_count.max(0);

        match mode {
            WindowEnsureMode::Around {
                anchor_id,
                before,
                after,
            } => {
                if message_exists_live(db, key, &anchor_id).await? {
                    return Ok(EnsureOutcome::AlreadySatisfied);
                }
                self.fetch_around_dedup(db, client, attachments_root, key, &anchor_id, before, after)
                    .await
            }
            WindowEnsureMode::Open { anchor_id, limit } => {
                if let Some(anchor) = anchor_id {
                    if message_exists_live(db, key, &anchor).await? {
                        return Ok(EnsureOutcome::AlreadySatisfied);
                    }
                    return self
                        .fetch_around_dedup(db, client, attachments_root, key, &anchor, 12, 8)
                        .await;
                }
                self.ensure_tail_ready(db, client, attachments_root, key, &topic, remote_count, limit)
                    .await
            }
            WindowEnsureMode::Latest { limit } => {
                self.ensure_tail_ready(db, client, attachments_root, key, &topic, remote_count, limit)
                    .await
            }
            WindowEnsureMode::Reconcile {
                follow_latest,
                pinned,
                anchor_id,
                limit,
            } => {
                // Guard (§4.3): when reading pinned/Around mid-history with last_synced_seq == 0,
                // never clobber the reading position with since_seq=0!
                if (pinned || anchor_id.is_some()) && topic.last_synced_seq == 0 {
                    return Ok(EnsureOutcome::SkippedMidHistory);
                }
                if follow_latest {
                    return self
                        .ensure_tail_ready(
                            db,
                            client,
                            attachments_root,
                            key,
                            &topic,
                            remote_count,
                            limit,
                        )
                        .await;
                }
                if topic.last_synced_seq > 0 && topic.last_synced_seq < topic.remote_change_seq {
                    let tail_hi = tail_range(&topic.loaded_ranges).map(|r| r.hi());
                    return self
                        .fetch_since_seq_dedup(
                            db,
                            client,
                            attachments_root,
                            key,
                            topic.last_synced_seq,
                            tail_hi,
                            anchor_id.as_deref(),
                            limit,
                        )
                        .await;
                }
                Ok(EnsureOutcome::AlreadySatisfied)
            }
            WindowEnsureMode::Older {
                before_ordinal,
                limit,
            } => {
                let seg = before_ordinal
                    .and_then(|ord| segment_containing(&topic.loaded_ranges, ord))
                    .or_else(|| topic.loaded_ranges.first().copied());
                let Some(seg) = seg else {
                    // No range cached yet; fetch latest so the topic has a tail anchor.
                    return self
                        .fetch_latest_dedup(db, client, attachments_root, key, limit)
                        .await;
                };
                if seg.lo() <= 0 {
                    return Ok(EnsureOutcome::AlreadySatisfied);
                }
                self.fetch_older_dedup(db, client, attachments_root, key, seg.lo(), limit)
                    .await
            }
            WindowEnsureMode::Newer {
                after_ordinal,
                limit,
            } => {
                let seg = after_ordinal
                    .and_then(|ord| segment_containing(&topic.loaded_ranges, ord))
                    .or_else(|| topic.loaded_ranges.last().copied());
                let Some(seg) = seg else {
                    return self
                        .fetch_latest_dedup(db, client, attachments_root, key, limit)
                        .await;
                };
                if seg.hi() + 1 >= remote_count {
                    return Ok(EnsureOutcome::AlreadySatisfied);
                }
                self.fetch_newer_dedup(db, client, attachments_root, key, seg.hi(), limit)
                    .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn ensure_tail_ready(
        &self,
        db: &DbState,
        client: &HubClient,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        topic: &TopicPaginationRow,
        remote_count: i64,
        limit: usize,
    ) -> Result<EnsureOutcome, String> {
        if remote_count == 0 {
            if !topic.loaded_ranges.is_empty() || topic.last_synced_seq < topic.remote_change_seq {
                return self
                    .fetch_latest_dedup(db, client, attachments_root, key, limit)
                    .await;
            }
            return Ok(EnsureOutcome::AlreadySatisfied);
        }

        let tail_hi = tail_range(&topic.loaded_ranges).map(|r| r.hi());
        let tail_complete = tail_hi.is_some_and(|hi| hi + 1 >= remote_count);
        let seq_current = topic.last_synced_seq >= topic.remote_change_seq;
        if !topic.loaded_ranges.is_empty() && tail_complete && seq_current {
            return Ok(EnsureOutcome::AlreadySatisfied);
        }

        // Re-opening or reconciling a cached topic uses `since_seq` whenever the tail did not
        // grow by more than `SINCE_SEQ_MAX_GAP` — explicitly INCLUDING tail deletes and in-place
        // edits (`remote_count <= hi + 1`) so authoritative `deletedIds` are received instead of
        // falling back to `mode=latest`.
        if topic.last_synced_seq > 0 && topic.last_synced_seq < topic.remote_change_seq {
            if let Some(hi) = tail_hi {
                if (remote_count - (hi + 1)) <= SINCE_SEQ_MAX_GAP {
                    return self
                        .fetch_since_seq_dedup(
                            db,
                            client,
                            attachments_root,
                            key,
                            topic.last_synced_seq,
                            Some(hi.min(remote_count.saturating_sub(1))),
                            None,
                            limit,
                        )
                        .await;
                }
            }
        }

        self.fetch_latest_dedup(db, client, attachments_root, key, limit)
            .await
    }

    async fn run_single_flight<F, Fut>(&self, flight_key: FlightKey, work: F) -> Result<EnsureOutcome, String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<EnsureOutcome, String>>,
    {
        let existing_rx = {
            let mut map = self.flights.lock().await;
            if let Some(rx) = map.get(&flight_key) {
                Some(rx.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                map.insert(flight_key.clone(), rx);
                drop(map);
                let result = work().await;
                let _ = tx.send(Some(result.clone()));
                self.flights.lock().await.remove(&flight_key);
                return result;
            }
        };

        if let Some(mut rx) = existing_rx {
            loop {
                if let Some(result) = rx.borrow().clone() {
                    return result;
                }
                if rx.changed().await.is_err() {
                    return Ok(EnsureOutcome::AlreadySatisfied);
                }
            }
        }
        Ok(EnsureOutcome::AlreadySatisfied)
    }

    async fn fetch_latest_dedup(
        &self,
        db: &DbState,
        client: &HubClient,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        limit: usize,
    ) -> Result<EnsureOutcome, String> {
        let limit = limit.max(DEFAULT_PAGE_LIMIT).min(100);
        let root_owned: Option<PathBuf> = attachments_root.map(Path::to_path_buf);
        self.run_single_flight(FlightKey::Latest(key.clone()), || async move {
            fetch_latest_with_empty_retry(db, client, root_owned.as_deref(), key, limit).await
        })
        .await
    }

    async fn fetch_older_dedup(
        &self,
        db: &DbState,
        client: &HubClient,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        before_ordinal: i64,
        limit: usize,
    ) -> Result<EnsureOutcome, String> {
        let limit = limit.max(DEFAULT_PAGE_LIMIT).min(100);
        let root_owned: Option<PathBuf> = attachments_root.map(Path::to_path_buf);
        self.run_single_flight(
            FlightKey::Older(key.clone(), before_ordinal),
            || async move {
                fetch_older_with_empty_retry(
                    db,
                    client,
                    root_owned.as_deref(),
                    key,
                    before_ordinal,
                    limit,
                )
                .await
            },
        )
        .await
    }

    async fn fetch_newer_dedup(
        &self,
        db: &DbState,
        client: &HubClient,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        after_ordinal: i64,
        limit: usize,
    ) -> Result<EnsureOutcome, String> {
        let limit = limit.max(DEFAULT_PAGE_LIMIT).min(100);
        let root_owned: Option<PathBuf> = attachments_root.map(Path::to_path_buf);
        self.run_single_flight(
            FlightKey::Newer(key.clone(), after_ordinal),
            || async move {
                fetch_newer_with_empty_retry(
                    db,
                    client,
                    root_owned.as_deref(),
                    key,
                    after_ordinal,
                    limit,
                )
                .await
            },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_around_dedup(
        &self,
        db: &DbState,
        client: &HubClient,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        anchor_msg_id: &str,
        before: usize,
        after: usize,
    ) -> Result<EnsureOutcome, String> {
        let root_owned: Option<PathBuf> = attachments_root.map(Path::to_path_buf);
        let anchor_owned = anchor_msg_id.to_string();
        self.run_single_flight(
            FlightKey::Around(key.clone(), anchor_owned.clone()),
            || async move {
                let query = HubMessagesQuery::AroundMsgId {
                    anchor_msg_id: anchor_owned.clone(),
                    before,
                    after,
                };
                for _ in 0..=MAX_STALE_EPOCH_RETRIES {
                    let epoch_before = current_destructive_outbox_epoch();
                    let resp = match client.topic_messages(key, &query).await {
                        Ok(r) => r,
                        Err(HubClientError::NotFound(_)) => {
                            return Ok(EnsureOutcome::AnchorNotFound)
                        }
                        Err(err) => return Err(err.to_string()),
                    };
                    match apply_topic_messages_page(
                        db,
                        root_owned.as_deref(),
                        key,
                        HubPageApplyMode::Around,
                        &resp,
                        Some(epoch_before),
                    )
                    .await?
                    {
                        PageApplyOutcome::Applied {
                            written_messages, ..
                        } => {
                            return Ok(EnsureOutcome::Fetched {
                                pages: 1,
                                written_messages,
                                history_reset: false,
                            });
                        }
                        PageApplyOutcome::HistoryResetNeeded { .. } => {
                            // Local cache was reset; re-apply the same Around response cleanly!
                            match apply_topic_messages_page(
                                db,
                                root_owned.as_deref(),
                                key,
                                HubPageApplyMode::Around,
                                &resp,
                                Some(epoch_before),
                            )
                            .await?
                            {
                                PageApplyOutcome::Applied {
                                    written_messages, ..
                                } => {
                                    return Ok(EnsureOutcome::Fetched {
                                        pages: 1,
                                        written_messages,
                                        history_reset: true,
                                    });
                                }
                                PageApplyOutcome::StaleOutboxEpoch => continue,
                                _ => {
                                    return Ok(EnsureOutcome::Fetched {
                                        pages: 1,
                                        written_messages: 0,
                                        history_reset: true,
                                    });
                                }
                            }
                        }
                        PageApplyOutcome::FallbackToLatestNeeded => {
                            return fetch_latest_with_empty_retry(
                                db,
                                client,
                                root_owned.as_deref(),
                                key,
                                DEFAULT_PAGE_LIMIT,
                            )
                            .await;
                        }
                        PageApplyOutcome::StaleOutboxEpoch => continue,
                    }
                }
                Ok(EnsureOutcome::AlreadySatisfied)
            },
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_since_seq_dedup(
        &self,
        db: &DbState,
        client: &HubClient,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        since_seq: i64,
        tail_hi: Option<i64>,
        anchor_id: Option<&str>,
        limit: usize,
    ) -> Result<EnsureOutcome, String> {
        let limit = limit.max(DEFAULT_PAGE_LIMIT).min(100);
        let root_owned: Option<PathBuf> = attachments_root.map(Path::to_path_buf);
        let anchor_owned = anchor_id.map(str::to_owned);
        self.run_single_flight(FlightKey::SinceSeq(key.clone(), since_seq), || async move {
            let query = HubMessagesQuery::SinceSeq {
                since_seq,
                tail_hi,
                limit,
            };
            for _ in 0..=MAX_STALE_EPOCH_RETRIES {
                let epoch_before = current_destructive_outbox_epoch();
                let resp = client
                    .topic_messages(key, &query)
                    .await
                    .map_err(|e| e.to_string())?;
                match apply_topic_messages_page(
                    db,
                    root_owned.as_deref(),
                    key,
                    HubPageApplyMode::SinceSeq {
                        cur_tail_hi: tail_hi,
                    },
                    &resp,
                    Some(epoch_before),
                )
                .await?
                {
                    PageApplyOutcome::Applied {
                        written_messages, ..
                    } => {
                        return Ok(EnsureOutcome::Fetched {
                            pages: 1,
                            written_messages,
                            history_reset: false,
                        });
                    }
                    PageApplyOutcome::HistoryResetNeeded { .. } => {
                        // Per §4.3: if opened topic has an anchor, try Around first (404 -> Latest).
                        if let Some(anchor) = anchor_owned.as_deref() {
                            let around_epoch = current_destructive_outbox_epoch();
                            match client
                                .topic_messages(
                                    key,
                                    &HubMessagesQuery::AroundMsgId {
                                        anchor_msg_id: anchor.to_string(),
                                        before: 12,
                                        after: 8,
                                    },
                                )
                                .await
                            {
                                Ok(around_resp) => {
                                    if let PageApplyOutcome::Applied {
                                        written_messages, ..
                                    } = apply_topic_messages_page(
                                        db,
                                        root_owned.as_deref(),
                                        key,
                                        HubPageApplyMode::Around,
                                        &around_resp,
                                        Some(around_epoch),
                                    )
                                    .await?
                                    {
                                        return Ok(EnsureOutcome::Fetched {
                                            pages: 2,
                                            written_messages,
                                            history_reset: true,
                                        });
                                    }
                                }
                                Err(HubClientError::NotFound(_)) => {}
                                Err(err) => return Err(err.to_string()),
                            }
                        }
                        let mut latest = fetch_latest_with_empty_retry(
                            db,
                            client,
                            root_owned.as_deref(),
                            key,
                            limit,
                        )
                        .await?;
                        if let EnsureOutcome::Fetched {
                            ref mut history_reset,
                            ..
                        } = latest
                        {
                            *history_reset = true;
                        }
                        return Ok(latest);
                    }
                    PageApplyOutcome::FallbackToLatestNeeded => {
                        return fetch_latest_with_empty_retry(
                            db,
                            client,
                            root_owned.as_deref(),
                            key,
                            limit,
                        )
                        .await;
                    }
                    PageApplyOutcome::StaleOutboxEpoch => continue,
                }
            }
            Ok(EnsureOutcome::AlreadySatisfied)
        })
        .await
    }
}

async fn fetch_latest_with_empty_retry(
    db: &DbState,
    client: &HubClient,
    attachments_root: Option<&Path>,
    key: &TopicKey,
    limit: usize,
) -> Result<EnsureOutcome, String> {
    let mut pages = 0usize;
    let mut total_written = 0usize;
    let mut history_reset = false;
    let mut latest_resp = None;

    for _ in 0..=MAX_STALE_EPOCH_RETRIES {
        let epoch_before = current_destructive_outbox_epoch();
        let resp = client
            .topic_messages(key, &HubMessagesQuery::Latest { limit })
            .await
            .map_err(|e| e.to_string())?;
        pages += 1;

        match apply_topic_messages_page(
            db,
            attachments_root,
            key,
            HubPageApplyMode::Latest,
            &resp,
            Some(epoch_before),
        )
        .await?
        {
            PageApplyOutcome::Applied {
                written_messages, ..
            } => {
                total_written += written_messages;
                latest_resp = Some(resp);
                break;
            }
            PageApplyOutcome::HistoryResetNeeded { .. } => {
                history_reset = true;
                match apply_topic_messages_page(
                    db,
                    attachments_root,
                    key,
                    HubPageApplyMode::Latest,
                    &resp,
                    Some(epoch_before),
                )
                .await?
                {
                    PageApplyOutcome::Applied {
                        written_messages, ..
                    } => {
                        total_written += written_messages;
                        latest_resp = Some(resp);
                        break;
                    }
                    PageApplyOutcome::StaleOutboxEpoch => continue,
                    _ => {
                        latest_resp = Some(resp);
                        break;
                    }
                }
            }
            PageApplyOutcome::FallbackToLatestNeeded => {
                latest_resp = Some(resp);
                break;
            }
            PageApplyOutcome::StaleOutboxEpoch => continue,
        }
    }

    let Some(resp) = latest_resp else {
        return Ok(EnsureOutcome::AlreadySatisfied);
    };

    // Bounded 5-page empty-filter retry for `mode=latest` when projector filtered all rows.
    if resp.messages.is_empty() {
        if let Some(mut next_before) = resp.range_start.filter(|&rs| rs > 0) {
            for _ in 0..MAX_EMPTY_FILTER_PAGES {
                let epoch_before = current_destructive_outbox_epoch();
                let older_resp = client
                    .topic_messages(
                        key,
                        &HubMessagesQuery::BeforeOrdinal {
                            before_ordinal: next_before,
                            limit,
                        },
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                pages += 1;
                match apply_topic_messages_page(
                    db,
                    attachments_root,
                    key,
                    HubPageApplyMode::Older,
                    &older_resp,
                    Some(epoch_before),
                )
                .await?
                {
                    PageApplyOutcome::Applied {
                        written_messages, ..
                    } => {
                        total_written += written_messages;
                    }
                    PageApplyOutcome::HistoryResetNeeded { .. } => {
                        history_reset = true;
                        break;
                    }
                    PageApplyOutcome::FallbackToLatestNeeded
                    | PageApplyOutcome::StaleOutboxEpoch => break,
                }
                if !older_resp.messages.is_empty() {
                    break;
                }
                match older_resp.range_start {
                    Some(rs) if rs > 0 && rs < next_before => next_before = rs,
                    _ => break,
                }
            }
        }
    }

    Ok(EnsureOutcome::Fetched {
        pages,
        written_messages: total_written,
        history_reset,
    })
}

async fn fetch_older_with_empty_retry(
    db: &DbState,
    client: &HubClient,
    attachments_root: Option<&Path>,
    key: &TopicKey,
    initial_before: i64,
    limit: usize,
) -> Result<EnsureOutcome, String> {
    let mut next_before = initial_before;
    let mut pages = 0usize;
    let mut total_written = 0usize;
    let mut stale_retries = 0usize;

    for _ in 0..=MAX_EMPTY_FILTER_PAGES {
        if next_before <= 0 {
            break;
        }
        let epoch_before = current_destructive_outbox_epoch();
        let resp = client
            .topic_messages(
                key,
                &HubMessagesQuery::BeforeOrdinal {
                    before_ordinal: next_before,
                    limit,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        pages += 1;

        match apply_topic_messages_page(
            db,
            attachments_root,
            key,
            HubPageApplyMode::Older,
            &resp,
            Some(epoch_before),
        )
        .await?
        {
            PageApplyOutcome::Applied {
                written_messages, ..
            } => {
                total_written += written_messages;
            }
            PageApplyOutcome::HistoryResetNeeded { .. } => {
                let mut latest =
                    fetch_latest_with_empty_retry(db, client, attachments_root, key, limit).await?;
                if let EnsureOutcome::Fetched {
                    ref mut history_reset,
                    ..
                } = latest
                {
                    *history_reset = true;
                }
                return Ok(latest);
            }
            PageApplyOutcome::FallbackToLatestNeeded => {
                return fetch_latest_with_empty_retry(db, client, attachments_root, key, limit)
                    .await;
            }
            PageApplyOutcome::StaleOutboxEpoch => {
                stale_retries += 1;
                if stale_retries <= MAX_STALE_EPOCH_RETRIES {
                    continue;
                }
                break;
            }
        }

        if !resp.messages.is_empty() {
            break;
        }
        match resp.range_start {
            Some(rs) if rs > 0 && rs < next_before => next_before = rs,
            _ => break,
        }
    }

    Ok(EnsureOutcome::Fetched {
        pages,
        written_messages: total_written,
        history_reset: false,
    })
}

async fn fetch_newer_with_empty_retry(
    db: &DbState,
    client: &HubClient,
    attachments_root: Option<&Path>,
    key: &TopicKey,
    initial_after: i64,
    limit: usize,
) -> Result<EnsureOutcome, String> {
    let mut next_after = initial_after;
    let mut pages = 0usize;
    let mut total_written = 0usize;
    let mut stale_retries = 0usize;

    for _ in 0..=MAX_EMPTY_FILTER_PAGES {
        let epoch_before = current_destructive_outbox_epoch();
        let resp = client
            .topic_messages(
                key,
                &HubMessagesQuery::AfterOrdinal {
                    after_ordinal: next_after,
                    limit,
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        pages += 1;

        match apply_topic_messages_page(
            db,
            attachments_root,
            key,
            HubPageApplyMode::Newer,
            &resp,
            Some(epoch_before),
        )
        .await?
        {
            PageApplyOutcome::Applied {
                written_messages, ..
            } => {
                total_written += written_messages;
            }
            PageApplyOutcome::HistoryResetNeeded { .. } => {
                let mut latest =
                    fetch_latest_with_empty_retry(db, client, attachments_root, key, limit).await?;
                if let EnsureOutcome::Fetched {
                    ref mut history_reset,
                    ..
                } = latest
                {
                    *history_reset = true;
                }
                return Ok(latest);
            }
            PageApplyOutcome::FallbackToLatestNeeded => {
                return fetch_latest_with_empty_retry(db, client, attachments_root, key, limit)
                    .await;
            }
            PageApplyOutcome::StaleOutboxEpoch => {
                stale_retries += 1;
                if stale_retries <= MAX_STALE_EPOCH_RETRIES {
                    continue;
                }
                break;
            }
        }

        if !resp.messages.is_empty() {
            break;
        }
        match resp.range_end {
            Some(re) if re + 1 < resp.remote_msg_count && re > next_after => next_after = re,
            _ => break,
        }
    }

    Ok(EnsureOutcome::Fetched {
        pages,
        written_messages: total_written,
        history_reset: false,
    })
}

async fn read_topic_pagination_row(
    db: &DbState,
    key: &TopicKey,
) -> Result<Option<TopicPaginationRow>, String> {
    let row = sqlx::query(
        "SELECT remote_msg_count, loaded_ranges_json, remote_change_seq, last_synced_seq
         FROM topics
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_optional(&db.pool)
    .await
    .map_err(|e| e.to_string())?;

    row.map(|r| {
        let ranges_json: String = r.try_get("loaded_ranges_json").map_err(|e| e.to_string())?;
        Ok(TopicPaginationRow {
            remote_msg_count: r.try_get("remote_msg_count").map_err(|e| e.to_string())?,
            loaded_ranges: parse_loaded_ranges(&ranges_json),
            remote_change_seq: r.try_get("remote_change_seq").map_err(|e| e.to_string())?,
            last_synced_seq: r.try_get("last_synced_seq").map_err(|e| e.to_string())?,
        })
    })
    .transpose()
}

async fn message_exists_live(db: &DbState, key: &TopicKey, msg_id: &str) -> Result<bool, String> {
    sqlx::query_scalar(
        "SELECT EXISTS(
             SELECT 1 FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
               AND deleted_at IS NULL
         )",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .bind(msg_id)
    .fetch_one(&db.pool)
    .await
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::hub::apply::apply_bootstrap;
    use crate::vcp_modules::hub::types::{
        HubBootstrapResponse, HubMessageDto, HubOwnerDto, HubTopicDto, HubTopicMessagesResponse,
    };
    use axum::{extract::Query, routing::get, Json, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    async fn create_test_db() -> DbState {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                sqlx::sqlite::SqliteConnectOptions::new()
                    .filename(":memory:")
                    .pragma("foreign_keys", "1"),
            )
            .await
            .unwrap();
        sqlx::raw_sql(crate::vcp_modules::db_manager::V2_INITIAL_SCHEMA_SQL)
            .execute(&pool)
            .await
            .unwrap();
        DbState::new(pool, PathBuf::new())
    }

    #[tokio::test]
    async fn mode_latest_retries_filtered_empty_pages_and_single_flight_deduplicates() {
        let db = create_test_db().await;
        let key = TopicKey::new("agent", "a1", "t1");
        apply_bootstrap(
            &db,
            "fp",
            &HubBootstrapResponse {
                hub_epoch: "ep1".into(),
                latest_seq: 10,
                owners: vec![HubOwnerDto {
                    owner_type: "agent".into(),
                    owner_id: "a1".into(),
                    display_name: "Bot".into(),
                    owner_mode: String::new(),
                    metadata: json!({"model": "gpt-4o"}),
                    updated_at: 1000,
                    deleted_at: None,
                    change_seq: 1,
                }],
                topics: vec![HubTopicDto {
                    owner_type: "agent".into(),
                    owner_id: "a1".into(),
                    topic_id: "t1".into(),
                    display_name: Some("T1".into()),
                    created_at: Some(1000),
                    metadata: json!({}),
                    unread: Some(false),
                    msg_count: 60,
                    last_message_at: 2000,
                    change_seq: 10,
                    message_change_seq: 10,
                    history_reset_seq: 0,
                    history_revision: "ep1:0".into(),
                    is_archived: false,
                    updated_at: 2000,
                    deleted_at: None,
                }],
                avatars: Vec::new(),
            },
        )
        .await
        .unwrap();

        let latest_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = latest_hits.clone();
        let app = Router::new().route(
            "/hub/topics/{owner_type}/{owner_id}/{topic_id}/messages",
            get(move |Query(params): Query<HashMap<String, String>>| {
                let hits = hits_clone.clone();
                async move {
                    if params.get("mode").map(String::as_str) == Some("latest") {
                        hits.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                        // Simulate all 30 latest rows filtered by projector (rangeStart=30, rangeEnd=59)
                        return Json(HubTopicMessagesResponse {
                            history_reset_seq: 0,
                            history_revision: "ep1:0".into(),
                            remote_msg_count: 60,
                            topic_seq: 10,
                            range_start: Some(30),
                            range_end: Some(59),
                            messages: Vec::new(),
                            deleted_ids: Vec::new(),
                            history_reset: false,
                            too_many_changes: false,
                            tail_contiguous: None,
                            tail_end_ordinal: None,
                        });
                    }
                    // Older page returns real message at ordinal 29 (rangeStart=0, rangeEnd=29)
                    Json(HubTopicMessagesResponse {
                        history_reset_seq: 0,
                        history_revision: "ep1:0".into(),
                        remote_msg_count: 60,
                        topic_seq: 10,
                        range_start: Some(0),
                        range_end: Some(29),
                        messages: vec![HubMessageDto {
                            id: "m29".into(),
                            role: "assistant".into(),
                            name: Some("Bot".into()),
                            speaker_agent_id: None,
                            is_group_message: false,
                            group_id: None,
                            content: "visible msg".into(),
                            timestamp: 1029,
                            updated_at: 1029,
                            finish_reason: Some("stop".into()),
                            remote_ordinal: 29,
                            content_hash: "a".repeat(64),
                            attachments: Vec::new(),
                            live_references: Vec::new(),
                        }],
                        deleted_ids: Vec::new(),
                        history_reset: false,
                        too_many_changes: false,
                        tail_contiguous: None,
                        tail_end_ordinal: None,
                    })
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = HubClient::new(&format!("http://{addr}"), "test-token").unwrap();
        let paginator = Arc::new(HubPaginator::new());

        // Fire two concurrent Latest requests -> single-flight deduplicates into ONE HTTP Latest call!
        let (r1, r2) = tokio::join!(
            paginator.ensure_window_ready(
                &db,
                &client,
                None,
                &key,
                WindowEnsureMode::Latest { limit: 30 }
            ),
            paginator.ensure_window_ready(
                &db,
                &client,
                None,
                &key,
                WindowEnsureMode::Latest { limit: 30 }
            ),
        );
        let out1 = r1.unwrap();
        let out2 = r2.unwrap();
        assert_eq!(latest_hits.load(Ordering::SeqCst), 1, "single-flight must deduplicate concurrent latest fetches");
        assert_eq!(out1, out2);
        assert!(matches!(
            out1,
            EnsureOutcome::Fetched {
                pages: 2,
                written_messages: 1,
                ..
            }
        ));

        let ranges_json: String = sqlx::query_scalar(
            "SELECT loaded_ranges_json FROM topics WHERE topic_id = 't1'",
        )
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert_eq!(ranges_json, "[[0,59]]");
        server.abort();
    }
}
