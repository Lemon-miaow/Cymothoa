use std::fs;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bridge::{BridgeError, BridgeHandle, RpcCall};
use control::{
    AccountAction, ControlData, ControlReply, ConversationId, ErrorCode, FileAction,
    GroupExtAction, MediaConfig, MessageAction, MessageView,
};
use serde_json::{Map, Value, json};

use crate::decode::{decode_raw_message, is_chat_record};
use crate::ext_chat_tools::svc_list;
use crate::ext_normalize::{
    attach_system_msg_uins, civil_year, group_file_bus_id, group_file_items, listed_group_files,
    next_file_page, normalize_at_all_remain, normalize_emoji_likes,
    normalize_friends_with_category, normalize_fs_info, normalize_group_bulletins,
    normalize_group_files, normalize_group_info, normalize_online_clients, normalize_shut_list,
    normalize_stranger_info, normalize_system_msg, normalize_user_status, system_msg_uids,
};
use crate::host_result::{bridge_error_code, host_rejection};
use crate::identity::{resolve_uid_to_uin, resolve_uids_to_uins, resolve_uin_to_uid};
use crate::media::{HOST_READ_GRACE, relay_staged_file, stage_single_file, sweep_stale_stage_dirs};
use crate::peer::{conversation_peer, message_peer, peer_json};
use crate::refs::resolve_segment_refs;
use crate::store::EngineStore;
use crate::stored_media::MediaCtx;

const EXT_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_COOKIE_DOMAIN: &str = "qun.qq.com";
const FILE_PAGE_SIZE: u64 = 50;
const MAX_FILE_PAGES: usize = 40;
/// Stays under the control client's 45 s request timeout.
const FILE_LIST_BUDGET: Duration = Duration::from_secs(35);
/// Fields the host fills in only when the request names them.
const GROUP_EXT_FIELDS: [&str; 32] = [
    "bindGuildId",
    "blacklistExpireTime",
    "companyId",
    "essentialMsgPrivilege",
    "essentialMsgSwitch",
    "fullGroupExpansionSeq",
    "fullGroupExpansionSwitch",
    "gangUpId",
    "groupAioBindGuildId",
    "groupBindGuildIds",
    "groupBindGuildSwitch",
    "groupExcludeGuildIds",
    "groupExtFlameData",
    "groupFlagPro1",
    "groupInfoExtSeq",
    "groupOwnerId",
    "groupSquareSwitch",
    "hasGroupCustomPortrait",
    "inviteRobotMemberExamine",
    "inviteRobotMemberSwitch",
    "inviteRobotSwitch",
    "isLimitGroupRtc",
    "lightCharNum",
    "luckyWord",
    "luckyWordId",
    "msgEventSeq",
    "qqMusicMedalSwitch",
    "reserve",
    "showPlayTogetherSwitch",
    "starId",
    "todoSeq",
    "viewedMsgDisappearTime",
];

pub struct ExtCtx<'a> {
    pub store: &'a EngineStore,
    pub bridge: &'a BridgeHandle,
    pub media_cfg: &'a MediaConfig,
    pub self_uid: Option<&'a str>,
    pub self_uin: Option<u64>,
    pub self_nick: &'a str,
}

impl<'a> ExtCtx<'a> {
    pub(crate) fn media(&self) -> MediaCtx<'a> {
        MediaCtx::new(self.store, self.bridge, self.media_cfg)
    }
}

/// Computes the DJB CSRF token (`bkn`) from `skey`.
pub fn compute_bkn(skey: &str) -> i32 {
    let mut hash: i32 = 5381;
    for byte in skey.bytes() {
        hash = hash.wrapping_add((hash << 5).wrapping_add(i32::from(byte)));
    }
    hash & 0x7fff_ffff
}

pub async fn execute_message_ext(
    store: &EngineStore,
    bridge: &BridgeHandle,
    media_cfg: &MediaConfig,
    action: MessageAction,
) -> ControlReply {
    match action {
        MessageAction::GetHistory {
            conversation,
            message_seq,
            count,
            reverse_order,
        } => {
            execute_get_history(
                store,
                bridge,
                conversation,
                message_seq,
                count,
                reverse_order,
            )
            .await
        }
        MessageAction::MarkRead { conversation } => {
            execute_mark_read(store, bridge, conversation).await
        }
        MessageAction::ForwardSingle { onebot_id, dst } => {
            execute_forward_single(store, bridge, onebot_id, dst).await
        }
        MessageAction::SendPoke {
            conversation,
            target_id,
        } => execute_send_poke(store, bridge, conversation, target_id).await,
        MessageAction::SetInputStatus {
            user_id,
            event_type,
        } => execute_input_status(store, bridge, user_id, event_type).await,
        MessageAction::OcrImage { path_or_url } => {
            let media = MediaCtx::new(store, bridge, media_cfg);
            execute_ocr_image(media, &path_or_url).await
        }
        other => execute_reaction(store, bridge, other).await,
    }
}

async fn execute_reaction(
    store: &EngineStore,
    bridge: &BridgeHandle,
    action: MessageAction,
) -> ControlReply {
    match action {
        MessageAction::SetEmojiLike {
            onebot_id,
            emoji_id,
            set,
        } => execute_emoji_like(store, bridge, onebot_id, &emoji_id, set).await,
        MessageAction::FetchEmojiLike {
            onebot_id,
            emoji_id,
            emoji_type,
            count,
            cookie,
        } => {
            let page = EmojiLikePage {
                emoji_id,
                emoji_type,
                count,
                cookie,
            };
            execute_fetch_emoji_like(store, bridge, onebot_id, page).await
        }
        MessageAction::ListEmojiLikes { onebot_id } => {
            execute_list_emoji_likes(store, bridge, onebot_id).await
        }
        _ => err(ErrorCode::Internal, "message action already handled"),
    }
}

fn history_call(
    peer: Value,
    message_seq: Option<u64>,
    count: u32,
    reverse_order: bool,
) -> (&'static str, Vec<Value>) {
    match message_seq.filter(|&s| s > 0) {
        None => ("getAioFirstViewLatestMsgs", vec![peer, json!(count)]),
        Some(seq) => (
            "getMsgsBySeqAndCount",
            vec![
                peer,
                json!(seq.to_string()),
                json!(count),
                json!(!reverse_order),
                json!(true),
            ],
        ),
    }
}

async fn execute_get_history(
    store: &EngineStore,
    bridge: &BridgeHandle,
    conversation: ConversationId,
    message_seq: Option<u64>,
    count: u32,
    reverse_order: bool,
) -> ControlReply {
    let Some(peer) = conversation_peer(store, bridge, conversation, None).await else {
        return err(ErrorCode::NotReady, "peer uid unresolved");
    };
    let (method, args) = history_call(peer_json(&peer), message_seq, count, reverse_order);
    let val = match call_svc(bridge, "msg", method, args).await {
        Ok(v) => v,
        Err(e) => return bridge_err(&e),
    };
    if let Some(reason) = host_rejection(&val) {
        return err(ErrorCode::HostRejected, reason);
    }
    let items = val
        .get("msgList")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut messages = persist_history_batch(store, bridge, conversation, items).await;
    if reverse_order {
        messages.reverse();
    }
    ControlReply::Ok(ControlData::Messages { messages })
}

/// Stores a history batch oldest seq first so in-batch reply targets exist, then returns host order.
async fn persist_history_batch(
    store: &EngineStore,
    bridge: &BridgeHandle,
    conversation: ConversationId,
    items: &[Value],
) -> Vec<MessageView> {
    let mut by_seq: Vec<(usize, &Value)> = items.iter().enumerate().collect();
    by_seq.sort_by_key(|(_, raw)| raw.get("msgSeq").and_then(value_u64).unwrap_or(0));
    let mut persisted = Vec::with_capacity(items.len());
    for (idx, item) in by_seq {
        if let Some(view) = persist_history_item(store, bridge, conversation, item).await {
            persisted.push((idx, view));
        }
    }
    persisted.sort_by_key(|(idx, _)| *idx);
    persisted.into_iter().map(|(_, view)| view).collect()
}

pub(crate) fn value_u64(val: &Value) -> Option<u64> {
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.parse().ok()))
}

pub(crate) async fn persist_history_item(
    store: &EngineStore,
    bridge: &BridgeHandle,
    conversation: ConversationId,
    raw: &Value,
) -> Option<MessageView> {
    if !is_chat_record(raw) {
        return None;
    }
    let mut decoded = decode_raw_message(raw).ok()?;
    if decoded.sender_uin.is_none() {
        decoded.sender_uin = resolve_uid_to_uin(store, bridge, &decoded.sender_uid).await;
    }
    resolve_segment_refs(store, bridge, conversation, &mut decoded.segments).await;
    let new_msg = decoded.into_new_message(conversation);
    store.messages().save(&new_msg).ok()
}

async fn execute_mark_read(
    store: &EngineStore,
    bridge: &BridgeHandle,
    conversation: ConversationId,
) -> ControlReply {
    let Some(peer) = conversation_peer(store, bridge, conversation, None).await else {
        return err(ErrorCode::NotReady, "peer uid unresolved");
    };
    svc_ack(bridge, "msg", "setMsgRead", vec![peer_json(&peer)]).await
}

async fn execute_send_poke(
    store: &EngineStore,
    bridge: &BridgeHandle,
    conversation: ConversationId,
    target_id: u64,
) -> ControlReply {
    let Some(peer) = conversation_peer(store, bridge, conversation, None).await else {
        return err(ErrorCode::NotFound, "user uid unresolved");
    };
    let (ConversationId::Group { group_id: chat_id } | ConversationId::Private { uin: chat_id }) =
        conversation;
    let args = vec![
        peer_json(&peer),
        json!(target_id.to_string()),
        json!(chat_id.to_string()),
    ];
    svc_ack(bridge, "helper", "sendPoke", args).await
}

async fn execute_input_status(
    store: &EngineStore,
    bridge: &BridgeHandle,
    user_id: u64,
    event_type: u32,
) -> ControlReply {
    let Some(uid) = resolve_uin_to_uid(store, bridge, user_id).await else {
        return err(ErrorCode::NotFound, "user uid unresolved");
    };
    svc_ack(
        bridge,
        "msg",
        "sendShowInputStatusReq",
        vec![json!(1), json!(event_type), json!(uid)],
    )
    .await
}

async fn execute_ocr_image(media: MediaCtx<'_>, path_or_url: &str) -> ControlReply {
    let staged = match stage_single_file(path_or_url, media).await {
        Ok(s) => s,
        Err(e) => return err(ErrorCode::InvalidArgument, e.to_string()),
    };
    let path = match relay_staged_file(media.bridge, &staged).await {
        Ok(path) => path,
        Err(e) => return err(ErrorCode::BridgeFailed, e.to_string()),
    };
    svc_call(media.bridge, "helper", "ocrImage", vec![json!(path)]).await
}

pub async fn execute_account_action(
    store: &EngineStore,
    bridge: &BridgeHandle,
    media_cfg: &MediaConfig,
    skeys: &SkeyCache,
    action: AccountAction,
) -> ControlReply {
    match action {
        AccountAction::GetStrangerInfo { user_id } => {
            execute_stranger_info(store, bridge, user_id).await
        }
        AccountAction::GetUserStatus { user_id } => {
            execute_user_status(store, bridge, user_id).await
        }
        AccountAction::SendLike { user_id, times } => {
            execute_send_like(store, bridge, user_id, times).await
        }
        AccountAction::DeleteFriend {
            user_id,
            temp_block,
            temp_both_del,
        } => execute_delete_friend(store, bridge, user_id, temp_block, temp_both_del).await,
        AccountAction::SetFriendRemark { user_id, remark } => {
            execute_set_remark(store, bridge, user_id, remark).await
        }
        AccountAction::GetFriendsWithCategory => {
            svc_map(bridge, "helper", "getFriendsWithCategory", vec![], |v| {
                normalize_friends_with_category(&v)
            })
            .await
        }
        other => {
            let media = MediaCtx::new(store, bridge, media_cfg);
            execute_self_account_action(media, skeys, other).await
        }
    }
}

async fn execute_self_account_action(
    media: MediaCtx<'_>,
    skeys: &SkeyCache,
    action: AccountAction,
) -> ControlReply {
    let bridge = media.bridge;
    match action {
        AccountAction::SetSelfProfile {
            nickname,
            company,
            email,
            college,
            personal_note,
            sex,
        } => {
            let mut body = json!({
                "nick": nickname, "company": company, "email": email,
                "college": college, "longNick": personal_note,
            });
            if let Some(sex) = sex {
                body["sex"] = json!(sex);
            }
            svc_ack(bridge, "profile", "modifySelfProfile", vec![body]).await
        }
        AccountAction::SetSelfAvatar { path_or_url } => {
            execute_set_avatar(media, &path_or_url).await
        }
        AccountAction::GetCookies { domain } => execute_cookies(bridge, skeys, &domain).await,
        AccountAction::GetCsrfToken { .. } => execute_csrf_token(bridge, skeys).await,
        AccountAction::GetOnlineClients => {
            svc_map(bridge, "msg", "getOnLineDev", vec![], |v| {
                normalize_online_clients(&v)
            })
            .await
        }
        AccountAction::CleanCache => execute_clean_cache(media.cfg),
        AccountAction::SetLongNick { long_nick } => {
            svc_ack(bridge, "profile", "setLongNick", vec![json!(long_nick)]).await
        }
        _ => err(ErrorCode::Internal, "account action already handled"),
    }
}

async fn execute_stranger_info(
    store: &EngineStore,
    bridge: &BridgeHandle,
    user_id: u64,
) -> ControlReply {
    let (uid, raw) = match fetch_profile(store, bridge, user_id).await {
        Ok(profile) => profile,
        Err(failure) => return failure,
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now_year = civil_year(now.map_or(0, |d| d.as_secs()));
    ControlReply::Ok(ControlData::Json {
        value: normalize_stranger_info(user_id, &uid, &raw, now_year),
    })
}

async fn execute_user_status(
    store: &EngineStore,
    bridge: &BridgeHandle,
    user_id: u64,
) -> ControlReply {
    let raw = match fetch_profile(store, bridge, user_id).await {
        Ok((_, raw)) => raw,
        Err(failure) => return failure,
    };
    match normalize_user_status(&raw) {
        Some(value) => ControlReply::Ok(ControlData::Json { value }),
        None => err(
            ErrorCode::NotFound,
            format!("the host profile of user {user_id} carries no online status"),
        ),
    }
}

/// Returns the locally known uid, empty for strangers, with the raw host profile.
async fn fetch_profile(
    store: &EngineStore,
    bridge: &BridgeHandle,
    user_id: u64,
) -> Result<(String, Value), ControlReply> {
    let uid = resolve_uin_to_uid(store, bridge, user_id)
        .await
        .unwrap_or_default();
    let args = vec![json!(uid), json!(user_id.to_string())];
    let raw = match svc_value(bridge, "helper", "getUserDetail", args).await {
        Ok(raw) => raw,
        Err(ControlReply::Err {
            code: ErrorCode::BridgeFailed,
            message,
        }) if uid.is_empty() => {
            return Err(err(
                ErrorCode::NotFound,
                format!("user {user_id} not found: {message}"),
            ));
        }
        Err(failure) => return Err(failure),
    };
    if !has_object(&raw, &["core", "detail"]) {
        return Err(err(
            ErrorCode::NotFound,
            format!("user {user_id} profile not available from the host"),
        ));
    }
    Ok((uid, raw))
}

fn has_object(raw: &Value, keys: &[&str]) -> bool {
    keys.iter()
        .any(|k| raw.get(k).is_some_and(Value::is_object))
}

async fn execute_group_info(bridge: &BridgeHandle, group_id: u64) -> ControlReply {
    let args = vec![json!(group_id.to_string())];
    let raw = match svc_value(bridge, "helper", "getGroupDetail", args).await {
        Ok(raw) => raw,
        Err(failure) => return failure,
    };
    if !has_object(&raw, &["summary", "detail"]) {
        return err(ErrorCode::NotFound, format!("group {group_id} not found"));
    }
    ControlReply::Ok(ControlData::Json {
        value: normalize_group_info(group_id, &raw),
    })
}

async fn execute_group_info_ex(bridge: &BridgeHandle, group_id: u64) -> ControlReply {
    let mut info = match execute_group_info(bridge, group_id).await {
        ControlReply::Ok(ControlData::Json { value }) => value,
        failure => return failure,
    };
    let code = group_id.to_string();
    let filter: Map<String, Value> = GROUP_EXT_FIELDS
        .iter()
        .map(|field| ((*field).to_owned(), json!(1)))
        .collect();
    let args = vec![json!([code]), json!([]), Value::Object(filter), json!(true)];
    let mut raw = match svc_value(bridge, "group", "getGroupExt0xEF0Info", args).await {
        Ok(raw) => raw,
        Err(failure) => return failure,
    };
    let entry = raw.pointer_mut(&format!("/result/groupExtInfos/{code}"));
    let (Some(Value::Object(extended)), Some(info_fields)) = (entry, info.as_object_mut()) else {
        return err(
            ErrorCode::HostRejected,
            "host returned no extended group info",
        );
    };
    info_fields.append(extended);
    ControlReply::Ok(ControlData::Json { value: info })
}

async fn execute_send_like(
    store: &EngineStore,
    bridge: &BridgeHandle,
    user_id: u64,
    times: u32,
) -> ControlReply {
    let Some(uid) = resolve_uin_to_uid(store, bridge, user_id).await else {
        return err(ErrorCode::NotFound, "user uid unresolved");
    };
    svc_ack(
        bridge,
        "profile_like",
        "setBuddyProfileLike",
        vec![json!({
            "friendUid": uid,
            "sourceId": 71,
            "doLikeCount": times,
            "doLikeTollCount": 0,
        })],
    )
    .await
}

async fn execute_delete_friend(
    store: &EngineStore,
    bridge: &BridgeHandle,
    user_id: u64,
    temp_block: bool,
    temp_both_del: bool,
) -> ControlReply {
    let Some(uid) = resolve_uin_to_uid(store, bridge, user_id).await else {
        return err(ErrorCode::NotFound, "user uid unresolved");
    };
    svc_ack(
        bridge,
        "buddy",
        "delBuddy",
        vec![json!({
            "friendUid": uid,
            "tempBlock": temp_block,
            "tempBothDel": temp_both_del,
        })],
    )
    .await
}

async fn execute_set_remark(
    store: &EngineStore,
    bridge: &BridgeHandle,
    user_id: u64,
    remark: String,
) -> ControlReply {
    let Some(uid) = resolve_uin_to_uid(store, bridge, user_id).await else {
        return err(ErrorCode::NotFound, "user uid unresolved");
    };
    set_buddy_remark(bridge, &uid, &remark).await
}

pub(crate) async fn set_buddy_remark(
    bridge: &BridgeHandle,
    uid: &str,
    remark: &str,
) -> ControlReply {
    svc_ack(
        bridge,
        "buddy",
        "setBuddyRemark",
        vec![json!({ "uid": uid, "remark": remark })],
    )
    .await
}

async fn execute_set_avatar(media: MediaCtx<'_>, path_or_url: &str) -> ControlReply {
    let staged = match stage_single_file(path_or_url, media).await {
        Ok(s) => s,
        Err(e) => return err(ErrorCode::InvalidArgument, e.to_string()),
    };
    let path = match relay_staged_file(media.bridge, &staged).await {
        Ok(path) => path,
        Err(e) => return err(ErrorCode::BridgeFailed, e.to_string()),
    };
    svc_ack(media.bridge, "profile", "setHeader", vec![json!(path)]).await
}

pub async fn execute_group_ext(
    store: &EngineStore,
    bridge: &BridgeHandle,
    media_cfg: &MediaConfig,
    action: GroupExtAction,
) -> ControlReply {
    match action {
        GroupExtAction::GetGroupInfo { group_id } => execute_group_info(bridge, group_id).await,
        GroupExtAction::GetGroupInfoEx { group_id } => {
            execute_group_info_ex(bridge, group_id).await
        }
        GroupExtAction::SetWholeBan { group_id, enable } => {
            svc_ack(
                bridge,
                "group",
                "setGroupShutUp",
                vec![json!(group_id.to_string()), json!(enable)],
            )
            .await
        }
        GroupExtAction::SetAdmin {
            group_id,
            user_id,
            enable,
        } => execute_set_admin(store, bridge, group_id, user_id, enable).await,
        GroupExtAction::Leave {
            group_id,
            is_dismiss,
        } => {
            let method = if is_dismiss {
                "destroyGroup"
            } else {
                "quitGroup"
            };
            svc_ack(bridge, "group", method, vec![json!(group_id.to_string())]).await
        }
        GroupExtAction::SetRemark { group_id, remark } => {
            svc_ack(
                bridge,
                "group",
                "modifyGroupRemark",
                vec![json!(group_id.to_string()), json!(remark)],
            )
            .await
        }
        other => execute_group_ext_queries(store, bridge, media_cfg, other).await,
    }
}

async fn execute_set_admin(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    user_id: u64,
    enable: bool,
) -> ControlReply {
    let Some(uid) = resolve_uin_to_uid(store, bridge, user_id).await else {
        return err(ErrorCode::NotFound, "member uid unresolved");
    };
    let role = if enable { 3 } else { 2 };
    svc_ack(
        bridge,
        "group",
        "modifyMemberRole",
        vec![json!(group_id.to_string()), json!(uid), json!(role)],
    )
    .await
}

async fn execute_group_ext_queries(
    store: &EngineStore,
    bridge: &BridgeHandle,
    media_cfg: &MediaConfig,
    action: GroupExtAction,
) -> ControlReply {
    match action {
        GroupExtAction::GetHonorInfo { .. } => err(
            ErrorCode::Unsupported,
            "group honor lists are not exposed by the host kernel; getGroupHonorList only returns this account's own badge ids",
        ),
        GroupExtAction::GetAtAllRemain { group_id } => {
            svc_map(
                bridge,
                "group",
                "getGroupRemainAtTimes",
                vec![json!(group_id.to_string())],
                |v| normalize_at_all_remain(&v),
            )
            .await
        }
        GroupExtAction::GetShutList { group_id } => {
            svc_map(
                bridge,
                "helper",
                "getGroupShutList",
                vec![json!(group_id.to_string())],
                |v| normalize_shut_list(&v),
            )
            .await
        }
        GroupExtAction::GetSystemMsg { doubt } => execute_system_msg(store, bridge, doubt).await,
        other => execute_group_essence_and_notice(store, bridge, media_cfg, other).await,
    }
}

async fn execute_system_msg(
    store: &EngineStore,
    bridge: &BridgeHandle,
    doubt: bool,
) -> ControlReply {
    let raw = match svc_value(bridge, "helper", "getSystemMsg", vec![json!(doubt)]).await {
        Ok(raw) => raw,
        Err(failure) => return failure,
    };
    let mut value = normalize_system_msg(&raw);
    let uins = resolve_uids_to_uins(store, bridge, &system_msg_uids(&value)).await;
    attach_system_msg_uins(&mut value, &uins);
    ControlReply::Ok(ControlData::Json { value })
}

async fn execute_group_essence_and_notice(
    store: &EngineStore,
    bridge: &BridgeHandle,
    media_cfg: &MediaConfig,
    action: GroupExtAction,
) -> ControlReply {
    match action {
        GroupExtAction::GetEssenceList { group_id } => {
            crate::essence::execute_essence_list(store, bridge, group_id).await
        }
        GroupExtAction::SetEssence { onebot_id } => {
            crate::essence::execute_essence_op(store, bridge, onebot_id, "addGroupEssence").await
        }
        GroupExtAction::DeleteEssence { onebot_id } => {
            crate::essence::execute_essence_op(store, bridge, onebot_id, "removeGroupEssence").await
        }
        GroupExtAction::DeleteEssenceBySeq {
            group_id,
            msg_seq,
            msg_random,
        } => crate::essence::remove_by_seq(bridge, group_id, &msg_seq, &msg_random).await,
        GroupExtAction::GetNotice { group_id } => {
            let args = vec![json!(group_id.to_string())];
            svc_map(bridge, "helper", "getGroupBulletins", args, |v| {
                normalize_group_bulletins(&v)
            })
            .await
        }
        GroupExtAction::SendNotice {
            group_id,
            content,
            image,
            pinned,
            confirm_required,
        } => {
            let draft = NoticeDraft {
                content,
                image,
                pinned,
                confirm_required,
            };
            let media = MediaCtx::new(store, bridge, media_cfg);
            execute_send_notice(media, group_id, draft).await
        }
        GroupExtAction::DeleteNotice {
            group_id,
            notice_id,
        } => {
            let args = vec![json!(group_id.to_string()), json!(notice_id)];
            svc_ack(bridge, "helper", "deleteGroupBulletin", args).await
        }
        _ => err(ErrorCode::Internal, "group ext action already handled"),
    }
}

struct NoticeDraft {
    content: String,
    image: Option<String>,
    pinned: bool,
    confirm_required: bool,
}

async fn execute_send_notice(
    media: MediaCtx<'_>,
    group_id: u64,
    draft: NoticeDraft,
) -> ControlReply {
    let bridge = media.bridge;
    let staged = match draft.image.as_deref().filter(|s| !s.is_empty()) {
        Some(src) => match stage_single_file(src, media).await {
            Ok(s) => Some(s),
            Err(e) => return err(ErrorCode::InvalidArgument, e.to_string()),
        },
        None => None,
    };
    let img_arg = match &staged {
        Some(s) => match relay_staged_file(bridge, s).await {
            Ok(path) => json!(path),
            Err(e) => return err(ErrorCode::BridgeFailed, e.to_string()),
        },
        None => Value::Null,
    };
    let args = vec![
        json!(group_id.to_string()),
        json!(draft.content),
        img_arg,
        json!(u8::from(draft.pinned)),
        json!(u8::from(draft.confirm_required)),
    ];
    svc_ack(bridge, "helper", "publishGroupBulletin", args).await
}

pub(crate) async fn execute_file_action(ctx: &ExtCtx<'_>, action: FileAction) -> ControlReply {
    let bridge = ctx.bridge;
    match action {
        FileAction::GetFsInfo { group_id } => {
            svc_map(
                bridge,
                "helper",
                "getGroupFsInfo",
                vec![json!(group_id.to_string())],
                |v| normalize_fs_info(&v),
            )
            .await
        }
        FileAction::GetFiles {
            group_id,
            folder_id,
            limit,
        } => execute_get_files(ctx, group_id, &folder_id.unwrap_or_default(), limit).await,
        FileAction::CreateFolder { group_id, name } => {
            let args = vec![json!(group_id.to_string()), json!(name)];
            svc_checked(bridge, "rich_media", "createGroupFolder", args, |v| {
                let value = v.get("resultWithGroupItem").cloned().unwrap_or(Value::Null);
                ControlData::Json { value }
            })
            .await
        }
        other => execute_file_mutations(bridge, other).await,
    }
}

async fn execute_get_files(
    ctx: &ExtCtx<'_>,
    group_id: u64,
    folder_id: &str,
    limit: Option<u32>,
) -> ControlReply {
    let limit = limit.map_or(usize::MAX, |n| n as usize);
    let deadline = Instant::now() + FILE_LIST_BUDGET;
    let mut items = Vec::new();
    let mut start = 0;
    for _ in 0..MAX_FILE_PAGES {
        let page = match fetch_file_page(ctx.bridge, group_id, folder_id, start, deadline).await {
            Ok(page) => page,
            Err(failure) => return failure,
        };
        items.extend_from_slice(group_file_items(&page));
        match next_file_page(&page, start) {
            Some(next) if items.len() < limit => start = next,
            _ => {
                items.truncate(limit);
                ctx.store
                    .remember_listed_files(listed_group_files(group_id, &items));
                let value = normalize_group_files(group_id, &json!({ "item": items }));
                return ControlReply::Ok(ControlData::Json { value });
            }
        }
    }
    err(
        ErrorCode::LimitExceeded,
        format!("group file list exceeds {MAX_FILE_PAGES} pages"),
    )
}

async fn fetch_file_page(
    bridge: &BridgeHandle,
    group_id: u64,
    folder_id: &str,
    start: u64,
    deadline: Instant,
) -> Result<Value, ControlReply> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(err(
            ErrorCode::LimitExceeded,
            "group file list paging ran out of time",
        ));
    }
    let form = json!({
        "sortType": 1,
        "fileCount": FILE_PAGE_SIZE,
        "startIndex": start,
        "sortOrder": 2,
        "showOnlinedocFolder": 0,
        "folderId": folder_id,
    });
    let call = RpcCall::ServiceCall {
        service: "helper".into(),
        fn_name: "getGroupFileList".into(),
        args: vec![json!(group_id.to_string()), form],
    };
    let page = bridge
        .call(call, remaining.min(EXT_RPC_TIMEOUT))
        .await
        .map_err(|e| bridge_err(&e))?;
    let ret_code = page.get("retCode").and_then(Value::as_i64).unwrap_or(0);
    let rejection = host_rejection(&page)
        .or_else(|| (ret_code != 0).then(|| format!("getGroupFileList retCode={ret_code}")));
    match rejection {
        Some(reason) => Err(err(ErrorCode::HostRejected, reason)),
        None => Ok(page),
    }
}

type FileCall = (&'static str, Vec<Value>);

async fn execute_file_mutations(bridge: &BridgeHandle, action: FileAction) -> ControlReply {
    match file_mutation_call(bridge, action).await {
        Ok((method, args)) => svc_ack(bridge, "rich_media", method, args).await,
        Err(failure) => failure,
    }
}

async fn file_mutation_call(
    bridge: &BridgeHandle,
    action: FileAction,
) -> Result<FileCall, ControlReply> {
    match action {
        FileAction::DeleteFolder {
            group_id,
            folder_id,
        } => Ok((
            "deleteGroupFolder",
            vec![json!(group_id.to_string()), json!(folder_id)],
        )),
        FileAction::RenameFolder {
            group_id,
            folder_id,
            name,
        } => Ok((
            "renameGroupFolder",
            vec![json!(group_id.to_string()), json!(folder_id), json!(name)],
        )),
        FileAction::TransFile { group_id, file_id } => Ok((
            "transGroupFile",
            vec![json!(group_id.to_string()), json!(file_id)],
        )),
        other => bus_file_call(bridge, other).await,
    }
}

async fn bus_file_call(
    bridge: &BridgeHandle,
    action: FileAction,
) -> Result<FileCall, ControlReply> {
    match action {
        FileAction::DeleteFile {
            group_id,
            file_id,
            busid,
        } => {
            let bus_id = match busid.and_then(|id| u64::try_from(id).ok()) {
                Some(id) if id > 0 => id,
                _ => fetch_bus_id(bridge, group_id, &file_id).await?,
            };
            let group = json!(group_id.to_string());
            Ok((
                "deleteGroupFile",
                vec![group, json!([bus_id]), json!([file_id])],
            ))
        }
        FileAction::MoveFile {
            group_id,
            file_id,
            parent_dir,
            target_dir,
        } => {
            let bus_id = fetch_bus_id(bridge, group_id, &file_id).await?;
            let mut args = vec![json!(group_id.to_string()), json!([bus_id])];
            args.extend([json!([file_id]), json!(parent_dir), json!(target_dir)]);
            Ok(("moveGroupFile", args))
        }
        FileAction::RenameFile {
            group_id,
            file_id,
            parent_dir,
            name,
        } => {
            let bus_id = fetch_bus_id(bridge, group_id, &file_id).await?;
            let mut args = vec![json!(group_id.to_string()), json!(bus_id)];
            args.extend([json!(file_id), json!(parent_dir), json!(name)]);
            Ok(("renameGroupFile", args))
        }
        _ => Err(err(ErrorCode::Internal, "file action already handled")),
    }
}

async fn fetch_bus_id(
    bridge: &BridgeHandle,
    group_id: u64,
    file_id: &str,
) -> Result<u64, ControlReply> {
    let args = vec![json!(group_id.to_string()), json!(file_id)];
    let raw = svc_value(bridge, "rich_media", "getGroupFileInfo", args).await?;
    group_file_bus_id(&raw, file_id).ok_or_else(|| {
        err(
            ErrorCode::NotFound,
            format!("the host returned no bus id for group file {file_id}"),
        )
    })
}

/// Classifies a reaction id: ids longer than three digits are Unicode emoji (type 2), the rest QQ faces.
pub(crate) fn emoji_type(emoji_id: &str) -> &'static str {
    if emoji_id.len() > 3 { "2" } else { "1" }
}

pub(crate) async fn emoji_target(
    store: &EngineStore,
    bridge: &BridgeHandle,
    onebot_id: i32,
) -> Result<(Value, String), ControlReply> {
    let Ok(Some(msg)) = store.messages().get_by_onebot_id(onebot_id) else {
        return Err(err(ErrorCode::NotFound, "message not found"));
    };
    let Some(seq) = msg.msg_seq else {
        return Err(err(ErrorCode::NotFound, "message has no seq"));
    };
    let Some(peer) = message_peer(store, bridge, &msg).await else {
        return Err(err(ErrorCode::NotReady, "peer uid unresolved"));
    };
    Ok((peer_json(&peer), seq.to_string()))
}

async fn execute_emoji_like(
    store: &EngineStore,
    bridge: &BridgeHandle,
    onebot_id: i32,
    emoji_id: &str,
    set: bool,
) -> ControlReply {
    let (peer, seq) = match emoji_target(store, bridge, onebot_id).await {
        Ok(target) => target,
        Err(failure) => return failure,
    };
    let kind = emoji_type(emoji_id);
    let args = vec![peer, json!(seq), json!(emoji_id), json!(kind), json!(set)];
    svc_ack(bridge, "msg", "setMsgEmojiLikes", args).await
}

struct EmojiLikePage {
    emoji_id: String,
    emoji_type: Option<String>,
    count: u32,
    cookie: String,
}

async fn execute_fetch_emoji_like(
    store: &EngineStore,
    bridge: &BridgeHandle,
    onebot_id: i32,
    page: EmojiLikePage,
) -> ControlReply {
    let (peer, seq) = match emoji_target(store, bridge, onebot_id).await {
        Ok(target) => target,
        Err(failure) => return failure,
    };
    let default_type = emoji_type(&page.emoji_id);
    let args = vec![
        peer,
        json!(seq),
        json!(page.emoji_id),
        json!(page.emoji_type.as_deref().unwrap_or(default_type)),
        json!(page.cookie),
        json!(false),
        json!(page.count),
    ];
    svc_call(bridge, "msg", "getMsgEmojiLikesList", args).await
}

async fn execute_list_emoji_likes(
    store: &EngineStore,
    bridge: &BridgeHandle,
    onebot_id: i32,
) -> ControlReply {
    let Ok(Some(msg)) = store.messages().get_by_onebot_id(onebot_id) else {
        return err(ErrorCode::NotFound, "message not found");
    };
    let Some(peer) = message_peer(store, bridge, &msg).await else {
        return err(ErrorCode::NotReady, "peer uid unresolved");
    };
    let args = vec![peer_json(&peer), json!([msg.native_msg_id.to_string()])];
    let records = match svc_list(bridge, "msg", "getMsgsByMsgId", args, "/msgList").await {
        Ok(records) => records,
        Err(failure) => return failure,
    };
    match records.first() {
        Some(record) => ControlReply::Ok(ControlData::Json {
            value: normalize_emoji_likes(record),
        }),
        None => err(ErrorCode::NotFound, "message not found on host"),
    }
}

async fn execute_forward_single(
    store: &EngineStore,
    bridge: &BridgeHandle,
    onebot_id: i32,
    dst: ConversationId,
) -> ControlReply {
    let Ok(Some(msg)) = store.messages().get_by_onebot_id(onebot_id) else {
        return err(ErrorCode::NotFound, "message not found");
    };
    let (Some(src_peer), Some(dst_peer)) = (
        message_peer(store, bridge, &msg).await,
        conversation_peer(store, bridge, dst, None).await,
    ) else {
        return err(ErrorCode::NotReady, "peer uid unresolved");
    };
    let args = vec![
        json!(msg.native_msg_id.to_string()),
        peer_json(&src_peer),
        peer_json(&dst_peer),
    ];
    svc_ack(bridge, "helper", "forwardSingle", args).await
}

async fn execute_cookies(bridge: &BridgeHandle, skeys: &SkeyCache, domain: &str) -> ControlReply {
    let target = match domain.trim() {
        "" => DEFAULT_COOKIE_DOMAIN,
        trimmed => trimmed,
    };
    let (uin, skey) = match skeys.get_or_fetch(bridge).await {
        Ok(pair) => pair,
        Err(reply) => return reply,
    };
    let pskey = match fetch_pskey(bridge, target).await {
        Ok(pskey) => pskey,
        Err(reply) => return reply,
    };
    let cookies = format!("uin=o{uin}; skey={skey}; p_uin=o{uin}; p_skey={pskey}");
    ControlReply::Ok(ControlData::Json {
        value: json!({ "cookies": cookies, "bkn": compute_bkn(&skey) }),
    })
}

async fn execute_csrf_token(bridge: &BridgeHandle, skeys: &SkeyCache) -> ControlReply {
    match skeys.get_or_fetch(bridge).await {
        Ok((_, skey)) => ControlReply::Ok(ControlData::Json {
            value: json!({ "token": compute_bkn(&skey) }),
        }),
        Err(reply) => reply,
    }
}

const SKEY_TTL: Duration = Duration::from_secs(600);
/// Leaves room for an skey and a p_skey call of 15 s each inside the 45 s control timeout.
const SKEY_GATE_WAIT: Duration = Duration::from_secs(14);

type SkeyOutcome = Result<(String, String), ControlReply>;

/// Single-flight skey cache that every login change invalidates.
#[derive(Default)]
pub struct SkeyCache {
    slot: std::sync::Mutex<SkeySlot>,
    fetch_gate: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct SkeySlot {
    epoch: u64,
    last: Option<(SkeyOutcome, Instant)>,
}

impl SkeyCache {
    pub fn clear(&self) {
        if let Ok(mut slot) = self.slot.lock() {
            slot.epoch += 1;
            slot.last = None;
        }
    }

    async fn get_or_fetch(&self, bridge: &BridgeHandle) -> SkeyOutcome {
        let asked_at = Instant::now();
        let gate = tokio::time::timeout(SKEY_GATE_WAIT, self.fetch_gate.lock());
        let Ok(_gate) = gate.await else {
            return Err(err(
                ErrorCode::BridgeFailed,
                "an earlier skey request is still waiting for the host",
            ));
        };
        let (epoch, known) = self.known_since(asked_at);
        if let Some(outcome) = known {
            return outcome;
        }
        let outcome = fetch_skey(bridge).await;
        self.store(epoch, &outcome);
        outcome
    }

    /// A failure only answers callers that were already waiting when it happened.
    fn known_since(&self, asked_at: Instant) -> (Option<u64>, Option<SkeyOutcome>) {
        let Ok(slot) = self.slot.lock() else {
            return (None, None);
        };
        let known = slot.last.as_ref().filter(|(outcome, at)| match outcome {
            Ok(_) => at.elapsed() < SKEY_TTL,
            Err(_) => *at >= asked_at,
        });
        (Some(slot.epoch), known.map(|(outcome, _)| outcome.clone()))
    }

    /// Drops a reply that raced with a login change so it cannot outlive the old account.
    fn store(&self, epoch: Option<u64>, outcome: &SkeyOutcome) {
        let Ok(mut slot) = self.slot.lock() else {
            return;
        };
        if epoch == Some(slot.epoch) {
            slot.last = Some((outcome.clone(), Instant::now()));
        }
    }
}

async fn fetch_skey(bridge: &BridgeHandle) -> SkeyOutcome {
    let raw = svc_value(bridge, "helper", "getSkey", vec![]).await?;
    let text = |key: &str| raw.get(key).and_then(Value::as_str).unwrap_or_default();
    let (uin, skey) = (text("uin"), text("skey"));
    if uin.is_empty() || skey.is_empty() {
        return Err(err(ErrorCode::HostRejected, "host returned no skey"));
    }
    Ok((uin.to_owned(), skey.to_owned()))
}

async fn fetch_pskey(bridge: &BridgeHandle, domain: &str) -> Result<String, ControlReply> {
    let raw = svc_value(bridge, "helper", "getPskey", vec![json!([domain])]).await?;
    let keys = raw.get("domainPskeyMap");
    let pskey = keys.and_then(|m| m.get(domain)).and_then(Value::as_str);
    match pskey.filter(|p| !p.is_empty()) {
        Some(pskey) => Ok(pskey.to_owned()),
        None => Err(err(
            ErrorCode::HostRejected,
            format!("host returned no p_skey for {domain}"),
        )),
    }
}

fn execute_clean_cache(media_cfg: &MediaConfig) -> ControlReply {
    let Some(dir) = media_cfg.cache_dir.as_deref() else {
        return ControlReply::Ok(ControlData::Ack);
    };
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if is_disposable(&entry) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    sweep_stale_stage_dirs(dir);
    ControlReply::Ok(ControlData::Ack)
}

/// Finished entries start with their message id; other files may still be read by a call or the host.
fn is_disposable(entry: &fs::DirEntry) -> bool {
    let Ok(meta) = entry.metadata() else {
        return false;
    };
    let name = entry.file_name();
    let finished = name
        .as_encoded_bytes()
        .first()
        .is_some_and(u8::is_ascii_digit);
    let age = meta.modified().ok().and_then(|t| t.elapsed().ok());
    meta.is_file() && (finished || age.is_some_and(|age| age >= HOST_READ_GRACE))
}

pub(crate) async fn call_svc(
    bridge: &BridgeHandle,
    service: &str,
    method: &str,
    args: Vec<Value>,
) -> Result<Value, BridgeError> {
    let call = RpcCall::ServiceCall {
        service: service.into(),
        fn_name: method.into(),
        args,
    };
    bridge.call(call, EXT_RPC_TIMEOUT).await
}

pub(crate) async fn svc_call(
    bridge: &BridgeHandle,
    service: &str,
    method: &str,
    args: Vec<Value>,
) -> ControlReply {
    svc_checked(bridge, service, method, args, |value| ControlData::Json {
        value,
    })
    .await
}

pub(crate) async fn svc_ack(
    bridge: &BridgeHandle,
    service: &str,
    method: &str,
    args: Vec<Value>,
) -> ControlReply {
    svc_checked(bridge, service, method, args, |_| ControlData::Ack).await
}

async fn svc_checked(
    bridge: &BridgeHandle,
    service: &str,
    method: &str,
    args: Vec<Value>,
    reply: impl FnOnce(Value) -> ControlData,
) -> ControlReply {
    match svc_value(bridge, service, method, args).await {
        Ok(raw) => ControlReply::Ok(reply(raw)),
        Err(failure) => failure,
    }
}

pub(crate) async fn svc_value(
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

pub(crate) async fn svc_map(
    bridge: &BridgeHandle,
    service: &str,
    method: &str,
    args: Vec<Value>,
    map: impl FnOnce(Value) -> Value,
) -> ControlReply {
    svc_checked(bridge, service, method, args, |raw| ControlData::Json {
        value: map(raw),
    })
    .await
}

pub(crate) fn bridge_err(e: &BridgeError) -> ControlReply {
    err(bridge_error_code(e), e.to_string())
}

pub(crate) fn err(code: ErrorCode, msg: impl Into<String>) -> ControlReply {
    ControlReply::Err {
        code,
        message: msg.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bridge::RpcReply;
    use tokio::task::JoinHandle;

    use control::MessageSegment;

    use super::*;
    use crate::ext_chat_tools::tests::Fixture;
    use crate::media::tests::{
        RemoteFiles, ReplyScript, age_entry, remote_bridge, reply_bridge, rpc_bridge,
        scripted_bridge, split_dirs,
    };
    use crate::store::NewMessage;

    fn file_page(start: u64) -> Value {
        let count = if start == 0 { 50 } else { 10 };
        let items: Vec<Value> = (start..start + count)
            .map(|i| {
                json!({ "type": 1, "fileInfo": { "fileId": format!("/f{i}"), "fileName": "n",
                    "fileModelId": format!("m{i}"), "fileSize": "7" } })
            })
            .collect();
        json!({
            "retCode": 0, "isEnd": start != 0, "nextIndex": start + count,
            "allFileCount": 60, "item": items
        })
    }

    fn history_msg(id: &str, seq: &str, element: Value) -> Value {
        json!({
            "msgId": id, "msgSeq": seq, "chatType": 2, "peerUid": "900", "senderUid": "u1",
            "senderUin": "11", "msgTime": "1700000000", "elements": [element]
        })
    }

    fn action_host(fn_name: &str, args: &[Value]) -> Value {
        match fn_name {
            "getGroupFileList" => file_page(args[1]["startIndex"].as_u64().unwrap_or(0)),
            "getAioFirstViewLatestMsgs" => json!({ "result": 0, "msgList": [
                history_msg("2", "11", json!({ "elementType": 7, "replyElement": { "replayMsgId": "1" } })),
                history_msg("1", "10", json!({ "elementType": 1, "textElement": { "content": "a" } })),
            ] }),
            _ => json!({ "result": 0 }),
        }
    }

    fn rejecting_host(fn_name: &str, _args: &[Value]) -> Value {
        match fn_name {
            "getGroupFileList" => json!({ "retCode": -1, "retMsg": "x" }),
            _ => json!({ "result": 1, "errMsg": "x" }),
        }
    }

    #[test]
    fn clean_cache_keeps_only_recently_staged_copies() {
        let (base, cfg) = split_dirs("clean");
        let cache = base.join("cache");
        for name in ["77_el.bin", ".tmp_78_el_1", "out_fresh.png", "out_old.png"] {
            fs::write(cache.join(name), b"x").expect("write");
        }
        fs::create_dir(cache.join("dir_old")).expect("mkdir");
        fs::create_dir(cache.join("dir_fresh")).expect("mkdir");
        for name in ["dir_old", "out_old.png"] {
            age_entry(&cache.join(name), HOST_READ_GRACE * 2);
        }
        let reply = execute_clean_cache(&cfg);
        assert!(matches!(reply, ControlReply::Ok(ControlData::Ack)));
        let mut left: Vec<_> = fs::read_dir(&cache)
            .expect("ls")
            .map(|e| e.expect("entry").file_name())
            .collect();
        left.sort();
        assert_eq!(left, [".tmp_78_el_1", "dir_fresh", "out_fresh.png"]);
        let _ = fs::remove_dir_all(&base);
    }

    fn group_msg(native_msg_id: u64, msg_seq: Option<u64>) -> NewMessage {
        NewMessage {
            native_msg_id,
            conversation: ConversationId::Group { group_id: 900 },
            peer_uid: "900".into(),
            peer_name: String::new(),
            sender_uin: Some(11),
            sender_uid: "u1".into(),
            sender_name: "a".into(),
            sender_card: None,
            sender_role: None,
            msg_seq,
            temp_group_id: None,
            msg_time_ms: 0,
            segments: vec![],
        }
    }

    fn logged(log: &crate::media::tests::CallLog) -> Vec<(String, Vec<Value>)> {
        log.lock().expect("log").clone()
    }

    #[tokio::test]
    async fn account_changes_reach_the_host() {
        let fx = Fixture::new("ext_account", action_host).await;
        let known = [("u_x".into(), 5)];
        fx.store.identities().put(&known).expect("put");
        let long_nick = AccountAction::SetLongNick {
            long_nick: "新签名".into(),
        };
        let delete = AccountAction::DeleteFriend {
            user_id: 5,
            temp_block: true,
            temp_both_del: false,
        };
        let profile = AccountAction::SetSelfProfile {
            nickname: "n".into(),
            company: String::new(),
            email: String::new(),
            college: String::new(),
            personal_note: "s".into(),
            sex: Some(2),
        };
        let skeys = SkeyCache::default();
        for action in [long_nick, delete, profile] {
            let reply =
                execute_account_action(&fx.store, &fx.bridge, &fx.cfg, &skeys, action).await;
            assert_eq!(reply, ControlReply::Ok(ControlData::Ack));
        }
        let deleted = json!({ "friendUid": "u_x", "tempBlock": true, "tempBothDel": false });
        let profile = json!({
            "nick": "n", "company": "", "email": "", "college": "", "longNick": "s", "sex": 2
        });
        let expected = [
            host_call("setLongNick", vec![json!("新签名")]),
            host_call("delBuddy", vec![deleted]),
            host_call("modifySelfProfile", vec![profile]),
        ];
        assert_eq!(fx.calls(), expected);
        fx.finish();
    }

    fn host_call(name: &str, args: Vec<Value>) -> (String, Vec<Value>) {
        (name.into(), args)
    }

    #[tokio::test]
    async fn notice_flags_reach_the_host() {
        let fx = Fixture::new("ext_notice", action_host).await;
        let notice = GroupExtAction::SendNotice {
            group_id: 1,
            content: "c".into(),
            image: None,
            pinned: true,
            confirm_required: false,
        };
        let reply = execute_group_ext(&fx.store, &fx.bridge, &fx.cfg, notice).await;
        assert_eq!(reply, ControlReply::Ok(ControlData::Ack));
        let args = vec![json!("1"), json!("c"), Value::Null, json!(1), json!(0)];
        assert_eq!(fx.calls(), [host_call("publishGroupBulletin", args)]);
        fx.finish();
    }

    #[tokio::test]
    async fn pokes_name_the_chat_and_the_target_separately() {
        let fx = Fixture::new("ext_poke", action_host).await;
        let known = [("u_x".into(), 5)];
        fx.store.identities().put(&known).expect("put");
        let group = ConversationId::Group { group_id: 900 };
        let private = ConversationId::Private { uin: 5 };
        for (conversation, target_id) in [(group, 11), (private, 10001)] {
            let reply = execute_send_poke(&fx.store, &fx.bridge, conversation, target_id).await;
            assert_eq!(reply, ControlReply::Ok(ControlData::Ack));
        }
        let peer = |chat_type: u8, uid: &str| json!({ "chatType": chat_type, "peerUid": uid, "guildId": "" });
        let expected = [
            host_call("sendPoke", vec![peer(2, "900"), json!("11"), json!("900")]),
            host_call("sendPoke", vec![peer(1, "u_x"), json!("10001"), json!("5")]),
        ];
        let mut pokes = fx.calls();
        pokes.retain(|(name, _)| name == "sendPoke");
        assert_eq!(pokes, expected);
        fx.finish();
    }

    fn reacted_host(fn_name: &str, _args: &[Value]) -> Value {
        match fn_name {
            "getMsgsByMsgId" => json!({ "result": 0, "msgList": [{ "msgId": "70",
                "emojiLikesList": [
                    { "emojiId": "76", "emojiType": "1", "likesCnt": "3", "isClicked": true },
                ],
            }] }),
            _ => json!({ "result": 0 }),
        }
    }

    #[tokio::test]
    async fn reactions_are_read_from_the_live_record() {
        let fx = Fixture::new("ext_reactions", reacted_host).await;
        let stored = fx.store.messages().save(&group_msg(70, Some(77)));
        let onebot_id = stored.expect("save").onebot_id;
        let listed = execute_list_emoji_likes(&fx.store, &fx.bridge, onebot_id).await;
        assert_eq!(
            json_of(listed),
            json!([{ "emoji_id": "76", "emoji_type": "1", "likes_cnt": "3" }])
        );
        let unknown = execute_list_emoji_likes(&fx.store, &fx.bridge, onebot_id + 1).await;
        assert_eq!(failure_code(&unknown), Some(ErrorCode::NotFound));
        assert_eq!(fx.calls().len(), 1);
        fx.finish();
    }

    fn extended_info_host(fn_name: &str, args: &[Value]) -> Value {
        match fn_name {
            "getGroupDetail" => json!({ "detail": { "groupName": "g" } }),
            _ if args[0] == json!(["1"]) => json!({ "result": { "groupExtInfos": {
                "1": { "groupCode": "1", "extInfo": { "lightCharNum": 6 } },
            } } }),
            _ => json!({ "result": { "groupExtInfos": {} } }),
        }
    }

    #[tokio::test]
    async fn extended_group_info_joins_the_basic_one_and_fails_when_missing() {
        let fx = Fixture::new("ext_info_ex", extended_info_host).await;
        let info = json_of(execute_group_info_ex(&fx.bridge, 1).await);
        assert_eq!(info["group_name"], "g");
        assert_eq!(info["extInfo"]["lightCharNum"], 6);
        let missing = execute_group_info_ex(&fx.bridge, 2).await;
        assert_eq!(failure_code(&missing), Some(ErrorCode::HostRejected));
        fx.finish();
    }

    #[tokio::test]
    async fn rejected_long_nick_and_file_page_are_errors() {
        let fx = Fixture::new("ext_rejects", rejecting_host).await;
        let ctx = fx.ctx();
        let long_nick = AccountAction::SetLongNick {
            long_nick: "x".into(),
        };
        let skeys = SkeyCache::default();
        let reply =
            execute_account_action(ctx.store, ctx.bridge, ctx.media_cfg, &skeys, long_nick).await;
        assert_eq!(failure_code(&reply), Some(ErrorCode::HostRejected));
        let list = FileAction::GetFiles {
            group_id: 1,
            folder_id: None,
            limit: None,
        };
        let reply = execute_file_action(&ctx, list).await;
        assert_eq!(failure_code(&reply), Some(ErrorCode::HostRejected));
        fx.finish();
    }

    #[tokio::test]
    async fn group_files_page_until_the_host_reports_the_end() {
        let fx = Fixture::new("ext_files", action_host).await;
        let list = |limit| FileAction::GetFiles {
            group_id: 1,
            folder_id: None,
            limit,
        };
        let all = json_of(execute_file_action(&fx.ctx(), list(None)).await);
        assert_eq!(all["files"].as_array().map(Vec::len), Some(60));
        let starts: Vec<Value> = fx
            .calls()
            .iter()
            .map(|(_, args)| args[1]["startIndex"].clone())
            .collect();
        assert_eq!(starts, vec![json!(0), json!(50)]);
        let listed = fx.ctx().store.listed_file("/f59").expect("remembered");
        assert_eq!(
            (listed.group_id, listed.model_id.as_str(), listed.size),
            (1, "m59", 7)
        );
        let capped = json_of(execute_file_action(&fx.ctx(), list(Some(30))).await);
        assert_eq!(capped["files"].as_array().map(Vec::len), Some(30));
        assert_eq!(fx.calls().len(), 3);
        fx.finish();
    }

    fn bus_id_host(fn_name: &str, _args: &[Value]) -> Value {
        match fn_name {
            "getGroupFileInfo" => json!({ "result": 0, "errMsg": "", "groupFileInfoResult": {
                "retCode": 0, "fileInfo": { "fileId": "/known", "busId": 104 } } }),
            _ => json!({ "result": 0 }),
        }
    }

    #[tokio::test]
    async fn file_deletion_asks_the_host_for_a_missing_bus_id() {
        let fx = Fixture::new("ext_bus_id", bus_id_host).await;
        let delete = |file_id: &str, busid| FileAction::DeleteFile {
            group_id: 1,
            file_id: file_id.into(),
            busid,
        };
        for busid in [None, Some(7)] {
            let reply = execute_file_action(&fx.ctx(), delete("/known", busid)).await;
            assert_eq!(reply, ControlReply::Ok(ControlData::Ack));
        }
        let mismatched = execute_file_action(&fx.ctx(), delete("/gone", None)).await;
        assert_eq!(failure_code(&mismatched), Some(ErrorCode::NotFound));
        let deletions: Vec<Vec<Value>> = fx
            .calls()
            .into_iter()
            .filter(|(name, _)| name == "deleteGroupFile")
            .map(|(_, args)| args)
            .collect();
        let expected = [104, 7].map(|bus| vec![json!("1"), json!([bus]), json!(["/known"])]);
        assert_eq!(deletions, expected);
        fx.finish();
    }

    #[tokio::test]
    async fn emoji_reactions_pick_the_type_from_the_id_and_need_a_seq() {
        assert_eq!(emoji_type("76"), "1");
        assert_eq!(emoji_type("128512"), "2");
        let (base, _cfg) = split_dirs("ext_emoji");
        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        let (bridge, log, tasks) = scripted_bridge("ext_emoji", action_host).await;
        let save = |msg: NewMessage| store.messages().save(&msg).expect("save");
        let with_seq = save(group_msg(1, Some(77)));
        let no_seq = save(group_msg(2, None));

        let missing = execute_emoji_like(&store, &bridge, no_seq.onebot_id, "76", true).await;
        assert_eq!(failure_code(&missing), Some(ErrorCode::NotFound));
        assert!(logged(&log).is_empty());

        let set = execute_emoji_like(&store, &bridge, with_seq.onebot_id, "128512", true).await;
        assert!(matches!(set, ControlReply::Ok(ControlData::Ack)), "{set:?}");
        let page = EmojiLikePage {
            emoji_id: "128512".into(),
            emoji_type: Some("1".into()),
            count: 5,
            cookie: "C1".into(),
        };
        let fetched = execute_fetch_emoji_like(&store, &bridge, with_seq.onebot_id, page).await;
        assert!(matches!(fetched, ControlReply::Ok(_)), "{fetched:?}");
        let calls = logged(&log);
        assert_eq!(calls[0].0, "setMsgEmojiLikes");
        assert_eq!(
            (&calls[0].1[1], &calls[0].1[3]),
            (&json!("77"), &json!("2"))
        );
        assert_eq!(calls[1].0, "getMsgEmojiLikesList");
        assert_eq!(
            json!(calls[1].1[1..]),
            json!(["77", "128512", "1", "C1", false, 5])
        );
        tasks.iter().for_each(JoinHandle::abort);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn history_replies_resolve_to_targets_in_the_same_batch() {
        let (base, _cfg) = split_dirs("ext_history");
        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        let (bridge, _log, tasks) = scripted_bridge("ext_history", action_host).await;
        let group = ConversationId::Group { group_id: 900 };
        let reply = execute_get_history(&store, &bridge, group, None, 20, false).await;
        let ControlReply::Ok(ControlData::Messages { messages }) = reply else {
            panic!("history failed: {reply:?}");
        };
        let natives: Vec<u64> = messages.iter().map(|m| m.native_msg_id).collect();
        assert_eq!(natives, vec![2, 1]);
        let target = messages[1].onebot_id;
        assert!(
            matches!(
                messages[0].segments.as_slice(),
                [MessageSegment::Reply { onebot_id: Some(id), .. }] if *id == target
            ),
            "{:?}",
            messages[0].segments
        );
        tasks.iter().for_each(JoinHandle::abort);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn computes_standard_djb_bkn_csrf_token() {
        assert_eq!(compute_bkn(""), 5381);
        assert_eq!(compute_bkn("@123456789"), 2_080_594_018);
    }

    fn host_ok(data: Value) -> RpcReply {
        RpcReply::Ok { data }
    }

    fn skey_ok() -> RpcReply {
        host_ok(json!({ "uin": "10001", "skey": "@123456789" }))
    }

    fn pskey_ok() -> RpcReply {
        host_ok(json!({ "domainPskeyMap": { "qun.qq.com": "pk" }, "uin": "10001" }))
    }

    fn ticket_host(fn_name: &str, _args: &[Value]) -> RpcReply {
        if fn_name == "getSkey" {
            skey_ok()
        } else {
            pskey_ok()
        }
    }

    fn empty_pskey_host(fn_name: &str, _args: &[Value]) -> RpcReply {
        if fn_name == "getSkey" {
            skey_ok()
        } else {
            host_ok(json!({ "domainPskeyMap": { "qun.qq.com": "" }, "uin": "10001" }))
        }
    }

    fn absent_pskey_host(fn_name: &str, _args: &[Value]) -> RpcReply {
        if fn_name == "getSkey" {
            skey_ok()
        } else {
            host_ok(json!({ "domainPskeyMap": {}, "uin": "10001" }))
        }
    }

    fn empty_skey_host(fn_name: &str, _args: &[Value]) -> RpcReply {
        if fn_name == "getSkey" {
            host_ok(json!({ "uin": "10001", "skey": "" }))
        } else {
            pskey_ok()
        }
    }

    fn failing_skey_host(fn_name: &str, _args: &[Value]) -> RpcReply {
        if fn_name == "getSkey" {
            RpcReply::Err {
                message: "forceFetchClientKey failed: 3".into(),
            }
        } else {
            pskey_ok()
        }
    }

    fn unsupported_skey_host(fn_name: &str, _args: &[Value]) -> RpcReply {
        if fn_name == "getSkey" {
            RpcReply::Unsupported {
                message: "skey".into(),
            }
        } else {
            pskey_ok()
        }
    }

    fn failure_code(reply: &ControlReply) -> Option<ErrorCode> {
        match reply {
            ControlReply::Err { code, .. } => Some(*code),
            _ => None,
        }
    }

    fn json_of(reply: ControlReply) -> Value {
        match reply {
            ControlReply::Ok(ControlData::Json { value }) => value,
            other => panic!("expected a json reply: {other:?}"),
        }
    }

    #[tokio::test]
    async fn cookies_join_skey_and_pskey_and_sign_with_skey() {
        let (bridge, tasks) = reply_bridge("ext_cookies", ticket_host).await;
        let skeys = SkeyCache::default();
        let cookies = json_of(execute_cookies(&bridge, &skeys, " ").await);
        assert_eq!(
            cookies["cookies"],
            "uin=o10001; skey=@123456789; p_uin=o10001; p_skey=pk"
        );
        assert_eq!(cookies["bkn"], 2_080_594_018);
        let csrf = json_of(execute_csrf_token(&bridge, &skeys).await);
        assert_eq!(csrf["token"], 2_080_594_018);
        tasks.iter().for_each(JoinHandle::abort);
    }

    fn skey_host(fn_name: &str, _args: &[Value]) -> Value {
        match fn_name {
            "getSkey" => json!({ "uin": "10001", "skey": "@123456789" }),
            _ => json!({ "result": 0 }),
        }
    }

    #[tokio::test]
    async fn csrf_token_reuses_cached_skey_until_cleared() {
        let (bridge, log, tasks) = scripted_bridge("ext_skey_cache", skey_host).await;
        let skeys = SkeyCache::default();
        let skey_calls = || {
            logged(&log)
                .iter()
                .filter(|(name, _)| name == "getSkey")
                .count()
        };
        for _ in 0..2 {
            let csrf = json_of(execute_csrf_token(&bridge, &skeys).await);
            assert_eq!(csrf["token"], 2_080_594_018);
        }
        assert_eq!(skey_calls(), 1);
        skeys.clear();
        json_of(execute_csrf_token(&bridge, &skeys).await);
        assert_eq!(skey_calls(), 2);
        let (epoch, _) = skeys.known_since(Instant::now());
        skeys.clear();
        skeys.store(epoch, &Ok(("1".into(), "@stale".into())));
        assert_eq!(skeys.known_since(Instant::now()).1, None);
        tasks.iter().for_each(JoinHandle::abort);
    }

    fn no_skey_host(_fn_name: &str, _args: &[Value]) -> Value {
        json!({ "uin": "10001", "skey": "" })
    }

    #[tokio::test]
    async fn waiting_callers_share_a_failed_skey_fetch_and_later_ones_retry() {
        let (bridge, log, tasks) = scripted_bridge("ext_skey_failure", no_skey_host).await;
        let skeys = SkeyCache::default();
        let (first, second) = tokio::join!(
            execute_csrf_token(&bridge, &skeys),
            execute_csrf_token(&bridge, &skeys)
        );
        for reply in [first, second] {
            assert_eq!(failure_code(&reply), Some(ErrorCode::HostRejected));
        }
        assert_eq!(logged(&log).len(), 1);
        execute_csrf_token(&bridge, &skeys).await;
        assert_eq!(logged(&log).len(), 2);
        tasks.iter().for_each(JoinHandle::abort);
    }

    fn profile_host(fn_name: &str, args: &[Value]) -> Value {
        match (fn_name, args.first().and_then(Value::as_str)) {
            ("getUserDetail", Some("u_known")) => {
                json!({ "core": null, "detail": { "nick": "n" } })
            }
            ("getUserDetail", _) => json!({ "core": null, "detail": null }),
            ("getGroupDetail", Some("1")) => json!({ "detail": { "groupName": "g" } }),
            ("getGroupDetail", _) => json!({ "summary": null, "detail": null }),
            _ => json!({ "result": 0 }),
        }
    }

    #[tokio::test]
    async fn empty_profile_or_group_detail_is_not_found() {
        let (base, cfg) = split_dirs("ext_not_found");
        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        let pairs = [("u_known".into(), 5), ("u_gone".into(), 6)];
        store.identities().put(&pairs).expect("put");
        let (bridge, _log, tasks) = scripted_bridge("ext_not_found", profile_host).await;
        let skeys = SkeyCache::default();
        let stranger = |user_id| AccountAction::GetStrangerInfo { user_id };
        let known = execute_account_action(&store, &bridge, &cfg, &skeys, stranger(5)).await;
        assert_eq!(json_of(known)["nickname"], "n");
        let gone = execute_account_action(&store, &bridge, &cfg, &skeys, stranger(6)).await;
        assert_eq!(failure_code(&gone), Some(ErrorCode::NotFound), "{gone:?}");
        let status = AccountAction::GetUserStatus { user_id: 5 };
        let hidden = execute_account_action(&store, &bridge, &cfg, &skeys, status).await;
        assert_eq!(
            failure_code(&hidden),
            Some(ErrorCode::NotFound),
            "{hidden:?}"
        );
        let group = |group_id| GroupExtAction::GetGroupInfo { group_id };
        let found = execute_group_ext(&store, &bridge, &cfg, group(1)).await;
        assert_eq!(json_of(found)["group_name"], "g");
        let missing = execute_group_ext(&store, &bridge, &cfg, group(2)).await;
        assert_eq!(
            failure_code(&missing),
            Some(ErrorCode::NotFound),
            "{missing:?}"
        );
        tasks.iter().for_each(JoinHandle::abort);
        let _ = fs::remove_dir_all(&base);
    }

    fn system_msg_host(call: &RpcCall) -> Value {
        match call {
            RpcCall::ServiceCall { fn_name, .. } if fn_name == "getSystemMsg" => {
                json!({ "notifies": [
                    { "type": 7, "seq": "1", "status": 1, "group": { "groupCode": "555" },
                      "user1": { "uid": "u_req", "nickName": "申请人" }, "user2": { "uid": "u_admin" } },
                    { "type": 1, "seq": "2", "status": 1, "group": { "groupCode": "556" },
                      "user1": { "uid": "u_cached" }, "user2": { "uid": "u_inv" } },
                    { "type": 5, "seq": "3", "status": 1, "group": { "groupCode": "557" },
                      "user1": { "uid": "u_ghost" } },
                ] })
            }
            RpcCall::UidToUin { .. } => {
                json!({ "u_req": "10001", "u_inv": 20002, "u_admin": "40004" })
            }
            _ => json!({}),
        }
    }

    #[tokio::test]
    async fn system_msg_resolves_every_named_uid_in_one_lookup() {
        let (base, cfg) = split_dirs("ext_sysmsg");
        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        store
            .identities()
            .put(&[("u_cached".into(), 30003)])
            .expect("put");
        let (bridge, log, tasks) = rpc_bridge("ext_sysmsg", system_msg_host).await;
        let action = GroupExtAction::GetSystemMsg { doubt: false };
        let reply = execute_group_ext(&store, &bridge, &cfg, action).await;
        let value = json_of(reply);
        let join = &value["join_requests"];
        assert_eq!(join[0]["requester_uin"], 10001);
        assert_eq!(join[0]["actor"], 40004);
        assert!(join[1].get("requester_uin").is_none());
        let invited = &value["invited_requests"][0];
        assert_eq!(
            (
                invited["requester_uin"].as_u64(),
                invited["invitor_uin"].as_u64()
            ),
            (Some(30003), Some(20002))
        );
        let lookups: Vec<Vec<String>> = log
            .lock()
            .expect("log")
            .iter()
            .filter_map(|call| match call {
                RpcCall::UidToUin { uids } => Some(uids.clone()),
                _ => None,
            })
            .collect();
        let expected = ["u_admin", "u_ghost", "u_inv", "u_req"]
            .map(String::from)
            .to_vec();
        assert_eq!(lookups, vec![expected]);
        let cached = store.identities().lookup_uin("u_req").expect("lookup");
        assert_eq!(cached, Some(10001));
        tasks.iter().for_each(JoinHandle::abort);
        let _ = fs::remove_dir_all(&base);
    }

    fn doubt_notify_host(_fn_name: &str, args: &[Value]) -> Value {
        json!({ "doubt": args[0], "notifies": [
            { "type": 7, "seq": "4", "status": 1, "group": { "groupCode": "555" } },
        ] })
    }

    #[tokio::test]
    async fn doubtful_system_messages_are_asked_for_and_flagged() {
        let (base, cfg) = split_dirs("ext_doubt");
        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        let (bridge, log, tasks) = scripted_bridge("ext_doubt", doubt_notify_host).await;
        let action = GroupExtAction::GetSystemMsg { doubt: true };
        let value = json_of(execute_group_ext(&store, &bridge, &cfg, action).await);
        assert_eq!(value["join_requests"][0]["flag"], json!("4|7|555|1"));
        assert_eq!(log.lock().expect("log")[0].1, [json!(true)]);
        tasks.iter().for_each(JoinHandle::abort);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn missing_tickets_are_errors_not_empty_success() {
        let rejected = ErrorCode::HostRejected;
        let cases: [(&str, ReplyScript, ErrorCode, Option<ErrorCode>); 5] = [
            ("empty_pskey", empty_pskey_host, rejected, None),
            ("absent_pskey", absent_pskey_host, rejected, None),
            ("empty_skey", empty_skey_host, rejected, Some(rejected)),
            (
                "failing_skey",
                failing_skey_host,
                ErrorCode::BridgeFailed,
                Some(ErrorCode::BridgeFailed),
            ),
            (
                "unsupported_skey",
                unsupported_skey_host,
                ErrorCode::Unsupported,
                Some(ErrorCode::Unsupported),
            ),
        ];
        for (label, host, cookies_code, csrf_code) in cases {
            let (bridge, tasks) = reply_bridge(label, host).await;
            let skeys = SkeyCache::default();
            let cookies = execute_cookies(&bridge, &skeys, "qun.qq.com").await;
            assert_eq!(
                failure_code(&cookies),
                Some(cookies_code),
                "{label}: {cookies:?}"
            );
            let csrf = execute_csrf_token(&bridge, &skeys).await;
            assert_eq!(failure_code(&csrf), csrf_code, "{label}: {csrf:?}");
            tasks.iter().for_each(JoinHandle::abort);
        }
    }

    #[tokio::test]
    async fn honor_info_is_unsupported_without_touching_the_host() {
        let (base, cfg) = split_dirs("ext_honor");
        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        let (server, handle, _ev) = bridge::BridgeServer::bind(base.join("b.sock")).expect("bind");
        drop(server);
        let action = GroupExtAction::GetHonorInfo {
            group_id: 1,
            honor_type: "all".into(),
        };
        let reply = execute_group_ext(&store, &handle, &cfg, action).await;
        assert!(
            matches!(
                reply,
                ControlReply::Err {
                    code: ErrorCode::Unsupported,
                    ..
                }
            ),
            "{reply:?}"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn ocr_and_notice_images_reach_a_remote_host_as_relayed_copies() {
        let files = RemoteFiles::default();
        let (bridge, tasks) = remote_bridge("ext_relay", Arc::clone(&files)).await;
        let (base, cfg) = split_dirs("ext_relay");
        let local = cfg.upload_dir.as_ref().expect("upload dir").join("pic.png");
        fs::write(&local, b"png bytes").expect("write");
        let local = local.to_string_lossy().into_owned();

        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        let media = MediaCtx::new(&store, &bridge, &cfg);
        let ocr = execute_ocr_image(media, &local).await;
        let ControlReply::Ok(ControlData::Json { value }) = ocr else {
            panic!("ocr_image failed: {ocr:?}");
        };
        assert_eq!(value["args"][0], "/device/up/0.png");

        let draft = NoticeDraft {
            content: "hi".into(),
            image: Some(local),
            pinned: false,
            confirm_required: true,
        };
        let notice = execute_send_notice(media, 1, draft).await;
        assert!(
            matches!(notice, ControlReply::Ok(ControlData::Ack)),
            "send_notice failed: {notice:?}"
        );
        assert_eq!(files.lock().expect("files").len(), 2);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = fs::remove_dir_all(&base);
    }
}
