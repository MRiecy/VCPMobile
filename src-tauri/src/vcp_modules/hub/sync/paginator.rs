//! Single-flight, cancellation-safe on-demand paginator for VChat Hub.
//!
//! Improvements over legacy `hub/paginator.rs` + `chat_window::build_hub_ensure_mode`:
//! - Absorbs window-intent decision into [`WindowReadIntent`] (single SQLite read instead of double query);
//! - Uses RAII Drop-guarded [`SingleFlight`] (eradicates P0-1 permanent topic lockout);
//! - Resolves P0-5 Conflicts A/B/C via `TopicCacheState` (`Partial.tail_seq` supports lightweight
//!   `SinceSeq` on pinned/reconcile/re-open; `Older` reaching 0 promotes atomically to `Full`);
//! - Consolidates all 3 copy-pasted empty-filter retry loops into ONE parameterized loop;
//! - Returns explicit [`EnsureOutcome::StaleRetriesExhausted`] (never disguises retries exhausted
//!   as `AlreadySatisfied`);
//! - Relies on atomic single-tx `historyReset` in `message_repo` for `Latest`/`Around`.

use super::single_flight::SingleFlight;
use crate::vcp_modules::chat::message_service::NULL_REMOTE_ORDINAL_SORT_KEY;
use crate::vcp_modules::hub::shield::global_destructive_gen;
use crate::vcp_modules::hub::state::OrdinalRange;
use crate::vcp_modules::hub::storage::{
    apply_topic_messages_page, read_hub_topic_cache_record, HubWriteExecutor, PageApplyMode,
    PageApplyOutcome, TopicCacheRecord,
};
use crate::vcp_modules::hub::transport::{HubClient, HubClientError, HubMessagesQuery};
use crate::vcp_modules::topic_types::TopicKey;
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};

/// Default HTTP page size amortizing frontend micro-scroll steps.
pub const DEFAULT_PAGE_LIMIT: usize = 30;
/// Bounded retry cap when visibility filtering leaves an entire raw window empty.
pub const MAX_EMPTY_FILTER_PAGES: usize = 5;
/// Bounded retry cap when a per-topic destructive Outbox op lands mid-fetch.
const MAX_STALE_GEN_RETRIES: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum FlightKey {
    Latest(TopicKey),
    Older(TopicKey, i64),
    Newer(TopicKey, i64),
    Around(TopicKey, String),
    SinceSeq(TopicKey, i64),
}

/// Unified window-read intent passed directly from `chat_window` (replaces `build_hub_ensure_mode`).
#[derive(Debug, Clone)]
pub enum WindowReadIntent {
    Open {
        has_retained_members: bool,
        pinned: bool,
        anchor_id: Option<String>,
        limit: usize,
    },
    Latest {
        limit: usize,
    },
    Older {
        before_msg_id: String,
        limit: usize,
    },
    Newer {
        after_msg_id: String,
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
    /// Per-topic destructive gen kept mutating across bounded retries; caller must NOT treat
    /// local cache as freshly reconciled.
    StaleRetriesExhausted,
}

#[derive(Default)]
pub struct HubPaginator {
    flights: SingleFlight<FlightKey, Result<EnsureOutcome, String>>,
}

impl HubPaginator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Hydrate an anchor message into SQLite before `chat_navigation::resolve_target`
    /// queries `messages`.
    #[allow(clippy::too_many_arguments)]
    pub async fn ensure_anchor_hydrated(
        &self,
        executor: &HubWriteExecutor,
        pool: &SqlitePool,
        client: &HubClient,
        hub_epoch: &str,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        anchor_msg_id: &str,
    ) -> Result<bool, String> {
        if anchor_msg_id.is_empty() {
            return Ok(false);
        }
        if message_exists_live(pool, key, anchor_msg_id).await? {
            return Ok(true);
        }
        let Some(record) = read_hub_topic_cache_record(pool, key).await? else {
            return Ok(false);
        };
        if record.is_archived {
            return Ok(false);
        }
        let outcome = self
            .fetch_around_dedup(
                executor,
                pool,
                client,
                hub_epoch,
                attachments_root,
                key,
                anchor_msg_id,
                12,
                8,
            )
            .await?;
        if matches!(
            outcome,
            EnsureOutcome::AnchorNotFound | EnsureOutcome::StaleRetriesExhausted
        ) {
            return Ok(false);
        }
        message_exists_live(pool, key, anchor_msg_id).await
    }

    /// Ensure SQLite holds the required remote slice for any `WindowReadIntent`.
    #[allow(clippy::too_many_arguments)]
    pub async fn ensure_window_ready(
        &self,
        executor: &HubWriteExecutor,
        pool: &SqlitePool,
        client: &HubClient,
        hub_epoch: &str,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        intent: WindowReadIntent,
    ) -> Result<EnsureOutcome, String> {
        let Some(record) = read_hub_topic_cache_record(pool, key).await? else {
            return Ok(EnsureOutcome::LocalOnly);
        };
        let remote_count = record.state.remote_count();

        match intent {
            WindowReadIntent::Around {
                anchor_id,
                before,
                after,
            } => {
                if message_exists_live(pool, key, &anchor_id).await? {
                    return Ok(EnsureOutcome::AlreadySatisfied);
                }
                self.fetch_around_dedup(
                    executor,
                    pool,
                    client,
                    hub_epoch,
                    attachments_root,
                    key,
                    &anchor_id,
                    before,
                    after,
                )
                .await
            }
            WindowReadIntent::Open {
                has_retained_members,
                pinned,
                anchor_id,
                limit,
            } => {
                if has_retained_members {
                    let follow_latest = !pinned && anchor_id.is_none();
                    return self
                        .handle_reconcile(
                            executor,
                            pool,
                            client,
                            hub_epoch,
                            attachments_root,
                            key,
                            &record,
                            follow_latest,
                            pinned,
                            anchor_id.as_deref(),
                            limit,
                        )
                        .await;
                }
                if let Some(anchor) = anchor_id {
                    if message_exists_live(pool, key, &anchor).await? {
                        return Ok(EnsureOutcome::AlreadySatisfied);
                    }
                    return self
                        .fetch_around_dedup(
                            executor,
                            pool,
                            client,
                            hub_epoch,
                            attachments_root,
                            key,
                            &anchor,
                            12,
                            8,
                        )
                        .await;
                }
                self.ensure_tail_ready(
                    executor,
                    pool,
                    client,
                    hub_epoch,
                    attachments_root,
                    key,
                    &record,
                    limit,
                )
                .await
            }
            WindowReadIntent::Latest { limit } => {
                self.ensure_tail_ready(
                    executor,
                    pool,
                    client,
                    hub_epoch,
                    attachments_root,
                    key,
                    &record,
                    limit,
                )
                .await
            }
            WindowReadIntent::Reconcile {
                follow_latest,
                pinned,
                anchor_id,
                limit,
            } => {
                self.handle_reconcile(
                    executor,
                    pool,
                    client,
                    hub_epoch,
                    attachments_root,
                    key,
                    &record,
                    follow_latest,
                    pinned,
                    anchor_id.as_deref(),
                    limit,
                )
                .await
            }
            WindowReadIntent::Older {
                before_msg_id,
                limit,
            } => {
                if remote_count <= 0 {
                    return Ok(EnsureOutcome::AlreadySatisfied);
                }
                let Some((ord_opt, ts)) =
                    lookup_live_message_cursor(pool, key, &before_msg_id).await?
                else {
                    return self
                        .fetch_latest_dedup(executor, pool, client, attachments_root, key, limit)
                        .await;
                };
                let seg_opt = ord_opt
                    .and_then(|ord| record.state.segment_containing(ord))
                    .or_else(|| record.state.tail_range().map(|r| (r, true)));
                let Some((seg, is_tail)) = seg_opt else {
                    return self
                        .fetch_latest_dedup(executor, pool, client, attachments_root, key, limit)
                        .await;
                };
                if seg.lo <= 0 {
                    return Ok(EnsureOutcome::AlreadySatisfied);
                }
                let local_before = count_local_in_segment(
                    pool,
                    key,
                    seg,
                    is_tail,
                    true,
                    ord_opt.unwrap_or(NULL_REMOTE_ORDINAL_SORT_KEY),
                    ts,
                    &before_msg_id,
                    limit,
                )
                .await?;
                if local_before >= limit {
                    return Ok(EnsureOutcome::AlreadySatisfied);
                }
                self.fetch_older_dedup(executor, pool, client, attachments_root, key, seg.lo, limit)
                    .await
            }
            WindowReadIntent::Newer {
                after_msg_id,
                limit,
            } => {
                if remote_count <= 0 {
                    return Ok(EnsureOutcome::AlreadySatisfied);
                }
                let Some((ord_opt, ts)) =
                    lookup_live_message_cursor(pool, key, &after_msg_id).await?
                else {
                    return self
                        .fetch_latest_dedup(executor, pool, client, attachments_root, key, limit)
                        .await;
                };
                let seg_opt = ord_opt
                    .and_then(|ord| record.state.segment_containing(ord))
                    .or_else(|| record.state.tail_range().map(|r| (r, true)));
                let Some((seg, is_tail)) = seg_opt else {
                    return self
                        .fetch_latest_dedup(executor, pool, client, attachments_root, key, limit)
                        .await;
                };
                if seg.hi + 1 >= remote_count {
                    return Ok(EnsureOutcome::AlreadySatisfied);
                }
                let local_after = count_local_in_segment(
                    pool,
                    key,
                    seg,
                    is_tail,
                    false,
                    ord_opt.unwrap_or(NULL_REMOTE_ORDINAL_SORT_KEY),
                    ts,
                    &after_msg_id,
                    limit,
                )
                .await?;
                if local_after >= limit {
                    return Ok(EnsureOutcome::AlreadySatisfied);
                }
                self.fetch_newer_dedup(executor, pool, client, attachments_root, key, seg.hi, limit)
                    .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_reconcile(
        &self,
        executor: &HubWriteExecutor,
        pool: &SqlitePool,
        client: &HubClient,
        hub_epoch: &str,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        record: &TopicCacheRecord,
        follow_latest: bool,
        pinned: bool,
        anchor_id: Option<&str>,
        limit: usize,
    ) -> Result<EnsureOutcome, String> {
        let effective_seq = record.state.effective_since_seq();
        // Only skip mid-history reconcile when we truly hold an `Around`-only island
        // with NO synced tail (`effective_since_seq() == None`). When `Partial.tail_seq > 0`,
        // pinned tail scrolling STILL receives edits/deletes via lightweight `since_seq`!
        if (pinned || anchor_id.is_some()) && effective_seq.is_none() {
            return Ok(EnsureOutcome::SkippedMidHistory);
        }
        if follow_latest {
            return self
                .ensure_tail_ready(
                    executor,
                    pool,
                    client,
                    hub_epoch,
                    attachments_root,
                    key,
                    record,
                    limit,
                )
                .await;
        }
        if let Some(since_seq) = effective_seq {
            if since_seq < record.remote_change_seq {
                return self
                    .fetch_since_seq_dedup(
                        executor,
                        pool,
                        client,
                        hub_epoch,
                        attachments_root,
                        key,
                        since_seq,
                        anchor_id,
                        limit,
                    )
                    .await;
            }
        }
        Ok(EnsureOutcome::AlreadySatisfied)
    }

    #[allow(clippy::too_many_arguments)]
    async fn ensure_tail_ready(
        &self,
        executor: &HubWriteExecutor,
        pool: &SqlitePool,
        client: &HubClient,
        hub_epoch: &str,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        record: &TopicCacheRecord,
        limit: usize,
    ) -> Result<EnsureOutcome, String> {
        if record.state.is_tail_up_to_date(record.remote_change_seq) {
            return Ok(EnsureOutcome::AlreadySatisfied);
        }

        let remote_count = record.state.remote_count();
        if remote_count == 0 {
            return self
                .fetch_latest_dedup(executor, pool, client, attachments_root, key, limit)
                .await;
        }

        // Use lightweight `since_seq` whenever we hold a synced tail (either `Full` OR `Partial`
        // with `tail_seq > 0`). If changes exceed the server cap, CDS returns `tooManyChanges: true`
        // and `fetch_since_seq_dedup` falls back cleanly to `Latest`.
        if let Some(since_seq) = record.state.effective_since_seq() {
            if since_seq < record.remote_change_seq && record.state.tail_range().is_some() {
                return self
                    .fetch_since_seq_dedup(
                        executor,
                        pool,
                        client,
                        hub_epoch,
                        attachments_root,
                        key,
                        since_seq,
                        None,
                        limit,
                    )
                    .await;
            }
        }

        self.fetch_latest_dedup(executor, pool, client, attachments_root, key, limit)
            .await
    }

    async fn fetch_latest_dedup(
        &self,
        executor: &HubWriteExecutor,
        pool: &SqlitePool,
        client: &HubClient,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        limit: usize,
    ) -> Result<EnsureOutcome, String> {
        let limit = limit.clamp(DEFAULT_PAGE_LIMIT, 100);
        let root_owned: Option<PathBuf> = attachments_root.map(Path::to_path_buf);
        self.flights
            .run_with_takeover(FlightKey::Latest(key.clone()), || {
                let root = root_owned.clone();
                async move {
                    fetch_paged_with_empty_retry(
                        executor,
                        pool,
                        client,
                        root.as_deref(),
                        key,
                        PagedLoopStart::Latest,
                        limit,
                    )
                    .await
                }
            })
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_older_dedup(
        &self,
        executor: &HubWriteExecutor,
        pool: &SqlitePool,
        client: &HubClient,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        before_ordinal: i64,
        limit: usize,
    ) -> Result<EnsureOutcome, String> {
        let limit = limit.clamp(DEFAULT_PAGE_LIMIT, 100);
        let root_owned: Option<PathBuf> = attachments_root.map(Path::to_path_buf);
        self.flights
            .run_with_takeover(FlightKey::Older(key.clone(), before_ordinal), || {
                let root = root_owned.clone();
                async move {
                    fetch_paged_with_empty_retry(
                        executor,
                        pool,
                        client,
                        root.as_deref(),
                        key,
                        PagedLoopStart::Older(before_ordinal),
                        limit,
                    )
                    .await
                }
            })
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_newer_dedup(
        &self,
        executor: &HubWriteExecutor,
        pool: &SqlitePool,
        client: &HubClient,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        after_ordinal: i64,
        limit: usize,
    ) -> Result<EnsureOutcome, String> {
        let limit = limit.clamp(DEFAULT_PAGE_LIMIT, 100);
        let root_owned: Option<PathBuf> = attachments_root.map(Path::to_path_buf);
        self.flights
            .run_with_takeover(FlightKey::Newer(key.clone(), after_ordinal), || {
                let root = root_owned.clone();
                async move {
                    fetch_paged_with_empty_retry(
                        executor,
                        pool,
                        client,
                        root.as_deref(),
                        key,
                        PagedLoopStart::Newer(after_ordinal),
                        limit,
                    )
                    .await
                }
            })
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_around_dedup(
        &self,
        executor: &HubWriteExecutor,
        pool: &SqlitePool,
        client: &HubClient,
        _hub_epoch: &str,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        anchor_msg_id: &str,
        before: usize,
        after: usize,
    ) -> Result<EnsureOutcome, String> {
        let root_owned: Option<PathBuf> = attachments_root.map(Path::to_path_buf);
        let anchor_owned = anchor_msg_id.to_string();
        self.flights
            .run_with_takeover(FlightKey::Around(key.clone(), anchor_owned.clone()), || {
                let root = root_owned.clone();
                let anchor = anchor_owned.clone();
                async move {
                    let gen_registry = global_destructive_gen();
                    let query = HubMessagesQuery::AroundMsgId {
                        anchor_msg_id: anchor,
                        before,
                        after,
                    };
                    for _ in 0..=MAX_STALE_GEN_RETRIES {
                        let expected_gen = gen_registry.snapshot(key);
                        let resp = match client.topic_messages(key, &query).await {
                            Ok(r) => r,
                            Err(HubClientError::NotFound(_)) => {
                                return Ok(EnsureOutcome::AnchorNotFound)
                            }
                            Err(err) => return Err(err.to_string()),
                        };
                        match apply_topic_messages_page(
                            executor,
                            pool,
                            root.as_deref(),
                            key,
                            PageApplyMode::Around,
                            &resp,
                            Some(expected_gen),
                            gen_registry,
                        )
                        .await?
                        {
                            PageApplyOutcome::Applied {
                                written_messages,
                                history_reset,
                                ..
                            } => {
                                return Ok(EnsureOutcome::Fetched {
                                    pages: 1,
                                    written_messages,
                                    history_reset,
                                });
                            }
                            PageApplyOutcome::SkippedStaleOrShielded => {
                                return Ok(EnsureOutcome::AlreadySatisfied);
                            }
                            PageApplyOutcome::ResetAndFallback { .. } => {
                                return fetch_paged_with_empty_retry(
                                    executor,
                                    pool,
                                    client,
                                    root.as_deref(),
                                    key,
                                    PagedLoopStart::Latest,
                                    DEFAULT_PAGE_LIMIT,
                                )
                                .await;
                            }
                            PageApplyOutcome::StaleGen => continue,
                        }
                    }
                    Ok(EnsureOutcome::StaleRetriesExhausted)
                }
            })
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_since_seq_dedup(
        &self,
        executor: &HubWriteExecutor,
        pool: &SqlitePool,
        client: &HubClient,
        hub_epoch: &str,
        attachments_root: Option<&Path>,
        key: &TopicKey,
        since_seq: i64,
        anchor_id: Option<&str>,
        limit: usize,
    ) -> Result<EnsureOutcome, String> {
        let limit = limit.clamp(DEFAULT_PAGE_LIMIT, 100);
        let root_owned: Option<PathBuf> = attachments_root.map(Path::to_path_buf);
        let anchor_owned = anchor_id.map(str::to_owned);
        let epoch_owned = hub_epoch.to_string();

        self.flights
            .run_with_takeover(FlightKey::SinceSeq(key.clone(), since_seq), || {
                let root = root_owned.clone();
                let anchor = anchor_owned.clone();
                let epoch = epoch_owned.clone();
                async move {
                    let gen_registry = global_destructive_gen();
                    let query = HubMessagesQuery::SinceSeq {
                        since_seq,
                        hub_epoch: epoch,
                        limit,
                    };
                    for _ in 0..=MAX_STALE_GEN_RETRIES {
                        let expected_gen = gen_registry.snapshot(key);
                        let resp = client
                            .topic_messages(key, &query)
                            .await
                            .map_err(|e| e.to_string())?;
                        match apply_topic_messages_page(
                            executor,
                            pool,
                            root.as_deref(),
                            key,
                            PageApplyMode::SinceSeq,
                            &resp,
                            Some(expected_gen),
                            gen_registry,
                        )
                        .await?
                        {
                            PageApplyOutcome::Applied {
                                written_messages,
                                history_reset,
                                ..
                            } => {
                                return Ok(EnsureOutcome::Fetched {
                                    pages: 1,
                                    written_messages,
                                    history_reset,
                                });
                            }
                            PageApplyOutcome::SkippedStaleOrShielded => {
                                return Ok(EnsureOutcome::AlreadySatisfied);
                            }
                            PageApplyOutcome::ResetAndFallback { history_reset } => {
                                if history_reset {
                                    if let Some(anchor_id) = anchor.as_deref() {
                                        let around_gen = gen_registry.snapshot(key);
                                        match client
                                            .topic_messages(
                                                key,
                                                &HubMessagesQuery::AroundMsgId {
                                                    anchor_msg_id: anchor_id.to_string(),
                                                    before: 12,
                                                    after: 8,
                                                },
                                            )
                                            .await
                                        {
                                            Ok(around_resp) => {
                                                if let PageApplyOutcome::Applied {
                                                    written_messages,
                                                    ..
                                                } = apply_topic_messages_page(
                                                    executor,
                                                    pool,
                                                    root.as_deref(),
                                                    key,
                                                    PageApplyMode::Around,
                                                    &around_resp,
                                                    Some(around_gen),
                                                    gen_registry,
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
                                }
                                let mut latest = fetch_paged_with_empty_retry(
                                    executor,
                                    pool,
                                    client,
                                    root.as_deref(),
                                    key,
                                    PagedLoopStart::Latest,
                                    limit,
                                )
                                .await?;
                                if history_reset {
                                    if let EnsureOutcome::Fetched {
                                        ref mut history_reset,
                                        ..
                                    } = latest
                                    {
                                        *history_reset = true;
                                    }
                                }
                                return Ok(latest);
                            }
                            PageApplyOutcome::StaleGen => continue,
                        }
                    }
                    Ok(EnsureOutcome::StaleRetriesExhausted)
                }
            })
            .await
    }
}

// ============================================================================
// Single Parameterized Empty-Filter Retry Loop (Latest / Older / Newer)
// ============================================================================

#[derive(Debug, Clone, Copy)]
enum PagedLoopStart {
    Latest,
    Older(i64),
    Newer(i64),
}

async fn fetch_paged_with_empty_retry(
    executor: &HubWriteExecutor,
    pool: &SqlitePool,
    client: &HubClient,
    attachments_root: Option<&Path>,
    key: &TopicKey,
    start: PagedLoopStart,
    limit: usize,
) -> Result<EnsureOutcome, String> {
    let gen_registry = global_destructive_gen();
    let mut step = start;
    let mut pages = 0usize;
    let mut total_written = 0usize;
    let mut any_history_reset = false;
    let mut stale_retries = 0usize;

    for _ in 0..=MAX_EMPTY_FILTER_PAGES {
        let (query, apply_mode) = match step {
            PagedLoopStart::Latest => (HubMessagesQuery::Latest { limit }, PageApplyMode::Latest),
            PagedLoopStart::Older(before) => {
                if before <= 0 {
                    break;
                }
                (
                    HubMessagesQuery::BeforeOrdinal {
                        before_ordinal: before,
                        limit,
                    },
                    PageApplyMode::Older,
                )
            }
            PagedLoopStart::Newer(after) => (
                HubMessagesQuery::AfterOrdinal {
                    after_ordinal: after,
                    limit,
                },
                PageApplyMode::Newer,
            ),
        };

        let expected_gen = gen_registry.snapshot(key);
        let resp = client
            .topic_messages(key, &query)
            .await
            .map_err(|e| e.to_string())?;
        pages += 1;

        match apply_topic_messages_page(
            executor,
            pool,
            attachments_root,
            key,
            apply_mode,
            &resp,
            Some(expected_gen),
            gen_registry,
        )
        .await?
        {
            PageApplyOutcome::Applied {
                written_messages,
                history_reset,
                ..
            } => {
                total_written += written_messages;
                any_history_reset |= history_reset;
            }
            PageApplyOutcome::SkippedStaleOrShielded => {
                break;
            }
            PageApplyOutcome::ResetAndFallback { history_reset } => {
                // Older/Newer hit a history reset -> immediately restart from Latest cleanly.
                any_history_reset |= history_reset;
                if matches!(step, PagedLoopStart::Latest) {
                    break;
                }
                step = PagedLoopStart::Latest;
                continue;
            }
            PageApplyOutcome::StaleGen => {
                stale_retries += 1;
                if stale_retries <= MAX_STALE_GEN_RETRIES {
                    continue;
                }
                return Ok(EnsureOutcome::StaleRetriesExhausted);
            }
        }

        if !resp.messages.is_empty() {
            break;
        }

        // Bounded continuation when server visibility filtering returned an empty visible slice.
        step = match step {
            PagedLoopStart::Latest => match resp.range_start {
                Some(rs) if rs > 0 => PagedLoopStart::Older(rs),
                _ => break,
            },
            PagedLoopStart::Older(prev_before) => match resp.range_start {
                Some(rs) if rs > 0 && rs < prev_before => PagedLoopStart::Older(rs),
                _ => break,
            },
            PagedLoopStart::Newer(prev_after) => match resp.range_end {
                Some(re) if re + 1 < resp.remote_msg_count && re > prev_after => {
                    PagedLoopStart::Newer(re)
                }
                _ => break,
            },
        };
    }

    Ok(EnsureOutcome::Fetched {
        pages,
        written_messages: total_written,
        history_reset: any_history_reset,
    })
}

// ============================================================================
// Read-Only SQLite Helpers
// ============================================================================

async fn message_exists_live(
    pool: &SqlitePool,
    key: &TopicKey,
    msg_id: &str,
) -> Result<bool, String> {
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
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())
}

async fn lookup_live_message_cursor(
    pool: &SqlitePool,
    key: &TopicKey,
    msg_id: &str,
) -> Result<Option<(Option<i64>, i64)>, String> {
    sqlx::query_as(
        "SELECT remote_ordinal, timestamp FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?
           AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .bind(msg_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
async fn count_local_in_segment(
    pool: &SqlitePool,
    key: &TopicKey,
    seg: OrdinalRange,
    include_local: bool,
    older: bool,
    cursor_ord: i64,
    cursor_ts: i64,
    cursor_id: &str,
    limit: usize,
) -> Result<usize, String> {
    // Expressed purely over `COALESCE(remote_ordinal, 9223372036854775807)` so SQLite
    // satisfies the count strictly via `USING COVERING INDEX idx_messages_window_order`.
    let clamp_clause = if include_local {
        "COALESCE(remote_ordinal, 9223372036854775807) >= ? AND (COALESCE(remote_ordinal, 9223372036854775807) <= ? OR COALESCE(remote_ordinal, 9223372036854775807) = 9223372036854775807)"
    } else {
        "COALESCE(remote_ordinal, 9223372036854775807) BETWEEN ? AND ?"
    };
    let (cmp, order) = if older {
        (
            "<",
            "ORDER BY COALESCE(remote_ordinal, 9223372036854775807) DESC, timestamp DESC, msg_id DESC",
        )
    } else {
        (
            ">",
            "ORDER BY COALESCE(remote_ordinal, 9223372036854775807) ASC, timestamp ASC, msg_id ASC",
        )
    };
    let sql = format!(
        "SELECT COUNT(*) FROM (
             SELECT 1 FROM messages
             WHERE owner_type = ? AND owner_id = ? AND topic_id = ?
               AND deleted_at IS NULL
               AND {clamp_clause}
               AND (COALESCE(remote_ordinal, 9223372036854775807), timestamp, msg_id) {cmp} (?, ?, ?)
             {order}
             LIMIT ?
         )"
    );
    let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(&key.owner_type)
        .bind(&key.owner_id)
        .bind(&key.topic_id)
        .bind(seg.lo)
        .bind(seg.hi)
        .bind(cursor_ord)
        .bind(cursor_ts)
        .bind(cursor_id)
        .bind(limit as i64)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(usize::try_from(count).unwrap_or(0))
}
