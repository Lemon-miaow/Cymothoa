use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use control::{ControlClient, ControlCommand, ControlData, ControlEvent, OneBotConfig, WsRole};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, watch};
use tokio::time::{interval, sleep};
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::action::dispatch_action;
use crate::auth::compute_post_signature;
use crate::event::{
    encode_heartbeat_event, encode_lifecycle_connect, encode_message_event, encode_notice_event,
    encode_recall_event, encode_request_event,
};

const RECONNECT_BACKOFF: Duration = Duration::from_secs(2);
const HTTP_POST_TIMEOUT: Duration = Duration::from_secs(5);

struct HubState {
    self_id: u64,
    session_ready: bool,
}

struct HubContext {
    client: ControlClient,
    http: reqwest::Client,
    config: Arc<OneBotConfig>,
    event_tx: broadcast::Sender<String>,
    self_id_tx: watch::Sender<u64>,
    media_base: Option<String>,
}

/// Streams engine events and heartbeats to forward WS, reverse WS, and HTTP POST targets.
pub async fn run_event_hub(
    client: ControlClient,
    config: Arc<OneBotConfig>,
    event_tx: broadcast::Sender<String>,
    self_id_tx: watch::Sender<u64>,
    media_base: Option<String>,
    mut shutdown: watch::Receiver<bool>,
) {
    let http = reqwest::Client::builder()
        .timeout(HTTP_POST_TIMEOUT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let mut rws_tasks = Vec::new();
    for url in &config.ws_reverse_urls {
        let task = tokio::spawn(run_reverse_ws(
            url.clone(),
            client.clone(),
            Arc::clone(&config),
            event_tx.subscribe(),
            self_id_tx.subscribe(),
            media_base.clone(),
            shutdown.clone(),
        ));
        rws_tasks.push(task);
    }

    let ctx = HubContext {
        client,
        http,
        config,
        event_tx,
        self_id_tx,
        media_base,
    };
    let mut hb_tick = interval(Duration::from_millis(
        ctx.config.heartbeat_interval_ms.max(1000),
    ));
    let mut cursor: Option<i32> = None;

    loop {
        if *shutdown.borrow() {
            break;
        }
        let Ok(mut stream) = ctx.client.subscribe_events(cursor).await else {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = sleep(RECONNECT_BACKOFF) => continue,
            }
        };
        pump_stream(&ctx, &mut stream, &mut cursor, &mut hb_tick, &mut shutdown).await;
    }

    for task in rws_tasks {
        task.abort();
    }
}

async fn pump_stream(
    ctx: &HubContext,
    stream: &mut control::ControlEventStream,
    cursor: &mut Option<i32>,
    hb_tick: &mut tokio::time::Interval,
    shutdown: &mut watch::Receiver<bool>,
) {
    let mut hub = fetch_initial_state(&ctx.client).await;
    publish_self_id(&ctx.self_id_tx, hub.self_id);
    loop {
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = hb_tick.tick() => {
                if hub.self_id == 0 {
                    continue;
                }
                let hb = encode_heartbeat_event(
                    hub.self_id,
                    ctx.config.heartbeat_interval_ms,
                    hub.session_ready,
                    now_sec(),
                );
                fan_out(ctx, hub.self_id, &hb);
            }
            next = stream.next_event() => match next {
                Ok(Some(ev)) => {
                    let prev_id = hub.self_id;
                    let payload = map_event(
                        ev,
                        &mut hub,
                        cursor,
                        ctx.media_base.as_deref(),
                        ctx.config.message_format,
                    );
                    if hub.self_id != prev_id {
                        publish_self_id(&ctx.self_id_tx, hub.self_id);
                    }
                    if let Some(p) = payload {
                        fan_out(ctx, hub.self_id, &p);
                    }
                }
                Ok(None) | Err(_) => return,
            }
        }
    }
}

fn publish_self_id(tx: &watch::Sender<u64>, self_id: u64) {
    tx.send_if_modified(|cur| {
        if *cur != self_id {
            *cur = self_id;
            true
        } else {
            false
        }
    });
}

fn map_event(
    ev: ControlEvent,
    hub: &mut HubState,
    cursor: &mut Option<i32>,
    media_base: Option<&str>,
    format: control::MessageFormat,
) -> Option<Value> {
    match ev {
        ControlEvent::LoginChanged(state) => {
            hub.self_id = state.uin.unwrap_or(0);
            hub.session_ready = state.session_ready;
            None
        }
        ControlEvent::StatusChanged(status) => {
            hub.self_id = status.self_uin.unwrap_or(hub.self_id);
            hub.session_ready = status.session_ready;
            None
        }
        ControlEvent::Message(msg) => {
            *cursor = Some(cursor.map_or(msg.onebot_id, |c| c.max(msg.onebot_id)));
            encode_message_event(&msg, hub.self_id, media_base, format)
        }
        ControlEvent::Recall {
            onebot_id,
            conversation,
            ..
        } => Some(encode_recall_event(
            onebot_id,
            conversation,
            hub.self_id,
            now_sec(),
        )),
        ControlEvent::Notice(notice) => Some(encode_notice_event(&notice, hub.self_id, now_sec())),
        ControlEvent::Request(req) => Some(encode_request_event(&req, hub.self_id, now_sec())),
        ControlEvent::Alert(_) => None,
    }
}

fn fan_out(ctx: &HubContext, self_id: u64, payload: &Value) {
    let body = payload.to_string();
    let _ = ctx.event_tx.send(body.clone());
    for url in &ctx.config.post_urls {
        let http = ctx.http.clone();
        let url_owned = url.clone();
        let secret = ctx.config.post_secret.clone();
        let bytes = body.clone().into_bytes();
        tokio::spawn(async move {
            let _ = send_http_post(&http, &url_owned, &secret, self_id, bytes).await;
        });
    }
}

async fn run_reverse_ws(
    url: String,
    client: ControlClient,
    config: Arc<OneBotConfig>,
    mut event_rx: broadcast::Receiver<String>,
    mut self_id_rx: watch::Receiver<u64>,
    media_base: Option<String>,
    mut shutdown: watch::Receiver<bool>,
) {
    while !*shutdown.borrow() {
        let Some(self_id) = wait_for_self_id(&mut self_id_rx, &mut shutdown).await else {
            return;
        };
        if let Ok(req) = build_rws_request(&url, &config.access_token, self_id, WsRole::Universal)
            && let Ok((ws, _)) = tokio_tungstenite::connect_async(req).await
        {
            pump_rws_connection(
                ws,
                &client,
                self_id,
                WsRole::Universal,
                media_base.as_deref(),
                &mut event_rx,
                &mut self_id_rx,
                &mut shutdown,
            )
            .await;
        }
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = sleep(RECONNECT_BACKOFF) => {}
        }
    }
}

async fn wait_for_self_id(
    self_id_rx: &mut watch::Receiver<u64>,
    shutdown: &mut watch::Receiver<bool>,
) -> Option<u64> {
    loop {
        let id = *self_id_rx.borrow();
        if id > 0 {
            return Some(id);
        }
        tokio::select! {
            _ = shutdown.changed() => return None,
            res = self_id_rx.changed() => {
                if res.is_err() {
                    return None;
                }
            }
        }
    }
}

pub(crate) fn build_rws_request(
    url: &str,
    access_token: &str,
    self_id: u64,
    role: WsRole,
) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request, ()> {
    let mut req = url.into_client_request().map_err(|_| ())?;
    if let Ok(val) = self_id.to_string().parse() {
        req.headers_mut().insert("X-Self-ID", val);
    }
    if let Ok(val) = role.header_value().parse() {
        req.headers_mut().insert("X-Client-Role", val);
    }
    if !access_token.is_empty()
        && let Ok(val) = format!("Bearer {access_token}").parse()
    {
        req.headers_mut().insert("Authorization", val);
    }
    Ok(req)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn pump_rws_connection(
    ws: tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    client: &ControlClient,
    self_id: u64,
    role: WsRole,
    media_base: Option<&str>,
    event_rx: &mut broadcast::Receiver<String>,
    self_id_rx: &mut watch::Receiver<u64>,
    shutdown: &mut watch::Receiver<bool>,
) {
    let push_events = role != WsRole::Api;
    let accept_actions = role != WsRole::Event;
    let (mut write, mut read) = ws.split();
    if push_events {
        let connect = encode_lifecycle_connect(self_id, now_sec()).to_string();
        if write.send(WsMsg::Text(connect.into())).await.is_err() {
            return;
        }
    }
    loop {
        tokio::select! {
            _ = shutdown.changed() => return,
            res = self_id_rx.changed() => {
                if res.is_err() || *self_id_rx.borrow() != self_id {
                    return;
                }
            }
            res = event_rx.recv(), if push_events => match res {
                Ok(text) => {
                    if write.send(WsMsg::Text(text.into())).await.is_err() { return; }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            },
            msg = read.next() => {
                if !handle_rws_incoming(msg, accept_actions, client, media_base, &mut write).await {
                    return;
                }
            }
        }
    }
}

async fn handle_rws_incoming<S, E>(
    msg: Option<Result<WsMsg, E>>,
    accept_actions: bool,
    client: &ControlClient,
    media_base: Option<&str>,
    write: &mut S,
) -> bool
where
    S: SinkExt<WsMsg> + Unpin,
{
    match msg {
        Some(Ok(WsMsg::Text(txt))) if accept_actions => {
            if let Some(reply) = handle_ws_action(client, &txt, media_base).await
                && write.send(WsMsg::Text(reply.into())).await.is_err()
            {
                return false;
            }
            true
        }
        Some(Ok(_)) => true,
        _ => false,
    }
}

async fn handle_ws_action(
    client: &ControlClient,
    text: &str,
    media_base: Option<&str>,
) -> Option<String> {
    let req: Value = serde_json::from_str(text).ok()?;
    let action = req.get("action").and_then(Value::as_str)?;
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
    let resp = dispatch_action(client, action, &params, media_base).await;
    let mut out = serde_json::to_value(resp).ok()?;
    if let Some(echo) = req.get("echo")
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("echo".into(), echo.clone());
    }
    Some(out.to_string())
}

pub(crate) async fn send_http_post(
    http: &reqwest::Client,
    url: &str,
    secret: &str,
    self_id: u64,
    body: Vec<u8>,
) -> Result<(), ()> {
    let mut req = http
        .post(url)
        .header("Content-Type", "application/json")
        .header("X-Self-ID", self_id.to_string());
    if !secret.is_empty() {
        req = req.header("X-Signature", compute_post_signature(secret, &body));
    }
    req.body(body).send().await.map(|_| ()).map_err(|_| ())
}

async fn fetch_initial_state(client: &ControlClient) -> HubState {
    match client.request(ControlCommand::GetLoginState).await {
        Ok(ControlData::LoginState(s)) => HubState {
            self_id: s.uin.unwrap_or(0),
            session_ready: s.session_ready,
        },
        _ => HubState {
            self_id: 0,
            session_ready: false,
        },
    }
}

fn now_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_ws_request_carries_onebot_headers() {
        let req = build_rws_request(
            "ws://127.0.0.1:8080/onebot/v11/ws",
            "tok",
            1000000001,
            WsRole::Api,
        )
        .expect("build request");
        assert_eq!(req.headers()["x-self-id"], "1000000001");
        assert_eq!(req.headers()["x-client-role"], "API");
        assert_eq!(req.headers()["authorization"], "Bearer tok");
    }
}
