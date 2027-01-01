use control::{ConversationId, MessageFormat, MessageView, NoticeEvent, RequestEvent};
use serde_json::{Value, json};

use crate::media_link::MediaLinks;
use crate::segment::{SegmentCtx, render_raw_message, to_onebot_segments};

/// Encodes a persisted message into a OneBot v11 event, omitting events with unresolved sender UIN.
pub fn encode_message_event(
    msg: &MessageView,
    self_id: u64,
    media_links: Option<&MediaLinks>,
    format: MessageFormat,
) -> Option<Value> {
    let user_id = msg.sender_uin?;
    let post_type = if self_id > 0 && user_id == self_id {
        "message_sent"
    } else {
        "message"
    };
    let ctx = SegmentCtx::of(msg, media_links);
    let raw_message = render_raw_message(&msg.segments, ctx);
    let message_field = match format {
        MessageFormat::Array => json!(to_onebot_segments(&msg.segments, ctx)),
        MessageFormat::String => json!(raw_message),
    };
    let sender = encode_sender(msg, user_id);
    let mut payload = json!({
        "time": msg.msg_time_ms / 1000,
        "self_id": self_id,
        "post_type": post_type,
        "message_id": msg.onebot_id,
        "user_id": user_id,
        "message": message_field,
        "raw_message": raw_message,
        "font": 0,
        "sender": sender,
    });
    attach_conversation_fields(&mut payload, msg, post_type);
    Some(payload)
}

fn encode_sender(msg: &MessageView, user_id: u64) -> Value {
    let mut sender = json!({ "user_id": user_id, "nickname": msg.sender_name });
    if let Some(obj) = sender.as_object_mut() {
        if let Some(card) = &msg.sender_card {
            obj.insert("card".into(), json!(card));
        }
        if let Some(role) = &msg.sender_role {
            obj.insert("role".into(), json!(role));
        }
    }
    sender
}

fn attach_conversation_fields(payload: &mut Value, msg: &MessageView, post_type: &str) {
    let Some(map) = payload.as_object_mut() else {
        return;
    };
    if let Some(seq) = msg.msg_seq {
        map.insert("message_seq".into(), json!(seq));
    }
    match msg.conversation {
        ConversationId::Group { group_id } => {
            map.insert("message_type".into(), json!("group"));
            map.insert("sub_type".into(), json!("normal"));
            map.insert("group_id".into(), json!(group_id));
            if !msg.peer_name.is_empty() {
                map.insert("group_name".into(), json!(msg.peer_name));
            }
        }
        ConversationId::Private { uin } => {
            map.insert("message_type".into(), json!("private"));
            if let Some(gid) = msg.temp_group_id {
                map.insert("sub_type".into(), json!("group"));
                map.insert("temp_source".into(), json!(0));
                map.insert("group_id".into(), json!(gid));
            } else {
                map.insert("sub_type".into(), json!("friend"));
            }
            if post_type == "message_sent" {
                map.insert("target_id".into(), json!(uin));
            }
        }
    }
}

pub fn encode_notice_event(notice: &NoticeEvent, self_id: u64, now_sec: i64) -> Value {
    let mut base = json!({
        "time": now_sec,
        "self_id": self_id,
        "post_type": "notice",
    });
    let extra = encode_notice_body(notice);
    if let (Some(dst), Some(src)) = (base.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    base
}

fn encode_notice_body(notice: &NoticeEvent) -> Value {
    match notice {
        NoticeEvent::GroupRecall {
            group_id,
            user_id,
            operator_id,
            message_id,
        } => json!({
            "notice_type": "group_recall", "group_id": group_id, "user_id": user_id,
            "operator_id": operator_id, "message_id": message_id,
        }),
        NoticeEvent::FriendRecall {
            user_id,
            message_id,
        } => json!({
            "notice_type": "friend_recall", "user_id": user_id, "message_id": message_id,
        }),
        NoticeEvent::GroupIncrease {
            group_id,
            user_id,
            operator_id,
            sub_type,
        } => json!({
            "notice_type": "group_increase", "sub_type": sub_type, "group_id": group_id,
            "user_id": user_id, "operator_id": operator_id,
        }),
        NoticeEvent::GroupDecrease {
            group_id,
            user_id,
            operator_id,
            sub_type,
        } => json!({
            "notice_type": "group_decrease", "sub_type": sub_type, "group_id": group_id,
            "user_id": user_id, "operator_id": operator_id,
        }),
        other => encode_notice_body_extended(other),
    }
}

fn encode_notice_body_extended(notice: &NoticeEvent) -> Value {
    match notice {
        NoticeEvent::GroupBan {
            group_id,
            user_id,
            operator_id,
            duration,
            sub_type,
        } => json!({
            "notice_type": "group_ban", "sub_type": sub_type, "group_id": group_id,
            "user_id": user_id, "operator_id": operator_id, "duration": duration,
        }),
        NoticeEvent::GroupAdmin {
            group_id,
            user_id,
            set,
        } => json!({
            "notice_type": "group_admin", "sub_type": if *set { "set" } else { "unset" },
            "group_id": group_id, "user_id": user_id,
        }),
        NoticeEvent::GroupUpload {
            group_id,
            user_id,
            file_id,
            file_name,
            file_size,
            busid,
        } => json!({
            "notice_type": "group_upload", "group_id": group_id, "user_id": user_id,
            "file": { "id": file_id, "name": file_name, "size": file_size, "busid": busid },
        }),
        NoticeEvent::GroupCard {
            group_id,
            user_id,
            card_new,
            card_old,
        } => json!({
            "notice_type": "group_card", "group_id": group_id, "user_id": user_id,
            "card_new": card_new, "card_old": card_old,
        }),
        other => encode_notice_body_notify(other),
    }
}

fn encode_notice_body_notify(notice: &NoticeEvent) -> Value {
    match notice {
        NoticeEvent::Essence {
            group_id,
            sender_id,
            operator_id,
            message_id,
            sub_type,
        } => json!({
            "notice_type": "essence", "sub_type": sub_type, "group_id": group_id,
            "sender_id": sender_id, "operator_id": operator_id, "message_id": message_id,
        }),
        NoticeEvent::Poke {
            group_id,
            user_id,
            target_id,
        } => {
            let mut v = json!({ "notice_type": "notify", "sub_type": "poke", "user_id": user_id, "target_id": target_id });
            if let (Some(gid), Some(obj)) = (group_id, v.as_object_mut()) {
                obj.insert("group_id".into(), json!(gid));
            }
            v
        }
        NoticeEvent::GroupEmojiLike {
            group_id,
            user_id,
            message_id,
            likes,
        } => json!({
            "notice_type": "group_msg_emoji_like", "group_id": group_id, "user_id": user_id,
            "message_id": message_id, "likes": likes,
        }),
        NoticeEvent::FriendAdd { user_id } => {
            json!({ "notice_type": "friend_add", "user_id": user_id })
        }
        other => encode_notice_body_misc(other),
    }
}

fn encode_notice_body_misc(notice: &NoticeEvent) -> Value {
    match notice {
        NoticeEvent::InputStatus {
            user_id,
            group_id,
            status_text,
            event_type,
        } => json!({
            "notice_type": "notify", "sub_type": "input_status", "user_id": user_id,
            "group_id": group_id.unwrap_or(0), "status_text": status_text, "event_type": event_type,
        }),
        NoticeEvent::BotOffline {
            user_id,
            tag,
            message,
        } => json!({
            "notice_type": "bot_offline", "user_id": user_id, "tag": tag, "message": message,
        }),
        _ => json!({}),
    }
}

pub fn encode_request_event(req: &RequestEvent, self_id: u64, now_sec: i64) -> Value {
    match req {
        RequestEvent::Friend {
            user_id,
            comment,
            flag,
        } => json!({
            "time": now_sec,
            "self_id": self_id,
            "post_type": "request",
            "request_type": "friend",
            "user_id": user_id,
            "comment": comment,
            "flag": flag,
        }),
        RequestEvent::Group {
            group_id,
            user_id,
            comment,
            flag,
            sub_type,
        } => json!({
            "time": now_sec,
            "self_id": self_id,
            "post_type": "request",
            "request_type": "group",
            "sub_type": sub_type,
            "group_id": group_id,
            "user_id": user_id,
            "comment": comment,
            "flag": flag,
        }),
    }
}

pub fn encode_recall_event(
    onebot_id: i32,
    conversation: ConversationId,
    self_id: u64,
    now_sec: i64,
) -> Value {
    match conversation {
        ConversationId::Group { group_id } => json!({
            "time": now_sec,
            "self_id": self_id,
            "post_type": "notice",
            "notice_type": "group_recall",
            "group_id": group_id,
            "message_id": onebot_id,
        }),
        ConversationId::Private { uin } => json!({
            "time": now_sec,
            "self_id": self_id,
            "post_type": "notice",
            "notice_type": "friend_recall",
            "user_id": uin,
            "message_id": onebot_id,
        }),
    }
}

pub fn encode_lifecycle_connect(self_id: u64, now_sec: i64) -> Value {
    json!({
        "time": now_sec,
        "self_id": self_id,
        "post_type": "meta_event",
        "meta_event_type": "lifecycle",
        "sub_type": "connect",
    })
}

pub fn encode_heartbeat_event(self_id: u64, interval_ms: u64, online: bool, now_sec: i64) -> Value {
    json!({
        "time": now_sec,
        "self_id": self_id,
        "post_type": "meta_event",
        "meta_event_type": "heartbeat",
        "status": { "online": online, "good": online },
        "interval": interval_ms,
    })
}

#[cfg(test)]
mod tests {
    use control::{EmojiLikeItem, MessageSegment};

    use super::*;

    #[test]
    fn omits_event_when_sender_uin_is_unresolved() {
        let msg = MessageView {
            onebot_id: 1,
            native_msg_id: 10,
            conversation: ConversationId::Group { group_id: 99 },
            peer_name: String::new(),
            sender_uin: None,
            sender_uid: "u_pending".into(),
            sender_name: "Unknown".into(),
            sender_card: None,
            sender_role: None,
            msg_seq: None,
            temp_group_id: None,
            msg_time_ms: 1_700_000_000_000,
            segments: vec![MessageSegment::Text { text: "hi".into() }],
            recalled: false,
        };
        assert!(encode_message_event(&msg, 10000, None, MessageFormat::Array).is_none());
    }

    #[test]
    fn encodes_string_format_and_temp_group_metadata() {
        let msg = MessageView {
            onebot_id: 7,
            native_msg_id: 700,
            conversation: ConversationId::Private { uin: 20002 },
            peer_name: String::new(),
            sender_uin: Some(10001),
            sender_uid: "u_self".into(),
            sender_name: "Bot".into(),
            sender_card: Some("Card".into()),
            sender_role: Some("admin".into()),
            msg_seq: Some(55),
            temp_group_id: Some(888),
            msg_time_ms: 1_700_000_000_000,
            segments: vec![MessageSegment::Text {
                text: "pong".into(),
            }],
            recalled: false,
        };
        let ev = encode_message_event(&msg, 10001, None, MessageFormat::String).expect("encoded");
        assert_eq!(ev["message"], "pong");
        assert_eq!(ev["sub_type"], "group");
        assert_eq!(ev["message_seq"], 55);
    }

    #[test]
    fn group_events_carry_group_name_nickname_and_card() {
        let mut msg = MessageView {
            onebot_id: 8,
            native_msg_id: 800,
            conversation: ConversationId::Group { group_id: 555 },
            peer_name: "测试群".into(),
            sender_uin: Some(10002),
            sender_uid: "u_a".into(),
            sender_name: "Alice".into(),
            sender_card: Some("群名片".into()),
            sender_role: Some("member".into()),
            msg_seq: None,
            temp_group_id: None,
            msg_time_ms: 1_700_000_000_000,
            segments: vec![MessageSegment::Text { text: "hi".into() }],
            recalled: false,
        };
        let ev = encode_message_event(&msg, 10001, None, MessageFormat::Array).expect("encoded");
        assert_eq!(ev["group_name"], "测试群");
        assert_eq!(ev["sender"]["nickname"], "Alice");
        assert_eq!(ev["sender"]["card"], "群名片");
        msg.peer_name.clear();
        let ev = encode_message_event(&msg, 10001, None, MessageFormat::Array).expect("encoded");
        assert!(ev.get("group_name").is_none());
    }

    #[test]
    fn encodes_notice_and_request_events() {
        let poke = encode_notice_event(
            &NoticeEvent::Poke {
                group_id: Some(1),
                user_id: 2,
                target_id: 3,
            },
            100,
            10,
        );
        assert_eq!(poke["sub_type"], "poke");
        let like = encode_notice_event(
            &NoticeEvent::GroupEmojiLike {
                group_id: 1,
                user_id: 2,
                message_id: 3,
                likes: vec![EmojiLikeItem {
                    emoji_id: "66".into(),
                    count: 1,
                }],
            },
            100,
            10,
        );
        assert_eq!(like["notice_type"], "group_msg_emoji_like");
        let req = encode_request_event(
            &RequestEvent::Group {
                group_id: 1,
                user_id: 2,
                comment: "hi".into(),
                flag: "seq1".into(),
                sub_type: "add".into(),
            },
            100,
            10,
        );
        assert_eq!(req["request_type"], "group");
    }

    #[test]
    fn encodes_input_status_with_zero_group_and_whole_group_ban_duration() {
        let typing = encode_notice_event(
            &NoticeEvent::InputStatus {
                user_id: 1001,
                group_id: None,
                status_text: "对方正在输入...".into(),
                event_type: 1,
            },
            100,
            10,
        );
        assert_eq!(
            (&typing["notice_type"], &typing["sub_type"]),
            (&json!("notify"), &json!("input_status"))
        );
        assert_eq!(
            (&typing["status_text"], &typing["event_type"]),
            (&json!("对方正在输入..."), &json!(1))
        );
        assert_eq!(typing["group_id"], json!(0));
        let ban = encode_notice_event(
            &NoticeEvent::GroupBan {
                group_id: 1,
                user_id: 0,
                operator_id: 2,
                duration: -1,
                sub_type: "ban".into(),
            },
            100,
            10,
        );
        assert_eq!((&ban["user_id"], &ban["duration"]), (&json!(0), &json!(-1)));
    }

    #[test]
    fn encodes_bot_offline_notice() {
        let notice = NoticeEvent::BotOffline {
            user_id: 100,
            tag: "link_lost".into(),
            message: "断开".into(),
        };
        assert_eq!(
            encode_notice_event(&notice, 100, 10),
            json!({
                "time": 10, "self_id": 100, "post_type": "notice", "notice_type": "bot_offline",
                "user_id": 100, "tag": "link_lost", "message": "断开",
            })
        );
    }
}
