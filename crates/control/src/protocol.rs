use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::actions::{AccountAction, FileAction, GroupExtAction, MessageAction};
use crate::events::{NoticeEvent, RequestEvent};
use crate::extra_actions::{
    AlbumAction, ChatToolAction, GroupSettingAction, SocialAction, StreamAction, TransferAction,
};
use crate::types::{
    AlertView, ConversationId, EngineStatusView, ForwardNode, ForwardNodeView, FriendInfo,
    GroupInfo, GroupMemberInfo, LoginAccount, LoginStateView, MediaView, MessageOrder, MessageView,
    OutSegment, OutboxConfig, OutboxView, RecentContactView,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArgument,
    NotFound,
    NotReady,
    BridgeFailed,
    HostRejected,
    LimitExceeded,
    Internal,
    Unsupported,
}

#[derive(Debug, Error)]
pub enum ControlError {
    #[error("control request timed out")]
    Timeout,
    #[error("control socket disconnected")]
    Disconnected,
    #[error("unexpected frame on control socket")]
    UnexpectedFrame,
    #[error("control frame exceeds maximum line length ({0} bytes)")]
    LineTooLong(usize),
    #[error("remote error ({code:?}): {message}")]
    Remote { code: ErrorCode, message: String },
    #[error("json codec error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum GroupAdminAction {
    Ban {
        group_id: u64,
        user_id: u64,
        duration_sec: u32,
    },
    Kick {
        group_id: u64,
        user_id: u64,
        reject_add_request: bool,
    },
    SetCard {
        group_id: u64,
        user_id: u64,
        card: String,
    },
    SetName {
        group_id: u64,
        group_name: String,
    },
    ApproveGroupAdd {
        flag: String,
        sub_type: String,
        approve: bool,
        reason: String,
    },
    ApproveFriendAdd {
        flag: String,
        approve: bool,
        remark: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlRequest {
    pub id: u64,
    pub command: ControlCommand,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlCommand {
    GetStatus,
    GetLoginState,
    GetLoginList,
    RefreshQr,
    QuickLogin {
        uin: String,
    },
    GetMessages {
        conversation: Option<ConversationId>,
        after_onebot_id: Option<i32>,
        #[serde(default)]
        before_onebot_id: Option<i32>,
        #[serde(default)]
        order: MessageOrder,
        limit: usize,
    },
    GetMessage {
        onebot_id: i32,
    },
    GetForwardMsg {
        id: String,
    },
    SendMessage {
        conversation: ConversationId,
        segments: Vec<OutSegment>,
        #[serde(default)]
        temp_group_id: Option<u64>,
    },
    SendForwardMessage {
        conversation: ConversationId,
        nodes: Vec<ForwardNode>,
        #[serde(default)]
        temp_group_id: Option<u64>,
    },
    RecallMessage {
        onebot_id: i32,
    },
    GetMedia {
        native_msg_id: u64,
        element_id: String,
    },
    GetMediaByFile {
        file_key: String,
        #[serde(default)]
        out_format: Option<String>,
    },
    UploadFile {
        conversation: ConversationId,
        path_or_url: String,
        name: String,
        #[serde(default)]
        folder: Option<String>,
        #[serde(default)]
        temp_group_id: Option<u64>,
    },
    GetFriends,
    GetGroups {
        #[serde(default)]
        no_cache: bool,
    },
    GetGroupMembers {
        group_id: u64,
        #[serde(default)]
        no_cache: bool,
    },
    GroupAdmin(GroupAdminAction),
    MessageExt(MessageAction),
    Account(AccountAction),
    GroupExt(GroupExtAction),
    File(FileAction),
    Social(SocialAction),
    ChatTool(ChatToolAction),
    GroupSetting(GroupSettingAction),
    Album(AlbumAction),
    Transfer(TransferAction),
    Stream(StreamAction),
    GetOutbox {
        limit: usize,
    },
    UpdateOutboxConfig {
        config: OutboxConfig,
    },
    GetAlerts {
        include_acked: bool,
    },
    AckAlert {
        alert_id: u64,
    },
    RestartEngine,
    SubscribeEvents {
        after_onebot_id: Option<i32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "data_kind", rename_all = "snake_case")]
pub enum ControlData {
    Ack,
    Status(EngineStatusView),
    LoginState(Box<LoginStateView>),
    LoginList {
        accounts: Vec<LoginAccount>,
    },
    Message(Box<MessageView>),
    Messages {
        messages: Vec<MessageView>,
    },
    /// Nodes of one forward card; `onebot_id` is the stored message that carries the card.
    ForwardMessages {
        onebot_id: i32,
        nodes: Vec<ForwardNodeView>,
    },
    Sent {
        job_id: u64,
        onebot_id: Option<i32>,
    },
    Media(Box<MediaView>),
    Friends {
        friends: Vec<FriendInfo>,
    },
    Groups {
        groups: Vec<GroupInfo>,
    },
    GroupMembers {
        members: Vec<GroupMemberInfo>,
    },
    Outbox {
        jobs: Vec<OutboxView>,
    },
    Alerts {
        alerts: Vec<AlertView>,
    },
    RecentContacts {
        contacts: Vec<RecentContactView>,
    },
    Json {
        value: serde_json::Value,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ControlReply {
    Ok(ControlData),
    Err { code: ErrorCode, message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ControlEvent {
    Message(MessageView),
    Recall {
        onebot_id: i32,
        native_msg_id: u64,
        conversation: ConversationId,
    },
    LoginChanged(LoginStateView),
    StatusChanged(EngineStatusView),
    Alert(AlertView),
    Notice(NoticeEvent),
    Request(RequestEvent),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlFrame {
    Reply { id: u64, reply: ControlReply },
    Event(ControlEvent),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_request_and_reply_round_trip() {
        let req = ControlRequest {
            id: 42,
            command: ControlCommand::SendMessage {
                conversation: ConversationId::Group { group_id: 123456 },
                segments: vec![OutSegment::Text {
                    text: "hello".into(),
                }],
                temp_group_id: None,
            },
        };
        let raw = serde_json::to_string(&req).expect("serialize request");
        let parsed: ControlRequest = serde_json::from_str(&raw).expect("deserialize request");
        assert_eq!(parsed, req);

        let reply = ControlFrame::Reply {
            id: 42,
            reply: ControlReply::Ok(ControlData::Sent {
                job_id: 9,
                onebot_id: Some(101),
            }),
        };
        let raw_reply = serde_json::to_string(&reply).expect("serialize reply");
        let parsed_reply: ControlFrame =
            serde_json::from_str(&raw_reply).expect("deserialize reply");
        assert_eq!(parsed_reply, reply);

        for sample in [
            serde_json::json!("req_id_string"),
            serde_json::json!([1, 2, 3]),
            serde_json::json!({ "status": 0, "data_kind": "collision" }),
            serde_json::Value::Null,
        ] {
            let frame = ControlFrame::Reply {
                id: 7,
                reply: ControlReply::Ok(ControlData::Json {
                    value: sample.clone(),
                }),
            };
            let encoded = serde_json::to_string(&frame).expect("serialize json reply");
            let decoded: ControlFrame = serde_json::from_str(&encoded).expect("decode json reply");
            assert_eq!(decoded, frame);
        }
    }

    #[test]
    fn member_requests_and_records_from_older_peers_still_decode() {
        let cmd: ControlCommand =
            serde_json::from_str(r#"{"cmd":"get_group_members","group_id":1}"#).expect("command");
        assert_eq!(
            cmd,
            ControlCommand::GetGroupMembers {
                group_id: 1,
                no_cache: false
            }
        );
        let old = r#"{"group_id":1,"uin":2,"uid":"u","nickname":"n","card":"c","role":"admin"}"#;
        let member: GroupMemberInfo = serde_json::from_str(old).expect("member");
        assert_eq!((member.uin, member.role.as_str()), (2, "admin"));
        assert_eq!(
            (member.level, member.join_time, member.is_robot),
            (0, 0, false)
        );
    }
}
