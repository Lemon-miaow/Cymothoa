use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::rejection::BytesRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use control::{
    ControlClient, ControlCommand, ControlData, ControlError, ErrorCode, MAX_CONTROL_LINE_BYTES,
    OneBotConfig, WsRole, is_source_allowed,
};
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, watch};
use tokio_util::io::ReaderStream;

use crate::action::{OneBotResponse, ReplyStyle, dispatch_action};
use crate::auth::{AuthFailure, verify_access_token};
use crate::download::{DownloadKind, download_frames};
use crate::event::encode_lifecycle_connect;
use crate::media_link::SIGNATURE_PARAM;
use crate::session::{ActionLane, drained, stopped};

const MAX_WS_CONNECTIONS: usize = 64;

#[derive(Clone)]
pub struct OneBotState {
    pub client: ControlClient,
    pub config: Arc<OneBotConfig>,
    pub event_tx: broadcast::Sender<String>,
    pub self_id_rx: watch::Receiver<u64>,
    pub stop_rx: watch::Receiver<bool>,
    pub style: ReplyStyle,
    pub ws_sem: Arc<Semaphore>,
}

pub fn default_ws_semaphore() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(MAX_WS_CONNECTIONS))
}

pub fn build_router(state: OneBotState) -> Router {
    guarded(http_routes().merge(ws_routes()), state)
}

pub fn build_http_router(state: OneBotState) -> Router {
    guarded(http_routes(), state)
}

pub fn build_ws_router(state: OneBotState) -> Router {
    guarded(ws_routes(), state)
}

fn http_routes() -> Router<OneBotState> {
    Router::new()
        .route("/media/{native_msg_id}/{element_id}", get(get_media))
        .route("/{action}", post(http_action_post).get(http_action_get))
}

fn ws_routes() -> Router<OneBotState> {
    Router::new()
        .route("/", get(ws_upgrade_universal))
        .route("/ws", get(ws_upgrade_universal))
        .route("/api", get(ws_upgrade_api))
        .route("/event", get(ws_upgrade_event))
}

/// The last layer runs first, so every refusal happens before a request body is read.
fn guarded(routes: Router<OneBotState>, state: OneBotState) -> Router {
    routes
        .layer(DefaultBodyLimit::max(MAX_CONTROL_LINE_BYTES))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_token_mw,
        ))
        .layer(middleware::from_fn(reject_cross_site_mw))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            reject_foreign_source_mw,
        ))
        .layer(middleware::from_fn_with_state(
            state.stop_rx.clone(),
            refuse_when_stopped_mw,
        ))
        .with_state(state)
}

/// Connections outlive the listener, so each request checks whether the adapter still runs.
async fn refuse_when_stopped_mw(
    State(mut stop_rx): State<watch::Receiver<bool>>,
    req: Request,
    next: Next,
) -> Response {
    if *stop_rx.borrow() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    tokio::select! {
        response = next.run(req) => response,
        () = drained(&mut stop_rx) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn require_token_mw(State(state): State<OneBotState>, req: Request, next: Next) -> Response {
    let query = Query::<HashMap<String, String>>::try_from_uri(req.uri());
    let query = query.map(|Query(fields)| fields).unwrap_or_default();
    if !is_signed_link(&state.style, req.uri().path(), &query)
        && let Err(code) = check_auth(&state.config, req.headers(), &query)
    {
        return refusal(code, "unauthorized");
    }
    next.run(req).await
}

/// Clients fetch media links as plain URLs, without the access token.
fn is_signed_link(style: &ReplyStyle, path: &str, query: &HashMap<String, String>) -> bool {
    match (&style.media_links, query.get(SIGNATURE_PARAM)) {
        (Some(links), Some(signature)) => links.admits(path, signature),
        _ => false,
    }
}

fn refusal(code: StatusCode, message: &str) -> Response {
    let body = OneBotResponse::err(i32::from(code.as_u16()), message);
    (code, Json(body)).into_response()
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
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let body = match body {
        Ok(body) => body,
        Err(rejection) => return refusal(rejection.status(), &rejection.body_text()),
    };
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    match parse_post_params(content_type, &body) {
        Ok(params) => answer_http(state, &action, params).await,
        Err(msg) => (
            StatusCode::BAD_REQUEST,
            Json(OneBotResponse::err(1400, msg)),
        )
            .into_response(),
    }
}

async fn answer_http(state: OneBotState, action: &str, params: Value) -> Response {
    if let Some(kind) = DownloadKind::of(action) {
        return stream_download(state.client, kind, params);
    }
    let resp = dispatch_action(&state.client, action, &params, &state.style).await;
    Json(resp).into_response()
}

fn stream_download(client: ControlClient, kind: DownloadKind, params: Value) -> Response {
    let echo = params.get("echo").cloned();
    let frames = download_frames(client, kind, params, echo)
        .map(|frame| Ok::<_, Infallible>(frame + "\r\n\r\n"));
    Body::from_stream(frames).into_response()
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

/// Values stay strings, because the action parameter accessors parse them.
pub fn parse_form_urlencoded(raw: &str) -> Value {
    let mut map = Map::new();
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (k_raw, v_raw) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(k_raw);
        if !key.is_empty() {
            map.insert(key, Value::String(percent_decode(v_raw)));
        }
    }
    Value::Object(map)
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
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    answer_http(state, &action, json!(query)).await
}

async fn ws_upgrade_universal(state: State<OneBotState>, ws: WebSocketUpgrade) -> Response {
    ws_upgrade_with_role(state, ws, WsRole::Universal)
}

async fn ws_upgrade_api(state: State<OneBotState>, ws: WebSocketUpgrade) -> Response {
    ws_upgrade_with_role(state, ws, WsRole::Api)
}

async fn ws_upgrade_event(state: State<OneBotState>, ws: WebSocketUpgrade) -> Response {
    ws_upgrade_with_role(state, ws, WsRole::Event)
}

fn ws_upgrade_with_role(
    State(state): State<OneBotState>,
    ws: WebSocketUpgrade,
    role: WsRole,
) -> Response {
    let Ok(permit) = Arc::clone(&state.ws_sem).try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.max_message_size(MAX_CONTROL_LINE_BYTES)
        .max_frame_size(MAX_CONTROL_LINE_BYTES)
        .on_upgrade(move |socket| handle_ws(socket, state, role, permit))
}

async fn handle_ws(
    socket: WebSocket,
    state: OneBotState,
    role: WsRole,
    _permit: OwnedSemaphorePermit,
) {
    let mut stop_rx = state.stop_rx.clone();
    tokio::select! {
        () = stopped(&mut stop_rx) => {}
        () = pump_ws(socket, state, role) => {}
    }
}

/// Runs one forward session; events wait until the account is known and announced.
async fn pump_ws(mut socket: WebSocket, state: OneBotState, role: WsRole) {
    let push_events = role != WsRole::Api;
    let accept_actions = role != WsRole::Event;
    let mut event_rx = state.event_tx.subscribe();
    let mut self_id_rx = state.self_id_rx;
    let mut lane = ActionLane::spawn(state.client, state.style, state.stop_rx);
    let mut announced = 0;
    loop {
        let self_id = *self_id_rx.borrow_and_update();
        if push_events && self_id > 0 && self_id != announced {
            let connect = encode_lifecycle_connect(self_id, now_sec()).to_string();
            if socket.send(Message::Text(connect.into())).await.is_err() {
                return;
            }
            announced = self_id;
        }
        let outgoing = tokio::select! {
            res = self_id_rx.changed(), if push_events => match res {
                Ok(()) => None,
                Err(_) => return,
            },
            res = event_rx.recv(), if announced > 0 => match res {
                Ok(text) => Some(text),
                Err(broadcast::error::RecvError::Lagged(_)) => None,
                Err(broadcast::error::RecvError::Closed) => return,
            },
            reply = lane.next_reply() => match reply {
                Some(frame) => frame,
                None => return,
            },
            incoming = socket.recv(), if lane.has_room() => match incoming {
                Some(Ok(Message::Text(text))) if accept_actions => {
                    lane.push(text.to_string());
                    None
                }
                Some(Ok(_)) => None,
                _ => return,
            }
        };
        if let Some(text) = outgoing
            && socket.send(Message::Text(text.into())).await.is_err()
        {
            return;
        }
    }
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
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let cmd = match query.get("format") {
        Some(format) => ControlCommand::GetMediaByFile {
            file_key: format!("{native_msg_id}:{element_id}"),
            out_format: Some(format.clone()),
        },
        None => ControlCommand::GetMedia {
            native_msg_id,
            element_id,
        },
    };
    match state.client.request(cmd).await {
        Ok(ControlData::Media(m)) => stream_media_file(&m.local_path).await,
        Ok(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(ControlError::Remote { code, .. }) => map_media_error(code).into_response(),
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    }
}

async fn stream_media_file(path: &str) -> Response {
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
    use crate::download::tests::engine_with_media;
    use crate::media_link::tests::{split_link, test_links};

    struct AdapterSide {
        event_tx: broadcast::Sender<String>,
        self_id_tx: watch::Sender<u64>,
        stop_tx: watch::Sender<bool>,
    }

    fn test_state(token: &str) -> (OneBotState, AdapterSide) {
        let cfg = OneBotConfig {
            access_token: token.into(),
            ..OneBotConfig::default()
        };
        let (event_tx, _) = broadcast::channel(16);
        let (self_id_tx, self_id_rx) = watch::channel(10001u64);
        let (stop_tx, stop_rx) = watch::channel(false);
        let state = OneBotState {
            client: ControlClient::new("/tmp/nonexistent_cym_ob.sock"),
            config: Arc::new(cfg),
            event_tx: event_tx.clone(),
            self_id_rx,
            stop_rx,
            style: ReplyStyle::default(),
            ws_sem: default_ws_semaphore(),
        };
        let adapter = AdapterSide {
            event_tx,
            self_id_tx,
            stop_tx,
        };
        (state, adapter)
    }

    async fn body_bytes(resp: Response) -> Bytes {
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body")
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
        let parsed = parse_form_urlencoded(
            "group_id=12345&auto_escape=true&group_answer=007&message=hello+world%21",
        );
        assert_eq!(parsed["group_id"], "12345");
        assert_eq!(parsed["auto_escape"], "true");
        assert_eq!(parsed["group_answer"], "007");
        assert_eq!(parsed["message"], "hello world!");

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
    async fn missing_tokens_are_refused_before_the_body_arrives() {
        let (state, _adapter) = test_state("tok123");
        let never = futures_util::stream::pending::<Result<Bytes, Infallible>>();
        let request = Request::post("/get_version_info")
            .body(Body::from_stream(never))
            .expect("req");
        let answered = local_app(state).oneshot(request);
        let resp = tokio::time::timeout(Duration::from_secs(1), answered)
            .await
            .expect("answered without the body")
            .expect("resp");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn accepts_bodies_carrying_several_megabytes_of_base64() {
        let (state, _adapter) = test_state("");
        let body = json!({ "file": "a".repeat(5 * 1024 * 1024) }).to_string();
        let request = Request::post("/get_version_info")
            .body(Body::from(body))
            .expect("req");
        let resp = local_app(state).oneshot(request).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn stopped_adapters_answer_503() {
        let (state, adapter) = test_state("");
        adapter.stop_tx.send_replace(true);
        let request = Request::get("/get_version_info")
            .body(Body::empty())
            .expect("req");
        let resp = local_app(state).oneshot(request).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn http_downloads_write_one_delimited_json_per_frame() {
        let (mut state, _adapter) = test_state("");
        (state.client, _) = engine_with_media("http", b"hello");
        let request = Request::get("/download_file_stream?file=a.txt&echo=e1")
            .body(Body::empty())
            .expect("req");
        let resp = local_app(state).oneshot(request).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::OK);

        let body = body_bytes(resp).await;
        let text = std::str::from_utf8(&body).expect("utf-8");
        let frames: Vec<Value> = text
            .split_terminator("\r\n\r\n")
            .map(|frame| serde_json::from_str(frame).expect("frame json"))
            .collect();
        let types: Vec<&Value> = frames.iter().map(|f| &f["data"]["data_type"]).collect();
        assert_eq!(types, ["file_info", "file_chunk", "file_complete"]);
        assert!(frames.iter().all(|f| f["echo"] == "e1"));
        assert_eq!(frames[1]["data"]["data"], "aGVsbG8=");
    }

    #[tokio::test]
    async fn media_links_with_a_format_serve_the_converted_copy() {
        let (mut state, _adapter) = test_state("");
        let (client, requests) = engine_with_media("format", b"mp3 bytes");
        state.client = client;
        let request = Request::get("/media/7/el?format=mp3")
            .body(Body::empty())
            .expect("req");
        let resp = local_app(state).oneshot(request).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_bytes(resp).await, "mp3 bytes");
        let asked = ControlCommand::GetMediaByFile {
            file_key: "7:el".into(),
            out_format: Some("mp3".into()),
        };
        assert_eq!(*requests.lock().expect("lock"), [asked]);
    }

    #[tokio::test]
    async fn signed_media_links_open_without_the_token_and_open_nothing_else() {
        let (mut state, _adapter) = test_state("tok123");
        (state.client, _) = engine_with_media("signed", b"pixels");
        let links = test_links("");
        let url = links.url(7, "el");
        let (path, signature) = split_link(&url);
        state.style.media_links = Some(links.clone());
        let app = |peer| app_from(state.clone(), peer);
        let get = |uri: &str| Request::get(uri).body(Body::empty()).expect("req");
        let local = [127, 0, 0, 1];

        let opened = app(local).oneshot(get(&url)).await.expect("resp");
        assert_eq!(opened.status(), StatusCode::OK);
        assert_eq!(body_bytes(opened).await, "pixels");
        let converted = get(&format!("{url}&format=mp3"));
        let converted = app(local).oneshot(converted).await.expect("resp");
        assert_eq!(converted.status(), StatusCode::OK);

        for refused in [
            path.to_owned(),
            format!("{path}?sig="),
            format!("/media/7/other?sig={signature}"),
            format!("/get_version_info?sig={signature}"),
        ] {
            let resp = app(local).oneshot(get(&refused)).await.expect("resp");
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{refused}");
        }
        let outside = app([8, 8, 8, 8]).oneshot(get(&url)).await.expect("resp");
        assert_eq!(outside.status(), StatusCode::FORBIDDEN);
    }

    async fn serve(state: OneBotState) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let svc = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
            let _ = axum::serve(listener, svc).await;
        });
        addr
    }

    #[tokio::test]
    async fn clients_connected_before_login_get_lifecycle_ahead_of_events() {
        let (state, adapter) = test_state("");
        adapter.self_id_tx.send_replace(0);
        let addr = serve(state).await;
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/event"))
            .await
            .expect("connect /event");
        while adapter.event_tx.receiver_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let event = json!({ "post_type": "message" }).to_string();
        adapter.event_tx.send(event).expect("subscribed session");
        let early = tokio::time::timeout(Duration::from_millis(100), ws.next()).await;
        assert!(early.is_err(), "events must wait for the account");

        adapter.self_id_tx.send_replace(10002);
        let mut received = Vec::new();
        for _ in 0..2 {
            let frame = tokio::time::timeout(Duration::from_secs(1), ws.next())
                .await
                .expect("frame")
                .expect("open")
                .expect("ok");
            let text = frame.to_text().expect("txt");
            received.push(serde_json::from_str::<Value>(text).expect("json"));
        }
        assert_eq!(received[0]["meta_event_type"], "lifecycle");
        assert_eq!(received[0]["self_id"], 10002);
        assert_eq!(received[1]["post_type"], "message");
    }

    #[tokio::test]
    async fn isolates_forward_ws_api_and_event_roles() {
        let (state, adapter) = test_state("");
        let addr = serve(state).await;

        let (mut api_ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/api"))
            .await
            .expect("connect /api");
        let (mut ev_ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/event"))
            .await
            .expect("connect /event");

        let connect_msg = tokio::time::timeout(Duration::from_secs(1), ev_ws.next())
            .await
            .expect("ev connect")
            .expect("some")
            .expect("ok");
        assert!(connect_msg.to_text().expect("txt").contains("lifecycle"));

        let event = json!({"post_type": "message", "raw_message": "hi"}).to_string();
        adapter.event_tx.send(event).expect("subscribed session");
        let pushed = tokio::time::timeout(Duration::from_secs(1), ev_ws.next())
            .await
            .expect("ev pushed")
            .expect("some")
            .expect("ok");
        assert!(pushed.to_text().expect("txt").contains("raw_message"));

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
