use std::collections::HashMap;

use control::OutSegment;

use crate::segment::{SegmentError, contact_segment};

/// Parses a OneBot v11 CQ-code string; unknown kinds and bad parameters are rejected, unparsable tags stay text.
pub fn parse_cq_string(input: &str) -> Result<Vec<OutSegment>, SegmentError> {
    let mut out = Vec::new();
    let mut rest = input;

    while let Some(start) = rest.find("[CQ:") {
        if start > 0 {
            push_text(&mut out, &rest[..start]);
        }
        let after_start = &rest[start..];
        let Some(end) = after_start.find(']') else {
            push_text(&mut out, after_start);
            return Ok(out);
        };
        match split_cq_tag(&after_start[4..end]) {
            Some((kind, params)) => out.push(parse_cq_tag(kind, &params)?),
            None => push_text(&mut out, &after_start[..=end]),
        }
        rest = &after_start[end + 1..];
    }

    if !rest.is_empty() {
        push_text(&mut out, rest);
    }
    Ok(out)
}

/// Unescapes standard CQ-code entities (`&#91;`, `&#93;`, `&#44;`, `&amp;`).
pub fn unescape_cq(input: &str) -> String {
    input
        .replace("&#91;", "[")
        .replace("&#93;", "]")
        .replace("&#44;", ",")
        .replace("&amp;", "&")
}

fn push_text(out: &mut Vec<OutSegment>, raw: &str) {
    let text = unescape_cq(raw);
    if text.is_empty() {
        return;
    }
    if let Some(OutSegment::Text { text: prev }) = out.last_mut() {
        prev.push_str(&text);
    } else {
        out.push(OutSegment::Text { text });
    }
}

const CQ_KINDS: [&str; 12] = [
    "at", "reply", "face", "image", "file", "record", "video", "json", "mface", "dice", "rps",
    "contact",
];

fn parse_cq_tag(kind: &str, params: &HashMap<&str, String>) -> Result<OutSegment, SegmentError> {
    if !CQ_KINDS.contains(&kind) {
        return Err(SegmentError::Unsupported(kind.to_owned()));
    }
    decode_cq_params(kind, params).ok_or_else(|| SegmentError::Malformed(kind.to_owned()))
}

fn decode_cq_params(kind: &str, params: &HashMap<&str, String>) -> Option<OutSegment> {
    match kind {
        "at" => parse_at_cq(params),
        "reply" => {
            let id = params.get("id")?.parse::<i32>().ok()?;
            Some(OutSegment::Reply { message_id: id })
        }
        "face" => Some(OutSegment::Face {
            id: params.get("id")?.parse::<u32>().ok()?,
        }),
        "image" => Some(OutSegment::Image {
            path_or_url: params.get("file")?.clone(),
            summary: params.get("summary").cloned(),
            sub_type: params
                .get("subType")
                .or_else(|| params.get("sub_type"))
                .and_then(|s| s.parse().ok()),
        }),
        "file" => Some(OutSegment::File {
            path: params.get("file")?.clone(),
            name: params.get("name").cloned(),
        }),
        "record" => Some(OutSegment::Record {
            path_or_url: params.get("file")?.clone(),
        }),
        "video" => Some(OutSegment::Video {
            path_or_url: params.get("file")?.clone(),
        }),
        "json" => Some(OutSegment::Json {
            data: params.get("data")?.clone(),
        }),
        "mface" => Some(OutSegment::MarketFace {
            package_id: params.get("emoji_package_id")?.parse().ok()?,
            emoji_id: params.get("emoji_id")?.clone(),
            key: params.get("key")?.clone(),
            summary: params.get("summary").cloned(),
        }),
        "dice" => Some(OutSegment::Dice),
        "rps" => Some(OutSegment::Rps),
        "contact" => {
            let kind = params.get("type").map_or("qq", String::as_str);
            contact_segment(kind, id_cq(params, "id")?)
        }
        _ => None,
    }
}

fn id_cq(params: &HashMap<&str, String>, key: &str) -> Option<u64> {
    let id = params.get(key)?.parse::<u64>().ok()?;
    (id > 0).then_some(id)
}

fn split_cq_tag(tag: &str) -> Option<(&str, HashMap<&str, String>)> {
    if tag.is_empty() || tag.contains('[') {
        return None;
    }
    let mut parts = tag.split(',');
    let kind = parts.next()?.trim();
    if kind.is_empty() {
        return None;
    }
    let mut params = HashMap::new();
    for pair in parts {
        let (k, v) = pair.split_once('=')?;
        params.insert(k.trim(), unescape_cq(v));
    }
    Some((kind, params))
}

fn parse_at_cq(params: &HashMap<&str, String>) -> Option<OutSegment> {
    if params.get("qq")? == "all" {
        return Some(OutSegment::At {
            uin: None,
            all: true,
        });
    }
    Some(OutSegment::At {
        uin: Some(id_cq(params, "qq")?),
        all: false,
    })
}

#[cfg(test)]
mod tests {
    use control::ShareTarget;

    use super::*;

    #[test]
    fn parses_valid_cq_codes_and_unescapes_entities() {
        let input = "hi [CQ:at,qq=12345] [CQ:reply,id=9] a&#44;b&amp;&#91;ok&#93;";
        let segs = parse_cq_string(input).expect("valid codes");
        assert_eq!(
            segs,
            vec![
                OutSegment::Text { text: "hi ".into() },
                OutSegment::At {
                    uin: Some(12345),
                    all: false
                },
                OutSegment::Text { text: " ".into() },
                OutSegment::Reply { message_id: 9 },
                OutSegment::Text {
                    text: " a,b&[ok]".into()
                },
            ]
        );
    }

    #[test]
    fn dice_rps_and_contact_codes_are_sendable() {
        let target = ShareTarget::Group { group_id: 77 };
        assert_eq!(
            parse_cq_string("[CQ:dice][CQ:rps][CQ:contact,type=group,id=77]"),
            Ok(vec![
                OutSegment::Dice,
                OutSegment::Rps,
                OutSegment::Contact { target },
            ])
        );
    }

    #[test]
    fn rejects_unknown_kinds_and_bad_params_but_keeps_unparsable_tags_as_text() {
        assert_eq!(
            parse_cq_string("bad [CQ:unclosed"),
            Ok(vec![OutSegment::Text {
                text: "bad [CQ:unclosed".into()
            }])
        );
        assert_eq!(
            parse_cq_string("x [CQ:at,qq=notnum]"),
            Err(SegmentError::Malformed("at".into()))
        );
        assert_eq!(
            parse_cq_string("[CQ:shake]"),
            Err(SegmentError::Unsupported("shake".into()))
        );
        assert_eq!(
            parse_cq_string("[CQ:contact,type=room,id=5]"),
            Err(SegmentError::Malformed("contact".into()))
        );
        assert_eq!(
            parse_cq_string("hi [CQ:face,id=1]"),
            Ok(vec![
                OutSegment::Text { text: "hi ".into() },
                OutSegment::Face { id: 1 }
            ])
        );
    }
}
