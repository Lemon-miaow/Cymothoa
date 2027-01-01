use serde::{Deserialize, Serialize};

/// Wire format for OneBot v11 message payloads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageFormat {
    #[default]
    Array,
    String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmojiLikeItem {
    pub emoji_id: String,
    pub count: u32,
}

/// Strongly typed OneBot v11 notice events produced by the engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "notice", rename_all = "snake_case")]
pub enum NoticeEvent {
    GroupRecall {
        group_id: u64,
        user_id: u64,
        operator_id: u64,
        message_id: i32,
    },
    FriendRecall {
        user_id: u64,
        message_id: i32,
    },
    GroupIncrease {
        group_id: u64,
        user_id: u64,
        operator_id: u64,
        sub_type: String,
    },
    GroupDecrease {
        group_id: u64,
        user_id: u64,
        operator_id: u64,
        sub_type: String,
    },
    /// `user_id` 0 with `duration` -1 marks a whole-group mute.
    GroupBan {
        group_id: u64,
        user_id: u64,
        operator_id: u64,
        duration: i64,
        sub_type: String,
    },
    GroupAdmin {
        group_id: u64,
        user_id: u64,
        set: bool,
    },
    GroupUpload {
        group_id: u64,
        user_id: u64,
        file_id: String,
        file_name: String,
        file_size: u64,
        busid: i64,
    },
    GroupCard {
        group_id: u64,
        user_id: u64,
        card_new: String,
        card_old: String,
    },
    Essence {
        group_id: u64,
        sender_id: u64,
        operator_id: u64,
        message_id: i32,
        sub_type: String,
    },
    Poke {
        group_id: Option<u64>,
        user_id: u64,
        target_id: u64,
    },
    GroupEmojiLike {
        group_id: u64,
        user_id: u64,
        message_id: i32,
        likes: Vec<EmojiLikeItem>,
    },
    FriendAdd {
        user_id: u64,
    },
    InputStatus {
        user_id: u64,
        group_id: Option<u64>,
        status_text: String,
        event_type: i32,
    },
    /// `tag` names the cause; `message` is the text shown to people.
    BotOffline {
        user_id: u64,
        tag: String,
        message: String,
    },
}

/// Strongly typed OneBot v11 friend and group request events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "snake_case")]
pub enum RequestEvent {
    Friend {
        user_id: u64,
        comment: String,
        flag: String,
    },
    Group {
        group_id: u64,
        user_id: u64,
        comment: String,
        flag: String,
        sub_type: String,
    },
}
