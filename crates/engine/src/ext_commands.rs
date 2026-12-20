use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bridge::{BridgeError, BridgeHandle, ChatType, RpcCall};
use control::{
    AccountAction, ControlData, ControlReply, ConversationId, ErrorCode, FileAction,
    GroupExtAction, MediaConfig, MessageAction, MessageView,
};
use serde_json::{Value, json};

use crate::decode::{decode_raw_message, is_chat_record};
use crate::ext_normalize::{
    civil_year, normalize_at_all_remain, normalize_friends_with_category, normalize_fs_info,
    normalize_group_bulletins, normalize_group_files, normalize_group_info,
    normalize_online_clients, normalize_shut_list, normalize_stranger_info, normalize_system_msg,
};
use crate::host_result::{bridge_error_code, host_rejection};
use crate::identity::{resolve_uid_to_uin, resolve_uin_to_uid};
use crate::media::{relay_staged_file, stage_single_file};
use crate::store::{EngineStore, NewMessage};

const EXT_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_COOKIE_DOMAIN: &str = "qun.qq.com";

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
        MessageAction::SetEmojiLike {
            onebot_id,
            emoji_id,
            set,
        } => execute_emoji_like(store, bridge, onebot_id, &emoji_id, set).await,
        MessageAction::FetchEmojiLike {
            onebot_id,
            emoji_id,
        } => execute_fetch_emoji_like(store, bridge, onebot_id, &emoji_id).await,
        MessageAction::ForwardSingle { onebot_id, dst } => {
            execute_forward_single(store, bridge, onebot_id, dst).await
        }
        MessageAction::SendPoke { group_id, user_id } => {
            execute_send_poke(store, bridge, group_id, user_id).await
        }
        MessageAction::SetInputStatus {
            user_id,
            event_type,
        } => execute_input_status(store, bridge, user_id, event_type).await,
        MessageAction::OcrImage { path_or_url } => {
            execute_ocr_image(bridge, media_cfg, &path_or_url).await
        }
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
    let Some(peer) = to_nt_peer(store, bridge, conversation).await else {
        return err(ErrorCode::NotReady, "peer uid unresolved");
    };
    let (method, args) = history_call(peer, message_seq, count, reverse_order);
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
    let mut messages = Vec::with_capacity(items.len());
    for item in items {
        if let Some(view) = persist_history_item(store, bridge, conversation, item).await {
            messages.push(view);
        }
    }
    if reverse_order {
        messages.reverse();
    }
    ControlReply::Ok(ControlData::Messages { messages })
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
    let new_msg = NewMessage {
        native_msg_id: decoded.native_msg_id,
        conversation,
        peer_uid: decoded.peer_uid,
        sender_uin: decoded.sender_uin,
        sender_uid: decoded.sender_uid,
        sender_name: decoded.sender_name,
        sender_card: decoded.sender_card,
        sender_role: decoded.sender_role,
        msg_seq: decoded.msg_seq,
        temp_group_id: decoded.temp_group_id,
        msg_time_ms: decoded.msg_time_ms,
        segments: decoded.segments,
    };
    let (view, _) = store.messages().save_if_new(&new_msg).ok()?;
    Some(view)
}

async fn execute_mark_read(
    store: &EngineStore,
    bridge: &BridgeHandle,
    conversation: ConversationId,
) -> ControlReply {
    let Some(peer) = to_nt_peer(store, bridge, conversation).await else {
        return err(ErrorCode::NotReady, "peer uid unresolved");
    };
    svc_ack(bridge, "msg", "setMsgRead", vec![peer]).await
}

async fn execute_send_poke(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: Option<u64>,
    user_id: u64,
) -> ControlReply {
    let uid = resolve_uin_to_uid(store, bridge, user_id).await;
    if group_id.is_none() && uid.is_none() {
        return err(ErrorCode::NotFound, "user uid unresolved");
    }
    let gid = group_id
        .map(|g| json!(g.to_string()))
        .unwrap_or(Value::Null);
    svc_ack(
        bridge,
        "helper",
        "sendPoke",
        vec![gid, json!(user_id.to_string()), json!(uid)],
    )
    .await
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

async fn execute_ocr_image(
    bridge: &BridgeHandle,
    media_cfg: &MediaConfig,
    path_or_url: &str,
) -> ControlReply {
    let staged = match stage_single_file(path_or_url, media_cfg).await {
        Ok(s) => s,
        Err(e) => return err(ErrorCode::InvalidArgument, e.to_string()),
    };
    let path = match relay_staged_file(bridge, &staged).await {
        Ok(path) => path,
        Err(e) => return err(ErrorCode::BridgeFailed, e.to_string()),
    };
    svc_call(bridge, "helper", "ocrImage", vec![json!(path)]).await
}

pub async fn execute_account_action(
    store: &EngineStore,
    bridge: &BridgeHandle,
    media_cfg: &MediaConfig,
    action: AccountAction,
) -> ControlReply {
    match action {
        AccountAction::GetStrangerInfo { user_id } => {
            execute_stranger_info(store, bridge, user_id).await
        }
        AccountAction::SendLike { user_id, times } => {
            execute_send_like(store, bridge, user_id, times).await
        }
        AccountAction::DeleteFriend { user_id } => {
            execute_delete_friend(store, bridge, user_id).await
        }
        AccountAction::SetFriendRemark { user_id, remark } => {
            execute_set_remark(store, bridge, user_id, remark).await
        }
        AccountAction::GetFriendsWithCategory => {
            svc_map(bridge, "helper", "getFriendsWithCategory", vec![], |v| {
                normalize_friends_with_category(&v)
            })
            .await
        }
        other => execute_self_account_action(bridge, media_cfg, other).await,
    }
}

async fn execute_self_account_action(
    bridge: &BridgeHandle,
    media_cfg: &MediaConfig,
    action: AccountAction,
) -> ControlReply {
    match action {
        AccountAction::SetSelfProfile {
            nickname,
            company,
            email,
            college,
            personal_note,
        } => {
            let body = json!({
                "nick": nickname, "company": company, "email": email,
                "college": college, "longNick": personal_note,
            });
            svc_ack(bridge, "profile", "modifySelfProfile", vec![body]).await
        }
        AccountAction::SetSelfAvatar { path_or_url } => {
            execute_set_avatar(bridge, media_cfg, &path_or_url).await
        }
        AccountAction::GetCookies { domain } => execute_cookies(bridge, &domain).await,
        AccountAction::GetCsrfToken { .. } => execute_csrf_token(bridge).await,
        AccountAction::GetOnlineClients => {
            svc_map(bridge, "msg", "getOnLineDev", vec![], |v| {
                normalize_online_clients(&v)
            })
            .await
        }
        AccountAction::CleanCache => execute_clean_cache(media_cfg),
        _ => err(ErrorCode::Internal, "account action already handled"),
    }
}

async fn execute_stranger_info(
    store: &EngineStore,
    bridge: &BridgeHandle,
    user_id: u64,
) -> ControlReply {
    let uid = resolve_uin_to_uid(store, bridge, user_id)
        .await
        .unwrap_or_default();
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now_year = civil_year(now.map_or(0, |d| d.as_secs()));
    let reply = svc_map(
        bridge,
        "helper",
        "getUserDetail",
        vec![json!(uid), json!(user_id.to_string())],
        |v| normalize_stranger_info(user_id, &uid, &v, now_year),
    )
    .await;
    match reply {
        ControlReply::Err {
            code: ErrorCode::BridgeFailed,
            message,
        } if uid.is_empty() => err(
            ErrorCode::NotFound,
            format!("user {user_id} not found: {message}"),
        ),
        other => other,
    }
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
            "tempBlock": false,
            "tempBothDel": true,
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

async fn execute_set_avatar(
    bridge: &BridgeHandle,
    media_cfg: &MediaConfig,
    path_or_url: &str,
) -> ControlReply {
    let staged = match stage_single_file(path_or_url, media_cfg).await {
        Ok(s) => s,
        Err(e) => return err(ErrorCode::InvalidArgument, e.to_string()),
    };
    let path = match relay_staged_file(bridge, &staged).await {
        Ok(path) => path,
        Err(e) => return err(ErrorCode::BridgeFailed, e.to_string()),
    };
    svc_ack(bridge, "profile", "setHeader", vec![json!(path)]).await
}

pub async fn execute_group_ext(
    store: &EngineStore,
    bridge: &BridgeHandle,
    media_cfg: &MediaConfig,
    action: GroupExtAction,
) -> ControlReply {
    match action {
        GroupExtAction::GetGroupInfo { group_id } => {
            svc_map(
                bridge,
                "helper",
                "getGroupDetail",
                vec![json!(group_id.to_string())],
                |v| normalize_group_info(group_id, &v),
            )
            .await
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
        GroupExtAction::GetSystemMsg => {
            svc_map(bridge, "helper", "getSystemMsg", vec![], |v| {
                normalize_system_msg(&v)
            })
            .await
        }
        other => execute_group_essence_and_notice(store, bridge, media_cfg, other).await,
    }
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
        GroupExtAction::GetNotice { group_id } => {
            svc_map(
                bridge,
                "helper",
                "getGroupBulletins",
                vec![json!(group_id.to_string())],
                |v| normalize_group_bulletins(&v),
            )
            .await
        }
        GroupExtAction::SendNotice {
            group_id,
            content,
            image,
        } => execute_send_notice(bridge, media_cfg, group_id, content, image).await,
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

async fn execute_send_notice(
    bridge: &BridgeHandle,
    media_cfg: &MediaConfig,
    group_id: u64,
    content: String,
    image: Option<String>,
) -> ControlReply {
    let staged = match image.as_deref().filter(|s| !s.is_empty()) {
        Some(src) => match stage_single_file(src, media_cfg).await {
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
    svc_ack(
        bridge,
        "helper",
        "publishGroupBulletin",
        vec![json!(group_id.to_string()), json!(content), img_arg],
    )
    .await
}

pub async fn execute_file_action(bridge: &BridgeHandle, action: FileAction) -> ControlReply {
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
        } => {
            let req = json!({
                "sortType": 1,
                "fileCount": 50,
                "startIndex": 0,
                "sortOrder": 2,
                "showOnlinedocFolder": 0,
                "folderId": folder_id.unwrap_or_default(),
            });
            svc_map(
                bridge,
                "helper",
                "getGroupFileList",
                vec![json!(group_id.to_string()), req],
                |v| normalize_group_files(group_id, &v),
            )
            .await
        }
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

async fn execute_file_mutations(bridge: &BridgeHandle, action: FileAction) -> ControlReply {
    let Some((method, args)) = encode_file_mutation(action) else {
        return err(ErrorCode::Internal, "file action already handled");
    };
    svc_ack(bridge, "rich_media", method, args).await
}

fn encode_file_mutation(action: FileAction) -> Option<(&'static str, Vec<Value>)> {
    match action {
        FileAction::DeleteFolder {
            group_id,
            folder_id,
        } => Some((
            "deleteGroupFolder",
            vec![json!(group_id.to_string()), json!(folder_id)],
        )),
        FileAction::RenameFolder {
            group_id,
            folder_id,
            name,
        } => Some((
            "renameGroupFolder",
            vec![json!(group_id.to_string()), json!(folder_id), json!(name)],
        )),
        other => encode_file_item_mutation(other),
    }
}

fn encode_file_item_mutation(action: FileAction) -> Option<(&'static str, Vec<Value>)> {
    match action {
        FileAction::DeleteFile {
            group_id,
            file_id,
            busid,
        } => Some((
            "deleteGroupFile",
            vec![
                json!(group_id.to_string()),
                json!([busid]),
                json!([file_id]),
            ],
        )),
        FileAction::MoveFile {
            group_id,
            file_id,
            parent_dir,
            target_dir,
        } => Some((
            "moveGroupFile",
            vec![
                json!(group_id.to_string()),
                json!([102]),
                json!([file_id]),
                json!(parent_dir),
                json!(target_dir),
            ],
        )),
        FileAction::RenameFile {
            group_id,
            file_id,
            parent_dir,
            name,
        } => Some((
            "renameGroupFile",
            vec![
                json!(group_id.to_string()),
                json!(102),
                json!(file_id),
                json!(parent_dir),
                json!(name),
            ],
        )),
        FileAction::TransFile { group_id, file_id } => Some((
            "transGroupFile",
            vec![json!(group_id.to_string()), json!(file_id)],
        )),
        _ => None,
    }
}

async fn execute_emoji_like(
    store: &EngineStore,
    bridge: &BridgeHandle,
    onebot_id: i32,
    emoji_id: &str,
    set: bool,
) -> ControlReply {
    let Ok(Some(msg)) = store.messages().get_by_onebot_id(onebot_id) else {
        return err(ErrorCode::NotFound, "message not found");
    };
    let Some(peer) = to_nt_peer(store, bridge, msg.conversation).await else {
        return err(ErrorCode::NotReady, "peer uid unresolved");
    };
    let seq = msg.msg_seq.unwrap_or(0).to_string();
    svc_ack(
        bridge,
        "msg",
        "setMsgEmojiLikes",
        vec![peer, json!(seq), json!(emoji_id), json!("1"), json!(set)],
    )
    .await
}

async fn execute_fetch_emoji_like(
    store: &EngineStore,
    bridge: &BridgeHandle,
    onebot_id: i32,
    emoji_id: &str,
) -> ControlReply {
    let Ok(Some(msg)) = store.messages().get_by_onebot_id(onebot_id) else {
        return err(ErrorCode::NotFound, "message not found");
    };
    let Some(peer) = to_nt_peer(store, bridge, msg.conversation).await else {
        return err(ErrorCode::NotReady, "peer uid unresolved");
    };
    let seq = msg.msg_seq.unwrap_or(0).to_string();
    svc_call(
        bridge,
        "msg",
        "getMsgEmojiLikesList",
        vec![
            peer,
            json!(seq),
            json!(emoji_id),
            json!("1"),
            json!(""),
            json!(true),
            json!(50),
        ],
    )
    .await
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
        to_nt_peer(store, bridge, msg.conversation).await,
        to_nt_peer(store, bridge, dst).await,
    ) else {
        return err(ErrorCode::NotReady, "peer uid unresolved");
    };
    svc_ack(
        bridge,
        "helper",
        "forwardSingle",
        vec![json!(msg.native_msg_id.to_string()), src_peer, dst_peer],
    )
    .await
}

async fn execute_cookies(bridge: &BridgeHandle, domain: &str) -> ControlReply {
    let target = match domain.trim() {
        "" => DEFAULT_COOKIE_DOMAIN,
        trimmed => trimmed,
    };
    let (uin, skey) = match fetch_skey(bridge).await {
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

async fn execute_csrf_token(bridge: &BridgeHandle) -> ControlReply {
    match fetch_skey(bridge).await {
        Ok((_, skey)) => ControlReply::Ok(ControlData::Json {
            value: json!({ "token": compute_bkn(&skey) }),
        }),
        Err(reply) => reply,
    }
}

async fn fetch_skey(bridge: &BridgeHandle) -> Result<(String, String), ControlReply> {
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
            if entry.file_type().is_ok_and(|t| t.is_file()) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    ControlReply::Ok(ControlData::Ack)
}

async fn to_nt_peer(
    store: &EngineStore,
    bridge: &BridgeHandle,
    conv: ConversationId,
) -> Option<Value> {
    let (chat_type, peer_uid) = match conv {
        ConversationId::Group { group_id } => (2, group_id.to_string()),
        ConversationId::Private { uin } => (1, resolve_uin_to_uid(store, bridge, uin).await?),
    };
    let _ = ChatType::C2c;
    Some(json!({ "chatType": chat_type, "peerUid": peer_uid, "guildId": "" }))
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

async fn svc_call(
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

async fn svc_value(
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

async fn svc_map(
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

    use super::*;
    use crate::media::tests::{RemoteFiles, ReplyScript, remote_bridge, reply_bridge, split_dirs};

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
        let cookies = json_of(execute_cookies(&bridge, " ").await);
        assert_eq!(
            cookies["cookies"],
            "uin=o10001; skey=@123456789; p_uin=o10001; p_skey=pk"
        );
        assert_eq!(cookies["bkn"], 2_080_594_018);
        let csrf = json_of(execute_csrf_token(&bridge).await);
        assert_eq!(csrf["token"], 2_080_594_018);
        tasks.iter().for_each(JoinHandle::abort);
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
            let cookies = execute_cookies(&bridge, "qun.qq.com").await;
            assert_eq!(
                failure_code(&cookies),
                Some(cookies_code),
                "{label}: {cookies:?}"
            );
            let csrf = execute_csrf_token(&bridge).await;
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

        let ocr = execute_ocr_image(&bridge, &cfg, &local).await;
        let ControlReply::Ok(ControlData::Json { value }) = ocr else {
            panic!("ocr_image failed: {ocr:?}");
        };
        assert_eq!(value["args"][0], "/device/up/0.png");

        let notice = execute_send_notice(&bridge, &cfg, 1, "hi".into(), Some(local)).await;
        assert!(
            matches!(notice, ControlReply::Ok(ControlData::Ack)),
            "send_notice failed: {notice:?}"
        );
        assert_eq!(files.lock().expect("files").len(), 2);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = fs::remove_dir_all(&base);
    }
}
