use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bridge::{BridgeHandle, RpcCall};
use control::{
    ControlEvent, ConversationId, EmojiLikeItem, MessageView, NoticeEvent, RequestEvent,
};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::decode::is_chat_record;
use crate::essence::{self, EssenceLink};
use crate::ext_commands::persist_history_item;
use crate::identity::{resolve_group_member_uin, resolve_uid_to_uin};
use crate::store::EngineStore;

const MAX_DEDUP_KEYS: usize = 2048;
const REQ_ME_WAIT_PEER: u64 = 13;
const BUDDY_CLEAR_TIMEOUT: Duration = Duration::from_secs(5);
// Gives the gray-tip recall, which names the operator, time to claim the recall first.
const RECALL_FALLBACK_DELAY: Duration = Duration::from_millis(1500);
const BUSI_FRIEND_ADD: u64 = 19324;
const BUSI_ESSENCE: u64 = 2401;
const BUSI_POKE: u64 = 1061;
const TEMPL_EMOJI_REPLY: u64 = 10382;
const ESSENCE_ADD: &str = "add";
const ESSENCE_DELETE: &str = "delete";
const CHAT_TYPE_GROUP: u64 = 2;
const SEND_TYPE_RECV: u64 = 0;
// Ordinal of the kernel MemberAddShowType KYOUALREADYMEMBER.
const SHOW_TYPE_ALREADY_MEMBER: u64 = 8;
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

/// Bounded in-memory deduplicator preventing host snapshot notify replays; evicts oldest first.
#[derive(Default)]
pub struct NoticeDedup {
    seen: HashSet<String>,
    order: VecDeque<String>,
}

impl NoticeDedup {
    pub fn record_new(&mut self, key: String) -> bool {
        if self.seen.contains(&key) {
            return false;
        }
        while self.seen.len() >= MAX_DEDUP_KEYS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.seen.remove(&oldest);
        }
        self.order.push_back(key.clone());
        self.seen.insert(key)
    }

    fn release(&mut self, key: &str) {
        if self.seen.remove(key) {
            self.order.retain(|held| held != key);
        }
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
        let pending = pending_buddy_reqs(&raw);
        let mut emitted = false;
        for req in &pending {
            let decode = decode_buddy_req(&store, &bridge, req);
            if let Some(ev) = decode_once(&dedup, buddy_dedup_key(req), decode).await {
                emitted = true;
                let _ = tx.send(ev);
            }
        }
        if emitted && all_reported(&dedup, &pending) {
            clear_buddy_req_unread(&bridge).await;
        }
    });
}

fn pending_buddy_reqs(raw: &Value) -> Vec<&Value> {
    let items = raw.get("buddyReqs").and_then(Value::as_array);
    items
        .into_iter()
        .flatten()
        .filter(|req| is_pending_incoming_req(req))
        .collect()
}

fn all_reported(dedup: &StdMutex<NoticeDedup>, pending: &[&Value]) -> bool {
    dedup.lock().is_ok_and(|held| {
        pending
            .iter()
            .all(|req| held.seen.contains(&buddy_dedup_key(req)))
    })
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
    // Only the answer to a system message query carries `seq`, and it lists history.
    if raw.get("seq").is_some() {
        return;
    }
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
        let doubt = raw.get("doubt").and_then(Value::as_bool).unwrap_or(false);
        for item in items {
            let decode = decode_group_notify(&store, &bridge, &item);
            if let Some(ev) = decode_once(&dedup, group_notify_dedup_key(&item), decode).await {
                let _ = tx.send(mark_doubtful(ev, doubt));
            }
        }
    });
}

/// Compares member snapshots with stored cards and emits NoticeEvent::GroupCard for real changes.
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
        for ev in card_events(&store, &bridge, &raw).await {
            let _ = tx.send(ev);
        }
    });
}

async fn card_events(store: &EngineStore, bridge: &BridgeHandle, raw: &Value) -> Vec<ControlEvent> {
    let Some(group_id) = parse_u64_field(raw, "groupCode") else {
        return Vec::new();
    };
    let Some(members) = raw.get("members").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut cards = Vec::with_capacity(members.len());
    for m in members.values() {
        if let Some(entry) = member_card_entry(store, bridge, group_id, m).await {
            cards.push(entry);
        }
    }
    observe_card_changes(store, group_id, now_ms(), &cards)
}

async fn member_card_entry(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    member: &Value,
) -> Option<(u64, String)> {
    if member.get("isDelete").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let card = member.get("cardName").and_then(Value::as_str)?.to_string();
    let uid = member
        .get("uid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let uin = resolve_member(store, bridge, group_id, parse_u64_field(member, "uin"), uid).await?;
    Some((uin, card))
}

fn observe_card_changes(
    store: &EngineStore,
    group_id: u64,
    at_ms: i64,
    cards: &[(u64, String)],
) -> Vec<ControlEvent> {
    let changes = store
        .members()
        .observe_cards(group_id, at_ms, cards)
        .unwrap_or_default();
    changes
        .into_iter()
        .map(|(user_id, card_old, card_new)| {
            ControlEvent::Notice(NoticeEvent::GroupCard {
                group_id,
                user_id,
                card_new,
                card_old,
            })
        })
        .collect()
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
    let store = Arc::clone(store);
    let bridge = bridge.clone();
    let tx = event_tx.clone();
    let dedup = Arc::clone(dedup);
    tokio::spawn(async move {
        let decode = decode_group_upload(&store, &bridge, &raw);
        if let Some(ev) = decode_once(&dedup, key, decode).await {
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
        if raw.get("operatorUid").is_none() {
            tokio::time::sleep(RECALL_FALLBACK_DELAY).await;
        }
        if let Some(ev) = decode_recall_event(&store, &bridge, &raw).await {
            let _ = tx.send(ev);
        }
    });
}

/// Emits a typing-status notify for the peer named in a host input status push.
pub fn spawn_input_status_notice(
    store: &Arc<EngineStore>,
    bridge: &BridgeHandle,
    event_tx: &broadcast::Sender<ControlEvent>,
    raw: Value,
) {
    let store = Arc::clone(store);
    let bridge = bridge.clone();
    let tx = event_tx.clone();
    tokio::spawn(async move {
        if let Some(ev) = decode_input_status(&store, &bridge, &raw).await {
            let _ = tx.send(ev);
        }
    });
}

// Hosts fill `fromUin` with either a numeric uin or a `u_` uid.
async fn decode_input_status(
    store: &EngineStore,
    bridge: &BridgeHandle,
    raw: &Value,
) -> Option<ControlEvent> {
    let from = raw
        .get("fromUin")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let user_id = resolve_user(store, bridge, parse_u64_field(raw, "fromUin"), from).await?;
    let event_type = parse_param_i64(raw.get("eventType"))
        .and_then(|t| i32::try_from(t).ok())
        .unwrap_or(0);
    let status_text = raw
        .get("statusText")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Some(ControlEvent::Notice(NoticeEvent::InputStatus {
        user_id,
        group_id: None,
        status_text,
        event_type,
    }))
}

/// Extracts gray-tip notices (recall, join, ban, poke, essence, emoji reply) and card changes from raw messages.
pub fn spawn_message_notices(
    store: &Arc<EngineStore>,
    bridge: &BridgeHandle,
    event_tx: &broadcast::Sender<ControlEvent>,
    dedup: &Arc<StdMutex<NoticeDedup>>,
    self_uin: Option<u64>,
    raw: Value,
) {
    let store = Arc::clone(store);
    let bridge = bridge.clone();
    let tx = event_tx.clone();
    let dedup = Arc::clone(dedup);
    tokio::spawn(async move {
        emit_gray_tip_notices(&store, &bridge, &tx, &dedup, self_uin, &raw).await;
        emit_file_upload_notice(&store, &bridge, &tx, &dedup, &raw).await;
        for ev in message_card_events(&store, &bridge, &raw).await {
            let _ = tx.send(ev);
        }
    });
}

// A received group message carries the sender's current card in `sendMemberName`.
async fn message_card_events(
    store: &EngineStore,
    bridge: &BridgeHandle,
    raw: &Value,
) -> Vec<ControlEvent> {
    let received_group = raw.get("chatType").and_then(Value::as_u64) == Some(CHAT_TYPE_GROUP)
        && raw.get("sendType").and_then(Value::as_u64) == Some(SEND_TYPE_RECV);
    let card = raw.get("sendMemberName").and_then(Value::as_str);
    let (Some(card), Some(group_id)) = (card, parse_u64_field(raw, "peerUid")) else {
        return Vec::new();
    };
    if !received_group || !is_chat_record(raw) {
        return Vec::new();
    }
    let sender_uid = raw
        .get("senderUid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let sender_uin = parse_u64_field(raw, "senderUin");
    let Some(user_id) = resolve_member(store, bridge, group_id, sender_uin, sender_uid).await
    else {
        return Vec::new();
    };
    let at_ms = parse_param_i64(raw.get("msgTime"))
        .unwrap_or(0)
        .saturating_mul(1000);
    observe_card_changes(store, group_id, at_ms, &[(user_id, card.to_string())])
}

async fn emit_gray_tip_notices(
    store: &EngineStore,
    bridge: &BridgeHandle,
    tx: &broadcast::Sender<ControlEvent>,
    dedup: &Arc<StdMutex<NoticeDedup>>,
    self_uin: Option<u64>,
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
        let decode = decode_gray_tip_event(store, bridge, raw, group_id, gray, self_uin);
        let event = if msg_id_str.is_empty() {
            decode.await
        } else {
            decode_once(dedup, format!("gray:{msg_id_str}:{idx}"), decode).await
        };
        if let Some(ev) = event {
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
    self_uin: Option<u64>,
) -> Option<ControlEvent> {
    let sub = gray
        .get("subElementType")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    match sub {
        1 => decode_revoke_gray_tip(store, bridge, raw, group_id, gray.get("revokeElement")?).await,
        4 => {
            let grp = gray.get("groupElement")?;
            decode_group_gray_tip(store, bridge, group_id?, grp, self_uin).await
        }
        7 => decode_essence_element(store, bridge, group_id?, gray.get("essenceElement")?).await,
        12 => decode_xml_gray_tip(store, group_id, gray.get("xmlElement")?),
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
    let busi_id = parse_u64_field(jtip, "busiId");
    if let Some(gid) = group_id
        && busi_id == Some(BUSI_ESSENCE)
    {
        let link = essence::essence_link(jtip)?;
        return essence_notice(store, bridge, gid, link, ESSENCE_ADD).await;
    }
    let friend_added = group_id.is_none() && busi_id == Some(BUSI_FRIEND_ADD);
    if !friend_added {
        return decode_json_gray_tip(group_id, jtip);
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
    let orig_uid = rev
        .get("origMsgSenderUid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let op_uid = rev
        .get("operatorUid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let push = json!({ "msgId": native_id.to_string(), "operatorUid": op_uid });
    let view = claim_recall(store, native_id, push)?;
    let onebot_id = view.onebot_id;
    let Some(user_id) = resolve_user(store, bridge, view.sender_uin, orig_uid).await else {
        return Some(ControlEvent::Recall {
            onebot_id,
            native_msg_id: view.native_msg_id,
            conversation: view.conversation,
        });
    };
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
    self_uin: Option<u64>,
) -> Option<ControlEvent> {
    match grp.get("type").and_then(Value::as_u64).unwrap_or(0) {
        1 => decode_member_add_gray_tip(store, bridge, group_id, grp, self_uin).await,
        8 => decode_group_ban_gray_tip(store, bridge, group_id, grp.get("shutUp")?).await,
        _ => None,
    }
}

async fn decode_member_add_gray_tip(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    grp: &Value,
    self_uin: Option<u64>,
) -> Option<ControlEvent> {
    let show = grp
        .pointer("/memberAdd/showType")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if show == SHOW_TYPE_ALREADY_MEMBER {
        return None;
    }
    let parties = member_add_invite_parties(show);
    let (joiner, inviter) = parties.unwrap_or((Party::Path(""), Party::Path("")));
    let at = |path: &str| {
        grp.pointer(path)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    let uid_of = |party: Party| match party {
        Party::Path(path) => at(path),
        Party::SelfAccount => "",
    };
    let self_of = |party: Party| self_uin.filter(|_| party == Party::SelfAccount);
    let member_uid = match at("/memberUid") {
        "" => uid_of(joiner),
        uid => uid,
    };
    let member_uin = parse_u64_field(grp, "memberUin")
        .or_else(|| self_of(joiner).filter(|_| member_uid.is_empty()));
    let user_id = resolve_member(store, bridge, group_id, member_uin, member_uid).await?;
    let op_uid = match uid_of(inviter) {
        "" => at("/adminUid"),
        uid => uid,
    };
    let op_uin = self_of(inviter).or_else(|| parse_u64_field(grp, "adminUin"));
    let operator_id = resolve_member(store, bridge, group_id, op_uin, op_uid)
        .await
        .unwrap_or(user_id);
    let sub_type = if parties.is_some() {
        "invite"
    } else {
        "approve"
    };
    Some(ControlEvent::Notice(NoticeEvent::GroupIncrease {
        group_id,
        user_id,
        operator_id,
        sub_type: sub_type.into(),
    }))
}

/// Where a member-add gray tip names one party: a uid under a JSON pointer, or the logged-in account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Party {
    Path(&'static str),
    SelfAccount,
}

/// Joiner and inviter for invite-style MemberAddShowType ordinals.
fn member_add_invite_parties(show_type: u64) -> Option<(Party, Party)> {
    use Party::{Path, SelfAccount};
    match show_type {
        2 => Some((
            Path("/memberAdd/otherAddByOtherQRCode/invited/uid"),
            Path("/memberAdd/otherAddByOtherQRCode/inviter/uid"),
        )),
        3 => Some((Path("/memberAdd/otherAddByYourQRCode/uid"), SelfAccount)),
        4 => Some((SelfAccount, Path("/memberAdd/youAddByOtherQRCode/uid"))),
        5 => Some((
            Path("/memberAdd/otherInviteOther/invited/uid"),
            Path("/memberAdd/otherInviteOther/inviter/uid"),
        )),
        6 => Some((SelfAccount, Path("/memberAdd/otherInviteYou/uid"))),
        7 => Some((Path("/memberAdd/youInviteOther/uid"), SelfAccount)),
        _ => None,
    }
}

// An empty member uid without a uin marks a whole-group mute.
async fn decode_group_ban_gray_tip(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    shut: &Value,
) -> Option<ControlEvent> {
    let raw_duration = parse_u64_field(shut, "duration").unwrap_or(0);
    let member_uin = shut.get("member").and_then(|m| parse_u64_field(m, "uin"));
    let uid = shut
        .pointer("/member/uid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let whole_group = uid.is_empty() && member_uin.is_none();
    let user_id = if whole_group {
        0
    } else {
        resolve_member(store, bridge, group_id, member_uin, uid).await?
    };
    let op_uid = shut
        .pointer("/admin/uid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let op_uin = shut.get("admin").and_then(|a| parse_u64_field(a, "uin"));
    let operator_id = resolve_member(store, bridge, group_id, op_uin, op_uid)
        .await
        .unwrap_or(user_id);
    let duration = match (whole_group, raw_duration) {
        (_, 0) => 0,
        (true, _) => -1,
        (false, d) => i64::try_from(d).unwrap_or(i64::MAX),
    };
    let sub_type = if raw_duration > 0 { "ban" } else { "lift_ban" };
    Some(ControlEvent::Notice(NoticeEvent::GroupBan {
        group_id,
        user_id,
        operator_id,
        duration,
        sub_type: sub_type.into(),
    }))
}

fn decode_xml_gray_tip(
    store: &EngineStore,
    group_id: Option<u64>,
    xml: &Value,
) -> Option<ControlEvent> {
    if parse_u64_field(xml, "templId") == Some(TEMPL_EMOJI_REPLY) {
        return decode_emoji_reply_tip(store, group_id?, xml.get("content")?.as_str()?);
    }
    let params = xml.get("templParam").and_then(Value::as_object)?;
    if parse_u64_field(xml, "busiId") != Some(BUSI_POKE) {
        return None;
    }
    let user_id = parse_param_u64(params.get("uin_str1"))?;
    let target_id = parse_param_u64(params.get("uin_str2"))?;
    Some(ControlEvent::Notice(NoticeEvent::Poke {
        group_id,
        user_id,
        target_id,
    }))
}

// Only reactions to our own messages arrive this way; `<qq jp>` holds the operator uin.
fn decode_emoji_reply_tip(
    store: &EngineStore,
    group_id: u64,
    content: &str,
) -> Option<ControlEvent> {
    let user_id = first_attr_u64(content, "<qq ", "jp").filter(|&u| u > 0)?;
    let seq = first_attr_u64(content, "<url ", "msgseq")?;
    let emoji_id = xml_attrs(content, "<face ", "id").next()?.to_string();
    let message_id = store
        .messages()
        .onebot_id_for_seq(ConversationId::Group { group_id }, seq)
        .ok()
        .flatten()?;
    Some(ControlEvent::Notice(NoticeEvent::GroupEmojiLike {
        group_id,
        user_id,
        message_id,
        likes: vec![EmojiLikeItem { emoji_id, count: 1 }],
    }))
}

/// Yields the double-quoted `name` attribute of every `tag` occurrence in a gray-tip XML string.
fn xml_attrs<'a>(xml: &'a str, tag: &'a str, name: &str) -> impl Iterator<Item = &'a str> + 'a {
    let needle = format!(" {name}=\"");
    xml.match_indices(tag).filter_map(move |(pos, _)| {
        let rest = &xml[pos..];
        let head = &rest[..rest.find('>').unwrap_or(rest.len())];
        let start = head.find(needle.as_str())? + needle.len();
        let len = head[start..].find('"')?;
        Some(&head[start..start + len])
    })
}

fn first_attr_u64(xml: &str, tag: &str, name: &str) -> Option<u64> {
    xml_attrs(xml, tag, name).next()?.parse().ok()
}

fn decode_json_gray_tip(group_id: Option<u64>, jtip: &Value) -> Option<ControlEvent> {
    if parse_u64_field(jtip, "busiId") != Some(BUSI_POKE) {
        return None;
    }
    let p = jtip
        .get("xmlToJsonParam")
        .and_then(|x| x.get("templParam"))
        .and_then(Value::as_object)?;
    let user_id = parse_param_u64(p.get("uin_str1"))?;
    let target_id = parse_param_u64(p.get("uin_str2"))?;
    Some(ControlEvent::Notice(NoticeEvent::Poke {
        group_id,
        user_id,
        target_id,
    }))
}

async fn decode_essence_element(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    el: &Value,
) -> Option<ControlEvent> {
    let seq = parse_u64_field(el, "msgSeq")?;
    let sub_type = essence_sub_type(el.get("isSetEssence"))?;
    let link = EssenceLink {
        seq,
        random: None,
        user_uids: Vec::new(),
    };
    essence_notice(store, bridge, group_id, link, sub_type).await
}

fn essence_sub_type(flag: Option<&Value>) -> Option<&'static str> {
    let set = match flag? {
        Value::Bool(b) => *b,
        other => parse_param_i64(Some(other))? != 0,
    };
    Some(if set { ESSENCE_ADD } else { ESSENCE_DELETE })
}

// Skips the notice when the host no longer returns the original message or its sender.
async fn essence_notice(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    link: EssenceLink,
    sub_type: &str,
) -> Option<ControlEvent> {
    let record = essence::group_record_by_seq(bridge, group_id, link.seq, link.random).await?;
    let conversation = ConversationId::Group { group_id };
    let view = persist_history_item(store, bridge, conversation, &record).await?;
    let sender_id = view.sender_uin?;
    let operator_id = essence_operator_id(store, bridge, group_id, &link, &view, sub_type)
        .await
        .unwrap_or(sender_id);
    Some(ControlEvent::Notice(NoticeEvent::Essence {
        group_id,
        sender_id,
        operator_id,
        message_id: view.onebot_id,
        sub_type: sub_type.into(),
    }))
}

// The operator is the mentioned user other than the sender, whatever order the tip lists them in.
async fn essence_operator_id(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    link: &EssenceLink,
    view: &MessageView,
    sub_type: &str,
) -> Option<u64> {
    if let Some(uid) = link.user_uids.iter().find(|uid| **uid != view.sender_uid) {
        return resolve_user(store, bridge, None, uid).await;
    }
    if !link.user_uids.is_empty() {
        return view.sender_uin;
    }
    if sub_type == ESSENCE_ADD {
        return essence::essence_operator(bridge, group_id, link.seq).await;
    }
    None
}

/// Marks a message recalled, parking `push` for later when the message is not stored yet.
fn claim_recall(store: &EngineStore, native_id: u64, push: Value) -> Option<MessageView> {
    let messages = store.messages();
    if let Some(view) = messages.mark_recalled(native_id).ok()? {
        return Some(view);
    }
    if messages.onebot_id_for_native(native_id).ok()?.is_none() {
        let named = store.take_early_recall(native_id).filter(names_operator);
        store.park_early_recall(native_id, named.unwrap_or(push));
    }
    // The inbound pipeline may have stored the message since the first attempt.
    let view = messages.mark_recalled(native_id).ok()??;
    let _ = store.take_early_recall(native_id);
    Some(view)
}

fn names_operator(push: &Value) -> bool {
    let uid = push.get("operatorUid").and_then(Value::as_str);
    uid.is_some_and(|uid| !uid.is_empty())
}

async fn decode_recall_event(
    store: &EngineStore,
    bridge: &BridgeHandle,
    raw: &Value,
) -> Option<ControlEvent> {
    let native_id = parse_u64_field(raw, "msgId")?;
    let view = claim_recall(store, native_id, raw.clone())?;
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
    let subject_uid = nested_str(item, "user1", "uid");
    let actor_uid = nested_str(item, "user2", "uid");

    match ntype {
        NOTIFY_INVITED_BY_MEMBER if status <= 1 => {
            let inviter = resolve_user(store, bridge, None, actor_uid).await?;
            Some(build_group_request(item, group_id, inviter, "invite"))
        }
        NOTIFY_INVITE_NEEDS_ADMIN | NOTIFY_JOIN_NEEDS_ADMIN if status <= 1 => {
            let joiner = resolve_user(store, bridge, None, subject_uid).await?;
            Some(build_group_request(item, group_id, joiner, "add"))
        }
        NOTIFY_SET_ADMIN | NOTIFY_ADMIN_REMOVED | NOTIFY_ADMIN_REMOVED_ADMIN => {
            Some(ControlEvent::Notice(NoticeEvent::GroupAdmin {
                group_id,
                user_id: resolve_user(store, bridge, None, subject_uid).await?,
                set: ntype == NOTIFY_SET_ADMIN,
            }))
        }
        NOTIFY_LEFT => {
            let user_id = resolve_user(store, bridge, None, subject_uid).await?;
            Some(group_decrease(group_id, user_id, user_id, "leave"))
        }
        NOTIFY_KICKED | NOTIFY_KICKED_ME => {
            let user_id = resolve_user(store, bridge, None, subject_uid).await?;
            let operator_id = resolve_user(store, bridge, None, actor_uid)
                .await
                .unwrap_or(user_id);
            let sub_type = if ntype == NOTIFY_KICKED {
                "kick"
            } else {
                "kick_me"
            };
            Some(group_decrease(group_id, user_id, operator_id, sub_type))
        }
        _ => None,
    }
}

fn group_decrease(group_id: u64, user_id: u64, operator_id: u64, sub_type: &str) -> ControlEvent {
    ControlEvent::Notice(NoticeEvent::GroupDecrease {
        group_id,
        user_id,
        operator_id,
        sub_type: sub_type.into(),
    })
}

fn nested_str<'a>(item: &'a Value, parent: &str, key: &str) -> &'a str {
    item.get(parent)
        .and_then(|u| u.get(key))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn build_group_request(item: &Value, group_id: u64, user_id: u64, sub_type: &str) -> ControlEvent {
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
        sub_type: sub_type.into(),
    })
}

// Requests from the host's doubtful list must be answered with the doubt flag set.
fn mark_doubtful(mut ev: ControlEvent, doubt: bool) -> ControlEvent {
    if let (true, ControlEvent::Request(RequestEvent::Group { flag, .. })) = (doubt, &mut ev) {
        flag.push(FRIEND_FLAG_SEP);
        flag.push('1');
    }
    ev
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
    if file_id.is_empty() {
        return;
    }
    let decode = decode_file_message(store, bridge, raw, file, file_id);
    if let Some(ev) = decode_once(dedup, format!("upload:{file_id}"), decode).await {
        let _ = tx.send(ev);
    }
}

async fn decode_file_message(
    store: &EngineStore,
    bridge: &BridgeHandle,
    raw: &Value,
    file: &Value,
    file_id: &str,
) -> Option<ControlEvent> {
    let group_id = parse_u64_field(raw, "peerUid")?;
    let sender_uid = raw
        .get("senderUid")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let user_id =
        resolve_user(store, bridge, parse_u64_field(raw, "senderUin"), sender_uid).await?;
    Some(ControlEvent::Notice(NoticeEvent::GroupUpload {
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
    }))
}

fn group_upload_dedup_key(raw: &Value) -> Option<String> {
    let file_id = raw.get("fileInfo")?.get("fileId")?.as_str()?;
    Some(format!("upload:{file_id}"))
}

/// Runs `decode` unless `key` is claimed, giving the key back when no event came out.
async fn decode_once(
    dedup: &StdMutex<NoticeDedup>,
    key: String,
    decode: impl Future<Output = Option<ControlEvent>>,
) -> Option<ControlEvent> {
    if !dedup.lock().is_ok_and(|mut g| g.record_new(key.clone())) {
        return None;
    }
    let event = decode.await;
    if event.is_none()
        && let Ok(mut held) = dedup.lock()
    {
        held.release(&key);
    }
    event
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

/// Like `resolve_user`, but may fall back to the group's member list for non-friends.
async fn resolve_member(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    raw_uin: Option<u64>,
    uid: &str,
) -> Option<u64> {
    if let Some(u) = raw_uin.filter(|&u| u > 0) {
        return Some(u);
    }
    resolve_group_member_uin(store, bridge, group_id, uid).await
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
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
    use tokio::task::JoinHandle;

    use super::*;
    use crate::identity::tests::member_list_host;
    use crate::media::tests::{CallLog, RpcLog, rpc_bridge, scripted_bridge};
    use crate::store::NewMessage;

    static SEQ: AtomicU64 = AtomicU64::new(1);

    const ESSENCE_LINK: &str =
        "https://qun.qq.com/essence/index?groupCode=555&msgSeq=1234&msgRandom=3000000001";

    fn essence_host(fn_name: &str, _args: &[Value]) -> Value {
        match fn_name {
            "getMsgsBySeqAndCount" => json!({ "result": 0, "errMsg": "", "msgList": [{
                "msgId": "88", "chatType": 2, "peerUid": "555", "senderUid": "u_sender",
                "senderUin": "10001", "msgSeq": "1234", "msgRandom": "3000000001",
                "msgTime": "1700000000", "elements": [{ "elementType": 1, "elementId": "e1",
                    "textElement": { "content": "hi", "atType": 0 } }] }] }),
            "getPskey" => json!({ "domainPskeyMap": { "qun.qq.com": "pk" }, "uin": "1" }),
            "fetchGroupEssenceList" => json!({ "result": 0, "errMsg": "", "essenceList": {
                "isEnd": true, "msgList": [{ "msgSeq": 1234, "addDigestUin": "30003" }] } }),
            _ => json!({ "result": 0, "errMsg": "" }),
        }
    }

    fn essence_tip(items: Value) -> Value {
        let body = json!({ "align": "center", "items": items }).to_string();
        json!({ "subElementType": 17, "jsonGrayTipElement": { "busiId": "2401", "jsonStr": body } })
    }

    async fn decode_essence(label: &str, gray: Value) -> (Option<ControlEvent>, CallLog, i32) {
        let db = tmp(label, "redb");
        let store = EngineStore::open(&db).expect("open");
        store
            .identities()
            .put(&[("u_op".into(), 20002)])
            .expect("put");
        let (bridge, log, tasks) = scripted_bridge(label, essence_host).await;
        let raw = json!({ "msgId": "900", "chatType": 2, "peerUid": "555" });
        let ev = decode_gray_tip_event(&store, &bridge, &raw, Some(555), &gray, None).await;
        let local = store.messages().onebot_id_for_native(88).expect("lookup");
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_file(&db);
        (ev, log, local.expect("original message stored"))
    }

    fn essence(operator_id: u64, message_id: i32, sub_type: &str) -> Option<ControlEvent> {
        Some(ControlEvent::Notice(NoticeEvent::Essence {
            group_id: 555,
            sender_id: 10001,
            operator_id,
            message_id,
            sub_type: sub_type.into(),
        }))
    }

    #[tokio::test]
    async fn essence_gray_tip_resolves_message_sender_and_operator() {
        let gray = essence_tip(json!([
            { "jp": ESSENCE_LINK, "txt": "消息", "type": "url" },
            { "type": "qq", "uid": "u_sender" },
            { "txt": "被", "type": "nor" },
            { "type": "qq", "uid": "u_op" },
            { "txt": "设为精华", "type": "nor" },
        ]));
        let (ev, _, local) = decode_essence("essence_tip", gray).await;
        assert_eq!(ev, essence(20002, local, "add"));
    }

    #[tokio::test]
    async fn watch_essence_element_reports_delete() {
        let gray = json!({ "subElementType": 7,
            "essenceElement": { "isSetEssence": 0, "msgSeq": "1234", "tinyId": "0" } });
        let (ev, log, local) = decode_essence("essence_el", gray).await;
        assert_eq!(ev, essence(10001, local, "delete"));
        let calls = log.lock().expect("log");
        assert!(
            calls
                .iter()
                .all(|(name, _)| name != "fetchGroupEssenceList")
        );
    }

    #[tokio::test]
    async fn watch_essence_element_reads_boolean_flag() {
        let cases = [
            ("essence_false", json!(false), 10001, "delete"),
            ("essence_true", json!(true), 30003, "add"),
        ];
        for (label, flag, operator, want) in cases {
            let gray = json!({ "subElementType": 7,
                "essenceElement": { "isSetEssence": flag, "msgSeq": "1234", "tinyId": "0" } });
            let (ev, _, local) = decode_essence(label, gray).await;
            assert_eq!(ev, essence(operator, local, want));
        }
        assert_eq!(essence_sub_type(None), None);
        assert_eq!(essence_sub_type(Some(&json!("x"))), None);
        assert_eq!(essence_sub_type(Some(&json!("1"))), Some(ESSENCE_ADD));
    }

    #[tokio::test]
    async fn essence_tip_without_users_asks_the_essence_list() {
        let gray = essence_tip(json!([{ "jp": ESSENCE_LINK, "txt": "消息", "type": "url" }]));
        let (ev, _, local) = decode_essence("essence_list_op", gray).await;
        assert_eq!(ev, essence(30003, local, "add"));
    }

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
    fn dedup_evicts_only_the_oldest_key() {
        let mut dedup = NoticeDedup::default();
        for n in 0..MAX_DEDUP_KEYS {
            assert!(dedup.record_new(format!("k{n}")));
        }
        assert!(dedup.record_new("overflow".into()));
        assert!(dedup.record_new("k0".into()));
        assert!(!dedup.record_new(format!("k{}", MAX_DEDUP_KEYS - 1)));
        assert!(!dedup.record_new("overflow".into()));
        assert_eq!(dedup.seen.len(), dedup.order.len());
    }

    #[test]
    fn decodes_poke_and_deduplicates_notify_snapshots() {
        let mut dedup = NoticeDedup::default();
        assert!(dedup.record_new("grp:100:seq1:1:7".into()));
        assert!(!dedup.record_new("grp:100:seq1:1:7".into()));

        let db = tmp("poke", "redb");
        let store = EngineStore::open(&db).expect("open");
        let xml = json!({
            "busiId": "1061",
            "templParam": { "uin_str1": "10001", "uin_str2": "20002" }
        });
        let ev = decode_xml_gray_tip(&store, Some(999), &xml).expect("poke notice");
        assert!(matches!(
            ev,
            ControlEvent::Notice(NoticeEvent::Poke {
                group_id: Some(999),
                user_id: 10001,
                target_id: 20002,
            })
        ));
        let _ = std::fs::remove_file(&db);
    }

    /// Store plus a fake host that knows no uid directly and lists `u_a`/`u_b` as members.
    struct Fixture {
        store: EngineStore,
        bridge: BridgeHandle,
        log: RpcLog,
        tasks: Vec<JoinHandle<()>>,
        db: PathBuf,
    }

    impl Fixture {
        async fn new(label: &str, pairs: &[(&str, u64)]) -> Self {
            let db = tmp(label, "redb");
            let store = EngineStore::open(&db).expect("open");
            let pairs: Vec<(String, u64)> =
                pairs.iter().map(|(u, n)| (u.to_string(), *n)).collect();
            store.identities().put(&pairs).expect("put");
            let (bridge, log, tasks) = rpc_bridge(label, member_list_host).await;
            Self {
                store,
                bridge,
                log,
                tasks,
                db,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.tasks.iter().for_each(JoinHandle::abort);
            let _ = std::fs::remove_file(&self.db);
        }
    }

    fn group_text(native_msg_id: u64, sender_uin: Option<u64>, msg_seq: Option<u64>) -> NewMessage {
        NewMessage {
            native_msg_id,
            conversation: ConversationId::Group { group_id: 555 },
            peer_uid: "555".into(),
            peer_name: String::new(),
            sender_uin,
            sender_uid: "u_s".into(),
            sender_name: "s".into(),
            sender_card: None,
            sender_role: None,
            msg_seq,
            temp_group_id: None,
            msg_time_ms: 1_700_000_000_000,
            segments: vec![],
        }
    }

    #[tokio::test]
    async fn decodes_input_status_by_uid_and_uin() {
        let fx = Fixture::new("typing", &[("u_peer", 1001)]).await;
        let typing = |from: &str| {
            json!({ "chatType": 1, "eventType": 1, "fromUin": from, "statusText": "对方正在输入...",
                "timestamp": "1700000000", "toUin": "u_self" })
        };
        let expected = |user_id| {
            Some(ControlEvent::Notice(NoticeEvent::InputStatus {
                user_id,
                group_id: None,
                status_text: "对方正在输入...".into(),
                event_type: 1,
            }))
        };
        let (store, bridge) = (&fx.store, &fx.bridge);
        let decode = |raw: Value| async move { decode_input_status(store, bridge, &raw).await };
        assert_eq!(decode(typing("u_peer")).await, expected(1001));
        assert_eq!(decode(typing("20002")).await, expected(20002));
        assert!(fx.log.lock().expect("log").is_empty());
        assert_eq!(decode(typing("u_missing")).await, None);
    }

    async fn ban(fx: &Fixture, shut: Value) -> Option<(u64, u64, i64, String)> {
        match decode_group_ban_gray_tip(&fx.store, &fx.bridge, 555, &shut).await {
            Some(ControlEvent::Notice(NoticeEvent::GroupBan {
                user_id,
                operator_id,
                duration,
                sub_type,
                ..
            })) => Some((user_id, operator_id, duration, sub_type)),
            _ => None,
        }
    }

    #[tokio::test]
    async fn decodes_member_whole_group_and_lift_bans() {
        let fx = Fixture::new("bans", &[("u_m", 4004), ("u_adm", 3003)]).await;
        let shut = |duration: &str, member: Value| json!({ "duration": duration, "member": member, "admin": { "uid": "u_adm" } });
        let row = |user, duration, sub_type: &str| Some((user, 3003, duration, sub_type.into()));
        let member = json!({ "uid": "u_m" });
        assert_eq!(
            ban(&fx, shut("600", member.clone())).await,
            row(4004, 600, "ban")
        );
        assert_eq!(ban(&fx, shut("0", member)).await, row(4004, 0, "lift_ban"));
        let everyone = json!({ "uid": "" });
        assert_eq!(
            ban(&fx, shut("268435455", everyone)).await,
            row(0, -1, "ban")
        );
        assert_eq!(
            ban(&fx, shut("0", Value::Null)).await,
            row(0, 0, "lift_ban")
        );
        let non_friend = json!({ "uid": "u_b" });
        assert_eq!(ban(&fx, shut("60", non_friend)).await, row(2002, 60, "ban"));
    }

    async fn increase(fx: &Fixture, grp: Value) -> Option<(String, u64, u64)> {
        match decode_group_gray_tip(&fx.store, &fx.bridge, 555, &grp, Some(9009)).await {
            Some(ControlEvent::Notice(NoticeEvent::GroupIncrease {
                sub_type,
                user_id,
                operator_id,
                ..
            })) => Some((sub_type, user_id, operator_id)),
            _ => None,
        }
    }

    #[tokio::test]
    async fn maps_member_add_show_type_to_sub_type() {
        let ids = [("u_j", 4004), ("u_i", 5005), ("u_adm", 3003)];
        let fx = Fixture::new("member_add", &ids).await;
        let add = |member_uid: &str, member_add: Value| json!({ "type": 1, "memberUid": member_uid, "adminUid": "u_adm", "memberAdd": member_add });
        let row = |sub_type: &str, user, op| Some((sub_type.into(), user, op));
        let direct = add("u_j", json!({ "showType": 0 }));
        assert_eq!(increase(&fx, direct).await, row("approve", 4004, 3003));
        let invited = json!({ "showType": 5,
            "otherInviteOther": { "invited": { "uid": "u_j" }, "inviter": { "uid": "u_i" } } });
        assert_eq!(
            increase(&fx, add("u_j", invited)).await,
            row("invite", 4004, 5005)
        );
        let scanned = json!({ "showType": 2,
            "otherAddByOtherQRCode": { "invited": { "uid": "u_j" }, "inviter": { "uid": "u_i" } } });
        assert_eq!(
            increase(&fx, add("", scanned)).await,
            row("invite", 4004, 5005)
        );
        let invited_me = json!({ "showType": 6, "otherInviteYou": { "uid": "u_i" } });
        assert_eq!(
            increase(&fx, add("u_j", invited_me)).await,
            row("invite", 4004, 5005)
        );
        let my_invite = json!({ "showType": 7, "youInviteOther": { "uid": "u_j" } });
        let by_me =
            json!({ "type": 1, "memberUid": "u_j", "adminUid": "", "memberAdd": my_invite });
        assert_eq!(increase(&fx, by_me).await, row("invite", 4004, 9009));
        let my_scan = json!({ "showType": 4, "youAddByOtherQRCode": { "uid": "u_i" } });
        assert_eq!(
            increase(&fx, add("", my_scan)).await,
            row("invite", 9009, 5005)
        );
        let already = add("u_j", json!({ "showType": 8 }));
        assert_eq!(increase(&fx, already).await, None);
        let legacy = json!({ "type": 1, "memberUid": "u_j", "adminUid": "u_adm" });
        assert_eq!(increase(&fx, legacy).await, row("approve", 4004, 3003));
    }

    const EMOJI_TIP: &str = "<gtip align=\"center\"><qq uin=\"u_op\" col=\"3\" jp=\"3794\"/><nor txt=\"回应了你的\"/><url jp= \"\" msgseq=\"74711\" col=\"3\" txt=\"消息:\"/><face type=\"1\" id=\"76\">  </face></gtip>";

    #[tokio::test]
    async fn decodes_emoji_reply_gray_tip() {
        let fx = Fixture::new("emoji_reply", &[]).await;
        let saved = fx
            .store
            .messages()
            .save(&group_text(9001, Some(10001), Some(74711)))
            .expect("save");
        let xml = |templ: Value, content: &str| json!({ "busiId": "1", "templId": templ, "content": content });
        let expected = Some(ControlEvent::Notice(NoticeEvent::GroupEmojiLike {
            group_id: 555,
            user_id: 3794,
            message_id: saved.onebot_id,
            likes: vec![EmojiLikeItem {
                emoji_id: "76".into(),
                count: 1,
            }],
        }));
        let decode = |xml: Value| decode_xml_gray_tip(&fx.store, Some(555), &xml);
        assert_eq!(decode(xml(json!("10382"), EMOJI_TIP)), expected);
        assert_eq!(decode(xml(json!(10382), EMOJI_TIP)), expected);
        let unknown_seq = EMOJI_TIP.replace("74711", "74712");
        assert_eq!(decode(xml(json!(10382), &unknown_seq)), None);
    }

    #[test]
    fn xml_attrs_reads_every_tag_occurrence() {
        let xml =
            "<gtip><qq uin=\"u_a\" jp=\"1\"/><nor txt=\"x\"/><qq uin=\"u_b\" jp=\"2\"/></gtip>";
        assert_eq!(xml_attrs(xml, "<qq ", "jp").collect::<Vec<_>>(), ["1", "2"]);
        assert_eq!(xml_attrs(xml, "<nor ", "jp").next(), None);
    }

    #[tokio::test]
    async fn reports_card_changes_against_stored_cards() {
        let fx = Fixture::new("cards", &[]).await;
        let change = |card: &str, deleted: bool| {
            json!({ "groupCode": "555", "changeType": 1, "members": {
                "u_a": { "uid": "u_a", "uin": "1001", "cardName": card, "isDelete": deleted } } })
        };
        let card = |old: &str, new: &str| {
            vec![ControlEvent::Notice(NoticeEvent::GroupCard {
                group_id: 555,
                user_id: 1001,
                card_new: new.into(),
                card_old: old.into(),
            })]
        };
        let (store, bridge) = (&fx.store, &fx.bridge);
        let members = |raw: Value| async move { card_events(store, bridge, &raw).await };
        assert!(members(change("A", false)).await.is_empty());
        assert_eq!(members(change("B", false)).await, card("A", "B"));
        assert!(members(change("C", true)).await.is_empty());
        let msg = |send_type: u64, name: &str| {
            json!({ "chatType": 2, "peerUid": "555", "sendType": send_type, "senderUin": "1001",
                "senderUid": "u_a", "sendMemberName": name, "msgTime": "4000000000",
                "elements": [{ "elementType": 1, "textElement": { "content": "x" } }] })
        };
        let sent = |raw: Value| async move { message_card_events(store, bridge, &raw).await };
        assert!(sent(msg(1, "C")).await.is_empty());
        assert_eq!(sent(msg(0, "C")).await, card("B", "C"));
    }

    #[tokio::test]
    async fn recall_reported_once_across_paths() {
        let fx = Fixture::new("recall_once", &[("u_op", 2002)]).await;
        fx.store
            .messages()
            .save(&group_text(777, Some(1001), None))
            .expect("save");
        let raw = json!({ "msgId": "777" });
        let rev = json!({ "origMsgSenderUid": "u_s", "operatorUid": "u_op" });
        let gray = decode_revoke_gray_tip(&fx.store, &fx.bridge, &raw, Some(555), &rev).await;
        let Some(ControlEvent::Notice(NoticeEvent::GroupRecall {
            user_id,
            operator_id,
            ..
        })) = gray
        else {
            panic!("gray recall, got {gray:?}");
        };
        assert_eq!((user_id, operator_id), (1001, 2002));
        let fallback = json!({ "chatType": 2, "peerUid": "555", "msgId": "777" });
        assert_eq!(
            decode_recall_event(&fx.store, &fx.bridge, &fallback).await,
            None
        );
    }

    #[tokio::test]
    async fn recall_of_an_unstored_message_waits_and_keeps_its_operator() {
        let fx = Fixture::new("recall_early", &[("u_op", 2002)]).await;
        let raw = json!({ "msgId": "780" });
        let rev = json!({ "origMsgSenderUid": "u_s", "operatorUid": "u_op" });
        let gray = decode_revoke_gray_tip(&fx.store, &fx.bridge, &raw, Some(555), &rev).await;
        assert_eq!(gray, None);
        let fallback = json!({ "chatType": 2, "peerUid": "555", "msgId": "780" });
        let listener = decode_recall_event(&fx.store, &fx.bridge, &fallback).await;
        assert_eq!(listener, None);

        fx.store
            .messages()
            .save(&group_text(780, Some(1001), None))
            .expect("save");
        let parked = fx.store.take_early_recall(780).expect("parked recall");
        let ev = decode_recall_event(&fx.store, &fx.bridge, &parked).await;
        let Some(ControlEvent::Notice(NoticeEvent::GroupRecall {
            user_id,
            operator_id,
            ..
        })) = ev
        else {
            panic!("parked recall, got {ev:?}");
        };
        assert_eq!((user_id, operator_id), (1001, 2002));
    }

    #[tokio::test]
    async fn listener_recall_reports_unclaimed_message() {
        let fx = Fixture::new("recall_listener", &[]).await;
        let saved = fx
            .store
            .messages()
            .save(&group_text(779, Some(1001), None))
            .expect("save");
        let raw = json!({ "chatType": 2, "peerUid": "555", "msgId": "779" });
        let ev = decode_recall_event(&fx.store, &fx.bridge, &raw).await;
        let Some(ControlEvent::Notice(NoticeEvent::GroupRecall {
            user_id,
            message_id,
            ..
        })) = ev
        else {
            panic!("listener recall, got {ev:?}");
        };
        assert_eq!((user_id, message_id), (1001, saved.onebot_id));
    }

    #[tokio::test]
    async fn gray_recall_with_unknown_sender_still_reports() {
        let fx = Fixture::new("recall_unknown", &[]).await;
        let saved = fx
            .store
            .messages()
            .save(&group_text(778, None, None))
            .expect("save");
        let raw = json!({ "msgId": "778" });
        let rev = json!({ "origMsgSenderUid": "u_unknown", "operatorUid": "" });
        let gray = decode_revoke_gray_tip(&fx.store, &fx.bridge, &raw, Some(555), &rev).await;
        assert_eq!(
            gray,
            Some(ControlEvent::Recall {
                onebot_id: saved.onebot_id,
                native_msg_id: 778,
                conversation: saved.conversation,
            })
        );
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

    #[tokio::test]
    async fn an_invite_reports_the_inviter() {
        let fx = Fixture::new("invite", &[("u_member", 1001), ("u_admin", 2002)]).await;
        let invite = decode_group_notify(&fx.store, &fx.bridge, &notify(1, 1)).await;
        let Some(ControlEvent::Request(RequestEvent::Group {
            user_id, sub_type, ..
        })) = invite
        else {
            panic!("invite, got {invite:?}");
        };
        assert_eq!((user_id, sub_type.as_str()), (2002, "invite"));
    }

    #[tokio::test]
    async fn a_failed_lookup_leaves_the_notice_reportable() {
        let fx = Fixture::new("release", &[]).await;
        let dedup = StdMutex::new(NoticeDedup::default());
        let item = notify(8, 1);
        let report = || {
            let decode = decode_group_notify(&fx.store, &fx.bridge, &item);
            decode_once(&dedup, group_notify_dedup_key(&item), decode)
        };
        assert_eq!(report().await, None);
        fx.store
            .identities()
            .put(&[("u_member".into(), 1001)])
            .expect("put");
        assert!(report().await.is_some());
        assert_eq!(report().await, None);
    }

    #[tokio::test]
    async fn the_answer_to_a_system_message_query_is_not_reported() {
        let db = tmp("query", "redb");
        let sock = tmp("query", "sock");
        let store = Arc::new(EngineStore::open(&db).expect("open"));
        let (_server, handle, _ev) = BridgeServer::bind(&sock).expect("bind");
        store
            .identities()
            .put(&[("u_member".into(), 1001)])
            .expect("put");
        let (tx, mut events) = broadcast::channel(4);
        let dedup = Arc::new(StdMutex::new(NoticeDedup::default()));
        let answer = json!({ "seq": "9", "doubt": false, "notifies": [notify(8, 1)] });
        spawn_group_notify(&store, &handle, &tx, &dedup, answer);
        let live = json!({ "doubt": false, "notifies": [notify(13, 1)] });
        spawn_group_notify(&store, &handle, &tx, &dedup, live);

        let first = events.recv().await.expect("live notice");
        let ControlEvent::Notice(NoticeEvent::GroupAdmin { set, .. }) = first else {
            panic!("admin change, got {first:?}");
        };
        assert!(!set, "only the live removal is news");
        assert!(events.try_recv().is_err());
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn mark_doubtful_appends_only_to_group_requests() {
        let request = |flag: &str| {
            ControlEvent::Request(RequestEvent::Group {
                group_id: 555,
                user_id: 1,
                comment: String::new(),
                flag: flag.into(),
                sub_type: "add".into(),
            })
        };
        let flag_of = |ev: ControlEvent| match ev {
            ControlEvent::Request(RequestEvent::Group { flag, .. }) => flag,
            other => panic!("not a group request: {other:?}"),
        };
        assert_eq!(
            flag_of(mark_doubtful(request("1|7|555"), true)),
            "1|7|555|1"
        );
        assert_eq!(flag_of(mark_doubtful(request("1|7|555"), false)), "1|7|555");
        let admin = ControlEvent::Notice(NoticeEvent::GroupAdmin {
            group_id: 555,
            user_id: 1,
            set: true,
        });
        assert_eq!(mark_doubtful(admin.clone(), true), admin);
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
