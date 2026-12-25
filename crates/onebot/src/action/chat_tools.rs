use control::{ChatToolAction, ControlClient, ControlCommand, ControlData, RecentContactView};
use serde_json::{Value, json};

use super::messaging::{encode_history_message, required_message_id};
use super::{
    OneBotResponse, Parsed, ReplyStyle, map_ctrl_err, missing, optional_param, param_flag,
    param_i64, param_str, param_u32, required_id, required_param, text_of, unwrap_json_reply,
};

pub async fn dispatch(
    client: &ControlClient,
    action: &str,
    params: &Value,
    style: &ReplyStyle,
) -> Option<OneBotResponse> {
    let act = match parse_chat_tool(action, params)? {
        Ok(act) => act,
        Err(resp) => return Some(resp),
    };
    let reply = client.request(ControlCommand::ChatTool(act)).await;
    Some(match (action, reply) {
        (_, Ok(ControlData::RecentContacts { contacts })) => {
            let list = contacts.iter().map(|c| encode_contact(c, style)).collect();
            OneBotResponse::ok(Value::Array(list))
        }
        ("fetch_custom_face", Ok(ControlData::Json { value })) => match face_urls(&value) {
            Some(urls) => OneBotResponse::ok(json!(urls)),
            None => OneBotResponse::err(1500, "unexpected reply"),
        },
        (_, Err(e)) => map_ctrl_err(e),
        (_, reply) => unwrap_json_reply(reply),
    })
}

fn parse_chat_tool(action: &str, params: &Value) -> Option<Parsed<ChatToolAction>> {
    let parsed = match action {
        "_mark_all_as_read" => Ok(ChatToolAction::MarkAllRead),
        "click_inline_keyboard_button" => parse_inline_button(params),
        "get_emoji_likes" => parse_emoji_likes(params),
        "fetch_ptt_text" => {
            required_message_id(params).map(|onebot_id| ChatToolAction::FetchPttText { onebot_id })
        }
        "get_recent_contact" => {
            count(params, 10).map(|count| ChatToolAction::GetRecentContacts { count })
        }
        "fetch_custom_face" | "fetch_custom_face_detail" => {
            count(params, 48).map(|count| ChatToolAction::FetchCustomFaces { count })
        }
        "add_custom_face" => parse_add_face(params),
        "delete_custom_face" => parse_delete_faces(params),
        "set_custom_face_desc" => parse_face_desc(params),
        _ => return None,
    };
    Some(parsed)
}

fn parse_inline_button(params: &Value) -> Parsed<ChatToolAction> {
    let field = |key, default: &str| param_str(params, key).unwrap_or_else(|| default.to_owned());
    Ok(ChatToolAction::ClickInlineButton {
        group_id: required_id(params, "group_id")?,
        bot_appid: required_param(params, "bot_appid", param_str)?,
        button_id: field("button_id", ""),
        callback_data: field("callback_data", ""),
        msg_seq: field("msg_seq", "10086"),
    })
}

fn parse_emoji_likes(params: &Value) -> Parsed<ChatToolAction> {
    Ok(ChatToolAction::GetEmojiLikes {
        onebot_id: required_message_id(params)?,
        emoji_id: required_param(params, "emoji_id", param_str)?,
        emoji_type: optional_param(params, "emoji_type", param_str)?,
        count: count(params, 0)?,
    })
}

fn parse_add_face(params: &Value) -> Parsed<ChatToolAction> {
    Ok(ChatToolAction::AddCustomFace {
        path_or_url: required_param(params, "file", param_str)?,
        emoji_id: optional_param(params, "emoji_id", param_str)?.unwrap_or_default(),
        package_id: optional_param(params, "package_id", param_u32)?.unwrap_or(0),
        file_name: optional_param(params, "file_name", param_str)?,
        is_mark_face: optional_param(params, "is_mark_face", param_flag)?.unwrap_or(false),
        is_origin: optional_param(params, "is_origin", param_flag)?.unwrap_or(true),
    })
}

fn parse_delete_faces(params: &Value) -> Parsed<ChatToolAction> {
    let mut ids = Vec::new();
    for key in ["ids", "res_id", "id"] {
        ids.extend(optional_param(params, key, id_list)?.unwrap_or_default());
    }
    ids.retain(|id| !id.is_empty());
    if ids.is_empty() {
        return Err(missing("res_id or ids"));
    }
    Ok(ChatToolAction::DeleteCustomFaces { ids })
}

fn parse_face_desc(params: &Value) -> Parsed<ChatToolAction> {
    Ok(ChatToolAction::SetCustomFaceDesc {
        emoji_id: required_param(params, "emoji_id", param_i64)?,
        res_id: required_param(params, "res_id", param_str)?,
        md5: required_param(params, "md5", param_str)?,
        desc: param_str(params, "desc").ok_or_else(|| missing("desc"))?,
    })
}

fn id_list(params: &Value, key: &str) -> Option<Vec<String>> {
    match params.get(key)? {
        Value::Array(ids) => ids.iter().map(text_of).collect(),
        id => text_of(id).map(|id| vec![id]),
    }
}

fn encode_contact(c: &RecentContactView, style: &ReplyStyle) -> Value {
    json!({
        "lastestMsg": c.latest.as_ref().map(|m| encode_history_message(m, style)),
        "peerUin": c.peer_uin,
        "remark": c.remark,
        "msgTime": c.msg_time,
        "chatType": c.chat_type,
        "msgId": c.msg_id,
        "sendNickName": c.send_nick_name,
        "sendMemberName": c.send_member_name,
        "peerName": c.peer_name,
    })
}

fn face_urls(faces: &Value) -> Option<Vec<&Value>> {
    let faces = faces.as_array()?.iter();
    Some(faces.filter_map(|f| f.get("url")).collect())
}

fn count(params: &Value, default: u32) -> Parsed<u32> {
    Ok(optional_param(params, "count", param_u32)?.unwrap_or(default))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(action: &str, params: &Value) -> Parsed<ChatToolAction> {
        parse_chat_tool(action, params).expect("routed")
    }

    #[test]
    fn napcat_defaults_fill_omitted_fields() {
        assert_eq!(
            parsed(
                "click_inline_keyboard_button",
                &json!({ "group_id": "5", "bot_appid": 9 })
            )
            .ok(),
            Some(ChatToolAction::ClickInlineButton {
                group_id: 5,
                bot_appid: "9".into(),
                button_id: String::new(),
                callback_data: String::new(),
                msg_seq: "10086".into(),
            })
        );
        assert_eq!(
            parsed("add_custom_face", &json!({ "file": "/a.png" })).ok(),
            Some(ChatToolAction::AddCustomFace {
                path_or_url: "/a.png".into(),
                emoji_id: String::new(),
                package_id: 0,
                file_name: None,
                is_mark_face: false,
                is_origin: true,
            })
        );
        assert_eq!(
            parsed("fetch_custom_face_detail", &json!({ "count": "3" })).ok(),
            Some(ChatToolAction::FetchCustomFaces { count: 3 })
        );
    }

    #[test]
    fn delete_gathers_ids_from_every_accepted_key() {
        let params = json!({ "ids": ["a"], "res_id": "b", "id": ["c", "", 4] });
        assert_eq!(
            parsed("delete_custom_face", &params).ok(),
            Some(ChatToolAction::DeleteCustomFaces {
                ids: vec!["a".into(), "b".into(), "c".into(), "4".into()]
            })
        );
    }

    #[test]
    fn digit_only_descriptions_are_kept_as_text() {
        let params = json!({ "emoji_id": 1, "res_id": "r", "md5": "m", "desc": 666 });
        assert_eq!(
            parsed("set_custom_face_desc", &params).ok(),
            Some(ChatToolAction::SetCustomFaceDesc {
                emoji_id: 1,
                res_id: "r".into(),
                md5: "m".into(),
                desc: "666".into(),
            })
        );
    }

    #[test]
    fn malformed_requests_are_refused_before_the_engine() {
        let code = |action: &str, params: Value| parsed(action, &params).err().map(|r| r.retcode);
        assert_eq!(
            code("delete_custom_face", json!({ "md5": "x" })),
            Some(1400)
        );
        assert_eq!(
            code("fetch_ptt_text", json!({ "message_id": 4_294_967_296_i64 })),
            Some(1400)
        );
        assert_eq!(
            code("get_emoji_likes", json!({ "message_id": 1 })),
            Some(1400)
        );
        assert_eq!(
            code(
                "set_custom_face_desc",
                json!({ "emoji_id": 1, "res_id": "r" })
            ),
            Some(1400)
        );
        assert_eq!(
            code("delete_custom_face", json!({ "ids": ["a", { "b": 1 }] })),
            Some(1400)
        );
        assert_eq!(code("add_custom_face", json!({ "file": "" })), Some(1400));
        assert!(parse_chat_tool("not_a_tool", &json!({})).is_none());
    }

    #[test]
    fn face_list_keeps_only_urls() {
        let faces = json!([{ "url": "http://a" }, { "resId": "r" }, { "url": "http://b" }]);
        let urls = vec![&faces[0]["url"], &faces[2]["url"]];
        assert_eq!(face_urls(&faces), Some(urls));
        assert_eq!(face_urls(&json!({ "emojiInfoList": [] })), None);
    }
}
