use std::collections::HashMap;
use std::path::Path;

use bridge::ChatType;
use control::{ConversationId, ForwardNodeView, MessageSegment, NoticeKind, OutSegment};
use serde_json::{Value, json};

use crate::error::EngineError;
use crate::media::ImageMeta;
use crate::store::NewMessage;
use crate::transcode::VideoMeta;

// Fallback sticker summary when the caller gives none.
const MARKET_FACE_DEFAULT_NAME: &str = "[商城表情]";
const MSG_TYPE_GRAY_TIP: u64 = 5;
const ELEMENT_GRAY_TIP: u64 = 8;
const SEND_STATUS_FAILED: i64 = 0;

/// Reports whether a raw record is a delivered chat message.
pub fn is_chat_record(raw: &Value) -> bool {
    if raw.get("sendStatus").and_then(Value::as_i64) == Some(SEND_STATUS_FAILED) {
        return false;
    }
    if raw.get("msgType").and_then(Value::as_u64) == Some(MSG_TYPE_GRAY_TIP) {
        return false;
    }
    let elements = raw.get("elements").and_then(Value::as_array);
    let only_tips = elements.is_some_and(|els| {
        !els.is_empty()
            && els
                .iter()
                .all(|el| el.get("elementType").and_then(Value::as_u64) == Some(ELEMENT_GRAY_TIP))
    });
    !only_tips
}

/// Decoded host message prior to identity resolution and persistence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedMessage {
    pub native_msg_id: u64,
    pub chat_type: ChatType,
    pub peer_uid: String,
    pub peer_uin: Option<u64>,
    pub peer_name: String,
    pub sender_uid: String,
    pub sender_uin: Option<u64>,
    pub sender_name: String,
    pub sender_card: Option<String>,
    pub sender_role: Option<String>,
    pub msg_seq: Option<u64>,
    pub temp_group_id: Option<u64>,
    pub msg_time_ms: i64,
    pub segments: Vec<MessageSegment>,
}

impl DecodedMessage {
    pub fn into_new_message(self, conversation: ConversationId) -> NewMessage {
        NewMessage {
            native_msg_id: self.native_msg_id,
            conversation,
            peer_uid: self.peer_uid,
            peer_name: self.peer_name,
            sender_uin: self.sender_uin,
            sender_uid: self.sender_uid,
            sender_name: self.sender_name,
            sender_card: self.sender_card,
            sender_role: self.sender_role,
            msg_seq: self.msg_seq,
            temp_group_id: self.temp_group_id,
            msg_time_ms: self.msg_time_ms,
            segments: self.segments,
        }
    }
}

/// Decodes a raw N-API message object without synthesizing uncertain fields.
pub fn decode_raw_message(raw: &Value) -> Result<DecodedMessage, EngineError> {
    let native_msg_id = parse_u64_field(raw, "msgId")
        .ok_or_else(|| EngineError::Decode("missing or invalid msgId".into()))?;
    let raw_chat = raw
        .get("chatType")
        .and_then(Value::as_u64)
        .ok_or_else(|| EngineError::Decode("missing chatType".into()))?;
    let chat_type = decode_chat_type(raw_chat)?;
    let peer_uid = field_str(raw, "peerUid").unwrap_or_default();
    let peer_uin = parse_u64_field(raw, "peerUin").filter(|&u| u > 0);
    let sender_uid = field_str(raw, "senderUid").unwrap_or_default();
    let sender_uin = parse_u64_field(raw, "senderUin").filter(|&u| u > 0);
    let from_peer = sender_uid == peer_uid;
    let (peer_name, sender_name, sender_card) =
        decode_names(raw, chat_type == ChatType::Group, from_peer);
    let sender_role = decode_role(raw.get("roleType").and_then(Value::as_u64));
    let msg_seq = parse_u64_field(raw, "msgSeq").filter(|&s| s > 0);
    let temp_group_id = (chat_type == ChatType::Temp)
        .then(|| parse_u64_field(raw, "guildId").or_else(|| parse_u64_field(raw, "tempGroupCode")))
        .flatten()
        .filter(|&g| g > 0);
    let msg_time_ms = message_time_ms(raw).unwrap_or(0);

    let elements = raw
        .get("elements")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let segments = elements
        .iter()
        .filter_map(|el| decode_element(el, native_msg_id))
        .collect();

    Ok(DecodedMessage {
        native_msg_id,
        chat_type,
        peer_uid,
        peer_uin,
        peer_name,
        sender_uid,
        sender_uin,
        sender_name,
        sender_card,
        sender_role,
        msg_seq,
        temp_group_id,
        msg_time_ms,
        segments,
    })
}

/// Decodes one forward card record into a node plus its sender uid; records may carry any chat type.
pub fn decode_forward_record(raw: &Value) -> Option<(ForwardNodeView, String)> {
    let native_msg_id = parse_u64_field(raw, "msgId")?;
    let elements = raw
        .get("elements")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let node = ForwardNodeView {
        native_msg_id,
        sender_uin: parse_u64_field(raw, "senderUin").filter(|&u| u > 0),
        sender_name: first_non_empty(raw, &["sendMemberName", "sendNickName", "sendRemarkName"]),
        msg_time_ms: message_time_ms(raw).unwrap_or(0),
        segments: elements
            .iter()
            .filter_map(|el| decode_element(el, native_msg_id))
            .collect(),
    };
    Some((node, field_str(raw, "senderUid").unwrap_or_default()))
}

/// Encodes high-level outbound segments into N-API element JSON objects.
pub fn encode_out_elements(
    segments: &[OutSegment],
    reply_native_id: Option<u64>,
    uin_to_uid: &HashMap<u64, String>,
    image_meta: &HashMap<String, ImageMeta>,
    video_meta: &HashMap<String, VideoMeta>,
    record_secs: &HashMap<String, u32>,
) -> Result<Vec<Value>, EngineError> {
    let mut out = Vec::with_capacity(segments.len());
    for seg in segments {
        if let Some(el) = encode_single_segment(
            seg,
            reply_native_id,
            uin_to_uid,
            image_meta,
            video_meta,
            record_secs,
        )? {
            out.push(el);
        }
    }
    Ok(out)
}

fn encode_single_segment(
    seg: &OutSegment,
    reply_native_id: Option<u64>,
    uin_to_uid: &HashMap<u64, String>,
    image_meta: &HashMap<String, ImageMeta>,
    video_meta: &HashMap<String, VideoMeta>,
    record_secs: &HashMap<String, u32>,
) -> Result<Option<Value>, EngineError> {
    let element = match seg {
        OutSegment::At { uin, all } => {
            let target = if *all {
                AtTarget::All
            } else {
                AtTarget::Member(*uin)
            };
            encode_at_segment(target, uin_to_uid)
        }
        OutSegment::Reply { .. } => return Ok(reply_native_id.map(encode_reply_segment)),
        OutSegment::Image {
            path_or_url,
            summary,
            sub_type,
        } => encode_pic_segment(path_or_url, summary.as_deref(), *sub_type, image_meta),
        OutSegment::Video { path_or_url } => encode_video_segment(path_or_url, video_meta),
        OutSegment::Record { path_or_url } => encode_record_segment(path_or_url, record_secs),
        other => encode_plain_segment(other)?,
    };
    Ok(Some(element))
}

fn encode_reply_segment(native_msg_id: u64) -> Value {
    json!({
        "elementType": 7, "elementId": "",
        "replyElement": { "replayMsgId": native_msg_id.to_string(), "replayMsgSeq": "0" }
    })
}

fn encode_plain_segment(seg: &OutSegment) -> Result<Value, EngineError> {
    let element = match seg {
        OutSegment::Text { text } => json!({
            "elementType": 1, "elementId": "",
            "textElement": { "content": text, "atType": 0, "atUid": "", "atNtUid": "" }
        }),
        OutSegment::Face { id } => json!({
            "elementType": 6, "elementId": "",
            "faceElement": { "faceIndex": id, "faceType": 1 }
        }),
        OutSegment::File { path, name } => json!({
            "elementType": 3, "elementId": "",
            "fileElement": { "filePath": path, "fileName": name.clone().unwrap_or_default() }
        }),
        OutSegment::Json { data } => json!({
            "elementType": 10, "elementId": "",
            "arkElement": { "bytesData": data }
        }),
        OutSegment::MarketFace {
            package_id,
            emoji_id,
            key,
            summary,
        } => json!({
            "elementType": 11, "elementId": "",
            "marketFaceElement": {
                "emojiPackageId": package_id, "emojiId": emoji_id, "key": key,
                "faceName": summary.as_deref().unwrap_or(MARKET_FACE_DEFAULT_NAME),
            }
        }),
        OutSegment::Dice => encode_animated_face(358, "[骰子]", "33"),
        OutSegment::Rps => encode_animated_face(359, "[包剪锤]", "34"),
        OutSegment::At { .. }
        | OutSegment::Reply { .. }
        | OutSegment::Image { .. }
        | OutSegment::Video { .. }
        | OutSegment::Record { .. }
        | OutSegment::Contact { .. } => {
            return Err(EngineError::Decode(
                "segment must be resolved before it is encoded".into(),
            ));
        }
    };
    Ok(element)
}

fn encode_animated_face(face_index: u32, text: &str, sticker_id: &str) -> Value {
    json!({
        "elementType": 6, "elementId": "",
        "faceElement": {
            "faceIndex": face_index, "faceType": 3, "faceText": text, "packId": "1",
            "stickerId": sticker_id, "sourceType": 1, "stickerType": 2, "surpriseId": "",
        }
    })
}

fn encode_pic_segment(
    path: &str,
    summary: Option<&str>,
    sub_type: Option<u32>,
    image_meta: &HashMap<String, ImageMeta>,
) -> Value {
    let meta = image_meta.get(path);
    let file_name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("image.{}", meta.map_or("jpg", |m| m.ext)));
    json!({
        "elementType": 2,
        "elementId": "",
        "picElement": {
            "sourcePath": path,
            "fileName": file_name,
            "picWidth": meta.map_or(0, |m| m.width),
            "picHeight": meta.map_or(0, |m| m.height),
            "picType": meta.map_or(1000, |m| m.pic_type),
            "picSubType": sub_type.unwrap_or(0),
            "summary": summary.unwrap_or_default(),
        }
    })
}

fn encode_record_segment(path: &str, record_secs: &HashMap<String, u32>) -> Value {
    let mut ptt = json!({ "filePath": path });
    if let Some(secs) = record_secs.get(path) {
        ptt["duration"] = json!(secs);
    }
    json!({ "elementType": 4, "elementId": "", "pttElement": ptt })
}

fn encode_video_segment(path: &str, video_meta: &HashMap<String, VideoMeta>) -> Value {
    let meta = video_meta.get(path);
    let file_name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("video.mp4");
    let thumb = meta
        .and_then(|m| m.thumb_path.as_ref())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    json!({
        "elementType": 5,
        "elementId": "",
        "videoElement": {
            "filePath": path,
            "fileName": file_name,
            "fileTime": meta.map_or(0, |m| m.duration_sec),
            "thumbPath": thumb,
            "thumbWidth": meta.map_or(0, |m| m.width),
            "thumbHeight": meta.map_or(0, |m| m.height),
        }
    })
}

enum AtTarget {
    All,
    Member(Option<u64>),
}

fn encode_at_segment(target: AtTarget, uin_to_uid: &HashMap<u64, String>) -> Value {
    match target {
        AtTarget::All => json!({
            "elementType": 1,
            "elementId": "",
            "textElement": { "content": "@全体成员 ", "atType": 1, "atUid": "all", "atNtUid": "all" }
        }),
        AtTarget::Member(uin) => {
            let uin_str = uin.map(|u| u.to_string()).unwrap_or_default();
            let uid = uin
                .and_then(|u| uin_to_uid.get(&u))
                .cloned()
                .unwrap_or_default();
            json!({
                "elementType": 1,
                "elementId": "",
                "textElement": { "content": format!("@{uin_str} "), "atType": 2, "atUid": uin_str, "atNtUid": uid }
            })
        }
    }
}

fn decode_role(role_type: Option<u64>) -> Option<String> {
    match role_type {
        Some(4) => Some("owner".into()),
        Some(3) => Some("admin".into()),
        Some(2) => Some("member".into()),
        _ => None,
    }
}

fn decode_chat_type(raw: u64) -> Result<ChatType, EngineError> {
    match raw {
        1 => Ok(ChatType::C2c),
        2 => Ok(ChatType::Group),
        100 => Ok(ChatType::Temp),
        other => Err(EngineError::Decode(format!("unsupported chatType {other}"))),
    }
}

pub(crate) fn decode_element(el: &Value, root_msg_id: u64) -> Option<MessageSegment> {
    let el_type = el.get("elementType").and_then(Value::as_u64)?;
    let el_id = field_str(el, "elementId").unwrap_or_default();
    match el_type {
        1 => decode_text_or_at(el.get("textElement")?),
        2 => decode_pic(el.get("picElement")?, el_id),
        3 => decode_file(el.get("fileElement")?, el_id),
        4 => decode_ptt(el.get("pttElement")?, el_id),
        5 => decode_video(el.get("videoElement")?, el_id),
        6 => decode_face(el.get("faceElement")?),
        7 => decode_reply(el.get("replyElement")?),
        8 => decode_gray_tip(el.get("grayTipElement")?),
        10 => decode_ark_element(el.get("arkElement")?, root_msg_id),
        11 => decode_market_face(el.get("marketFaceElement")?),
        16 => decode_forward(el.get("multiForwardMsgElement")?, root_msg_id),
        _ => None,
    }
}

fn decode_text_or_at(text_el: &Value) -> Option<MessageSegment> {
    let at_type = text_el.get("atType").and_then(Value::as_u64).unwrap_or(0);
    if at_type == 1 {
        return Some(MessageSegment::At {
            uin: None,
            uid: None,
            all: true,
        });
    }
    if at_type == 2 {
        let uin = parse_u64_field(text_el, "atUid").filter(|&u| u > 0);
        let uid = field_str(text_el, "atNtUid").filter(|s| !s.is_empty());
        return Some(MessageSegment::At {
            uin,
            uid,
            all: false,
        });
    }
    let content = field_str(text_el, "content").unwrap_or_default();
    Some(MessageSegment::Text { text: content })
}

fn decode_pic(pic: &Value, element_id: String) -> Option<MessageSegment> {
    let file_name = field_str(pic, "fileName").unwrap_or_default();
    let path = field_str(pic, "sourcePath").filter(|s| !s.is_empty());
    let md5 = field_str(pic, "md5HexStr").filter(|s| !s.is_empty());
    let size = parse_u64_field(pic, "fileSize").unwrap_or(0);
    let pic_type = pic.get("picType").and_then(Value::as_u64).unwrap_or(0);
    let is_gif = pic_type == 2000 || file_name.to_ascii_lowercase().ends_with(".gif");
    let summary = field_str(pic, "summary").filter(|s| !s.is_empty());
    let sub_type = pic
        .get("picSubType")
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    Some(MessageSegment::Image {
        element_id,
        file_name,
        path,
        md5,
        size,
        is_gif,
        summary,
        sub_type,
    })
}

fn decode_file(file: &Value, element_id: String) -> Option<MessageSegment> {
    Some(MessageSegment::File {
        element_id,
        file_name: field_str(file, "fileName").unwrap_or_default(),
        path: field_str(file, "filePath").filter(|s| !s.is_empty()),
        md5: field_str(file, "fileMd5").filter(|s| !s.is_empty()),
        size: parse_u64_field(file, "fileSize").unwrap_or(0),
        file_id: field_str(file, "fileUuid").filter(|s| !s.is_empty()),
    })
}

fn decode_ptt(ptt: &Value, element_id: String) -> Option<MessageSegment> {
    Some(MessageSegment::Record {
        element_id,
        file_name: field_str(ptt, "fileName").unwrap_or_default(),
        path: field_str(ptt, "filePath").filter(|s| !s.is_empty()),
        size: parse_u64_field(ptt, "fileSize").unwrap_or(0),
        duration_sec: parse_u64_field(ptt, "duration").unwrap_or(0) as u32,
    })
}

fn decode_reply(reply: &Value) -> Option<MessageSegment> {
    let nonzero = |key| parse_u64_field(reply, key).filter(|&v| v != 0);
    let native = nonzero("replayMsgId").or_else(|| nonzero("sourceMsgIdInRecords"));
    let seq = nonzero("replayMsgSeq");
    if native.is_none() && seq.is_none() {
        return None;
    }
    Some(MessageSegment::Reply {
        native_msg_id: native.unwrap_or(0),
        onebot_id: None,
        seq,
    })
}

fn decode_gray_tip(gray: &Value) -> Option<MessageSegment> {
    let sub = gray
        .get("subElementType")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let kind = match sub {
        1 => NoticeKind::Recall,
        4 => NoticeKind::GroupIncrease,
        12 => NoticeKind::Poke,
        _ => NoticeKind::Unknown,
    };
    let summary = first_non_empty(gray, &["content", "xmlContent"]);
    Some(MessageSegment::Notice { kind, summary })
}

fn decode_ark_element(ark: &Value, root_msg_id: u64) -> Option<MessageSegment> {
    let raw_bytes = ark.get("bytesData").and_then(Value::as_str)?;
    let parsed: Value = serde_json::from_str(raw_bytes).ok()?;
    if parsed.get("app").and_then(Value::as_str) != Some("com.tencent.multimsg") {
        return Some(MessageSegment::Json {
            data: raw_bytes.to_string(),
        });
    }
    let detail = parsed.get("meta").and_then(|meta| meta.get("detail"));
    let res_id = detail
        .and_then(|d| d.get("resid"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let summary = detail
        .and_then(|d| d.get("news"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Some(MessageSegment::Forward {
        res_id,
        root_msg_id,
        summary,
        nodes: None,
    })
}

fn decode_face(face: &Value) -> Option<MessageSegment> {
    let id = parse_u64_field(face, "faceIndex")? as u32;
    let face_type = parse_u64_field(face, "faceType").unwrap_or(1) as u32;
    let text = field_str(face, "faceText").filter(|s| !s.is_empty());
    Some(MessageSegment::Face {
        id,
        face_type,
        text,
        result_id: field_str(face, "resultId").filter(|s| !s.is_empty()),
    })
}

fn decode_market_face(mf: &Value) -> Option<MessageSegment> {
    Some(MessageSegment::MarketFace {
        package_id: parse_u64_field(mf, "emojiPackageId").unwrap_or(0) as u32,
        emoji_id: field_str(mf, "emojiId").unwrap_or_default(),
        key: field_str(mf, "key").unwrap_or_default(),
        summary: field_str(mf, "faceName").unwrap_or_default(),
    })
}

fn decode_video(vid: &Value, element_id: String) -> Option<MessageSegment> {
    Some(MessageSegment::Video {
        element_id,
        file_name: field_str(vid, "fileName").unwrap_or_default(),
        path: field_str(vid, "filePath").filter(|s| !s.is_empty()),
        size: parse_u64_field(vid, "fileSize").unwrap_or(0),
        duration_sec: parse_u64_field(vid, "fileTime").unwrap_or(0) as u32,
    })
}

fn decode_forward(fwd: &Value, root_msg_id: u64) -> Option<MessageSegment> {
    let res_id = field_str(fwd, "resId")?;
    let summary = fwd
        .get("xmlContent")
        .and_then(Value::as_str)
        .map(|s| vec![s.to_string()])
        .unwrap_or_default();
    Some(MessageSegment::Forward {
        res_id,
        root_msg_id,
        summary,
        nodes: None,
    })
}

/// Hosts stamp seconds or milliseconds, and zero when the time is unknown.
pub(crate) fn message_time_ms(raw: &Value) -> Option<i64> {
    let sec_or_ms = i64::try_from(parse_u64_field(raw, "msgTime")?).ok()?;
    match sec_or_ms {
        0 => None,
        secs @ 1..10_000_000_000 => Some(secs * 1000),
        ms => Some(ms),
    }
}

fn parse_u64_field(obj: &Value, key: &str) -> Option<u64> {
    let val = obj.get(key)?;
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.parse::<u64>().ok()))
}

fn field_str(obj: &Value, key: &str) -> Option<String> {
    obj.get(key).and_then(Value::as_str).map(str::to_string)
}

fn first_non_empty(obj: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(s) = field_str(obj, key)
            && !s.is_empty()
        {
            return s;
        }
    }
    String::new()
}

/// Returns (peer name, QQ nickname, group card); only a private peer's own messages borrow `peerName` as nickname.
fn decode_names(raw: &Value, is_group: bool, from_peer: bool) -> (String, String, Option<String>) {
    let peer_name = first_non_empty(raw, &["peerName"]);
    let mut nickname = first_non_empty(raw, &["sendNickName", "sendMemberName"]);
    if nickname.is_empty() && !is_group && from_peer {
        nickname.clone_from(&peer_name);
    }
    let card = field_str(raw, "sendMemberName").filter(|s| !s.is_empty());
    (peer_name, nickname, card)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_treats_zero_ids_as_missing_and_keeps_the_seq() {
        let reply = |v: Value| decode_reply(&v);
        let seg = |native_msg_id, seq| {
            Some(MessageSegment::Reply {
                native_msg_id,
                onebot_id: None,
                seq,
            })
        };
        assert_eq!(
            reply(json!({ "replayMsgId": "0", "sourceMsgIdInRecords": "77" })),
            seg(77, None)
        );
        assert_eq!(
            reply(json!({ "replayMsgId": "0", "sourceMsgIdInRecords": "0", "replayMsgSeq": "55" })),
            seg(0, Some(55))
        );
        assert_eq!(
            reply(json!({ "replayMsgId": "0", "sourceMsgIdInRecords": "0", "replayMsgSeq": "0" })),
            None
        );
    }

    #[test]
    fn skips_gray_tips_and_failed_sends_as_chat_records() {
        let text = json!({ "elementType": 1, "textElement": { "content": "hi" } });
        let tip = json!({ "elementType": 8, "grayTipElement": { "subElementType": 17 } });
        let chat = json!({ "msgType": 2, "sendStatus": 2, "elements": [text] });
        assert!(is_chat_record(&chat));
        assert!(!is_chat_record(
            &json!({ "msgType": 2, "sendStatus": 0, "elements": [text] })
        ));
        assert!(!is_chat_record(&json!({ "msgType": 5, "elements": [tip] })));
        assert!(!is_chat_record(&json!({ "msgType": 2, "elements": [tip] })));
        assert!(is_chat_record(
            &json!({ "msgType": 2, "elements": [tip, text] })
        ));
    }

    #[test]
    fn decodes_file_uuid_as_file_id() {
        let file = json!({ "fileName": "a.pdf", "fileSize": "12", "fileUuid": "/abc-123" });
        let Some(MessageSegment::File { file_id, size, .. }) = decode_file(&file, "e1".into())
        else {
            panic!("file element must decode");
        };
        assert_eq!(file_id.as_deref(), Some("/abc-123"));
        assert_eq!(size, 12);
    }

    #[test]
    fn decodes_text_at_reply_pic_and_forward_without_fabricating_uin() {
        let raw = json!({
            "msgId": "7412345678901234567",
            "chatType": 2,
            "peerUid": "123456789",
            "senderUid": "u_abc123",
            "senderUin": "",
            "sendNickName": "Alice",
            "msgTime": "1760000000",
            "elements": [
                { "elementType": 7, "elementId": "e1", "replyElement": { "replayMsgId": "99999" } },
                { "elementType": 1, "elementId": "e2", "textElement": { "content": "@Bob ", "atType": 2, "atUid": "223344", "atNtUid": "u_bob" } },
                { "elementType": 1, "elementId": "e3", "textElement": { "content": "hi", "atType": 0 } },
                { "elementType": 2, "elementId": "e4", "picElement": { "fileName": "cat.gif", "picType": 2000, "fileSize": "4096" } },
                { "elementType": 16, "elementId": "e5", "multiForwardMsgElement": { "resId": "res_xyz" } }
            ]
        });

        let decoded = decode_raw_message(&raw).expect("decode message");
        assert_eq!(decoded.native_msg_id, 7412345678901234567);
        assert_eq!(decoded.chat_type, ChatType::Group);
        assert_eq!(decoded.sender_uin, None);
        assert_eq!(decoded.msg_time_ms, 1_760_000_000_000);
        assert_eq!(decoded.segments.len(), 5);
    }

    #[test]
    fn a_rolled_face_keeps_its_result() {
        let rolled = |face: Value| match decode_face(&face) {
            Some(MessageSegment::Face { result_id, .. }) => result_id,
            other => panic!("expected a face: {other:?}"),
        };
        let dice = json!({ "faceIndex": 358, "faceType": 3, "resultId": "5" });
        assert_eq!(rolled(dice).as_deref(), Some("5"));
        let plain = json!({ "faceIndex": 14, "faceType": 1, "resultId": "" });
        assert_eq!(rolled(plain), None);
    }

    #[test]
    fn decodes_face_video_and_non_multimsg_ark_json() {
        let raw = json!({
            "msgId": "42", "chatType": 2, "peerUid": "1", "senderUid": "u1", "msgTime": "1700000000",
            "elements": [
                { "elementType": 6, "elementId": "e1", "faceElement": { "faceIndex": 66, "faceType": 1 } },
                { "elementType": 5, "elementId": "e2", "videoElement": { "fileName": "v.mp4", "fileSize": "512", "fileTime": 9 } },
                { "elementType": 10, "elementId": "e3", "arkElement": { "bytesData": "{\"app\":\"com.example.miniapp\"}" } }
            ]
        });
        let d = decode_raw_message(&raw).expect("decode");
        assert!(matches!(d.segments[0], MessageSegment::Face { id: 66, .. }));
        assert!(matches!(
            d.segments[1],
            MessageSegment::Video {
                duration_sec: 9,
                ..
            }
        ));
        assert!(matches!(d.segments[2], MessageSegment::Json { .. }));
    }

    #[test]
    fn splits_group_name_nickname_and_card() {
        let names = |raw: Value| {
            let d = decode_raw_message(&raw).expect("decode");
            (d.peer_name, d.sender_name, d.sender_card)
        };
        let group = json!({ "msgId": "1", "chatType": 2, "peerUid": "555", "senderUid": "u_a",
            "peerName": "测试群", "sendNickName": "Alice", "sendMemberName": "群名片" });
        let named = (
            "测试群".to_string(),
            "Alice".to_string(),
            Some("群名片".to_string()),
        );
        assert_eq!(names(group), named);
        let bare = json!({ "msgId": "2", "chatType": 2, "peerUid": "555", "senderUid": "u_a",
            "peerName": "测试群", "sendNickName": "", "sendMemberName": "" });
        assert_eq!(names(bare), ("测试群".to_string(), String::new(), None));
        let friend = json!({ "msgId": "3", "chatType": 1, "peerUid": "u_f", "senderUid": "u_f", "peerName": "Bob" });
        assert_eq!(names(friend), ("Bob".to_string(), "Bob".to_string(), None));
        let mine = json!({ "msgId": "4", "chatType": 1, "peerUid": "u_f", "senderUid": "u_me", "peerName": "Bob" });
        assert_eq!(names(mine), ("Bob".to_string(), String::new(), None));
    }

    #[test]
    fn rejects_unknown_chat_type_fail_closed() {
        let raw = json!({ "msgId": "1", "chatType": 999, "elements": [] });
        assert!(matches!(
            decode_raw_message(&raw),
            Err(EngineError::Decode(_))
        ));
    }

    #[test]
    fn decodes_ark_multimsg_forward() {
        let ark = json!({
            "app": "com.tencent.multimsg",
            "meta": {
                "detail": {
                    "resid": "ark_res_42",
                    "news": [{ "text": "Alice: hi" }, { "text": "Bob: yo" }]
                }
            }
        });
        let raw = json!({
            "msgId": "8888",
            "chatType": 2,
            "peerUid": "100",
            "senderUid": "u1",
            "senderUin": "10001",
            "msgTime": "1760000000",
            "elements": [{
                "elementType": 10,
                "elementId": "e10",
                "arkElement": { "bytesData": ark.to_string() }
            }]
        });
        let decoded = decode_raw_message(&raw).expect("decode ark forward");
        assert_eq!(
            decoded.segments,
            vec![MessageSegment::Forward {
                res_id: "ark_res_42".into(),
                root_msg_id: 8888,
                summary: vec!["Alice: hi".into(), "Bob: yo".into()],
                nodes: None,
            }]
        );
    }

    #[test]
    fn encodes_outbound_pic_meta() {
        let mut meta = HashMap::new();
        meta.insert(
            "/tmp/cat.gif".into(),
            ImageMeta {
                width: 64,
                height: 32,
                pic_type: 2000,
                ext: "gif",
            },
        );
        let els = encode_out_elements(
            &[OutSegment::Image {
                path_or_url: "/tmp/cat.gif".into(),
                summary: None,
                sub_type: None,
            }],
            None,
            &HashMap::new(),
            &meta,
            &HashMap::new(),
            &HashMap::new(),
        )
        .expect("encode");
        assert_eq!(els[0]["picElement"]["picWidth"], 64);
        assert_eq!(els[0]["picElement"]["picType"], 2000);
        assert_eq!(els[0]["picElement"]["fileName"], "cat.gif");
    }

    #[test]
    fn encodes_outbound_voice_duration_when_known() {
        let secs = HashMap::from([("/tmp/a.silk".to_string(), 7)]);
        let voices = [
            OutSegment::Record {
                path_or_url: "/tmp/a.silk".into(),
            },
            OutSegment::Record {
                path_or_url: "/tmp/b.amr".into(),
            },
        ];
        let (no_uids, no_images, no_videos) = (HashMap::new(), HashMap::new(), HashMap::new());
        let els = encode_out_elements(&voices, None, &no_uids, &no_images, &no_videos, &secs)
            .expect("encode");
        assert_eq!(els[0]["pttElement"]["duration"], 7);
        assert!(els[1]["pttElement"].get("duration").is_none());
    }

    #[test]
    fn dice_and_rps_encode_as_animated_faces_and_an_unresolved_contact_fails() {
        let encode = |segment: OutSegment| {
            let (uids, images, videos) = (HashMap::new(), HashMap::new(), HashMap::new());
            encode_out_elements(&[segment], None, &uids, &images, &videos, &HashMap::new())
        };
        let dice = encode(OutSegment::Dice).expect("dice");
        assert_eq!(dice[0]["elementType"], 6);
        assert_eq!(dice[0]["faceElement"]["faceIndex"], 358);
        assert_eq!(dice[0]["faceElement"]["faceType"], 3);
        assert_eq!(dice[0]["faceElement"]["stickerId"], "33");
        let rps = encode(OutSegment::Rps).expect("rps");
        assert_eq!(rps[0]["faceElement"]["faceIndex"], 359);
        assert_eq!(rps[0]["faceElement"]["stickerId"], "34");
        let contact = encode(OutSegment::Contact {
            target: control::ShareTarget::Group { group_id: 77 },
        });
        assert!(contact.is_err());
    }
}
