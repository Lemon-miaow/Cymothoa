use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use control::{
    AdapterKind, ControlClient, ControlCommand, ControlData, ControlError, ErrorCode, OneBotConfig,
    WsRole, is_source_allowed,
};
use serde_json::{Map, Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, watch};
use tokio_util::io::ReaderStream;

use crate::action::{OneBotResponse, dispatch_action};
use crate::auth::{AuthFailure, verify_access_token};
use crate::event::encode_lifecycle_connect;

const MAX_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_WS_CONNECTIONS: usize = 64;

#[derive(Clone)]
pub struct OneBotState {
    pub client: ControlClient,
    pub config: Arc<OneBotConfig>,
    pub event_tx: broadcast::Sender<String>,
    pub self_id_rx: watch::Receiver<u64>,
    pub media_base: Option<String>,
    pub ws_sem: Arc<Semaphore>,
}

pub fn default_ws_semaphore() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(MAX_WS_CONNECTIONS))
}

/// Computes the HTTP base URL for `/media/{msg_id}/{element_id}` from OneBot config.
pub fn media_base_from_config(cfg: &OneBotConfig) -> Option<String> {
    let bind = cfg
        .effective_adapters()
        .into_iter()
        .find(|a| a.enabled && a.kind == AdapterKind::HttpServer)
        .map(|a| a.bind_addr())
        .or_else(|| cfg.http_bind.clone())?;
    let host_port = bind
        .strip_prefix("0.0.0.0:")
        .map(|port| format!("127.0.0.1:{port}"))
        .or_else(|| {
            bind.strip_prefix("[::]:")
                .map(|port| format!("127.0.0.1:{port}"))
        })
        .unwrap_or(bind);
    Some(format!("http://{host_port}"))
}

/// Builds the combined Axum router serving OneBot HTTP API, Forward WS, and streaming media proxy.
pub fn build_router(state: OneBotState) -> Router {
    Router::new()
        .route("/", get(ws_upgrade_universal))
        .route("/ws", get(ws_upgrade_universal))
        .route("/api", get(ws_upgrade_api))
        .route("/event", get(ws_upgrade_event))
        .route("/media/{native_msg_id}/{element_id}", get(get_media))
        .route("/{action}", post(http_action_post).get(http_action_get))
        .layer(middleware::from_fn(reject_cross_site_mw))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            reject_foreign_source_mw,
        ))
        .with_state(state)
}

/// Builds an HTTP-only router for `http_server` adapters.
pub fn build_http_router(state: OneBotState) -> Router {
    Router::new()
        .route("/media/{native_msg_id}/{element_id}", get(get_media))
        .route("/{action}", post(http_action_post).get(http_action_get))
        .layer(middleware::from_fn(reject_cross_site_mw))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            reject_foreign_source_mw,
        ))
        .with_state(state)
}

/// Builds a WebSocket-only router for `ws_server` adapters with `/`, `/ws`, `/api`, `/event`.
pub fn build_ws_router(state: OneBotState) -> Router {
    Router::new()
        .route("/", get(ws_upgrade_universal))
        .route("/ws", get(ws_upgrade_universal))
        .route("/api", get(ws_upgrade_api))
        .route("/event", get(ws_upgrade_event))
        .layer(middleware::from_fn(reject_cross_site_mw))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            reject_foreign_source_mw,
        ))
        .with_state(state)
}

async fn reject_foreign_source_mw(
    State(state): State<OneBotState>,
    req: Request,
    next: Next,
) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    if !peer.is_some_and(|ip| is_source_allowed(ip, &state.config.allowed_ips)) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

async fn reject_cross_site_mw(req: Request, next: Next) -> Response {
    if is_cross_site_browser_request(req.headers()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

fn is_cross_site_browser_request(headers: &HeaderMap) -> bool {
    if headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.eq_ignore_ascii_case("cross-site"))
    {
        return true;
    }
    let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some(host) = headers.get("host").and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let Some(authority) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return true;
    };
    authority.contains('/') || !authority.eq_ignore_ascii_case(host)
}

// Token-less endpoints refuse rebound DNS names reaching loopback.
fn is_loopback_host_header(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get("host") else {
        return true;
    };
    host.to_str().is_ok_and(control::is_loopback_host)
}

fn is_foreign_fetch(headers: &HeaderMap) -> bool {
    headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(control::is_foreign_fetch_site)
}

fn check_auth(
    cfg: &OneBotConfig,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Result<(), StatusCode> {
    if cfg.access_token.is_empty()
        && (!is_loopback_host_header(headers) || is_foreign_fetch(headers))
    {
        return Err(StatusCode::FORBIDDEN);
    }
    let auth_header = headers.get("authorization").and_then(|v| v.to_str().ok());
    let query_tok = query.get("access_token").map(String::as_str);
    verify_access_token(&cfg.access_token, auth_header, query_tok).map_err(|err| match err {
        AuthFailure::Missing => StatusCode::UNAUTHORIZED,
        AuthFailure::Mismatch => StatusCode::FORBIDDEN,
    })
}

async fn http_action_post(
    State(state): State<OneBotState>,
    Path(action): Path<String>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> impl IntoResponse {
    if let Err(code) = check_auth(&state.config, &headers, &query) {
        return (
            code,
            Json(OneBotResponse::err(code.as_u16() as i32, "unauthorized")),
        );
    }
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let params = match parse_post_params(content_type, &body) {
        Ok(v) => v,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(OneBotResponse::err(1400, msg)),
            );
        }
    };
    let resp = dispatch_action(&state.client, &action, &params, state.media_base.as_deref()).await;
    (StatusCode::OK, Json(resp))
}

fn parse_post_params(content_type: &str, body: &[u8]) -> Result<Value, &'static str> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    let ct = content_type.to_ascii_lowercase();
    if ct.starts_with("application/x-www-form-urlencoded") {
        let raw = std::str::from_utf8(body).map_err(|_| "invalid utf-8 form body")?;
        return Ok(parse_form_urlencoded(raw));
    }
    serde_json::from_slice::<Value>(body).map_err(|_| "invalid json body")
}

/// Parses `application/x-www-form-urlencoded` fields into a JSON object without coercing text keys.
pub fn parse_form_urlencoded(raw: &str) -> Value {
    let mut map = Map::new();
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (k_raw, v_raw) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(k_raw);
        let val = percent_decode(v_raw);
        if !key.is_empty() {
            let coerced = coerce_param_value(&key, &val);
            map.insert(key, coerced);
        }
    }
    Value::Object(map)
}

fn coerce_query_params(query: &HashMap<String, String>) -> Value {
    let mut map = Map::with_capacity(query.len());
    for (k, v) in query {
        map.insert(k.clone(), coerce_param_value(k, v));
    }
    Value::Object(map)
}

fn is_string_only_param(key: &str) -> bool {
    matches!(
        key,
        "message"
            | "content"
            | "text"
            | "card"
            | "remark"
            | "reason"
            | "flag"
            | "file"
            | "file_id"
            | "folder_id"
            | "folder"
            | "folder_name"
            | "new_folder_name"
            | "current_parent_directory"
            | "target_parent_directory"
            | "name"
            | "new_name"
            | "group_name"
            | "nickname"
            | "company"
            | "email"
            | "college"
            | "personal_note"
            | "longNick"
            | "long_nick"
            | "domain"
            | "emoji_id"
            | "notice_id"
            | "image"
            | "out_format"
            | "parent_directory"
            | "target_directory"
            | "sub_type"
            | "message_type"
            | "type"
            | "access_token"
    )
}

fn coerce_param_value(key: &str, raw: &str) -> Value {
    if is_string_only_param(key) {
        return Value::String(raw.to_string());
    }
    match raw {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => {
            if let Ok(num) = raw.parse::<i64>()
                && !raw.starts_with('+')
                && (raw == "0" || !raw.starts_with('0'))
            {
                return Value::Number(num.into());
            }
            Value::String(raw.to_string())
        }
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'+' {
            out.push(b' ');
            idx += 1;
        } else if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let Ok(pair) = std::str::from_utf8(&bytes[idx + 1..idx + 3])
            && let Ok(val) = u8::from_str_radix(pair, 16)
        {
            out.push(val);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn http_action_get(
    State(state): State<OneBotState>,
    Path(action): Path<String>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if let Err(code) = check_auth(&state.config, &headers, &query) {
        return (
            code,
            Json(OneBotResponse::err(code.as_u16() as i32, "unauthorized")),
        );
    }
    let params = coerce_query_params(&query);
    let resp = dispatch_action(&state.client, &action, &params, state.media_base.as_deref()).await;
    (StatusCode::OK, Json(resp))
}

async fn ws_upgrade_universal(
    state: State<OneBotState>,
    headers: HeaderMap,
    query: Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    ws_upgrade_with_role(state, headers, query, ws, WsRole::Universal)
}

async fn ws_upgrade_api(
    state: State<OneBotState>,
    headers: HeaderMap,
    query: Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    ws_upgrade_with_role(state, headers, query, ws, WsRole::Api)
}

async fn ws_upgrade_event(
    state: State<OneBotState>,
    headers: HeaderMap,
    query: Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    ws_upgrade_with_role(state, headers, query, ws, WsRole::Event)
}

fn ws_upgrade_with_role(
    State(state): State<OneBotState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
    role: WsRole,
) -> axum::response::Response {
    if let Err(code) = check_auth(&state.config, &headers, &query) {
        return code.into_response();
    }
    let Ok(permit) = Arc::clone(&state.ws_sem).try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_ws(socket, state, role, permit))
}

async fn handle_ws(
    mut socket: WebSocket,
    state: OneBotState,
    role: WsRole,
    _permit: OwnedSemaphorePermit,
) {
    let push_events = role != WsRole::Api;
    let accept_actions = role != WsRole::Event;
    let mut event_rx = state.event_tx.subscribe();
    let self_id = *state.self_id_rx.borrow();
    if push_events && self_id > 0 {
        let connect = encode_lifecycle_connect(self_id, now_sec()).to_string();
        if socket.send(Message::Text(connect.into())).await.is_err() {
            return;
        }
    }
    loop {
        tokio::select! {
            res = event_rx.recv(), if push_events => match res {
                Ok(ev_text) => {
                    if socket.send(Message::Text(ev_text.into())).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) if accept_actions => {
                    if let Some(reply) = process_ws_text(&state.client, &text, state.media_base.as_deref()).await
                        && socket.send(Message::Text(reply.into())).await.is_err()
                    {
                        return;
                    }
                }
                Some(Ok(_)) => continue,
                _ => return,
            }
        }
    }
}

async fn process_ws_text(
    client: &ControlClient,
    text: &str,
    media_base: Option<&str>,
) -> Option<String> {
    let req = serde_json::from_str::<Value>(text).ok()?;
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

fn now_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

async fn get_media(
    State(state): State<OneBotState>,
    Path((native_msg_id, element_id)): Path<(u64, String)>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    if let Err(code) = check_auth(&state.config, &headers, &query) {
        return code.into_response();
    }
    let cmd = ControlCommand::GetMedia {
        native_msg_id,
        element_id,
    };
    match state.client.request(cmd).await {
        Ok(ControlData::Media(m)) => stream_media_file(&m.local_path).await,
        Ok(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(ControlError::Remote { code, .. }) => map_media_error(code).into_response(),
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    }
}

async fn stream_media_file(path: &str) -> axum::response::Response {
    match tokio::fs::File::open(path).await {
        Ok(file) => (
            [
                ("content-type", "application/octet-stream"),
                ("x-content-type-options", "nosniff"),
                ("content-disposition", "attachment"),
            ],
            Body::from_stream(ReaderStream::new(file)),
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

fn map_media_error(code: ErrorCode) -> StatusCode {
    match code {
        ErrorCode::NotFound => StatusCode::NOT_FOUND,
        ErrorCode::LimitExceeded => StatusCode::PAYLOAD_TOO_LARGE,
        ErrorCode::NotReady => StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::InvalidArgument => StatusCode::BAD_REQUEST,
        ErrorCode::Unsupported => StatusCode::NOT_IMPLEMENTED,
        ErrorCode::BridgeFailed | ErrorCode::HostRejected | ErrorCode::Internal => {
            StatusCode::BAD_GATEWAY
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::Extension;
    use axum::http::Request;
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message as ClientWsMsg;
    use tower::ServiceExt;

    use super::*;

    fn test_state(token: &str) -> (OneBotState, broadcast::Sender<String>) {
        let cfg = OneBotConfig {
            access_token: token.into(),
            ..OneBotConfig::default()
        };
        let (event_tx, _) = broadcast::channel(16);
        let (_, self_id_rx) = watch::channel(10001u64);
        let state = OneBotState {
            client: ControlClient::new("/tmp/nonexistent_cym_ob.sock"),
            config: Arc::new(cfg),
            event_tx: event_tx.clone(),
            self_id_rx,
            media_base: Some("http://127.0.0.1:5700".into()),
            ws_sem: default_ws_semaphore(),
        };
        (state, event_tx)
    }

    fn app_from(state: OneBotState, peer: [u8; 4]) -> Router {
        build_router(state).layer(Extension(ConnectInfo(SocketAddr::from((peer, 40000)))))
    }

    fn local_app(state: OneBotState) -> Router {
        app_from(state, [127, 0, 0, 1])
    }

    #[tokio::test]
    async fn rejects_sources_outside_allowed_ranges() {
        let request = || {
            Request::get("/get_version_info?access_token=tok123")
                .body(Body::empty())
                .expect("req")
        };
        let (state, _) = test_state("tok123");
        let public = app_from(state.clone(), [8, 8, 8, 8]).oneshot(request());
        assert_eq!(public.await.expect("resp").status(), StatusCode::FORBIDDEN);
        let lan = app_from(state.clone(), [192, 168, 1, 20]).oneshot(request());
        assert_eq!(lan.await.expect("resp").status(), StatusCode::OK);
        let missing_peer = build_router(state).oneshot(request());
        assert_eq!(
            missing_peer.await.expect("resp").status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn enforces_auth_status_codes_and_routes_version_info() {
        let (state, _) = test_state("tok123");
        let app = local_app(state);

        let unauth = app
            .clone()
            .oneshot(
                Request::get("/get_version_info")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let wrong = app
            .clone()
            .oneshot(
                Request::get("/get_version_info")
                    .header("authorization", "Bearer bad")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(wrong.status(), StatusCode::FORBIDDEN);

        let ok = app
            .oneshot(
                Request::get("/get_version_info?access_token=tok123")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(ok.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn parses_form_urlencoded_post_action_params() {
        let parsed =
            parse_form_urlencoded("group_id=12345&auto_escape=true&message=hello+world%21");
        assert_eq!(parsed["group_id"], json!(12345));
        assert_eq!(parsed["auto_escape"], json!(true));
        assert_eq!(parsed["message"], json!("hello world!"));

        let numeric_msg = parse_form_urlencoded("group_id=42&message=12345&emoji_id=76");
        assert_eq!(numeric_msg["group_id"], json!(42));
        assert_eq!(numeric_msg["message"], json!("12345"));
        assert_eq!(numeric_msg["emoji_id"], json!("76"));

        let folders = parse_form_urlencoded(
            "folder_name=2024&new_folder_name=2025&current_parent_directory=1&target_parent_directory=2",
        );
        for key in [
            "folder_name",
            "new_folder_name",
            "current_parent_directory",
            "target_parent_directory",
        ] {
            assert!(folders[key].is_string(), "{key}");
        }

        let (state, _) = test_state("");
        let app = local_app(state);
        let resp = app
            .oneshot(
                Request::post("/get_version_info")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .body(Body::from("unused=1"))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn isolates_forward_ws_api_and_event_roles() {
        let (state, event_tx) = test_state("");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let svc = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
            let _ = axum::serve(listener, svc).await;
        });

        let (mut api_ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/api"))
            .await
            .expect("connect /api");
        let (mut ev_ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/event"))
            .await
            .expect("connect /event");

        // /event receives lifecycle connect immediately; /api does not.
        let connect_msg = tokio::time::timeout(Duration::from_secs(1), ev_ws.next())
            .await
            .expect("ev connect")
            .expect("some")
            .expect("ok");
        assert!(connect_msg.to_text().expect("txt").contains("lifecycle"));

        let _ = event_tx.send(json!({"post_type": "message", "raw_message": "hi"}).to_string());
        let pushed = tokio::time::timeout(Duration::from_secs(1), ev_ws.next())
            .await
            .expect("ev pushed")
            .expect("some")
            .expect("ok");
        assert!(pushed.to_text().expect("txt").contains("raw_message"));

        // /api must NOT receive pushed events, only action responses.
        let api_push = tokio::time::timeout(Duration::from_millis(120), api_ws.next()).await;
        assert!(api_push.is_err(), "/api must not receive broadcast events");

        api_ws
            .send(ClientWsMsg::Text(
                json!({"action": "get_version_info", "echo": "e1"})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("send action");
        let reply = tokio::time::timeout(Duration::from_secs(1), api_ws.next())
            .await
            .expect("api reply")
            .expect("some")
            .expect("ok");
        assert!(reply.to_text().expect("txt").contains("\"echo\":\"e1\""));

        server.abort();
    }

    #[tokio::test]
    async fn blocks_cross_site_browser_requests_and_allows_same_origin() {
        let (state, _) = test_state("");
        let app = local_app(state);

        let r1 = Request::get("/get_version_info")
            .header("host", "127.0.0.1:5700")
            .header("origin", "http://evil.example")
            .body(Body::empty())
            .expect("req");
        assert_eq!(
            app.clone().oneshot(r1).await.expect("r1").status(),
            StatusCode::FORBIDDEN
        );

        let r2 = Request::post("/get_version_info")
            .header("sec-fetch-site", "cross-site")
            .body(Body::from("{}"))
            .expect("req");
        assert_eq!(
            app.clone().oneshot(r2).await.expect("r2").status(),
            StatusCode::FORBIDDEN
        );

        let r3 = Request::get("/ws")
            .header("host", "127.0.0.1:5700")
            .header("origin", "https://evil.example")
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .body(Body::empty())
            .expect("req");
        assert_eq!(
            app.clone().oneshot(r3).await.expect("r3").status(),
            StatusCode::FORBIDDEN
        );

        let r4 = Request::get("/get_version_info")
            .header("host", "127.0.0.1:5700")
            .header("origin", "http://127.0.0.1:5700")
            .body(Body::empty())
            .expect("req");
        assert_eq!(app.oneshot(r4).await.expect("r4").status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn tokenless_endpoints_refuse_rebound_host_names() {
        let (state, _) = test_state("");
        let app = local_app(state);
        let rebound = Request::get("/get_version_info")
            .header("host", "rebind.example:5700")
            .header("origin", "http://rebind.example:5700")
            .body(Body::empty())
            .expect("req");
        assert_eq!(
            app.clone()
                .oneshot(rebound)
                .await
                .expect("rebound")
                .status(),
            StatusCode::FORBIDDEN
        );

        let (state, _) = test_state("tok123");
        let named = Request::get("/get_version_info?access_token=tok123")
            .header("host", "bot.example:5700")
            .body(Body::empty())
            .expect("req");
        let app = local_app(state);
        assert_eq!(
            app.oneshot(named).await.expect("named").status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn tokenless_get_actions_refuse_same_site_subresources() {
        let (state, _) = test_state("");
        let app = local_app(state);
        let get = |site: &'static str| {
            Request::get("/get_version_info")
                .header("host", "127.0.0.1:5700")
                .header("sec-fetch-site", site)
                .body(Body::empty())
                .expect("req")
        };
        for (site, want) in [
            ("same-site", StatusCode::FORBIDDEN),
            ("same-origin", StatusCode::OK),
            ("none", StatusCode::OK),
        ] {
            let status = app.clone().oneshot(get(site)).await.expect(site).status();
            assert_eq!(status, want, "{site}");
        }

        let (state, _) = test_state("tok123");
        let with_token = Request::get("/get_version_info?access_token=tok123")
            .header("host", "127.0.0.1:5700")
            .header("sec-fetch-site", "same-site")
            .body(Body::empty())
            .expect("req");
        let status = local_app(state).oneshot(with_token).await.expect("tok");
        assert_eq!(status.status(), StatusCode::OK);
    }
}
