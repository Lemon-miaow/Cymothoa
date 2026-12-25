use std::time::{Duration, SystemTime, UNIX_EPOCH};

use control::{ControlClient, MAX_CONTROL_LINE_BYTES, WsRole};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};

use crate::action::ReplyStyle;
use crate::auth::compute_post_signature;
use crate::event::encode_lifecycle_connect;
use crate::session::ActionLane;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_POST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_QUICK_OPERATION_BYTES: usize = 64 * 1024;

type ReverseSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(crate) fn build_rws_request(
    url: &str,
    access_token: &str,
    self_id: u64,
    role: WsRole,
) -> Result<Request, ()> {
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

pub(crate) async fn connect_reverse_ws(req: Request) -> Result<ReverseSocket, String> {
    let limits = WebSocketConfig::default()
        .max_message_size(Some(MAX_CONTROL_LINE_BYTES))
        .max_frame_size(Some(MAX_CONTROL_LINE_BYTES));
    let connecting = connect_async_with_config(req, Some(limits), false);
    match timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(err)) => Err(err.to_string()),
        Err(_) => Err("websocket connect timed out".into()),
    }
}

pub(crate) struct ReverseSession {
    pub(crate) client: ControlClient,
    pub(crate) self_id: u64,
    pub(crate) role: WsRole,
    pub(crate) style: ReplyStyle,
    pub(crate) self_id_rx: watch::Receiver<u64>,
    pub(crate) stop_rx: watch::Receiver<bool>,
}

/// Runs one reverse WebSocket session until either side closes it or the account changes.
pub(crate) async fn pump_rws_connection(
    ws: ReverseSocket,
    mut session: ReverseSession,
    event_rx: &mut broadcast::Receiver<String>,
) {
    let push_events = session.role != WsRole::Api;
    let accept_actions = session.role != WsRole::Event;
    let mut lane = ActionLane::spawn(session.client, session.style, session.stop_rx);
    let (mut write, mut read) = ws.split();
    if push_events {
        let connect = encode_lifecycle_connect(session.self_id, now_sec()).to_string();
        if write.send(WsMsg::Text(connect.into())).await.is_err() {
            return;
        }
    }
    loop {
        let outgoing = tokio::select! {
            res = session.self_id_rx.changed() => {
                if res.is_err() || *session.self_id_rx.borrow() != session.self_id {
                    return;
                }
                None
            }
            res = event_rx.recv(), if push_events => match res {
                Ok(text) => Some(text),
                Err(broadcast::error::RecvError::Lagged(_)) => None,
                Err(broadcast::error::RecvError::Closed) => return,
            },
            reply = lane.next_reply() => match reply {
                Some(frame) => frame,
                None => return,
            },
            msg = read.next(), if lane.has_room() => match msg {
                Some(Ok(WsMsg::Text(text))) if accept_actions => {
                    lane.push(text.to_string());
                    None
                }
                Some(Ok(_)) => None,
                _ => return,
            }
        };
        if let Some(text) = outgoing
            && write.send(WsMsg::Text(text.into())).await.is_err()
        {
            return;
        }
    }
}

/// Signed event bodies and the quick operations in their replies stay with the configured receiver.
pub(crate) fn http_post_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(HTTP_POST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

pub(crate) async fn send_http_post(
    http: &reqwest::Client,
    url: &str,
    secret: &str,
    self_id: u64,
    body: Vec<u8>,
) -> Result<Option<Value>, String> {
    let mut req = http
        .post(url)
        .header("Content-Type", "application/json")
        .header("X-Self-ID", self_id.to_string());
    if !secret.is_empty() {
        req = req.header("X-Signature", compute_post_signature(secret, &body));
    }
    let sent = req.body(body).send().await;
    let resp = sent.map_err(|err| format!("http post delivery failed: {}", err.without_url()))?;
    if !resp.status().is_success() {
        return Err(format!("http post returned {}", resp.status()));
    }
    Ok(quick_operation_reply(resp).await)
}

/// A reply carrying a non-empty JSON object asks for a quick operation on the posted event.
async fn quick_operation_reply(mut resp: reqwest::Response) -> Option<Value> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.ok()? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_QUICK_OPERATION_BYTES {
            return None;
        }
    }
    serde_json::from_slice::<Value>(&body)
        .ok()
        .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
}

fn now_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use serde_json::json;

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

    async fn serve(app: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}/")
    }

    async fn reply_server(body: String) -> String {
        serve(axum::Router::new().route(
            "/",
            axum::routing::post(move || {
                let body = body.clone();
                async move { body }
            }),
        ))
        .await
    }

    static REDIRECT_FOLLOWED: AtomicBool = AtomicBool::new(false);

    async fn redirect_target() -> &'static str {
        REDIRECT_FOLLOWED.store(true, Ordering::SeqCst);
        r#"{"reply":"hi"}"#
    }

    async fn redirect_source() -> axum::response::Redirect {
        axum::response::Redirect::temporary("/elsewhere")
    }

    #[tokio::test]
    async fn redirected_posts_go_no_further_and_count_as_undelivered() {
        let app = axum::Router::new()
            .route("/", axum::routing::post(redirect_source))
            .route("/elsewhere", axum::routing::post(redirect_target));
        let url = serve(app).await;
        let got = send_http_post(&http_post_client(), &url, "s", 1, b"{}".to_vec()).await;
        assert!(got.is_err());
        assert!(!REDIRECT_FOLLOWED.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn post_replies_are_quick_operations_only_as_small_json_objects() {
        let http = http_post_client();
        let url = reply_server(r#"{"reply":"hi"}"#.into()).await;
        let got = send_http_post(&http, &url, "", 1, b"{}".to_vec()).await;
        assert_eq!(got, Ok(Some(json!({ "reply": "hi" }))));
        let oversized = format!(r#"{{"reply":"{}"}}"#, "a".repeat(MAX_QUICK_OPERATION_BYTES));
        for body in [
            String::new(),
            "{}".into(),
            "[1]".into(),
            "ok".into(),
            oversized,
        ] {
            let url = reply_server(body).await;
            let got = send_http_post(&http, &url, "", 1, b"{}".to_vec()).await;
            assert_eq!(got, Ok(None));
        }
    }
}
