//! Pure zero-IO topic cache watermark state machine.
//!
//! Replaces arbitrary multi-segment `loaded_ranges_json` arrays and scattered
//! range heuristics with a single 2-mode cache model (`Empty` / `Partial` / `Full`)
//! and one deterministic transition function [`decide_topic_transition`].

use super::revision::{VersionOrder, WatermarkVersion};

/// Inclusive non-negative remote ordinal interval `[lo, hi]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrdinalRange {
    pub lo: i64,
    pub hi: i64,
}

impl OrdinalRange {
    #[inline]
    pub fn new(lo: i64, hi: i64) -> Option<Self> {
        (lo >= 0 && hi >= lo).then_some(Self { lo, hi })
    }

    #[inline]
    pub const fn contains(self, ordinal: i64) -> bool {
        ordinal >= self.lo && ordinal <= self.hi
    }

    #[inline]
    pub fn clamp(self, remote_count: i64) -> Option<Self> {
        if remote_count <= 0 || self.lo >= remote_count {
            return None;
        }
        let lo = self.lo.max(0);
        let hi = self.hi.min(remote_count - 1);
        (lo <= hi).then_some(Self { lo, hi })
    }

    /// Merge two ranges iff they overlap or are directly adjacent (`next.lo <= cur.hi + 1`).
    #[inline]
    pub fn merge_if_adjacent(self, other: Self) -> Option<Self> {
        let (left, right) = if self.lo <= other.lo {
            (self, other)
        } else {
            (other, self)
        };
        if right.lo <= left.hi.saturating_add(1) {
            Some(Self {
                lo: left.lo,
                hi: left.hi.max(right.hi),
            })
        } else {
            None
        }
    }
}

/// Normalized persisted columns in `topics` corresponding bijectively to [`TopicCacheState`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TopicDbColumns {
    pub remote_msg_count: i64,
    pub remote_epoch: String,
    pub remote_reset_seq: i64,
    pub last_synced_seq: i64,
    pub tail_lo: Option<i64>,
    pub tail_seq: i64,
    pub around_lo: Option<i64>,
    pub around_hi: Option<i64>,
}

/// Authoritative cache coverage state for a Hub-bound topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicCacheState {
    /// No remote messages cached yet (or unhydrated empty topic).
    Empty {
        version: WatermarkVersion,
        remote_count: i64,
    },
    /// Partially hydrated Hub topic (`last_synced_seq == 0` in DB).
    ///
    /// - `tail_lo`: inclusive start of the hot contiguous tail `[tail_lo .. remote_count - 1]`.
    ///   Always strictly `> 0` (when `tail_lo == 0`, state normalizes to [`TopicCacheState::Full`]).
    /// - `tail_seq`: causal sequence up to which `[tail_lo .. remote_count - 1]` is synced,
    ///   enabling O(1) lightweight `since_seq` refreshes even before background bulk completes.
    /// - `around`: optional mid-history search island `[around_lo .. around_hi]`.
    Partial {
        version: WatermarkVersion,
        remote_count: i64,
        tail_lo: Option<i64>,
        tail_seq: i64,
        around: Option<OrdinalRange>,
    },
    /// Completely hydrated Hub topic covering `[0 .. remote_count - 1]` (or empty `remote_count == 0`).
    Full {
        version: WatermarkVersion,
        remote_count: i64,
        synced_seq: i64,
    },
}

impl TopicCacheState {
    /// Reconstruct normalized [`TopicCacheState`] from `topics` SQLite columns.
    pub fn from_db(cols: TopicDbColumns) -> Self {
        let version = WatermarkVersion::new(cols.remote_epoch, cols.remote_reset_seq);
        let remote_count = cols.remote_msg_count.max(0);
        let synced_seq = cols.last_synced_seq.max(0);
        let tail_seq = cols.tail_seq.max(0);

        if synced_seq > 0 {
            return Self::Full {
                version,
                remote_count,
                synced_seq,
            };
        }

        if remote_count == 0 {
            return Self::Empty {
                version,
                remote_count: 0,
            };
        }

        let tail_lo = cols.tail_lo.filter(|&lo| lo >= 0 && lo < remote_count);
        let around = cols
            .around_lo
            .zip(cols.around_hi)
            .and_then(|(lo, hi)| OrdinalRange::new(lo, hi))
            .and_then(|r| r.clamp(remote_count));

        Self::normalize(version, remote_count, tail_lo, tail_seq, around)
    }

    /// Unified positional column decoder for `topics` rows across `rusqlite` and `sqlx`.
    #[allow(clippy::too_many_arguments)]
    pub fn from_db_columns(
        remote_msg_count: i64,
        remote_epoch: impl Into<String>,
        remote_reset_seq: i64,
        last_synced_seq: i64,
        tail_lo: Option<i64>,
        tail_seq: i64,
        around_lo: Option<i64>,
        around_hi: Option<i64>,
    ) -> Self {
        Self::from_db(TopicDbColumns {
            remote_msg_count,
            remote_epoch: remote_epoch.into(),
            remote_reset_seq,
            last_synced_seq,
            tail_lo,
            tail_seq,
            around_lo,
            around_hi,
        })
    }

    /// Decode `Option<TopicCacheState>` (`None` for local-only topics with `remote_msg_count IS NULL`).
    #[allow(clippy::too_many_arguments)]
    pub fn from_optional_db_columns(
        remote_msg_count: Option<i64>,
        remote_epoch: impl Into<String>,
        remote_reset_seq: i64,
        last_synced_seq: i64,
        tail_lo: Option<i64>,
        tail_seq: i64,
        around_lo: Option<i64>,
        around_hi: Option<i64>,
    ) -> Option<Self> {
        remote_msg_count.map(|count| {
            Self::from_db_columns(
                count,
                remote_epoch,
                remote_reset_seq,
                last_synced_seq,
                tail_lo,
                tail_seq,
                around_lo,
                around_hi,
            )
        })
    }

    /// Convert [`TopicCacheState`] back into `topics` SQLite columns.
    pub fn to_db(&self) -> TopicDbColumns {
        match self {
            Self::Empty {
                version,
                remote_count,
            } => TopicDbColumns {
                remote_msg_count: (*remote_count).max(0),
                remote_epoch: version.epoch.clone(),
                remote_reset_seq: version.reset_seq.max(0),
                last_synced_seq: 0,
                tail_lo: None,
                tail_seq: 0,
                around_lo: None,
                around_hi: None,
            },
            Self::Partial {
                version,
                remote_count,
                tail_lo,
                tail_seq,
                around,
            } => TopicDbColumns {
                remote_msg_count: (*remote_count).max(0),
                remote_epoch: version.epoch.clone(),
                remote_reset_seq: version.reset_seq.max(0),
                last_synced_seq: 0,
                tail_lo: *tail_lo,
                tail_seq: (*tail_seq).max(0),
                around_lo: around.map(|r| r.lo),
                around_hi: around.map(|r| r.hi),
            },
            Self::Full {
                version,
                remote_count,
                synced_seq,
            } => {
                let count = (*remote_count).max(0);
                TopicDbColumns {
                    remote_msg_count: count,
                    remote_epoch: version.epoch.clone(),
                    remote_reset_seq: version.reset_seq.max(0),
                    last_synced_seq: (*synced_seq).max(0),
                    tail_lo: (count > 0).then_some(0),
                    tail_seq: (*synced_seq).max(0),
                    around_lo: None,
                    around_hi: None,
                }
            }
        }
    }

    /// Enforce canonical invariants:
    /// - `remote_count == 0` with no synced_seq -> `Empty`
    /// - `tail_lo == Some(0)` with `remote_count > 0` -> promotes atomically to `Full`
    /// - `around` overlapping/touching `tail_lo` merges cleanly into `tail_lo`
    /// - `tail_lo == None && around == None` -> `Empty`
    fn normalize(
        version: WatermarkVersion,
        remote_count: i64,
        mut tail_lo: Option<i64>,
        mut tail_seq: i64,
        mut around: Option<OrdinalRange>,
    ) -> Self {
        let remote_count = remote_count.max(0);
        tail_seq = tail_seq.max(0);

        if remote_count == 0 {
            return if tail_seq > 0 {
                Self::Full {
                    version,
                    remote_count: 0,
                    synced_seq: tail_seq,
                }
            } else {
                Self::Empty {
                    version,
                    remote_count: 0,
                }
            };
        }

        tail_lo = tail_lo.filter(|&lo| lo >= 0 && lo < remote_count);
        if tail_lo.is_none() {
            tail_seq = 0;
        }
        around = around.and_then(|r| r.clamp(remote_count));

        // If `around` reaches the end of the topic, it IS the tail.
        if let Some(ar) = around {
            if ar.hi + 1 >= remote_count {
                tail_lo = Some(tail_lo.map_or(ar.lo, |tl| tl.min(ar.lo)));
                around = None;
            }
        }

        // If `around` overlaps or touches `tail_lo`, clip/absorb it so ranges never overlap.
        if let (Some(tl), Some(ar)) = (tail_lo, around) {
            if ar.hi.saturating_add(1) >= tl {
                tail_lo = Some(tl.min(ar.lo));
                around = None;
            }
        }

        match (tail_lo, around) {
            (Some(0), _) => Self::Full {
                version,
                remote_count,
                synced_seq: tail_seq,
            },
            (None, None) => Self::Empty {
                version,
                remote_count,
            },
            (tl, ar) => Self::Partial {
                version,
                remote_count,
                tail_lo: tl,
                tail_seq,
                around: ar,
            },
        }
    }

    #[inline]
    pub fn version(&self) -> &WatermarkVersion {
        match self {
            Self::Empty { version, .. }
            | Self::Partial { version, .. }
            | Self::Full { version, .. } => version,
        }
    }

    #[inline]
    pub fn remote_count(&self) -> i64 {
        match self {
            Self::Empty { remote_count, .. }
            | Self::Partial { remote_count, .. }
            | Self::Full { remote_count, .. } => *remote_count,
        }
    }

    /// Single authoritative fullness predicate across `turn_index`, `cache_summary`,
    /// `paginator`, and `outbox`.
    ///
    /// True iff the topic is in [`TopicCacheState::Full`] OR `remote_count == 0`.
    #[inline]
    pub fn is_fully_loaded(&self) -> bool {
        self.remote_count() <= 0 || matches!(self, Self::Full { .. })
    }

    /// True when local SQLite may hold cached remote messages for this topic.
    #[inline]
    pub fn has_cached_remote(&self) -> bool {
        match self {
            Self::Empty { .. } => false,
            Self::Partial {
                tail_lo, around, ..
            } => tail_lo.is_some() || around.is_some(),
            Self::Full { remote_count, .. } => *remote_count > 0,
        }
    }

    /// Full-topic synced sequence (`> 0` only in [`TopicCacheState::Full`]).
    #[inline]
    pub fn full_synced_seq(&self) -> i64 {
        match self {
            Self::Full { synced_seq, .. } => (*synced_seq).max(0),
            Self::Empty { .. } | Self::Partial { .. } => 0,
        }
    }

    /// Effective causal sequence suitable for lightweight `since_seq` incremental queries
    /// (`Full.synced_seq` or `Partial.tail_seq`, strictly `> 0`).
    #[inline]
    pub fn effective_since_seq(&self) -> Option<i64> {
        match self {
            Self::Full { synced_seq, .. } if *synced_seq > 0 => Some(*synced_seq),
            Self::Partial {
                tail_lo: Some(_),
                tail_seq,
                ..
            } if *tail_seq > 0 => Some(*tail_seq),
            _ => None,
        }
    }

    /// Monotonic floor used to reject out-of-order stale HTTP responses within the same version.
    #[inline]
    pub fn monotonic_seq_floor(&self) -> i64 {
        match self {
            Self::Full { synced_seq, .. } => (*synced_seq).max(0),
            Self::Partial {
                tail_lo: Some(_),
                tail_seq,
                ..
            } => (*tail_seq).max(0),
            _ => 0,
        }
    }

    /// Synced tail range `[tail_lo .. remote_count - 1]` (or `[0 .. remote_count - 1]` when `Full`).
    /// Returns `None` for `Empty`, `remote_count == 0`, or `Around`-only `Partial` topics.
    #[inline]
    pub fn tail_range(&self) -> Option<OrdinalRange> {
        let count = self.remote_count();
        if count <= 0 {
            return None;
        }
        match self {
            Self::Full { .. } => OrdinalRange::new(0, count - 1),
            Self::Partial {
                tail_lo: Some(lo), ..
            } => OrdinalRange::new(*lo, count - 1),
            _ => None,
        }
    }

    #[inline]
    pub fn around_range(&self) -> Option<OrdinalRange> {
        match self {
            Self::Partial { around, .. } => *around,
            _ => None,
        }
    }

    /// Locate the cached segment containing `ordinal`, returning `(range, is_tail)`.
    pub fn segment_containing(&self, ordinal: i64) -> Option<(OrdinalRange, bool)> {
        if let Some(tail) = self.tail_range() {
            if tail.contains(ordinal) {
                return Some((tail, true));
            }
        }
        if let Some(around) = self.around_range() {
            if around.contains(ordinal) {
                return Some((around, false));
            }
        }
        None
    }

    /// True if the hot tail view is already caught up to `remote_change_seq` (no `Latest` or
    /// `SinceSeq` fetch needed on `Open` / `Latest` / `Reconcile(follow_latest)`).
    pub fn is_tail_up_to_date(&self, remote_change_seq: i64) -> bool {
        let target = remote_change_seq.max(0);
        match self {
            Self::Empty { remote_count, .. } => *remote_count == 0 && target == 0,
            Self::Partial {
                tail_lo: Some(_),
                tail_seq,
                ..
            } => *tail_seq > 0 && *tail_seq >= target,
            Self::Partial { tail_lo: None, .. } => false,
            Self::Full {
                remote_count,
                synced_seq,
                ..
            } => *synced_seq >= target && (*remote_count == 0 || *synced_seq > 0),
        }
    }

    /// True when background full-history catchup (`bulk`) still has work for this topic.
    pub fn needs_full_catchup(&self, remote_change_seq: i64) -> bool {
        let target = remote_change_seq.max(0);
        match self {
            Self::Full {
                remote_count,
                synced_seq,
                ..
            } => *synced_seq < target || (*remote_count > 0 && *synced_seq == 0),
            Self::Partial { .. } => true,
            Self::Empty { remote_count, .. } => *remote_count > 0 || target > 0,
        }
    }
}

/// Direction of an authoritative read-only slice fetch (`GET /hub/topics/.../messages`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceDirection {
    Latest,
    Older,
    Newer,
    Around,
}

/// All 7 state-transition triggers across the Hub sync engine.
#[derive(Debug, Clone)]
pub enum TopicTransitionEvent {
    DirectoryUpdate {
        version: WatermarkVersion,
        remote_count: i64,
        prev_remote_change_seq: i64,
        remote_change_seq: i64,
        is_recovery: bool,
    },
    SlicePage {
        direction: SliceDirection,
        version: WatermarkVersion,
        remote_count: i64,
        topic_seq: i64,
        range_start: Option<i64>,
        range_end: Option<i64>,
        server_history_reset: bool,
    },
    IncrementalDelta {
        version: WatermarkVersion,
        remote_count: i64,
        topic_seq: i64,
        incoming_ordinals: Vec<i64>,
        has_deletions: bool,
        server_history_reset: bool,
        too_many_changes: bool,
    },
    BulkFull {
        version: WatermarkVersion,
        remote_count: i64,
        topic_seq: i64,
        range_start: Option<i64>,
        range_end: Option<i64>,
    },
    BulkIncremental {
        version: WatermarkVersion,
        remote_count: i64,
        topic_seq: i64,
    },
    TurnEnd {
        version: Option<WatermarkVersion>,
        remote_ordinal: i64,
        topic_seq: Option<i64>,
        remote_change_seq: i64,
    },
    LocalContinuationFork {
        version: Option<WatermarkVersion>,
        remote_count: i64,
        topic_seq: i64,
        remote_change_seq: i64,
        assigned_range: Option<OrdinalRange>,
        is_new_fork_topic: bool,
    },
}

/// Pure decision produced by [`decide_topic_transition`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicTransitionDecision {
    /// Incoming response is strictly stale -> skip without modifying SQLite.
    IgnoreStale,
    /// Current delta/slice cannot be applied incrementally; caller must purge remote cache
    /// (when `purge_remote`), persist `next_state`, and fall back to a fresh `Latest`/`Around`
    /// or full bulk fetch.
    ResetAndFallback {
        next_state: TopicCacheState,
        history_reset: bool,
        purge_remote: bool,
    },
    /// Apply mutations atomically inside ONE transaction and persist `next_state`.
    Apply {
        next_state: TopicCacheState,
        /// Purge all existing remote (`hub`) messages BEFORE upserting incoming messages
        /// inside the same transaction (eliminates dual-transaction flash-white).
        purge_before_upsert: bool,
        /// Surface `historyReset: true` to UI observers.
        history_reset: bool,
        /// If `Some(ranges)`, only upsert incoming messages whose `remote_ordinal` falls in one
        /// of these ranges (used by `IncrementalDelta` on `Partial` to avoid creating orphan holes).
        accept_only_ranges: Option<Vec<OrdinalRange>>,
        /// Signal caller to schedule an on-demand refresh (e.g. non-contiguous `turn_end`).
        needs_refresh: bool,
    },
}

/// Single authoritative pure state transition function for all Hub topic write paths.
pub fn decide_topic_transition(
    current: &TopicCacheState,
    event: TopicTransitionEvent,
) -> TopicTransitionDecision {
    match event {
        TopicTransitionEvent::DirectoryUpdate {
            version,
            remote_count,
            prev_remote_change_seq,
            remote_change_seq,
            is_recovery,
        } => decide_directory_update(
            current,
            version,
            remote_count.max(0),
            prev_remote_change_seq.max(0),
            remote_change_seq.max(0),
            is_recovery,
        ),

        TopicTransitionEvent::SlicePage {
            direction,
            version,
            remote_count,
            topic_seq,
            range_start,
            range_end,
            server_history_reset,
        } => decide_slice_page(
            current,
            direction,
            version,
            remote_count.max(0),
            topic_seq.max(0),
            range_start,
            range_end,
            server_history_reset,
        ),

        TopicTransitionEvent::IncrementalDelta {
            version,
            remote_count,
            topic_seq,
            incoming_ordinals,
            has_deletions,
            server_history_reset,
            too_many_changes,
        } => decide_incremental_delta(
            current,
            version,
            remote_count.max(0),
            topic_seq.max(0),
            &incoming_ordinals,
            has_deletions,
            server_history_reset,
            too_many_changes,
        ),

        TopicTransitionEvent::BulkFull {
            version,
            remote_count,
            topic_seq,
            range_start,
            range_end,
        } => decide_bulk_full(
            current,
            version,
            remote_count.max(0),
            topic_seq.max(0),
            range_start,
            range_end,
        ),

        TopicTransitionEvent::BulkIncremental {
            version,
            remote_count,
            topic_seq,
        } => decide_bulk_incremental(current, version, remote_count.max(0), topic_seq.max(0)),

        TopicTransitionEvent::TurnEnd {
            version,
            remote_ordinal,
            topic_seq,
            remote_change_seq,
        } => decide_turn_end(
            current,
            version,
            remote_ordinal,
            topic_seq,
            remote_change_seq.max(0),
        ),

        TopicTransitionEvent::LocalContinuationFork {
            version,
            remote_count,
            topic_seq,
            remote_change_seq,
            assigned_range,
            is_new_fork_topic,
        } => decide_local_continuation_fork(
            current,
            version,
            remote_count.max(0),
            topic_seq.max(0),
            remote_change_seq.max(0),
            assigned_range,
            is_new_fork_topic,
        ),
    }
}

fn decide_directory_update(
    current: &TopicCacheState,
    version: WatermarkVersion,
    remote_count: i64,
    prev_remote_change_seq: i64,
    remote_change_seq: i64,
    is_recovery: bool,
) -> TopicTransitionDecision {
    let adopted = current.version().adopt(&version);

    if is_recovery {
        // Recovery from deleted/archived/unbound always purges ALL stale remote rows
        // (preserving local unsynced & active_generations) so Empty cache never exposes stale fragments.
        return TopicTransitionDecision::Apply {
            next_state: TopicCacheState::Empty {
                version: adopted,
                remote_count,
            },
            purge_before_upsert: true,
            history_reset: false,
            accept_only_ranges: None,
            needs_refresh: false,
        };
    }

    let order = current.version().compare_incoming(&version);
    if order == VersionOrder::Stale {
        return TopicTransitionDecision::IgnoreStale;
    }

    let seq_floor = current.monotonic_seq_floor();
    let reset_by_seq = seq_floor > 0 && version.reset_seq > seq_floor;
    let reset_by_ver = order == VersionOrder::ForwardReset;

    if reset_by_ver || reset_by_seq {
        let had_cache = current.has_cached_remote();
        return TopicTransitionDecision::Apply {
            next_state: TopicCacheState::Empty {
                version: adopted,
                remote_count,
            },
            purge_before_upsert: had_cache,
            history_reset: had_cache,
            accept_only_ranges: None,
            needs_refresh: false,
        };
    }

    // No history reset: preserve existing cache state clamped to the new `remote_count`.
    if remote_count == 0 {
        let had_cache = current.has_cached_remote();
        let next_state = match current {
            TopicCacheState::Full { synced_seq, .. } if *synced_seq > 0 => TopicCacheState::Full {
                version: adopted,
                remote_count: 0,
                synced_seq: *synced_seq,
            },
            _ => TopicCacheState::Empty {
                version: adopted,
                remote_count: 0,
            },
        };
        return TopicTransitionDecision::Apply {
            next_state,
            purge_before_upsert: had_cache,
            history_reset: false,
            accept_only_ranges: None,
            needs_refresh: false,
        };
    }

    let next_state = match current {
        TopicCacheState::Empty { .. } => TopicCacheState::Empty {
            version: adopted,
            remote_count,
        },
        TopicCacheState::Full {
            synced_seq,
            remote_count: old_count,
            ..
        } => {
            if *old_count == 0 && remote_count > 0 && *synced_seq == 0 {
                TopicCacheState::Empty {
                    version: adopted,
                    remote_count,
                }
            } else {
                // Keep `Full { synced_seq }`; `synced_seq < remote_change_seq` drives incremental
                // delta or bulk catchup cleanly without losing the `[0..old_count-1]` prefix.
                TopicCacheState::Full {
                    version: adopted,
                    remote_count,
                    synced_seq: *synced_seq,
                }
            }
        }
        TopicCacheState::Partial {
            tail_lo,
            tail_seq,
            around,
            ..
        } => {
            // An `around` mid-history island carries no per-island causal seq; clear it
            // automatically whenever DirectoryUpdate observes `remote_change_seq` growth.
            let next_around = if remote_change_seq > prev_remote_change_seq {
                None
            } else {
                *around
            };
            TopicCacheState::normalize(adopted, remote_count, *tail_lo, *tail_seq, next_around)
        }
    };

    TopicTransitionDecision::Apply {
        next_state,
        purge_before_upsert: false,
        history_reset: false,
        accept_only_ranges: None,
        needs_refresh: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn decide_slice_page(
    current: &TopicCacheState,
    direction: SliceDirection,
    version: WatermarkVersion,
    remote_count: i64,
    topic_seq: i64,
    range_start: Option<i64>,
    range_end: Option<i64>,
    server_history_reset: bool,
) -> TopicTransitionDecision {
    let order = current.version().compare_incoming(&version);
    if order == VersionOrder::Stale {
        return TopicTransitionDecision::IgnoreStale;
    }

    let seq_floor = current.monotonic_seq_floor();
    let forward_reset = order == VersionOrder::ForwardReset;
    if !forward_reset && !server_history_reset && seq_floor > 0 && topic_seq > 0 && topic_seq < seq_floor
    {
        return TopicTransitionDecision::IgnoreStale;
    }

    let adopted = current.version().adopt(&version);
    let reset_seq_advanced = seq_floor > 0 && version.reset_seq > seq_floor;
    let needs_reset =
        server_history_reset || (current.has_cached_remote() && (forward_reset || reset_seq_advanced));

    if needs_reset && matches!(direction, SliceDirection::Older | SliceDirection::Newer) {
        // Older/Newer ordinal cursor belonged to the pre-reset history; purge & fall back to Latest.
        return TopicTransitionDecision::ResetAndFallback {
            next_state: TopicCacheState::Empty {
                version: adopted,
                remote_count,
            },
            history_reset: true,
            purge_remote: current.has_cached_remote(),
        };
    }

    if remote_count == 0 {
        let base_seq = if needs_reset { 0 } else { current.full_synced_seq() };
        return TopicTransitionDecision::Apply {
            next_state: TopicCacheState::Full {
                version: adopted,
                remote_count: 0,
                synced_seq: base_seq.max(topic_seq),
            },
            purge_before_upsert: current.has_cached_remote(),
            history_reset: needs_reset,
            accept_only_ranges: None,
            needs_refresh: false,
        };
    }

    let (mut tail_lo, mut tail_seq, mut around) = if needs_reset {
        (None, 0_i64, None)
    } else {
        match current {
            TopicCacheState::Empty { .. } => (None, 0, None),
            TopicCacheState::Full { synced_seq, .. } => (Some(0), *synced_seq, None),
            TopicCacheState::Partial {
                tail_lo,
                tail_seq,
                around,
                ..
            } => (*tail_lo, *tail_seq, *around),
        }
    };

    // Clamp existing ranges to new remote_count before merging the incoming slice.
    tail_lo = tail_lo.filter(|&lo| lo >= 0 && lo < remote_count);
    if tail_lo.is_none() {
        tail_seq = 0;
    }
    around = around.and_then(|r| r.clamp(remote_count));

    let slice = range_start
        .zip(range_end)
        .and_then(|(lo, hi)| OrdinalRange::new(lo, hi))
        .and_then(|r| r.clamp(remote_count));

    if let Some(s) = slice {
        match direction {
            SliceDirection::Latest => {
                if s.hi + 1 >= remote_count {
                    let prev_tail_seq = tail_seq;
                    // Only keep an older tail prefix below `s.lo` if no edits occurred since `tail_seq`;
                    // otherwise `Latest` only authoritatively covers `[s.lo .. remote_count - 1]`.
                    let next_lo = match tail_lo {
                        Some(cur_lo)
                            if cur_lo < s.lo && prev_tail_seq >= topic_seq && prev_tail_seq > 0 =>
                        {
                            cur_lo
                        }
                        Some(cur_lo) if s.lo <= cur_lo => s.lo,
                        _ => s.lo,
                    };
                    let next_tail_seq = prev_tail_seq.max(topic_seq);
                    let jumped_tail_seq = next_tail_seq > prev_tail_seq || prev_tail_seq == 0;
                    tail_lo = Some(next_lo);
                    tail_seq = next_tail_seq;
                    if let Some(ar) = around {
                        // Drop `around` if `Latest` jumped `tail_seq` without covering `around`,
                        // preventing an unverified mid-history island from surviving behind the
                        // newly advanced `tail_seq`.
                        if ar.lo >= next_lo || jumped_tail_seq {
                            around = None;
                        } else if ar.hi >= next_lo {
                            around = OrdinalRange::new(ar.lo, next_lo - 1);
                        }
                    }
                } else {
                    around = Some(s);
                }
            }
            SliceDirection::Older => {
                if let Some(tl) = tail_lo {
                    if s.hi.saturating_add(1) >= tl && s.lo <= tl {
                        let new_tl = s.lo;
                        tail_lo = Some(new_tl);
                        // Conservative causal floor across old tail & newly loaded older prefix:
                        // guarantees `Full` promotion never misses an edit in the prior tail.
                        tail_seq = if tail_seq > 0 && topic_seq > 0 {
                            tail_seq.min(topic_seq)
                        } else {
                            tail_seq.max(topic_seq)
                        };
                    } else if let Some(ar) = around {
                        if let Some(merged) = ar.merge_if_adjacent(s) {
                            around = Some(merged);
                        } else {
                            around = Some(s);
                        }
                    } else {
                        around = Some(s);
                    }
                } else if let Some(ar) = around {
                    if let Some(merged) = ar.merge_if_adjacent(s) {
                        around = Some(merged);
                    } else {
                        around = Some(s);
                    }
                } else if s.hi + 1 >= remote_count {
                    tail_lo = Some(s.lo);
                    tail_seq = topic_seq;
                } else {
                    around = Some(s);
                }
            }
            SliceDirection::Newer => {
                if let Some(ar) = around {
                    let merged_ar = ar.merge_if_adjacent(s).unwrap_or(s);
                    if let Some(tl) = tail_lo {
                        if merged_ar.hi.saturating_add(1) >= tl {
                            tail_lo = Some(tl.min(merged_ar.lo));
                            tail_seq = if tail_seq > 0 && topic_seq > 0 {
                                tail_seq.min(topic_seq)
                            } else {
                                tail_seq.max(topic_seq)
                            };
                            around = None;
                        } else {
                            around = Some(merged_ar);
                        }
                    } else if merged_ar.hi + 1 >= remote_count {
                        tail_lo = Some(merged_ar.lo);
                        tail_seq = topic_seq;
                        around = None;
                    } else {
                        around = Some(merged_ar);
                    }
                } else if s.hi + 1 >= remote_count {
                    tail_lo = Some(tail_lo.map_or(s.lo, |tl| tl.min(s.lo)));
                    tail_seq = if tail_seq > 0 && topic_seq > 0 {
                        tail_seq.min(topic_seq)
                    } else {
                        tail_seq.max(topic_seq)
                    };
                } else {
                    around = Some(s);
                }
            }
            SliceDirection::Around => {
                if let Some(tl) = tail_lo {
                    if s.hi.saturating_add(1) >= tl {
                        tail_lo = Some(tl.min(s.lo));
                        tail_seq = if tail_seq > 0 && topic_seq > 0 {
                            tail_seq.min(topic_seq)
                        } else {
                            tail_seq.max(topic_seq)
                        };
                    } else if let Some(ar) = around {
                        around = Some(ar.merge_if_adjacent(s).unwrap_or(s));
                    } else {
                        around = Some(s);
                    }
                } else if s.hi + 1 >= remote_count {
                    tail_lo = Some(s.lo);
                    tail_seq = topic_seq;
                    around = None;
                } else if let Some(ar) = around {
                    around = Some(ar.merge_if_adjacent(s).unwrap_or(s));
                } else {
                    around = Some(s);
                }
            }
        }
    }

    let next_state = TopicCacheState::normalize(adopted, remote_count, tail_lo, tail_seq, around);
    TopicTransitionDecision::Apply {
        next_state,
        purge_before_upsert: needs_reset && current.has_cached_remote(),
        history_reset: needs_reset,
        accept_only_ranges: None,
        needs_refresh: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn decide_incremental_delta(
    current: &TopicCacheState,
    version: WatermarkVersion,
    remote_count: i64,
    topic_seq: i64,
    incoming_ordinals: &[i64],
    _has_deletions: bool,
    server_history_reset: bool,
    too_many_changes: bool,
) -> TopicTransitionDecision {
    let order = current.version().compare_incoming(&version);
    if order == VersionOrder::Stale {
        return TopicTransitionDecision::IgnoreStale;
    }

    let seq_floor = current.monotonic_seq_floor();
    let forward_reset = order == VersionOrder::ForwardReset;
    if !forward_reset && !server_history_reset && seq_floor > 0 && topic_seq > 0 && topic_seq < seq_floor
    {
        return TopicTransitionDecision::IgnoreStale;
    }

    let adopted = current.version().adopt(&version);
    let reset_seq_advanced = seq_floor > 0 && version.reset_seq > seq_floor;
    if server_history_reset || forward_reset || reset_seq_advanced {
        return TopicTransitionDecision::ResetAndFallback {
            next_state: TopicCacheState::Empty {
                version: adopted,
                remote_count,
            },
            history_reset: true,
            purge_remote: current.has_cached_remote(),
        };
    }

    if too_many_changes {
        return TopicTransitionDecision::ResetAndFallback {
            next_state: TopicCacheState::Empty {
                version: adopted,
                remote_count,
            },
            history_reset: false,
            purge_remote: current.has_cached_remote(),
        };
    }

    match current {
        TopicCacheState::Empty { .. } | TopicCacheState::Partial { tail_lo: None, .. } => {
            TopicTransitionDecision::ResetAndFallback {
                next_state: TopicCacheState::Empty {
                    version: adopted,
                    remote_count,
                },
                history_reset: false,
                purge_remote: current.has_cached_remote(),
            }
        }
        TopicCacheState::Full {
            synced_seq,
            remote_count: old_count,
            ..
        } => {
            if remote_count == 0 {
                return TopicTransitionDecision::Apply {
                    next_state: TopicCacheState::Full {
                        version: adopted,
                        remote_count: 0,
                        synced_seq: (*synced_seq).max(topic_seq),
                    },
                    purge_before_upsert: *old_count > 0,
                    history_reset: false,
                    accept_only_ranges: None,
                    needs_refresh: false,
                };
            }
            // Defensive hole check: if remote grew, the delta must contain at least one appended
            // ordinal at `>= old_count` (otherwise fall back cleanly rather than creating a gap).
            if remote_count > *old_count
                && !incoming_ordinals.iter().any(|&o| o >= *old_count)
            {
                return TopicTransitionDecision::ResetAndFallback {
                    next_state: TopicCacheState::Empty {
                        version: adopted,
                        remote_count,
                    },
                    history_reset: false,
                    purge_remote: true,
                };
            }
            TopicTransitionDecision::Apply {
                next_state: TopicCacheState::Full {
                    version: adopted,
                    remote_count,
                    synced_seq: (*synced_seq).max(topic_seq),
                },
                purge_before_upsert: false,
                history_reset: false,
                accept_only_ranges: None,
                needs_refresh: false,
            }
        }
        TopicCacheState::Partial {
            tail_lo: Some(tl),
            tail_seq,
            around,
            remote_count: old_count,
            ..
        } => {
            if remote_count == 0 {
                return TopicTransitionDecision::Apply {
                    next_state: TopicCacheState::Full {
                        version: adopted,
                        remote_count: 0,
                        synced_seq: (*tail_seq).max(topic_seq),
                    },
                    purge_before_upsert: true,
                    history_reset: false,
                    accept_only_ranges: None,
                    needs_refresh: false,
                };
            }
            if *tl >= remote_count {
                // Topic shrank past our entire cached tail; reset and fetch fresh Latest.
                return TopicTransitionDecision::ResetAndFallback {
                    next_state: TopicCacheState::Empty {
                        version: adopted,
                        remote_count,
                    },
                    history_reset: false,
                    purge_remote: true,
                };
            }
            if remote_count > *old_count
                && !incoming_ordinals.iter().any(|&o| o >= *old_count)
            {
                return TopicTransitionDecision::ResetAndFallback {
                    next_state: TopicCacheState::Empty {
                        version: adopted,
                        remote_count,
                    },
                    history_reset: false,
                    purge_remote: true,
                };
            }

            let mut accept = Vec::with_capacity(2);
            if let Some(tail) = OrdinalRange::new(*tl, remote_count - 1) {
                accept.push(tail);
            }
            let next_around = around.and_then(|a| a.clamp(*tl));
            if let Some(ar) = next_around {
                accept.push(ar);
            }

            let next_state = TopicCacheState::normalize(
                adopted,
                remote_count,
                Some(*tl),
                (*tail_seq).max(topic_seq),
                next_around,
            );
            TopicTransitionDecision::Apply {
                next_state,
                purge_before_upsert: false,
                history_reset: false,
                accept_only_ranges: Some(accept),
                needs_refresh: false,
            }
        }
    }
}

fn decide_bulk_full(
    current: &TopicCacheState,
    version: WatermarkVersion,
    remote_count: i64,
    topic_seq: i64,
    range_start: Option<i64>,
    range_end: Option<i64>,
) -> TopicTransitionDecision {
    let order = current.version().compare_incoming(&version);
    if order == VersionOrder::Stale {
        return TopicTransitionDecision::IgnoreStale;
    }
    let forward_reset = order == VersionOrder::ForwardReset;
    let seq_floor = current.monotonic_seq_floor();
    if !forward_reset && seq_floor > 0 && topic_seq > 0 && topic_seq < seq_floor {
        return TopicTransitionDecision::IgnoreStale;
    }

    let adopted = current.version().adopt(&version);
    let history_reset = forward_reset && current.has_cached_remote();

    if remote_count == 0 {
        return TopicTransitionDecision::Apply {
            next_state: TopicCacheState::Full {
                version: adopted,
                remote_count: 0,
                synced_seq: topic_seq,
            },
            purge_before_upsert: false,
            history_reset,
            accept_only_ranges: None,
            needs_refresh: false,
        };
    }

    // Never swallow holes if the server returned a truncated range (`range_start > 0` or `range_end < remote_count - 1`).
    let next_state = match (range_start, range_end) {
        (Some(lo), Some(hi)) if lo > 0 || hi + 1 < remote_count => {
            let clamped = OrdinalRange::new(lo, hi).and_then(|r| r.clamp(remote_count));
            match clamped {
                Some(r) if r.hi + 1 >= remote_count => TopicCacheState::normalize(
                    adopted,
                    remote_count,
                    Some(r.lo),
                    topic_seq,
                    None,
                ),
                Some(r) => TopicCacheState::normalize(adopted, remote_count, None, 0, Some(r)),
                None => TopicCacheState::Empty {
                    version: adopted,
                    remote_count,
                },
            }
        }
        _ => TopicCacheState::Full {
            version: adopted,
            remote_count,
            synced_seq: topic_seq,
        },
    };

    TopicTransitionDecision::Apply {
        next_state,
        purge_before_upsert: false,
        history_reset,
        accept_only_ranges: None,
        needs_refresh: false,
    }
}

fn decide_bulk_incremental(
    current: &TopicCacheState,
    version: WatermarkVersion,
    remote_count: i64,
    topic_seq: i64,
) -> TopicTransitionDecision {
    let order = current.version().compare_incoming(&version);
    if order == VersionOrder::Stale {
        return TopicTransitionDecision::IgnoreStale;
    }
    let adopted = current.version().adopt(&version);
    if order == VersionOrder::ForwardReset {
        return TopicTransitionDecision::ResetAndFallback {
            next_state: TopicCacheState::Empty {
                version: adopted,
                remote_count,
            },
            history_reset: true,
            purge_remote: current.has_cached_remote(),
        };
    }
    let seq_floor = current.monotonic_seq_floor();
    if seq_floor > 0 && topic_seq > 0 && topic_seq < seq_floor {
        return TopicTransitionDecision::IgnoreStale;
    }

    match current {
        TopicCacheState::Full { synced_seq, .. } => TopicTransitionDecision::Apply {
            next_state: TopicCacheState::Full {
                version: adopted,
                remote_count,
                synced_seq: (*synced_seq).max(topic_seq),
            },
            purge_before_upsert: false,
            history_reset: false,
            accept_only_ranges: None,
            needs_refresh: false,
        },
        _ if remote_count == 0 => TopicTransitionDecision::Apply {
            next_state: TopicCacheState::Full {
                version: adopted,
                remote_count: 0,
                synced_seq: topic_seq,
            },
            purge_before_upsert: current.has_cached_remote(),
            history_reset: false,
            accept_only_ranges: None,
            needs_refresh: false,
        },
        // Never allow an incremental bulk frame to falsely promote a Partial/Empty cache to Full.
        _ => TopicTransitionDecision::ResetAndFallback {
            next_state: TopicCacheState::Empty {
                version: adopted,
                remote_count,
            },
            history_reset: false,
            purge_remote: current.has_cached_remote(),
        },
    }
}

fn decide_turn_end(
    current: &TopicCacheState,
    version: Option<WatermarkVersion>,
    remote_ordinal: i64,
    topic_seq: Option<i64>,
    remote_change_seq: i64,
) -> TopicTransitionDecision {
    if remote_ordinal < 0 {
        return TopicTransitionDecision::IgnoreStale;
    }

    let adopted = if let Some(ref v) = version {
        match current.version().compare_incoming(v) {
            VersionOrder::Stale | VersionOrder::ForwardReset => {
                // Reject stale pre-reset turn_ends AND defer forward-reset turn_ends to full reconcile.
                return TopicTransitionDecision::IgnoreStale;
            }
            VersionOrder::Same => current.version().adopt(v),
        }
    } else {
        current.version().clone()
    };

    let prev_count = current.remote_count();
    let next_count = prev_count.max(remote_ordinal.saturating_add(1));
    let tail_contiguous = match current {
        TopicCacheState::Partial {
            tail_lo: Some(tl), ..
        } => remote_ordinal.saturating_add(1) >= *tl,
        _ => true,
    };
    let can_advance_seq = current.is_tail_up_to_date(remote_change_seq)
        && remote_ordinal <= prev_count
        && tail_contiguous;
    let bumped_seq = topic_seq.map(|s| s.max(0));
    let needs_refresh = !can_advance_seq;

    let next_state = match current {
        TopicCacheState::Full { synced_seq, .. } => {
            let next_synced = if can_advance_seq {
                bumped_seq.map_or(*synced_seq, |s| (*synced_seq).max(s))
            } else {
                // Either tail was behind `remote_change_seq` or a gap exists before `remote_ordinal`:
                // expand `remote_count` so this message is IMMEDIATELY visible in read clamp,
                // keep `synced_seq` unchanged, and trigger `needs_refresh` to close the gap.
                *synced_seq
            };
            TopicCacheState::Full {
                version: adopted,
                remote_count: next_count,
                synced_seq: next_synced,
            }
        }
        TopicCacheState::Partial {
            tail_lo,
            tail_seq,
            around,
            ..
        } => {
            let next_tail_lo = match *tail_lo {
                Some(tl) if remote_ordinal == tl - 1 => Some(remote_ordinal),
                Some(tl) => Some(tl),
                None if remote_ordinal.saturating_add(1) >= next_count => Some(remote_ordinal),
                None => None,
            };
            let next_tail_seq = if can_advance_seq {
                bumped_seq.map_or(*tail_seq, |s| (*tail_seq).max(s))
            } else {
                *tail_seq
            };
            TopicCacheState::normalize(
                adopted,
                next_count,
                next_tail_lo,
                next_tail_seq,
                *around,
            )
        }
        TopicCacheState::Empty { .. } => {
            let next_tail_lo =
                (remote_ordinal.saturating_add(1) >= next_count).then_some(remote_ordinal);
            let next_tail_seq = if can_advance_seq {
                bumped_seq.unwrap_or(0)
            } else {
                0
            };
            TopicCacheState::normalize(adopted, next_count, next_tail_lo, next_tail_seq, None)
        }
    };

    TopicTransitionDecision::Apply {
        next_state,
        purge_before_upsert: false,
        history_reset: false,
        accept_only_ranges: None,
        needs_refresh,
    }
}

fn decide_local_continuation_fork(
    current: &TopicCacheState,
    version: Option<WatermarkVersion>,
    remote_count: i64,
    topic_seq: i64,
    remote_change_seq: i64,
    assigned_range: Option<OrdinalRange>,
    is_new_fork_topic: bool,
) -> TopicTransitionDecision {
    if !is_new_fork_topic {
        if let Some(ref v) = version {
            if current.version().compare_incoming(v) == VersionOrder::Stale {
                return TopicTransitionDecision::IgnoreStale;
            }
        }
    }
    let forward_reset = !is_new_fork_topic
        && version
            .as_ref()
            .is_some_and(|v| current.version().compare_incoming(v) == VersionOrder::ForwardReset);
    let adopted = version
        .as_ref()
        .map_or_else(|| current.version().clone(), |v| current.version().adopt(v));

    if remote_count == 0 {
        let can_advance_empty = is_new_fork_topic
            || (!forward_reset && current.is_tail_up_to_date(remote_change_seq));
        let prev_seq = current.full_synced_seq();
        return TopicTransitionDecision::Apply {
            next_state: TopicCacheState::Full {
                version: adopted,
                remote_count: 0,
                synced_seq: if can_advance_empty {
                    prev_seq.max(topic_seq)
                } else {
                    prev_seq
                },
            },
            purge_before_upsert: false,
            history_reset: false,
            accept_only_ranges: None,
            needs_refresh: !can_advance_empty,
        };
    }

    if is_new_fork_topic {
        let next_state = match assigned_range.and_then(|r| r.clamp(remote_count)) {
            Some(r) if r.lo == 0 && r.hi + 1 >= remote_count => TopicCacheState::Full {
                version: adopted,
                remote_count,
                synced_seq: topic_seq,
            },
            Some(r) if r.hi + 1 >= remote_count => {
                TopicCacheState::normalize(adopted, remote_count, Some(r.lo), topic_seq, None)
            }
            Some(r) => TopicCacheState::normalize(adopted, remote_count, None, 0, Some(r)),
            None => TopicCacheState::Empty {
                version: adopted,
                remote_count,
            },
        };
        let needs_refresh = !next_state.is_fully_loaded();
        return TopicTransitionDecision::Apply {
            next_state,
            purge_before_upsert: false,
            history_reset: false,
            accept_only_ranges: None,
            needs_refresh,
        };
    }

    // In-place `turns/append` or `promote_submitted_question` on an existing topic:
    // ONLY advance `synced_seq` / `tail_seq` (with `needs_refresh = false`) when
    // `current.is_tail_up_to_date(remote_change_seq) && new_lo <= prev_count` (and the assigned
    // range reaches the new tail without a forward version reset); otherwise retain the prior
    // `synced_seq` / `tail_seq` and force `needs_refresh = true`.
    let prev_count = current.remote_count();
    let clamped = assigned_range.and_then(|r| r.clamp(remote_count));

    if forward_reset {
        let next_state = match clamped {
            Some(r) if r.hi + 1 >= remote_count => {
                TopicCacheState::normalize(adopted, remote_count, Some(r.lo), 0, None)
            }
            Some(r) => TopicCacheState::normalize(adopted, remote_count, None, 0, Some(r)),
            None => TopicCacheState::Empty {
                version: adopted,
                remote_count,
            },
        };
        return TopicTransitionDecision::Apply {
            next_state,
            purge_before_upsert: false,
            history_reset: false,
            accept_only_ranges: None,
            needs_refresh: true,
        };
    }

    let Some(r) = clamped else {
        let next_state = match current {
            TopicCacheState::Full { synced_seq, .. } => TopicCacheState::Full {
                version: adopted,
                remote_count,
                synced_seq: *synced_seq,
            },
            TopicCacheState::Partial {
                tail_lo,
                tail_seq,
                around,
                ..
            } => TopicCacheState::normalize(adopted, remote_count, *tail_lo, *tail_seq, *around),
            TopicCacheState::Empty { .. } => TopicCacheState::Empty {
                version: adopted,
                remote_count,
            },
        };
        return TopicTransitionDecision::Apply {
            next_state,
            purge_before_upsert: false,
            history_reset: false,
            accept_only_ranges: None,
            needs_refresh: true,
        };
    };

    let reaches_tail = r.hi + 1 >= remote_count;
    let tail_contiguous = match current {
        TopicCacheState::Partial {
            tail_lo: Some(tl), ..
        } => r.lo.saturating_add(1) >= *tl,
        _ => true,
    };
    let can_advance_seq = current.is_tail_up_to_date(remote_change_seq)
        && r.lo <= prev_count
        && tail_contiguous
        && reaches_tail;
    let needs_refresh = !can_advance_seq;

    let next_state = match current {
        TopicCacheState::Full { synced_seq, .. } => TopicCacheState::Full {
            version: adopted,
            remote_count,
            synced_seq: if can_advance_seq {
                (*synced_seq).max(topic_seq)
            } else {
                *synced_seq
            },
        },
        TopicCacheState::Partial {
            tail_lo,
            tail_seq,
            around,
            ..
        } => {
            let next_tl = match *tail_lo {
                Some(tl) if r.lo <= prev_count && tail_contiguous && reaches_tail => {
                    Some(tl.min(r.lo))
                }
                Some(tl) => Some(tl),
                None if reaches_tail => Some(r.lo),
                None => None,
            };
            let next_tail_seq = if can_advance_seq {
                (*tail_seq).max(topic_seq)
            } else {
                *tail_seq
            };
            let next_around = if next_tl.is_none() && !reaches_tail {
                Some(around.map_or(r, |ar| ar.merge_if_adjacent(r).unwrap_or(r)))
            } else {
                *around
            };
            TopicCacheState::normalize(adopted, remote_count, next_tl, next_tail_seq, next_around)
        }
        TopicCacheState::Empty { .. } => {
            if can_advance_seq {
                TopicCacheState::Full {
                    version: adopted,
                    remote_count,
                    synced_seq: topic_seq,
                }
            } else if reaches_tail {
                TopicCacheState::normalize(adopted, remote_count, Some(r.lo), 0, None)
            } else {
                TopicCacheState::normalize(adopted, remote_count, None, 0, Some(r))
            }
        }
    };

    TopicTransitionDecision::Apply {
        next_state,
        purge_before_upsert: false,
        history_reset: false,
        accept_only_ranges: None,
        needs_refresh,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(epoch: &str, reset_seq: i64) -> WatermarkVersion {
        WatermarkVersion::new(epoch, reset_seq)
    }

    #[test]
    fn partial_tail_supports_since_seq_and_older_promotes_atomically_to_full() {
        let empty = TopicCacheState::Empty {
            version: v("ep1", 0),
            remote_count: 60,
        };

        // 1. Hot-path Latest(30) -> Partial with tail_lo=30, tail_seq=100 (NOT Full, last_synced_seq=0)
        let d1 = decide_topic_transition(
            &empty,
            TopicTransitionEvent::SlicePage {
                direction: SliceDirection::Latest,
                version: v("ep1", 0),
                remote_count: 60,
                topic_seq: 100,
                range_start: Some(30),
                range_end: Some(59),
                server_history_reset: false,
            },
        );
        let partial = match d1 {
            TopicTransitionDecision::Apply { next_state, .. } => next_state,
            other => panic!("expected Apply, got {other:?}"),
        };
        assert!(!partial.is_fully_loaded());
        assert_eq!(partial.full_synced_seq(), 0);
        assert_eq!(partial.effective_since_seq(), Some(100));
        assert!(partial.is_tail_up_to_date(100));
        assert!(partial.needs_full_catchup(100));

        // 2. Lightweight IncrementalDelta on Partial tail advances tail_seq to 110 without full re-fetch
        let d2 = decide_topic_transition(
            &partial,
            TopicTransitionEvent::IncrementalDelta {
                version: v("ep1", 0),
                remote_count: 62,
                topic_seq: 110,
                incoming_ordinals: vec![60, 61],
                has_deletions: false,
                server_history_reset: false,
                too_many_changes: false,
            },
        );
        let partial2 = match d2 {
            TopicTransitionDecision::Apply {
                next_state,
                accept_only_ranges,
                ..
            } => {
                assert_eq!(
                    accept_only_ranges,
                    Some(vec![OrdinalRange { lo: 30, hi: 61 }])
                );
                next_state
            }
            other => panic!("expected Apply, got {other:?}"),
        };
        assert_eq!(partial2.effective_since_seq(), Some(110));
        assert!(!partial2.is_fully_loaded());

        // 3. Older fetches [0..29] -> atomically promotes Partial to Full!
        let d3 = decide_topic_transition(
            &partial2,
            TopicTransitionEvent::SlicePage {
                direction: SliceDirection::Older,
                version: v("ep1", 0),
                remote_count: 62,
                topic_seq: 110,
                range_start: Some(0),
                range_end: Some(29),
                server_history_reset: false,
            },
        );
        let full = match d3 {
            TopicTransitionDecision::Apply { next_state, .. } => next_state,
            other => panic!("expected Apply, got {other:?}"),
        };
        assert!(full.is_fully_loaded());
        assert_eq!(full.full_synced_seq(), 110);
        assert!(!full.needs_full_catchup(110));

        // Round-trip DB columns preserves exact Full state
        let rt = TopicCacheState::from_db(full.to_db());
        assert_eq!(rt, full);
    }

    #[test]
    fn latest_history_reset_applies_atomically_and_stale_versions_ignored() {
        let full = TopicCacheState::Full {
            version: v("ep1", 5),
            remote_count: 20,
            synced_seq: 50,
        };

        // Stale pre-reset response is rejected
        assert_eq!(
            decide_topic_transition(
                &full,
                TopicTransitionEvent::SlicePage {
                    direction: SliceDirection::Latest,
                    version: v("ep1", 4),
                    remote_count: 25,
                    topic_seq: 40,
                    range_start: Some(0),
                    range_end: Some(24),
                    server_history_reset: false,
                }
            ),
            TopicTransitionDecision::IgnoreStale
        );

        // Forward reset on Latest purges & upserts in ONE atomic decision
        let reset = decide_topic_transition(
            &full,
            TopicTransitionEvent::SlicePage {
                direction: SliceDirection::Latest,
                version: v("ep1", 9),
                remote_count: 10,
                topic_seq: 60,
                range_start: Some(0),
                range_end: Some(9),
                server_history_reset: true,
            },
        );
        match reset {
            TopicTransitionDecision::Apply {
                next_state,
                purge_before_upsert,
                history_reset,
                ..
            } => {
                assert!(purge_before_upsert);
                assert!(history_reset);
                assert_eq!(
                    next_state,
                    TopicCacheState::Full {
                        version: v("ep1", 9),
                        remote_count: 10,
                        synced_seq: 60,
                    }
                );
            }
            other => panic!("expected atomic Apply, got {other:?}"),
        }
    }

    #[test]
    fn turn_end_keeps_message_visible_on_gap_and_fork_never_falsely_marks_full() {
        let partial = TopicCacheState::Partial {
            version: v("ep1", 0),
            remote_count: 100,
            tail_lo: Some(70),
            tail_seq: 50,
            around: None,
        };
        // Non-contiguous turn_end (ord=101 while user msg 100 not yet promoted) expands tail_range
        // so ord=101 is visible immediately AND requests refresh without advancing tail_seq.
        match decide_topic_transition(
            &partial,
            TopicTransitionEvent::TurnEnd {
                version: Some(v("ep1", 0)),
                remote_ordinal: 101,
                topic_seq: Some(55),
                remote_change_seq: 50,
            },
        ) {
            TopicTransitionDecision::Apply {
                next_state,
                needs_refresh,
                ..
            } => {
                assert!(needs_refresh);
                assert_eq!(next_state.tail_range(), Some(OrdinalRange { lo: 70, hi: 101 }));
                assert_eq!(next_state.effective_since_seq(), Some(50));
            }
            other => panic!("expected Apply, got {other:?}"),
        }

        // Even when `remote_ordinal <= prev_count`, if `tail_seq < remote_change_seq` (tail behind),
        // `TurnEnd` MUST NOT advance `tail_seq` and MUST set `needs_refresh = true`!
        match decide_topic_transition(
            &partial,
            TopicTransitionEvent::TurnEnd {
                version: Some(v("ep1", 0)),
                remote_ordinal: 100,
                topic_seq: Some(58),
                remote_change_seq: 54,
            },
        ) {
            TopicTransitionDecision::Apply {
                next_state,
                needs_refresh,
                ..
            } => {
                assert!(needs_refresh);
                assert_eq!(next_state.effective_since_seq(), Some(50));
            }
            other => panic!("expected Apply, got {other:?}"),
        }

        // In-place turn append on Partial when tail IS caught up (`remote_change_seq == 50`)
        // advances `tail_seq` to 60 with `needs_refresh = false` and stays Partial.
        match decide_topic_transition(
            &partial,
            TopicTransitionEvent::LocalContinuationFork {
                version: Some(v("ep1", 0)),
                remote_count: 102,
                topic_seq: 60,
                remote_change_seq: 50,
                assigned_range: Some(OrdinalRange { lo: 100, hi: 101 }),
                is_new_fork_topic: false,
            },
        ) {
            TopicTransitionDecision::Apply {
                next_state,
                needs_refresh,
                ..
            } => {
                assert!(!needs_refresh);
                assert!(!next_state.is_fully_loaded());
                assert_eq!(next_state.tail_range(), Some(OrdinalRange { lo: 70, hi: 101 }));
                assert_eq!(next_state.effective_since_seq(), Some(60));
            }
            other => panic!("expected Apply, got {other:?}"),
        }

        // In-place turn append on Partial when tail is behind (`remote_change_seq == 55 > 50`)
        // retains `tail_seq == 50` and sets `needs_refresh = true`.
        match decide_topic_transition(
            &partial,
            TopicTransitionEvent::LocalContinuationFork {
                version: Some(v("ep1", 0)),
                remote_count: 102,
                topic_seq: 60,
                remote_change_seq: 55,
                assigned_range: Some(OrdinalRange { lo: 100, hi: 101 }),
                is_new_fork_topic: false,
            },
        ) {
            TopicTransitionDecision::Apply {
                next_state,
                needs_refresh,
                ..
            } => {
                assert!(needs_refresh);
                assert_eq!(next_state.effective_since_seq(), Some(50));
            }
            other => panic!("expected Apply, got {other:?}"),
        }
    }

    #[test]
    fn partial_around_clears_on_latest_seq_jump_and_directory_seq_growth() {
        let with_around = TopicCacheState::Partial {
            version: v("ep1", 0),
            remote_count: 100,
            tail_lo: Some(70),
            tail_seq: 50,
            around: Some(OrdinalRange { lo: 10, hi: 25 }),
        };

        // Non-contiguous Latest jumping `tail_seq` from 50 -> 60 without covering [10..25] clears `around`.
        match decide_topic_transition(
            &with_around,
            TopicTransitionEvent::SlicePage {
                direction: SliceDirection::Latest,
                version: v("ep1", 0),
                remote_count: 105,
                topic_seq: 60,
                range_start: Some(75),
                range_end: Some(104),
                server_history_reset: false,
            },
        ) {
            TopicTransitionDecision::Apply { next_state, .. } => {
                assert_eq!(next_state.around_range(), None);
                assert_eq!(next_state.effective_since_seq(), Some(60));
            }
            other => panic!("expected Apply, got {other:?}"),
        }

        // DirectoryUpdate observing `remote_change_seq` growth (50 -> 52) clears `around`.
        match decide_topic_transition(
            &with_around,
            TopicTransitionEvent::DirectoryUpdate {
                version: v("ep1", 0),
                remote_count: 101,
                prev_remote_change_seq: 50,
                remote_change_seq: 52,
                is_recovery: false,
            },
        ) {
            TopicTransitionDecision::Apply { next_state, .. } => {
                assert_eq!(next_state.around_range(), None);
            }
            other => panic!("expected Apply, got {other:?}"),
        }
    }
}
