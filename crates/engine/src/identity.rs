use std::collections::{BTreeSet, HashMap};
use std::time::{Duration, Instant};

use bridge::{BridgeHandle, RpcCall};
use serde_json::Value;

use crate::ext_normalize::parse_group_members;
use crate::store::EngineStore;

const IDENTITY_RPC_TIMEOUT: Duration = Duration::from_secs(5);
const MEMBER_LIST_TIMEOUT: Duration = Duration::from_secs(15);
const MEMBER_PULL_COOLDOWN: Duration = Duration::from_secs(60);

/// Resolves a host UID to a real UIN using cache-first lookup without guessing.
pub async fn resolve_uid_to_uin(
    store: &EngineStore,
    bridge: &BridgeHandle,
    uid: &str,
) -> Option<u64> {
    if uid.is_empty() {
        return None;
    }
    if let Ok(Some(uin)) = store.identities().lookup_uin(uid) {
        return Some(uin);
    }

    let reply = bridge
        .call(
            RpcCall::UidToUin {
                uids: vec![uid.to_string()],
            },
            IDENTITY_RPC_TIMEOUT,
        )
        .await
        .ok()?;

    let uin = extract_mapped_u64(&reply, uid)?;
    let _ = store.identities().put(&[(uid.to_string(), uin)]);
    Some(uin)
}

/// Resolves many uids at once: cached pairs first, then one batched host lookup for the rest.
pub async fn resolve_uids_to_uins(
    store: &EngineStore,
    bridge: &BridgeHandle,
    uids: &[String],
) -> HashMap<String, u64> {
    let mut found = HashMap::new();
    let mut missing = BTreeSet::new();
    for uid in uids.iter().filter(|uid| !uid.is_empty()) {
        match store.identities().lookup_uin(uid) {
            Ok(Some(uin)) => {
                found.insert(uid.clone(), uin);
            }
            _ => {
                missing.insert(uid.clone());
            }
        }
    }
    if missing.is_empty() {
        return found;
    }
    let call = RpcCall::UidToUin {
        uids: missing.iter().cloned().collect(),
    };
    let Ok(reply) = bridge.call(call, IDENTITY_RPC_TIMEOUT).await else {
        return found;
    };
    let pairs: Vec<(String, u64)> = missing
        .into_iter()
        .filter_map(|uid| extract_mapped_u64(&reply, &uid).map(|uin| (uid, uin)))
        .collect();
    let _ = store.identities().put(&pairs);
    found.extend(pairs);
    found
}

/// Falls back to the group's member list, caching every pair; pulls are throttled per group.
pub async fn resolve_group_member_uin(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    uid: &str,
) -> Option<u64> {
    if let Some(uin) = resolve_uid_to_uin(store, bridge, uid).await {
        return Some(uin);
    }
    if uid.is_empty() {
        return None;
    }
    let gate = store.member_pull_gate(group_id);
    let _pulling = gate.lock().await;
    if let Ok(Some(uin)) = store.identities().lookup_uin(uid) {
        return Some(uin);
    }
    if !store.claim_member_pull(group_id, Instant::now(), MEMBER_PULL_COOLDOWN) {
        return None;
    }
    let call = RpcCall::GetGroupMembers {
        group_code: group_id.to_string(),
        force: false,
    };
    let reply = bridge.call(call, MEMBER_LIST_TIMEOUT).await.ok()?;
    let _ = store.identities().put(&member_identity_pairs(&reply));
    store.identities().lookup_uin(uid).ok().flatten()
}

/// Resolves a real UIN to a host UID using cache-first lookup.
pub async fn resolve_uin_to_uid(
    store: &EngineStore,
    bridge: &BridgeHandle,
    uin: u64,
) -> Option<String> {
    if uin == 0 {
        return None;
    }
    if let Ok(Some(uid)) = store.identities().lookup_uid(uin) {
        return Some(uid);
    }

    let key = uin.to_string();
    let reply = bridge
        .call(
            RpcCall::UinToUid {
                uins: vec![key.clone()],
            },
            IDENTITY_RPC_TIMEOUT,
        )
        .await
        .ok()?;

    let uid = reply
        .get(&key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let _ = store.identities().put(&[(uid.clone(), uin)]);
    Some(uid)
}

fn extract_mapped_u64(reply: &Value, key: &str) -> Option<u64> {
    let val = reply.get(key)?;
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.parse::<u64>().ok()))
        .filter(|&u| u > 0)
}

/// Extracts `(uid, uin)` pairs from a host member list reply.
pub fn member_identity_pairs(reply: &Value) -> Vec<(String, u64)> {
    parse_group_members(reply, 0)
        .into_iter()
        .map(|m| (m.uid, m.uin))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;

    use super::*;
    use crate::media::tests::{RpcLog, rpc_bridge};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn tmp(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("cym_ident_{label}_{}_{n}.redb", std::process::id()))
    }

    /// Host that knows no uid directly but lists `u_a` and `u_b` as group members.
    pub(crate) fn member_list_host(call: &RpcCall) -> Value {
        match call {
            RpcCall::GetGroupMembers { .. } => json!({ "result": { "infos": {
                "u_a": { "uid": "u_a", "uin": "1001" },
                "u_b": { "uid": "u_b", "uin": 2002 },
            } } }),
            _ => json!({}),
        }
    }

    pub(crate) fn member_pulls(log: &RpcLog) -> usize {
        let calls = log.lock().expect("log");
        calls
            .iter()
            .filter(|c| matches!(c, RpcCall::GetGroupMembers { .. }))
            .count()
    }

    #[test]
    fn member_pairs_read_wrapped_and_bare_lists() {
        let wrapped = json!({ "result": { "infos": { "u_a": { "uid": "u_a", "uin": "1001" } } } });
        assert_eq!(member_identity_pairs(&wrapped), vec![("u_a".into(), 1001)]);
        let bare = json!({ "u_b": { "uid": "u_b", "uin": 2002 } });
        assert_eq!(member_identity_pairs(&bare), vec![("u_b".into(), 2002)]);
    }

    #[tokio::test]
    async fn group_fallback_caches_the_whole_list_and_cools_down() {
        let db = tmp("group_fallback");
        let store = EngineStore::open(&db).expect("open");
        let (bridge, log, tasks) = rpc_bridge("ident_group", member_list_host).await;
        assert_eq!(
            resolve_group_member_uin(&store, &bridge, 555, "u_a").await,
            Some(1001)
        );
        assert_eq!(store.identities().lookup_uin("u_b").expect("b"), Some(2002));
        assert_eq!(
            resolve_group_member_uin(&store, &bridge, 555, "u_gone").await,
            None
        );
        assert_eq!(member_pulls(&log), 1);
        let calls_before = log.lock().expect("log").len();
        assert_eq!(
            resolve_group_member_uin(&store, &bridge, 555, "").await,
            None
        );
        assert_eq!(log.lock().expect("log").len(), calls_before);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn concurrent_fallbacks_in_one_group_share_the_pull() {
        let db = tmp("group_single_flight");
        let store = EngineStore::open(&db).expect("open");
        let (bridge, log, tasks) = rpc_bridge("ident_single_flight", member_list_host).await;
        let (a, b) = tokio::join!(
            resolve_group_member_uin(&store, &bridge, 555, "u_a"),
            resolve_group_member_uin(&store, &bridge, 555, "u_b"),
        );
        assert_eq!((a, b), (Some(1001), Some(2002)));
        assert_eq!(member_pulls(&log), 1);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_file(&db);
    }
}
