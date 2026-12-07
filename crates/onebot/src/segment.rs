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
    include_name: bool,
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
    let (kind, element_id, file_name, path, include_name) = match seg {
        MessageSegment::Image {
            element_id,
            file_name,
            path,
            ..
        } => ("image", element_id, file_name, path, false),
        MessageSegment::File {
            element_id,
            file_name,
            path,
            ..
        } => ("file", element_id, file_name, path, true),
        MessageSegment::Record {
            element_id,
            file_name,
            path,
            ..
        } => ("record", element_id, file_name, path, false),
        MessageSegment::Video {
            element_id,
            file_name,
            path,
            ..
        } => ("video", element_id, file_name, path, false),
        _ => return None,
    };
    Some(MediaRef {
        kind,
        native_msg_id,
        element_id,
        file_name,
        path: path.as_deref(),
        media_base,
        include_name,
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
        if m.include_name {
            obj.insert("name".into(), json!(m.file_name));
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
            MessageSegment::MarketFace { summary, .. } => out.push_str(summary),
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

/// Parses OneBot v11 string or array message payloads into outbound segments.
pub fn parse_out_segments(raw: &Value) -> Vec<OutSegment> {
    parse_out_segments_mode(raw, EscapeMode::ParseCq)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeMode {
    ParseCq,
    PlainText,
}

/// Parses message payloads honoring auto_escape for string inputs.
pub fn parse_out_segments_mode(raw: &Value, mode: EscapeMode) -> Vec<OutSegment> {
    if let Some(text) = raw.as_str() {
        return match mode {
            EscapeMode::PlainText => vec![OutSegment::Text {
                text: text.to_string(),
            }],
            EscapeMode::ParseCq => crate::cq::parse_cq_string(text),
        };
    }
    let Some(items) = raw.as_array() else {
        return Vec::new();
    };
    items.iter().filter_map(parse_single_out_seg).collect()
}

fn parse_single_out_seg(item: &Value) -> Option<OutSegment> {
    let kind = item.get("type").and_then(Value::as_str)?;
    let data = item.get("data")?;
    match kind {
        "text" => Some(OutSegment::Text {
            text: data.get("text").and_then(Value::as_str)?.to_string(),
        }),
        "at" => parse_at_out_seg(data),
        "reply" => {
            let id = data.get("id").and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })?;
            Some(OutSegment::Reply {
                message_id: id as i32,
            })
        }
        "face" => {
            let id = data.get("id").and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })?;
            Some(OutSegment::Face { id: id as u32 })
        }
        "image" => Some(OutSegment::Image {
            path_or_url: data.get("file").and_then(Value::as_str)?.to_string(),
            summary: data
                .get("summary")
                .and_then(Value::as_str)
                .map(str::to_string),
            sub_type: data
                .get("subType")
                .or_else(|| data.get("sub_type"))
                .and_then(Value::as_u64)
                .map(|v| v as u32),
        }),
        "video" => Some(OutSegment::Video {
            path_or_url: data.get("file").and_then(Value::as_str)?.to_string(),
        }),
        "json" => Some(OutSegment::Json {
            data: data.get("data").and_then(Value::as_str)?.to_string(),
        }),
        "file" => Some(OutSegment::File {
            path: data.get("file").and_then(Value::as_str)?.to_string(),
            name: data.get("name").and_then(Value::as_str).map(str::to_string),
        }),
        "record" => Some(OutSegment::Record {
            path_or_url: data.get("file").and_then(Value::as_str)?.to_string(),
        }),
        _ => None,
    }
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
pub fn parse_forward_nodes(raw: &Value) -> Vec<ForwardNode> {
    let Some(items) = raw.as_array() else {
        return Vec::new();
    };
    items.iter().filter_map(parse_single_forward_node).collect()
}

fn parse_single_forward_node(item: &Value) -> Option<ForwardNode> {
    if item.get("type").and_then(Value::as_str) != Some("node") {
        return None;
    }
    let data = item.get("data")?;
    if let Some(id) = data.get("id").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    }) {
        return Some(ForwardNode::Existing {
            message_id: id as i32,
        });
    }
    let content = parse_out_segments(data.get("content")?);
    Some(ForwardNode::Custom { content })
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
