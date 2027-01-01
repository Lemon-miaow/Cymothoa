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
    LogRing, LoginStateView, MessageOrder, MessageView, OutSegment, OutboxConfig, WebUiConfig,
    is_source_allowed,
};
use serde::Deserialize;

use crate::access::{
    LoginRateLimiter, SessionStore, bearer_password, bound_session, client_ip, constant_time_eq,
    is_authenticated, is_https_request, is_trusted_host, is_valid_origin, session_cookie,
    session_ended,
};
use crate::assets::{APP_CSS, APP_JS};
use crate::handlers_ext::redirect_with_err;
use crate::hooks::{ActionRunner, NetworkAdmin, StaticNetworkAdmin, UnwiredActionRunner};
use crate::view::{
    EngineResult, fill_peer_names, format_conversation, format_conversation_key,
    format_conversation_named, parse_at_least, parse_conversation_filter, parse_debug_target,
};

const SCREEN_CACHE_TTL: Duration = Duration::from_millis(500);
const MAX_EVENT_STREAM: Duration = Duration::from_secs(30 * 60);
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
    /// Limits the engine last acknowledged; `full_config` only holds the startup values.
    pub outbox_limits: Arc<tokio::sync::RwLock<OutboxConfig>>,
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
        let outbox_limits = Arc::new(tokio::sync::RwLock::new(full_config.outbox.clone()));
        Self {
            client,
            config,
            full_config,
            outbox_limits,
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
        .layer(middleware::map_response(deny_framing))
        .with_state(state)
}

/// Keeps other sites from framing the console to steer clicks onto its buttons.
async fn deny_framing(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert(
        "content-security-policy",
        HeaderValue::from_static("frame-ancestors 'none'"),
    );
    resp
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
    if state.config.password.is_empty() || bearer_password(req.headers()).is_none() {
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
    form_pw.unwrap_or_else(|| bearer_password(headers).unwrap_or_default().to_owned())
}

async fn logout_handler(State(state): State<WebUiState>, headers: HeaderMap) -> Response {
    if let Some(tok) = session_cookie(&headers) {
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

/// Reason text for a failed request, counting a reply of another shape as a failure.
fn reply_error(reply: Result<ControlData, ControlError>) -> String {
    match reply {
        Ok(_) => "引擎返回了意外的数据".into(),
        Err(ControlError::Remote { message, .. }) => message,
        Err(err) => err.to_string(),
    }
}

async fn request_ack(client: &ControlClient, cmd: ControlCommand) -> EngineResult<()> {
    match client.request(cmd).await {
        Ok(ControlData::Ack) => Ok(()),
        other => Err(reply_error(other)),
    }
}

async fn redirect_after_ack(client: &ControlClient, cmd: ControlCommand, page: &str) -> Response {
    match request_ack(client, cmd).await {
        Ok(()) => Redirect::to(page).into_response(),
        Err(reason) => redirect_with_err(page, &reason),
    }
}

async fn load_login_state(client: &ControlClient) -> EngineResult<LoginStateView> {
    match client.request(ControlCommand::GetLoginState).await {
        Ok(ControlData::LoginState(login)) => Ok(*login),
        other => Err(reply_error(other)),
    }
}

async fn overview_handler(State(state): State<WebUiState>) -> impl IntoResponse {
    let status = match state.client.request(ControlCommand::GetStatus).await {
        Ok(ControlData::Status(status)) => Ok(status),
        other => Err(reply_error(other)),
    };
    let login = load_login_state(&state.client).await;
    pages::render_overview(&status, &login)
}

#[derive(Deserialize, Default)]
struct FlashQuery {
    err: Option<String>,
}

async fn login_handler(
    State(state): State<WebUiState>,
    Query(q): Query<FlashQuery>,
) -> impl IntoResponse {
    let login = load_login_state(&state.client).await;
    let accounts = match state.client.request(ControlCommand::GetLoginList).await {
        Ok(ControlData::LoginList { accounts }) => Ok(accounts),
        other => Err(reply_error(other)),
    };
    pages::render_login(
        &login,
        &accounts,
        state.full_config.host.kind,
        q.err.as_deref(),
    )
}

async fn refresh_qr_handler(State(state): State<WebUiState>) -> Response {
    redirect_after_ack(&state.client, ControlCommand::RefreshQr, "/login").await
}

#[derive(Deserialize)]
struct QuickLoginForm {
    uin: String,
}

async fn quick_login_handler(
    State(state): State<WebUiState>,
    Form(form): Form<QuickLoginForm>,
) -> Response {
    let uin = form.uin.trim().to_string();
    if uin.is_empty() {
        return redirect_with_err("/login", "未指定快捷登录账号");
    }
    redirect_after_ack(&state.client, ControlCommand::QuickLogin { uin }, "/login").await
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
    let mut page = match state.client.request(cmd).await {
        Ok(ControlData::Messages { messages }) => Ok(messages),
        other => Err(reply_error(other)),
    };
    if let Ok(msgs) = &mut page {
        name_peers(&state, msgs).await;
    }
    let msgs = page.as_deref().unwrap_or_default();
    let next_cursor = msgs.last().map(|m| m.onebot_id);
    let conv_options = conversation_options(msgs, conversation);
    pages::render_messages(&page, q.conv.as_deref(), next_cursor, &conv_options)
}

async fn name_peers(state: &WebUiState, msgs: &mut [MessageView]) {
    fill_peer_names(msgs, &HashMap::new());
    let unnamed_group = msgs
        .iter()
        .any(|m| m.peer_name.is_empty() && matches!(m.conversation, ConversationId::Group { .. }));
    if unnamed_group {
        fill_peer_names(msgs, &group_names(state).await);
    }
}

fn conversation_options(
    msgs: &[MessageView],
    selected: Option<ConversationId>,
) -> Vec<(String, String)> {
    let mut conv_map = BTreeMap::new();
    for m in msgs {
        conv_map
            .entry(format_conversation_key(m.conversation))
            .or_insert_with(|| format_conversation_named(m.conversation, &m.peer_name));
    }
    if let Some(conv) = selected {
        conv_map
            .entry(format_conversation_key(conv))
            .or_insert_with(|| format_conversation(conv));
    }
    conv_map.into_iter().collect()
}

/// Group names for messages stored before names were recorded; failures keep the old list until the TTL passes.
async fn group_names(state: &WebUiState) -> HashMap<u64, String> {
    let mut cache = state.group_names.lock().await;
    if let Some((at, names)) = cache.as_ref()
        && at.elapsed() < GROUP_NAME_TTL
    {
        return names.clone();
    }
    let request = state
        .client
        .request(ControlCommand::GetGroups { no_cache: false });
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

async fn outbox_handler(
    State(state): State<WebUiState>,
    Query(q): Query<FlashQuery>,
) -> impl IntoResponse {
    let cmd = ControlCommand::GetOutbox { limit: 50 };
    let jobs = match state.client.request(cmd).await {
        Ok(ControlData::Outbox { jobs }) => Ok(jobs),
        other => Err(reply_error(other)),
    };
    let limits = state.outbox_limits.read().await.clone();
    pages::render_outbox(&jobs, &limits, q.err.as_deref())
}

#[derive(Deserialize)]
struct OutboxConfigForm {
    min_interval_ms: String,
    max_queue_len: String,
    send_timeout_ms: String,
}

fn parse_outbox_limits(form: &OutboxConfigForm) -> Result<OutboxConfig, &'static str> {
    Ok(OutboxConfig {
        min_interval_ms: parse_at_least(&form.min_interval_ms, 0)
            .ok_or("同会话最小间隔须为非负整数")?,
        max_queue_len: parse_at_least(&form.max_queue_len, 1)
            .ok_or("队列容量上限须为不小于 1 的整数")?,
        send_timeout_ms: parse_at_least(&form.send_timeout_ms, 1000)
            .ok_or("单条发送超时须为不小于 1000 的整数")?,
    })
}

async fn outbox_config_handler(
    State(state): State<WebUiState>,
    Form(form): Form<OutboxConfigForm>,
) -> Response {
    let config = match parse_outbox_limits(&form) {
        Ok(config) => config,
        Err(reason) => return redirect_with_err("/outbox", reason),
    };
    let cmd = ControlCommand::UpdateOutboxConfig {
        config: config.clone(),
    };
    if let Err(reason) = request_ack(&state.client, cmd).await {
        return redirect_with_err("/outbox", &reason);
    }
    *state.outbox_limits.write().await = config;
    Redirect::to("/outbox").into_response()
}

async fn debug_handler() -> impl IntoResponse {
    pages_ops::render_debug(None, None, None, None)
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
        let refused = Err("目标编号无效".into());
        return pages_ops::render_debug(Some(&refused), None, None, None);
    };
    let cmd = ControlCommand::SendMessage {
        conversation,
        segments: vec![OutSegment::Text { text: form.text }],
        temp_group_id: None,
    };
    let outcome = match state.client.request(cmd).await {
        Ok(ControlData::Sent { job_id, onebot_id }) => {
            Ok(format!("已提交 job_id={job_id} message_id={onebot_id:?}"))
        }
        other => Err(reply_error(other)),
    };
    pages_ops::render_debug(Some(&outcome), None, None, None)
}

async fn alerts_handler(
    State(state): State<WebUiState>,
    Query(q): Query<FlashQuery>,
) -> impl IntoResponse {
    let cmd = ControlCommand::GetAlerts {
        include_acked: true,
    };
    let alerts = match state.client.request(cmd).await {
        Ok(ControlData::Alerts { alerts }) => Ok(alerts),
        other => Err(reply_error(other)),
    };
    pages::render_alerts(&alerts, q.err.as_deref())
}

async fn ack_alert_handler(State(state): State<WebUiState>, Path(alert_id): Path<u64>) -> Response {
    redirect_after_ack(
        &state.client,
        ControlCommand::AckAlert { alert_id },
        "/alerts",
    )
    .await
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

type SseSender = tokio::sync::mpsc::Sender<Result<SseEvent, Infallible>>;

async fn sse_handler(State(state): State<WebUiState>, headers: HeaderMap) -> impl IntoResponse {
    let session = bound_session(&state.config.password, &headers);
    let (tx, rx) = tokio::sync::mpsc::channel(32);
    tokio::spawn(run_event_stream(state, session, tx));
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

async fn run_event_stream(state: WebUiState, session: Option<String>, tx: SseSender) {
    let access = session_ended(state.sessions.clone(), session);
    tokio::select! {
        () = tx.closed() => {}
        _ = tokio::time::timeout(MAX_EVENT_STREAM, access) => {}
        () = forward_sse_events(&state.client, &tx) => {}
    }
}

async fn forward_sse_events(client: &ControlClient, tx: &SseSender) {
    let Ok(mut stream) = client.subscribe_events(None).await else {
        return;
    };
    while let Ok(Some(event)) = stream.next_event().await {
        let Ok(json) = serde_json::to_string(&event) else {
            continue;
        };
        if tx.send(Ok(SseEvent::default().data(json))).await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::path::{Path, PathBuf};

    use axum::body::{Body, to_bytes};
    use axum::http::Request as HttpRequest;
    use axum::http::request::Builder;
    use control::{
        ControlFrame, ControlReply, EngineStatusView, ErrorCode, HostKind, LoginAccount,
        MessageSegment,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    use tokio::task::JoinHandle;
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

    fn from_localhost(builder: Builder, body: Body) -> HttpRequest<Body> {
        let host = builder.header("host", "127.0.0.1:3000");
        let mut req = host.body(body).expect("req");
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            1234,
        )));
        req
    }

    fn form_post(uri: &str, form: &str) -> HttpRequest<Body> {
        let builder = HttpRequest::post(uri)
            .header("authorization", "Bearer secret")
            .header("origin", "http://127.0.0.1:3000")
            .header("content-type", "application/x-www-form-urlencoded");
        from_localhost(builder, Body::from(form.to_owned()))
    }

    async fn redirect_target(app: &Router, req: HttpRequest<Body>) -> String {
        let resp = app.clone().oneshot(req).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        let location = resp.headers()["location"].to_str().expect("location");
        location.to_owned()
    }

    async fn page_html(app: &Router, uri: &str) -> String {
        let builder = HttpRequest::get(uri).header("authorization", "Bearer secret");
        let req = from_localhost(builder, Body::empty());
        let resp = app.clone().oneshot(req).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), usize::MAX).await.expect("body");
        String::from_utf8(body.to_vec()).expect("utf-8")
    }

    fn engine_socket(name: &str) -> (PathBuf, UnixListener) {
        let file = format!("cym_ui_{name}_{}.sock", std::process::id());
        let sock = std::env::temp_dir().join(file);
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind");
        (sock, listener)
    }

    /// Answers one control request and yields its raw line.
    fn answer_once(listener: UnixListener, reply: ControlReply) -> JoinHandle<String> {
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let (read, mut write) = stream.into_split();
            let mut request = String::new();
            BufReader::new(read)
                .read_line(&mut request)
                .await
                .expect("read");
            let frame = ControlFrame::Reply { id: 1, reply };
            let mut line = serde_json::to_string(&frame).expect("json");
            line.push('\n');
            write.write_all(line.as_bytes()).await.expect("write");
            request
        })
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
    async fn console_pages_refuse_to_be_framed() {
        let app = test_app("");
        let mut req = HttpRequest::get("/network")
            .header("host", "127.0.0.1:3000")
            .body(Body::empty())
            .expect("req");
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            1234,
        )));
        let resp = app.oneshot(req).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["x-frame-options"], "DENY");
        assert_eq!(
            resp.headers()["content-security-policy"],
            "frame-ancestors 'none'"
        );
    }

    #[tokio::test]
    async fn adapter_mutation_validates_and_screen_input_requires_takeover() {
        let app = test_app("secret");
        let local = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234);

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

    #[tokio::test]
    async fn adapter_form_refuses_zero_short_and_unreadable_heartbeats() {
        let app = test_app("secret");
        let save = |heartbeat: &str| {
            let form = format!(
                "name=bot&kind=ws_client&url=ws://bot&heartbeat_ms={heartbeat}&reconnect_ms=500"
            );
            form_post("/network/adapters/add", &form)
        };
        for refused in ["0", "999", "", "15s"] {
            let target = redirect_target(&app, save(refused)).await;
            assert!(target.starts_with("/network?err="), "{refused}: {target}");
        }
        let accepted = redirect_target(&app, save("1000")).await;
        assert_eq!(accepted, "/network?ok=saved");
    }

    #[tokio::test]
    async fn repeated_switch_submits_keep_the_requested_state() {
        let app = test_app("secret");
        let save = "name=bot&kind=ws_client&url=ws://bot&heartbeat_ms=1000&reconnect_ms=500";
        redirect_target(&app, form_post("/network/adapters/add", save)).await;
        for _ in 0..2 {
            let off = form_post("/network/adapters/toggle", "name=bot&switch=off");
            redirect_target(&app, off).await;
        }
        redirect_target(&app, form_post("/network/adapters/add", save)).await;
        let network = page_html(&app, "/network").await;
        assert!(network.contains("name=\"switch\" value=\"on\""));

        for wanted in ["on", "off", "off"] {
            let form = format!("switch={wanted}");
            redirect_target(&app, form_post("/screen/takeover", &form)).await;
        }
        let input = form_post("/screen/input", "kind=key&key=Return");
        assert_eq!(status_of(&app, input).await, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn unreachable_engine_is_reported_instead_of_an_empty_outbox() {
        let html = page_html(&test_app("secret"), "/outbox").await;
        assert!(html.contains("class=\"alert-error\""));
        assert!(!html.contains("class=\"empty-state\""));
    }

    #[tokio::test]
    async fn outbox_page_shows_the_limits_the_engine_accepted() {
        let (sock, listener) = engine_socket("outbox");
        let engine = answer_once(listener, ControlReply::Ok(ControlData::Ack));
        let app = test_app_at(&sock, "secret");
        let form = "min_interval_ms=1234&max_queue_len=77&send_timeout_ms=45000";
        let target = redirect_target(&app, form_post("/outbox/config", form)).await;
        engine.await.expect("engine");
        let _ = std::fs::remove_file(&sock);
        assert_eq!(target, "/outbox");

        let html = page_html(&app, "/outbox").await;
        for value in ["value=\"1234\"", "value=\"77\"", "value=\"45000\""] {
            assert!(html.contains(value), "{value}");
        }
    }

    #[tokio::test]
    async fn event_stream_ends_after_logout() {
        let (sock, _quiet_engine) = engine_socket("logout");
        let app = test_app_at(&sock, "secret");
        let auth = form_post("/login/auth", "password=secret");
        let login = app.clone().oneshot(auth).await.expect("login");
        let cookie = login.headers()["set-cookie"].to_str().expect("cookie");
        let session = cookie.split(';').next().expect("session").to_owned();

        let subscribe = HttpRequest::get("/events/stream").header("cookie", &session);
        let subscribe = from_localhost(subscribe, Body::empty());
        let events = app.clone().oneshot(subscribe).await.expect("events");
        assert_eq!(events.status(), StatusCode::OK);
        let ended = tokio::spawn(to_bytes(events.into_body(), usize::MAX));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!ended.is_finished());

        let logout = HttpRequest::post("/logout")
            .header("cookie", &session)
            .header("origin", "http://127.0.0.1:3000");
        redirect_target(&app, from_localhost(logout, Body::empty())).await;
        let outcome = tokio::time::timeout(Duration::from_secs(5), ended).await;
        let _ = std::fs::remove_file(&sock);
        assert!(outcome.is_ok());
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
        let html = pages::render_messages(&Ok(vec![msg]), None, Some(1), &[]).into_string();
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
        let login_html =
            pages::render_login(&Ok(login), &Ok(vec![acc]), HostKind::Desktop, None).into_string();
        assert!(login_html.contains("<svg"));
        assert!(login_html.contains("1000000002"));
    }

    #[test]
    fn offline_account_is_marked_and_alerts_show_their_time() {
        let offline = LoginStateView {
            connected: true,
            session_ready: true,
            offline_tips: Some("连接<断开>".into()),
            ..LoginStateView::default()
        };
        let login_html =
            pages::render_login(&Ok(offline.clone()), &Ok(vec![]), HostKind::Desktop, None)
                .into_string();
        assert!(login_html.contains("已掉线"));
        assert!(login_html.contains("离线提示：连接&lt;断开&gt;"));
        let overview = pages::render_overview(&Ok(EngineStatusView::default()), &Ok(offline));
        assert!(overview.into_string().contains("已掉线"));

        let alert = control::AlertView {
            alert_id: 1,
            key: "account_offline".into(),
            severity: control::AlertSeverity::Error,
            message: "m".into(),
            created_ms: 1_700_000_000_000,
            acked: false,
        };
        let alerts_html = pages::render_alerts(&Ok(vec![alert]), None).into_string();
        assert!(alerts_html.contains("<time data-ms=\"1700000000000\">"));
    }

    #[test]
    fn renders_host_supplied_qr_png_when_no_url_exists() {
        let watch_login = LoginStateView {
            qr_png: Some("iVBORw0KGgo=".into()),
            ..LoginStateView::default()
        };
        let watch_html =
            pages::render_login(&Ok(watch_login), &Ok(vec![]), HostKind::Watch, None).into_string();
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
        let empty = Ok(LoginStateView::default());
        let none = Ok(vec![]);
        let watch =
            pages::render_login(&empty, &none, HostKind::Watch, Some("<b>x</b>")).into_string();
        assert!(watch.contains("操作失败：<code>&lt;b&gt;x&lt;/b&gt;</code>"));
        assert!(watch.contains(one_click));
        assert!(watch.contains("获取二维码即表示同意手表 QQ 的隐私政策。"));
        assert!(!watch.contains("切到接管"));

        let desktop = pages::render_login(&empty, &none, HostKind::Desktop, None).into_string();
        assert!(!desktop.contains("操作失败"));
        assert!(desktop.contains(one_click));
        assert!(!desktop.contains("隐私政策"));
    }

    #[tokio::test]
    async fn refresh_qr_failure_redirects_with_engine_reason() {
        let (sock, listener) = engine_socket("refresh");
        let refusal = ControlReply::Err {
            code: ErrorCode::BridgeFailed,
            message: "bridge RPC failed: privacy policy consent did not take effect".into(),
        };
        let engine = answer_once(listener, refusal);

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

        let enable = form_post("/screen/takeover", "switch=on");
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
        let logs_with = |authorization: &str| {
            let builder = HttpRequest::get("/logs").header("authorization", authorization);
            from_localhost(builder, Body::empty())
        };
        for _ in 0..11 {
            let proxied = status_of(&app, logs_with("Basic dXNlcjpwYXNz")).await;
            assert_eq!(proxied, StatusCode::UNAUTHORIZED);
        }
        for _ in 0..10 {
            let guess = status_of(&app, logs_with("Bearer wrong")).await;
            assert_eq!(guess, StatusCode::UNAUTHORIZED);
        }
        let locked = status_of(&app, logs_with("Bearer secret")).await;
        assert_eq!(locked, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn rejects_dash_prefixed_keysym_and_rate_limits_login() {
        let app = test_app("secret");
        let local = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234);

        redirect_target(&app, form_post("/screen/takeover", "switch=on")).await;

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
