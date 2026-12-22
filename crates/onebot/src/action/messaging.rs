use control::{
    ControlClient, ControlCommand, ControlData, ConversationId, MessageAction, MessageView,
};
use serde_json::{Value, json};

use crate::segment::{
    EscapeMode, SegmentCtx, encode_forward_nodes, parse_forward_nodes, parse_out_segments_mode,
    render_raw_message, to_onebot_segments,
};

use super::{
    OneBotResponse, TargetKind, map_ctrl_err, param_bool, param_i64, param_str, param_u64,
    parse_conversation, unwrap_json_reply,
};

pub async fn dispatch(
    client: &ControlClient,
    action: &str,
    params: &Value,
    media_base: Option<&str>,
) -> Option<OneBotResponse> {
    if let Some(resp) = dispatch_core(client, action, params, media_base).await {
        return Some(resp);
    }
    dispatch_extended(client, action, params, media_base).await
}

async fn dispatch_core(
    client: &ControlClient,
    action: &str,
    params: &Value,
    media_base: Option<&str>,
) -> Option<OneBotResponse> {
    let resp = match action {
        "get_msg" => handle_get_msg(client, params, media_base).await,
        "send_private_msg" => handle_send_msg(client, params, Some(TargetKind::Private)).await,
        "send_group_msg" => handle_send_msg(client, params, Some(TargetKind::Group)).await,
        "send_msg" => handle_send_msg(client, params, None).await,
        "delete_msg" => handle_delete_msg(client, params).await,
        "get_forward_msg" => handle_get_forward(client, params, media_base).await,
        "send_group_forward_msg" => {
            handle_send_forward(client, params, Some(TargetKind::Group)).await
        }
        "send_private_forward_msg" => {
            handle_send_forward(client, params, Some(TargetKind::Private)).await
        }
        "send_forward_msg" => handle_send_forward(client, params, None).await,
        _ => return None,
    };
    Some(resp)
}

async fn dispatch_extended(
    client: &ControlClient,
    action: &str,
    params: &Value,
    media_base: Option<&str>,
) -> Option<OneBotResponse> {
    let resp = match action {
        "get_group_msg_history" => {
            handle_history(client, params, TargetKind::Group, media_base).await
        }
        "get_friend_msg_history" => {
            handle_history(client, params, TargetKind::Private, media_base).await
        }
        "mark_msg_as_read" => handle_mark_read(client, params, None).await,
        "mark_private_msg_as_read" => {
            handle_mark_read(client, params, Some(TargetKind::Private)).await
        }
        "mark_group_msg_as_read" => handle_mark_read(client, params, Some(TargetKind::Group)).await,
        "set_msg_emoji_like" => handle_emoji_like(client, params, EmojiLikeOp::Set).await,
        "fetch_emoji_like" => handle_emoji_like(client, params, EmojiLikeOp::Fetch).await,
        "forward_friend_single_msg" => {
            handle_forward_single(client, params, TargetKind::Private).await
        }
        "forward_group_single_msg" => {
            handle_forward_single(client, params, TargetKind::Group).await
        }
        "friend_poke" | "group_poke" | "send_poke" => handle_poke(client, params).await,
        "set_input_status" => handle_input_status(client, params).await,
        "ocr_image" | ".ocr_image" => handle_ocr(client, params).await,
        _ => return None,
    };
    Some(resp)
}

async fn handle_get_msg(
    client: &ControlClient,
    params: &Value,
    media_base: Option<&str>,
) -> OneBotResponse {
    let Some(msg_id) = param_i64(params, "message_id").map(|v| v as i32) else {
        return OneBotResponse::err(1400, "missing message_id");
    };
    match client
        .request(ControlCommand::GetMessage { onebot_id: msg_id })
        .await
    {
        Ok(ControlData::Message(m)) => OneBotResponse::ok(encode_history_message(&m, media_base)),
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

async fn handle_send_msg(
    client: &ControlClient,
    params: &Value,
    forced: Option<TargetKind>,
) -> OneBotResponse {
    let Some(conv) = parse_conversation(params, forced) else {
        return OneBotResponse::err(1400, "missing user_id or group_id");
    };
    let Some(msg_val) = params.get("message") else {
        return OneBotResponse::err(1400, "missing message");
    };
    let mode = if param_bool(params, "auto_escape", false) {
        EscapeMode::PlainText
    } else {
        EscapeMode::ParseCq
    };
    let segments = match parse_out_segments_mode(msg_val, mode) {
        Ok(segs) if segs.is_empty() => return OneBotResponse::err(1400, "empty message"),
        Ok(segs) => segs,
        Err(e) => return OneBotResponse::err(1400, e.to_string()),
    };
    let temp_group_id = matches!(conv, ConversationId::Private { .. })
        .then(|| param_u64(params, "group_id"))
        .flatten();
    let cmd = ControlCommand::SendMessage {
        conversation: conv,
        segments,
        temp_group_id,
    };
    match client.request(cmd).await {
        Ok(ControlData::Sent { job_id, onebot_id }) => {
            let mut data = json!({ "job_id": job_id });
            if let Some(id) = onebot_id
                && let Some(obj) = data.as_object_mut()
            {
                obj.insert("message_id".into(), json!(id));
            }
            OneBotResponse::ok(data)
        }
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

async fn handle_delete_msg(client: &ControlClient, params: &Value) -> OneBotResponse {
    let Some(msg_id) = param_i64(params, "message_id").map(|v| v as i32) else {
        return OneBotResponse::err(1400, "missing message_id");
    };
    match client
        .request(ControlCommand::RecallMessage { onebot_id: msg_id })
        .await
    {
        Ok(_) => OneBotResponse::ok(Value::Null),
        Err(e) => map_ctrl_err(e),
    }
}

async fn handle_get_forward(
    client: &ControlClient,
    params: &Value,
    media_base: Option<&str>,
) -> OneBotResponse {
    let Some(id) = params
        .get("id")
        .or_else(|| params.get("message_id"))
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
    else {
        return OneBotResponse::err(1400, "missing forward id");
    };
    match client.request(ControlCommand::GetForwardMsg { id }).await {
        Ok(ControlData::ForwardMessages { onebot_id, nodes }) => OneBotResponse::ok(
            json!({ "messages": encode_forward_nodes(&nodes, onebot_id, media_base) }),
        ),
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

async fn handle_send_forward(
    client: &ControlClient,
    params: &Value,
    forced: Option<TargetKind>,
) -> OneBotResponse {
    let Some(conversation) = parse_conversation(params, forced) else {
        return OneBotResponse::err(1400, "missing target id");
    };
    let Some(raw_nodes) = params.get("messages") else {
        return OneBotResponse::err(1400, "missing messages");
    };
    let nodes = match parse_forward_nodes(raw_nodes) {
        Ok(nodes) => nodes,
        Err(e) => return OneBotResponse::err(1400, e.to_string()),
    };
    match client
        .request(ControlCommand::SendForwardMessage {
            conversation,
            nodes,
        })
        .await
    {
        Ok(ControlData::Sent {
            onebot_id: Some(id),
            ..
        }) => OneBotResponse::ok(json!({ "message_id": id })),
        Ok(_) => OneBotResponse::ok(Value::Null),
        Err(e) => map_ctrl_err(e),
    }
}

async fn handle_history(
    client: &ControlClient,
    params: &Value,
    target: TargetKind,
    media_base: Option<&str>,
) -> OneBotResponse {
    let Some(conversation) = parse_conversation(params, Some(target)) else {
        return OneBotResponse::err(1400, "missing target id");
    };
    let act = MessageAction::GetHistory {
        conversation,
        message_seq: param_u64(params, "message_seq"),
        count: param_u64(params, "count").unwrap_or(20).min(100) as u32,
        reverse_order: param_bool(params, "reverseOrder", false),
    };
    match client.request(ControlCommand::MessageExt(act)).await {
        Ok(ControlData::Messages { messages }) => {
            let encoded: Vec<Value> = messages
                .iter()
                .map(|m| encode_history_message(m, media_base))
                .collect();
            OneBotResponse::ok(json!({ "messages": encoded }))
        }
        Ok(ControlData::Json { value }) => OneBotResponse::ok(value),
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

fn encode_history_message(m: &MessageView, media_base: Option<&str>) -> Value {
    let mut sender = json!({ "nickname": m.sender_name });
    if let Some(obj) = sender.as_object_mut() {
        if let Some(uin) = m.sender_uin {
            obj.insert("user_id".into(), json!(uin));
        }
        if let Some(card) = &m.sender_card {
            obj.insert("card".into(), json!(card));
        }
        if let Some(role) = &m.sender_role {
            obj.insert("role".into(), json!(role));
        }
    }
    let message_type = match m.conversation {
        ConversationId::Group { .. } => "group",
        ConversationId::Private { .. } => "private",
    };
    let mut out = json!({
        "message_id": m.onebot_id,
        "real_id": m.onebot_id,
        "message_seq": m.msg_seq.unwrap_or(0),
        "message_type": message_type,
        "time": m.msg_time_ms / 1000,
        "sender": sender,
        "message": to_onebot_segments(&m.segments, SegmentCtx::of(m, media_base)),
        "raw_message": render_raw_message(&m.segments, SegmentCtx::of(m, media_base)),
    });
    if let Some(obj) = out.as_object_mut() {
        if let Some(uin) = m.sender_uin {
            obj.insert("user_id".into(), json!(uin));
        }
        if let ConversationId::Group { group_id } = m.conversation {
            obj.insert("group_id".into(), json!(group_id));
        }
    }
    out
}

async fn handle_mark_read(
    client: &ControlClient,
    params: &Value,
    forced: Option<TargetKind>,
) -> OneBotResponse {
    let Some(conversation) = parse_conversation(params, forced) else {
        return OneBotResponse::err(1400, "missing user_id or group_id");
    };
    unwrap_json_reply(
        client
            .request(ControlCommand::MessageExt(MessageAction::MarkRead {
                conversation,
            }))
            .await,
    )
}

#[derive(Clone, Copy)]
enum EmojiLikeOp {
    Set,
    Fetch,
}

async fn handle_emoji_like(
    client: &ControlClient,
    params: &Value,
    op: EmojiLikeOp,
) -> OneBotResponse {
    let Some(act) = parse_emoji_like(params, op) else {
        return OneBotResponse::err(1400, "missing message_id or emoji_id");
    };
    unwrap_json_reply(client.request(ControlCommand::MessageExt(act)).await)
}

fn parse_emoji_like(params: &Value, op: EmojiLikeOp) -> Option<MessageAction> {
    let onebot_id = param_i64(params, "message_id")? as i32;
    let emoji_id = param_text(params, "emoji_id").or_else(|| param_text(params, "emojiId"))?;
    Some(match op {
        EmojiLikeOp::Set => MessageAction::SetEmojiLike {
            onebot_id,
            emoji_id,
            set: param_bool(params, "set", true),
        },
        EmojiLikeOp::Fetch => MessageAction::FetchEmojiLike {
            onebot_id,
            emoji_id,
            emoji_type: param_text(params, "emojiType")
                .or_else(|| param_text(params, "emoji_type")),
        },
    })
}

fn param_text(params: &Value, key: &str) -> Option<String> {
    param_str(params, key).or_else(|| param_u64(params, key).map(|n| n.to_string()))
}

async fn handle_forward_single(
    client: &ControlClient,
    params: &Value,
    target: TargetKind,
) -> OneBotResponse {
    let (Some(onebot_id), Some(dst)) = (
        param_i64(params, "message_id").map(|v| v as i32),
        parse_conversation(params, Some(target)),
    ) else {
        return OneBotResponse::err(1400, "missing message_id or target id");
    };
    unwrap_json_reply(
        client
            .request(ControlCommand::MessageExt(MessageAction::ForwardSingle {
                onebot_id,
                dst,
            }))
            .await,
    )
}

async fn handle_poke(client: &ControlClient, params: &Value) -> OneBotResponse {
    let Some(user_id) = param_u64(params, "user_id").or_else(|| param_u64(params, "target_id"))
    else {
        return OneBotResponse::err(1400, "missing user_id");
    };
    let act = MessageAction::SendPoke {
        group_id: param_u64(params, "group_id"),
        user_id,
    };
    unwrap_json_reply(client.request(ControlCommand::MessageExt(act)).await)
}

async fn handle_input_status(client: &ControlClient, params: &Value) -> OneBotResponse {
    let Some(user_id) = param_u64(params, "user_id") else {
        return OneBotResponse::err(1400, "missing user_id");
    };
    let act = MessageAction::SetInputStatus {
        user_id,
        event_type: param_u64(params, "event_type").unwrap_or(1) as u32,
    };
    unwrap_json_reply(client.request(ControlCommand::MessageExt(act)).await)
}

async fn handle_ocr(client: &ControlClient, params: &Value) -> OneBotResponse {
    let Some(path_or_url) = param_str(params, "image") else {
        return OneBotResponse::err(1400, "missing image");
    };
    unwrap_json_reply(
        client
            .request(ControlCommand::MessageExt(MessageAction::OcrImage {
                path_or_url,
            }))
            .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unknown_cq_codes_are_rejected_before_the_engine() {
        let client = ControlClient::new("/tmp/nonexistent_cym_cq.sock");
        let params = json!({ "group_id": 1, "message": "roll [CQ:dice]" });
        let resp = dispatch(&client, "send_msg", &params, None)
            .await
            .expect("routed");
        assert_eq!(resp.retcode, 1400);
        assert_eq!(resp.message, "unsupported segment type: dice");
    }

    #[test]
    fn emoji_like_accepts_napcat_names_and_an_explicit_type() {
        let params = json!({ "message_id": 3, "emojiId": 128_512, "emojiType": "1" });
        assert_eq!(
            parse_emoji_like(&params, EmojiLikeOp::Fetch),
            Some(MessageAction::FetchEmojiLike {
                onebot_id: 3,
                emoji_id: "128512".into(),
                emoji_type: Some("1".into()),
            })
        );
        let set = json!({ "message_id": 3, "emoji_id": "76", "set": 0 });
        assert_eq!(
            parse_emoji_like(&set, EmojiLikeOp::Set),
            Some(MessageAction::SetEmojiLike {
                onebot_id: 3,
                emoji_id: "76".into(),
                set: false,
            })
        );
        assert_eq!(
            parse_emoji_like(&json!({ "message_id": 3 }), EmojiLikeOp::Set),
            None
        );
    }
}
