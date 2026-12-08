use std::collections::HashMap;

use control::OutSegment;

/// Parses a OneBot v11 CQ-code string into typed outbound segments without panicking.
pub fn parse_cq_string(input: &str) -> Vec<OutSegment> {
    let mut out = Vec::new();
    let mut rest = input;

    while let Some(start) = rest.find("[CQ:") {
        if start > 0 {
            push_text(&mut out, &rest[..start]);
        }
        let after_start = &rest[start..];
        let Some(end) = after_start.find(']') else {
            push_text(&mut out, after_start);
            return out;
        };
        let tag = &after_start[4..end];
        match parse_cq_tag(tag) {
            Some(seg) => out.push(seg),
            None => push_text(&mut out, &after_start[..=end]),
        }
        rest = &after_start[end + 1..];
    }

    if !rest.is_empty() {
        push_text(&mut out, rest);
    }
    out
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

fn parse_cq_tag(tag: &str) -> Option<OutSegment> {
    let (kind, params) = split_cq_tag(tag)?;
    match kind {
        "at" => parse_at_cq(&params),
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
        _ => None,
    }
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
    let qq = params.get("qq")?;
    if qq == "all" {
        return Some(OutSegment::At {
            uin: None,
            all: true,
        });
    }
    let uin = qq.parse::<u64>().ok()?;
    Some(OutSegment::At {
        uin: Some(uin),
        all: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_cq_codes_and_unescapes_entities() {
        let input = "hi [CQ:at,qq=12345] [CQ:reply,id=9] a&#44;b&amp;&#91;ok&#93;";
        let segs = parse_cq_string(input);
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
    fn falls_back_to_plain_text_on_malformed_cq_tags() {
        let segs = parse_cq_string("bad [CQ:at,qq=notnum] [CQ:unclosed");
        assert_eq!(
            segs,
            vec![OutSegment::Text {
                text: "bad [CQ:at,qq=notnum] [CQ:unclosed".into()
            }]
        );
    }
}
