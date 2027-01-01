mod account;
mod chat_tools;
mod file;
mod friend;
mod group;
mod group_settings;
mod messaging;
mod quick;
mod social;
mod stream;
mod transfer;

pub use quick::run_quick_operation;

use control::{ControlClient, ControlData, ControlError, ConversationId, MessageFormat};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::media_link::MediaLinks;

#[derive(Clone, Copy)]
pub(crate) enum TargetKind {
    Group,
    Private,
}

/// How the calling adapter wants messages written in replies.
#[derive(Debug, Clone, Default)]
pub struct ReplyStyle {
    pub media_links: Option<MediaLinks>,
    pub format: MessageFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OneBotResponse {
    pub status: String,
    pub retcode: i32,
    pub data: Value,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub message: String,
}

impl OneBotResponse {
    pub fn ok(data: Value) -> Self {
        Self {
            status: "ok".into(),
            retcode: 0,
            data,
            message: String::new(),
        }
    }

    pub fn err(retcode: i32, message: impl Into<String>) -> Self {
        Self {
            status: "failed".into(),
            retcode,
            data: Value::Null,
            message: message.into(),
        }
    }
}

/// Dispatches a OneBot v11 or extended action against the engine control client.
pub async fn dispatch_action(
    client: &ControlClient,
    action: &str,
    params: &Value,
    style: &ReplyStyle,
) -> OneBotResponse {
    let canonical = strip_action_suffix(action);
    if let Some(reason) = unsupported_reason(canonical) {
        return OneBotResponse::err(1501, reason);
    }
    if let Some(resp) = account::dispatch(client, canonical, params).await {
        return resp;
    }
    if let Some(resp) = messaging::dispatch(client, canonical, params, style).await {
        return resp;
    }
    if let Some(resp) = group::dispatch(client, canonical, params).await {
        return resp;
    }
    if let Some(resp) = friend::dispatch(client, canonical, params).await {
        return resp;
    }
    if let Some(resp) = file::dispatch(client, canonical, params, style.media_links.as_ref()).await
    {
        return resp;
    }
    if let Some(resp) = dispatch_extension(client, canonical, params, style).await {
        return resp;
    }
    OneBotResponse::err(1404, format!("unsupported action: {action}"))
}

async fn dispatch_extension(
    client: &ControlClient,
    action: &str,
    params: &Value,
    style: &ReplyStyle,
) -> Option<OneBotResponse> {
    if let Some(resp) = social::dispatch(client, action, params).await {
        return Some(resp);
    }
    if let Some(resp) = chat_tools::dispatch(client, action, params, style).await {
        return Some(resp);
    }
    if let Some(resp) = group_settings::dispatch(client, action, params).await {
        return Some(resp);
    }
    if let Some(resp) = transfer::dispatch(client, action, params).await {
        return Some(resp);
    }
    if let Some(resp) = stream::dispatch(client, action, params).await {
        return Some(resp);
    }
    quick::dispatch(client, action, params, style).await
}

fn unsupported_reason(action: &str) -> Option<&'static str> {
    match action {
        "send_packet"
        | "nc_get_packet_status"
        | "get_rkey"
        | "nc_get_rkey"
        | "get_rkey_server"
        | "set_group_todo"
        | "complete_group_todo"
        | "cancel_group_todo" => Some("packet-layer action outside Cymothoa architecture"),
        "set_group_anonymous" | "set_group_anonymous_ban" => Some(
            "anonymous chat is retired server-side and neither host kernel exposes a working switch or ban call",
        ),
        "set_group_special_title" => Some(
            "neither host kernel has a confirmed member special title setter; NapCat sets it with a raw OIDB packet",
        ),
        "download_file_stream" | "download_file_image_stream" | "download_file_record_stream" => {
            Some("answers in several frames; call it over HTTP or WebSocket")
        }
        _ => None,
    }
}

fn strip_action_suffix(action: &str) -> &str {
    action
        .strip_suffix("_async")
        .or_else(|| action.strip_suffix("_rate_limited"))
        .unwrap_or(action)
}

pub(crate) fn parse_conversation(
    params: &Value,
    forced: Option<TargetKind>,
) -> Option<ConversationId> {
    let kind = forced.or_else(
        || match params.get("message_type").and_then(Value::as_str) {
            Some("group") => Some(TargetKind::Group),
            Some("private") => Some(TargetKind::Private),
            _ => None,
        },
    );
    let group = || param_id(params, "group_id").map(|group_id| ConversationId::Group { group_id });
    let private = || param_id(params, "user_id").map(|uin| ConversationId::Private { uin });
    match kind {
        Some(TargetKind::Group) => group(),
        Some(TargetKind::Private) => private(),
        None => match optional_id(params, "group_id").ok()? {
            Some(group_id) => Some(ConversationId::Group { group_id }),
            None => private(),
        },
    }
}

pub(crate) type Parsed<T> = Result<T, OneBotResponse>;

/// Absent, null, and empty mean "not given"; any other value must be readable by `read`.
pub(crate) fn optional_param<T>(
    params: &Value,
    key: &str,
    read: impl FnOnce(&Value, &str) -> Option<T>,
) -> Parsed<Option<T>> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.is_empty() => Ok(None),
        Some(_) => match read(params, key) {
            Some(value) => Ok(Some(value)),
            None => Err(OneBotResponse::err(1400, format!("invalid {key}"))),
        },
    }
}

pub(crate) fn required_param<T>(
    params: &Value,
    key: &str,
    read: impl FnOnce(&Value, &str) -> Option<T>,
) -> Parsed<T> {
    optional_param(params, key, read)?.ok_or_else(|| missing(key))
}

pub(crate) fn optional_id(params: &Value, key: &str) -> Parsed<Option<u64>> {
    Ok(optional_param(params, key, param_u64)?.filter(|id| *id > 0))
}

pub(crate) fn required_id(params: &Value, key: &str) -> Parsed<u64> {
    optional_id(params, key)?.ok_or_else(|| missing(key))
}

pub(crate) fn missing(what: &str) -> OneBotResponse {
    OneBotResponse::err(1400, format!("missing {what}"))
}

/// Reads an account or group number, where clients send 0 or an empty string for "none".
pub(crate) fn param_id(params: &Value, key: &str) -> Option<u64> {
    param_u64(params, key).filter(|id| *id > 0)
}

pub(crate) fn param_str(params: &Value, key: &str) -> Option<String> {
    text_of(params.get(key)?)
}

/// Reads text, accepting a bare JSON number for clients that send digit-only values unquoted.
pub(crate) fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub(crate) fn param_bool(params: &Value, key: &str, default: bool) -> bool {
    param_flag(params, key).unwrap_or(default)
}

/// Reads a flag sent as a JSON bool, a 0/1 number, or a `true`/`false`/`1`/`0` string in any case.
pub(crate) fn param_flag(params: &Value, key: &str) -> Option<bool> {
    match params.get(key)? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|n| n != 0),
        Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn param_u64(params: &Value, key: &str) -> Option<u64> {
    let val = params.get(key)?;
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.parse::<u64>().ok()))
}

pub(crate) fn param_u32(params: &Value, key: &str) -> Option<u32> {
    param_u64(params, key).and_then(|n| u32::try_from(n).ok())
}

pub(crate) fn param_i64(params: &Value, key: &str) -> Option<i64> {
    let val = params.get(key)?;
    val.as_i64()
        .or_else(|| val.as_str().and_then(|s| s.parse::<i64>().ok()))
}

pub(crate) fn unwrap_json_reply(res: Result<ControlData, ControlError>) -> OneBotResponse {
    match res {
        Ok(ControlData::Json { value }) => OneBotResponse::ok(value),
        Ok(ControlData::Ack) => OneBotResponse::ok(Value::Null),
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

pub(crate) fn map_ctrl_err(err: ControlError) -> OneBotResponse {
    match err {
        ControlError::Remote { code, message } => {
            let retcode = match code {
                control::ErrorCode::InvalidArgument => 1400,
                control::ErrorCode::NotFound => 1404,
                control::ErrorCode::LimitExceeded => 1429,
                control::ErrorCode::Unsupported => 1501,
                _ => 1500,
            };
            OneBotResponse::err(retcode, message)
        }
        err @ ControlError::LineTooLong(_) => OneBotResponse::err(1429, err.to_string()),
        other => OneBotResponse::err(1503, other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_packet_layer_actions_explicitly_with_1501() {
        let client = ControlClient::new("/tmp/nonexistent_cym_act.sock");
        let style = ReplyStyle::default();
        let resp = dispatch_action(&client, "send_packet", &serde_json::json!({}), &style).await;
        assert_eq!(resp.retcode, 1501);
        assert_eq!(
            strip_action_suffix("send_group_msg_async"),
            "send_group_msg"
        );
    }

    #[tokio::test]
    async fn host_less_actions_get_1501_and_unknown_names_get_1404() {
        let client = ControlClient::new("/tmp/nonexistent_cym_act.sock");
        let params = serde_json::json!({ "group_id": 1, "user_id": 2 });
        let style = ReplyStyle::default();
        for action in [
            "set_group_special_title",
            "set_group_anonymous_ban",
            "set_group_anonymous",
            "nc_get_rkey",
            "get_rkey_server",
            "set_group_todo",
            "complete_group_todo",
            "cancel_group_todo",
            "download_file_stream",
        ] {
            let resp = dispatch_action(&client, action, &params, &style).await;
            assert_eq!(resp.retcode, 1501, "{action}");
        }
        let unknown = dispatch_action(&client, "definitely_not_an_action", &params, &style).await;
        assert_eq!(unknown.retcode, 1404);
    }

    #[test]
    fn flags_accept_bools_numbers_and_strings() {
        let params = serde_json::json!({
            "b": true, "n": 1, "z": 0, "s1": "1", "st": "True", "s0": "0", "sf": "False", "junk": "yes"
        });
        for key in ["b", "n", "s1", "st"] {
            assert!(param_bool(&params, key, false), "{key}");
        }
        for key in ["z", "s0", "sf"] {
            assert!(!param_bool(&params, key, true), "{key}");
        }
        assert_eq!(param_flag(&params, "junk"), None);
        assert!(!param_bool(&params, "missing", false));
    }

    #[test]
    fn zero_ids_mean_no_target_and_bare_numbers_count_as_text() {
        let params = serde_json::json!({ "group_id": 0, "user_id": "7", "card": 123 });
        assert_eq!(
            parse_conversation(&params, None),
            Some(ConversationId::Private { uin: 7 })
        );
        assert_eq!(parse_conversation(&params, Some(TargetKind::Group)), None);
        assert_eq!(param_str(&params, "card").as_deref(), Some("123"));
    }

    #[test]
    fn junk_ids_are_refused_while_blank_ones_mean_not_given() {
        let params = serde_json::json!({
            "null": null, "empty": "", "zero": 0, "word": "abc", "float": 1.5, "id": "12"
        });
        let retcode = |parsed: Parsed<u64>| parsed.err().map(|resp| resp.retcode);
        for key in ["absent", "null", "empty", "zero"] {
            assert_eq!(optional_id(&params, key).ok(), Some(None), "{key}");
            assert_eq!(retcode(required_id(&params, key)), Some(1400), "{key}");
        }
        for key in ["word", "float"] {
            assert!(optional_id(&params, key).is_err(), "{key}");
            assert_eq!(retcode(required_id(&params, key)), Some(1400), "{key}");
        }
        assert_eq!(required_id(&params, "id").ok(), Some(12));
    }

    #[test]
    fn junk_group_id_never_redirects_a_message_to_the_user() {
        let params = serde_json::json!({ "group_id": "abc", "user_id": 7 });
        assert_eq!(parse_conversation(&params, None), None);
    }

    #[test]
    fn host_unsupported_errors_become_1501() {
        let remote = |code| ControlError::Remote {
            code,
            message: "poke is not supported by the watch host".into(),
        };
        let resp = map_ctrl_err(remote(control::ErrorCode::Unsupported));
        assert_eq!(resp.retcode, 1501);
        assert_eq!(
            map_ctrl_err(remote(control::ErrorCode::BridgeFailed)).retcode,
            1500
        );
    }

    #[test]
    fn requests_over_the_control_limit_become_1429() {
        let resp = map_ctrl_err(ControlError::LineTooLong(7));
        assert_eq!(resp.retcode, 1429);
    }
}
