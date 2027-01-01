use std::collections::HashMap;
use std::str::FromStr;

use control::{
    AlertSeverity, ConversationId, LoginStateView, MessageSegment, MessageView, OutboxStatus,
};
use serde::Deserialize;

/// Engine data for one page section, or the reason the engine did not deliver it.
pub type EngineResult<T> = Result<T, String>;

/// State a switch button asks for, so a stale or repeated submit cannot flip it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SwitchTo {
    On,
    Off,
}

impl SwitchTo {
    pub const fn opposite_of(enabled: bool) -> Self {
        if enabled { Self::Off } else { Self::On }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

pub struct StatusBadge {
    pub label: &'static str,
    pub css_class: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavSection {
    Overview,
    Login,
    Messages,
    Outbox,
    Network,
    Debug,
    Alerts,
    Logs,
    Screen,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPhase {
    Disconnected,
    AwaitingLogin,
    Offline,
    Ready,
}

pub fn session_phase(login: &LoginStateView) -> SessionPhase {
    match (login.connected, login.session_ready) {
        (true, true) if login.online() => SessionPhase::Ready,
        (true, true) => SessionPhase::Offline,
        (true, false) => SessionPhase::AwaitingLogin,
        (false, _) => SessionPhase::Disconnected,
    }
}

pub fn session_badge(phase: SessionPhase) -> StatusBadge {
    match phase {
        SessionPhase::Ready => StatusBadge {
            label: "已就绪",
            css_class: "badge-ok",
        },
        SessionPhase::AwaitingLogin => StatusBadge {
            label: "待登录",
            css_class: "badge-warn",
        },
        SessionPhase::Offline => StatusBadge {
            label: "已掉线",
            css_class: "badge-err",
        },
        SessionPhase::Disconnected => StatusBadge {
            label: "未连接",
            css_class: "badge-err",
        },
    }
}

pub fn outbox_badge(status: OutboxStatus) -> StatusBadge {
    match status {
        OutboxStatus::Queued => StatusBadge {
            label: "排队中",
            css_class: "badge-info",
        },
        OutboxStatus::Sending => StatusBadge {
            label: "发送中",
            css_class: "badge-warn",
        },
        OutboxStatus::Sent => StatusBadge {
            label: "已送达",
            css_class: "badge-ok",
        },
        OutboxStatus::Failed => StatusBadge {
            label: "发送失败",
            css_class: "badge-err",
        },
        OutboxStatus::Unknown => StatusBadge {
            label: "状态未知",
            css_class: "badge-warn",
        },
    }
}

pub fn alert_badge(severity: AlertSeverity) -> StatusBadge {
    match severity {
        AlertSeverity::Info => StatusBadge {
            label: "信息",
            css_class: "badge-info",
        },
        AlertSeverity::Warn => StatusBadge {
            label: "警告",
            css_class: "badge-warn",
        },
        AlertSeverity::Error => StatusBadge {
            label: "错误",
            css_class: "badge-err",
        },
    }
}

pub fn adapter_badge(enabled: bool, running: bool, has_err: bool) -> StatusBadge {
    if !enabled {
        return StatusBadge {
            label: "已停用",
            css_class: "badge-info",
        };
    }
    if has_err {
        return StatusBadge {
            label: "异常",
            css_class: "badge-err",
        };
    }
    if running {
        StatusBadge {
            label: "运行中",
            css_class: "badge-ok",
        }
    } else {
        StatusBadge {
            label: "未启动",
            css_class: "badge-warn",
        }
    }
}

pub fn format_conversation_key(conv: ConversationId) -> String {
    match conv {
        ConversationId::Group { group_id } => format!("group:{group_id}"),
        ConversationId::Private { uin } => format!("private:{uin}"),
    }
}

pub fn parse_conversation_filter(raw: &str) -> Option<ConversationId> {
    let (kind, id_str) = raw.trim().split_once(':')?;
    parse_debug_target(kind, id_str)
}

pub fn format_conversation(conv: ConversationId) -> String {
    match conv {
        ConversationId::Group { group_id } => format!("群聊 {group_id}"),
        ConversationId::Private { uin } => format!("私聊 {uin}"),
    }
}

pub fn format_conversation_named(conv: ConversationId, name: &str) -> String {
    match (conv, name.trim()) {
        (_, "") => format_conversation(conv),
        (ConversationId::Group { group_id }, name) => format!("群聊 {name} ({group_id})"),
        (ConversationId::Private { uin }, name) => format!("私聊 {name} ({uin})"),
    }
}

/// Shows the group card first and keeps the nickname beside it when the two differ.
pub fn format_sender(uin: Option<u64>, nickname: &str, card: Option<&str>) -> String {
    let name = match (card.unwrap_or("").trim(), nickname.trim()) {
        ("", nick) => nick.to_string(),
        (card, "") => card.to_string(),
        (card, nick) if card == nick => card.to_string(),
        (card, nick) => format!("{card} · {nick}"),
    };
    let id = uin.map_or_else(|| "QQ 号未解析".to_string(), |u| u.to_string());
    if name.is_empty() {
        id
    } else {
        format!("{name} ({id})")
    }
}

/// Fills empty `peer_name`s from the same conversation on the page, a private peer's own nickname, or `groups`.
pub fn fill_peer_names(msgs: &mut [MessageView], groups: &HashMap<u64, String>) {
    let mut known: HashMap<ConversationId, String> = HashMap::new();
    for m in msgs.iter() {
        let name = match m.conversation {
            _ if !m.peer_name.is_empty() => &m.peer_name,
            ConversationId::Private { uin } if m.sender_uin == Some(uin) => &m.sender_name,
            _ => continue,
        };
        if !name.is_empty() {
            known.entry(m.conversation).or_insert_with(|| name.clone());
        }
    }
    for m in msgs.iter_mut().filter(|m| m.peer_name.is_empty()) {
        let listed = match m.conversation {
            ConversationId::Group { group_id } => groups.get(&group_id),
            ConversationId::Private { .. } => None,
        };
        if let Some(name) = known.get(&m.conversation).or(listed) {
            m.peer_name.clone_from(name);
        }
    }
}

pub fn format_account(uin: Option<u64>, nickname: &str) -> String {
    match uin {
        Some(id) if !nickname.is_empty() => format!("{nickname} ({id})"),
        Some(id) => id.to_string(),
        None => "未登录".into(),
    }
}

pub fn mask_secret(secret: &str) -> &'static str {
    if secret.is_empty() {
        "未设置"
    } else {
        "已配置"
    }
}

pub fn parse_debug_target(kind: &str, id_str: &str) -> Option<ConversationId> {
    let id = id_str.trim().parse::<u64>().ok().filter(|&v| v > 0)?;
    match kind {
        "group" => Some(ConversationId::Group { group_id: id }),
        "private" => Some(ConversationId::Private { uin: id }),
        _ => None,
    }
}

/// Parses a form number, refusing anything that is not an integer of at least `min`.
pub fn parse_at_least<T: FromStr + PartialOrd>(raw: &str, min: T) -> Option<T> {
    let value: T = raw.trim().parse().ok()?;
    (value >= min).then_some(value)
}

pub fn summarize_segments(segments: &[MessageSegment]) -> String {
    let mut parts = Vec::with_capacity(segments.len());
    for seg in segments {
        let piece = match seg {
            MessageSegment::Text { text } => text.clone(),
            MessageSegment::At { all: true, .. } => "@全体成员".into(),
            MessageSegment::At { uin: Some(u), .. } => format!("@{u}"),
            MessageSegment::At { .. } => "@成员".into(),
            MessageSegment::Reply { .. } => "[引用]".into(),
            MessageSegment::Image { is_gif: true, .. } => "[动图]".into(),
            MessageSegment::Image { .. } => "[图片]".into(),
            MessageSegment::File { file_name, .. } => format!("[文件:{file_name}]"),
            MessageSegment::Record { .. } => "[语音]".into(),
            MessageSegment::Forward { .. } => "[合并转发]".into(),
            MessageSegment::Face { id, .. } => format!("[表情:{id}]"),
            MessageSegment::MarketFace { summary, .. } => format!("[商城表情:{summary}]"),
            MessageSegment::Video { file_name, .. } => format!("[视频:{file_name}]"),
            MessageSegment::Json { .. } => "[卡片]".into(),
            MessageSegment::Notice { summary, .. } => format!("[提示:{summary}]"),
        };
        parts.push(piece);
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(
        conversation: ConversationId,
        peer_name: &str,
        sender_uin: u64,
        sender_name: &str,
    ) -> MessageView {
        MessageView {
            onebot_id: 1,
            native_msg_id: 1,
            conversation,
            peer_name: peer_name.into(),
            sender_uin: Some(sender_uin),
            sender_uid: String::new(),
            sender_name: sender_name.into(),
            sender_card: None,
            sender_role: None,
            msg_seq: None,
            temp_group_id: None,
            msg_time_ms: 0,
            segments: vec![],
            recalled: false,
        }
    }

    #[test]
    fn labels_conversations_and_senders_with_names() {
        let group = ConversationId::Group { group_id: 555 };
        assert_eq!(
            format_conversation_named(group, "测试群"),
            "群聊 测试群 (555)"
        );
        assert_eq!(format_conversation_named(group, " "), "群聊 555");
        let friend = ConversationId::Private { uin: 7 };
        assert_eq!(format_conversation_named(friend, "Bob"), "私聊 Bob (7)");
        assert_eq!(
            format_sender(Some(1), "Alice", Some("群名片")),
            "群名片 · Alice (1)"
        );
        assert_eq!(format_sender(Some(1), "Alice", Some("Alice")), "Alice (1)");
        assert_eq!(format_sender(Some(1), "", Some("群名片")), "群名片 (1)");
        assert_eq!(format_sender(Some(1), "", None), "1");
        assert_eq!(format_sender(None, "Alice", None), "Alice (QQ 号未解析)");
    }

    #[test]
    fn fills_missing_peer_names_from_page_and_group_list() {
        let (g1, g2) = (
            ConversationId::Group { group_id: 1 },
            ConversationId::Group { group_id: 2 },
        );
        let friend = ConversationId::Private { uin: 7 };
        let mut msgs = vec![
            msg(g1, "", 11, "b"),
            msg(g1, "新群名", 10, "a"),
            msg(g2, "", 12, "c"),
            msg(friend, "", 99, "me"),
            msg(friend, "", 7, "Bob"),
        ];
        let groups = HashMap::from([(1, "旧群名".to_string()), (2, "二群".to_string())]);
        fill_peer_names(&mut msgs, &groups);
        let names: Vec<&str> = msgs.iter().map(|m| m.peer_name.as_str()).collect();
        assert_eq!(names, ["新群名", "新群名", "二群", "Bob", "Bob"]);
    }
}
