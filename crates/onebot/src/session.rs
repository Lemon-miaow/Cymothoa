//! Pieces shared by forward and reverse WebSocket sessions.

use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use control::{ControlClient, MAX_CONTROL_LINE_BYTES};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::sleep;

use crate::action::{OneBotResponse, ReplyStyle, dispatch_action};
use crate::download::{DownloadKind, download_frames};

const MAX_QUEUED_ACTIONS: usize = 64;
const STOP_GRACE: Duration = Duration::from_secs(3);

/// Resolves once the owning adapter stops or is dropped.
pub(crate) async fn stopped(stop_rx: &mut watch::Receiver<bool>) {
    let _ = stop_rx.wait_for(|stop| *stop).await;
}

/// Resolves a short grace period after the owning adapter stops.
pub(crate) async fn drained(stop_rx: &mut watch::Receiver<bool>) {
    stopped(stop_rx).await;
    sleep(STOP_GRACE).await;
}

/// Runs one connection's actions in arrival order without holding up its event stream.
pub(crate) struct ActionLane {
    jobs: mpsc::Sender<String>,
    replies: mpsc::Receiver<Option<String>>,
    queued_bytes: Arc<AtomicUsize>,
}

impl ActionLane {
    pub(crate) fn spawn(
        client: ControlClient,
        style: ReplyStyle,
        stop_rx: watch::Receiver<bool>,
    ) -> Self {
        let (jobs, job_rx) = mpsc::channel(MAX_QUEUED_ACTIONS);
        let (reply_tx, replies) = mpsc::channel(1);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let worker = LaneWorker {
            client,
            style,
            replies: reply_tx,
            queued_bytes: Arc::clone(&queued_bytes),
        };
        tokio::spawn(worker.run(job_rx, stop_rx));
        Self {
            jobs,
            replies,
            queued_bytes,
        }
    }

    /// Sessions stop reading while this is false, which slows the peer down.
    pub(crate) fn has_room(&self) -> bool {
        self.jobs.capacity() > 0
            && self.queued_bytes.load(Ordering::Relaxed) < MAX_CONTROL_LINE_BYTES
    }

    pub(crate) fn push(&self, request: String) {
        self.queued_bytes
            .fetch_add(request.len(), Ordering::Relaxed);
        let _ = self.jobs.try_send(request);
    }

    /// Yields reply frames, an empty item after each action, and `None` once the adapter stopped.
    pub(crate) async fn next_reply(&mut self) -> Option<Option<String>> {
        self.replies.recv().await
    }
}

struct LaneWorker {
    client: ControlClient,
    style: ReplyStyle,
    replies: mpsc::Sender<Option<String>>,
    queued_bytes: Arc<AtomicUsize>,
}

impl LaneWorker {
    async fn run(self, mut jobs: mpsc::Receiver<String>, stop_rx: watch::Receiver<bool>) {
        while let Some(request) = jobs.recv().await {
            if *stop_rx.borrow() {
                return;
            }
            self.answer(&request).await;
            self.queued_bytes
                .fetch_sub(request.len(), Ordering::Relaxed);
            let _ = self.replies.send(None).await;
        }
    }

    async fn answer(&self, request: &str) {
        let Ok(mut req) = serde_json::from_str::<Value>(request) else {
            return;
        };
        let params = req.get_mut("params").map_or_else(|| json!({}), Value::take);
        let echo = req.get_mut("echo").map(Value::take);
        let Some(action) = req.get("action").and_then(Value::as_str) else {
            return;
        };
        if let Some(kind) = DownloadKind::of(action) {
            return self.answer_download(kind, params, echo).await;
        }
        let resp = dispatch_action(&self.client, action, &params, &self.style).await;
        let _ = self.replies.send(Some(with_echo(&resp, echo))).await;
    }

    async fn answer_download(&self, kind: DownloadKind, params: Value, echo: Option<Value>) {
        let mut frames = pin!(download_frames(self.client.clone(), kind, params, echo));
        while let Some(frame) = frames.next().await {
            if self.replies.send(Some(frame)).await.is_err() {
                return;
            }
        }
    }
}

fn with_echo(resp: &OneBotResponse, echo: Option<Value>) -> String {
    let mut reply = json!(resp);
    if let Some(echo) = echo {
        reply["echo"] = echo;
    }
    reply.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queued_actions_are_dropped_once_the_adapter_stops() {
        let (stop_tx, stop_rx) = watch::channel(false);
        let client = ControlClient::new("/tmp/nonexistent_cym_lane.sock");
        let mut lane = ActionLane::spawn(client, ReplyStyle::default(), stop_rx);
        let request = json!({ "action": "get_version_info", "echo": 1 }).to_string();
        lane.push(request.clone());
        let reply = lane.next_reply().await.flatten().expect("reply");
        assert!(reply.contains("\"echo\":1"));
        assert_eq!(lane.next_reply().await, Some(None));

        let _ = stop_tx.send(true);
        lane.push(request);
        assert_eq!(lane.next_reply().await, None);
    }

    #[tokio::test]
    async fn malformed_requests_free_their_slot_without_a_reply() {
        let (_stop_tx, stop_rx) = watch::channel(false);
        let client = ControlClient::new("/tmp/nonexistent_cym_lane.sock");
        let mut lane = ActionLane::spawn(client, ReplyStyle::default(), stop_rx);
        for _ in 0..MAX_QUEUED_ACTIONS {
            lane.push("not json".into());
        }
        assert!(!lane.has_room());
        assert_eq!(lane.next_reply().await, Some(None));
        assert!(lane.has_room());
    }
}
