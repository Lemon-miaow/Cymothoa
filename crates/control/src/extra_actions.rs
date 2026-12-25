use serde::{Deserialize, Serialize};

use crate::types::ConversationId;

/// Profile likes, presence, tickets, contact cards, and collections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SocialAction {
    GetProfileLike {
        user_id: Option<u64>,
        start: u32,
        count: u32,
    },
    GetDoubtFriendRequests {
        count: u32,
    },
    ApproveDoubtFriend {
        uid: String,
    },
    GetRobotUinRange,
    SetOnlineStatus {
        status: u32,
        ext_status: u32,
        battery_status: u32,
    },
    SetCustomStatus {
        face_id: String,
        face_type: String,
        wording: String,
    },
    GetClientKey,
    TranslateEnToZh {
        words: Vec<String>,
    },
    ShareContact {
        target: ShareTarget,
    },
    CreateCollection {
        raw_data: String,
        brief: String,
    },
    GetCollections {
        category: i64,
        count: u32,
    },
}

/// Whose recommendation card `ShareContact` asks the host for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ShareTarget {
    User { user_id: u64, phone: String },
    Group { group_id: u64 },
}

/// Message-side tools: read state, bot buttons, reactions, voice text, recent chats, and saved stickers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ChatToolAction {
    MarkAllRead,
    ClickInlineButton {
        group_id: u64,
        bot_appid: String,
        button_id: String,
        callback_data: String,
        msg_seq: String,
    },
    GetEmojiLikes {
        onebot_id: i32,
        emoji_id: String,
        emoji_type: Option<String>,
        count: u32,
    },
    FetchPttText {
        onebot_id: i32,
    },
    GetRecentContacts {
        count: u32,
    },
    FetchCustomFaces {
        count: u32,
    },
    AddCustomFace {
        path_or_url: String,
        emoji_id: String,
        package_id: u32,
        file_name: Option<String>,
        is_mark_face: bool,
        is_origin: bool,
    },
    DeleteCustomFaces {
        ids: Vec<String>,
    },
    SetCustomFaceDesc {
        emoji_id: i64,
        res_id: String,
        md5: String,
        desc: String,
    },
}

/// Group settings beyond the basic admin commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GroupSettingAction {
    GetDetailInfo {
        group_id: u64,
    },
    KickMembers {
        group_id: u64,
        user_ids: Vec<u64>,
        reject_add_request: bool,
    },
    SetPortrait {
        group_id: u64,
        file: String,
    },
    SetAddOption {
        group_id: u64,
        add_type: u32,
        question: String,
        answer: String,
    },
    SetSearch {
        group_id: u64,
        no_code_finger_open: Option<u32>,
        no_finger_open: Option<u32>,
    },
    SetRobotAddOption {
        group_id: u64,
        member_switch: Option<u32>,
        member_examine: Option<u32>,
    },
    SetManagement {
        group_id: u64,
        change: ManagementChange,
    },
    GetShareLink {
        group_id: u64,
        short_url: bool,
        src_id: u32,
        additional_param: String,
    },
}

/// One of the member-management switches the host keeps in the group's privilege flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ManagementChange {
    MemberInvite {
        policy: InvitePolicy,
    },
    NewMemberHistory {
        visible: bool,
    },
    MemberPermissions {
        upload_album: Option<bool>,
        temporary_session: Option<bool>,
        create_group: Option<bool>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvitePolicy {
    Disabled,
    RequireApproval,
    NoApproval,
    NoApprovalUnder100,
}

/// Group album browsing, likes, comments, and deletion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AlbumAction {
    List {
        group_id: u64,
        attach_info: String,
    },
    MediaList {
        group_id: u64,
        album_id: String,
        attach_info: String,
    },
    Like {
        group_id: u64,
        album_id: String,
        batch_id: String,
        lloc: Option<String>,
        like: bool,
    },
    DeleteMedia {
        group_id: u64,
        album_id: String,
        lloc: String,
    },
    Comment {
        group_id: u64,
        album_id: String,
        target: AlbumTarget,
        content: String,
    },
}

/// Flash transfer file sets and peer-to-peer online files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum TransferAction {
    CreateFlashTask {
        files: Vec<String>,
        name: String,
        thumb: Option<String>,
        validity_secs: u64,
    },
    FlashFileList {
        fileset_id: String,
    },
    FlashFilesetInfo {
        fileset_id: String,
    },
    FlashShareLink {
        fileset_id: String,
    },
    FlashFilesetId {
        share_code: String,
    },
    SendFlash {
        fileset_id: String,
        target: ConversationId,
    },
    FlashFileUrl {
        fileset_id: String,
        pick: FlashFilePick,
    },
    DownloadFlash {
        fileset_id: String,
    },
    OnlineFiles {
        user_id: u64,
    },
    SendOnlineFile {
        user_id: u64,
        file: String,
        name: String,
    },
    SendOnlineFolder {
        user_id: u64,
        folder: String,
        name: String,
    },
    CancelOnlineFile {
        user_id: u64,
        msg_id: String,
    },
    AnswerOnlineFile {
        user_id: u64,
        msg_id: String,
        element_id: String,
        accept: bool,
    },
}

/// Chunked uploads from clients that share no files with the engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum StreamAction {
    Open {
        stream_id: String,
        spec: UploadSpec,
    },
    Chunk {
        stream_id: String,
        spec: UploadSpec,
        index: u32,
        base64: String,
    },
    Complete {
        stream_id: String,
    },
    Status {
        stream_id: String,
    },
    Reset {
        stream_id: String,
    },
    CleanAll,
}

/// Declared shape of an upload; only the call that opens the stream needs `total_chunks`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadSpec {
    pub total_chunks: Option<u32>,
    pub file_size: Option<u64>,
    pub sha256: Option<String>,
    pub file_name: Option<String>,
    pub retention_ms: Option<u64>,
}

/// Which file of a flash file set to link, by name or by position in its listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum FlashFilePick {
    Name { name: String },
    Index { index: u32 },
}

/// A single photo, or a whole upload batch when only the batch is known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AlbumTarget {
    Media { lloc: String, batch_id: String },
    Batch { batch_id: String },
}
