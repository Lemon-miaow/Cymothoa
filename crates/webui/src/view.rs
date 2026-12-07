use control::{AlertSeverity, ConversationId, MessageSegment, OutboxStatus};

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
    Ready,
}

pub fn session_phase(connected: bool, session_ready: bool) -> SessionPhase {
    match (connected, session_ready) {
        (true, true) => SessionPhase::Ready,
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
