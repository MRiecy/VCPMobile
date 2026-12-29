//! Best-effort iOS display for the lifetime of one chat turn.
use std::future::Future;
use tokio::sync::oneshot;

pub(crate) struct ReplyTask(oneshot::Sender<bool>);

impl ReplyTask {
    #[cfg(target_os = "ios")]
    pub(crate) fn begin<R: tauri::Runtime>(app: &tauri::AppHandle<R>, title: &str) -> Self {
        use tauri_plugin_vcp_mobile::stream::ios_chat;
        let (finished, receiver) = oneshot::channel();
        let app = app.clone();
        let title = title.to_owned();
        tauri::async_runtime::spawn(async move {
            let tag = uuid::Uuid::new_v4().to_string();
            if let Some(success) =
                display_outcome(receiver, ios_chat::begin(&app, &tag, &title)).await
            {
                ios_chat::finish(&app, &tag, success).await;
            }
        });
        Self(finished)
    }

    pub(crate) fn finish(self, success: bool) {
        let _ = self.0.send(success);
    }
}

// Skip a turn that ended before submission. Once submitted, wait for its
// acknowledgement so a late native launch still receives the actual outcome.
async fn display_outcome(
    mut finished: oneshot::Receiver<bool>,
    begin: impl Future<Output = bool>,
) -> Option<bool> {
    if finished.try_recv() != Err(oneshot::error::TryRecvError::Empty) || !begin.await {
        return None;
    }
    Some(finished.await.unwrap_or(false))
}
