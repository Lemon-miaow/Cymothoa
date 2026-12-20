use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use bridge::{BridgeHandle, RpcCall};
use control::{ControlEvent, ConversationId, EmojiLikeItem, NoticeEvent, RequestEvent};
use serde_json::Value;
use tokio::sync::broadcast;

use crate::identity::resolve_uid_to_uin;
use crate::store::EngineStore;

const MAX_DEDUP_KEYS: usize = 2048;
const REQ_ME_WAIT_PEER: u64 = 13;
const BUDDY_CLEAR_TIMEOUT: Duration = Duration::from_secs(5);
const BUSI_FRIEND_ADD: u64 = 19324;
// Ordinals of the kernel GroupNotifyMsgType enum.
const NOTIFY_INVITED_BY_MEMBER: u64 = 1;
const NOTIFY_INVITE_NEEDS_ADMIN: u64 = 5;
const NOTIFY_JOIN_NEEDS_ADMIN: u64 = 7;
const NOTIFY_SET_ADMIN: u64 = 8;
const NOTIFY_KICKED: u64 = 9;
const NOTIFY_KICKED_ME: u64 = 10;
const NOTIFY_LEFT: u64 = 11;
const NOTIFY_ADMIN_REMOVED: u64 = 12;
const NOTIFY_ADMIN_REMOVED_ADMIN: u64 = 13;
/// Joins the requester uid and request time inside a friend request flag.
pub const FRIEND_FLAG_SEP: char = '|';

/// Bounded in-memory deduplicator preventing host snapshot notify replays.
#[derive(Default)]
pub struct NoticeDedup {
    seen: HashSet<String>,
}

impl NoticeDedup {
    pub fn record_new(&mut self, key: String) -> bool {
        if self.seen.contains(&key) {
            return false;
        }
        if self.seen.len() >= MAX_DEDUP_KEYS {
            self.seen.clear();
        }
        self.seen.insert(key)
    }
}

/// Decodes buddy request snapshots with deduplication and real UIN resolution.
pub fn spawn_buddy_req(
    store: &Arc<EngineStore>,
    bridge: &BridgeHandle,
    event_tx: &broadcast::Sender<ControlEvent>,
    dedup: &Arc<StdMutex<NoticeDedup>>,
    raw: Value,
) {
    let store = Arc::clone(store);
    let bridge = bridge.clone();
    let tx = event_tx.clone();
    let dedup = Arc::clone(dedup);
    tokio::spawn(async move {
        let items = raw
            .get("buddyReqs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut emitted = false;
        for req in items {
            let key = buddy_dedup_key(&req);
            if !mark_dedup(&dedup, key) {
                continue;
            }
            if let Some(ev) = decode_buddy_req(&store, &bridge, &req).await {
                emitted = true;
                let _ = tx.send(ev);
            }
        }
        if emitted {
            clear_buddy_req_unread(&bridge).await;
        }
    });
}

// Marking requests read keeps a restart from replaying them.
async fn clear_buddy_req_unread(bridge: &BridgeHandle) {
    let call = RpcCall::ServiceCall {
        service: "buddy".into(),
        fn_name: "clearBuddyReqUnreadCnt".into(),
        args: Vec::new(),
    };
    let _ = bridge.call(call, BUDDY_CLEAR_TIMEOUT).await;
}

/// Decodes group notify snapshots with deduplication into request or notice events.
pub fn spawn_group_notify(
    store: &Arc<EngineStore>,
    bridge: &BridgeHandle,
    event_tx: &broadcast::Sender<ControlEvent>,
    dedup: &Arc<StdMutex<NoticeDedup>>,
    raw: Value,
) {
    let store = Arc::clone(store);
    let bridge = bridge.clone();
    let tx = event_tx.clone();
    let dedup = Arc::clone(dedup);
    tokio::spawn(async move {
        let items = raw
            .get("notifies")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for item in items {
            let key = group_notify_dedup_key(&item);
            if !mark_dedup(&dedup, key) {
                continue;
            }
            if let Some(ev) = decode_group_notify(&store, &bridge, &item).await {
                let _ = tx.send(ev);
            }
        }
    });
}

/// Decodes group member card changes into NoticeEvent::GroupCard.
pub fn spawn_group_member_change(
    store: &Arc<EngineStore>,
    bridge: &BridgeHandle,
    event_tx: &broadcast::Sender<ControlEvent>,
    raw: Value,
) {
    let store = Arc::clone(store);
    let bridge = bridge.clone();
    let tx = event_tx.clone();
    tokio::spawn(async move {
        let Some(group_id) = parse_u64_field(&raw, "groupCode") else {
            return;
        };
        let Some(members) = raw.get("members").and_then(Value::as_object) else {
            return;
        };
        for m in members.values() {
            if let Some(ev) = decode_member_card(&store, &bridge, group_id, m).await {
                let _ = tx.send(ev);
            }
        }
    });
}

/// Decodes host group file items into NoticeEvent::GroupUpload, sharing dedup with file messages.
pub fn spawn_group_file_upload(
    store: &Arc<EngineStore>,
    bridge: &BridgeHandle,
    event_tx: &broadcast::Sender<ControlEvent>,
    dedup: &Arc<StdMutex<NoticeDedup>>,
    raw: Value,
) {
    let Some(key) = group_upload_dedup_key(&raw) else {
        return;
    };
    if !mark_dedup(dedup, key) {
        return;
    }
    let store = Arc::clone(store);
    let bridge = bridge.clone();
    let tx = event_tx.clone();
    tokio::spawn(async move {
        if let Some(ev) = decode_group_upload(&store, &bridge, &raw).await {
            let _ = tx.send(ev);
        }
    });
}

/// Marks a message recalled and emits GroupRecall/FriendRecall with real user and operator IDs.
pub fn spawn_recall_notice(
    store: &Arc<EngineStore>,
    bridge: &BridgeHandle,
    event_tx: &broadcast::Sender<ControlEvent>,
    raw: Value,
) {
    let store = Arc::clone(store);
    let bridge = bridge.clone();
    let tx = event_tx.clone();
    tokio::spawn(async move {
        if let Some(ev) = decode_recall_event(&store, &bridge, &raw).await {
            let _ = tx.send(ev);
        }
    });
}

/// Extracts gray-tip notices (recall, join, ban, poke, essence) and emoji likes from raw messages.
pub fn spawn_message_notices(
    store: &Arc<EngineStore>,
    bridge: &BridgeHandle,
    event_tx: &broadcast::Sender<ControlEvent>,
    dedup: &Arc<StdMutex<NoticeDedup>>,
    raw: Value,
) {
    let store = Arc::clone(store);
    let bridge = bridge.clone();
    let tx = event_tx.clone();
    let dedup = Arc::clone(dedup);
    tokio::spawn(async move {
        emit_gray_tip_notices(&store, &bridge, &tx, &dedup, &raw).await;
        emit_file_upload_notice(&store, &bridge, &tx, &dedup, &raw).await;
        emit_emoji_like_notice(&store, &tx, &dedup, &raw);
    });
}

async fn emit_gray_tip_notices(
    store: &EngineStore,
    bridge: &BridgeHandle,
    tx: &broadcast::Sender<ControlEvent>,
    dedup: &Arc<StdMutex<NoticeDedup>>,
    raw: &Value,
) {
    let Some(elements) = raw.get("elements").and_then(Value::as_array) else {
        return;
    };
    let msg_id_str = raw.get("msgId").and_then(Value::as_str).unwrap_or_default();
    let group_id = (raw.get("chatType").and_then(Value::as_u64) == Some(2))
        .then(|| parse_u64_field(raw, "peerUid"))
        .flatten();
    for (idx, el) in elements.iter().enumerate() {
        if el.get("elementType").and_then(Value::as_u64) != Some(8) {
            continue;
        }
        let Some(gray) = el.get("grayTipElement") else {
            continue;
        };
        let key = format!("gray:{msg_id_str}:{idx}");
        if !msg_id_str.is_empty() && !mark_dedup(dedup, key) {
            continue;
        }
        if let Some(ev) = decode_gray_tip_event(store, bridge, raw, group_id, gray).await {
            let _ = tx.send(ev);
        }
    }
}

async fn decode_gray_tip_event(
    store: &EngineStore,
    bridge: &BridgeHandle,
    raw: &Value,
    group_id: Option<u64>,
    gray: &Value,
) -> Option<ControlEvent> {
    let sub = gray
        .get("subElementType")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    match sub {
        1 => decode_revoke_gray_tip(store, bridge, raw, group_id, gray.get("revokeElement")?).await,
        4 => decode_group_gray_tip(store, bridge, group_id?, gray.get("groupElement")?).await,
        12 => decode_xml_gray_tip(group_id, gray.get("xmlElement")?),
        17 => {
            decode_json_tip_event(
                store,
                bridge,
                raw,
                group_id,
                gray.get("jsonGrayTipElement")?,
            )
            .await
        }
        _ => None,
    }
}

async fn decode_json_tip_event(
    store: &EngineStore,
    bridge: &BridgeHandle,
    raw: &Value,
    group_id: Option<u64>,
    jtip: &Value,
) -> Option<ControlEvent> {
    let friend_added =
        group_id.is_none() && parse_u64_field(jtip, "busiId") == Some(BUSI_FRIEND_ADD);
    if !friend_added {
        return decode_json_gray_tip(store, group_id, jtip);
    }
    let peer_uid = raw
        .get("peerUid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let user_id = resolve_user(store, bridge, parse_u64_field(raw, "peerUin"), peer_uid).await?;
    Some(ControlEvent::Notice(NoticeEvent::FriendAdd { user_id }))
}

async fn decode_revoke_gray_tip(
    store: &EngineStore,
    bridge: &BridgeHandle,
    raw: &Value,
    group_id: Option<u64>,
    rev: &Value,
) -> Option<ControlEvent> {
    let native_id = parse_u64_field(raw, "msgId")?;
    let view = store.messages().mark_recalled(native_id).ok().flatten();
    let onebot_id = view.as_ref().map(|v| v.onebot_id)?;
    let orig_uid = rev
        .get("origMsgSenderUid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let op_uid = rev
        .get("operatorUid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let fallback_user = view.as_ref().and_then(|v| v.sender_uin);
    let user_id = resolve_user(store, bridge, fallback_user, orig_uid).await?;
    let operator_id = resolve_user(store, bridge, None, op_uid)
        .await
        .unwrap_or(user_id);
    match group_id {
        Some(gid) => Some(ControlEvent::Notice(NoticeEvent::GroupRecall {
            group_id: gid,
            user_id,
            operator_id,
            message_id: onebot_id,
        })),
        None => Some(ControlEvent::Notice(NoticeEvent::FriendRecall {
            user_id,
            message_id: onebot_id,
        })),
    }
}

async fn decode_group_gray_tip(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    grp: &Value,
) -> Option<ControlEvent> {
    let gtype = grp.get("type").and_then(Value::as_u64).unwrap_or(0);
    if gtype == 1 {
        let uid = grp
            .get("memberUid")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let op_uid = grp
            .get("adminUid")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let user_id = resolve_user(store, bridge, parse_u64_field(grp, "memberUin"), uid).await?;
        let operator_id = resolve_user(store, bridge, parse_u64_field(grp, "adminUin"), op_uid)
            .await
            .unwrap_or(user_id);
        return Some(ControlEvent::Notice(NoticeEvent::GroupIncrease {
            group_id,
            user_id,
            operator_id,
            sub_type: "approve".into(),
        }));
    }
    if gtype == 8 {
        return decode_group_ban_gray_tip(store, bridge, group_id, grp.get("shutUp")?).await;
    }
    None
}

async fn decode_group_ban_gray_tip(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    shut: &Value,
) -> Option<ControlEvent> {
    let duration = parse_u64_field(shut, "duration").unwrap_or(0);
    let member = shut.get("member")?;
    let admin = shut.get("admin");
    let uid = member
        .get("uid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let user_id = resolve_user(store, bridge, parse_u64_field(member, "uin"), uid).await?;
    let op_uid = admin
        .and_then(|a| a.get("uid"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let op_uin = admin.and_then(|a| parse_u64_field(a, "uin"));
    let operator_id = resolve_user(store, bridge, op_uin, op_uid)
        .await
        .unwrap_or(user_id);
    let sub_type = if duration > 0 { "ban" } else { "lift_ban" }.to_string();
    Some(ControlEvent::Notice(NoticeEvent::GroupBan {
        group_id,
        user_id,
        operator_id,
        duration: duration.min(u64::from(u32::MAX)) as u32,
        sub_type,
    }))
}

fn decode_xml_gray_tip(group_id: Option<u64>, xml: &Value) -> Option<ControlEvent> {
    let busi_id = parse_u64_field(xml, "busiId").unwrap_or(0);
    let params = xml.get("templParam").and_then(Value::as_object)?;
    if busi_id == 1061 {
        let user_id = parse_param_u64(params.get("uin_str1"))?;
        let target_id = parse_param_u64(params.get("uin_str2"))?;
        return Some(ControlEvent::Notice(NoticeEvent::Poke {
            group_id,
            user_id,
            target_id,
        }));
    }
    None
}

fn decode_json_gray_tip(
    store: &EngineStore,
    group_id: Option<u64>,
    jtip: &Value,
) -> Option<ControlEvent> {
    let busi_id = parse_u64_field(jtip, "busiId").unwrap_or(0);
    let params = jtip
        .get("xmlToJsonParam")
        .and_then(|x| x.get("templParam"))
        .and_then(Value::as_object);
    if busi_id == 1061
        && let Some(p) = params
    {
        let user_id = parse_param_u64(p.get("uin_str1"))?;
        let target_id = parse_param_u64(p.get("uin_str2"))?;
        return Some(ControlEvent::Notice(NoticeEvent::Poke {
            group_id,
            user_id,
            target_id,
        }));
    }
    if busi_id == 2401
        && let (Some(gid), Some(p)) = (group_id, params)
    {
        let sender_id = parse_param_u64(p.get("uin_str1"))?;
        let operator_id = parse_param_u64(p.get("uin_str2")).unwrap_or(sender_id);
        let msg_id = parse_param_u64(p.get("msg_id"))
            .and_then(|nid| store.messages().onebot_id_for_native(nid).ok().flatten())
            .unwrap_or(0);
        return Some(ControlEvent::Notice(NoticeEvent::Essence {
            group_id: gid,
            sender_id,
            operator_id,
            message_id: msg_id,
            sub_type: "add".into(),
        }));
    }
    None
}

fn emit_emoji_like_notice(
    store: &EngineStore,
    tx: &broadcast::Sender<ControlEvent>,
    dedup: &Arc<StdMutex<NoticeDedup>>,
    raw: &Value,
) {
    if raw.get("chatType").and_then(Value::as_u64) != Some(2) {
        return;
    }
    let Some(group_id) = parse_u64_field(raw, "peerUid") else {
        return;
    };
    let Some(native_id) = parse_u64_field(raw, "msgId") else {
        return;
    };
    let Some(list) = raw.get("emojiLikesList").and_then(Value::as_array) else {
        return;
    };
    if list.is_empty() {
        return;
    }
    let Some(onebot_id) = store
        .messages()
        .onebot_id_for_native(native_id)
        .ok()
        .flatten()
    else {
        return;
    };
    let likes: Vec<EmojiLikeItem> = list
        .iter()
        .filter_map(|item| {
            let emoji_id = item.get("emojiId").and_then(Value::as_str)?.to_string();
            let count = parse_u64_field(item, "likesCnt").unwrap_or(1) as u32;
            Some(EmojiLikeItem { emoji_id, count })
        })
        .collect();
    if likes.is_empty() {
        return;
    }
    let sig: String = likes
        .iter()
        .map(|l| format!("{}={}", l.emoji_id, l.count))
        .collect::<Vec<_>>()
        .join(",");
    if !mark_dedup(dedup, format!("elike:{native_id}:{sig}")) {
        return;
    }
    let user_id = parse_u64_field(raw, "senderUin").unwrap_or(0);
    let _ = tx.send(ControlEvent::Notice(NoticeEvent::GroupEmojiLike {
        group_id,
        user_id,
        message_id: onebot_id,
        likes,
    }));
}

async fn decode_recall_event(
    store: &EngineStore,
    bridge: &BridgeHandle,
    raw: &Value,
) -> Option<ControlEvent> {
    let native_id = parse_u64_field(raw, "msgId")?;
    let view = store.messages().mark_recalled(native_id).ok().flatten()?;
    let op_uid = raw
        .get("operatorUid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let op_uin = parse_u64_field(raw, "operatorUin");
    match view.conversation {
        ConversationId::Group { group_id } => {
            if let Some(user_id) = view.sender_uin {
                let operator_id = resolve_user(store, bridge, op_uin, op_uid)
                    .await
                    .unwrap_or(user_id);
                return Some(ControlEvent::Notice(NoticeEvent::GroupRecall {
                    group_id,
                    user_id,
                    operator_id,
                    message_id: view.onebot_id,
                }));
            }
            Some(ControlEvent::Recall {
                onebot_id: view.onebot_id,
                native_msg_id: view.native_msg_id,
                conversation: view.conversation,
            })
        }
        ConversationId::Private { uin } => Some(ControlEvent::Notice(NoticeEvent::FriendRecall {
            user_id: view.sender_uin.unwrap_or(uin),
            message_id: view.onebot_id,
        })),
    }
}

async fn decode_buddy_req(
    store: &EngineStore,
    bridge: &BridgeHandle,
    req: &Value,
) -> Option<ControlEvent> {
    if !is_pending_incoming_req(req) {
        return None;
    }
    let uid = req
        .get("friendUid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let req_time = parse_u64_field(req, "reqTime")?;
    let user_id = resolve_user(store, bridge, parse_u64_field(req, "friendUin"), uid).await?;
    let comment = req
        .get("extWords")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Some(ControlEvent::Request(RequestEvent::Friend {
        user_id,
        comment,
        flag: format!("{uid}{FRIEND_FLAG_SEP}{req_time}"),
    }))
}

// Only unread requests from others that still await our decision.
fn is_pending_incoming_req(req: &Value) -> bool {
    let truthy = |key: &str| {
        req.get(key).is_some_and(|v| {
            v.as_bool()
                .unwrap_or_else(|| v.as_u64().is_some_and(|n| n != 0))
        })
    };
    let awaiting_peer = req.get("reqType").and_then(Value::as_u64) == Some(REQ_ME_WAIT_PEER);
    !truthy("isInitiator") && truthy("isUnread") && (!truthy("isDecide") || awaiting_peer)
}

async fn decode_group_notify(
    store: &EngineStore,
    bridge: &BridgeHandle,
    item: &Value,
) -> Option<ControlEvent> {
    let group_id = item
        .get("group")
        .and_then(|g| parse_u64_field(g, "groupCode"))
        .or_else(|| parse_u64_field(item, "groupCode"))?;
    let ntype = item.get("type").and_then(Value::as_u64).unwrap_or(0);
    let status = item.get("status").and_then(Value::as_u64).unwrap_or(1);
    let user_uid = nested_str(item, "user1", "uid");
    let op_uid = nested_str(item, "user2", "uid");
    let user_id = resolve_user(store, bridge, None, user_uid).await?;
    let operator_id = resolve_user(store, bridge, None, op_uid)
        .await
        .unwrap_or(user_id);

    match ntype {
        NOTIFY_INVITED_BY_MEMBER | NOTIFY_INVITE_NEEDS_ADMIN | NOTIFY_JOIN_NEEDS_ADMIN
            if status <= 1 =>
        {
            let is_invite = ntype == NOTIFY_INVITED_BY_MEMBER;
            Some(build_group_request(item, group_id, user_id, is_invite))
        }
        NOTIFY_SET_ADMIN | NOTIFY_ADMIN_REMOVED | NOTIFY_ADMIN_REMOVED_ADMIN => {
            Some(ControlEvent::Notice(NoticeEvent::GroupAdmin {
                group_id,
                user_id,
                set: ntype == NOTIFY_SET_ADMIN,
            }))
        }
        NOTIFY_KICKED | NOTIFY_KICKED_ME | NOTIFY_LEFT => {
            Some(ControlEvent::Notice(NoticeEvent::GroupDecrease {
                group_id,
                user_id,
                operator_id: if ntype == NOTIFY_LEFT {
                    user_id
                } else {
                    operator_id
                },
                sub_type: match ntype {
                    NOTIFY_KICKED => "kick",
                    NOTIFY_KICKED_ME => "kick_me",
                    _ => "leave",
                }
                .into(),
            }))
        }
        _ => None,
    }
}

fn nested_str<'a>(item: &'a Value, parent: &str, key: &str) -> &'a str {
    item.get(parent)
        .and_then(|u| u.get(key))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn build_group_request(item: &Value, group_id: u64, user_id: u64, is_invite: bool) -> ControlEvent {
    let sub_type = if is_invite { "invite" } else { "add" }.to_string();
    let comment = item
        .get("postscript")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .into();
    let seq = item.get("seq").and_then(Value::as_str).unwrap_or_default();
    let ntype = item.get("type").and_then(Value::as_u64).unwrap_or(0);
    let flag = format!("{seq}{FRIEND_FLAG_SEP}{ntype}{FRIEND_FLAG_SEP}{group_id}");
    ControlEvent::Request(RequestEvent::Group {
        group_id,
        user_id,
        comment,
        flag,
        sub_type,
    })
}

async fn decode_member_card(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    member: &Value,
) -> Option<ControlEvent> {
    let card_new = member
        .get("cardName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let uid = member
        .get("uid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let user_id = resolve_user(store, bridge, parse_u64_field(member, "uin"), uid).await?;
    Some(ControlEvent::Notice(NoticeEvent::GroupCard {
        group_id,
        user_id,
        card_new,
        card_old: String::new(),
    }))
}

async fn decode_group_upload(
    store: &EngineStore,
    bridge: &BridgeHandle,
    raw: &Value,
) -> Option<ControlEvent> {
    let file = raw.get("fileInfo").filter(|f| f.is_object())?;
    let group_id = parse_u64_field(raw, "peerId")?;
    let user_id = resolve_user(store, bridge, parse_u64_field(file, "uploaderUin"), "").await?;
    Some(ControlEvent::Notice(NoticeEvent::GroupUpload {
        group_id,
        user_id,
        file_id: file
            .get("fileId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        file_name: file
            .get("fileName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        file_size: parse_u64_field(file, "fileSize").unwrap_or(0),
        busid: parse_param_i64(file.get("busId")).unwrap_or(102),
    }))
}

async fn emit_file_upload_notice(
    store: &EngineStore,
    bridge: &BridgeHandle,
    tx: &broadcast::Sender<ControlEvent>,
    dedup: &Arc<StdMutex<NoticeDedup>>,
    raw: &Value,
) {
    if raw.get("chatType").and_then(Value::as_u64) != Some(2) {
        return;
    }
    let Some(group_id) = parse_u64_field(raw, "peerUid") else {
        return;
    };
    let Some(file) = raw
        .get("elements")
        .and_then(Value::as_array)
        .and_then(|els| els.iter().find_map(|el| el.get("fileElement")))
        .filter(|f| f.is_object())
    else {
        return;
    };
    let file_id = file
        .get("fileUuid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if file_id.is_empty() || !mark_dedup(dedup, format!("upload:{file_id}")) {
        return;
    }
    let sender_uid = raw
        .get("senderUid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(user_id) =
        resolve_user(store, bridge, parse_u64_field(raw, "senderUin"), sender_uid).await
    else {
        return;
    };
    let _ = tx.send(ControlEvent::Notice(NoticeEvent::GroupUpload {
        group_id,
        user_id,
        file_id: file_id.into(),
        file_name: file
            .get("fileName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
        file_size: parse_u64_field(file, "fileSize").unwrap_or(0),
        busid: parse_param_i64(file.get("fileBizId")).unwrap_or(102),
    }));
}

fn group_upload_dedup_key(raw: &Value) -> Option<String> {
    let file_id = raw.get("fileInfo")?.get("fileId")?.as_str()?;
    Some(format!("upload:{file_id}"))
}

fn mark_dedup(dedup: &Arc<StdMutex<NoticeDedup>>, key: String) -> bool {
    dedup.lock().is_ok_and(|mut g| g.record_new(key))
}

fn buddy_dedup_key(req: &Value) -> String {
    let uid = req
        .get("friendUid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let ts = req
        .get("reqTime")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let rtype = req.get("reqType").and_then(Value::as_u64).unwrap_or(0);
    let dec = req
        .get("isDecide")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    format!("buddy:{uid}:{ts}:{rtype}:{dec}")
}

fn group_notify_dedup_key(item: &Value) -> String {
    let gid = item
        .get("group")
        .and_then(|g| g.get("groupCode"))
        .and_then(Value::as_str)
        .or_else(|| item.get("groupCode").and_then(Value::as_str))
        .unwrap_or_default();
    let seq = item.get("seq").and_then(Value::as_str).unwrap_or_default();
    let status = item.get("status").and_then(Value::as_u64).unwrap_or(0);
    let ntype = item.get("type").and_then(Value::as_u64).unwrap_or(0);
    format!("grp:{gid}:{seq}:{status}:{ntype}")
}

/// Resolves a real UIN without ever fabricating 0 when identity is missing.
pub async fn resolve_user(
    store: &EngineStore,
    bridge: &BridgeHandle,
    raw_uin: Option<u64>,
    uid: &str,
) -> Option<u64> {
    if let Some(u) = raw_uin.filter(|&u| u > 0) {
        return Some(u);
    }
    resolve_uid_to_uin(store, bridge, uid).await
}

fn parse_param_u64(val: Option<&Value>) -> Option<u64> {
    let v = val?;
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        .filter(|&u| u > 0)
}

fn parse_u64_field(obj: &Value, key: &str) -> Option<u64> {
    parse_param_u64(obj.get(key))
}

fn parse_param_i64(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use bridge::BridgeServer;
    use serde_json::json;

    use super::*;

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn tmp(label: &str, ext: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "cym_notice_{label}_{}_{n}.{ext}",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn skips_notice_when_user_identity_cannot_be_resolved() {
        let db = tmp("id", "redb");
        let sock = tmp("id", "sock");
        let store = EngineStore::open(&db).expect("open");
        let (_server, handle, _ev) = BridgeServer::bind(&sock).expect("bind");

        let raw = json!({ "friendUid": "u_missing", "extWords": "hi", "isUnread": true, "reqTime": "1700000000" });
        let res = decode_buddy_req(&store, &handle, &raw).await;
        assert!(res.is_none());

        store
            .identities()
            .put(&[("u_known".into(), 123456)])
            .expect("put");
        let ok_raw = json!({ "friendUid": "u_known", "extWords": "hello", "isUnread": true, "reqTime": "1700000000" });
        let ok = decode_buddy_req(&store, &handle, &ok_raw)
            .await
            .expect("resolved friend req");
        let ControlEvent::Request(RequestEvent::Friend { user_id, flag, .. }) = ok else {
            panic!("expected friend request, got {ok:?}");
        };
        assert_eq!((user_id, flag.as_str()), (123456, "u_known|1700000000"));
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn friend_requests_skip_own_settled_and_read_entries() {
        let pending =
            json!({ "isUnread": true, "isInitiator": false, "isDecide": false, "reqType": 1 });
        assert!(is_pending_incoming_req(&pending));
        let mut own = pending.clone();
        own["isInitiator"] = json!(true);
        let mut settled = pending.clone();
        settled["isDecide"] = json!(true);
        let mut read = pending.clone();
        read["isUnread"] = json!(false);
        for req in [&own, &settled, &read] {
            assert!(!is_pending_incoming_req(req), "{req}");
        }
        let mut waiting = settled.clone();
        waiting["reqType"] = json!(REQ_ME_WAIT_PEER);
        assert!(is_pending_incoming_req(&waiting));
    }

    #[test]
    fn decodes_poke_and_deduplicates_notify_snapshots() {
        let mut dedup = NoticeDedup::default();
        assert!(dedup.record_new("grp:100:seq1:1:7".into()));
        assert!(!dedup.record_new("grp:100:seq1:1:7".into()));

        let xml = json!({
            "busiId": "1061",
            "templParam": { "uin_str1": "10001", "uin_str2": "20002" }
        });
        let ev = decode_xml_gray_tip(Some(999), &xml).expect("poke notice");
        assert!(matches!(
            ev,
            ControlEvent::Notice(NoticeEvent::Poke {
                group_id: Some(999),
                user_id: 10001,
                target_id: 20002,
            })
        ));
    }

    fn notify(ntype: u64, status: u64) -> Value {
        json!({
            "seq": "1700000000123", "type": ntype, "status": status, "postscript": "hi",
            "group": { "groupCode": "555" },
            "user1": { "uid": "u_member" }, "user2": { "uid": "u_admin" }
        })
    }

    #[tokio::test]
    async fn maps_group_notify_types_by_kernel_ordinal() {
        let db = tmp("notify", "redb");
        let sock = tmp("notify", "sock");
        let store = EngineStore::open(&db).expect("open");
        let (_server, handle, _ev) = BridgeServer::bind(&sock).expect("bind");
        store
            .identities()
            .put(&[("u_member".into(), 1001), ("u_admin".into(), 2002)])
            .expect("put");
        let Some(ControlEvent::Request(RequestEvent::Group { flag, sub_type, .. })) =
            decode_group_notify(&store, &handle, &notify(7, 1)).await
        else {
            panic!("join request");
        };
        assert_eq!(
            (flag.as_str(), sub_type.as_str()),
            ("1700000000123|7|555", "add")
        );
        assert!(
            decode_group_notify(&store, &handle, &notify(7, 3))
                .await
                .is_none()
        );
        assert_eq!(admin_change(&store, &handle, 8).await, Some((1001, true)));
        assert_eq!(admin_change(&store, &handle, 13).await, Some((1001, false)));
        assert_eq!(
            decrease(&store, &handle, 9).await,
            Some((2002, "kick".into()))
        );
        assert_eq!(
            decrease(&store, &handle, 11).await,
            Some((1001, "leave".into()))
        );
        assert!(
            decode_group_notify(&store, &handle, &notify(14, 0))
                .await
                .is_none()
        );
        let _ = std::fs::remove_file(&db);
    }

    async fn admin_change(
        store: &EngineStore,
        handle: &BridgeHandle,
        ntype: u64,
    ) -> Option<(u64, bool)> {
        match decode_group_notify(store, handle, &notify(ntype, 0)).await {
            Some(ControlEvent::Notice(NoticeEvent::GroupAdmin { user_id, set, .. })) => {
                Some((user_id, set))
            }
            _ => None,
        }
    }

    async fn decrease(
        store: &EngineStore,
        handle: &BridgeHandle,
        ntype: u64,
    ) -> Option<(u64, String)> {
        match decode_group_notify(store, handle, &notify(ntype, 0)).await {
            Some(ControlEvent::Notice(NoticeEvent::GroupDecrease {
                operator_id,
                sub_type,
                ..
            })) => Some((operator_id, sub_type)),
            _ => None,
        }
    }

    #[tokio::test]
    async fn decodes_string_ban_durations_and_group_file_items() {
        let db = tmp("ban", "redb");
        let sock = tmp("ban", "sock");
        let store = EngineStore::open(&db).expect("open");
        let (_server, handle, _ev) = BridgeServer::bind(&sock).expect("bind");
        let shut = json!({ "duration": "600", "member": { "uid": "", "uin": "1001" }, "admin": { "uid": "", "uin": "2002" } });
        let Some(ControlEvent::Notice(NoticeEvent::GroupBan {
            duration, sub_type, ..
        })) = decode_group_ban_gray_tip(&store, &handle, 555, &shut).await
        else {
            panic!("ban");
        };
        assert_eq!((duration, sub_type.as_str()), (600, "ban"));

        let item = json!({
            "peerId": "555", "type": 0,
            "fileInfo": { "fileId": "/abc", "fileName": "a.txt", "fileSize": "42", "busId": 102, "uploaderUin": "1001" }
        });
        let Some(ControlEvent::Notice(NoticeEvent::GroupUpload {
            group_id,
            user_id,
            file_id,
            file_size,
            ..
        })) = decode_group_upload(&store, &handle, &item).await
        else {
            panic!("upload");
        };
        assert_eq!(
            (group_id, user_id, file_id.as_str(), file_size),
            (555, 1001, "/abc", 42)
        );
        assert_eq!(
            group_upload_dedup_key(&item).as_deref(),
            Some("upload:/abc")
        );
        let _ = std::fs::remove_file(&db);
    }
}
