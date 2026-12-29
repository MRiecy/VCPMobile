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
    sync_origin: String,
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
    #[serde(default)]
    sync_origin: Option<String>,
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
        "SELECT msg_id AS id, timestamp, remote_ordinal, sync_origin, content_hash, finish_reason, updated_at FROM messages WHERE owner_type = ",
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
                    && k.sync_origin
                        .as_deref()
                        .is_none_or(|origin| origin == m.sync_origin.as_str())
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
