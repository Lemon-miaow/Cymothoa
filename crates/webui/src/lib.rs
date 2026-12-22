//! Web administration console built on axum and maud.

pub mod access;
pub mod assets;
mod handlers_ext;
pub mod hooks;
pub mod pages;
pub mod pages_network;
pub mod pages_ops;
pub mod screen;
pub mod screen_live;
pub mod screen_ws;
pub mod view;
pub mod widgets;

use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::rejection::FormRejection;
use axum::extract::{ConnectInfo, Extension, Form, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use control::{
    ControlClient, ControlCommand, ControlData, ControlError, ConversationId, CymothoaConfig,
    LogRing, MessageOrder, OutSegment, OutboxConfig, WebUiConfig, is_source_allowed,
};
use serde::Deserialize;

use crate::access::{
    LoginRateLimiter, SessionStore, client_ip, constant_time_eq, extract_session_cookie,
    is_authenticated, is_https_request, is_trusted_host, is_valid_origin,
};
use crate::assets::{APP_CSS, APP_JS};
use crate::hooks::{ActionRunner, NetworkAdmin, StaticNetworkAdmin, UnwiredActionRunner};
use crate::view::{
    fill_peer_names, format_conversation, format_conversation_key, format_conversation_named,
    parse_conversation_filter, parse_debug_target,
};

const SCREEN_CACHE_TTL: Duration = Duration::from_millis(500);
const GROUP_NAME_TTL: Duration = Duration::from_secs(300);
const GROUP_NAME_WAIT: Duration = Duration::from_secs(3);

pub type GroupNameCache = Arc<tokio::sync::Mutex<Option<(Instant, HashMap<u64, String>)>>>;

pub struct CachedScreen {
    pub captured_at: Instant,
    pub png: Vec<u8>,
}

pub type ScreenCache = Arc<tokio::sync::Mutex<Option<CachedScreen>>>;

#[derive(Clone)]
pub struct WebUiState {
    pub client: ControlClient,
    pub config: Arc<WebUiConfig>,
    pub full_config: Arc<CymothoaConfig>,
    pub logs: LogRing,
    pub sessions: SessionStore,
    pub login_limiter: LoginRateLimiter,
    pub screen_cache: ScreenCache,
    pub network: Arc<dyn NetworkAdmin>,
    pub actions: Arc<dyn ActionRunner>,
    pub takeover: Arc<AtomicBool>,
    pub live_slots: Arc<tokio::sync::Semaphore>,
    pub group_names: GroupNameCache,
}

impl WebUiState {
    pub fn new(client: ControlClient, config: Arc<WebUiConfig>) -> Self {
        let full = CymothoaConfig {
            webui: (*config).clone(),
            ..CymothoaConfig::default()
        };
        Self::with_runtime(client, Arc::new(full), LogRing::new(200))
    }

    pub fn with_runtime(
        client: ControlClient,
        full_config: Arc<CymothoaConfig>,
        logs: LogRing,
    ) -> Self {
        let config = Arc::new(full_config.webui.clone());
        let network: Arc<dyn NetworkAdmin> =
            Arc::new(StaticNetworkAdmin::from_config(&full_config.onebot));
        Self {
            client,
            config,
            full_config,
            logs,
            sessions: SessionStore::default(),
            login_limiter: LoginRateLimiter::default(),
            screen_cache: Arc::new(tokio::sync::Mutex::new(None)),
            network,
            actions: Arc::new(UnwiredActionRunner),
            takeover: Arc::new(AtomicBool::new(false)),
            live_slots: Arc::new(tokio::sync::Semaphore::new(screen_live::MAX_LIVE_VIEWERS)),
            group_names: GroupNameCache::default(),
        }
    }

    pub fn with_hooks(
        mut self,
        network: Arc<dyn NetworkAdmin>,
        actions: Arc<dyn ActionRunner>,
    ) -> Self {
        self.network = network;
        self.actions = actions;
        self
    }
}

/// Builds the administration console router with IP allowlist, auth, CSRF, and SSE guards.
pub fn build_router(state: WebUiState) -> Router {
    let protected = protected_routes().layer(middleware::from_fn_with_state(
        state.clone(),
        auth_and_csrf_mw,
    ));

    Router::new()
        .route("/assets/app.css", get(css_asset))
        .route("/assets/app.js", get(js_asset))
        .route("/auth", get(auth_page_handler))
        .route("/login/auth", post(issue_session_handler))
        .merge(protected)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            ip_allowlist_mw,
        ))
        .with_state(state)
}

fn protected_routes() -> Router<WebUiState> {
    Router::new()
        .route("/", get(overview_handler))
        .route("/login", get(login_handler))
        .route("/login/refresh-qr", post(refresh_qr_handler))
        .route("/login/quick", post(quick_login_handler))
        .route("/logout", post(logout_handler))
        .route("/messages", get(messages_handler))
        .route(
            "/media/{native_msg_id}/{element_id}",
            get(handlers_ext::media_proxy_handler),
        )
        .route("/outbox", get(outbox_handler))
        .route("/outbox/config", post(outbox_config_handler))
        .route("/network", get(handlers_ext::network_handler))
        .route(
            "/network/adapters/add",
            post(handlers_ext::add_adapter_handler),
        )
        .route(
            "/network/adapters/toggle",
            post(handlers_ext::toggle_adapter_handler),
        )
        .route(
            "/network/adapters/delete",
            post(handlers_ext::delete_adapter_handler),
        )
        .route("/debug", get(debug_handler))
        .route("/debug/send", post(debug_send_handler))
        .route("/debug/action", post(handlers_ext::debug_action_handler))
        .route("/alerts", get(alerts_handler))
        .route("/alerts/{id}/ack", post(ack_alert_handler))
        .route("/logs", get(logs_handler))
        .route("/screen", get(handlers_ext::screen_page_handler))
        .route(
            "/screen/takeover",
            post(handlers_ext::screen_takeover_handler),
        )
        .route("/screen/input", post(handlers_ext::screen_input_handler))
        .route("/screen/live", get(handlers_ext::screen_live_handler))
        .route("/screen/ws", get(handlers_ext::screen_ws_handler))
        .route("/system", get(system_handler))
        .route("/screen.png", get(screen_png_handler))
        .route("/events/stream", get(sse_handler))
}

async fn css_asset() -> impl IntoResponse {
    (
        [
            ("content-type", "text/css; charset=utf-8"),
            ("cache-control", "no-cache"),
        ],
        APP_CSS,
    )
}

async fn js_asset() -> impl IntoResponse {
    (
        [
            ("content-type", "application/javascript; charset=utf-8"),
            ("cache-control", "no-cache"),
        ],
        APP_JS,
    )
}

async fn ip_allowlist_mw(State(state): State<WebUiState>, req: Request, next: Next) -> Response {
    let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>() else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let client = client_ip(addr.ip(), req.headers(), &state.config.trusted_proxies);
    if !is_source_allowed(client, &state.config.allowed_ips) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

async fn auth_and_csrf_mw(State(state): State<WebUiState>, req: Request, next: Next) -> Response {
    if !is_trusted_host(&state.config.password, req.headers()) {
        return StatusCode::MISDIRECTED_REQUEST.into_response();
    }
    let bearer_ip = bearer_client_ip(&state, &req);
    if bearer_ip.is_some_and(|ip| !state.login_limiter.is_allowed(ip)) {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    if !is_authenticated(&state.config.password, &state.sessions, req.headers()) {
        if let Some(ip) = bearer_ip {
            state.login_limiter.record_failure(ip);
        }
        if wants_html(req.headers()) {
            return Redirect::to("/auth").into_response();
        }
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if req.method() == Method::POST && !is_valid_origin(req.headers()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(req).await
}

/// Client address of a request presenting a Bearer password, which counts toward login limits.
fn bearer_client_ip(state: &WebUiState, req: &Request) -> Option<IpAddr> {
    if state.config.password.is_empty() || !req.headers().contains_key("authorization") {
        return None;
    }
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |ConnectInfo(addr)| {
            addr.ip()
        });
    Some(client_ip(
        peer,
        req.headers(),
        &state.config.trusted_proxies,
    ))
}

fn wants_html(headers: &HeaderMap) -> bool {
    headers
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|a| a.contains("text/html"))
}

#[derive(Deserialize, Default)]
struct AuthQuery {
    err: Option<String>,
}

async fn auth_page_handler(Query(q): Query<AuthQuery>) -> impl IntoResponse {
    pages::render_auth(q.err.is_some())
}

#[derive(Deserialize, Default)]
struct AuthForm {
    #[serde(default)]
    password: String,
}

async fn issue_session_handler(
    State(state): State<WebUiState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    form: Result<Form<AuthForm>, FormRejection>,
) -> Response {
    if !is_valid_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let peer = connect_info
        .map(|Extension(ci)| ci.0.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let client_ip = client_ip(peer, &headers, &state.config.trusted_proxies);
    if !state.login_limiter.is_allowed(client_ip) {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let form = form.ok();
    let from_form = form.is_some();
    let provided = extract_auth_password(&headers, form.map(|Form(f)| f.password));
    let expected = &state.config.password;
    if !expected.is_empty() && !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        state.login_limiter.record_failure(client_ip);
        return if from_form {
            Redirect::to("/auth?err=1").into_response()
        } else {
            StatusCode::UNAUTHORIZED.into_response()
        };
    }
    state.login_limiter.clear(client_ip);
    let Ok(token) = state.sessions.issue() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let secure = if is_https_request(&headers) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!("cym_session={token}; HttpOnly; SameSite=Strict; Path=/{secure}");
    let mut resp = if from_form {
        Redirect::to("/").into_response()
    } else {
        StatusCode::NO_CONTENT.into_response()
    };
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert("set-cookie", val);
    }
    resp
}

fn extract_auth_password(headers: &HeaderMap, form_pw: Option<String>) -> String {
    if let Some(pw) = form_pw {
        return pw;
    }
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_string()
}

async fn logout_handler(State(state): State<WebUiState>, headers: HeaderMap) -> Response {
    if let Some(cookie) = headers.get("cookie").and_then(|v| v.to_str().ok())
        && let Some(tok) = extract_session_cookie(cookie)
    {
        state.sessions.revoke(tok);
    }
    let secure = if is_https_request(&headers) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!("cym_session=; HttpOnly; SameSite=Strict; Path=/{secure}; Max-Age=0");
    let mut resp = Redirect::to("/auth").into_response();
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert("set-cookie", val);
    }
    resp
}

async fn overview_handler(State(state): State<WebUiState>) -> impl IntoResponse {
    let status = match state.client.request(ControlCommand::GetStatus).await {
        Ok(ControlData::Status(s)) => s,
        _ => Default::default(),
    };
    let login = match state.client.request(ControlCommand::GetLoginState).await {
        Ok(ControlData::LoginState(l)) => l,
        _ => Default::default(),
    };
    pages::render_overview(&status, &login)
}

#[derive(Deserialize, Default)]
struct LoginQuery {
    err: Option<String>,
}

async fn login_handler(
    State(state): State<WebUiState>,
    Query(q): Query<LoginQuery>,
) -> impl IntoResponse {
    let login = match state.client.request(ControlCommand::GetLoginState).await {
        Ok(ControlData::LoginState(s)) => s,
        _ => Default::default(),
    };
    let accounts = match state.client.request(ControlCommand::GetLoginList).await {
        Ok(ControlData::LoginList { accounts }) => accounts,
        _ => Vec::new(),
    };
    pages::render_login(
        &login,
        &accounts,
        state.full_config.host.kind,
        q.err.as_deref(),
    )
}

async fn refresh_qr_handler(State(state): State<WebUiState>) -> Response {
    match state.client.request(ControlCommand::RefreshQr).await {
        Ok(_) => Redirect::to("/login").into_response(),
        Err(ControlError::Remote { message, .. }) => {
            handlers_ext::redirect_with_err("/login", &message)
        }
        Err(e) => handlers_ext::redirect_with_err("/login", &e.to_string()),
    }
}

#[derive(Deserialize)]
struct QuickLoginForm {
    uin: String,
}

async fn quick_login_handler(
    State(state): State<WebUiState>,
    Form(form): Form<QuickLoginForm>,
) -> impl IntoResponse {
    let uin = form.uin.trim().to_string();
    if !uin.is_empty() {
        let _ = state
            .client
            .request(ControlCommand::QuickLogin { uin })
            .await;
    }
    Redirect::to("/login")
}

#[derive(Deserialize, Default)]
struct MessagesQuery {
    conv: Option<String>,
    before: Option<i32>,
}

async fn messages_handler(
    State(state): State<WebUiState>,
    Query(q): Query<MessagesQuery>,
) -> impl IntoResponse {
    let conversation = q.conv.as_deref().and_then(parse_conversation_filter);
    let cmd = ControlCommand::GetMessages {
        conversation,
        after_onebot_id: None,
        before_onebot_id: q.before,
        order: MessageOrder::Recent,
        limit: 50,
    };
    let mut msgs = match state.client.request(cmd).await {
        Ok(ControlData::Messages { messages }) => messages,
        _ => Vec::new(),
    };
    fill_peer_names(&mut msgs, &HashMap::new());
    let unnamed_group = msgs
        .iter()
        .any(|m| m.peer_name.is_empty() && matches!(m.conversation, ConversationId::Group { .. }));
    if unnamed_group {
        fill_peer_names(&mut msgs, &group_names(&state).await);
    }
    let mut conv_map = BTreeMap::new();
    for m in &msgs {
        conv_map
            .entry(format_conversation_key(m.conversation))
            .or_insert_with(|| format_conversation_named(m.conversation, &m.peer_name));
    }
    if let Some(conv) = conversation {
        conv_map
            .entry(format_conversation_key(conv))
            .or_insert_with(|| format_conversation(conv));
    }
    let next_cursor = (msgs.len() >= 50)
        .then(|| msgs.last().map(|m| m.onebot_id))
        .flatten();
    let conv_options: Vec<(String, String)> = conv_map.into_iter().collect();
    pages::render_messages(&msgs, q.conv.as_deref(), next_cursor, &conv_options)
}

/// Group names for messages stored before names were recorded; failures keep the old list until the TTL passes.
async fn group_names(state: &WebUiState) -> HashMap<u64, String> {
    let mut cache = state.group_names.lock().await;
    if let Some((at, names)) = cache.as_ref()
        && at.elapsed() < GROUP_NAME_TTL
    {
        return names.clone();
    }
    let request = state.client.request(ControlCommand::GetGroups);
    let names = match tokio::time::timeout(GROUP_NAME_WAIT, request).await {
        Ok(Ok(ControlData::Groups { groups })) => groups
            .into_iter()
            .map(|g| (g.group_id, g.group_name))
            .collect(),
        _ => cache.take().map(|(_, names)| names).unwrap_or_default(),
    };
    *cache = Some((Instant::now(), names.clone()));
    names
}

async fn outbox_handler(State(state): State<WebUiState>) -> impl IntoResponse {
    let jobs = match state
        .client
        .request(ControlCommand::GetOutbox { limit: 50 })
        .await
    {
        Ok(ControlData::Outbox { jobs }) => jobs,
        _ => Vec::new(),
    };
    pages::render_outbox(&jobs, &state.full_config.outbox)
}

#[derive(Deserialize)]
struct OutboxConfigForm {
    min_interval_ms: u64,
    max_queue_len: usize,
    send_timeout_ms: u64,
}

async fn outbox_config_handler(
    State(state): State<WebUiState>,
    Form(form): Form<OutboxConfigForm>,
) -> impl IntoResponse {
    let config = OutboxConfig {
        min_interval_ms: form.min_interval_ms,
        max_queue_len: form.max_queue_len.max(1),
        send_timeout_ms: form.send_timeout_ms.max(1000),
    };
    let _ = state
        .client
        .request(ControlCommand::UpdateOutboxConfig { config })
        .await;
    Redirect::to("/outbox")
}

#[derive(Deserialize, Default)]
struct DebugQuery {
    res: Option<String>,
}

async fn debug_handler(Query(q): Query<DebugQuery>) -> impl IntoResponse {
    pages_ops::render_debug(q.res.as_deref(), None, None, None)
}

#[derive(Deserialize)]
struct DebugSendForm {
    target_type: String,
    target_id: String,
    text: String,
}

async fn debug_send_handler(
    State(state): State<WebUiState>,
    Form(form): Form<DebugSendForm>,
) -> impl IntoResponse {
    let Some(conversation) = parse_debug_target(&form.target_type, &form.target_id) else {
        return pages_ops::render_debug(Some("目标编号无效"), None, None, None);
    };
    let cmd = ControlCommand::SendMessage {
        conversation,
        segments: vec![OutSegment::Text { text: form.text }],
        temp_group_id: None,
    };
    let msg = match state.client.request(cmd).await {
        Ok(ControlData::Sent { job_id, onebot_id }) => {
            format!("已提交 job_id={job_id} message_id={onebot_id:?}")
        }
        Ok(_) => "返回结构异常".into(),
        Err(err) => format!("发送失败: {err}"),
    };
    pages_ops::render_debug(Some(&msg), None, None, None)
}

async fn alerts_handler(State(state): State<WebUiState>) -> impl IntoResponse {
    let alerts = match state
        .client
        .request(ControlCommand::GetAlerts {
            include_acked: true,
        })
        .await
    {
        Ok(ControlData::Alerts { alerts }) => alerts,
        _ => Vec::new(),
    };
    pages::render_alerts(&alerts)
}

async fn ack_alert_handler(
    State(state): State<WebUiState>,
    Path(alert_id): Path<u64>,
) -> impl IntoResponse {
    let _ = state
        .client
        .request(ControlCommand::AckAlert { alert_id })
        .await;
    Redirect::to("/alerts")
}

async fn logs_handler(State(state): State<WebUiState>) -> impl IntoResponse {
    let lines = state.logs.snapshot(200);
    pages_ops::render_logs(&lines)
}

async fn system_handler(State(state): State<WebUiState>) -> impl IntoResponse {
    pages_ops::render_system(&state.full_config)
}

async fn screen_png_handler(State(state): State<WebUiState>) -> Response {
    let mut guard = state.screen_cache.lock().await;
    if let Some(cached) = guard.as_ref()
        && cached.captured_at.elapsed() < SCREEN_CACHE_TTL
    {
        return png_response(cached.png.clone());
    }
    let Some(png) = screen::capture_png(screen::screen_target(&state.full_config)).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    *guard = Some(CachedScreen {
        captured_at: Instant::now(),
        png: png.clone(),
    });
    png_response(png)
}

fn png_response(bytes: Vec<u8>) -> Response {
    (
        [("content-type", "image/png"), ("cache-control", "no-store")],
        bytes,
    )
        .into_response()
}

async fn sse_handler(State(state): State<WebUiState>) -> impl IntoResponse {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<SseEvent, Infallible>>(32);
    tokio::spawn(forward_sse_events(state.client.clone(), tx));
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn forward_sse_events(
    client: ControlClient,
    tx: tokio::sync::mpsc::Sender<Result<SseEvent, Infallible>>,
) {
    let Ok(mut stream) = client.subscribe_events(None).await else {
        return;
    };
    loop {
        tokio::select! {
            _ = tx.closed() => return,
            next = stream.next_event() => match next {
                Ok(Some(ev)) => {
                    let Ok(json) = serde_json::to_string(&ev) else { continue };
                    if tx.send(Ok(SseEvent::default().data(json))).await.is_err() {
                        return;
                    }
                }
                Ok(None) | Err(_) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::path::Path;

    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use control::{
        ControlFrame, ControlReply, ConversationId, ErrorCode, HostKind, LoginAccount,
        LoginStateView, MessageSegment, MessageView,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tower::ServiceExt;

    use super::*;

    fn test_app(password: &str) -> Router {
        test_app_at(Path::new("/tmp/nonexistent_cym_ui.sock"), password)
    }

    fn test_app_at(sock: &Path, password: &str) -> Router {
        let mut full = CymothoaConfig::default();
        full.webui.password = password.into();
        full.webui.allowed_ips = vec!["127.0.0.1".into()];
        let logs = LogRing::new(16);
        logs.push("[host] booted");
        let state = WebUiState::with_runtime(ControlClient::new(sock), Arc::new(full), logs);
        build_router(state)
    }

    #[tokio::test]
    async fn enforces_ip_allowlist_auth_and_strict_csrf() {
        let app = test_app("secret");
        let local = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234);

        let mut blocked_req = HttpRequest::get("/").body(Body::empty()).expect("req");
        blocked_req
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9)),
                1234,
            )));
        assert_eq!(
            app.clone()
                .oneshot(blocked_req)
                .await
                .expect("resp")
                .status(),
            StatusCode::FORBIDDEN
        );

        let missing_ci = app
            .clone()
            .oneshot(HttpRequest::get("/").body(Body::empty()).expect("req"))
            .await
            .expect("resp");
        assert_eq!(missing_ci.status(), StatusCode::FORBIDDEN);

        let mut unauth_req = HttpRequest::get("/").body(Body::empty()).expect("req");
        unauth_req.extensions_mut().insert(ConnectInfo(local));
        assert_eq!(
            app.clone()
                .oneshot(unauth_req)
                .await
                .expect("resp")
                .status(),
            StatusCode::UNAUTHORIZED
        );

        let mut csrf_req = HttpRequest::post("/network/adapters/add")
            .header("authorization", "Bearer secret")
            .header("host", "127.0.0.1:3000")
            .body(Body::empty())
            .expect("req");
        csrf_req.extensions_mut().insert(ConnectInfo(local));
        assert_eq!(
            app.oneshot(csrf_req).await.expect("resp").status(),
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn adapter_mutation_validates_and_screen_input_requires_takeover() {
        let app = test_app("secret");
        let local = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234);

        // Invalid adapter (ws_client with http:// URL) redirects with err query.
        let mut bad_ad = HttpRequest::post("/network/adapters/add")
            .header("authorization", "Bearer secret")
            .header("host", "127.0.0.1:3000")
            .header("origin", "http://127.0.0.1:3000")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(
                "name=bad&kind=ws_client&url=http://wrong&heartbeat_ms=15000&reconnect_ms=2000",
            ))
            .expect("req");
        bad_ad.extensions_mut().insert(ConnectInfo(local));
        let resp = app.clone().oneshot(bad_ad).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(
            resp.headers()["location"]
                .to_str()
                .expect("loc")
                .starts_with("/network?err=")
        );

        // Screen input is forbidden while takeover is disabled.
        let mut input_req = HttpRequest::post("/screen/input")
            .header("authorization", "Bearer secret")
            .header("host", "127.0.0.1:3000")
            .header("origin", "http://127.0.0.1:3000")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("kind=key&key=Return"))
            .expect("req");
        input_req.extensions_mut().insert(ConnectInfo(local));
        assert_eq!(
            app.oneshot(input_req).await.expect("resp").status(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn renders_qr_svg_and_escapes_untrusted_html() {
        let msg = MessageView {
            onebot_id: 1,
            native_msg_id: 10,
            conversation: ConversationId::Group { group_id: 99 },
            peer_name: "<i>群</i>".into(),
            sender_uin: Some(12345),
            sender_uid: "u1".into(),
            sender_name: "<script>alert(1)</script>".into(),
            sender_card: None,
            sender_role: None,
            msg_seq: None,
            temp_group_id: None,
            msg_time_ms: 1_700_000_000_000,
            segments: vec![
                MessageSegment::Text {
                    text: "<b>xss</b>".into(),
                },
                MessageSegment::Image {
                    element_id: "e1".into(),
                    file_name: "a.png".into(),
                    md5: None,
                    size: 10,
                    is_gif: false,
                    path: None,
                    summary: None,
                    sub_type: None,
                },
            ],
            recalled: false,
        };
        let html = pages::render_messages(&[msg], None, Some(1), &[]).into_string();
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("群聊 &lt;i&gt;群&lt;/i&gt; (99)"));
        assert!(html.contains("/media/10/e1"));

        let login = LoginStateView {
            qr_url: Some("https://login.example/p?k=test".into()),
            ..LoginStateView::default()
        };
        let acc = LoginAccount {
            uin: "1000000002".into(),
            nickname: "Tester".into(),
            quick_login: true,
        };
        let login_html = pages::render_login(&login, &[acc], HostKind::Desktop, None).into_string();
        assert!(login_html.contains("<svg"));
        assert!(login_html.contains("1000000002"));
    }

    #[test]
    fn renders_host_supplied_qr_png_when_no_url_exists() {
        let watch_login = LoginStateView {
            qr_png: Some("iVBORw0KGgo=".into()),
            ..LoginStateView::default()
        };
        let watch_html =
            pages::render_login(&watch_login, &[], HostKind::Watch, None).into_string();
        assert!(
            watch_html
                .contains("<div class=\"qr-box\"><img src=\"data:image/png;base64,iVBORw0KGgo=\"")
        );
        assert!(watch_html.contains("refresh-qr-dialog').showModal()"));
        assert!(!watch_html.contains("<button type=\"submit\">获取二维码</button>"));
    }

    #[test]
    fn login_page_fetches_in_one_click_and_states_watch_consent() {
        let one_click = "<form method=\"post\" action=\"/login/refresh-qr\"><button type=\"submit\">获取二维码</button></form>";
        let empty = LoginStateView::default();
        let watch =
            pages::render_login(&empty, &[], HostKind::Watch, Some("<b>x</b>")).into_string();
        assert!(watch.contains("刷新失败：<code>&lt;b&gt;x&lt;/b&gt;</code>"));
        assert!(watch.contains(one_click));
        assert!(watch.contains("获取二维码即表示同意手表 QQ 的隐私政策。"));
        assert!(!watch.contains("切到接管"));

        let desktop = pages::render_login(&empty, &[], HostKind::Desktop, None).into_string();
        assert!(!desktop.contains("刷新失败"));
        assert!(desktop.contains(one_click));
        assert!(!desktop.contains("隐私政策"));
    }

    #[tokio::test]
    async fn refresh_qr_failure_redirects_with_engine_reason() {
        let sock = std::env::temp_dir().join(format!("cym_ui_refresh_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = tokio::net::UnixListener::bind(&sock).expect("bind");
        let engine = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let (read, mut write) = stream.into_split();
            let mut request = String::new();
            BufReader::new(read)
                .read_line(&mut request)
                .await
                .expect("read");
            let reply = ControlFrame::Reply {
                id: 1,
                reply: ControlReply::Err {
                    code: ErrorCode::BridgeFailed,
                    message: "bridge RPC failed: privacy policy consent did not take effect".into(),
                },
            };
            let mut line = serde_json::to_string(&reply).expect("json");
            line.push('\n');
            write.write_all(line.as_bytes()).await.expect("write");
            request
        });

        let mut req = HttpRequest::post("/login/refresh-qr")
            .header("authorization", "Bearer secret")
            .header("host", "127.0.0.1:3000")
            .header("origin", "http://127.0.0.1:3000")
            .body(Body::empty())
            .expect("req");
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            1234,
        )));
        let resp = test_app_at(&sock, "secret")
            .oneshot(req)
            .await
            .expect("resp");
        let request = engine.await.expect("engine");
        let _ = std::fs::remove_file(&sock);

        assert!(request.contains("refresh_qr"));
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            resp.headers()["location"],
            "/login?err=bridge%20RPC%20failed%3A%20privacy%20policy%20consent%20did%20not%20take%20effect"
        );
    }

    fn screen_req(uri: &str, auth: bool, origin: Option<&str>) -> HttpRequest<Body> {
        let mut builder = HttpRequest::get(uri)
            .header("host", "127.0.0.1:3000")
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
        if auth {
            builder = builder.header("authorization", "Bearer secret");
        }
        if let Some(origin) = origin {
            builder = builder.header("origin", origin);
        }
        let mut req = builder.body(Body::empty()).expect("req");
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            1234,
        )));
        req
    }

    async fn status_of(app: &Router, req: HttpRequest<Body>) -> StatusCode {
        app.clone().oneshot(req).await.expect("resp").status()
    }

    #[tokio::test]
    async fn live_view_needs_a_session_and_input_socket_needs_origin_and_takeover() {
        let app = test_app("secret");
        let same = Some("http://127.0.0.1:3000");
        let ws = "/screen/ws";
        let unauth_live = screen_req("/screen/live", false, None);
        assert_eq!(status_of(&app, unauth_live).await, StatusCode::UNAUTHORIZED);
        let unauth_ws = screen_req(ws, false, same);
        assert_eq!(status_of(&app, unauth_ws).await, StatusCode::UNAUTHORIZED);
        let readonly = screen_req(ws, true, same);
        assert_eq!(status_of(&app, readonly).await, StatusCode::FORBIDDEN);

        let mut enable = HttpRequest::post("/screen/takeover")
            .header("authorization", "Bearer secret")
            .header("host", "127.0.0.1:3000")
            .header("origin", "http://127.0.0.1:3000")
            .body(Body::empty())
            .expect("req");
        enable.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            1234,
        )));
        assert_eq!(status_of(&app, enable).await, StatusCode::SEE_OTHER);

        let cross_site = screen_req(ws, true, Some("http://evil.example"));
        assert_eq!(status_of(&app, cross_site).await, StatusCode::FORBIDDEN);
        let no_origin = screen_req(ws, true, None);
        assert_eq!(status_of(&app, no_origin).await, StatusCode::FORBIDDEN);
        let allowed = screen_req(ws, true, same);
        assert_eq!(status_of(&app, allowed).await, StatusCode::UPGRADE_REQUIRED);

        let mut embedded = screen_req("/screen/live", true, None);
        embedded
            .headers_mut()
            .insert("sec-fetch-site", HeaderValue::from_static("same-site"));
        assert_eq!(status_of(&app, embedded).await, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn bearer_guesses_on_protected_routes_hit_the_login_limiter() {
        let app = test_app("secret");
        let bearer = |password: &str| {
            let mut req = HttpRequest::get("/logs")
                .header("host", "127.0.0.1:3000")
                .header("authorization", format!("Bearer {password}"))
                .body(Body::empty())
                .expect("req");
            req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                1234,
            )));
            req
        };
        for _ in 0..10 {
            assert_eq!(
                status_of(&app, bearer("wrong")).await,
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            status_of(&app, bearer("secret")).await,
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn rejects_dash_prefixed_keysym_and_rate_limits_login() {
        let app = test_app("secret");
        let local = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234);

        let mut enable = HttpRequest::post("/screen/takeover")
            .header("authorization", "Bearer secret")
            .header("host", "127.0.0.1:3000")
            .header("origin", "http://127.0.0.1:3000")
            .body(Body::empty())
            .expect("req");
        enable.extensions_mut().insert(ConnectInfo(local));
        let _ = app.clone().oneshot(enable).await.expect("enable");

        let mut bad_key = HttpRequest::post("/screen/input")
            .header("authorization", "Bearer secret")
            .header("host", "127.0.0.1:3000")
            .header("origin", "http://127.0.0.1:3000")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("kind=key&key=--repeat"))
            .expect("req");
        bad_key.extensions_mut().insert(ConnectInfo(local));
        assert_eq!(
            app.clone().oneshot(bad_key).await.expect("resp").status(),
            StatusCode::BAD_REQUEST
        );

        let mut bad_text = HttpRequest::post("/screen/input")
            .header("authorization", "Bearer secret")
            .header("host", "127.0.0.1:3000")
            .header("origin", "http://127.0.0.1:3000")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("kind=text&text=a%0Ab"))
            .expect("req");
        bad_text.extensions_mut().insert(ConnectInfo(local));
        assert_eq!(
            app.clone().oneshot(bad_text).await.expect("resp").status(),
            StatusCode::BAD_REQUEST
        );

        for attempt in 0..11 {
            let mut auth = HttpRequest::post("/login/auth")
                .header("host", "127.0.0.1:3000")
                .header("origin", "http://127.0.0.1:3000")
                .header("authorization", "Bearer wrong")
                .body(Body::empty())
                .expect("req");
            auth.extensions_mut().insert(ConnectInfo(local));
            let st = app.clone().oneshot(auth).await.expect("resp").status();
            let expected = match attempt {
                0..10 => StatusCode::UNAUTHORIZED,
                _ => StatusCode::TOO_MANY_REQUESTS,
            };
            assert_eq!(st, expected);
        }
    }
}
