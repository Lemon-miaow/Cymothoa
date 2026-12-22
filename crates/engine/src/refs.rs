//! Resolves at and reply segments of a decoded message to OneBot identities.

use std::time::Duration;

use bridge::{BridgeHandle, RpcCall};
use control::{ConversationId, MessageSegment};
use serde_json::json;

use crate::decode::{decode_raw_message, is_chat_record};
use crate::host_result::host_rejection;
use crate::identity::{resolve_uid_to_uin, resolve_uids_to_uins};
use crate::store::EngineStore;

/// Bounds the inbound pipeline's wait on a reply target lookup.
const SEQ_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// Resolves all mentions in one batched lookup and lets at most one reply fall back to a host seq query.
pub(crate) async fn resolve_segment_refs(
    store: &EngineStore,
    bridge: &BridgeHandle,
    conversation: ConversationId,
    segments: &mut [MessageSegment],
) {
    let uins = resolve_uids_to_uins(store, bridge, &unresolved_mentions(segments)).await;
    let mut seq_query_left = true;
    for seg in segments {
        match seg {
            MessageSegment::At {
                uin,
                uid: Some(uid),
                all: false,
            } if uin.is_none() => {
                *uin = uins.get(uid.as_str()).copied();
            }
            MessageSegment::Reply {
                native_msg_id,
                onebot_id,
                seq,
            } if onebot_id.is_none() => {
                *onebot_id = stored_reply(store, *native_msg_id);
                if onebot_id.is_none() {
                    *onebot_id =
                        reply_by_seq(store, bridge, conversation, *seq, &mut seq_query_left).await;
                }
            }
            _ => {}
        }
    }
}

fn unresolved_mentions(segments: &[MessageSegment]) -> Vec<String> {
    segments
        .iter()
        .filter_map(|seg| match seg {
            MessageSegment::At {
                uin: None,
                uid: Some(uid),
                all: false,
            } => Some(uid.clone()),
            _ => None,
        })
        .collect()
}

fn stored_reply(store: &EngineStore, native_msg_id: u64) -> Option<i32> {
    (native_msg_id != 0)
        .then(|| store.messages().onebot_id_for_native(native_msg_id))
        .and_then(|found| found.ok().flatten())
}

async fn reply_by_seq(
    store: &EngineStore,
    bridge: &BridgeHandle,
    conversation: ConversationId,
    seq: Option<u64>,
    query_left: &mut bool,
) -> Option<i32> {
    let (ConversationId::Group { group_id }, Some(seq), true) = (conversation, seq, *query_left)
    else {
        return None;
    };
    *query_left = false;
    persist_group_msg_by_seq(store, bridge, group_id, seq).await
}

/// Fetches a group message by seq and stores it without resolving its own references or emitting events.
async fn persist_group_msg_by_seq(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    seq: u64,
) -> Option<i32> {
    let peer = json!({ "chatType": 2, "peerUid": group_id.to_string(), "guildId": "" });
    let call = RpcCall::ServiceCall {
        service: "msg".into(),
        fn_name: "getSingleMsg".into(),
        args: vec![peer, json!(seq.to_string())],
    };
    let val = bridge.call(call, SEQ_LOOKUP_TIMEOUT).await.ok()?;
    if host_rejection(&val).is_some() {
        return None;
    }
    let raw = val.get("msgList")?.as_array()?.first()?;
    let mut decoded = decode_raw_message(raw).ok()?;
    if !is_chat_record(raw) || decoded.msg_seq != Some(seq) {
        return None;
    }
    if let Ok(Some(id)) = store.messages().onebot_id_for_native(decoded.native_msg_id) {
        return Some(id);
    }
    if decoded.sender_uin.is_none() {
        decoded.sender_uin = resolve_uid_to_uin(store, bridge, &decoded.sender_uid).await;
    }
    let conversation = ConversationId::Group { group_id };
    let (view, _) = store
        .messages()
        .save_if_new(&decoded.into_new_message(conversation))
        .ok()?;
    Some(view.onebot_id)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::Value;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::media::tests::{rpc_bridge, scripted_bridge, split_dirs};
    use crate::store::NewMessage;

    const GROUP: ConversationId = ConversationId::Group { group_id: 900 };

    fn reply(native_msg_id: u64, seq: Option<u64>) -> MessageSegment {
        MessageSegment::Reply {
            native_msg_id,
            onebot_id: None,
            seq,
        }
    }

    fn onebot_id_of(seg: &MessageSegment) -> Option<i32> {
        match seg {
            MessageSegment::Reply { onebot_id, .. } => *onebot_id,
            other => panic!("expected a reply: {other:?}"),
        }
    }

    fn stored_msg(native_msg_id: u64) -> NewMessage {
        NewMessage {
            native_msg_id,
            conversation: GROUP,
            peer_uid: "900".into(),
            peer_name: String::new(),
            sender_uin: Some(1),
            sender_uid: "u1".into(),
            sender_name: "a".into(),
            sender_card: None,
            sender_role: None,
            msg_seq: Some(10),
            temp_group_id: None,
            msg_time_ms: 0,
            segments: vec![],
        }
    }

    fn single_msg_host(fn_name: &str, args: &[Value]) -> Value {
        assert_eq!(fn_name, "getSingleMsg");
        let msg_seq = if args[1] == "55" { "55" } else { "56" };
        json!({ "result": 0, "msgList": [{
            "msgId": "500", "msgSeq": msg_seq, "chatType": 2, "peerUid": "900",
            "senderUid": "u1", "msgTime": "1700000000", "elements": []
        }] })
    }

    #[tokio::test]
    async fn stored_targets_and_cached_uids_resolve_without_the_host() {
        let (base, _cfg) = split_dirs("refs_store");
        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        let (server, bridge, _ev) = bridge::BridgeServer::bind(base.join("b.sock")).expect("bind");
        drop(server);
        let (target, _) = store.messages().save_if_new(&stored_msg(99)).expect("save");
        store
            .identities()
            .put(&[("u_bob".into(), 223_344)])
            .expect("put");
        let mut segs = vec![
            reply(99, None),
            MessageSegment::At {
                uid: Some("u_bob".into()),
                uin: None,
                all: false,
            },
        ];
        resolve_segment_refs(&store, &bridge, GROUP, &mut segs).await;
        assert_eq!(onebot_id_of(&segs[0]), Some(target.onebot_id));
        assert!(matches!(
            segs[1],
            MessageSegment::At {
                uin: Some(223_344),
                ..
            }
        ));
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn zero_reply_ids_fall_back_to_a_seq_matched_group_message() {
        let (base, _cfg) = split_dirs("refs_seq");
        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        let (bridge, log, tasks) = scripted_bridge("refs_seq", single_msg_host).await;
        let mut segs = vec![reply(0, Some(55)), reply(0, Some(57))];
        resolve_segment_refs(&store, &bridge, GROUP, &mut segs).await;

        let fetched = store.messages().onebot_id_for_native(500).expect("lookup");
        assert!(fetched.is_some());
        assert_eq!(onebot_id_of(&segs[0]), fetched);
        assert_eq!(onebot_id_of(&segs[1]), None);
        let calls = log.lock().expect("log").clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].1,
            vec![
                json!({ "chatType": 2, "peerUid": "900", "guildId": "" }),
                json!("55")
            ]
        );
        tasks.iter().for_each(JoinHandle::abort);
        let _ = fs::remove_dir_all(&base);
    }

    fn uid_host(call: &RpcCall) -> Value {
        match call {
            RpcCall::UidToUin { .. } => json!({ "u_a": "1001", "u_b": 1002 }),
            _ => json!({}),
        }
    }

    #[tokio::test]
    async fn mentions_resolve_in_one_batched_lookup() {
        let (base, _cfg) = split_dirs("refs_batch");
        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        let (bridge, log, tasks) = rpc_bridge("refs_batch", uid_host).await;
        let at = |uid: &str| MessageSegment::At {
            uin: None,
            uid: Some(uid.into()),
            all: false,
        };
        let mut segs = vec![at("u_a"), at("u_b"), at("u_a"), at("u_ghost")];
        resolve_segment_refs(&store, &bridge, GROUP, &mut segs).await;
        let uins: Vec<Option<u64>> = segs
            .iter()
            .map(|seg| match seg {
                MessageSegment::At { uin, .. } => *uin,
                other => panic!("expected a mention: {other:?}"),
            })
            .collect();
        assert_eq!(uins, vec![Some(1001), Some(1002), Some(1001), None]);
        assert_eq!(log.lock().expect("log").len(), 1);
        tasks.iter().for_each(JoinHandle::abort);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn private_replies_never_query_by_seq() {
        let (base, _cfg) = split_dirs("refs_c2c");
        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        let (bridge, log, tasks) = scripted_bridge("refs_c2c", single_msg_host).await;
        let mut segs = vec![reply(0, Some(55))];
        let private = ConversationId::Private { uin: 5 };
        resolve_segment_refs(&store, &bridge, private, &mut segs).await;
        assert_eq!(onebot_id_of(&segs[0]), None);
        assert!(log.lock().expect("log").is_empty());
        tasks.iter().for_each(JoinHandle::abort);
        let _ = fs::remove_dir_all(&base);
    }
}
