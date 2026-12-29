use super::{
    chat_focus::Navigation,
    chat_manager::ChatMessage,
    message_service::{
        history_attachment_rows, history_live_reference_rows, project_history_rows,
        NULL_REMOTE_ORDINAL_SORT_KEY, ROW_SELECT,
    },
    topic_types::{resolve_topic_activity_updated_at, TopicKey},
    voice_service::VoiceCallState,
};
use crate::vcp_modules::db_manager::DbState;
use crate::vcp_modules::hub::types::{parse_loaded_ranges, segment_containing, LoadedRange};
use crate::vcp_modules::hub::{ActiveTopicView, HubConnectionManager, WindowEnsureMode};
use crate::vcp_modules::infra::file_manager;
use serde::{Deserialize, Serialize};
use sqlx::{sqlite::SqliteRow, FromRow, QueryBuilder, Row, Sqlite, SqliteConnection, SqlitePool};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tauri::{AppHandle, Manager};

const CAPACITY: usize = 500;
const BEFORE_ANCHOR: usize = 12;
const AFTER_ANCHOR: usize = 8;

#[derive(Clone, FromRow)]
struct Member {
    id: String,
    timestamp: i64,
    remote_ordinal: Option<i64>,
    content_hash: String,
    finish_reason: Option<String>,
    updated_at: i64,
}

impl Member {
    #[inline]
    fn sort_key(&self) -> (i64, i64, &str) {
        (
            self.remote_ordinal.unwrap_or(NULL_REMOTE_ORDINAL_SORT_KEY),
            self.timestamp,
            self.id.as_str(),
        )
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct WindowId {
    key: TopicKey,
    focus_revision: u64,
    window_revision: u64,
}

pub(super) struct RetainedWindow {
    id: WindowId,
    members: Vec<Member>,
    pinned: bool,
    anchor: Option<String>,
}

/// Only the accepted window's bounded membership survives a WebView reset. No
/// message body, stream buffer or database transaction lives in this state.
#[derive(Default)]
pub(super) struct WindowReads {
    ticket: u64,
    window: Option<Arc<RetainedWindow>>,
}

pub(super) type StartedRead = (u64, Option<Arc<RetainedWindow>>, Option<String>);

impl Navigation {
    fn window_anchor(&self, document: u64, id: &WindowId) -> Result<Option<String>, String> {
        let focus = self
            .current_document_focus(document)
            .map_err(|_| "stale_window".to_string())?;
        if !focus.target.matches_topic(&id.key)
            || focus.focus_revision != id.focus_revision
            || focus.window_revision != id.window_revision
        {
            return Err("stale_window".into());
        }
        Ok(focus.anchor_id)
    }

    pub(super) fn start_window_read(
        &mut self,
        document: u64,
        id: &WindowId,
    ) -> Result<StartedRead, String> {
        let anchor = self.window_anchor(document, id)?;
        let reads = &mut self.window_reads;
        reads.ticket += 1;
        Ok((
            reads.ticket,
            reads.window.as_ref().filter(|w| w.id == *id).cloned(),
            anchor,
        ))
    }

    pub(super) fn finish_window_read(
        &mut self,
        document: u64,
        ticket: u64,
        window: &Arc<RetainedWindow>,
    ) -> Result<Option<Arc<RetainedWindow>>, String> {
        if self.window_reads.ticket != ticket {
            return Err("stale_window".into());
        }
        self.window_anchor(document, &window.id)?;
        Ok(self.window_reads.window.replace(window.clone()))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownWindowRow {
    id: String,
    content_hash: Option<String>,
    finish_reason: Option<String>,
    updated_at: Option<i64>,
    #[serde(default)]
    remote_ordinal: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatWindowProjection {
    member_ids: Vec<String>,
    messages: Vec<ChatMessage>,
    #[serde(rename = "hasMoreOlder")]
    has_older: bool,
    #[serde(rename = "hasMoreNewer")]
    has_newer: bool,
    offline_gap_before: bool,
    pinned: bool,
    anchor_id: Option<String>,
    anchor_removed: bool,
    replacement_anchor_id: Option<String>,
    topic_activity: WindowActivity,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WindowActivity {
    msg_count: i64,
    updated_at: i64,
    unread: bool,
    unread_count: i64,
}

#[derive(Clone, Copy, Debug)]
enum SegmentClamp {
    Range {
        range: LoadedRange,
        include_local: bool,
    },
    LocalOnly,
}

enum Selection<'a> {
    Latest,
    AtOrBefore(i64, i64, &'a str),
    Before(i64, i64, &'a str),
    After(i64, i64, &'a str),
    From(i64, i64, &'a str),
    Ids(Vec<&'a str>),
}

async fn select_members(
    conn: &mut SqliteConnection,
    key: &TopicKey,
    clamp: Option<SegmentClamp>,
    selection: Selection<'_>,
    limit: usize,
) -> Result<Vec<Member>, sqlx::Error> {
    let mut q = QueryBuilder::<Sqlite>::new(
        "SELECT msg_id AS id, timestamp, remote_ordinal, content_hash, finish_reason, updated_at FROM messages WHERE owner_type = ",
    );
    q.push_bind(&key.owner_type)
        .push(" AND owner_id = ")
        .push_bind(&key.owner_id)
        .push(" AND topic_id = ")
        .push_bind(&key.topic_id)
        .push(" AND deleted_at IS NULL");
    if let Some(seg) = clamp {
        match seg {
            SegmentClamp::Range {
                range,
                include_local: true,
            } => {
                q.push(" AND ((remote_ordinal BETWEEN ")
                    .push_bind(range.lo())
                    .push(" AND ")
                    .push_bind(range.hi())
                    .push(") OR (sync_origin = 'local' AND remote_ordinal IS NULL))");
            }
            SegmentClamp::Range {
                range,
                include_local: false,
            } => {
                q.push(" AND (remote_ordinal BETWEEN ")
                    .push_bind(range.lo())
                    .push(" AND ")
                    .push_bind(range.hi())
                    .push(")");
            }
            SegmentClamp::LocalOnly => {
                q.push(" AND (sync_origin = 'local' AND remote_ordinal IS NULL)");
            }
        }
    }
    let ascending = matches!(selection, Selection::After(..));
    let range = match selection {
        Selection::Latest => None,
        Selection::Ids(ids) => {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            q.push(" AND msg_id IN (");
            let mut list = q.separated(",");
            for id in ids {
                list.push_bind(id);
            }
            list.push_unseparated(")");
            None
        }
        Selection::AtOrBefore(ord, ts, id) => Some(("<=", ord, ts, id)),
        Selection::Before(ord, ts, id) => Some(("<", ord, ts, id)),
        Selection::After(ord, ts, id) => Some((">", ord, ts, id)),
        Selection::From(ord, ts, id) => Some((">=", ord, ts, id)),
    };
    if let Some((op, ord, ts, id)) = range {
        q.push(" AND (COALESCE(remote_ordinal, 9223372036854775807), timestamp, msg_id) ")
            .push(op)
            .push(" (")
            .push_bind(ord)
            .push(",")
            .push_bind(ts)
            .push(",")
            .push_bind(id)
            .push(")");
    }
    q.push(if ascending {
        " ORDER BY COALESCE(remote_ordinal, 9223372036854775807), timestamp, msg_id"
    } else {
        " ORDER BY COALESCE(remote_ordinal, 9223372036854775807) DESC, timestamp DESC, msg_id DESC"
    })
    .push(" LIMIT ")
    .push_bind(limit as i64);
    let mut members: Vec<Member> = q.build_query_as().fetch_all(conn).await?;
    if !ascending {
        members.reverse();
    }
    Ok(members)
}

async fn lookup_message_cursor(
    conn: &mut SqliteConnection,
    key: &TopicKey,
    msg_id: &str,
) -> Result<Option<(Option<i64>, i64, Option<i64>)>, String> {
    sqlx::query_as(
        "SELECT remote_ordinal, timestamp, deleted_at FROM messages
         WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND msg_id = ?",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .bind(msg_id)
    .fetch_optional(conn)
    .await
    .map_err(|e| e.to_string())
}

struct WindowData {
    members: Vec<Member>,
    pinned: bool,
    anchor: Option<String>,
    has_older: bool,
    has_newer: bool,
    offline_gap_before: bool,
    anchor_removed: bool,
    replacement_anchor_id: Option<String>,
    activity: WindowActivity,
}

#[derive(Deserialize)]
pub struct WindowCursor {
    timestamp: i64,
    id: String,
}

#[derive(Clone, Copy)]
enum WindowRead<'a> {
    Open,
    Older { pin: bool, before: &'a WindowCursor },
    Newer { after: &'a WindowCursor },
    Around { anchor_id: &'a str },
    Latest,
    Reconcile { follow_latest: bool },
}

/// Returns the last cached range ONLY if it represents an actual synced tail
/// (either reaches `remote_msg_count - 1` or `last_synced_seq > 0`, matching
/// `message_service.rs::resolve_context_segment_clamp`). An `Around`-only
/// mid-history island (`last_synced_seq == 0 && hi + 1 < remote_count`) returns `None`.
fn synced_tail_range(
    loaded_ranges: &[LoadedRange],
    remote_msg_count: Option<i64>,
    last_synced_seq: i64,
) -> Option<LoadedRange> {
    let tail = loaded_ranges.last().copied()?;
    let remote_count = remote_msg_count.unwrap_or(0).max(0);
    (remote_count <= 0 || tail.hi() + 1 >= remote_count || last_synced_seq > 0).then_some(tail)
}

fn make_range_clamp(
    range: LoadedRange,
    loaded_ranges: &[LoadedRange],
    remote_msg_count: Option<i64>,
    last_synced_seq: i64,
) -> SegmentClamp {
    let include_local =
        synced_tail_range(loaded_ranges, remote_msg_count, last_synced_seq) == Some(range);
    SegmentClamp::Range {
        range,
        include_local,
    }
}

async fn select_window(
    conn: &mut SqliteConnection,
    key: &TopicKey,
    previous: Option<&RetainedWindow>,
    anchor_id: Option<&str>,
    read: WindowRead<'_>,
    limit: usize,
    hub_online: bool,
) -> Result<WindowData, String> {
    let row = sqlx::query(
        "SELECT msg_count, updated_at, last_message_updated_at, created_at, unread, unread_count,
                remote_msg_count, loaded_ranges_json, last_synced_seq
         FROM topics
         WHERE owner_type=? AND owner_id=? AND topic_id=? AND deleted_at IS NULL",
    )
    .bind(&key.owner_type)
    .bind(&key.owner_id)
    .bind(&key.topic_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(|e| e.to_string())?
    .ok_or("stale_window")?;
    let activity = WindowActivity {
        msg_count: row.get("msg_count"),
        updated_at: resolve_topic_activity_updated_at(
            row.get("updated_at"),
            row.get("last_message_updated_at"),
            row.get("created_at"),
        ),
        unread: row.get("unread"),
        unread_count: row.get("unread_count"),
    };
    let remote_msg_count: Option<i64> = row.try_get("remote_msg_count").ok().flatten();
    let loaded_ranges_json: String = row
        .try_get::<String, _>("loaded_ranges_json")
        .unwrap_or_else(|_| "[]".to_string());
    let last_synced_seq: i64 = row.try_get("last_synced_seq").unwrap_or(0);
    let loaded_ranges = parse_loaded_ranges(&loaded_ranges_json);
    let is_hub_topic = remote_msg_count.is_some();

    let mut effective_anchor: Option<String> = match read {
        WindowRead::Around { anchor_id } => Some(anchor_id.to_owned()),
        WindowRead::Latest => None,
        _ => match previous {
            Some(prev) => prev.anchor.clone(),
            None => anchor_id.map(str::to_owned),
        },
    };
    let anchor: Option<(Option<i64>, i64, Option<i64>)> =
        if let Some(id) = effective_anchor.as_deref() {
            lookup_message_cursor(&mut *conn, key, id).await?
        } else {
            None
        };
    let is_around = matches!(read, WindowRead::Around { .. });
    let is_latest = matches!(read, WindowRead::Latest);
    if is_around && !matches!(anchor, Some((_, _, None))) {
        return Err("message_missing".into());
    }
    let anchor_removed = effective_anchor.is_some() && !matches!(anchor, Some((_, _, None)));
    let older = matches!(read, WindowRead::Older { .. });
    let is_newer = matches!(read, WindowRead::Newer { .. });
    let follow_latest = matches!(
        read,
        WindowRead::Reconcile {
            follow_latest: true
        }
    );
    let mut pinned = if is_latest {
        false
    } else if is_around {
        true
    } else {
        effective_anchor.is_some()
            || previous.is_some_and(|p| p.pinned)
            || matches!(read, WindowRead::Older { pin: true, .. })
    };

    // Always resolve Older/Newer cursors from SQLite in the current read transaction
    // (never trust cached remote_ordinal/timestamp from `previous.members`).
    let older_cursor_row = match read {
        WindowRead::Older { before, .. } => lookup_message_cursor(&mut *conn, key, &before.id).await?,
        _ => None,
    };
    let newer_cursor_row = match read {
        WindowRead::Newer { after } => lookup_message_cursor(&mut *conn, key, &after.id).await?,
        _ => None,
    };

    // For Hub topics, if the cursor row vanished (e.g. after `historyReset`),
    // immediately fall back to `Selection::Latest` instead of comparing against i64::MAX.
    let stale_paging_cursor = is_hub_topic
        && ((older && older_cursor_row.is_none()) || (is_newer && newer_cursor_row.is_none()));

    let prev_existing_unclamped = if !is_latest && !is_around && !stale_paging_cursor {
        if let Some(prev) = previous {
            select_members(
                conn,
                key,
                None,
                Selection::Ids(prev.members.iter().map(|m| m.id.as_str()).collect()),
                CAPACITY,
            )
            .await
            .map_err(|e| e.to_string())?
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    let tail_clamp = if !is_hub_topic || loaded_ranges.is_empty() {
        None
    } else if let Some(tail) = synced_tail_range(&loaded_ranges, remote_msg_count, last_synced_seq) {
        Some(SegmentClamp::Range {
            range: tail,
            include_local: true,
        })
    } else {
        // Topic only has mid-history search islands (`last_synced_seq == 0` and tail not reached):
        // unanchored tail view must stay LocalOnly so `'local'` rows never glue onto a mid-history island.
        Some(SegmentClamp::LocalOnly)
    };

    let mut active_clamp = if !is_hub_topic || loaded_ranges.is_empty() {
        None
    } else if is_latest || stale_paging_cursor {
        tail_clamp
    } else {
        let seg_ord = match read {
            WindowRead::Around { .. } => anchor.and_then(|(ord, _, _)| ord),
            WindowRead::Older { .. } => older_cursor_row.and_then(|(ord, _, _)| ord),
            WindowRead::Newer { .. } => newer_cursor_row.and_then(|(ord, _, _)| ord),
            WindowRead::Open | WindowRead::Reconcile { .. } => {
                if pinned || effective_anchor.is_some() {
                    anchor.and_then(|(ord, _, _)| ord).or_else(|| {
                        prev_existing_unclamped
                            .iter()
                            .find_map(|m| m.remote_ordinal)
                    })
                } else {
                    None
                }
            }
            WindowRead::Latest => None,
        };
        if let Some(seg) = seg_ord.and_then(|ord| segment_containing(&loaded_ranges, ord)) {
            Some(make_range_clamp(
                seg,
                &loaded_ranges,
                remote_msg_count,
                last_synced_seq,
            ))
        } else {
            tail_clamp
        }
    };

    let mut members = if is_latest || stale_paging_cursor {
        pinned = false;
        effective_anchor = None;
        active_clamp = tail_clamp;
        select_members(conn, key, active_clamp, Selection::Latest, limit)
            .await
            .map_err(|e| e.to_string())?
    } else if is_around {
        if let (Some(id), Some((ord, ts, _))) = (effective_anchor.as_deref(), anchor) {
            let sort_ord = ord.unwrap_or(NULL_REMOTE_ORDINAL_SORT_KEY);
            let mut left = select_members(
                conn,
                key,
                active_clamp,
                Selection::AtOrBefore(sort_ord, ts, id),
                BEFORE_ANCHOR + 1,
            )
            .await
            .map_err(|e| e.to_string())?;
            left.extend(
                select_members(
                    conn,
                    key,
                    active_clamp,
                    Selection::After(sort_ord, ts, id),
                    AFTER_ANCHOR,
                )
                .await
                .map_err(|e| e.to_string())?,
            );
            left
        } else {
            Vec::new()
        }
    } else if let Some(prev) = previous {
        let existing = if active_clamp.is_some() {
            select_members(
                conn,
                key,
                active_clamp,
                Selection::Ids(prev.members.iter().map(|m| m.id.as_str()).collect()),
                CAPACITY,
            )
            .await
            .map_err(|e| e.to_string())?
        } else {
            prev_existing_unclamped
        };
        if pinned || older || is_newer {
            if pinned && existing.is_empty() && !older && !is_newer {
                // Pinned page was completely purged (e.g. historyReset): fall back to Latest
                // so the user never gets stuck on a blank screen.
                pinned = false;
                effective_anchor = None;
                active_clamp = tail_clamp;
                select_members(conn, key, active_clamp, Selection::Latest, limit)
                    .await
                    .map_err(|e| e.to_string())?
            } else {
                existing
            }
        } else {
            // Reconcile::From uses current SQLite `existing`, never stale `previous.members`.
            // On Hub topics, pick the first row with `remote_ordinal.is_some()` or fall back
            // to `Selection::Latest` so `>= i64::MAX` never masks restored `'hub'` rows.
            let from_row = if is_hub_topic {
                existing.iter().find(|m| m.remote_ordinal.is_some())
            } else {
                existing.first()
            };
            let range = match from_row {
                Some(first) => Selection::From(
                    first.remote_ordinal.unwrap_or(NULL_REMOTE_ORDINAL_SORT_KEY),
                    first.timestamp,
                    &first.id,
                ),
                None => Selection::Latest,
            };
            let mut candidates = select_members(conn, key, active_clamp, range, CAPACITY + 1)
                .await
                .map_err(|e| e.to_string())?;
            if candidates.len() > CAPACITY {
                candidates.remove(0);
                let ids: HashSet<_> = existing.iter().map(|m| m.id.as_str()).collect();
                if !follow_latest || !candidates.iter().any(|m| ids.contains(m.id.as_str())) {
                    pinned = true;
                    candidates = existing;
                }
            }
            candidates
        }
    } else if let Some(id) = effective_anchor.as_deref() {
        if let Some((ord, ts, _)) = anchor {
            let sort_ord = ord.unwrap_or(NULL_REMOTE_ORDINAL_SORT_KEY);
            let mut left = select_members(
                conn,
                key,
                active_clamp,
                Selection::AtOrBefore(sort_ord, ts, id),
                BEFORE_ANCHOR + 1,
            )
            .await
            .map_err(|e| e.to_string())?;
            left.extend(
                select_members(
                    conn,
                    key,
                    active_clamp,
                    Selection::After(sort_ord, ts, id),
                    AFTER_ANCHOR,
                )
                .await
                .map_err(|e| e.to_string())?,
            );
            left
        } else {
            // Anchor disappeared (e.g. historyReset before open); fall back to Latest.
            pinned = false;
            effective_anchor = None;
            active_clamp = tail_clamp;
            select_members(conn, key, active_clamp, Selection::Latest, limit)
                .await
                .map_err(|e| e.to_string())?
        }
    } else {
        select_members(conn, key, active_clamp, Selection::Latest, limit)
            .await
            .map_err(|e| e.to_string())?
    };

    if !stale_paging_cursor {
        if let WindowRead::Older { before, .. } = read {
            let (ord, ts) = match older_cursor_row {
                Some((ord, ts, _)) => (ord.unwrap_or(NULL_REMOTE_ORDINAL_SORT_KEY), ts),
                None => (NULL_REMOTE_ORDINAL_SORT_KEY, before.timestamp),
            };
            let mut page = select_members(
                conn,
                key,
                active_clamp,
                Selection::Before(ord, ts, &before.id),
                limit,
            )
            .await
            .map_err(|e| e.to_string())?;
            page.append(&mut members);
            page.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
            page.dedup_by(|a, b| a.id == b.id);
            if page.len() > CAPACITY {
                page.truncate(CAPACITY);
                pinned = true;
            }
            members = page;
        }
        if let WindowRead::Newer { after } = read {
            let (ord, ts) = match newer_cursor_row {
                Some((ord, ts, _)) => (ord.unwrap_or(NULL_REMOTE_ORDINAL_SORT_KEY), ts),
                None => (NULL_REMOTE_ORDINAL_SORT_KEY, after.timestamp),
            };
            let mut page = select_members(
                conn,
                key,
                active_clamp,
                Selection::After(ord, ts, &after.id),
                limit,
            )
            .await
            .map_err(|e| e.to_string())?;
            members.append(&mut page);
            members.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
            members.dedup_by(|a, b| a.id == b.id);
            if members.len() > CAPACITY {
                let excess = members.len() - CAPACITY;
                members.drain(..excess);
            }
        }
    }

    let anchor_cursor = effective_anchor.as_deref().zip(anchor).map(
        |(id, (ord, ts, _))| (ord.unwrap_or(NULL_REMOTE_ORDINAL_SORT_KEY), ts, id),
    );
    let before_key = members
        .first()
        .map(Member::sort_key)
        .or(anchor_cursor);
    let after_key = members
        .last()
        .map(Member::sort_key)
        .or(anchor_cursor);
    let local_has_older = if let Some((ord, ts, id)) = before_key {
        !select_members(conn, key, active_clamp, Selection::Before(ord, ts, id), 1)
            .await
            .map_err(|e| e.to_string())?
            .is_empty()
    } else {
        false
    };
    let local_has_newer = if let Some((ord, ts, id)) = after_key {
        !select_members(conn, key, active_clamp, Selection::After(ord, ts, id), 1)
            .await
            .map_err(|e| e.to_string())?
            .is_empty()
    } else {
        members.is_empty()
            && !select_members(conn, key, active_clamp, Selection::Latest, 1)
                .await
                .map_err(|e| e.to_string())?
                .is_empty()
    };

    let (has_older, has_newer, offline_gap_before) = match (active_clamp, remote_msg_count) {
        (Some(SegmentClamp::Range { range, .. }), Some(remote_count)) if remote_count > 0 => {
            let remote_has_older = range.lo() > 0;
            let remote_has_newer = range.hi() + 1 < remote_count;
            if hub_online {
                (
                    local_has_older || remote_has_older,
                    local_has_newer || remote_has_newer,
                    false,
                )
            } else {
                (local_has_older, local_has_newer, remote_has_older)
            }
        }
        (Some(SegmentClamp::LocalOnly) | None, Some(remote_count)) if remote_count > 0 => {
            if hub_online {
                (true, local_has_newer, false)
            } else {
                (local_has_older, local_has_newer, true)
            }
        }
        _ => (local_has_older, local_has_newer, false),
    };

    let at_true_tail = match (active_clamp, remote_msg_count) {
        (Some(SegmentClamp::Range { range, .. }), Some(remote_count)) if remote_count > 0 => {
            range.hi() + 1 >= remote_count
        }
        _ => true,
    };
    if is_newer && !has_newer && at_true_tail {
        pinned = false;
        effective_anchor = None;
    }

    let replacement_anchor_id = if anchor_removed {
        effective_anchor.as_deref().and_then(|id| {
            if let Some((ord, ts, _)) = anchor {
                let target_key = (ord.unwrap_or(NULL_REMOTE_ORDINAL_SORT_KEY), ts, id);
                members
                    .iter()
                    .find(|m| m.sort_key() > target_key)
                    .or_else(|| members.last())
                    .map(|m| m.id.clone())
            } else {
                members.last().map(|m| m.id.clone())
            }
        })
    } else {
        None
    };

    Ok(WindowData {
        members,
        pinned,
        anchor: effective_anchor,
        has_older,
        has_newer,
        offline_gap_before,
        anchor_removed,
        replacement_anchor_id,
        activity,
    })
}

async fn changed_rows(
    conn: &mut SqliteConnection,
    key: &TopicKey,
    members: &[Member],
    known: &[KnownWindowRow],
) -> Result<(Vec<SqliteRow>, Vec<SqliteRow>, Vec<SqliteRow>), String> {
    let known: HashMap<_, _> = known.iter().map(|k| (k.id.as_str(), k)).collect();
    let ids: Vec<_> = members
        .iter()
        .filter(|m| {
            !known.get(m.id.as_str()).is_some_and(|k| {
                k.content_hash.as_deref() == Some(m.content_hash.as_str())
                    && k.finish_reason == m.finish_reason
                    && k.updated_at == Some(m.updated_at)
                    && k.remote_ordinal == m.remote_ordinal
            })
        })
        .map(|m| m.id.as_str())
        .collect();
    if ids.is_empty() {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    }
    let mut q = QueryBuilder::<Sqlite>::new(ROW_SELECT);
    q.push(" WHERE m.owner_type=")
        .push_bind(&key.owner_type)
        .push(" AND m.owner_id=")
        .push_bind(&key.owner_id)
        .push(" AND m.topic_id=")
        .push_bind(&key.topic_id)
        .push(" AND m.deleted_at IS NULL AND m.msg_id IN (");
    let mut list = q.separated(",");
    for &id in &ids {
        list.push_bind(id);
    }
    list.push_unseparated(
        ") ORDER BY COALESCE(m.remote_ordinal, 9223372036854775807), m.timestamp, m.msg_id",
    );
    let rows = q
        .build()
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
    let attachments = history_attachment_rows(&mut *conn, key, &ids, false).await?;
    let live_refs = history_live_reference_rows(&mut *conn, key, &ids).await?;
    Ok((rows, attachments, live_refs))
}

async fn build_hub_ensure_mode(
    pool: &SqlitePool,
    key: &TopicKey,
    retained: Option<&RetainedWindow>,
    anchor_id: Option<&str>,
    read: WindowRead<'_>,
    limit: usize,
) -> Option<WindowEnsureMode> {
    match read {
        WindowRead::Open => {
            if let Some(prev) = retained {
                if prev.members.is_empty() {
                    Some(WindowEnsureMode::Open {
                        anchor_id: prev.anchor.clone().or_else(|| anchor_id.map(str::to_owned)),
                        limit,
                    })
                } else {
                    Some(WindowEnsureMode::Reconcile {
                        follow_latest: !prev.pinned && prev.anchor.is_none(),
                        pinned: prev.pinned,
                        anchor_id: prev.anchor.clone(),
                        limit,
                    })
                }
            } else {
                Some(WindowEnsureMode::Open {
                    anchor_id: anchor_id.map(str::to_owned),
                    limit,
                })
            }
        }
        WindowRead::Latest => Some(WindowEnsureMode::Latest { limit }),
        WindowRead::Around { anchor_id } => Some(WindowEnsureMode::Around {
            anchor_id: anchor_id.to_owned(),
            before: BEFORE_ANCHOR,
            after: AFTER_ANCHOR,
        }),
        WindowRead::Reconcile { follow_latest } => Some(WindowEnsureMode::Reconcile {
            follow_latest,
            pinned: retained.is_some_and(|p| p.pinned),
            anchor_id: retained
                .and_then(|p| p.anchor.clone())
                .or_else(|| anchor_id.map(str::to_owned)),
            limit,
        }),
        WindowRead::Older { before, .. } => {
            let mut conn = pool.acquire().await.ok()?;
            let topic_row = sqlx::query(
                "SELECT remote_msg_count, loaded_ranges_json, last_synced_seq FROM topics
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
            )
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .fetch_optional(&mut *conn)
            .await
            .ok()??;
            let remote_count: i64 = topic_row.try_get::<Option<i64>, _>("remote_msg_count").ok()??;
            if remote_count <= 0 {
                return None;
            }
            let ranges_json: String = topic_row
                .try_get("loaded_ranges_json")
                .unwrap_or_else(|_| "[]".to_string());
            let last_synced_seq: i64 = topic_row.try_get("last_synced_seq").unwrap_or(0);
            let ranges = parse_loaded_ranges(&ranges_json);
            if ranges.is_empty() {
                return Some(WindowEnsureMode::Latest { limit });
            }
            let cursor = lookup_message_cursor(&mut *conn, key, &before.id)
                .await
                .ok()?;
            let Some((ord_opt, ts, _)) = cursor else {
                return Some(WindowEnsureMode::Latest { limit });
            };
            let Some(seg) = ord_opt
                .and_then(|ord| segment_containing(&ranges, ord))
                .or_else(|| synced_tail_range(&ranges, Some(remote_count), last_synced_seq))
            else {
                return Some(WindowEnsureMode::Latest { limit });
            };
            let clamp = make_range_clamp(seg, &ranges, Some(remote_count), last_synced_seq);
            let local_before = select_members(
                &mut *conn,
                key,
                Some(clamp),
                Selection::Before(
                    ord_opt.unwrap_or(NULL_REMOTE_ORDINAL_SORT_KEY),
                    ts,
                    &before.id,
                ),
                limit,
            )
            .await
            .ok()?;
            if local_before.len() >= limit || seg.lo() <= 0 {
                return None;
            }
            Some(WindowEnsureMode::Older {
                before_ordinal: Some(seg.lo()),
                limit,
            })
        }
        WindowRead::Newer { after } => {
            let mut conn = pool.acquire().await.ok()?;
            let topic_row = sqlx::query(
                "SELECT remote_msg_count, loaded_ranges_json, last_synced_seq FROM topics
                 WHERE owner_type = ? AND owner_id = ? AND topic_id = ? AND deleted_at IS NULL",
            )
            .bind(&key.owner_type)
            .bind(&key.owner_id)
            .bind(&key.topic_id)
            .fetch_optional(&mut *conn)
            .await
            .ok()??;
            let remote_count: i64 = topic_row.try_get::<Option<i64>, _>("remote_msg_count").ok()??;
            if remote_count <= 0 {
                return None;
            }
            let ranges_json: String = topic_row
                .try_get("loaded_ranges_json")
                .unwrap_or_else(|_| "[]".to_string());
            let last_synced_seq: i64 = topic_row.try_get("last_synced_seq").unwrap_or(0);
            let ranges = parse_loaded_ranges(&ranges_json);
            if ranges.is_empty() {
                return Some(WindowEnsureMode::Latest { limit });
            }
            let cursor = lookup_message_cursor(&mut *conn, key, &after.id)
                .await
                .ok()?;
            let Some((ord_opt, ts, _)) = cursor else {
                return Some(WindowEnsureMode::Latest { limit });
            };
            let Some(seg) = ord_opt
                .and_then(|ord| segment_containing(&ranges, ord))
                .or_else(|| synced_tail_range(&ranges, Some(remote_count), last_synced_seq))
            else {
                return Some(WindowEnsureMode::Latest { limit });
            };
            let clamp = make_range_clamp(seg, &ranges, Some(remote_count), last_synced_seq);
            let local_after = select_members(
                &mut *conn,
                key,
                Some(clamp),
                Selection::After(
                    ord_opt.unwrap_or(NULL_REMOTE_ORDINAL_SORT_KEY),
                    ts,
                    &after.id,
                ),
                limit,
            )
            .await
            .ok()?;
            if local_after.len() >= limit || seg.hi() + 1 >= remote_count {
                return None;
            }
            Some(WindowEnsureMode::Newer {
                after_ordinal: Some(seg.hi()),
                limit,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn window_projection(
    app: AppHandle<impl tauri::Runtime>,
    document_id: u64,
    id: WindowId,
    read: WindowRead<'_>,
    limit: usize,
    known: Vec<KnownWindowRow>,
    observed_ids: Vec<String>,
) -> Result<ChatWindowProjection, String> {
    if limit == 0 || limit > CAPACITY || known.len() > CAPACITY || observed_ids.len() > CAPACITY {
        return Err("invalid chat window size".into());
    }
    let calls = app.state::<VoiceCallState>();
    let (ticket, retained, anchor_id) = calls.start_window_read(document_id, &id)?;
    let db = app.state::<DbState>();

    // Hook Hub continuous-range paginator AFTER `start_window_read` and BEFORE
    // opening the SQLite snapshot transaction (never hold DB tx across HTTP).
    let mut hub_online = false;
    if let Some(hub) = app.try_state::<HubConnectionManager>() {
        if let Some(client) = hub.online_client().await {
            hub_online = true;
            if let Some(mode) = build_hub_ensure_mode(
                &db.pool,
                &id.key,
                retained.as_deref(),
                anchor_id.as_deref(),
                read,
                limit,
            )
            .await
            {
                let attachments_root = file_manager::get_attachments_root_dir(&app).ok();
                if let Err(err) = hub
                    .paginator()
                    .ensure_window_ready(
                        db.inner(),
                        &client,
                        attachments_root.as_deref(),
                        &id.key,
                        mode,
                    )
                    .await
                {
                    log::warn!(
                        "[ChatWindow] Hub pagination failed for {}, using local cache: {err}",
                        id.key.topic_id
                    );
                    hub_online = hub.is_online().await;
                }
            }
        }
    }

    // Membership, terminal reasons, deletions, rendered rows, attachments and live refs
    // come from one SQLite snapshot. Release it before filesystem/render work.
    let mut tx = db.pool.begin().await.map_err(|e| e.to_string())?;
    let previous = retained.as_deref();
    // A current tail can gain live rows between SQLite reads. Keep those
    // observed members when the reader pins that tail by paging upward.
    let observed = if !matches!(read, WindowRead::Around { .. } | WindowRead::Latest) {
        if let Some(prev) = previous.filter(|w| !w.pinned && !observed_ids.is_empty()) {
            let retained_ids: HashSet<_> = prev.members.iter().map(|m| m.id.as_str()).collect();
            let new_ids = observed_ids
                .iter()
                .map(String::as_str)
                .filter(|id| !retained_ids.contains(id))
                .collect();
            let extras = select_members(&mut tx, &id.key, None, Selection::Ids(new_ids), CAPACITY)
                .await
                .map_err(|e| e.to_string())?;
            if extras.is_empty() {
                None
            } else {
                let mut members = prev.members.clone();
                members.extend(extras);
                members.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
                members.drain(..members.len().saturating_sub(CAPACITY));
                Some(RetainedWindow {
                    id: id.clone(),
                    members,
                    pinned: false,
                    anchor: prev.anchor.clone(),
                })
            }
        } else {
            None
        }
    } else {
        None
    };
    let window = select_window(
        &mut tx,
        &id.key,
        observed.as_ref().or(previous),
        anchor_id.as_deref(),
        read,
        limit,
        hub_online,
    )
    .await?;
    let (rows, attachments, live_refs) =
        changed_rows(&mut tx, &id.key, &window.members, &known).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let messages = project_history_rows(
        &app,
        &db.pool,
        &id.key,
        rows,
        attachments,
        live_refs,
        matches!(read, WindowRead::Reconcile { .. }),
        false,
    )
    .await?;
    let member_ids = window.members.iter().map(|m| m.id.clone()).collect();
    let topic_key_for_hub = id.key.clone();
    let hub_pinned = window.pinned;
    let hub_anchor = window.anchor.clone();
    calls.finish_window_read(
        document_id,
        ticket,
        RetainedWindow {
            id,
            members: window.members,
            pinned: window.pinned,
            anchor: window.anchor.clone(),
        },
    )?;
    if let Some(hub) = app.try_state::<HubConnectionManager>() {
        hub.set_active_topic_view(Some(ActiveTopicView {
            key: topic_key_for_hub,
            pinned: hub_pinned,
            anchor_id: hub_anchor,
        }))
        .await;
    }
    Ok(ChatWindowProjection {
        member_ids,
        messages,
        has_older: window.has_older,
        has_newer: window.has_newer,
        offline_gap_before: window.offline_gap_before,
        pinned: window.pinned,
        anchor_id: window.anchor,
        anchor_removed: window.anchor_removed,
        replacement_anchor_id: window.replacement_anchor_id,
        topic_activity: window.activity,
    })
}

#[tauri::command]
#[allow(
    clippy::too_many_arguments,
    reason = "Tauri IPC exposes named arguments"
)]
pub async fn read_chat_window<R: tauri::Runtime>(
    app: AppHandle<R>,
    document_id: u64,
    key: TopicKey,
    focus_revision: u64,
    window_revision: u64,
    older: Option<bool>,
    pin_older: Option<bool>,
    limit: Option<usize>,
    known: Option<Vec<KnownWindowRow>>,
    observed_ids: Option<Vec<String>>,
    before: Option<WindowCursor>,
    newer: Option<bool>,
    after: Option<WindowCursor>,
    around: Option<String>,
    latest: Option<bool>,
) -> Result<ChatWindowProjection, String> {
    let directions = usize::from(older == Some(true))
        + usize::from(newer == Some(true))
        + usize::from(around.is_some())
        + usize::from(latest == Some(true));
    if directions > 1 {
        return Err("invalid chat window direction".into());
    }
    window_projection(
        app,
        document_id,
        WindowId {
            key,
            focus_revision,
            window_revision,
        },
        if older == Some(true) {
            WindowRead::Older {
                pin: pin_older.unwrap_or(true),
                before: before.as_ref().ok_or("missing chat window cursor")?,
            }
        } else if newer == Some(true) {
            WindowRead::Newer {
                after: after.as_ref().ok_or("missing chat window cursor")?,
            }
        } else if let Some(anchor_id) = around.as_deref() {
            WindowRead::Around { anchor_id }
        } else if latest == Some(true) {
            WindowRead::Latest
        } else {
            WindowRead::Open
        },
        limit.unwrap_or(15),
        known.unwrap_or_default(),
        observed_ids.unwrap_or_default(),
    )
    .await
}

#[tauri::command]
#[allow(
    clippy::too_many_arguments,
    reason = "Tauri IPC exposes named arguments"
)]
pub async fn reconcile_chat_window<R: tauri::Runtime>(
    app: AppHandle<R>,
    document_id: u64,
    key: TopicKey,
    focus_revision: u64,
    window_revision: u64,
    known: Vec<KnownWindowRow>,
    follow_latest: bool,
    force: Option<bool>,
    observed_ids: Option<Vec<String>>,
) -> Result<ChatWindowProjection, String> {
    window_projection(
        app,
        document_id,
        WindowId {
            key,
            focus_revision,
            window_revision,
        },
        WindowRead::Reconcile { follow_latest },
        15,
        if force == Some(true) {
            Vec::new()
        } else {
            known
        },
        observed_ids.unwrap_or_default(),
    )
    .await
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaceholderKey {
    #[serde(flatten)]
    key: TopicKey,
    message_id: String,
}

#[derive(Serialize)]
pub struct PlaceholderFact {
    #[serde(flatten)]
    key: PlaceholderKey,
    state: String,
}

#[tauri::command]
pub async fn resolve_chat_placeholders(
    db: tauri::State<'_, DbState>,
    keys: Vec<PlaceholderKey>,
) -> Result<Vec<PlaceholderFact>, String> {
    if keys.len() > CAPACITY {
        return Err("too many chat placeholders".into());
    }
    let states: Vec<String> = sqlx::query_scalar(
        "WITH keys AS (SELECT key AS ordinal,
          value ->> 'ownerType' AS owner_type, value ->> 'ownerId' AS owner_id,
          value ->> 'topicId' AS topic_id, value ->> 'messageId' AS msg_id FROM json_each(?))
         SELECT CASE WHEN m.msg_id IS NULL OR m.deleted_at IS NOT NULL OR t.topic_id IS NULL OR t.deleted_at IS NOT NULL THEN 'missing'
          WHEN m.finish_reason IS NOT NULL THEN 'committed' WHEN ag.msg_id IS NOT NULL THEN 'pending' ELSE 'unresolved' END
         FROM keys k LEFT JOIN messages m USING(owner_type,owner_id,topic_id,msg_id)
         LEFT JOIN topics t USING(owner_type,owner_id,topic_id)
         LEFT JOIN active_generations ag USING(owner_type,owner_id,topic_id,msg_id) ORDER BY k.ordinal")
        .bind(serde_json::to_string(&keys).map_err(|e|e.to_string())?)
        .fetch_all(&db.pool).await.map_err(|e|e.to_string())?;
    Ok(keys
        .into_iter()
        .zip(states)
        .map(|(key, state)| PlaceholderFact { key, state })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcp_modules::{
        chat::message_service::{begin_stream_message, finalize_stream_message},
        topic_types::MessageKey,
        vcp_client::{ActiveRequestLease, ActiveRequests},
    };

    #[test]
    fn document_and_anchor_changes_invalidate_reads_before_any_replacement_page_runs() {
        let calls = VoiceCallState::default();
        let (doc, _) = calls.attach_chat_document().unwrap();
        let key = TopicKey::new("agent", "a", "t");
        let target = super::super::chat_focus::FocusTarget::Topic {
            owner_type: key.owner_type.clone(),
            owner_id: key.owner_id.clone(),
            topic_id: key.topic_id.clone(),
        };
        calls.begin_navigation(doc, 1).unwrap();
        calls.validate_navigation(doc, 1, target.scope()).unwrap();
        let first = calls
            .commit_navigation(doc, 1, target.clone(), None)
            .unwrap();
        let id = WindowId {
            key,
            focus_revision: first.focus_revision,
            window_revision: first.window_revision,
        };
        let page = || RetainedWindow {
            id: id.clone(),
            members: vec![],
            pinned: true,
            anchor: None,
        };
        let (before_adoption, _, _) = calls.start_window_read(doc, &id).unwrap();
        let (next, _) = calls.attach_chat_document().unwrap();
        calls.document_focus(next).unwrap();
        assert_eq!(
            calls.finish_window_read(doc, before_adoption, page()),
            Err("stale_window".into())
        );
        let (accepted, _, _) = calls.start_window_read(next, &id).unwrap();
        // Rejected registration cannot supersede a valid read's ticket.
        assert!(matches!(calls.start_window_read(doc,&id),Err(e) if e=="stale_window"));
        calls.finish_window_read(next, accepted, page()).unwrap();
        let (before_anchor_change, _, _) = calls.start_window_read(next, &id).unwrap();
        calls.begin_navigation(next, 1).unwrap();
        calls.validate_navigation(next, 1, target.scope()).unwrap();
        let second = calls
            .commit_navigation(next, 1, target, Some("new-anchor".into()))
            .unwrap();
        assert_eq!(first.focus_revision, second.focus_revision);
        assert_ne!(first.window_revision, second.window_revision);
        assert_eq!(
            calls.finish_window_read(next, before_anchor_change, page()),
            Err("stale_window".into())
        );
    }

    async fn fixture() -> (DbState, TopicKey) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../../../migrations/0100_baseline_v2.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../migrations/0102_stream_stop_intent.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../migrations/0108_attachment_hidden_in_context.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql(include_str!(
            "../../../migrations/0109_hub_foundation.sql"
        ))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::raw_sql("INSERT INTO agents(owner_type,agent_id,name,model,updated_at) VALUES('agent','a','Agent','test',1);
            INSERT INTO topics(owner_type,owner_id,topic_id,title,created_at,updated_at) VALUES('agent','a','t','Topic',1,1);").execute(&pool).await.unwrap();
        (
            DbState::new(pool, Default::default()),
            TopicKey::new("agent", "a", "t"),
        )
    }

    async fn insert_rows(db: &DbState, start: i64, end: i64) {
        sqlx::query("WITH RECURSIVE n(i) AS (VALUES(?) UNION ALL SELECT i+1 FROM n WHERE i<?)
            INSERT INTO messages(owner_type,owner_id,topic_id,msg_id,role,content,timestamp,updated_at,created_at)
            SELECT 'agent','a','t',printf('%04d',i),'user','body',10,i,i FROM n")
            .bind(start).bind(end).execute(&db.pool).await.unwrap();
    }

    fn retain(key: &TopicKey, w: WindowData) -> RetainedWindow {
        RetainedWindow {
            id: WindowId {
                key: key.clone(),
                focus_revision: 1,
                window_revision: 1,
            },
            members: w.members,
            pinned: w.pinned,
            anchor: w.anchor,
        }
    }

    #[tokio::test]
    async fn released_offline_terminal_and_cross_topic_placeholders_are_database_facts() {
        let (db, key) = fixture().await;
        let app = tauri::test::mock_app();
        app.manage(db.clone());
        app.manage(ActiveRequests::default());
        let message = MessageKey::new(key.clone(), "reply");
        let (lease, _) = ActiveRequestLease::try_acquire(
            app.state::<ActiveRequests>().0.clone(),
            message.clone(),
        )
        .unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        lease
            .bind_output(
                app.handle(),
                Some(tauri::ipc::Channel::new(move |_| {
                    sender
                        .send(())
                        .map_err(|_| std::io::Error::other("WebView disconnected").into())
                })),
            )
            .unwrap();
        begin_stream_message(&db, &message, Some("a"), Some("Agent"))
            .await
            .unwrap();
        let old_window = select_window(
            &mut db.pool.acquire().await.unwrap(),
            &key,
            None,
            None,
            WindowRead::Open,
            5,
            false,
        )
        .await
        .unwrap();
        let old = &old_window.members[0];
        let known = KnownWindowRow {
            id: old.id.clone(),
            content_hash: Some(old.content_hash.clone()),
            finish_reason: None,
            updated_at: Some(old.updated_at),
            remote_ordinal: old.remote_ordinal,
        };
        drop(receiver);
        // Same empty body before and after commit. The disappeared lease and the
        // content hash alone cannot tell a resumed WebView what happened.
        finalize_stream_message(
            app.handle().clone(),
            &db.pool,
            &message,
            String::new(),
            false,
            Some("stop".into()),
            None,
            Some("a".into()),
        )
        .await
        .unwrap();
        drop(lease);
        assert!(app.state::<ActiveRequests>().0.is_empty());
        let prev = retain(&key, old_window);
        let mut conn = db.pool.acquire().await.unwrap();
        let repaired = select_window(
            &mut conn,
            &key,
            Some(&prev),
            None,
            WindowRead::Reconcile {
                follow_latest: false,
            },
            5,
            false,
        )
        .await
        .unwrap();
        let (rows, _, _) = changed_rows(&mut conn, &key, &repaired.members, &[known])
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get::<String, _>("finish_reason"), "stop");
        drop(conn);
        let facts = resolve_chat_placeholders(
            app.state(),
            vec![
                PlaceholderKey {
                    key: key.clone(),
                    message_id: "reply".into(),
                },
                PlaceholderKey {
                    key: TopicKey::new("group", "a", "t"),
                    message_id: "reply".into(),
                },
            ],
        )
        .await
        .unwrap();
        assert_eq!(facts[0].state, "committed");
        assert_eq!(facts[1].state, "missing");
    }

    #[tokio::test]
    async fn anchored_members_survive_arrivals_and_anchor_deletion_with_real_page_edges() {
        let (db, key) = fixture().await;
        insert_rows(&db, 1, 25).await;
        let mut conn = db.pool.acquire().await.unwrap();
        let base = select_window(
            &mut conn,
            &key,
            None,
            Some("0025"),
            WindowRead::Open,
            5,
            false,
        )
        .await
        .unwrap();
        assert_eq!(base.members.first().unwrap().id, "0013");
        assert!(base.has_older);
        assert!(!base.has_newer);
        let pinned = retain(&key, base);
        drop(conn);
        insert_rows(&db, 26, 29).await;
        sqlx::query("UPDATE messages SET deleted_at=100 WHERE msg_id='0025'")
            .execute(&db.pool)
            .await
            .unwrap();
        let mut conn = db.pool.acquire().await.unwrap();
        let patch = select_window(
            &mut conn,
            &key,
            Some(&pinned),
            Some("0025"),
            WindowRead::Reconcile {
                follow_latest: true,
            },
            5,
            false,
        )
        .await
        .unwrap();
        assert!(patch.anchor_removed && patch.has_newer);
        assert_eq!(patch.replacement_anchor_id.as_deref(), Some("0024"));
        assert_eq!(patch.members.len(), 12);
        assert_eq!(patch.members.last().unwrap().id, "0024");
        let extended = select_window(
            &mut conn,
            &key,
            Some(&pinned),
            Some("0025"),
            WindowRead::Older {
                pin: true,
                before: &WindowCursor {
                    timestamp: 10,
                    id: "0013".into(),
                },
            },
            14,
            false,
        )
        .await
        .unwrap();
        assert_eq!(extended.members.len(), 24);
        assert!(!extended.has_older);
        assert!(extended.has_newer);
    }

    #[tokio::test]
    async fn old_document_cannot_page_a_retained_window_after_live_rows_are_pinned() {
        let (db, key) = fixture().await;
        sqlx::raw_sql(include_str!("../../../migrations/0103_config_domains.sql"))
            .execute(&db.pool)
            .await
            .unwrap();
        insert_rows(&db, 1, 10).await;
        let app = tauri::test::mock_app();
        app.manage(db.clone());
        app.manage(crate::vcp_modules::settings_manager::SettingsState::default());
        app.manage(VoiceCallState::default());
        let calls = app.state::<VoiceCallState>();
        let (doc, _) = calls.attach_chat_document().unwrap();
        let target = super::super::chat_focus::FocusTarget::Topic {
            owner_type: key.owner_type.clone(),
            owner_id: key.owner_id.clone(),
            topic_id: key.topic_id.clone(),
        };
        calls.begin_navigation(doc, 1).unwrap();
        calls.validate_navigation(doc, 1, target.scope()).unwrap();
        let focus = calls.commit_navigation(doc, 1, target, None).unwrap();
        let fetch = |document, older, observed| {
            read_chat_window(
                app.handle().clone(),
                document,
                key.clone(),
                focus.focus_revision,
                focus.window_revision,
                Some(older),
                None,
                Some(2),
                None,
                Some(observed),
                older.then(|| WindowCursor {
                    timestamp: 10,
                    id: "0009".into(),
                }),
                None,
                None,
                None,
                None,
            )
        };
        let base = fetch(doc, false, vec![]).await.unwrap();
        assert_eq!(base.member_ids, ["0009", "0010"]);
        let id = WindowId {
            key: key.clone(),
            focus_revision: focus.focus_revision,
            window_revision: focus.window_revision,
        };
        let (slow_ticket, prior, _) = calls.start_window_read(doc, &id).unwrap();
        let slow_window = RetainedWindow {
            id,
            members: prior.unwrap().members.clone(),
            pinned: false,
            anchor: None,
        };
        insert_rows(&db, 11, 11).await;
        let mut observed = base.member_ids;
        observed.push("0011".into());
        // A slow render still holds its own snapshot while the newer page
        // completes. Once resumed it cannot publish the superseded members.
        let pinned = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fetch(doc, true, observed.clone()),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(pinned.member_ids, ["0007", "0008", "0009", "0010", "0011"]);
        assert!(pinned.pinned);
        assert_eq!(
            calls.finish_window_read(doc, slow_ticket, slow_window),
            Err("stale_window".into())
        );
        // Simulate the previous page's successful invoke result being lost.
        let repeated = fetch(doc, true, observed).await.unwrap();
        assert_eq!(repeated.member_ids, pinned.member_ids);
        let (next, _) = calls.attach_chat_document().unwrap();
        calls.document_focus(next).unwrap();
        assert!(matches!(fetch(doc,true,vec![]).await,Err(error) if error=="stale_window"));
        insert_rows(&db, 12, 12).await;
        let restored = fetch(next, false, vec![]).await.unwrap();
        assert_eq!(restored.member_ids, pinned.member_ids);
        assert!(restored.has_newer && restored.pinned);
    }

    #[tokio::test]
    async fn first_screen_fill_and_user_paging_keep_different_follow_intents() {
        let (db, key) = fixture().await;
        insert_rows(&db, 1, 20).await;
        let mut conn = db.pool.acquire().await.unwrap();
        let base = select_window(&mut conn, &key, None, None, WindowRead::Open, 5, false)
            .await
            .unwrap();
        let initial = retain(&key, base);
        let before = WindowCursor {
            timestamp: 10,
            id: "0016".into(),
        };
        let auto = select_window(
            &mut conn,
            &key,
            Some(&initial),
            None,
            WindowRead::Older {
                pin: false,
                before: &before,
            },
            5,
            false,
        )
        .await
        .unwrap();
        let manual = select_window(
            &mut conn,
            &key,
            Some(&initial),
            None,
            WindowRead::Older {
                pin: true,
                before: &before,
            },
            5,
            false,
        )
        .await
        .unwrap();
        assert!(!auto.pinned && manual.pinned);
        drop(conn);
        insert_rows(&db, 21, 21).await;
        let mut conn = db.pool.acquire().await.unwrap();
        let auto = retain(&key, auto);
        let manual = retain(&key, manual);
        let resumed = WindowRead::Reconcile {
            follow_latest: true,
        };
        let live = select_window(&mut conn, &key, Some(&auto), None, resumed, 5, false)
            .await
            .unwrap();
        let deep = select_window(&mut conn, &key, Some(&manual), None, resumed, 5, false)
            .await
            .unwrap();
        assert_eq!(live.members.last().unwrap().id, "0021");
        assert!(!live.has_newer);
        assert_eq!(deep.members.last().unwrap().id, "0020");
        assert!(deep.has_newer);
    }

    #[tokio::test]
    async fn latest_reconciles_unseen_and_backfilled_rows_but_does_not_bridge_capacity_gap() {
        let (db, key) = fixture().await;
        insert_rows(&db, 1, 3).await;
        sqlx::query("DELETE FROM messages WHERE msg_id='0002'")
            .execute(&db.pool)
            .await
            .unwrap();
        let initial = select_window(
            &mut db.pool.acquire().await.unwrap(),
            &key,
            None,
            None,
            WindowRead::Open,
            5,
            false,
        )
        .await
        .unwrap();
        let prev = retain(&key, initial);
        insert_rows(&db, 2, 2).await;
        insert_rows(&db, 4, 6).await;
        let repaired = select_window(
            &mut db.pool.acquire().await.unwrap(),
            &key,
            Some(&prev),
            None,
            WindowRead::Reconcile {
                follow_latest: true,
            },
            5,
            false,
        )
        .await
        .unwrap();
        assert_eq!(repaired.members.len(), 6);
        assert_eq!(repaired.members[1].id, "0002");
        assert!(!repaired.has_older && !repaired.has_newer);
        let prev = retain(&key, repaired);
        insert_rows(&db, 7, 520).await;
        let deep = select_window(
            &mut db.pool.acquire().await.unwrap(),
            &key,
            Some(&prev),
            None,
            WindowRead::Reconcile {
                follow_latest: true,
            },
            5,
            false,
        )
        .await
        .unwrap();
        assert!(deep.pinned && deep.has_newer);
        assert_eq!(deep.members.last().unwrap().id, "0006");
    }

    #[tokio::test]
    async fn newer_paging_from_anchored_window_extends_downward_and_unanchors_at_tail() {
        let (db, key) = fixture().await;
        insert_rows(&db, 1, 30).await;
        let mut conn = db.pool.acquire().await.unwrap();
        let anchored = select_window(
            &mut conn,
            &key,
            None,
            Some("0015"),
            WindowRead::Open,
            5,
            false,
        )
        .await
        .unwrap();
        assert!(anchored.pinned && anchored.has_older && anchored.has_newer);
        assert_eq!(anchored.members.first().unwrap().id, "0003");
        assert_eq!(anchored.members.last().unwrap().id, "0023");

        let mut prev = retain(&key, anchored);
        let mid = select_window(
            &mut conn,
            &key,
            Some(&prev),
            Some("0015"),
            WindowRead::Newer {
                after: &WindowCursor {
                    timestamp: 10,
                    id: "0023".into(),
                },
            },
            2,
            false,
        )
        .await
        .unwrap();
        assert!(mid.pinned && mid.has_newer && mid.anchor.as_deref() == Some("0015"));
        assert_eq!(mid.members.last().unwrap().id, "0025");

        prev = retain(&key, mid);
        let tail = select_window(
            &mut conn,
            &key,
            Some(&prev),
            Some("0015"),
            WindowRead::Newer {
                after: &WindowCursor {
                    timestamp: 10,
                    id: "0025".into(),
                },
            },
            10,
            false,
        )
        .await
        .unwrap();
        assert!(!tail.pinned && !tail.has_newer && tail.anchor.is_none());
        assert_eq!(tail.members.last().unwrap().id, "0030");

        prev = retain(&key, tail);
        drop(conn);
        insert_rows(&db, 31, 31).await;
        let mut conn = db.pool.acquire().await.unwrap();
        let resumed = select_window(
            &mut conn,
            &key,
            Some(&prev),
            Some("0015"),
            WindowRead::Reconcile {
                follow_latest: true,
            },
            5,
            false,
        )
        .await
        .unwrap();
        assert!(!resumed.pinned && !resumed.has_newer && resumed.anchor.is_none());
        assert_eq!(resumed.members.last().unwrap().id, "0031");
    }

    #[tokio::test]
    async fn newer_paging_evicts_oldest_rows_when_exceeding_capacity() {
        let (db, key) = fixture().await;
        insert_rows(&db, 1, 505).await;
        let mut conn = db.pool.acquire().await.unwrap();
        let base = select_window(
            &mut conn,
            &key,
            None,
            Some("0495"),
            WindowRead::Open,
            5,
            false,
        )
        .await
        .unwrap();
        assert_eq!(base.members.first().unwrap().id, "0483");
        assert_eq!(base.members.last().unwrap().id, "0503");

        // Load older rows until capacity (500) is reached (479 + 21 = 500), then page newer past 500.
        let prev = retain(&key, base);
        let full = select_window(
            &mut conn,
            &key,
            Some(&prev),
            Some("0495"),
            WindowRead::Older {
                pin: true,
                before: &WindowCursor {
                    timestamp: 10,
                    id: "0483".into(),
                },
            },
            479,
            false,
        )
        .await
        .unwrap();
        assert_eq!(full.members.len(), CAPACITY);
        assert_eq!(full.members.first().unwrap().id, "0004");
        assert_eq!(full.members.last().unwrap().id, "0503");

        let prev = retain(&key, full);
        let shifted = select_window(
            &mut conn,
            &key,
            Some(&prev),
            Some("0495"),
            WindowRead::Newer {
                after: &WindowCursor {
                    timestamp: 10,
                    id: "0503".into(),
                },
            },
            5,
            false,
        )
        .await
        .unwrap();
        assert_eq!(shifted.members.len(), CAPACITY);
        assert_eq!(shifted.members.first().unwrap().id, "0006");
        assert_eq!(shifted.members.last().unwrap().id, "0505");
        assert!(
            shifted.has_older && !shifted.has_newer && !shifted.pinned && shifted.anchor.is_none()
        );
    }

    #[tokio::test]
    async fn around_paging_switches_anchor_atomically_and_latest_returns_to_live_tail() {
        let (db, key) = fixture().await;
        insert_rows(&db, 1, 30).await;
        sqlx::query("UPDATE messages SET deleted_at = 50 WHERE msg_id = '0010'")
            .execute(&db.pool)
            .await
            .unwrap();
        let mut conn = db.pool.acquire().await.unwrap();
        let open = select_window(&mut conn, &key, None, None, WindowRead::Open, 5, false)
            .await
            .unwrap();
        assert!(!open.pinned && open.anchor.is_none());
        assert_eq!(open.members.last().unwrap().id, "0030");

        let prev = retain(&key, open);
        let missing = select_window(
            &mut conn,
            &key,
            Some(&prev),
            None,
            WindowRead::Around { anchor_id: "0010" },
            5,
            false,
        )
        .await;
        assert!(matches!(missing, Err(ref e) if e == "message_missing"));

        let around = select_window(
            &mut conn,
            &key,
            Some(&prev),
            None,
            WindowRead::Around { anchor_id: "0015" },
            5,
            false,
        )
        .await
        .unwrap();
        assert!(around.pinned && around.anchor.as_deref() == Some("0015"));
        assert!(around.has_older && around.has_newer);
        assert_eq!(around.members.first().unwrap().id, "0002");
        assert_eq!(around.members.last().unwrap().id, "0023");

        let prev = retain(&key, around);
        let latest = select_window(&mut conn, &key, Some(&prev), None, WindowRead::Latest, 5, false)
            .await
            .unwrap();
        assert!(!latest.pinned && latest.anchor.is_none());
        assert!(latest.has_older && !latest.has_newer);
        assert_eq!(latest.members.first().unwrap().id, "0026");
        assert_eq!(latest.members.last().unwrap().id, "0030");

        let prev = retain(&key, latest);
        drop(conn);
        insert_rows(&db, 31, 31).await;
        let mut conn = db.pool.acquire().await.unwrap();
        let reconciled = select_window(
            &mut conn,
            &key,
            Some(&prev),
            None,
            WindowRead::Reconcile {
                follow_latest: true,
            },
            5,
            false,
        )
        .await
        .unwrap();
        assert!(!reconciled.pinned && !reconciled.has_newer);
        assert_eq!(reconciled.members.last().unwrap().id, "0031");
    }

    #[tokio::test]
    async fn hub_segment_clamping_offline_gap_and_history_reset_fallbacks() {
        let (db, key) = fixture().await;
        sqlx::query(
            "UPDATE topics
             SET remote_msg_count = 100, loaded_ranges_json = '[[10,14],[90,99]]'
             WHERE topic_id = 't'",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        for ord in (10_i64..=14).chain(90_i64..=99) {
            sqlx::query(
                "INSERT INTO messages
                 (owner_type,owner_id,topic_id,msg_id,role,content,timestamp,updated_at,created_at,sync_origin,remote_ordinal)
                 VALUES ('agent','a','t',?,'user','hub',1000,1000,1000,'hub',?)",
            )
            .bind(format!("h{ord:03}"))
            .bind(ord)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        // Local unsynced message with earlier timestamp must still sort AFTER hub rows
        // in the tail segment and MUST NOT bleed into mid-history segment [10,14].
        sqlx::query(
            "INSERT INTO messages
             (owner_type,owner_id,topic_id,msg_id,role,content,timestamp,updated_at,created_at,sync_origin,remote_ordinal)
             VALUES ('agent','a','t','loc-1','user','local',500,500,500,'local',NULL)",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        let mut conn = db.pool.acquire().await.unwrap();
        // 1. Tail segment offline: includes [90,99] + loc-1, offline_gap_before=true, has_older stops at 90.
        let tail_offline = select_window(&mut conn, &key, None, None, WindowRead::Open, 20, false)
            .await
            .unwrap();
        assert_eq!(tail_offline.members.first().unwrap().id, "h090");
        assert_eq!(tail_offline.members.last().unwrap().id, "loc-1");
        assert!(!tail_offline.has_older);
        assert!(tail_offline.offline_gap_before);

        // 2. Tail segment online: has_older=true because seg_lo=90 > 0, offline_gap_before=false.
        let tail_online = select_window(&mut conn, &key, None, None, WindowRead::Open, 20, true)
            .await
            .unwrap();
        assert!(tail_online.has_older);
        assert!(!tail_online.offline_gap_before);

        // 3. Mid-history segment [10,14] offline: excludes loc-1, stays pinned at bottom!
        let mid_offline = select_window(
            &mut conn,
            &key,
            None,
            None,
            WindowRead::Around { anchor_id: "h012" },
            10,
            false,
        )
        .await
        .unwrap();
        assert_eq!(
            mid_offline.members.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["h010", "h011", "h012", "h013", "h014"]
        );
        assert!(mid_offline.offline_gap_before);
        assert!(!mid_offline.has_newer);
        let prev_mid = retain(&key, mid_offline);
        let mid_bottom = select_window(
            &mut conn,
            &key,
            Some(&prev_mid),
            None,
            WindowRead::Newer {
                after: &WindowCursor {
                    timestamp: 1000,
                    id: "h014".into(),
                },
            },
            5,
            false,
        )
        .await
        .unwrap();
        assert!(mid_bottom.pinned, "non-tail bottom must stay pinned offline");

        // 4. Stale cursor after historyReset purges h010..h014 -> Older/Reconcile fall back to Latest!
        drop(conn);
        sqlx::query("DELETE FROM messages WHERE remote_ordinal BETWEEN 10 AND 14")
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE topics SET loaded_ranges_json = '[[90,99]]' WHERE topic_id = 't'")
            .execute(&db.pool)
            .await
            .unwrap();
        let mut conn = db.pool.acquire().await.unwrap();
        let recovered_older = select_window(
            &mut conn,
            &key,
            Some(&prev_mid),
            None,
            WindowRead::Older {
                pin: true,
                before: &WindowCursor {
                    timestamp: 1000,
                    id: "h010".into(),
                },
            },
            5,
            false,
        )
        .await
        .unwrap();
        assert!(!recovered_older.pinned);
        assert_eq!(recovered_older.members.last().unwrap().id, "loc-1");

        let recovered_reconcile = select_window(
            &mut conn,
            &key,
            Some(&prev_mid),
            None,
            WindowRead::Reconcile {
                follow_latest: true,
            },
            5,
            false,
        )
        .await
        .unwrap();
        assert!(!recovered_reconcile.pinned);
        assert_eq!(recovered_reconcile.members.last().unwrap().id, "loc-1");
    }

    #[tokio::test]
    async fn offline_uncached_and_around_only_hub_topics_expose_gap_without_gluing_islands() {
        let (db, key) = fixture().await;

        // Case 1: Uncached Hub topic (`remote_msg_count > 0`, `loaded_ranges_json = '[]'`) opened offline
        // must set `offline_gap_before = true` so ChatView shows the honest gap hint instead of empty state.
        sqlx::query(
            "UPDATE topics
             SET remote_msg_count = 200, loaded_ranges_json = '[]', last_synced_seq = 0
             WHERE topic_id = 't'",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let mut conn = db.pool.acquire().await.unwrap();
        let uncached_offline = select_window(&mut conn, &key, None, None, WindowRead::Open, 15, false)
            .await
            .unwrap();
        assert!(uncached_offline.members.is_empty());
        assert!(!uncached_offline.has_older);
        assert!(
            uncached_offline.offline_gap_before,
            "uncached Hub topic offline must flag offline_gap_before"
        );
        let uncached_online = select_window(&mut conn, &key, None, None, WindowRead::Open, 15, true)
            .await
            .unwrap();
        assert!(uncached_online.has_older);
        assert!(!uncached_online.offline_gap_before);
        drop(conn);

        // Case 2: Around-only Hub topic (`remote_msg_count = 500`, `loaded_ranges_json = '[[18,38]]'`,
        // `last_synced_seq = 0`) + an offline local message:
        // - Unanchored Open / Latest offline MUST clamp to LocalOnly (never glue `'local'` onto #38)
        //   and set `offline_gap_before = true`.
        // - Explicit Around inside [18, 38] stays clamped to [18, 38] with `include_local = false, pinned = true`.
        sqlx::query(
            "UPDATE topics
             SET remote_msg_count = 500, loaded_ranges_json = '[[18,38]]', last_synced_seq = 0
             WHERE topic_id = 't'",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        for ord in 18_i64..=22 {
            sqlx::query(
                "INSERT INTO messages
                 (owner_type,owner_id,topic_id,msg_id,role,content,timestamp,updated_at,created_at,sync_origin,remote_ordinal)
                 VALUES ('agent','a','t',?,'user','island',1000,1000,1000,'hub',?)",
            )
            .bind(format!("m{ord:03}"))
            .bind(ord)
            .execute(&db.pool)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO messages
             (owner_type,owner_id,topic_id,msg_id,role,content,timestamp,updated_at,created_at,sync_origin,remote_ordinal)
             VALUES ('agent','a','t','offline-local','user','local',2000,2000,2000,'local',NULL)",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        let mut conn = db.pool.acquire().await.unwrap();
        let tail_open = select_window(&mut conn, &key, None, None, WindowRead::Open, 20, false)
            .await
            .unwrap();
        assert_eq!(
            tail_open.members.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["offline-local"],
            "unanchored Open offline must not glue local onto an Around-only island"
        );
        assert!(tail_open.offline_gap_before);
        assert!(!tail_open.has_older);

        let tail_latest = select_window(&mut conn, &key, None, None, WindowRead::Latest, 20, false)
            .await
            .unwrap();
        assert_eq!(
            tail_latest.members.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["offline-local"]
        );
        assert!(tail_latest.offline_gap_before);

        let around_island = select_window(
            &mut conn,
            &key,
            None,
            None,
            WindowRead::Around { anchor_id: "m020" },
            20,
            false,
        )
        .await
        .unwrap();
        assert!(around_island.pinned);
        assert!(around_island.offline_gap_before);
        assert_eq!(
            around_island.members.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["m018", "m019", "m020", "m021", "m022"],
            "explicit Around inside mid-history island must exclude local rows"
        );
    }
}
