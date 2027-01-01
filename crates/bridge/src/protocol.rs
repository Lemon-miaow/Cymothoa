use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Prefix byte requesting bootstrap JS delivery before NDJSON mode.
pub const BOOTSTRAP_REQUEST_BYTE: u8 = b'B';

/// Prefix byte starting an NDJSON session frame.
pub const SESSION_FIRST_BYTE: u8 = b'{';

/// Maximum allowed bytes for a single NDJSON frame in either direction.
pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

const MAX_BOOTSTRAP_BYTES: usize = 256 * 1024;

#[derive(Debug, Error)]
pub enum BridgeError {
    #[error("bootstrap payload exceeds 256 KiB limit ({0} bytes)")]
    ScriptTooLarge(usize),
    #[error("unexpected connection prefix byte: 0x{0:02x}")]
    UnexpectedFirstByte(u8),
    #[error("bridge session disconnected")]
    Disconnected,
    #[error("bridge RPC timed out")]
    Timeout,
    #[error("bridge RPC failed: {0}")]
    RpcFailed(String),
    #[error("{0}")]
    Unsupported(String),
    #[error("json codec error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatType {
    C2c,
    Group,
    Temp,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Peer {
    pub chat_type: ChatType,
    pub peer_uid: String,
    #[serde(default)]
    pub guild_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BridgeFrame {
    Event(BridgeEvent),
    Call { id: u64, call: RpcCall },
    Reply { id: u64, reply: RpcReply },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum BridgeEvent {
    Hello {
        protocol: u32,
    },
    LoginConnected {
        /// True until the host process sees its first sign-in, scan, or quick-login call.
        #[serde(default)]
        fresh: bool,
    },
    QrCode {
        url: String,
    },
    QrImage {
        png: String,
    },
    QrScanned,
    LoginReady {
        uin: String,
        uid: String,
    },
    SessionReady,
    /// The host dropped its kernel session while the account stays logged in.
    SessionLost,
    /// `tips` is empty when the host gives no reason.
    KickedOffline {
        tips: String,
    },
    LoginDisconnected,
    OnlineStatus {
        online: bool,
    },
    SelfStatus {
        status: i64,
    },
    RecvMsg {
        raw: Value,
    },
    MsgUpdate {
        raw: Value,
    },
    MsgRecall {
        raw: Value,
    },
    RichMediaComplete {
        raw: Value,
    },
    BuddyReq {
        raw: Value,
    },
    GroupNotify {
        raw: Value,
    },
    GroupMemberChange {
        raw: Value,
    },
    GroupDetailChange {
        raw: Value,
    },
    GroupEssenceChange {
        raw: Value,
    },
    GroupFileUpload {
        raw: Value,
    },
    SysMsg {
        raw: Value,
    },
    InputStatus {
        raw: Value,
    },
    /// Raised by the server when the active bridge session closes; never read from the wire.
    #[serde(skip)]
    Disconnected,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum RpcCall {
    GetLoginState,
    GetLoginList,
    RefreshQr,
    QuickLogin {
        uin: String,
    },
    SendMsg {
        peer: Peer,
        elements: Vec<Value>,
        wait_ms: u64,
    },
    RecallMsg {
        peer: Peer,
        msg_ids: Vec<String>,
    },
    GetMultiMsg {
        peer: Peer,
        root_msg_id: String,
        parent_msg_id: String,
    },
    MultiForward {
        src: Peer,
        dst: Peer,
        msg_ids: Vec<String>,
    },
    DownloadRichMedia {
        params: Value,
    },
    /// Reads up to `length` bytes of a file on the bridge's side, starting at `offset`.
    ReadFile {
        path: String,
        offset: u64,
        length: u64,
    },
    /// Appends base64 `data` at `offset` to a bridge-side upload; an empty `path` starts one.
    WriteFile {
        path: String,
        ext: String,
        offset: u64,
        data: String,
    },
    UidToUin {
        uids: Vec<String>,
    },
    UinToUid {
        uins: Vec<String>,
    },
    GetSelfInfo,
    GetFriends,
    GetGroups {
        #[serde(default)]
        force: bool,
    },
    GetGroupMembers {
        group_code: String,
        #[serde(default)]
        force: bool,
    },
    GroupAdmin {
        action: String,
        params: Value,
    },
    ServiceCall {
        service: String,
        fn_name: String,
        args: Vec<Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RpcReply {
    Ok {
        data: Value,
    },
    Err {
        message: String,
    },
    /// The host has no capability behind the call, so retrying cannot help.
    Unsupported {
        message: String,
    },
}

/// Encodes a length-prefixed payload expected by the C entry loader.
pub fn encode_bootstrap_frame(bytes: &[u8]) -> Result<Vec<u8>, BridgeError> {
    let len = u32::try_from(bytes.len()).map_err(|_| BridgeError::ScriptTooLarge(bytes.len()))?;
    if bytes.len() > MAX_BOOTSTRAP_BYTES {
        return Err(BridgeError::ScriptTooLarge(bytes.len()));
    }
    let mut out = Vec::with_capacity(4 + bytes.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bootstrap_frame_prefixes_little_endian_length() {
        let frame = encode_bootstrap_frame(b"(() => {})").expect("tiny script fits");
        assert_eq!(&frame[..4], &(10u32.to_le_bytes()));
        assert_eq!(&frame[4..], b"(() => {})");
    }

    #[test]
    fn bootstrap_frame_accepts_limit_and_rejects_one_byte_more() {
        let edge = vec![0u8; MAX_BOOTSTRAP_BYTES];
        assert!(encode_bootstrap_frame(&edge).is_ok());
        let huge = vec![0u8; MAX_BOOTSTRAP_BYTES + 1];
        let err = encode_bootstrap_frame(&huge).expect_err("oversized payload must fail");
        assert!(matches!(err, BridgeError::ScriptTooLarge(_)));
    }

    #[test]
    fn qr_image_event_uses_snake_case_tag() {
        let line = r#"{"kind":"event","event":"qr_image","png":"iVBORw0"}"#;
        let frame: BridgeFrame = serde_json::from_str(line).expect("qr_image frame");
        let expected = BridgeFrame::Event(BridgeEvent::QrImage {
            png: "iVBORw0".into(),
        });
        assert_eq!(frame, expected);
    }

    #[test]
    fn input_status_event_carries_raw_payload() {
        let line = r#"{"kind":"event","event":"input_status","raw":{"fromUin":"u_a"}}"#;
        let frame: BridgeFrame = serde_json::from_str(line).expect("input_status frame");
        let expected = BridgeFrame::Event(BridgeEvent::InputStatus {
            raw: serde_json::json!({ "fromUin": "u_a" }),
        });
        assert_eq!(frame, expected);
    }

    #[test]
    fn presence_events_parse_from_host_lines() {
        let parse = |line: &str| serde_json::from_str::<BridgeFrame>(line).expect("frame");
        assert_eq!(
            parse(r#"{"kind":"event","event":"login_disconnected"}"#),
            BridgeFrame::Event(BridgeEvent::LoginDisconnected)
        );
        assert_eq!(
            parse(r#"{"kind":"event","event":"online_status","online":false}"#),
            BridgeFrame::Event(BridgeEvent::OnlineStatus { online: false })
        );
        assert_eq!(
            parse(r#"{"kind":"event","event":"self_status","status":20}"#),
            BridgeFrame::Event(BridgeEvent::SelfStatus { status: 20 })
        );
    }

    #[test]
    fn a_login_page_counts_as_used_unless_the_bridge_says_it_is_fresh() {
        for (fields, fresh) in [
            ("", false),
            (r#","fresh":false"#, false),
            (r#","fresh":true"#, true),
        ] {
            let line = format!(r#"{{"kind":"event","event":"login_connected"{fields}}}"#);
            let frame: BridgeFrame = serde_json::from_str(&line).expect("login_connected frame");
            let expected = BridgeFrame::Event(BridgeEvent::LoginConnected { fresh });
            assert_eq!(frame, expected);
        }
    }

    #[test]
    fn bridge_frame_round_trips_ndjson() {
        let frame = BridgeFrame::Call {
            id: 7,
            call: RpcCall::GetMultiMsg {
                peer: Peer {
                    chat_type: ChatType::Group,
                    peer_uid: "123456789".into(),
                    guild_id: String::new(),
                },
                root_msg_id: "100".into(),
                parent_msg_id: "200".into(),
            },
        };
        let encoded = serde_json::to_string(&frame).expect("serialize frame");
        let decoded: BridgeFrame = serde_json::from_str(&encoded).expect("deserialize frame");
        assert_eq!(decoded, frame);
    }

    #[test]
    fn file_transfer_calls_use_the_bridge_method_names() {
        let read = serde_json::to_value(RpcCall::ReadFile {
            path: "/d/a.jpg".into(),
            offset: 4,
            length: 8,
        })
        .expect("serialize read");
        assert_eq!(
            read,
            serde_json::json!({"method": "read_file", "path": "/d/a.jpg", "offset": 4, "length": 8})
        );
        let write = serde_json::to_value(RpcCall::WriteFile {
            path: String::new(),
            ext: "png".into(),
            offset: 0,
            data: "AA==".into(),
        })
        .expect("serialize write");
        assert_eq!(
            write,
            serde_json::json!({"method": "write_file", "path": "", "ext": "png", "offset": 0, "data": "AA=="})
        );
    }

    #[test]
    fn group_member_force_defaults_off() {
        let call: RpcCall =
            serde_json::from_str(r#"{"method":"get_group_members","group_code":"1"}"#)
                .expect("deserialize call");
        assert_eq!(
            call,
            RpcCall::GetGroupMembers {
                group_code: "1".into(),
                force: false
            }
        );
        let forced = serde_json::to_value(RpcCall::GetGroupMembers {
            group_code: "1".into(),
            force: true,
        })
        .expect("serialize call");
        assert_eq!(
            forced,
            serde_json::json!({"method": "get_group_members", "group_code": "1", "force": true})
        );
    }

    #[test]
    fn unsupported_reply_has_its_own_status() {
        let line =
            r#"{"kind":"reply","id":3,"reply":{"status":"unsupported","message":"send_like"}}"#;
        let frame: BridgeFrame = serde_json::from_str(line).expect("deserialize frame");
        let expected = BridgeFrame::Reply {
            id: 3,
            reply: RpcReply::Unsupported {
                message: "send_like".into(),
            },
        };
        assert_eq!(frame, expected);
    }
}
