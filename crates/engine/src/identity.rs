use std::time::Duration;

use bridge::{BridgeHandle, RpcCall};
use serde_json::Value;

use crate::store::EngineStore;

const IDENTITY_RPC_TIMEOUT: Duration = Duration::from_secs(5);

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
