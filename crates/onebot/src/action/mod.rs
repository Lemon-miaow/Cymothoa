mod account;
mod file;
mod friend;
mod group;
mod messaging;

use control::{ControlClient, ControlData, ControlError, ConversationId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy)]
pub(crate) enum TargetKind {
    Group,
    Private,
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
    media_base: Option<&str>,
) -> OneBotResponse {
    let canonical = strip_action_suffix(action);
    if matches!(
        canonical,
        "send_packet" | "nc_get_packet_status" | "get_rkey"
    ) {
        return OneBotResponse::err(1501, "packet-layer action outside Cymothoa architecture");
    }
    if let Some(resp) = account::dispatch(client, canonical, params).await {
        return resp;
    }
    if let Some(resp) = messaging::dispatch(client, canonical, params, media_base).await {
        return resp;
    }
    if let Some(resp) = group::dispatch(client, canonical, params).await {
        return resp;
    }
    if let Some(resp) = friend::dispatch(client, canonical, params).await {
        return resp;
    }
    if let Some(resp) = file::dispatch(client, canonical, params, media_base).await {
        return resp;
    }
    OneBotResponse::err(1404, format!("unsupported action: {action}"))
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
    match kind {
        Some(TargetKind::Group) => {
            param_u64(params, "group_id").map(|group_id| ConversationId::Group { group_id })
        }
        Some(TargetKind::Private) => {
            param_u64(params, "user_id").map(|uin| ConversationId::Private { uin })
        }
        None => param_u64(params, "group_id")
            .map(|group_id| ConversationId::Group { group_id })
            .or_else(|| param_u64(params, "user_id").map(|uin| ConversationId::Private { uin })),
    }
}

pub(crate) fn param_str(params: &Value, key: &str) -> Option<String> {
    params.get(key).and_then(Value::as_str).map(str::to_string)
}

pub(crate) fn param_bool(params: &Value, key: &str, default: bool) -> bool {
    params
        .get(key)
        .and_then(|v| {
            v.as_bool()
                .or_else(|| v.as_str().and_then(|s| s.parse::<bool>().ok()))
        })
        .unwrap_or(default)
}

pub(crate) fn param_u64(params: &Value, key: &str) -> Option<u64> {
    let val = params.get(key)?;
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.parse::<u64>().ok()))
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
        other => OneBotResponse::err(1503, other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_packet_layer_actions_explicitly_with_1501() {
        let client = ControlClient::new("/tmp/nonexistent_cym_act.sock");
        let resp = dispatch_action(&client, "send_packet", &serde_json::json!({}), None).await;
        assert_eq!(resp.retcode, 1501);
        assert_eq!(
            strip_action_suffix("send_group_msg_async"),
            "send_group_msg"
        );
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
}
