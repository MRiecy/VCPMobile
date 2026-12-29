use super::lifecycle_state::LifecycleState;
use futures_util::{FutureExt, Sink, SinkExt, Stream, StreamExt};
use std::future::pending;
use std::time::Duration;
use tauri::{AppHandle, Manager, Runtime};
use tokio::sync::watch;
use tokio::time::{sleep, sleep_until, Instant};
use tokio_tungstenite::tungstenite::{Error as WebSocketError, Message};

const HEARTBEAT: Duration = Duration::from_secs(15);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub(crate) struct WsActivity {
    foreground: bool,
    chats: usize,
    pub(crate) probe_epoch: u64,
}

impl WsActivity {
    pub(crate) fn maintain(self) -> bool {
        self.foreground || self.chats != 0
    }

    fn set_foreground(&mut self, foreground: bool) {
        if foreground && !self.foreground {
            self.probe_epoch = self.probe_epoch.wrapping_add(1);
        }
        self.foreground = foreground;
    }
}

#[derive(Clone)]
pub(super) struct WsActivityPolicy(watch::Sender<WsActivity>);

impl WsActivityPolicy {
    pub(super) fn acquire_chat(&self) -> ChatActivityGuard {
        self.update(|state| state.chats += 1);
        ChatActivityGuard(self.clone())
    }

    pub(super) fn new(foreground: bool) -> Self {
        let (sender, _) = watch::channel(WsActivity {
            foreground,
            chats: 0,
            probe_epoch: 0,
        });
        Self(sender)
    }

    pub(super) fn is_foreground(&self) -> bool {
        self.0.borrow().foreground
    }

    pub(super) fn set_foreground(&self, foreground: bool) -> bool {
        let mut changed = false;
        self.update(|state| {
            changed = foreground != state.foreground;
            state.set_foreground(foreground);
        });
        changed
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    pub(super) fn network_available(&self) {
        self.update(|state| {
            if state.maintain() {
                state.probe_epoch = state.probe_epoch.wrapping_add(1);
            }
        });
    }

    fn update(&self, change: impl FnOnce(&mut WsActivity)) {
        // Keep the full activity count. Wake listeners only when demand changes
        // or a foreground/network event requests a probe.
        self.0.send_if_modified(|state| {
            let previous = *state;
            change(state);
            state.maintain() != previous.maintain() || state.probe_epoch != previous.probe_epoch
        });
    }
}

pub(crate) fn subscribe<R: Runtime>(app: &AppHandle<R>) -> watch::Receiver<WsActivity> {
    app.state::<LifecycleState>().ws_activity.0.subscribe()
}

#[must_use]
pub(crate) struct ChatActivityGuard(WsActivityPolicy);

impl ChatActivityGuard {
    pub(crate) fn acquire<R: Runtime>(app: &AppHandle<R>) -> Self {
        app.state::<LifecycleState>().ws_activity.acquire_chat()
    }
}

impl Drop for ChatActivityGuard {
    fn drop(&mut self) {
        self.0.update(|state| state.chats -= 1);
    }
}

pub(crate) async fn until_idle(activity: &mut watch::Receiver<WsActivity>) {
    let _ = activity.wait_for(|state| !state.maintain()).await;
}

pub(crate) struct Retry {
    delay: Duration,
    immediate: bool,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            delay: Duration::from_secs(1),
            immediate: true,
        }
    }
}

impl Retry {
    /// One immediate replacement per outage. A new handshake alone must
    /// not rearm it when a peer repeatedly accepts and immediately closes.
    pub(crate) fn disconnected(&mut self, healthy: bool) -> bool {
        if healthy {
            *self = Self::default();
        }
        std::mem::take(&mut self.immediate)
    }

    pub(crate) async fn wait<T>(
        &mut self,
        endpoint: &mut watch::Receiver<T>,
        activity: &mut watch::Receiver<WsActivity>,
    ) {
        if activity.borrow().maintain() {
            tokio::select! {
                biased;
                _ = endpoint.changed() => {},
                _ = activity.changed() => {},
                _ = sleep(self.delay) => {
                    self.delay = (self.delay * 2).min(Duration::from_secs(60));
                    return;
                }
            }
        }
        *self = Self::default();
    }
}

pub(crate) enum HeartbeatAction {
    Ping(Vec<u8>),
    ProbeExpired,
}

#[derive(Clone, Copy)]
enum Timer {
    Idle,
    PingAt(Instant),
    ProbeNow,
    AwaitPong(Instant),
}

pub(crate) struct Heartbeat {
    probe_epoch: u64,
    nonce: u64,
    timer: Timer,
    confirmed: bool,
    // If descheduled, a matching Pong may be behind already ready application
    // frames. Drain ready input without waiting for more bytes. Limit the time
    // spent draining so unrelated traffic cannot mask loss.
    drain_until: Option<Instant>,
}

pub(crate) enum SocketEvent<T> {
    Timer(HeartbeatAction),
    Message(Option<T>),
}

impl Heartbeat {
    pub(crate) fn new(activity: WsActivity) -> Self {
        let mut heartbeat = Self {
            probe_epoch: activity.probe_epoch,
            nonce: 0,
            timer: Timer::Idle,
            confirmed: false,
            drain_until: None,
        };
        heartbeat.update(activity);
        heartbeat
    }

    pub(crate) fn update(&mut self, activity: WsActivity) -> bool {
        let probe = activity.maintain() && activity.probe_epoch != self.probe_epoch;
        if !activity.maintain() {
            self.timer = Timer::Idle;
        } else if probe {
            self.timer = Timer::ProbeNow;
        } else if matches!(self.timer, Timer::Idle) {
            self.timer = Timer::PingAt(Instant::now() + HEARTBEAT);
        }
        self.probe_epoch = activity.probe_epoch;
        probe
    }

    pub(crate) fn confirmed(&self) -> bool {
        self.confirmed
    }

    pub(crate) async fn send_ping(
        &mut self,
        writer: &mut (impl Sink<Message, Error = WebSocketError> + Unpin),
        payload: Vec<u8>,
    ) -> Result<(), String> {
        tokio::time::timeout(PROBE_TIMEOUT, writer.send(Message::Ping(payload.into())))
            .await
            .map_err(|_| "WebSocket ping timed out".to_string())?
            .map_err(|error| error.to_string())?;
        // Write backpressure has its own deadline. Start the peer's full
        // response interval only after our Ping has actually been flushed.
        self.timer = Timer::AwaitPong(Instant::now() + PROBE_TIMEOUT);
        Ok(())
    }

    pub(crate) fn pong(&mut self, payload: &[u8]) {
        if matches!(self.timer, Timer::AwaitPong(_)) && payload == self.nonce.to_be_bytes() {
            self.timer = Timer::PingAt(Instant::now() + HEARTBEAT);
            self.confirmed = true;
        }
    }

    pub(crate) async fn next<S: Stream + Unpin>(&mut self, socket: &mut S) -> SocketEvent<S::Item> {
        let action = tokio::select! {
            biased;
            action = self.tick() => action,
            message = socket.next() => return SocketEvent::Message(message),
        };
        if matches!(action, HeartbeatAction::ProbeExpired)
            && self
                .drain_until
                .is_none_or(|deadline| Instant::now() < deadline)
        {
            if let Some(ready) = socket.next().now_or_never() {
                self.drain_until
                    .get_or_insert_with(|| Instant::now() + PROBE_TIMEOUT);
                return SocketEvent::Message(ready);
            }
        }
        SocketEvent::Timer(action)
    }

    // Only mutate deadlines after the await: the socket reader can win select!
    // repeatedly without delaying periodic pings or extending a resume probe.
    pub(crate) async fn tick(&mut self) -> HeartbeatAction {
        match self.timer {
            Timer::Idle => pending().await,
            Timer::PingAt(at) => {
                sleep_until(at).await;
            }
            Timer::ProbeNow => {}
            Timer::AwaitPong(at) => {
                sleep_until(at).await;
                return HeartbeatAction::ProbeExpired;
            }
        }
        self.nonce = self.nonce.wrapping_add(1);
        self.timer = Timer::AwaitPong(Instant::now() + PROBE_TIMEOUT);
        self.drain_until = None;
        HeartbeatAction::Ping(self.nonce.to_be_bytes().to_vec())
    }
}
