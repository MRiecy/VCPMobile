//! Normalized watermark version value object: `(hub_epoch, history_reset_seq)`.
//!
//! Replaces string concatenation/parsing of `"<hub_epoch>:<history_reset_seq>"`
//! across all Hub sync paths with an explicit partial-order comparison.

use std::cmp::Ordering;

/// Authoritative watermark lineage pair for a Hub-synced topic.
///
/// - `epoch`: unique server database instance identifier (`hubEpoch` string, empty when unanchored).
/// - `reset_seq`: monotonically non-decreasing history-reset sequence within `epoch` (`>= 0`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WatermarkVersion {
    pub epoch: String,
    pub reset_seq: i64,
}

/// Partial-order comparison between a local [`WatermarkVersion`] and an incoming server version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionOrder {
    /// Incoming version belongs to the same epoch with strictly smaller `reset_seq`
    /// (e.g. a stale pre-delete in-flight HTTP response). Callers MUST reject it.
    Stale,
    /// Same lineage (or adopting the first anchor from an unanchored state).
    Same,
    /// Strictly newer `reset_seq` in the same epoch, OR a different server `epoch`.
    ForwardReset,
}

impl WatermarkVersion {
    pub fn new(epoch: impl Into<String>, reset_seq: i64) -> Self {
        Self {
            epoch: epoch.into().trim().to_string(),
            reset_seq: reset_seq.max(0),
        }
    }

    pub fn unanchored() -> Self {
        Self {
            epoch: String::new(),
            reset_seq: 0,
        }
    }

    /// Compare an incoming server watermark version against `self` (local state).
    pub fn compare_incoming(&self, incoming: &Self) -> VersionOrder {
        let local_epoch = self.epoch.trim();
        let in_epoch = incoming.epoch.trim();
        let local_reset = self.reset_seq.max(0);
        let in_reset = incoming.reset_seq.max(0);

        if local_epoch.is_empty() {
            // Unanchored local topic: adopt incoming epoch on equal reset_seq, or signal
            // ForwardReset if incoming already carries a non-zero reset_seq above local.
            return if in_reset > local_reset {
                VersionOrder::ForwardReset
            } else {
                VersionOrder::Same
            };
        }

        if in_epoch.is_empty() {
            // Incoming frame omitted hub_epoch: fall back to reset_seq comparison only.
            return match in_reset.cmp(&local_reset) {
                Ordering::Less => VersionOrder::Stale,
                Ordering::Equal => VersionOrder::Same,
                Ordering::Greater => VersionOrder::ForwardReset,
            };
        }

        if local_epoch != in_epoch {
            return VersionOrder::ForwardReset;
        }

        match in_reset.cmp(&local_reset) {
            Ordering::Less => VersionOrder::Stale,
            Ordering::Equal => VersionOrder::Same,
            Ordering::Greater => VersionOrder::ForwardReset,
        }
    }

    /// Produce the next persisted version after accepting `incoming` (never erasing a known epoch
    /// when `incoming.epoch` is empty).
    pub fn adopt(&self, incoming: &Self) -> Self {
        let in_epoch = incoming.epoch.trim();
        let next_epoch = if in_epoch.is_empty() {
            self.epoch.trim().to_string()
        } else {
            in_epoch.to_string()
        };
        let next_reset = if !in_epoch.is_empty()
            && !self.epoch.trim().is_empty()
            && self.epoch.trim() != in_epoch
        {
            incoming.reset_seq.max(0)
        } else {
            self.reset_seq.max(0).max(incoming.reset_seq.max(0))
        };
        Self {
            epoch: next_epoch,
            reset_seq: next_reset,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_order_rejects_stale_and_detects_forward_and_epoch_switch() {
        let v1 = WatermarkVersion::new("ep-1", 5);
        assert_eq!(
            v1.compare_incoming(&WatermarkVersion::new("ep-1", 4)),
            VersionOrder::Stale
        );
        assert_eq!(
            v1.compare_incoming(&WatermarkVersion::new("ep-1", 5)),
            VersionOrder::Same
        );
        assert_eq!(
            v1.compare_incoming(&WatermarkVersion::new("ep-1", 6)),
            VersionOrder::ForwardReset
        );
        assert_eq!(
            v1.compare_incoming(&WatermarkVersion::new("ep-2", 0)),
            VersionOrder::ForwardReset
        );

        let unanchored = WatermarkVersion::unanchored();
        assert_eq!(
            unanchored.compare_incoming(&WatermarkVersion::new("ep-1", 0)),
            VersionOrder::Same
        );
        assert_eq!(
            unanchored.compare_incoming(&WatermarkVersion::new("ep-1", 3)),
            VersionOrder::ForwardReset
        );
    }

    #[test]
    fn adopt_preserves_epoch_when_incoming_empty_and_resets_on_epoch_switch() {
        let v1 = WatermarkVersion::new("ep-1", 10);
        assert_eq!(
            v1.adopt(&WatermarkVersion::new("", 10)),
            WatermarkVersion::new("ep-1", 10)
        );
        assert_eq!(
            v1.adopt(&WatermarkVersion::new("ep-2", 0)),
            WatermarkVersion::new("ep-2", 0)
        );
        assert_eq!(
            v1.adopt(&WatermarkVersion::new("ep-1", 15)),
            WatermarkVersion::new("ep-1", 15)
        );
    }
}
