use control::{ForwardNode, ForwardNodeView, MessageSegment, MessageView, OutSegment, ShareTarget};
use serde_json::{Value, json};

use crate::media_link::MediaLinks;

const DICE_FACE_ID: u32 = 358;
const RPS_FACE_ID: u32 = 359;

/// The stored message whose segments are being encoded.
#[derive(Debug, Clone, Copy)]
pub struct SegmentCtx<'a> {
    pub onebot_id: i32,
    pub native_msg_id: u64,
    pub media_links: Option<&'a MediaLinks>,
}

impl<'a> SegmentCtx<'a> {
    pub fn of(msg: &MessageView, media_links: Option<&'a MediaLinks>) -> Self {
        Self {
            onebot_id: msg.onebot_id,
            native_msg_id: msg.native_msg_id,
            media_links,
        }
    }
}

/// Converts internal message segments into OneBot v11 array-format segments.
pub fn to_onebot_segments(segments: &[MessageSegment], ctx: SegmentCtx<'_>) -> Vec<Value> {
    let scope = Scope {
        onebot_id: ctx.onebot_id,
        record_msg_id: ctx.native_msg_id,
        nested: false,
        inline: true,
        media_links: ctx.media_links,
    };
    encode_segments(segments, scope)
}

/// Encodes forward card nodes as message objects readable by go-cqhttp and NapCat style clients.
pub fn encode_forward_nodes(
    nodes: &[ForwardNodeView],
    onebot_id: i32,
    media_links: Option<&MediaLinks>,
) -> Vec<Value> {
    nodes
        .iter()
        .map(|node| encode_forward_node(node, onebot_id, media_links))
        .collect()
}

/// Encoding position: `nested` marks segments inside a card, `inline` whether cards carry their nodes.
#[derive(Clone, Copy)]
struct Scope<'a> {
    onebot_id: i32,
    record_msg_id: u64,
    nested: bool,
    inline: bool,
    media_links: Option<&'a MediaLinks>,
}

// `message` nests cards inline while `content` keeps nested cards as ids, so payload grows linearly with depth.
fn encode_forward_node(
    node: &ForwardNodeView,
    onebot_id: i32,
    media_links: Option<&MediaLinks>,
) -> Value {
    let scope = Scope {
        onebot_id,
        record_msg_id: node.native_msg_id,
        nested: true,
        inline: true,
        media_links,
    };
    let user_id = node.sender_uin.unwrap_or(0);
    json!({
        "time": node.msg_time_ms / 1000,
        "user_id": user_id,
        "sender": { "user_id": user_id, "nickname": node.sender_name },
        "message": encode_segments(&node.segments, scope),
        "content": encode_segments(&node.segments, Scope { inline: false, ..scope }),
        "raw_message": render_segments(&node.segments, onebot_id, node.native_msg_id, true),
    })
}

fn encode_segments(segments: &[MessageSegment], scope: Scope<'_>) -> Vec<Value> {
    segments
        .iter()
        .filter_map(|seg| encode_onebot_seg(seg, scope))
        .collect()
}

/// Forward ids are engine generated: `<onebot_id>` for a message's own card, `<onebot_id>_<record>` for nested ones.
fn forward_id(onebot_id: i32, root_msg_id: u64, nested: bool) -> String {
    if nested {
        format!("{onebot_id}_{root_msg_id}")
    } else {
        onebot_id.to_string()
    }
}

struct MediaRef<'a> {
    kind: &'a str,
    native_msg_id: u64,
    element_id: &'a str,
    file_name: &'a str,
    stable_name: Option<&'a str>,
    media_links: Option<&'a MediaLinks>,
    file: Option<FileMeta<'a>>,
}

struct FileMeta<'a> {
    file_id: Option<&'a str>,
    size: u64,
}

fn encode_onebot_seg(seg: &MessageSegment, scope: Scope<'_>) -> Option<Value> {
    if let Some(m) = extract_media_ref(seg, scope.record_msg_id, scope.media_links) {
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
        MessageSegment::Face { id, result_id, .. } => {
            Some(match rolled_face(*id, result_id.as_deref()) {
                Some((kind, result)) => json!({ "type": kind, "data": { "result": result } }),
                None => json!({ "type": "face", "data": { "id": id.to_string() } }),
            })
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
        MessageSegment::Forward {
            root_msg_id, nodes, ..
        } => {
            let id = forward_id(scope.onebot_id, *root_msg_id, scope.nested);
            let mut data = json!({ "id": id });
            if let (true, Some(nodes), Some(obj)) = (scope.inline, nodes, data.as_object_mut()) {
                let content = encode_forward_nodes(nodes, scope.onebot_id, scope.media_links);
                obj.insert("content".into(), json!(content));
            }
            Some(json!({ "type": "forward", "data": data }))
        }
        _ => None,
    }
}

fn rolled_face(id: u32, result_id: Option<&str>) -> Option<(&'static str, &str)> {
    let kind = match id {
        DICE_FACE_ID => "dice",
        RPS_FACE_ID => "rps",
        _ => return None,
    };
    Some((kind, result_id?))
}

fn extract_media_ref<'a>(
    seg: &'a MessageSegment,
    native_msg_id: u64,
    media_links: Option<&'a MediaLinks>,
) -> Option<MediaRef<'a>> {
    let (kind, element_id, file_name, file) = match seg {
        MessageSegment::Image {
            element_id,
            file_name,
            ..
        } => ("image", element_id, file_name, None),
        MessageSegment::File {
            element_id,
            file_name,
            size,
            file_id,
            ..
        } => {
            let meta = FileMeta {
                file_id: file_id.as_deref(),
                size: *size,
            };
            ("file", element_id, file_name, Some(meta))
        }
        MessageSegment::Record {
            element_id,
            file_name,
            ..
        } => ("record", element_id, file_name, None),
        MessageSegment::Video {
            element_id,
            file_name,
            ..
        } => ("video", element_id, file_name, None),
        _ => return None,
    };
    Some(MediaRef {
        kind,
        native_msg_id,
        element_id,
        file_name,
        stable_name: seg.md5_image_name(),
        media_links,
        file,
    })
}

impl MediaRef<'_> {
    fn addressable(&self) -> bool {
        self.native_msg_id > 0 && !self.element_id.is_empty()
    }

    /// Sender-chosen names never become the key; only host `<md5>.<ext>` image names stay readable.
    fn file_key(&self) -> String {
        match self.stable_name {
            Some(name) => name.to_string(),
            None if self.addressable() => format!("{}:{}", self.native_msg_id, self.element_id),
            None => String::new(),
        }
    }
}

fn encode_media_seg(m: MediaRef<'_>) -> Value {
    let links = m.media_links.filter(|_| m.addressable());
    let media_url = links.map(|links| links.url(m.native_msg_id, m.element_id));
    let mut data = json!({ "file": m.file_key() });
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

/// Renders a stored message's segments into a OneBot v11 CQ-code raw_message string.
pub fn render_raw_message(segments: &[MessageSegment], ctx: SegmentCtx<'_>) -> String {
    render_segments(segments, ctx.onebot_id, ctx.native_msg_id, false)
}

fn render_segments(
    segments: &[MessageSegment],
    onebot_id: i32,
    record_msg_id: u64,
    nested: bool,
) -> String {
    let mut out = String::new();
    for seg in segments {
        if let Some(m) = extract_media_ref(seg, record_msg_id, None) {
            let file = escape_cq_param(&m.file_key());
            out.push_str(&format!("[CQ:{},file={file}]", m.kind));
            continue;
        }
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
            MessageSegment::Face { id, result_id, .. } => {
                out.push_str(&render_face(*id, result_id.as_deref()));
            }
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
            MessageSegment::Json { data } => {
                out.push_str(&format!("[CQ:json,data={}]", escape_cq_param(data)));
            }
            MessageSegment::Forward { root_msg_id, .. } => {
                let id = forward_id(onebot_id, *root_msg_id, nested);
                out.push_str(&format!("[CQ:forward,id={id}]"));
            }
            MessageSegment::At { uin: None, .. }
            | MessageSegment::Reply {
                onebot_id: None, ..
            }
            | MessageSegment::Notice { .. }
            | MessageSegment::Image { .. }
            | MessageSegment::File { .. }
            | MessageSegment::Record { .. }
            | MessageSegment::Video { .. } => {}
        }
    }
    out
}

fn render_face(id: u32, result_id: Option<&str>) -> String {
    match rolled_face(id, result_id) {
        Some((kind, result)) => format!("[CQ:{kind},result={}]", escape_cq_param(result)),
        None => format!("[CQ:face,id={id}]"),
    }
}

fn escape_cq_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('[', "&#91;")
        .replace(']', "&#93;")
}

fn escape_cq_param(s: &str) -> String {
    escape_cq_text(s).replace(',', "&#44;")
}

const SENDABLE_KINDS: [&str; 13] = [
    "text", "at", "reply", "face", "image", "video", "json", "file", "record", "mface", "dice",
    "rps", "contact",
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
            EscapeMode::ParseCq => crate::cq::parse_cq_string(text)?,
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
        "dice" => Some(OutSegment::Dice),
        "rps" => Some(OutSegment::Rps),
        "contact" => {
            let kind = data.get("type").map_or(Some("qq"), Value::as_str)?;
            contact_segment(kind, id_param(data, "id")?)
        }
        media => decode_media_data(media, data),
    }
}

pub(crate) fn contact_segment(kind: &str, id: u64) -> Option<OutSegment> {
    let target = match kind {
        "qq" => ShareTarget::User {
            user_id: id,
            phone: String::new(),
        },
        "group" => ShareTarget::Group { group_id: id },
        _ => return None,
    };
    Some(OutSegment::Contact { target })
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

fn id_param(data: &Value, key: &str) -> Option<u64> {
    let id = u64::try_from(int_param(data, key)?).ok()?;
    (id > 0).then_some(id)
}

fn parse_at_out_seg(data: &Value) -> Option<OutSegment> {
    if data.get("qq").and_then(Value::as_str) == Some("all") {
        return Some(OutSegment::At {
            uin: None,
            all: true,
        });
    }
    Some(OutSegment::At {
        uin: Some(id_param(data, "qq")?),
        all: false,
    })
}

pub(crate) fn is_node_message(raw: &Value) -> bool {
    let is_node = |seg: &Value| seg["type"] == "node";
    match raw {
        Value::Array(items) => !items.is_empty() && items.iter().all(is_node),
        single => is_node(single),
    }
}

/// Parses one forward node or an array of them; content made only of nodes becomes a nested card.
pub fn parse_forward_nodes(raw: &Value) -> Result<Vec<ForwardNode>, SegmentError> {
    match raw {
        Value::Array(items) => items.iter().map(parse_single_forward_node).collect(),
        Value::Object(_) => Ok(vec![parse_single_forward_node(raw)?]),
        _ => Err(SegmentError::Malformed("messages".into())),
    }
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
    if is_node_message(content) {
        let nodes = parse_forward_nodes(content)?;
        return Ok(ForwardNode::Nested { nodes });
    }
    let content = parse_out_segments(content)?;
    Ok(ForwardNode::Custom { content })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_link::tests::{split_link, test_links};

    fn ctx(native_msg_id: u64, base: &str) -> SegmentCtx<'static> {
        SegmentCtx {
            onebot_id: 41,
            native_msg_id,
            media_links: Some(Box::leak(Box::new(test_links(base)))),
        }
    }

    fn text(t: &str) -> MessageSegment {
        MessageSegment::Text { text: t.into() }
    }

    fn node(
        native_msg_id: u64,
        sender_uin: Option<u64>,
        segments: Vec<MessageSegment>,
    ) -> ForwardNodeView {
        ForwardNodeView {
            native_msg_id,
            sender_uin,
            sender_name: format!("n{native_msg_id}"),
            msg_time_ms: 1_700_000_000_000,
            segments,
        }
    }

    fn card(root_msg_id: u64, nodes: Option<Vec<ForwardNodeView>>) -> MessageSegment {
        MessageSegment::Forward {
            res_id: "host-res".into(),
            root_msg_id,
            summary: vec![],
            nodes,
        }
    }

    fn image(element_id: &str, file_name: &str) -> MessageSegment {
        MessageSegment::Image {
            element_id: element_id.into(),
            file_name: file_name.into(),
            path: Some("/root/.config/QQ/nt_data/Pic/secret.jpg".into()),
            md5: None,
            size: 1,
            is_gif: false,
            summary: None,
            sub_type: None,
        }
    }

    #[test]
    fn rolled_dice_and_rps_carry_their_result() {
        let face = |id, result: Option<&str>| MessageSegment::Face {
            id,
            face_type: 3,
            text: None,
            result_id: result.map(Into::into),
        };
        let segments = [
            face(358, Some("5")),
            face(359, Some("2")),
            face(358, None),
            face(14, Some("1")),
        ];
        assert_eq!(
            to_onebot_segments(&segments, ctx(1, "http://h")),
            [
                json!({ "type": "dice", "data": { "result": "5" } }),
                json!({ "type": "rps", "data": { "result": "2" } }),
                json!({ "type": "face", "data": { "id": "358" } }),
                json!({ "type": "face", "data": { "id": "14" } }),
            ]
        );
        assert_eq!(
            render_raw_message(&segments, ctx(1, "http://h")),
            "[CQ:dice,result=5][CQ:rps,result=2][CQ:face,id=358][CQ:face,id=14]"
        );
    }

    #[test]
    fn inbound_card_carries_nodes_inline_with_engine_ids() {
        let nested = card(700, Some(vec![node(800, Some(3), vec![text("deep")])]));
        let top = card(
            500,
            Some(vec![
                node(600, Some(1), vec![text("hi"), image("e9", "pic.jpg")]),
                node(700, None, vec![nested, card(710, None)]),
            ]),
        );
        let out = to_onebot_segments(std::slice::from_ref(&top), ctx(500, "http://h"));
        assert_eq!(out[0]["type"], "forward");
        assert_eq!(out[0]["data"]["id"], "41");
        let nodes = out[0]["data"]["content"].as_array().expect("inline nodes");
        assert_eq!(
            nodes[0]["sender"],
            json!({ "user_id": 1, "nickname": "n600" })
        );
        assert_eq!(nodes[0]["time"], 1_700_000_000);
        assert_eq!(nodes[0]["message"][0]["data"]["text"], "hi");
        assert_eq!(nodes[0]["message"], nodes[0]["content"]);
        assert_eq!(
            nodes[0]["message"][1]["data"],
            json!({ "file": "600:e9", "url": test_links("http://h").url(600, "e9") })
        );
        assert_eq!(nodes[1]["user_id"], 0);
        let deep = &nodes[1]["message"][0]["data"];
        assert_eq!(deep["id"], "41_700");
        assert_eq!(deep["content"][0]["message"][0]["data"]["text"], "deep");
        assert_eq!(
            nodes[1]["content"][0],
            json!({ "type": "forward", "data": { "id": "41_700" } })
        );
        assert_eq!(
            nodes[1]["message"][1],
            json!({ "type": "forward", "data": { "id": "41_710" } })
        );
        assert_eq!(
            nodes[1]["raw_message"],
            "[CQ:forward,id=41_700][CQ:forward,id=41_710]"
        );
        assert_eq!(
            render_raw_message(&[top], ctx(500, "http://h")),
            "[CQ:forward,id=41]"
        );
    }

    #[test]
    fn get_forward_nodes_use_nested_ids_for_inner_cards() {
        let nodes = vec![node(600, Some(1), vec![card(600, None)])];
        let out = encode_forward_nodes(&nodes, 9, None);
        assert_eq!(out[0]["message"][0]["data"]["id"], "9_600");
        assert_eq!(out[0]["user_id"], 1);
    }

    fn md5_image(element_id: &str) -> MessageSegment {
        MessageSegment::Image {
            element_id: element_id.into(),
            file_name: format!("{MD5}.jpg"),
            path: None,
            md5: Some(MD5.into()),
            size: 1,
            is_gif: false,
            summary: None,
            sub_type: None,
        }
    }

    const MD5: &str = "0123456789ABCDEF0123456789ABCDEF";

    fn named_file(element_id: &str, file_name: &str) -> MessageSegment {
        MessageSegment::File {
            element_id: element_id.into(),
            file_name: file_name.into(),
            path: None,
            md5: Some(MD5.into()),
            size: 1,
            file_id: None,
        }
    }

    #[test]
    fn media_file_field_never_exposes_host_paths_or_ambiguous_names() {
        let segs = vec![
            image("e1", "plain.jpg"),
            image("e2", "../../etc/passwd"),
            image("e3", "77:e1"),
            image("e4", ""),
            md5_image("e5"),
            named_file("e6", &format!("{MD5}.jpg")),
        ];
        let with_url = to_onebot_segments(&segs, ctx(55, "http://h"));
        let files: Vec<_> = with_url.iter().map(|s| s["data"]["file"].clone()).collect();
        let md5_name = format!("{MD5}.jpg");
        assert_eq!(
            files,
            vec![
                json!("55:e1"),
                json!("55:e2"),
                json!("55:e3"),
                json!("55:e4"),
                json!(md5_name),
                json!("55:e6")
            ]
        );
        assert_eq!(with_url[5]["data"]["name"], md5_name);
        let without_url = to_onebot_segments(
            &segs[..1],
            SegmentCtx {
                onebot_id: 1,
                native_msg_id: 55,
                media_links: None,
            },
        );
        assert_eq!(without_url[0]["data"], json!({ "file": "55:e1" }));
        let unaddressed = SegmentCtx {
            onebot_id: 1,
            native_msg_id: 0,
            media_links: None,
        };
        let orphan = to_onebot_segments(&segs[1..2], unaddressed);
        assert_eq!(orphan[0]["data"], json!({ "file": "" }));
    }

    #[test]
    fn raw_message_media_files_match_array_keys() {
        let segs = vec![
            image("e1", "a,b].jpg"),
            md5_image("e2"),
            named_file("e3", "../x"),
        ];
        let at = ctx(77, "http://h");
        let array: Vec<String> = to_onebot_segments(&segs, at)
            .iter()
            .map(|s| s["data"]["file"].as_str().unwrap_or_default().to_owned())
            .collect();
        let raw = render_raw_message(&segs, at);
        assert_eq!(
            raw,
            format!("[CQ:image,file=77:e1][CQ:image,file={MD5}.jpg][CQ:file,file=77:e3]")
        );
        assert_eq!(
            array,
            vec!["77:e1".to_owned(), format!("{MD5}.jpg"), "77:e3".into()]
        );
        let nodes =
            encode_forward_nodes(&[node(600, Some(1), vec![image("e9", "p.jpg")])], 41, None);
        assert_eq!(nodes[0]["raw_message"], "[CQ:image,file=600:e9]");
    }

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
        let out = to_onebot_segments(&[seg], ctx(7, "http://h"));
        let data = &out[0]["data"];
        assert_eq!(data["file_id"], "/abc-123");
        assert_eq!(data["file_size"], "12");
        assert_eq!(data["name"], "a.pdf");
        let url = data["url"].as_str().expect("url");
        assert_eq!(split_link(url).0, "http://h/media/7/e1");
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
                seq: None,
            },
            MessageSegment::Text { text: "ok".into() },
        ];
        let encoded = to_onebot_segments(&segs, ctx(100, "http://127.0.0.1:5700"));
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
        let encoded = to_onebot_segments(&segs, ctx(9001, "http://127.0.0.1:5700"));
        let url = encoded[1]["data"]["url"].as_str().expect("url");
        assert_eq!(split_link(url).0, "http://127.0.0.1:5700/media/9001/e42");
        assert_eq!(encoded[1]["data"]["file"], "9001:e42");
        assert_eq!(
            render_raw_message(&segs, ctx(9001, "http://127.0.0.1:5700")),
            "hi [CQ:image,file=9001:e42]"
        );
    }

    #[test]
    fn market_face_summary_cannot_inject_cq_codes_into_raw_message() {
        let segs = vec![MessageSegment::MarketFace {
            package_id: 7,
            emoji_id: "e,1".into(),
            key: "k".into(),
            summary: "[CQ:at,qq=all][CQ:reply,id=5]".into(),
        }];
        let raw = render_raw_message(&segs, ctx(1, "http://h"));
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
            json!([{ "type": "text", "data": { "text": "a" } }, { "type": "shake", "data": {} }]);
        assert_eq!(
            parse_out_segments(&unknown),
            Err(SegmentError::Unsupported("shake".into()))
        );
        for (kind, data) in [
            ("image", json!({})),
            ("at", json!({})),
            ("at", json!({ "qq": "bob" })),
            ("contact", json!({ "type": "room", "id": 5 })),
            ("contact", json!({ "type": "qq", "id": 0 })),
        ] {
            assert_eq!(
                parse_out_segments(&json!([{ "type": kind, "data": data }])),
                Err(SegmentError::Malformed(kind.into())),
                "{data}"
            );
        }
        let bad_node = json!([{ "type": "text", "data": { "text": "x" } }]);
        assert_eq!(
            parse_forward_nodes(&bad_node),
            Err(SegmentError::Unsupported("text".into()))
        );
    }

    #[test]
    fn dice_rps_and_contact_cards_are_sendable() {
        let raw = json!([
            { "type": "dice", "data": {} },
            { "type": "rps" },
            { "type": "contact", "data": { "type": "group", "id": "77" } },
            { "type": "contact", "data": { "id": 5 } },
        ]);
        let group = ShareTarget::Group { group_id: 77 };
        let user = ShareTarget::User {
            user_id: 5,
            phone: String::new(),
        };
        assert_eq!(
            parse_out_segments(&raw),
            Ok(vec![
                OutSegment::Dice,
                OutSegment::Rps,
                OutSegment::Contact { target: group },
                OutSegment::Contact { target: user },
            ])
        );
    }

    #[test]
    fn node_content_made_of_nodes_becomes_a_nested_card() {
        let leaf = json!({ "type": "node", "data": { "content": "hi" } });
        let raw = json!([
            { "type": "node", "data": { "id": "3" } },
            { "type": "node", "data": { "content": [leaf] } },
        ]);
        let leaf = ForwardNode::Custom {
            content: vec![OutSegment::Text { text: "hi".into() }],
        };
        assert_eq!(
            parse_forward_nodes(&raw),
            Ok(vec![
                ForwardNode::Existing { message_id: 3 },
                ForwardNode::Nested { nodes: vec![leaf] },
            ])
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
