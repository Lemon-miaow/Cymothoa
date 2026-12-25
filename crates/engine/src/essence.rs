use std::collections::HashSet;
use std::time::Duration;

use bridge::{BridgeHandle, RpcCall};
use control::{ControlData, ControlReply, ConversationId, ErrorCode};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use crate::ext_commands::{bridge_err, call_svc, err, persist_history_item, svc_ack};
use crate::ext_normalize::{essence_key, essence_page, msg_random, normalize_essence_item};
use crate::host_result::host_rejection;
use crate::store::EngineStore;

const PSKEY_DOMAIN: &str = "qun.qq.com";
const PAGE_LIMIT: u64 = 50;
const MAX_PAGES: u64 = 20;
const SEQ_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
// No host request starts after this, so one 15 s call still answers inside the 45 s control timeout.
const LIST_BUDGET: Duration = Duration::from_secs(25);

type EssenceKey = (Option<u64>, Option<u64>);

/// Message and user references carried by an essence gray tip.
pub(crate) struct EssenceLink {
    pub seq: u64,
    pub random: Option<u64>,
    pub user_uids: Vec<String>,
}

pub async fn execute_essence_op(
    store: &EngineStore,
    bridge: &BridgeHandle,
    onebot_id: i32,
    method: &str,
) -> ControlReply {
    let Ok(Some(msg)) = store.messages().get_by_onebot_id(onebot_id) else {
        return err(ErrorCode::NotFound, "message not found");
    };
    let ConversationId::Group { group_id } = msg.conversation else {
        return err(
            ErrorCode::InvalidArgument,
            "essence requires a group message",
        );
    };
    match digest_req(bridge, group_id, msg.native_msg_id).await {
        Ok(req) => svc_ack(bridge, "group", method, vec![req]).await,
        Err(reply) => reply,
    }
}

/// Removes an essence message by its host keys, so it works for messages never stored locally.
pub(crate) async fn remove_by_seq(
    bridge: &BridgeHandle,
    group_id: u64,
    msg_seq: &str,
    msg_random: &str,
) -> ControlReply {
    let record = json!({ "msgSeq": msg_seq, "msgRandom": msg_random });
    let Some(req) = digest_fields(group_id, &record) else {
        return err(
            ErrorCode::InvalidArgument,
            "msg_seq and msg_random must be host message numbers",
        );
    };
    svc_ack(bridge, "group", "removeGroupEssence", vec![req]).await
}

async fn digest_req(
    bridge: &BridgeHandle,
    group_id: u64,
    native_msg_id: u64,
) -> Result<Value, ControlReply> {
    let args = vec![group_peer(group_id), json!([native_msg_id.to_string()])];
    let raw = checked_call(bridge, "msg", "getMsgsByMsgId", args).await?;
    raw.pointer("/msgList/0")
        .and_then(|record| digest_fields(group_id, record))
        .ok_or_else(|| err(ErrorCode::NotFound, "message not found on host"))
}

fn digest_fields(group_id: u64, record: &Value) -> Option<Value> {
    let (Some(seq), Some(random)) = essence_key(record) else {
        return None;
    };
    (seq > 0)
        .then(|| json!({ "groupCode": group_id.to_string(), "msgRandom": random, "msgSeq": seq }))
}

/// Lists a group's essence messages, mapping each to a local id when the host still has it.
pub async fn execute_essence_list(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
) -> ControlReply {
    essence_list_until(store, bridge, group_id, Instant::now() + LIST_BUDGET).await
}

async fn essence_list_until(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    deadline: Instant,
) -> ControlReply {
    let items = match fetch_essence_items(bridge, group_id, deadline).await {
        Ok(items) => items,
        Err(reply) => return reply,
    };
    let mut out = Vec::with_capacity(items.len());
    for item in &items {
        let message_id = if Instant::now() < deadline {
            let lookup = essence_message_id(store, bridge, group_id, item);
            timeout_at(deadline, lookup).await.unwrap_or(0)
        } else {
            0
        };
        out.push(normalize_essence_item(item, message_id));
    }
    ControlReply::Ok(ControlData::Json {
        value: Value::Array(out),
    })
}

/// Always fetches the first page; later pages only start before `deadline`.
async fn fetch_essence_items(
    bridge: &BridgeHandle,
    group_id: u64,
    deadline: Instant,
) -> Result<Vec<Value>, ControlReply> {
    let pskey = qun_pskey(bridge).await?;
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for page in 0..MAX_PAGES {
        if page > 0 && Instant::now() >= deadline {
            break;
        }
        let raw = fetch_essence_page(bridge, group_id, &pskey, page).await?;
        let (list, is_end) = essence_page(&raw);
        let fresh = append_unseen(&mut items, &mut seen, list);
        if is_end || !fresh {
            break;
        }
    }
    Ok(items)
}

fn append_unseen(items: &mut Vec<Value>, seen: &mut HashSet<EssenceKey>, list: &[Value]) -> bool {
    let before = items.len();
    for it in list {
        if seen.insert(essence_key(it)) {
            items.push(it.clone());
        }
    }
    items.len() > before
}

async fn qun_pskey(bridge: &BridgeHandle) -> Result<String, ControlReply> {
    let val = call_svc(bridge, "helper", "getPskey", vec![json!([PSKEY_DOMAIN])])
        .await
        .map_err(|e| bridge_err(&e))?;
    val.get("domainPskeyMap")
        .and_then(|m| m.get(PSKEY_DOMAIN))
        .and_then(Value::as_str)
        .filter(|pk| !pk.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            err(
                ErrorCode::HostRejected,
                "host returned no pskey for qun.qq.com",
            )
        })
}

async fn fetch_essence_page(
    bridge: &BridgeHandle,
    group_id: u64,
    pskey: &str,
    page: u64,
) -> Result<Value, ControlReply> {
    let req =
        json!({ "groupCode": group_id.to_string(), "pageStart": page, "pageLimit": PAGE_LIMIT });
    checked_call(
        bridge,
        "group",
        "fetchGroupEssenceList",
        vec![req, json!(pskey)],
    )
    .await
}

async fn essence_message_id(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    item: &Value,
) -> i32 {
    let (Some(seq), random) = essence_key(item) else {
        return 0;
    };
    if seq == 0 {
        return 0;
    }
    let Some(record) = group_record_by_seq(bridge, group_id, seq, random).await else {
        return 0;
    };
    persist_history_item(store, bridge, ConversationId::Group { group_id }, &record)
        .await
        .map_or(0, |view| view.onebot_id)
}

/// Fetches the host record of a group message by seq, matching msgRandom when known.
pub(crate) async fn group_record_by_seq(
    bridge: &BridgeHandle,
    group_id: u64,
    seq: u64,
    random: Option<u64>,
) -> Option<Value> {
    let call = RpcCall::ServiceCall {
        service: "msg".into(),
        fn_name: "getMsgsBySeqAndCount".into(),
        args: vec![
            group_peer(group_id),
            json!(seq.to_string()),
            json!(1),
            json!(true),
            json!(true),
        ],
    };
    let raw = bridge.call(call, SEQ_LOOKUP_TIMEOUT).await.ok()?;
    let records = raw.get("msgList")?.as_array()?;
    records
        .iter()
        .find(|record| record_matches(record, seq, random))
        .cloned()
}

fn record_matches(record: &Value, seq: u64, random: Option<u64>) -> bool {
    let (record_seq, record_random) = essence_key(record);
    record_seq == Some(seq) && random.is_none_or(|r| record_random == Some(r))
}

/// Parses an essence gray tip's jsonStr into the linked message and the mentioned user uids.
pub(crate) fn essence_link(jtip: &Value) -> Option<EssenceLink> {
    let body: Value = serde_json::from_str(jtip.get("jsonStr")?.as_str()?).ok()?;
    let items = body.get("items")?.as_array()?;
    let (seq, random) = items.iter().find_map(link_key)?;
    let user_uids = items.iter().filter_map(mentioned_uid).collect();
    Some(EssenceLink {
        seq,
        random,
        user_uids,
    })
}

fn link_key(item: &Value) -> Option<(u64, Option<u64>)> {
    let url = reqwest::Url::parse(item.get("jp")?.as_str()?).ok()?;
    let mut seq = None;
    let mut random = None;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "msgSeq" => seq = value.parse::<u64>().ok().filter(|&s| s > 0),
            "msgRandom" => random = msg_random(Some(&json!(value.as_ref()))),
            _ => {}
        }
    }
    Some((seq?, random))
}

fn mentioned_uid(item: &Value) -> Option<String> {
    if item.get("type").and_then(Value::as_str) != Some("qq") {
        return None;
    }
    let uid = item.get("uid").and_then(Value::as_str)?;
    (!uid.is_empty()).then(|| uid.to_owned())
}

/// Looks up who set an essence message on the newest essence page.
pub(crate) async fn essence_operator(
    bridge: &BridgeHandle,
    group_id: u64,
    seq: u64,
) -> Option<u64> {
    let pskey = qun_pskey(bridge).await.ok()?;
    let raw = fetch_essence_page(bridge, group_id, &pskey, 0).await.ok()?;
    let (items, _) = essence_page(&raw);
    let item = items.iter().find(|it| essence_key(it).0 == Some(seq))?;
    normalize_essence_item(item, 0)["operator_id"]
        .as_u64()
        .filter(|&uin| uin > 0)
}

async fn checked_call(
    bridge: &BridgeHandle,
    service: &str,
    method: &str,
    args: Vec<Value>,
) -> Result<Value, ControlReply> {
    let raw = call_svc(bridge, service, method, args)
        .await
        .map_err(|e| bridge_err(&e))?;
    match host_rejection(&raw) {
        Some(reason) => Err(err(ErrorCode::HostRejected, reason)),
        None => Ok(raw),
    }
}

fn group_peer(group_id: u64) -> Value {
    json!({ "chatType": 2, "peerUid": group_id.to_string(), "guildId": "" })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::media::tests::{CallLog, scripted_bridge};
    use crate::store::NewMessage;

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_store(label: &str) -> (EngineStore, PathBuf) {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let db = std::env::temp_dir().join(format!(
            "cym_essence_{label}_{}_{n}.redb",
            std::process::id()
        ));
        (EngineStore::open(&db).expect("open"), db)
    }

    fn save_group_message(store: &EngineStore, native_msg_id: u64) -> i32 {
        let msg = NewMessage {
            native_msg_id,
            conversation: ConversationId::Group { group_id: 555 },
            peer_uid: "555".into(),
            peer_name: String::new(),
            sender_uin: Some(10001),
            sender_uid: "u1".into(),
            sender_name: "A".into(),
            sender_card: None,
            sender_role: None,
            msg_seq: None,
            temp_group_id: None,
            msg_time_ms: 1_700_000_000_000,
            segments: Vec::new(),
        };
        store.messages().save(&msg).expect("save").onebot_id
    }

    fn called(log: &CallLog, fn_name: &str) -> Vec<Vec<Value>> {
        let calls = log.lock().expect("log");
        calls
            .iter()
            .filter(|(name, _)| name == fn_name)
            .map(|(_, args)| args.clone())
            .collect()
    }

    fn digest_host(fn_name: &str, args: &[Value]) -> Value {
        match (fn_name, args.get(1).map(|ids| &ids[0])) {
            ("getMsgsByMsgId", Some(id)) if id == "77" => json!({ "result": 0, "errMsg": "",
                "msgList": [{ "msgId": "77", "msgSeq": "1234", "msgRandom": "3000000001" }] }),
            ("getMsgsByMsgId", _) => json!({ "result": 0, "msgList": [] }),
            ("addGroupEssence", _) => json!({ "errCode": 0, "errMsg": "",
                "result": { "errorCode": 0, "wording": "" } }),
            _ => json!({ "errCode": 0, "errMsg": "",
                "result": { "errorCode": 11004, "wording": "该消息不支持设为精华消息" } }),
        }
    }

    #[tokio::test]
    async fn set_essence_sends_host_seq_and_random() {
        let (store, db) = temp_store("set");
        let onebot_id = save_group_message(&store, 77);
        let (bridge, log, tasks) = scripted_bridge("essence_set", digest_host).await;

        let reply = execute_essence_op(&store, &bridge, onebot_id, "addGroupEssence").await;
        assert_eq!(reply, ControlReply::Ok(ControlData::Ack));
        assert_eq!(
            called(&log, "getMsgsByMsgId"),
            vec![vec![
                json!({ "chatType": 2, "peerUid": "555", "guildId": "" }),
                json!(["77"]),
            ]]
        );
        assert_eq!(
            called(&log, "addGroupEssence"),
            vec![vec![
                json!({ "groupCode": "555", "msgRandom": 3_000_000_001_u64, "msgSeq": 1234 })
            ]]
        );
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn essence_refusal_and_missing_record() {
        let (store, db) = temp_store("refuse");
        let known = save_group_message(&store, 77);
        let gone = save_group_message(&store, 78);
        let (bridge, log, tasks) = scripted_bridge("essence_refuse", digest_host).await;

        let refused = execute_essence_op(&store, &bridge, known, "removeGroupEssence").await;
        assert_eq!(
            refused,
            err(ErrorCode::HostRejected, "该消息不支持设为精华消息")
        );
        log.lock().expect("log").clear();
        let missing = execute_essence_op(&store, &bridge, gone, "removeGroupEssence").await;
        assert!(
            matches!(
                missing,
                ControlReply::Err {
                    code: ErrorCode::NotFound,
                    ..
                }
            ),
            "{missing:?}"
        );
        assert!(called(&log, "removeGroupEssence").is_empty());
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_file(&db);
    }

    fn accepting_host(_fn_name: &str, _args: &[Value]) -> Value {
        json!({ "errCode": 0, "errMsg": "", "result": { "errorCode": 0, "wording": "" } })
    }

    #[tokio::test]
    async fn removal_by_seq_needs_no_local_message() {
        let (bridge, log, tasks) = scripted_bridge("essence_by_seq", accepting_host).await;
        for seq in ["0", "abc"] {
            let refused = remove_by_seq(&bridge, 555, seq, "5").await;
            assert!(
                matches!(
                    refused,
                    ControlReply::Err {
                        code: ErrorCode::InvalidArgument,
                        ..
                    }
                ),
                "{refused:?}"
            );
        }
        let removed = remove_by_seq(&bridge, 555, "1234", "3000000001").await;
        assert_eq!(removed, ControlReply::Ok(ControlData::Ack));
        assert_eq!(
            called(&log, "removeGroupEssence"),
            vec![vec![
                json!({ "groupCode": "555", "msgRandom": 3_000_000_001_u64, "msgSeq": 1234 })
            ]]
        );
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
    }

    #[test]
    fn digest_fields_normalize_signed_random_and_reject_zero_seq() {
        let signed = json!({ "msgSeq": 1234, "msgRandom": -1_294_967_295_i64 });
        assert_eq!(
            digest_fields(555, &signed).expect("digest")["msgRandom"],
            3_000_000_001_u64
        );
        let zero = json!({ "msgSeq": "0", "msgRandom": "5" });
        assert!(digest_fields(555, &zero).is_none());
    }

    fn essence_item(seq: u64) -> Value {
        json!({ "msgSeq": seq, "msgRandom": 7, "senderUin": "10001", "senderNick": "A",
            "addDigestUin": "20002", "msgContent": [{ "msgType": 1, "text": "hi" }] })
    }

    fn list_host(fn_name: &str, args: &[Value]) -> Value {
        match fn_name {
            "getPskey" => json!({ "domainPskeyMap": { "qun.qq.com": "pk" }, "uin": "1" }),
            "fetchGroupEssenceList" => {
                let (is_end, items) = match args[0]["pageStart"].as_u64() {
                    Some(0) => (false, vec![essence_item(1)]),
                    Some(1) => (true, vec![essence_item(2)]),
                    _ => (true, Vec::new()),
                };
                json!({ "result": 0, "errMsg": "",
                    "essenceList": { "isEnd": is_end, "msgList": items } })
            }
            "getMsgsBySeqAndCount" if args[1] == "1" => json!({ "result": 0, "errMsg": "",
                "msgList": [{ "msgId": "88", "chatType": 2, "peerUid": "555", "senderUid": "u1",
                    "senderUin": "10001", "msgSeq": "1", "msgRandom": "7", "msgTime": "1700000000",
                    "elements": [{ "elementType": 1, "elementId": "e1",
                        "textElement": { "content": "hi", "atType": 0 } }] }] }),
            _ => json!({ "result": 0, "errMsg": "", "msgList": [] }),
        }
    }

    #[tokio::test]
    async fn essence_list_pages_with_pskey_and_maps_known_messages() {
        let (store, db) = temp_store("list");
        let (bridge, log, tasks) = scripted_bridge("essence_list", list_host).await;

        let reply = execute_essence_list(&store, &bridge, 555).await;
        let ControlReply::Ok(ControlData::Json { value }) = reply else {
            panic!("essence list failed: {reply:?}");
        };
        let local = store.messages().onebot_id_for_native(88).expect("lookup");
        assert_eq!(value.as_array().map(Vec::len), Some(2));
        assert_eq!(value[0]["message_id"].as_i64(), local.map(i64::from));
        assert!(local.is_some());
        assert_eq!(
            (
                value[1]["msg_seq"].as_u64(),
                value[1]["message_id"].as_i64()
            ),
            (Some(2), Some(0))
        );
        let pages = called(&log, "fetchGroupEssenceList");
        let starts: Vec<_> = pages
            .iter()
            .map(|args| args[0]["pageStart"].clone())
            .collect();
        assert_eq!(starts, vec![json!(0), json!(1)]);
        assert!(
            pages
                .iter()
                .all(|args| args[1] == "pk" && args[0]["pageLimit"] == 50)
        );
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn essence_list_stops_paging_and_lookups_past_deadline() {
        let (store, db) = temp_store("list_deadline");
        let (bridge, log, tasks) = scripted_bridge("essence_list_deadline", list_host).await;
        let reply = essence_list_until(&store, &bridge, 555, Instant::now()).await;
        let ControlReply::Ok(ControlData::Json { value }) = reply else {
            panic!("essence list failed: {reply:?}");
        };
        assert_eq!(value.as_array().map(Vec::len), Some(1));
        assert_eq!(value[0]["message_id"].as_i64(), Some(0));
        assert_eq!(called(&log, "fetchGroupEssenceList").len(), 1);
        assert!(called(&log, "getMsgsBySeqAndCount").is_empty());
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_file(&db);
    }

    fn refusing_host(fn_name: &str, _args: &[Value]) -> Value {
        match fn_name {
            "getPskey" => json!({ "domainPskeyMap": { "qun.qq.com": "pk" }, "uin": "1" }),
            _ => json!({ "result": 1, "errMsg": "no permission" }),
        }
    }

    #[tokio::test]
    async fn essence_list_surfaces_host_refusal() {
        let (store, db) = temp_store("list_refuse");
        let (bridge, _log, tasks) = scripted_bridge("essence_list_refuse", refusing_host).await;
        let reply = execute_essence_list(&store, &bridge, 555).await;
        assert_eq!(reply, err(ErrorCode::HostRejected, "no permission"));
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn parses_essence_link_from_gray_tip_json() {
        let items = json!([
            { "jp": "https://qun.qq.com/essence/index?groupCode=555&msgSeq=1234&msgRandom=3000000001",
                "txt": "消息", "type": "url" },
            { "type": "qq", "uid": "u_sender" },
            { "txt": "被", "type": "nor" },
            { "type": "qq", "uid": "u_op" },
            { "txt": "设为精华", "type": "nor" },
        ]);
        let body = json!({ "align": "center", "items": items }).to_string();
        let link = essence_link(&json!({ "busiId": "2401", "jsonStr": body })).expect("link");
        assert_eq!((link.seq, link.random), (1234, Some(3_000_000_001)));
        assert_eq!(link.user_uids, vec!["u_sender", "u_op"]);

        let no_seq = json!({ "items": [{ "jp": "https://qun.qq.com/essence/index?groupCode=555", "type": "url" }] });
        assert!(
            essence_link(&json!({ "busiId": "2401", "jsonStr": no_seq.to_string() })).is_none()
        );
    }
}
