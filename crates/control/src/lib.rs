//! Shared domain types, configuration, and engine control socket protocol.

mod actions;
mod client;
mod config;
mod events;
mod extra_actions;
mod logs;
mod protocol;
mod secrets;
mod source;
mod types;

pub use actions::{AccountAction, FileAction, GroupExtAction, MessageAction};
pub use bridge::{ChatType, Peer};
pub use client::{ControlClient, ControlEventStream, MAX_CONTROL_LINE_BYTES, read_bounded_line};
pub use config::{
    AdapterConfig, AdapterKind, AdapterRuntimeStatus, CymothoaConfig, HostConfig, HostKind,
    LoaderConfig, MediaConfig, OneBotConfig, StorageConfig, WATCH_CLIENT_SIGNER_SHA256,
    WatchConfig, WebUiConfig, WsRole, is_foreign_fetch_site, is_loopback_host,
};
pub use events::{EmojiLikeItem, MessageFormat, NoticeEvent, RequestEvent};
pub use extra_actions::{
    AlbumAction, AlbumTarget, ChatToolAction, FlashFilePick, GroupSettingAction, InvitePolicy,
    ManagementChange, ShareTarget, SocialAction, StreamAction, TransferAction, UploadSpec,
};
pub use logs::LogRing;
pub use protocol::{
    ControlCommand, ControlData, ControlError, ControlEvent, ControlFrame, ControlReply,
    ControlRequest, ErrorCode, GroupAdminAction,
};
pub use secrets::{GeneratedSecrets, fill_listener_tokens};
pub use source::{allows_any_source, is_source_allowed, local_network_sources};
pub use types::{
    AccountInfo, AlertSeverity, AlertView, ConversationId, ConversationRecord, EngineStatusView,
    ForwardNode, ForwardNodeView, FriendInfo, GroupInfo, GroupMemberInfo, IdentityStatus,
    LoginAccount, LoginStateView, MediaView, MessageOrder, MessageSegment, MessageView, NoticeKind,
    OutSegment, OutboxConfig, OutboxStatus, OutboxView, RecentContactView,
};

/// Version shown to users: the release tag CI builds from, else the workspace placeholder.
pub const VERSION: &str = match option_env!("CYMOTHOA_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
