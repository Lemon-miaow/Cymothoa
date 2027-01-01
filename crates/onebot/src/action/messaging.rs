use std::time::Duration;

use control::{
    ControlClient, ControlCommand, ControlData, ControlError, ConversationId, ErrorCode,
    MessageAction, MessageFormat, MessageView,
};
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::media_link::MediaLinks;
use crate::segment::{
    EscapeMode, SegmentCtx, encode_forward_nodes, is_node_message, parse_forward_nodes,
    parse_out_segments_mode, render_raw_message, to_onebot_segments,
};

use super::{
    OneBotResponse, Parsed, ReplyStyle, TargetKind, map_ctrl_err, missing, optional_id,
    optional_param, param_bool, param_flag, param_i64, param_id, param_str, param_u32, param_u64,
    parse_conversation, unwrap_json_reply,
};

const REACTIONS_WAIT: Duration = Duration::from_secs(2);

pub async fn dispatch(
    client: &ControlClient,
    action: &str,
    params: &Value,
    style: &ReplyStyle,
) -> Option<OneBotResponse> {
    if let Some(resp) = dispatch_core(client, action, params, style).await {
        return Some(resp);
    }
    dispatch_extended(client, action, params, style).await
}

async fn dispatch_core(
    client: &ControlClient,
    action: &str,
    params: &Value,
    style: &ReplyStyle,
) -> Option<OneBotResponse> {
    let resp = match action {
        "get_msg" => handle_get_msg(client, params, style).await,
        "send_private_msg" => handle_send_msg(client, params, Some(TargetKind::Private)).await,
        "send_group_msg" => handle_send_msg(client, params, Some(TargetKind::Group)).await,
        "send_msg" => handle_send_msg(client, params, None).await,
        "delete_msg" => handle_delete_msg(client, params).await,
        "get_forward_msg" => handle_get_forward(client, params, style.media_links.as_ref()).await,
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
    style: &ReplyStyle,
) -> Option<OneBotResponse> {
    let resp = match action {
        "get_group_msg_history" => handle_history(client, params, TargetKind::Group, style).await,
        "get_friend_msg_history" => {
            handle_history(client, params, TargetKind::Private, style).await
        }
        "mark_msg_as_read" => handle_mark_read(client, params, None).await,
        "mark_private_msg_as_read" => {
            handle_mark_read(client, params, Some(TargetKind::Private)).await
        }
        "mark_group_msg_as_read" => handle_mark_read(client, params, Some(TargetKind::Group)).await,
        "set_msg_emoji_like" => {
            run_message_ext(client, parse_emoji_like(params, EmojiLikeOp::Set)).await
        }
        "fetch_emoji_like" => {
            run_message_ext(client, parse_emoji_like(params, EmojiLikeOp::Fetch)).await
        }
        "forward_friend_single_msg" => {
            run_message_ext(client, parse_forward_single(params, TargetKind::Private)).await
        }
        "forward_group_single_msg" => {
            run_message_ext(client, parse_forward_single(params, TargetKind::Group)).await
        }
        "friend_poke" | "group_poke" | "send_poke" => {
            run_message_ext(client, parse_poke(params)).await
        }
        "set_input_status" => handle_input_status(client, params).await,
        "ocr_image" | ".ocr_image" => handle_ocr(client, params).await,
        _ => return None,
    };
    Some(resp)
}

async fn run_message_ext(client: &ControlClient, act: Parsed<MessageAction>) -> OneBotResponse {
    match act {
        Ok(act) => unwrap_json_reply(client.request(ControlCommand::MessageExt(act)).await),
        Err(resp) => resp,
    }
}

/// Stored message ids start at 1, so 0 means "not given".
pub(super) fn optional_message_id(params: &Value) -> Parsed<Option<i32>> {
    let read = |params: &Value, key: &str| i32::try_from(param_i64(params, key)?).ok();
    Ok(optional_param(params, "message_id", read)?.filter(|id| *id != 0))
}

pub(super) fn required_message_id(params: &Value) -> Parsed<i32> {
    optional_message_id(params)?.ok_or_else(|| missing("message_id"))
}

async fn handle_get_msg(
    client: &ControlClient,
    params: &Value,
    style: &ReplyStyle,
) -> OneBotResponse {
    let onebot_id = match required_message_id(params) {
        Ok(onebot_id) => onebot_id,
        Err(resp) => return resp,
    };
    let msg = match client
        .request(ControlCommand::GetMessage { onebot_id })
        .await
    {
        Ok(ControlData::Message(msg)) => msg,
        Ok(_) => return OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => return map_ctrl_err(e),
    };
    let mut data = encode_history_message(&msg, style);
    if let Some(likes) = emoji_likes(client, onebot_id).await {
        data["emoji_likes_list"] = likes;
    }
    OneBotResponse::ok(data)
}

/// Only the host counts reactions, so the stored message is served without them when it is silent.
async fn emoji_likes(client: &ControlClient, onebot_id: i32) -> Option<Value> {
    let cmd = ControlCommand::MessageExt(MessageAction::ListEmojiLikes { onebot_id });
    match timeout(REACTIONS_WAIT, client.request(cmd)).await {
        Ok(Ok(ControlData::Json { value })) => Some(value),
        _ => None,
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
    if is_node_message(msg_val) {
        return submit_forward(client, params, conv, msg_val).await;
    }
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
    let cmd = ControlCommand::SendMessage {
        conversation: conv,
        segments,
        temp_group_id: temp_group_id(params, conv),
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

fn temp_group_id(params: &Value, conversation: ConversationId) -> Option<u64> {
    match conversation {
        ConversationId::Private { .. } => param_id(params, "group_id"),
        ConversationId::Group { .. } => None,
    }
}

async fn handle_delete_msg(client: &ControlClient, params: &Value) -> OneBotResponse {
    let onebot_id = match required_message_id(params) {
        Ok(onebot_id) => onebot_id,
        Err(resp) => return resp,
    };
    match client
        .request(ControlCommand::RecallMessage { onebot_id })
        .await
    {
        Ok(_) => OneBotResponse::ok(Value::Null),
        Err(e) => map_ctrl_err(e),
    }
}

async fn handle_get_forward(
    client: &ControlClient,
    params: &Value,
    media_links: Option<&MediaLinks>,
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
            json!({ "messages": encode_forward_nodes(&nodes, onebot_id, media_links) }),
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
    let Some(raw_nodes) = params.get("messages").or_else(|| params.get("message")) else {
        return OneBotResponse::err(1400, "missing messages");
    };
    submit_forward(client, params, conversation, raw_nodes).await
}

async fn submit_forward(
    client: &ControlClient,
    params: &Value,
    conversation: ConversationId,
    raw_nodes: &Value,
) -> OneBotResponse {
    let nodes = match parse_forward_nodes(raw_nodes) {
        Ok(nodes) => nodes,
        Err(e) => return OneBotResponse::err(1400, e.to_string()),
    };
    let cmd = ControlCommand::SendForwardMessage {
        conversation,
        nodes,
        temp_group_id: temp_group_id(params, conversation),
    };
    match client.request(cmd).await {
        Ok(ControlData::Sent {
            onebot_id: Some(id),
            ..
        }) => OneBotResponse::ok(json!({ "message_id": id })),
        Ok(ControlData::Sent {
            onebot_id: None, ..
        }) => OneBotResponse::ok(Value::Null),
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

async fn handle_history(
    client: &ControlClient,
    params: &Value,
    target: TargetKind,
    style: &ReplyStyle,
) -> OneBotResponse {
    let act = match parse_history(params, target) {
        Ok(act) => act,
        Err(resp) => return resp,
    };
    match client.request(ControlCommand::MessageExt(act)).await {
        Ok(ControlData::Messages { messages }) => {
            let encoded: Vec<Value> = messages
                .iter()
                .map(|m| encode_history_message(m, style))
                .collect();
            OneBotResponse::ok(json!({ "messages": encoded }))
        }
        Ok(ControlData::Json { value }) => OneBotResponse::ok(value),
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

fn parse_history(params: &Value, target: TargetKind) -> Parsed<MessageAction> {
    let conversation =
        parse_conversation(params, Some(target)).ok_or_else(|| missing("target id"))?;
    let reverse_order = optional_param(params, "reverse_order", param_flag)?.unwrap_or(false)
        || optional_param(params, "reverseOrder", param_flag)?.unwrap_or(false);
    Ok(MessageAction::GetHistory {
        conversation,
        message_seq: optional_param(params, "message_seq", param_u64)?,
        count: param_u64(params, "count").unwrap_or(20).min(100) as u32,
        reverse_order,
    })
}

pub(super) fn encode_history_message(m: &MessageView, style: &ReplyStyle) -> Value {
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
    let ctx = SegmentCtx::of(m, style.media_links.as_ref());
    let raw_message = render_raw_message(&m.segments, ctx);
    let message = match style.format {
        MessageFormat::Array => json!(to_onebot_segments(&m.segments, ctx)),
        MessageFormat::String => json!(raw_message),
    };
    let mut out = json!({
        "message_id": m.onebot_id,
        "real_id": m.onebot_id,
        "message_seq": m.msg_seq.unwrap_or(0),
        "message_type": message_type,
        "time": m.msg_time_ms / 1000,
        "sender": sender,
        "message": message,
        "raw_message": raw_message,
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
    let conversation = match conversation_to_mark(client, params, forced).await {
        Ok(conversation) => conversation,
        Err(resp) => return resp,
    };
    unwrap_json_reply(
        client
            .request(ControlCommand::MessageExt(MessageAction::MarkRead {
                conversation,
            }))
            .await,
    )
}

async fn conversation_to_mark(
    client: &ControlClient,
    params: &Value,
    forced: Option<TargetKind>,
) -> Parsed<ConversationId> {
    let named = parse_conversation(params, forced);
    let Some(onebot_id) = optional_message_id(params)? else {
        return named.ok_or_else(|| missing("message_id, user_id or group_id"));
    };
    let found = client
        .request(ControlCommand::GetMessage { onebot_id })
        .await;
    match (found, named) {
        (Ok(ControlData::Message(m)), _) => Ok(m.conversation),
        (Ok(_), _) => Err(OneBotResponse::err(1500, "unexpected reply")),
        (
            Err(ControlError::Remote {
                code: ErrorCode::NotFound,
                ..
            }),
            Some(conversation),
        ) => Ok(conversation),
        (Err(e), _) => Err(map_ctrl_err(e)),
    }
}

#[derive(Clone, Copy)]
enum EmojiLikeOp {
    Set,
    Fetch,
}

fn parse_emoji_like(params: &Value, op: EmojiLikeOp) -> Parsed<MessageAction> {
    let onebot_id = required_message_id(params)?;
    let text = |key: &str| optional_param(params, key, param_str);
    let emoji_id = text("emoji_id")?.or(text("emojiId")?);
    let emoji_id = emoji_id.ok_or_else(|| missing("emoji_id"))?;
    Ok(match op {
        EmojiLikeOp::Set => MessageAction::SetEmojiLike {
            onebot_id,
            emoji_id,
            set: optional_param(params, "set", param_flag)?.unwrap_or(true),
        },
        EmojiLikeOp::Fetch => MessageAction::FetchEmojiLike {
            onebot_id,
            emoji_id,
            emoji_type: text("emojiType")?.or(text("emoji_type")?),
            count: optional_param(params, "count", param_u32)?.unwrap_or(20),
            cookie: text("cookie")?.unwrap_or_default(),
        },
    })
}

fn parse_forward_single(params: &Value, target: TargetKind) -> Parsed<MessageAction> {
    let dst = parse_conversation(params, Some(target)).ok_or_else(|| missing("target id"))?;
    Ok(MessageAction::ForwardSingle {
        onebot_id: required_message_id(params)?,
        dst,
    })
}

// In a private chat user_id names the chat, while target_id may name the bot itself.
fn parse_poke(params: &Value) -> Parsed<MessageAction> {
    let group_id = optional_id(params, "group_id")?;
    let user_id = optional_id(params, "user_id")?;
    let target_id = optional_id(params, "target_id")?.or(user_id);
    let target_id = target_id.ok_or_else(|| missing("user_id"))?;
    let conversation = match group_id {
        Some(group_id) => ConversationId::Group { group_id },
        None => ConversationId::Private {
            uin: user_id.unwrap_or(target_id),
        },
    };
    Ok(MessageAction::SendPoke {
        conversation,
        target_id,
    })
}

async fn handle_input_status(client: &ControlClient, params: &Value) -> OneBotResponse {
    let Some(user_id) = param_id(params, "user_id") else {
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
    use control::{ControlReply, ForwardNode, MessageSegment};

    use super::super::group::tests::spawn_control;
    use super::*;

    const GROUP: ConversationId = ConversationId::Group { group_id: 9 };
    const FRIEND: ConversationId = ConversationId::Private { uin: 3 };

    fn stored_message() -> MessageView {
        MessageView {
            onebot_id: 5,
            native_msg_id: 1,
            conversation: GROUP,
            peer_name: String::new(),
            sender_uin: None,
            sender_uid: String::new(),
            sender_name: String::new(),
            sender_card: None,
            sender_role: None,
            msg_seq: None,
            temp_group_id: None,
            msg_time_ms: 0,
            segments: vec![],
            recalled: false,
        }
    }

    fn answer(cmd: &ControlCommand) -> ControlReply {
        match cmd {
            ControlCommand::GetMessage { onebot_id: 5 } => {
                ControlReply::Ok(ControlData::Message(Box::new(stored_message())))
            }
            ControlCommand::GetMessage { .. } => ControlReply::Err {
                code: ErrorCode::NotFound,
                message: "no such message".into(),
            },
            ControlCommand::SendForwardMessage { .. } => ControlReply::Ok(ControlData::Sent {
                job_id: 0,
                onebot_id: Some(77),
            }),
            _ => ControlReply::Ok(ControlData::Ack),
        }
    }

    async fn call(client: &ControlClient, action: &str, params: Value) -> OneBotResponse {
        dispatch(client, action, &params, &ReplyStyle::default())
            .await
            .expect("routed")
    }

    #[tokio::test]
    async fn unknown_cq_codes_are_rejected_before_the_engine() {
        let client = ControlClient::new("/tmp/nonexistent_cym_cq.sock");
        let params = json!({ "group_id": 1, "message": "hey [CQ:shake]" });
        let resp = call(&client, "send_msg", params).await;
        assert_eq!(resp.retcode, 1400);
        assert_eq!(resp.message, "unsupported segment type: shake");
    }

    #[tokio::test]
    async fn mark_read_follows_the_message_and_falls_back_to_the_named_chat() {
        let (client, recorded) = spawn_control("mark_read", answer);
        for (message_id, conversation) in [(5, GROUP), (6, FRIEND)] {
            let params = json!({ "message_id": message_id, "user_id": 3 });
            let resp = call(&client, "mark_msg_as_read", params).await;
            assert_eq!(resp.retcode, 0);
            let mark = ControlCommand::MessageExt(MessageAction::MarkRead { conversation });
            assert_eq!(recorded.lock().expect("lock").last(), Some(&mark));
        }
        let unknown = call(&client, "mark_msg_as_read", json!({ "message_id": 6 })).await;
        assert_eq!(unknown.retcode, 1404);
        let _ = std::fs::remove_file(client.sock_path());
    }

    #[tokio::test]
    async fn node_only_messages_go_out_as_a_forward_card() {
        let (client, recorded) = spawn_control("node_msg", answer);
        let params = json!({
            "user_id": 3, "group_id": 9, "message": [{ "type": "node", "data": { "id": 5 } }]
        });
        let resp = call(&client, "send_private_msg", params).await;
        assert_eq!(resp.data, json!({ "message_id": 77 }));
        let forward = ControlCommand::SendForwardMessage {
            conversation: FRIEND,
            nodes: vec![ForwardNode::Existing { message_id: 5 }],
            temp_group_id: Some(9),
        };
        assert_eq!(*recorded.lock().expect("lock"), vec![forward]);
        let _ = std::fs::remove_file(client.sock_path());
    }

    #[test]
    fn poke_target_may_differ_from_the_chat_it_is_sent_in() {
        for (params, conversation, target_id) in [
            (
                json!({ "group_id": 9, "user_id": 1, "target_id": 2 }),
                GROUP,
                2,
            ),
            (json!({ "group_id": 9, "user_id": 1 }), GROUP, 1),
            (
                json!({ "group_id": 0, "user_id": 3, "target_id": 2 }),
                FRIEND,
                2,
            ),
            (json!({ "target_id": 3 }), FRIEND, 3),
        ] {
            let expected = MessageAction::SendPoke {
                conversation,
                target_id,
            };
            assert_eq!(parse_poke(&params).ok(), Some(expected), "{params}");
        }
    }

    #[test]
    fn message_replies_follow_the_adapter_format() {
        let mut msg = stored_message();
        msg.segments = vec![MessageSegment::Text { text: "a&b".into() }];
        let encode = |format| {
            let style = ReplyStyle {
                media_links: None,
                format,
            };
            encode_history_message(&msg, &style)["message"].take()
        };
        assert_eq!(encode(MessageFormat::String), json!("a&amp;b"));
        let array = json!([{ "type": "text", "data": { "text": "a&b" } }]);
        assert_eq!(encode(MessageFormat::Array), array);
    }

    #[tokio::test]
    async fn get_msg_carries_reactions_only_when_the_host_lists_them() {
        let (client, _) = spawn_control("get_msg_likes", |cmd| match cmd {
            ControlCommand::MessageExt(MessageAction::ListEmojiLikes { .. }) => {
                ControlReply::Ok(ControlData::Json {
                    value: json!([{ "emoji_id": "76" }]),
                })
            }
            other => answer(other),
        });
        let listed = call(&client, "get_msg", json!({ "message_id": 5 })).await;
        assert_eq!(listed.data["emoji_likes_list"][0]["emoji_id"], "76");
        let _ = std::fs::remove_file(client.sock_path());

        let (client, _) = spawn_control("get_msg_plain", answer);
        let silent = call(&client, "get_msg", json!({ "message_id": 5 })).await;
        assert_eq!(silent.data["message_id"], 5);
        assert!(silent.data.get("emoji_likes_list").is_none());
        let _ = std::fs::remove_file(client.sock_path());
    }

    #[test]
    fn history_order_is_read_from_both_spellings() {
        for key in ["reverse_order", "reverseOrder"] {
            let params = json!({ "group_id": 9, "message_seq": "12", key: "true" });
            let expected = MessageAction::GetHistory {
                conversation: GROUP,
                message_seq: Some(12),
                count: 20,
                reverse_order: true,
            };
            assert_eq!(
                parse_history(&params, TargetKind::Group).ok(),
                Some(expected)
            );
        }
    }

    #[test]
    fn emoji_like_accepts_napcat_names_and_an_explicit_type() {
        let params = json!({ "message_id": 3, "emojiId": 128_512, "emojiType": "1" });
        assert_eq!(
            parse_emoji_like(&params, EmojiLikeOp::Fetch).ok(),
            Some(MessageAction::FetchEmojiLike {
                onebot_id: 3,
                emoji_id: "128512".into(),
                emoji_type: Some("1".into()),
                count: 20,
                cookie: String::new(),
            })
        );
        let set = json!({ "message_id": 3, "emoji_id": "76", "set": 0 });
        assert_eq!(
            parse_emoji_like(&set, EmojiLikeOp::Set).ok(),
            Some(MessageAction::SetEmojiLike {
                onebot_id: 3,
                emoji_id: "76".into(),
                set: false,
            })
        );
        for rejected in [
            json!({ "message_id": 3 }),
            json!({ "message_id": 3, "emoji_id": "76", "set": "maybe" }),
            json!({ "message_id": 4_294_967_299_u64, "emoji_id": "76" }),
        ] {
            let refused = parse_emoji_like(&rejected, EmojiLikeOp::Set).err();
            assert_eq!(refused.map(|resp| resp.retcode), Some(1400), "{rejected}");
        }
    }
}
