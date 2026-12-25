use std::time::Duration;

use bridge::{BridgeHandle, ChatType, Peer, RpcCall};
use control::{ConversationId, MessageView};
use serde_json::{Value, json};

use crate::decode::DecodedMessage;
use crate::error::EngineError;
use crate::ext_commands::{ExtCtx, call_svc, value_u64};
use crate::ext_normalize::parse_group_members;
use crate::host_result::host_rejection;
use crate::identity::resolve_uin_to_uid;
use crate::store::EngineStore;

const MEMBER_LIST_TIMEOUT: Duration = Duration::from_secs(15);

/// Private targets that are not friends resolve to a temp session when a source group is known.
pub(crate) async fn conversation_peer(
    store: &EngineStore,
    bridge: &BridgeHandle,
    conversation: ConversationId,
    temp_group_id: Option<u64>,
) -> Option<Peer> {
    let uin = match conversation {
        ConversationId::Group { group_id } => {
            return Some(conversation.to_peer(group_id.to_string()));
        }
        ConversationId::Private { uin } => uin,
    };
    let uid = resolve_uin_to_uid(store, bridge, uin).await?;
    if !is_stranger(bridge, &uid).await {
        return Some(conversation.to_peer(uid));
    }
    let source_group = match temp_group_id {
        Some(group_id) => Some(group_id),
        None => temp_chat_group(bridge, &uid).await,
    };
    Some(match source_group {
        Some(group_id) => temp_peer(uid, group_id),
        None => conversation.to_peer(uid),
    })
}

pub(crate) async fn message_peer(
    store: &EngineStore,
    bridge: &BridgeHandle,
    msg: &MessageView,
) -> Option<Peer> {
    let (ConversationId::Private { uin }, Some(group_id)) = (msg.conversation, msg.temp_group_id)
    else {
        return conversation_peer(store, bridge, msg.conversation, None).await;
    };
    let uid = resolve_uin_to_uid(store, bridge, uin).await?;
    Some(temp_peer(uid, group_id))
}

/// Peer named by the host record itself, so inbound messages cost no lookup.
pub(crate) fn record_peer(record: &DecodedMessage) -> Peer {
    let source_group = record.temp_group_id.map(|group_id| group_id.to_string());
    Peer {
        chat_type: record.chat_type,
        peer_uid: record.peer_uid.clone(),
        guild_id: source_group.unwrap_or_default(),
    }
}

/// Resolves a send target and prepares its temp session when it needs one.
pub(crate) async fn open_send_peer(
    ctx: &ExtCtx<'_>,
    conversation: ConversationId,
    temp_group_id: Option<u64>,
) -> Result<Peer, EngineError> {
    let peer = conversation_peer(ctx.store, ctx.bridge, conversation, temp_group_id)
        .await
        .ok_or_else(|| EngineError::NotReady("target peer unresolved".into()))?;
    if peer.chat_type == ChatType::Temp {
        prepare_temp_chat(ctx, &peer).await?;
    }
    Ok(peer)
}

pub(crate) fn peer_json(peer: &Peer) -> Value {
    json!({
        "chatType": host_chat_type(peer.chat_type),
        "peerUid": peer.peer_uid,
        "guildId": peer.guild_id,
    })
}

fn host_chat_type(chat_type: ChatType) -> u32 {
    match chat_type {
        ChatType::C2c => 1,
        ChatType::Group => 2,
        ChatType::Temp => 100,
    }
}

fn temp_peer(peer_uid: String, group_id: u64) -> Peer {
    Peer {
        chat_type: ChatType::Temp,
        peer_uid,
        guild_id: group_id.to_string(),
    }
}

async fn is_stranger(bridge: &BridgeHandle, uid: &str) -> bool {
    let reply = call_svc(bridge, "buddy", "isBuddy", vec![json!(uid)]).await;
    matches!(reply, Ok(Value::Bool(false)))
}

async fn temp_chat_group(bridge: &BridgeHandle, uid: &str) -> Option<u64> {
    let args = vec![json!(host_chat_type(ChatType::Temp)), json!(uid)];
    let reply = call_svc(bridge, "msg", "getTempChatInfo", args)
        .await
        .ok()?;
    let group_code = reply.get("tmpChatInfo")?.get("groupCode")?;
    value_u64(group_code).filter(|&group_id| group_id > 0)
}

async fn prepare_temp_chat(ctx: &ExtCtx<'_>, peer: &Peer) -> Result<(), EngineError> {
    let self_uid = ctx
        .self_uid
        .ok_or_else(|| EngineError::NotReady("self uid unavailable".into()))?;
    let Some(nickname) = member_nickname(ctx.bridge, peer).await? else {
        return Ok(());
    };
    let session = json!({
        "chatType": host_chat_type(peer.chat_type),
        "peerUid": peer.peer_uid,
        "peerNickname": nickname,
        "fromGroupCode": peer.guild_id,
        "sig": "",
        "selfPhone": "",
        "selfUid": self_uid,
        "gameSession": {
            "nickname": "",
            "gameAppId": "",
            "selfTinyId": "",
            "peerRoleId": "",
            "peerOpenId": "",
        },
    });
    let reply = call_svc(ctx.bridge, "msg", "prepareTempChat", vec![session]).await?;
    match host_rejection(&reply) {
        Some(reason) => Err(EngineError::HostRejected(reason)),
        None => Ok(()),
    }
}

async fn member_nickname(
    bridge: &BridgeHandle,
    peer: &Peer,
) -> Result<Option<String>, EngineError> {
    let call = RpcCall::GetGroupMembers {
        group_code: peer.guild_id.clone(),
        force: false,
    };
    let reply = bridge.call(call, MEMBER_LIST_TIMEOUT).await?;
    let member = parse_group_members(&reply, 0)
        .into_iter()
        .find(|member| member.uid == peer.peer_uid);
    Ok(member.map(|member| member.nickname))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use control::{MediaConfig, MessageSegment};
    use tokio::task::JoinHandle;

    use super::*;
    use crate::media::tests::{RpcLog, RpcScript, rpc_bridge};
    use crate::store::NewMessage;

    const TARGET: ConversationId = ConversationId::Private { uin: 20002 };

    struct Fixture {
        store: EngineStore,
        db: PathBuf,
        bridge: BridgeHandle,
        log: RpcLog,
        tasks: Vec<JoinHandle<()>>,
    }

    async fn open_fixture(label: &str, answer: RpcScript) -> Fixture {
        let db = std::env::temp_dir().join(format!("cym_peer_{label}_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let store = EngineStore::open(&db).expect("open");
        let (bridge, log, tasks) = rpc_bridge(&format!("peer_{label}"), answer).await;
        Fixture {
            store,
            db,
            bridge,
            log,
            tasks,
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.tasks.iter().for_each(JoinHandle::abort);
            let _ = std::fs::remove_file(&self.db);
        }
    }

    fn ext_ctx<'a>(fx: &'a Fixture, media_cfg: &'a MediaConfig) -> ExtCtx<'a> {
        ExtCtx {
            store: &fx.store,
            bridge: &fx.bridge,
            media_cfg,
            self_uid: Some("u_self"),
            self_uin: Some(10001),
            self_nick: "Bot",
        }
    }

    fn answer_as(call: &RpcCall, is_buddy: Value, chat_group: &str, prepare_code: i32) -> Value {
        match call {
            RpcCall::UinToUid { .. } => json!({ "20002": "u_b" }),
            RpcCall::GetGroupMembers { .. } => json!({ "result": { "infos": {
                "u_b": { "uid": "u_b", "uin": "20002", "nick": "Bee" },
            } } }),
            RpcCall::ServiceCall { fn_name, .. } => match fn_name.as_str() {
                "isBuddy" => is_buddy,
                "getTempChatInfo" => {
                    json!({ "result": 0, "errMsg": "", "tmpChatInfo": { "groupCode": chat_group } })
                }
                "prepareTempChat" => json!({ "result": prepare_code, "errMsg": "refused" }),
                other => panic!("unexpected call {other}"),
            },
            other => panic!("unexpected call {other:?}"),
        }
    }

    fn stranger_with_chat(call: &RpcCall) -> Value {
        answer_as(call, json!(false), "800", 0)
    }

    fn service_calls(log: &RpcLog) -> Vec<(String, Vec<Value>)> {
        let calls = log.lock().expect("log");
        calls
            .iter()
            .filter_map(|call| match call {
                RpcCall::ServiceCall { fn_name, args, .. } => Some((fn_name.clone(), args.clone())),
                _ => None,
            })
            .collect()
    }

    async fn resolved(label: &str, answer: RpcScript, group: Option<u64>) -> (ChatType, String) {
        let fx = open_fixture(label, answer).await;
        let peer = conversation_peer(&fx.store, &fx.bridge, TARGET, group)
            .await
            .expect("peer");
        assert_eq!(peer.peer_uid, "u_b");
        (peer.chat_type, peer.guild_id)
    }

    #[tokio::test]
    async fn only_a_known_stranger_with_a_source_group_gets_a_temp_session() {
        let friend = resolved("friend", |c| answer_as(c, json!(true), "800", 0), Some(700)).await;
        assert_eq!(friend, (ChatType::C2c, String::new()));
        let unknown = resolved(
            "unknown",
            |c| answer_as(c, json!(null), "800", 0),
            Some(700),
        )
        .await;
        assert_eq!(unknown, (ChatType::C2c, String::new()));
        let given = resolved("given", stranger_with_chat, Some(700)).await;
        assert_eq!(given, (ChatType::Temp, "700".to_string()));
        let found = resolved("found", stranger_with_chat, None).await;
        assert_eq!(found, (ChatType::Temp, "800".to_string()));
        let groupless = resolved("groupless", |c| answer_as(c, json!(false), "", 0), None).await;
        assert_eq!(groupless, (ChatType::C2c, String::new()));
    }

    #[tokio::test]
    async fn stored_temp_message_keeps_its_session_after_the_sender_becomes_a_friend() {
        let fx = open_fixture("stored", |c| answer_as(c, json!(true), "", 0)).await;
        let msg = NewMessage {
            native_msg_id: 1,
            conversation: TARGET,
            peer_uid: "u_b".into(),
            peer_name: String::new(),
            sender_uin: Some(20002),
            sender_uid: "u_b".into(),
            sender_name: "Bee".into(),
            sender_card: None,
            sender_role: None,
            msg_seq: None,
            temp_group_id: Some(700),
            msg_time_ms: 1,
            segments: vec![MessageSegment::Text { text: "hi".into() }],
        };
        let view = fx.store.messages().save(&msg).expect("save");
        let peer = message_peer(&fx.store, &fx.bridge, &view)
            .await
            .expect("peer");
        assert_eq!(
            peer_json(&peer),
            json!({ "chatType": 100, "peerUid": "u_b", "guildId": "700" })
        );
    }

    #[tokio::test]
    async fn temp_send_prepares_the_session_and_reports_a_refusal() {
        let media_cfg = MediaConfig::default();
        let fx = open_fixture("prepare", stranger_with_chat).await;
        open_send_peer(&ext_ctx(&fx, &media_cfg), TARGET, Some(700))
            .await
            .expect("prepared");
        let (name, args) = service_calls(&fx.log).pop().expect("service call");
        assert_eq!(name, "prepareTempChat");
        assert_eq!(args[0]["peerNickname"], "Bee");
        assert_eq!(args[0]["fromGroupCode"], "700");
        assert_eq!(args[0]["selfUid"], "u_self");

        let fx = open_fixture("refuse", |c| answer_as(c, json!(false), "800", 5)).await;
        let refused = open_send_peer(&ext_ctx(&fx, &media_cfg), TARGET, Some(700)).await;
        assert!(matches!(refused, Err(EngineError::HostRejected(m)) if m == "refused"));
    }
}
