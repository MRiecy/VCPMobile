//! Call-scoped, pre-send ASR aggregation. An offer is not a sent chat message;
//! only a successful claim crosses that boundary.
use super::network::MAX_TEXT_BYTES;
use std::{collections::BTreeMap, sync::Mutex};
use tokio_util::sync::CancellationToken;

pub(super) const MAX_BATCH_PARTS: usize = 512;

struct Part {
    partial: String,
    final_text: Option<String>,
}
struct Batch {
    id: String,
    parts: BTreeMap<u64, Part>,
    offer_id: Option<String>,
    needs_retry: bool,
}
#[derive(Default)]
struct BatchState {
    current: Option<Batch>,
    next_sequence: u64,
    has_claimed: bool,
}

pub(super) struct CallInput {
    pub id: String,
    pub cancel: CancellationToken,
    state: Mutex<BatchState>,
}

#[derive(Clone)]
pub(super) struct Offer {
    pub call_id: String,
    pub offer_id: String,
    pub text: String,
}

pub(super) struct Began {
    pub batch_id: String,
    pub sequence: u64,
    pub barge: bool,
}

pub(super) enum BatchCompletion {
    Pending,
    Empty,
    Offered(Offer),
}

impl CallInput {
    pub fn new(id: String) -> Self {
        Self {
            id,
            cancel: CancellationToken::new(),
            state: Mutex::new(BatchState::default()),
        }
    }

    pub fn begin(&self) -> Result<Began, String> {
        if self.cancel.is_cancelled() {
            return Err(super::network::CANCELLED.into());
        }
        let mut state = self.state.lock().map_err(|error| error.to_string())?;
        if state
            .current
            .as_ref()
            .is_some_and(|batch| batch.parts.len() >= MAX_BATCH_PARTS)
        {
            return Err("连续语音片段已达 128 段，请等待当前输入完成。".into());
        }
        let barge = state.current.is_none() && state.has_claimed;
        if state.current.is_none() {
            state.current = Some(Batch {
                id: uuid::Uuid::new_v4().to_string(),
                parts: BTreeMap::new(),
                offer_id: None,
                needs_retry: false,
            });
        }
        let sequence = state.next_sequence;
        state.next_sequence = state.next_sequence.saturating_add(1);
        let batch = state
            .current
            .as_mut()
            .ok_or_else(|| "语音聚合状态已失效。".to_string())?;
        batch.offer_id = None;
        batch.needs_retry = false;
        batch.parts.insert(
            sequence,
            Part {
                partial: String::new(),
                final_text: None,
            },
        );
        Ok(Began {
            batch_id: batch.id.clone(),
            sequence,
            barge,
        })
    }

    pub fn has_sent_turn(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.current.is_none() && state.has_claimed)
    }

    pub fn partial(
        &self,
        batch_id: &str,
        sequence: u64,
        text: String,
    ) -> Result<Option<String>, String> {
        let mut state = self.state.lock().map_err(|error| error.to_string())?;
        let Some(batch) = state.current.as_mut().filter(|batch| batch.id == batch_id) else {
            return Ok(None);
        };
        let previous = batch
            .parts
            .get(&sequence)
            .map(|part| part.partial.len())
            .unwrap_or(0);
        if batch
            .parts
            .values()
            .map(|part| part.final_text.as_ref().unwrap_or(&part.partial).len())
            .sum::<usize>()
            .saturating_sub(previous)
            .saturating_add(text.len())
            > MAX_TEXT_BYTES
        {
            return Err("待发送的语音转写过长，请分段重试。".into());
        }
        let Some(part) = batch
            .parts
            .get_mut(&sequence)
            .filter(|part| part.final_text.is_none())
        else {
            return Ok(None);
        };
        part.partial = text;
        Ok(Some(join_parts(batch)))
    }

    pub fn complete(
        &self,
        batch_id: &str,
        sequence: u64,
        text: String,
    ) -> Result<BatchCompletion, String> {
        let mut state = self.state.lock().map_err(|error| error.to_string())?;
        let Some(batch) = state.current.as_mut().filter(|batch| batch.id == batch_id) else {
            return Ok(BatchCompletion::Pending);
        };
        let Some(part) = batch.parts.get_mut(&sequence) else {
            return Ok(BatchCompletion::Pending);
        };
        part.final_text = Some(text);
        part.partial = String::new();
        let mut ready = !batch.needs_retry && batch.offer_id.is_none();
        let mut text_bytes = 0;
        for part in batch.parts.values() {
            ready &= part.final_text.is_some();
            let text = part.final_text.as_ref().unwrap_or(&part.partial).trim();
            if !text.is_empty() {
                text_bytes += text.len() + usize::from(text_bytes > 0);
            }
        }
        if text_bytes > MAX_TEXT_BYTES {
            return Err("待发送的语音转写过长，请分段重试。".into());
        }
        if !ready {
            return Ok(BatchCompletion::Pending);
        }
        if text_bytes == 0 {
            state.current = None;
            return Ok(BatchCompletion::Empty);
        }
        let offer = Offer {
            call_id: self.id.clone(),
            offer_id: uuid::Uuid::new_v4().to_string(),
            text: join_parts(batch),
        };
        batch.offer_id = Some(offer.offer_id.clone());
        Ok(BatchCompletion::Offered(offer))
    }

    pub fn fail(&self, batch_id: &str, sequence: u64) {
        if let Ok(mut state) = self.state.lock() {
            if let Some(batch) = state.current.as_mut().filter(|batch| batch.id == batch_id) {
                batch.parts.remove(&sequence);
                batch.offer_id = None;
                // Preserve already recognized preceding speech. A fresh spoken
                // retry can complete it; failure must not silently send a gap.
                batch.needs_retry = true;
            }
        }
    }

    pub fn has_offer(&self, offer_id: &str) -> bool {
        self.state.lock().is_ok_and(|state| {
            state
                .current
                .as_ref()
                .and_then(|batch| batch.offer_id.as_ref())
                .is_some_and(|id| id == offer_id && !self.cancel.is_cancelled())
        })
    }

    pub fn discard_offer(&self, offer_id: &str) {
        if let Ok(mut state) = self.state.lock() {
            if state
                .current
                .as_ref()
                .and_then(|batch| batch.offer_id.as_ref())
                .is_some_and(|id| id == offer_id)
            {
                state.current = None;
            }
        }
    }

    /// Only the call coordinator uses this, while holding its admission lock.
    pub fn claim(&self, offer_id: &str) -> Result<bool, String> {
        let mut state = self.state.lock().map_err(|error| error.to_string())?;
        let current = state
            .current
            .as_ref()
            .and_then(|batch| batch.offer_id.as_ref())
            .is_some_and(|id| id == offer_id && !self.cancel.is_cancelled());
        if current {
            state.current = None;
            state.has_claimed = true;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

fn join_parts(batch: &Batch) -> String {
    let mut joined = String::new();
    for part in batch.parts.values() {
        let text = part.final_text.as_ref().unwrap_or(&part.partial).trim();
        if text.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push(' ');
        }
        joined.push_str(text);
    }
    joined
}
