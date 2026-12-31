//! Cancellation-safe generic `SingleFlight<K, V>` with RAII `Drop` guard.
//!
//! Completely eliminates P0-1 (permanent topic pagination lockout when a Tauri IPC
//! future is dropped/cancelled mid-HTTP): the leader's `Drop` guard removes the key
//! synchronously from the `StdMutex` map on normal exit, error, panic, OR cancellation.

use std::collections::HashMap;
#[cfg(test)]
use std::fmt;
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::watch;

/// Returned by [`SingleFlight::run`] to followers if the in-flight leader was
/// cancelled before producing a result.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlightCancelled;

#[cfg(test)]
impl fmt::Display for FlightCancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "single-flight leader was cancelled before completion")
    }
}

#[cfg(test)]
impl std::error::Error for FlightCancelled {}

type FlightMap<K, V> = Arc<StdMutex<HashMap<K, watch::Receiver<Option<V>>>>>;

struct LeaderDropGuard<K: Eq + Hash, V> {
    map: FlightMap<K, V>,
    key: Option<K>,
}

impl<K: Eq + Hash, V> Drop for LeaderDropGuard<K, V> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            if let Ok(mut guard) = self.map.lock() {
                guard.remove(&key);
            }
        }
    }
}

enum Slot<K: Eq + Hash, V> {
    Leader(watch::Sender<Option<V>>, LeaderDropGuard<K, V>),
    Follower(watch::Receiver<Option<V>>),
}

/// Deduplicates concurrent async operations keyed by `K`.
pub struct SingleFlight<K, V> {
    flights: FlightMap<K, V>,
}

impl<K, V> Default for SingleFlight<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V> SingleFlight<K, V> {
    pub fn new() -> Self {
        Self {
            flights: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    #[cfg(test)]
    pub fn inflight_len(&self) -> usize {
        self.flights
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

impl<K, V> SingleFlight<K, V>
where
    K: Eq + Hash + Clone,
    V: Clone,
{
    fn acquire(&self, key: K) -> Slot<K, V> {
        let mut guard = self.flights.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rx) = guard.get(&key) {
            return Slot::Follower(rx.clone());
        }
        let (tx, rx) = watch::channel(None);
        guard.insert(key.clone(), rx);
        Slot::Leader(
            tx,
            LeaderDropGuard {
                map: self.flights.clone(),
                key: Some(key),
            },
        )
    }

    /// Execute `work` as the single leader for `key`, or join an already-running leader.
    ///
    /// If the leader is cancelled mid-flight, its `LeaderDropGuard` immediately cleans up
    /// `key` and waiting followers receive `Err(FlightCancelled)`.
    #[cfg(test)]
    pub async fn run<F, Fut>(&self, key: K, work: F) -> Result<V, FlightCancelled>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V>,
    {
        match self.acquire(key) {
            Slot::Leader(tx, _guard) => {
                let value = work().await;
                let _ = tx.send(Some(value.clone()));
                Ok(value)
            }
            Slot::Follower(mut rx) => loop {
                if let Some(value) = rx.borrow().clone() {
                    return Ok(value);
                }
                if rx.changed().await.is_err() {
                    return rx.borrow().clone().ok_or(FlightCancelled);
                }
            },
        }
    }

    /// Execute `work` as leader or join an active leader; if the active leader is cancelled
    /// before producing a result, a waiting follower automatically takes over as the new leader
    /// instead of returning a spurious cancellation error.
    pub async fn run_with_takeover<F, Fut>(&self, key: K, mut work: F) -> V
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = V>,
    {
        loop {
            match self.acquire(key.clone()) {
                Slot::Leader(tx, _guard) => {
                    let value = work().await;
                    let _ = tx.send(Some(value.clone()));
                    return value;
                }
                Slot::Follower(mut rx) => {
                    let settled = loop {
                        if let Some(value) = rx.borrow().clone() {
                            break Some(value);
                        }
                        if rx.changed().await.is_err() {
                            break rx.borrow().clone();
                        }
                    };
                    if let Some(value) = settled {
                        return value;
                    }
                    // Leader dropped before sending: loop and take over cleanly.
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[tokio::test]
    async fn cancelled_leader_cleans_slot_and_follower_takes_over() {
        let sf = Arc::new(SingleFlight::<String, usize>::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());

        // Start leader 1 and drop/cancel it mid-flight.
        {
            let sf1 = sf.clone();
            let calls1 = calls.clone();
            let entered1 = entered.clone();
            let gate1 = gate.clone();
            let leader = tokio::spawn(async move {
                sf1.run("topic-1".to_string(), || async move {
                    calls1.fetch_add(1, Ordering::SeqCst);
                    entered1.notify_one();
                    gate1.notified().await;
                    100
                })
                .await
            });
            entered.notified().await;
            assert_eq!(sf.inflight_len(), 1);

            // Start a takeover follower while leader 1 is blocked.
            let sf2 = sf.clone();
            let calls2 = calls.clone();
            let follower = tokio::spawn(async move {
                sf2.run_with_takeover("topic-1".to_string(), || {
                    let c = calls2.clone();
                    async move { c.fetch_add(1, Ordering::SeqCst) + 1 }
                })
                .await
            });
            tokio::task::yield_now().await;

            // Abort leader 1 -> Drop guard frees slot -> follower takes over and completes!
            leader.abort();
            let _ = leader.await;

            let result = follower.await.expect("follower completes");
            assert_eq!(result, 2);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert_eq!(sf.inflight_len(), 0);
        }

        // Subsequent caller is never locked out.
        let next = sf
            .run("topic-1".to_string(), || async { 42 })
            .await
            .expect("next call succeeds");
        assert_eq!(next, 42);
        assert_eq!(sf.inflight_len(), 0);
    }

    #[tokio::test]
    async fn deduplicates_concurrent_callers_into_one_execution() {
        let sf = Arc::new(SingleFlight::<&'static str, &'static str>::new());
        let hits = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Notify::new());

        let (a, b) = tokio::join!(
            {
                let sf = sf.clone();
                let hits = hits.clone();
                let barrier = barrier.clone();
                async move {
                    sf.run("k", || async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        barrier.notify_one();
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                        "ok"
                    })
                    .await
                }
            },
            {
                let sf = sf.clone();
                let hits = hits.clone();
                let barrier = barrier.clone();
                async move {
                    barrier.notified().await;
                    sf.run("k", || async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "second"
                    })
                    .await
                }
            }
        );

        assert_eq!(a.unwrap(), "ok");
        assert_eq!(b.unwrap(), "ok");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(sf.inflight_len(), 0);
    }
}
