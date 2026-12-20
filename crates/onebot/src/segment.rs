use control::{ForwardNode, MessageSegment, OutSegment};
use serde_json::{Value, json};

/// Converts internal message segments into OneBot v11 array-format segments.
pub fn to_onebot_segments(
    segments: &[MessageSegment],
    native_msg_id: u64,
    media_base: Option<&str>,
) -> Vec<Value> {
    segments
        .iter()
        .filter_map(|seg| encode_onebot_seg(seg, native_msg_id, media_base))
        .collect()
}

struct MediaRef<'a> {
    kind: &'a str,
    native_msg_id: u64,
    element_id: &'a str,
    file_name: &'a str,
    path: Option<&'a str>,
    media_base: Option<&'a str>,
    file: Option<FileMeta<'a>>,
}

struct FileMeta<'a> {
    file_id: Option<&'a str>,
    size: u64,
}

fn encode_onebot_seg(
    seg: &MessageSegment,
    native_msg_id: u64,
    media_base: Option<&str>,
) -> Option<Value> {
    if let Some(m) = extract_media_ref(seg, native_msg_id, media_base) {
        return Some(encode_media_seg(m));
    }
    match seg {
        MessageSegment::Text { text } => Some(json!({ "type": "text", "data": { "text": text } })),
        MessageSegment::At { uin, all, .. } => {
            let qq = if *all {
                "all".into()
            } else {
                (*uin)?.to_string()
            };
            Some(json!({ "type": "at", "data": { "qq": qq } }))
        }
        MessageSegment::Reply { onebot_id, .. } => {
            Some(json!({ "type": "reply", "data": { "id": (*onebot_id)?.to_string() } }))
        }
        MessageSegment::Face { id, .. } => {
            Some(json!({ "type": "face", "data": { "id": id.to_string() } }))
        }
        MessageSegment::MarketFace {
            package_id,
            emoji_id,
            key,
            summary,
        } => Some(
            json!({ "type": "mface", "data": { "emoji_package_id": package_id, "emoji_id": emoji_id, "key": key, "summary": summary } }),
        ),
        MessageSegment::Json { data } => Some(json!({ "type": "json", "data": { "data": data } })),
        MessageSegment::Forward { res_id, .. } => {
            Some(json!({ "type": "forward", "data": { "id": res_id } }))
        }
        _ => None,
    }
}

fn extract_media_ref<'a>(
    seg: &'a MessageSegment,
    native_msg_id: u64,
    media_base: Option<&'a str>,
) -> Option<MediaRef<'a>> {
    let (kind, element_id, file_name, path, file) = match seg {
        MessageSegment::Image {
            element_id,
            file_name,
            path,
            ..
        } => ("image", element_id, file_name, path, None),
        MessageSegment::File {
            element_id,
            file_name,
            path,
            size,
            file_id,
            ..
        } => {
            let meta = FileMeta {
                file_id: file_id.as_deref(),
                size: *size,
            };
            ("file", element_id, file_name, path, Some(meta))
        }
        MessageSegment::Record {
            element_id,
            file_name,
            path,
            ..
        } => ("record", element_id, file_name, path, None),
        MessageSegment::Video {
            element_id,
            file_name,
            path,
            ..
        } => ("video", element_id, file_name, path, None),
        _ => return None,
    };
    Some(MediaRef {
        kind,
        native_msg_id,
        element_id,
        file_name,
        path: path.as_deref(),
        media_base,
        file,
    })
}

fn encode_media_seg(m: MediaRef<'_>) -> Value {
    let media_url = m
        .media_base
        .filter(|_| m.native_msg_id > 0 && !m.element_id.is_empty())
        .map(|base| {
            format!(
                "{}/media/{}/{}",
                base.trim_end_matches('/'),
                m.native_msg_id,
                m.element_id
            )
        });
    let file_field = if media_url.is_some() {
        if m.file_name.is_empty() {
            m.element_id
        } else {
            m.file_name
        }
    } else {
        m.path.unwrap_or(m.file_name)
    };
    let mut data = json!({ "file": file_field });
    if let Some(obj) = data.as_object_mut() {
        if let Some(url) = media_url {
            obj.insert("url".into(), json!(url));
        }
        if let Some(meta) = m.file {
            obj.insert("name".into(), json!(m.file_name));
            obj.insert("file_size".into(), json!(meta.size.to_string()));
            obj.insert("file_id".into(), json!(meta.file_id));
        }
    }
    json!({ "type": m.kind, "data": data })
}

/// Renders segments into a OneBot v11 CQ-code raw_message string.
pub fn render_raw_message(segments: &[MessageSegment]) -> String {
    let mut out = String::new();
    for seg in segments {
        match seg {
            MessageSegment::Text { text } => out.push_str(&escape_cq_text(text)),
            MessageSegment::At { all: true, .. } => out.push_str("[CQ:at,qq=all]"),
            MessageSegment::At { uin: Some(u), .. } => {
                out.push_str(&format!("[CQ:at,qq={u}]"));
            }
            MessageSegment::Reply {
                onebot_id: Some(id),
                ..
            } => out.push_str(&format!("[CQ:reply,id={id}]")),
            MessageSegment::Image { file_name, .. } => {
                out.push_str(&format!("[CQ:image,file={}]", escape_cq_param(file_name)));
            }
            MessageSegment::File { file_name, .. } => {
                out.push_str(&format!("[CQ:file,file={}]", escape_cq_param(file_name)));
            }
            MessageSegment::Record { file_name, .. } => {
                out.push_str(&format!("[CQ:record,file={}]", escape_cq_param(file_name)));
            }
            MessageSegment::Face { id, .. } => out.push_str(&format!("[CQ:face,id={id}]")),
            MessageSegment::MarketFace {
                package_id,
                emoji_id,
                key,
                summary,
            } => out.push_str(&format!(
                "[CQ:mface,emoji_package_id={package_id},emoji_id={},key={},summary={}]",
                escape_cq_param(emoji_id),
                escape_cq_param(key),
                escape_cq_param(summary)
            )),
            MessageSegment::Video { file_name, .. } => {
                out.push_str(&format!("[CQ:video,file={}]", escape_cq_param(file_name)));
            }
            MessageSegment::Json { data } => {
                out.push_str(&format!("[CQ:json,data={}]", escape_cq_param(data)));
            }
            MessageSegment::Forward { res_id, .. } => {
                out.push_str(&format!("[CQ:forward,id={}]", escape_cq_param(res_id)));
            }
            MessageSegment::At { uin: None, .. }
            | MessageSegment::Reply {
                onebot_id: None, ..
            }
            | MessageSegment::Notice { .. } => {}
        }
    }
    out
}

fn escape_cq_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('[', "&#91;")
        .replace(']', "&#93;")
}

fn escape_cq_param(s: &str) -> String {
    escape_cq_text(s).replace(',', "&#44;")
}

const SENDABLE_KINDS: [&str; 10] = [
    "text", "at", "reply", "face", "image", "video", "json", "file", "record", "mface",
];

/// Rejects outbound message content that cannot be sent as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentError {
    Unsupported(String),
    Malformed(String),
}

impl std::fmt::Display for SegmentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(kind) => write!(f, "unsupported segment type: {kind}"),
            Self::Malformed(kind) => write!(f, "malformed {kind} segment"),
        }
    }
}

/// Parses OneBot v11 string or array message payloads into outbound segments.
pub fn parse_out_segments(raw: &Value) -> Result<Vec<OutSegment>, SegmentError> {
    parse_out_segments_mode(raw, EscapeMode::ParseCq)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeMode {
    ParseCq,
    PlainText,
}

/// Parses message payloads honoring auto_escape for string inputs.
pub fn parse_out_segments_mode(
    raw: &Value,
    mode: EscapeMode,
) -> Result<Vec<OutSegment>, SegmentError> {
    if let Some(text) = raw.as_str() {
        return Ok(match mode {
            EscapeMode::PlainText => vec![OutSegment::Text {
                text: text.to_string(),
            }],
            EscapeMode::ParseCq => crate::cq::parse_cq_string(text),
        });
    }
    if raw.is_object() {
        return parse_single_out_seg(raw).map(|seg| vec![seg]);
    }
    let Some(items) = raw.as_array() else {
        return Err(SegmentError::Malformed("message".into()));
    };
    items.iter().map(parse_single_out_seg).collect()
}

fn parse_single_out_seg(item: &Value) -> Result<OutSegment, SegmentError> {
    let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
    if !SENDABLE_KINDS.contains(&kind) {
        return Err(SegmentError::Unsupported(kind.to_owned()));
    }
    let data = item.get("data").unwrap_or(&Value::Null);
    decode_segment_data(kind, data).ok_or_else(|| SegmentError::Malformed(kind.to_owned()))
}

fn decode_segment_data(kind: &str, data: &Value) -> Option<OutSegment> {
    match kind {
        "text" => Some(OutSegment::Text {
            text: str_param(data, "text")?,
        }),
        "at" => parse_at_out_seg(data),
        "reply" => Some(OutSegment::Reply {
            message_id: i32::try_from(int_param(data, "id")?).ok()?,
        }),
        "face" => Some(OutSegment::Face {
            id: u32::try_from(int_param(data, "id")?).ok()?,
        }),
        "json" => Some(OutSegment::Json {
            data: str_param(data, "data")?,
        }),
        "mface" => decode_market_face_data(data),
        media => decode_media_data(media, data),
    }
}

fn decode_media_data(kind: &str, data: &Value) -> Option<OutSegment> {
    let file = str_param(data, "file")?;
    match kind {
        "image" => Some(OutSegment::Image {
            path_or_url: file,
            summary: str_param(data, "summary"),
            sub_type: data
                .get("subType")
                .or_else(|| data.get("sub_type"))
                .and_then(Value::as_u64)
                .map(|v| v as u32),
        }),
        "video" => Some(OutSegment::Video { path_or_url: file }),
        "file" => Some(OutSegment::File {
            path: file,
            name: str_param(data, "name"),
        }),
        "record" => Some(OutSegment::Record { path_or_url: file }),
        _ => None,
    }
}

fn decode_market_face_data(data: &Value) -> Option<OutSegment> {
    Some(OutSegment::MarketFace {
        package_id: u32::try_from(int_param(data, "emoji_package_id")?).ok()?,
        emoji_id: str_param(data, "emoji_id")?,
        key: str_param(data, "key")?,
        summary: str_param(data, "summary"),
    })
}

fn str_param(data: &Value, key: &str) -> Option<String> {
    data.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn int_param(data: &Value, key: &str) -> Option<i64> {
    let val = data.get(key)?;
    val.as_i64()
        .or_else(|| val.as_str().and_then(|s| s.parse().ok()))
}

fn parse_at_out_seg(data: &Value) -> Option<OutSegment> {
    if data.get("qq").and_then(Value::as_str) == Some("all") {
        return Some(OutSegment::At {
            uin: None,
            all: true,
        });
    }
    let uin = data.get("qq").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
    });
    Some(OutSegment::At { uin, all: false })
}

/// Parses OneBot v11 `messages` node arrays for custom or existing multi-forward calls.
pub fn parse_forward_nodes(raw: &Value) -> Result<Vec<ForwardNode>, SegmentError> {
    let Some(items) = raw.as_array() else {
        return Err(SegmentError::Malformed("messages".into()));
    };
    items.iter().map(parse_single_forward_node).collect()
}

fn parse_single_forward_node(item: &Value) -> Result<ForwardNode, SegmentError> {
    let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
    if kind != "node" {
        return Err(SegmentError::Unsupported(kind.to_owned()));
    }
    let data = item.get("data").unwrap_or(&Value::Null);
    if let Some(id) = int_param(data, "id") {
        let message_id = i32::try_from(id).map_err(|_| SegmentError::Malformed("node".into()))?;
        return Ok(ForwardNode::Existing { message_id });
    }
    let content = data
        .get("content")
        .ok_or_else(|| SegmentError::Malformed("node".into()))?;
    let content = parse_out_segments(content)?;
    Ok(ForwardNode::Custom { content })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_segments_carry_file_id_and_size() {
        let seg = MessageSegment::File {
            element_id: "e1".into(),
            file_name: "a.pdf".into(),
            path: None,
            md5: None,
            size: 12,
            file_id: Some("/abc-123".into()),
        };
        let out = to_onebot_segments(&[seg], 7, Some("http://h"));
        let data = &out[0]["data"];
        assert_eq!(data["file_id"], "/abc-123");
        assert_eq!(data["file_size"], "12");
        assert_eq!(data["name"], "a.pdf");
        assert_eq!(data["url"], "http://h/media/7/e1");
    }

    #[test]
    fn omits_unresolved_at_and_reply_segments_instead_of_fabricating() {
        let segs = vec![
            MessageSegment::At {
                uin: None,
                uid: Some("u_unknown".into()),
                all: false,
            },
            MessageSegment::Reply {
                native_msg_id: 99,
                onebot_id: None,
            },
            MessageSegment::Text { text: "ok".into() },
        ];
        let encoded = to_onebot_segments(&segs, 100, Some("http://127.0.0.1:5700"));
        assert_eq!(encoded.len(), 1);
        assert_eq!(encoded[0]["type"], "text");
    }

    #[test]
    fn emits_media_proxy_url_and_raw_message_cq_codes() {
        let segs = vec![
            MessageSegment::Text { text: "hi ".into() },
            MessageSegment::Image {
                element_id: "e42".into(),
                file_name: "pic.png".into(),
                path: Some("/var/cache/secret.png".into()),
                md5: None,
                size: 100,
                is_gif: false,
                summary: None,
                sub_type: None,
            },
        ];
        let encoded = to_onebot_segments(&segs, 9001, Some("http://127.0.0.1:5700"));
        assert_eq!(
            encoded[1]["data"]["url"],
            "http://127.0.0.1:5700/media/9001/e42"
        );
        assert_eq!(encoded[1]["data"]["file"], "pic.png");
        assert_eq!(render_raw_message(&segs), "hi [CQ:image,file=pic.png]");
    }

    #[test]
    fn market_face_summary_cannot_inject_cq_codes_into_raw_message() {
        let segs = vec![MessageSegment::MarketFace {
            package_id: 7,
            emoji_id: "e,1".into(),
            key: "k".into(),
            summary: "[CQ:at,qq=all][CQ:reply,id=5]".into(),
        }];
        let raw = render_raw_message(&segs);
        assert_eq!(
            raw,
            "[CQ:mface,emoji_package_id=7,emoji_id=e&#44;1,key=k,summary=&#91;CQ:at&#44;qq=all&#93;&#91;CQ:reply&#44;id=5&#93;]"
        );
        assert_eq!(
            parse_out_segments_mode(&json!(raw), EscapeMode::ParseCq),
            Ok(vec![OutSegment::MarketFace {
                package_id: 7,
                emoji_id: "e,1".into(),
                key: "k".into(),
                summary: Some("[CQ:at,qq=all][CQ:reply,id=5]".into()),
            }])
        );
    }

    #[test]
    fn rejects_unknown_and_malformed_segments_instead_of_dropping_them() {
        let unknown =
            json!([{ "type": "text", "data": { "text": "a" } }, { "type": "dice", "data": {} }]);
        assert_eq!(
            parse_out_segments(&unknown),
            Err(SegmentError::Unsupported("dice".into()))
        );
        let no_file = json!([{ "type": "image", "data": {} }]);
        assert_eq!(
            parse_out_segments(&no_file),
            Err(SegmentError::Malformed("image".into()))
        );
        let bad_node = json!([{ "type": "text", "data": { "text": "x" } }]);
        assert_eq!(
            parse_forward_nodes(&bad_node),
            Err(SegmentError::Unsupported("text".into()))
        );
    }

    #[test]
    fn parses_market_face_and_single_segment_objects() {
        let raw = json!({
            "type": "mface",
            "data": { "emoji_package_id": "235125", "emoji_id": "ab12", "key": "k9" }
        });
        let segs = parse_out_segments(&raw).expect("mface parses");
        assert_eq!(
            segs,
            vec![OutSegment::MarketFace {
                package_id: 235_125,
                emoji_id: "ab12".into(),
                key: "k9".into(),
                summary: None,
            }]
        );
    }
}
