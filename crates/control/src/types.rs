use bridge::{ChatType, Peer};
use serde::{Deserialize, Serialize};

use crate::extra_actions::ShareTarget;

/// Deterministic conversation identifier keyed by real group ID or friend UIN.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConversationId {
    Private { uin: u64 },
    Group { group_id: u64 },
}

impl ConversationId {
    pub fn key(self) -> String {
        match self {
            Self::Private { uin } => format!("c2c:{uin}"),
            Self::Group { group_id } => format!("group:{group_id}"),
        }
    }

    pub fn chat_type(self) -> ChatType {
        match self {
            Self::Private { .. } => ChatType::C2c,
            Self::Group { .. } => ChatType::Group,
        }
    }

    pub fn to_peer(self, peer_uid: String) -> Peer {
        Peer {
            chat_type: self.chat_type(),
            peer_uid,
            guild_id: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityStatus {
    Resolved(u64),
    Pending,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageOrder {
    #[default]
    Forward,
    Recent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    Recall,
    Poke,
    GroupIncrease,
    GroupDecrease,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "seg", rename_all = "snake_case")]
pub enum MessageSegment {
    Text {
        text: String,
    },
    At {
        uin: Option<u64>,
        uid: Option<String>,
        all: bool,
    },
    Reply {
        native_msg_id: u64,
        onebot_id: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seq: Option<u64>,
    },
    Image {
        element_id: String,
        file_name: String,
        path: Option<String>,
        md5: Option<String>,
        size: u64,
        is_gif: bool,
        #[serde(default)]
        summary: Option<String>,
        #[serde(default)]
        sub_type: Option<u32>,
    },
    File {
        element_id: String,
        file_name: String,
        path: Option<String>,
        md5: Option<String>,
        size: u64,
        #[serde(default)]
        file_id: Option<String>,
    },
    Record {
        element_id: String,
        file_name: String,
        path: Option<String>,
        #[serde(default)]
        size: u64,
        duration_sec: u32,
    },
    Forward {
        res_id: String,
        root_msg_id: u64,
        summary: Vec<String>,
        /// Card nodes pulled from the host; `None` means the card was never expanded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nodes: Option<Vec<ForwardNodeView>>,
    },
    Face {
        id: u32,
        #[serde(default)]
        face_type: u32,
        #[serde(default)]
        text: Option<String>,
        /// The rolled value of a dice or rock-paper-scissors face.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_id: Option<String>,
    },
    MarketFace {
        package_id: u32,
        emoji_id: String,
        key: String,
        summary: String,
    },
    Video {
        element_id: String,
        file_name: String,
        path: Option<String>,
        size: u64,
        duration_sec: u32,
    },
    Json {
        data: String,
    },
    Notice {
        kind: NoticeKind,
        summary: String,
    },
}

impl MessageSegment {
    /// The image's file name if in the host's `<md5>.<ext>` form, the only sender-given name safe as a key.
    pub fn md5_image_name(&self) -> Option<&str> {
        let Self::Image {
            file_name,
            md5: Some(md5),
            ..
        } = self
        else {
            return None;
        };
        let (stem, ext) = file_name.rsplit_once('.')?;
        let hex_md5 = md5.len() == 32 && md5.bytes().all(|b| b.is_ascii_hexdigit());
        let plain_ext = !ext.is_empty() && ext.bytes().all(|b| b.is_ascii_alphanumeric());
        (hex_md5 && plain_ext && stem.eq_ignore_ascii_case(md5)).then_some(file_name.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "seg", rename_all = "snake_case")]
pub enum OutSegment {
    Text {
        text: String,
    },
    At {
        uin: Option<u64>,
        all: bool,
    },
    Reply {
        message_id: i32,
    },
    Face {
        id: u32,
    },
    Image {
        path_or_url: String,
        #[serde(default)]
        summary: Option<String>,
        #[serde(default)]
        sub_type: Option<u32>,
    },
    File {
        path: String,
        name: Option<String>,
    },
    Record {
        path_or_url: String,
    },
    Video {
        path_or_url: String,
    },
    Json {
        data: String,
    },
    MarketFace {
        package_id: u32,
        emoji_id: String,
        key: String,
        summary: Option<String>,
    },
    Dice,
    Rps,
    Contact {
        target: ShareTarget,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "node", rename_all = "snake_case")]
pub enum ForwardNode {
    Existing { message_id: i32 },
    Custom { content: Vec<OutSegment> },
    Nested { nodes: Vec<ForwardNode> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardNodeView {
    #[serde(default)]
    pub native_msg_id: u64,
    pub sender_uin: Option<u64>,
    pub sender_name: String,
    pub msg_time_ms: i64,
    pub segments: Vec<MessageSegment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageView {
    pub onebot_id: i32,
    pub native_msg_id: u64,
    pub conversation: ConversationId,
    /// Group name for group chats, the peer's name otherwise; empty when the host sent none.
    #[serde(default)]
    pub peer_name: String,
    pub sender_uin: Option<u64>,
    pub sender_uid: String,
    /// QQ nickname; the group card lives in `sender_card`.
    pub sender_name: String,
    #[serde(default)]
    pub sender_card: Option<String>,
    #[serde(default)]
    pub sender_role: Option<String>,
    #[serde(default)]
    pub msg_seq: Option<u64>,
    #[serde(default)]
    pub temp_group_id: Option<u64>,
    pub msg_time_ms: i64,
    pub segments: Vec<MessageSegment>,
    pub recalled: bool,
}

/// One entry of the host's recent chat list; `latest` is absent when its last message could not be fetched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentContactView {
    pub latest: Option<MessageView>,
    pub peer_uin: String,
    pub peer_name: String,
    pub remark: String,
    pub chat_type: u32,
    pub msg_id: String,
    pub msg_time: String,
    pub send_nick_name: String,
    pub send_member_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationRecord {
    pub id: ConversationId,
    pub peer_uid: String,
    pub title: String,
    pub last_msg_time_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    pub uin: u64,
    pub uid: String,
    pub nickname: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginAccount {
    pub uin: String,
    pub nickname: String,
    pub quick_login: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoginStateView {
    pub connected: bool,
    pub session_ready: bool,
    pub qr_url: Option<String>,
    #[serde(default)]
    pub qr_png: Option<String>,
    pub scanned: bool,
    pub uin: Option<u64>,
    pub uid: Option<String>,
    #[serde(default)]
    pub nickname: String,
    /// Why the account counts as offline; cleared once it is back.
    pub offline_tips: Option<String>,
}

impl LoginStateView {
    pub fn online(&self) -> bool {
        self.session_ready && self.offline_tips.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FriendInfo {
    pub uin: u64,
    pub uid: String,
    pub nickname: String,
    pub remark: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupInfo {
    pub group_id: u64,
    pub group_name: String,
    #[serde(default)]
    pub remark: String,
    #[serde(default)]
    pub all_shut: bool,
    pub member_count: u32,
    pub max_member_count: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupMemberInfo {
    pub group_id: u64,
    pub uin: u64,
    pub uid: String,
    pub nickname: String,
    pub card: String,
    pub role: String,
    #[serde(default)]
    pub join_time: u64,
    #[serde(default)]
    pub last_sent_time: u64,
    #[serde(default)]
    pub level: u32,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub title_expire_time: u64,
    #[serde(default)]
    pub shut_up_timestamp: u64,
    #[serde(default)]
    pub is_robot: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaView {
    pub native_msg_id: u64,
    pub element_id: String,
    pub file_name: String,
    pub local_path: String,
    pub size: u64,
    pub sha256: Option<String>,
    pub md5: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxStatus {
    Queued,
    Sending,
    Sent,
    Failed,
    Unknown,
}

impl OutboxStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Sent | Self::Failed | Self::Unknown)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutboxConfig {
    pub min_interval_ms: u64,
    pub max_queue_len: usize,
    pub send_timeout_ms: u64,
}

impl Default for OutboxConfig {
    fn default() -> Self {
        Self {
            min_interval_ms: 800,
            max_queue_len: 128,
            send_timeout_ms: 15_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxView {
    pub job_id: u64,
    pub conversation: ConversationId,
    pub status: OutboxStatus,
    pub created_ms: i64,
    pub updated_ms: i64,
    pub native_msg_id: Option<u64>,
    pub onebot_id: Option<i32>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertSeverity {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertView {
    pub alert_id: u64,
    pub key: String,
    pub severity: AlertSeverity,
    pub message: String,
    pub created_ms: i64,
    pub acked: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineStatusView {
    pub bridge_connected: bool,
    pub session_ready: bool,
    #[serde(default)]
    pub online: bool,
    pub self_uin: Option<u64>,
    pub self_uid: Option<String>,
    pub message_count: u64,
    pub pending_outbox: usize,
    pub unacked_alerts: usize,
    pub dropped_unresolved: u64,
}

#[cfg(test)]
mod tests {
    use super::MessageSegment;

    fn image(file_name: &str, md5: Option<&str>) -> MessageSegment {
        MessageSegment::Image {
            element_id: "e1".into(),
            file_name: file_name.into(),
            path: None,
            md5: md5.map(str::to_owned),
            size: 0,
            is_gif: false,
            summary: None,
            sub_type: None,
        }
    }

    #[test]
    fn only_host_md5_image_names_are_stable_keys() {
        let md5 = "0123456789abcdef0123456789ABCDEF";
        let named = |name: &str| image(name, Some(md5)).md5_image_name().map(str::to_owned);
        assert_eq!(
            named(&format!("{md5}.jpg")).as_deref(),
            Some(&*format!("{md5}.jpg"))
        );
        let lower = format!("{}.png", md5.to_ascii_lowercase());
        assert_eq!(named(&lower), Some(lower.clone()));
        for bad in [
            "plain.jpg",
            &format!("{md5}.j/g"),
            &format!("../{md5}.jpg"),
            md5,
        ] {
            assert_eq!(named(bad), None, "{bad}");
        }
        assert_eq!(image("abc.jpg", Some("abc")).md5_image_name(), None);
        assert_eq!(image(&format!("{md5}.jpg"), None).md5_image_name(), None);
    }
}
