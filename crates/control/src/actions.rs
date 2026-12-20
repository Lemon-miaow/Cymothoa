use serde::{Deserialize, Serialize};

use crate::types::ConversationId;

/// Extended messaging, history, reaction, poke, and OCR commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MessageAction {
    GetHistory {
        conversation: ConversationId,
        message_seq: Option<u64>,
        count: u32,
        reverse_order: bool,
    },
    MarkRead {
        conversation: ConversationId,
    },
    SetEmojiLike {
        onebot_id: i32,
        emoji_id: String,
        set: bool,
    },
    FetchEmojiLike {
        onebot_id: i32,
        emoji_id: String,
        #[serde(default)]
        emoji_type: Option<String>,
    },
    ForwardSingle {
        onebot_id: i32,
        dst: ConversationId,
    },
    SendPoke {
        group_id: Option<u64>,
        user_id: u64,
    },
    SetInputStatus {
        user_id: u64,
        event_type: u32,
    },
    OcrImage {
        path_or_url: String,
    },
}

/// Account, friend, profile, ticket, and cache maintenance commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AccountAction {
    GetStrangerInfo {
        user_id: u64,
    },
    SendLike {
        user_id: u64,
        times: u32,
    },
    DeleteFriend {
        user_id: u64,
        #[serde(default)]
        temp_block: bool,
        #[serde(default)]
        temp_both_del: bool,
    },
    SetFriendRemark {
        user_id: u64,
        remark: String,
    },
    GetFriendsWithCategory,
    SetSelfProfile {
        nickname: String,
        company: String,
        email: String,
        college: String,
        personal_note: String,
    },
    SetSelfAvatar {
        path_or_url: String,
    },
    GetCookies {
        domain: String,
    },
    GetCsrfToken {
        domain: String,
    },
    GetOnlineClients,
    CleanCache,
    SetLongNick {
        long_nick: String,
    },
}

/// Extended group information, essence, bulletin, and admin commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GroupExtAction {
    GetGroupInfo {
        group_id: u64,
    },
    SetWholeBan {
        group_id: u64,
        enable: bool,
    },
    SetAdmin {
        group_id: u64,
        user_id: u64,
        enable: bool,
    },
    Leave {
        group_id: u64,
        is_dismiss: bool,
    },
    SetRemark {
        group_id: u64,
        remark: String,
    },
    GetHonorInfo {
        group_id: u64,
        honor_type: String,
    },
    GetAtAllRemain {
        group_id: u64,
    },
    GetShutList {
        group_id: u64,
    },
    GetSystemMsg,
    GetEssenceList {
        group_id: u64,
    },
    SetEssence {
        onebot_id: i32,
    },
    DeleteEssence {
        onebot_id: i32,
    },
    GetNotice {
        group_id: u64,
    },
    SendNotice {
        group_id: u64,
        content: String,
        image: Option<String>,
        #[serde(default)]
        pinned: bool,
        #[serde(default = "confirm_required_default")]
        confirm_required: bool,
    },
    DeleteNotice {
        group_id: u64,
        notice_id: String,
    },
}

fn confirm_required_default() -> bool {
    true
}

/// Group file system management commands backed by RichMediaService.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FileAction {
    GetFsInfo {
        group_id: u64,
    },
    GetFiles {
        group_id: u64,
        folder_id: Option<String>,
        #[serde(default)]
        limit: Option<u32>,
    },
    CreateFolder {
        group_id: u64,
        name: String,
    },
    DeleteFolder {
        group_id: u64,
        folder_id: String,
    },
    RenameFolder {
        group_id: u64,
        folder_id: String,
        name: String,
    },
    DeleteFile {
        group_id: u64,
        file_id: String,
        busid: i32,
    },
    MoveFile {
        group_id: u64,
        file_id: String,
        parent_dir: String,
        target_dir: String,
    },
    RenameFile {
        group_id: u64,
        file_id: String,
        parent_dir: String,
        name: String,
    },
    TransFile {
        group_id: u64,
        file_id: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_notice_frames_default_to_unpinned_with_confirmation() {
        let old = r#"{"op":"send_notice","group_id":1,"content":"hi","image":null}"#;
        let parsed: GroupExtAction = serde_json::from_str(old).expect("old frame");
        assert_eq!(
            parsed,
            GroupExtAction::SendNotice {
                group_id: 1,
                content: "hi".into(),
                image: None,
                pinned: false,
                confirm_required: true,
            }
        );
    }
}
