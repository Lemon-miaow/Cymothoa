use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use control::{
    AdapterConfig, AdapterKind, ControlCommand, ControlData, ControlError, ErrorCode,
    MessageFormat, WsRole,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::io::ReaderStream;

use crate::access::{bound_session, is_foreign_fetch, is_valid_origin, session_ended};
use crate::screen::{ScreenInput, input_args, screen_target, send_input};
use crate::view::{SwitchTo, parse_at_least};
use crate::{WebUiState, pages_network, pages_ops, screen_live, screen_ws};

#[derive(Deserialize, Default)]
pub struct NetworkQuery {
    pub err: Option<String>,
    pub ok: Option<String>,
}

pub async fn network_handler(
    State(state): State<WebUiState>,
    Query(q): Query<NetworkQuery>,
) -> impl IntoResponse {
    let statuses = state.network.statuses().await;
    let adapters = state.network.adapters().await;
    pages_network::render_network(&statuses, &adapters, q.err.as_deref(), q.ok.as_deref())
}

#[derive(Deserialize)]
pub struct AddAdapterForm {
    pub name: String,
    pub kind: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub post_secret: String,
    #[serde(default)]
    pub format: MessageFormat,
    #[serde(default)]
    pub role: WsRole,
    #[serde(default)]
    pub heartbeat_ms: String,
    #[serde(default)]
    pub reconnect_ms: String,
    #[serde(default)]
    pub report_self: Option<String>,
}

pub async fn add_adapter_handler(
    State(state): State<WebUiState>,
    Form(form): Form<AddAdapterForm>,
) -> Response {
    let entry = match build_adapter_from_form(form) {
        Ok(cfg) => cfg,
        Err(msg) => return redirect_network_err(msg),
    };
    let mut adapters = state.network.adapters().await;
    if let Some(slot) = adapters.iter_mut().find(|a| a.name == entry.name) {
        *slot = AdapterConfig {
            enabled: slot.enabled,
            ..entry
        };
    } else {
        adapters.push(entry);
    }
    match state.network.apply_adapters(adapters).await {
        Ok(()) => Redirect::to("/network?ok=saved").into_response(),
        Err(err) => redirect_network_err(&err),
    }
}

fn build_adapter_from_form(form: AddAdapterForm) -> Result<AdapterConfig, &'static str> {
    let kind = AdapterKind::parse_str(form.kind.trim()).ok_or("适配器类型无效")?;
    let port = match kind {
        AdapterKind::HttpServer | AdapterKind::WsServer => {
            parse_at_least(&form.port, 1).ok_or("监听端口须为 1 至 65535 的整数")?
        }
        AdapterKind::WsClient | AdapterKind::HttpPost => 0,
    };
    let heartbeat_ms =
        parse_at_least(&form.heartbeat_ms, 1000).ok_or("心跳间隔须为不小于 1000 的整数")?;
    let reconnect_ms =
        parse_at_least(&form.reconnect_ms, 500).ok_or("重连间隔须为不小于 500 的整数")?;
    let host = if form.host.trim().is_empty() {
        "127.0.0.1".into()
    } else {
        form.host.trim().to_string()
    };
    let report_self = form
        .report_self
        .as_deref()
        .is_some_and(|v| matches!(v, "1" | "true" | "on"));
    Ok(AdapterConfig {
        name: form.name.trim().to_string(),
        kind,
        enabled: true,
        host,
        port,
        url: form.url.trim().to_string(),
        token: form.token,
        post_secret: form.post_secret,
        format: form.format,
        report_self,
        heartbeat_ms,
        reconnect_ms,
        role: form.role,
    })
}

#[derive(Deserialize)]
pub struct AdapterSwitchForm {
    pub name: String,
    pub switch: SwitchTo,
}

pub async fn toggle_adapter_handler(
    State(state): State<WebUiState>,
    Form(form): Form<AdapterSwitchForm>,
) -> Response {
    let mut adapters = state.network.adapters().await;
    let Some(item) = adapters.iter_mut().find(|a| a.name == form.name) else {
        return redirect_network_err("适配器不存在");
    };
    item.enabled = form.switch == SwitchTo::On;
    match state.network.apply_adapters(adapters).await {
        Ok(()) => Redirect::to("/network?ok=toggled").into_response(),
        Err(err) => redirect_network_err(&err),
    }
}

#[derive(Deserialize)]
pub struct AdapterNameForm {
    pub name: String,
}

pub async fn delete_adapter_handler(
    State(state): State<WebUiState>,
    Form(form): Form<AdapterNameForm>,
) -> Response {
    let mut adapters = state.network.adapters().await;
    let before = adapters.len();
    adapters.retain(|a| a.name != form.name);
    if adapters.len() == before {
        return redirect_network_err("适配器不存在");
    }
    match state.network.apply_adapters(adapters).await {
        Ok(()) => Redirect::to("/network?ok=deleted").into_response(),
        Err(err) => redirect_network_err(&err),
    }
}

fn redirect_network_err(err: &str) -> Response {
    redirect_with_err("/network", err)
}

pub(crate) fn redirect_with_err(path: &str, err: &str) -> Response {
    let encoded: String = err
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    Redirect::to(&format!("{path}?err={encoded}")).into_response()
}

#[derive(Deserialize)]
pub struct DebugActionForm {
    pub action: String,
    #[serde(default)]
    pub custom_action: String,
    #[serde(default)]
    pub params_json: String,
}

pub async fn debug_action_handler(
    State(state): State<WebUiState>,
    Form(form): Form<DebugActionForm>,
) -> impl IntoResponse {
    let action_name = if form.custom_action.trim().is_empty() {
        form.action.trim().to_string()
    } else {
        form.custom_action.trim().to_string()
    };
    let raw_params = if form.params_json.trim().is_empty() {
        "{}".to_string()
    } else {
        form.params_json.clone()
    };
    let parsed: Result<Value, _> = serde_json::from_str(&raw_params);
    let output = match parsed {
        Ok(params) => {
            let val = state.actions.execute(action_name.clone(), params).await;
            serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())
        }
        Err(err) => serde_json::to_string_pretty(&json!({
            "status": "failed",
            "retcode": 1400,
            "message": format!("JSON 参数解析失败: {err}"),
        }))
        .unwrap_or_default(),
    };
    pages_ops::render_debug(None, Some(&action_name), Some(&raw_params), Some(&output))
}

pub async fn media_proxy_handler(
    State(state): State<WebUiState>,
    Path((native_msg_id, element_id)): Path<(u64, String)>,
) -> Response {
    let cmd = ControlCommand::GetMedia {
        native_msg_id,
        element_id,
    };
    match state.client.request(cmd).await {
        Ok(ControlData::Media(m)) => stream_media_inline(&m.local_path, &m.file_name).await,
        Ok(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        Err(ControlError::Remote { code, .. }) => map_media_status(code).into_response(),
        Err(_) => StatusCode::BAD_GATEWAY.into_response(),
    }
}

async fn stream_media_inline(path: &str, file_name: &str) -> Response {
    let ct = detect_media_content_type(path, file_name);
    match tokio::fs::File::open(path).await {
        Ok(file) => (
            [("content-type", ct), ("x-content-type-options", "nosniff")],
            Body::from_stream(ReaderStream::new(file)),
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

fn detect_media_content_type(path: &str, file_name: &str) -> &'static str {
    if let Some(ct) = guess_mime_from_ext(file_name).or_else(|| guess_mime_from_ext(path)) {
        return ct;
    }
    sniff_magic_content_type(path).unwrap_or("application/octet-stream")
}

fn guess_mime_from_ext(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") {
        Some("image/png")
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        Some("image/jpeg")
    } else if lower.ends_with(".gif") {
        Some("image/gif")
    } else if lower.ends_with(".webp") {
        Some("image/webp")
    } else if lower.ends_with(".bmp") {
        Some("image/bmp")
    } else {
        None
    }
}

fn sniff_magic_content_type(path: &str) -> Option<&'static str> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 16];
    let n = f.read(&mut buf).ok()?;
    let head = &buf[..n];
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 && head[2] == 0xFF {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else if head.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

fn map_media_status(code: ErrorCode) -> StatusCode {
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

#[derive(Deserialize, Default)]
pub struct ScreenQuery {
    pub msg: Option<String>,
}

pub async fn screen_page_handler(
    State(state): State<WebUiState>,
    Query(q): Query<ScreenQuery>,
) -> impl IntoResponse {
    let enabled = state.takeover.load(Ordering::Relaxed);
    let target = screen_target(&state.full_config);
    pages_ops::render_screen(target, enabled, q.msg.as_deref())
}

#[derive(Deserialize)]
pub struct TakeoverForm {
    pub switch: SwitchTo,
}

pub async fn screen_takeover_handler(
    State(state): State<WebUiState>,
    Form(form): Form<TakeoverForm>,
) -> impl IntoResponse {
    let (enabled, label) = match form.switch {
        SwitchTo::On => (true, "takeover"),
        SwitchTo::Off => (false, "readonly"),
    };
    state.takeover.store(enabled, Ordering::SeqCst);
    Redirect::to(&format!("/screen?msg={label}"))
}

#[derive(Deserialize)]
pub struct ScreenInputForm {
    pub kind: String,
    #[serde(default)]
    pub x: Option<u32>,
    #[serde(default)]
    pub y: Option<u32>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
}

pub async fn screen_input_handler(
    State(state): State<WebUiState>,
    Form(form): Form<ScreenInputForm>,
) -> Response {
    if !state.takeover.load(Ordering::SeqCst) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let fields = (
        form.kind.as_str(),
        form.x.zip(form.y),
        form.key.as_deref(),
        form.text.as_deref(),
    );
    let input = match fields {
        ("click", Some((x, y)), _, _) => ScreenInput::Click { x, y },
        ("key", _, Some(key), _) => ScreenInput::Key(key),
        ("text", _, _, Some(text)) => ScreenInput::Text(text),
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    let target = screen_target(&state.full_config);
    let Some(args) = input_args(target, input) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let status = if send_input(target, &args).await {
        "sent"
    } else {
        "failed"
    };
    Redirect::to(&format!("/screen?msg={status}")).into_response()
}

pub async fn screen_live_handler(State(state): State<WebUiState>, headers: HeaderMap) -> Response {
    if is_foreign_fetch(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let session = bound_session(&state.config.password, &headers);
    let access = session_ended(state.sessions.clone(), session);
    screen_live::live_response(state.full_config.clone(), &state.live_slots, access).await
}

/// Browsers send cookies on cross-site WebSocket handshakes, so Origin and takeover are checked here.
pub async fn screen_ws_handler(
    State(state): State<WebUiState>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    if !is_valid_origin(&headers) || !state.takeover.load(Ordering::SeqCst) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let session = bound_session(&state.config.password, &headers);
    match upgrade {
        Ok(ws) => ws
            .max_message_size(screen_ws::MAX_WS_MESSAGE)
            .max_frame_size(screen_ws::MAX_WS_MESSAGE)
            .on_upgrade(move |socket| screen_ws::run_session(socket, state, session))
            .into_response(),
        Err(rejection) => rejection.into_response(),
    }
}
