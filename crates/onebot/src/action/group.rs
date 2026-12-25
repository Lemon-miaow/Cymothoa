use control::{
    AccountAction, ControlClient, ControlCommand, ControlData, GroupAdminAction, GroupExtAction,
    GroupInfo, GroupMemberInfo,
};
use serde_json::{Value, json};

use super::messaging::optional_message_id;
use super::{
    OneBotResponse, Parsed, map_ctrl_err, missing, optional_param, param_bool, param_flag,
    param_id, param_str, param_u64, required_id, required_param, unwrap_json_reply,
};

pub async fn dispatch(
    client: &ControlClient,
    action: &str,
    params: &Value,
) -> Option<OneBotResponse> {
    if let Some(resp) = dispatch_queries(client, action, params).await {
        return Some(resp);
    }
    dispatch_mutations(client, action, params).await
}

async fn dispatch_queries(
    client: &ControlClient,
    action: &str,
    params: &Value,
) -> Option<OneBotResponse> {
    let resp = match action {
        "get_group_list" => handle_group_list(client, params).await,
        "get_group_member_list" => handle_group_members(client, params).await,
        "get_group_member_info" => handle_group_member_info(client, params).await,
        "get_group_system_msg" => system_msg(client, false).await,
        "get_group_ignored_notifies" => {
            let mut resp = system_msg(client, false).await;
            if let Some(obj) = resp.data.as_object_mut() {
                let invited = obj.get("invited_requests").cloned().unwrap_or_default();
                obj.insert("InvitedRequest".into(), invited);
            }
            resp
        }
        "get_group_ignore_add_request" => {
            let mut resp = system_msg(client, true).await;
            resp.data = resp.data.get("join_requests").cloned().unwrap_or(resp.data);
            resp
        }
        _ => return dispatch_ext_queries(client, action, params).await,
    };
    Some(resp)
}

async fn dispatch_ext_queries(
    client: &ControlClient,
    action: &str,
    params: &Value,
) -> Option<OneBotResponse> {
    let resp = match action {
        "get_group_info" | "get_group_info_ex" => {
            run_group_ext(client, params, |group_id| match action {
                "get_group_info_ex" => Ok(GroupExtAction::GetGroupInfoEx { group_id }),
                _ => Ok(GroupExtAction::GetGroupInfo { group_id }),
            })
            .await
        }
        "get_group_honor_info" => {
            run_group_ext(client, params, |group_id| {
                Ok(GroupExtAction::GetHonorInfo {
                    group_id,
                    honor_type: param_str(params, "type").unwrap_or_else(|| "all".into()),
                })
            })
            .await
        }
        "get_group_at_all_remain" => {
            run_group_ext(client, params, |group_id| {
                Ok(GroupExtAction::GetAtAllRemain { group_id })
            })
            .await
        }
        "get_group_shut_list" => {
            run_group_ext(client, params, |group_id| {
                Ok(GroupExtAction::GetShutList { group_id })
            })
            .await
        }
        "get_essence_msg_list" => {
            run_group_ext(client, params, |group_id| {
                Ok(GroupExtAction::GetEssenceList { group_id })
            })
            .await
        }
        "_get_group_notice" => {
            run_group_ext(client, params, |group_id| {
                Ok(GroupExtAction::GetNotice { group_id })
            })
            .await
        }
        _ => return None,
    };
    Some(resp)
}

async fn dispatch_mutations(
    client: &ControlClient,
    action: &str,
    params: &Value,
) -> Option<OneBotResponse> {
    match action {
        "set_group_ban"
        | "set_group_kick"
        | "set_group_card"
        | "set_group_name"
        | "set_group_add_request" => Some(handle_basic_admin(client, action, params).await),
        "set_essence_msg" => Some(run_essence(client, params, EssenceOp::Add).await),
        "delete_essence_msg" => Some(run_essence(client, params, EssenceOp::Remove).await),
        _ => dispatch_ext_mutations(client, action, params).await,
    }
}

async fn dispatch_ext_mutations(
    client: &ControlClient,
    action: &str,
    params: &Value,
) -> Option<OneBotResponse> {
    if !matches!(
        action,
        "set_group_whole_ban"
            | "set_group_admin"
            | "set_group_leave"
            | "set_group_remark"
            | "_send_group_notice"
            | "_del_group_notice"
    ) {
        return None;
    }
    Some(
        run_group_ext(client, params, |gid| {
            parse_ext_mutation(action, gid, params)
        })
        .await,
    )
}

fn parse_ext_mutation(action: &str, group_id: u64, params: &Value) -> Parsed<GroupExtAction> {
    match action {
        "set_group_whole_ban" => Ok(GroupExtAction::SetWholeBan {
            group_id,
            enable: optional_param(params, "enable", param_flag)?.unwrap_or(true),
        }),
        "set_group_admin" => Ok(GroupExtAction::SetAdmin {
            group_id,
            user_id: required_id(params, "user_id")?,
            enable: optional_param(params, "enable", param_flag)?.unwrap_or(true),
        }),
        "set_group_leave" => Ok(GroupExtAction::Leave {
            group_id,
            is_dismiss: optional_param(params, "is_dismiss", param_flag)?.unwrap_or(false),
        }),
        "set_group_remark" => Ok(GroupExtAction::SetRemark {
            group_id,
            remark: param_str(params, "remark").ok_or_else(|| missing("remark"))?,
        }),
        "_send_group_notice" => Ok(GroupExtAction::SendNotice {
            group_id,
            content: param_str(params, "content").ok_or_else(|| missing("content"))?,
            image: optional_param(params, "image", param_str)?,
            pinned: optional_param(params, "pinned", param_flag)?.unwrap_or(false),
            confirm_required: optional_param(params, "confirm_required", param_flag)?
                .unwrap_or(true),
        }),
        "_del_group_notice" => Ok(GroupExtAction::DeleteNotice {
            group_id,
            notice_id: required_param(params, "notice_id", param_str)?,
        }),
        other => Err(OneBotResponse::err(
            1404,
            format!("unsupported action: {other}"),
        )),
    }
}

async fn system_msg(client: &ControlClient, doubt: bool) -> OneBotResponse {
    let action = GroupExtAction::GetSystemMsg { doubt };
    unwrap_json_reply(client.request(ControlCommand::GroupExt(action)).await)
}

async fn run_group_ext(
    client: &ControlClient,
    params: &Value,
    build: impl FnOnce(u64) -> Parsed<GroupExtAction>,
) -> OneBotResponse {
    match required_id(params, "group_id").and_then(build) {
        Ok(act) => unwrap_json_reply(client.request(ControlCommand::GroupExt(act)).await),
        Err(resp) => resp,
    }
}

#[derive(Clone, Copy)]
enum EssenceOp {
    Add,
    Remove,
}

async fn run_essence(client: &ControlClient, params: &Value, op: EssenceOp) -> OneBotResponse {
    match parse_essence(params, op) {
        Ok(act) => unwrap_json_reply(client.request(ControlCommand::GroupExt(act)).await),
        Err(resp) => resp,
    }
}

fn parse_essence(params: &Value, op: EssenceOp) -> Parsed<GroupExtAction> {
    match (op, optional_message_id(params)?) {
        (EssenceOp::Add, Some(onebot_id)) => Ok(GroupExtAction::SetEssence { onebot_id }),
        (EssenceOp::Add, None) => Err(missing("message_id")),
        (EssenceOp::Remove, Some(onebot_id)) => Ok(GroupExtAction::DeleteEssence { onebot_id }),
        (EssenceOp::Remove, None) => Ok(GroupExtAction::DeleteEssenceBySeq {
            group_id: required_id(params, "group_id")?,
            msg_seq: required_param(params, "msg_seq", param_str)?,
            msg_random: required_param(params, "msg_random", param_str)?,
        }),
    }
}

async fn handle_basic_admin(
    client: &ControlClient,
    action: &str,
    params: &Value,
) -> OneBotResponse {
    let admin = match parse_basic_admin(action, params) {
        Ok(admin) => admin,
        Err(resp) => return resp,
    };
    match client.request(ControlCommand::GroupAdmin(admin)).await {
        Ok(_) => OneBotResponse::ok(Value::Null),
        Err(e) => map_ctrl_err(e),
    }
}

fn parse_basic_admin(action: &str, params: &Value) -> Parsed<GroupAdminAction> {
    match action {
        "set_group_ban" => Ok(GroupAdminAction::Ban {
            group_id: required_id(params, "group_id")?,
            user_id: required_id(params, "user_id")?,
            duration_sec: ban_secs(params)?,
        }),
        "set_group_kick" => Ok(GroupAdminAction::Kick {
            group_id: required_id(params, "group_id")?,
            user_id: required_id(params, "user_id")?,
            reject_add_request: optional_param(params, "reject_add_request", param_flag)?
                .unwrap_or(false),
        }),
        "set_group_card" => Ok(GroupAdminAction::SetCard {
            group_id: required_id(params, "group_id")?,
            user_id: required_id(params, "user_id")?,
            card: optional_param(params, "card", param_str)?.unwrap_or_default(),
        }),
        "set_group_name" => Ok(GroupAdminAction::SetName {
            group_id: required_id(params, "group_id")?,
            group_name: required_param(params, "group_name", param_str)?,
        }),
        "set_group_add_request" => Ok(GroupAdminAction::ApproveGroupAdd {
            flag: required_param(params, "flag", param_str)?,
            sub_type: optional_param(params, "sub_type", param_str)?
                .unwrap_or_else(|| "add".into()),
            approve: optional_param(params, "approve", param_flag)?.unwrap_or(true),
            reason: optional_param(params, "reason", param_str)?.unwrap_or_default(),
        }),
        other => Err(OneBotResponse::err(
            1404,
            format!("unsupported action: {other}"),
        )),
    }
}

fn ban_secs(params: &Value) -> Parsed<u32> {
    let secs = optional_param(params, "duration", param_u64)?.unwrap_or(30 * 60);
    Ok(u32::try_from(secs).unwrap_or(u32::MAX))
}

async fn handle_group_list(client: &ControlClient, params: &Value) -> OneBotResponse {
    let no_cache = param_bool(params, "no_cache", false);
    match client.request(ControlCommand::GetGroups { no_cache }).await {
        Ok(ControlData::Groups { groups }) => {
            let out: Vec<Value> = groups.iter().map(encode_group).collect();
            OneBotResponse::ok(Value::Array(out))
        }
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

fn encode_group(g: &GroupInfo) -> Value {
    json!({
        "group_id": g.group_id,
        "group_name": g.group_name,
        "group_remark": g.remark,
        "group_all_shut": if g.all_shut { -1 } else { 0 },
        "member_count": g.member_count,
        "max_member_count": g.max_member_count,
    })
}

async fn handle_group_members(client: &ControlClient, params: &Value) -> OneBotResponse {
    let Some(group_id) = param_id(params, "group_id") else {
        return OneBotResponse::err(1400, "missing group_id");
    };
    let no_cache = param_bool(params, "no_cache", false);
    match fetch_members(client, group_id, no_cache).await {
        Ok(members) => OneBotResponse::ok(members.iter().map(encode_member).collect()),
        Err(resp) => resp,
    }
}

async fn handle_group_member_info(client: &ControlClient, params: &Value) -> OneBotResponse {
    let (Some(group_id), Some(user_id)) =
        (param_id(params, "group_id"), param_id(params, "user_id"))
    else {
        return OneBotResponse::err(1400, "missing group_id or user_id");
    };
    let no_cache = param_bool(params, "no_cache", false);
    let member = match find_member(client, group_id, user_id, no_cache).await {
        Ok(Some(member)) => member,
        Ok(None) => return OneBotResponse::err(1404, "member not found"),
        Err(resp) => return resp,
    };
    let mut out = encode_member(&member);
    merge_profile(client, user_id, &mut out).await;
    OneBotResponse::ok(out)
}

// A stale host cache misses recent joiners, so a cached miss retries once from the server.
async fn find_member(
    client: &ControlClient,
    group_id: u64,
    user_id: u64,
    no_cache: bool,
) -> Result<Option<GroupMemberInfo>, OneBotResponse> {
    let pick = |members: Vec<GroupMemberInfo>| members.into_iter().find(|m| m.uin == user_id);
    let found = pick(fetch_members(client, group_id, no_cache).await?);
    if found.is_some() || no_cache {
        return Ok(found);
    }
    Ok(pick(fetch_members(client, group_id, true).await?))
}

async fn fetch_members(
    client: &ControlClient,
    group_id: u64,
    no_cache: bool,
) -> Result<Vec<GroupMemberInfo>, OneBotResponse> {
    let cmd = ControlCommand::GetGroupMembers { group_id, no_cache };
    match client.request(cmd).await {
        Ok(ControlData::GroupMembers { members }) => Ok(members),
        Ok(_) => Err(OneBotResponse::err(1500, "unexpected reply")),
        Err(e) => Err(map_ctrl_err(e)),
    }
}

// The member record has no sex, age or area, so they come from the profile when it answers.
async fn merge_profile(client: &ControlClient, user_id: u64, out: &mut Value) {
    let cmd = ControlCommand::Account(AccountAction::GetStrangerInfo { user_id });
    let Ok(ControlData::Json { value }) = client.request(cmd).await else {
        return;
    };
    for key in ["sex", "age", "area"] {
        if let Some(v) = value.get(key) {
            out[key] = v.clone();
        }
    }
}

fn encode_member(m: &GroupMemberInfo) -> Value {
    json!({
        "group_id": m.group_id,
        "user_id": m.uin,
        "nickname": m.nickname,
        "card": m.card,
        "sex": "unknown",
        "age": 0,
        "area": "",
        "join_time": m.join_time,
        "last_sent_time": m.last_sent_time,
        "level": m.level.to_string(),
        "role": m.role,
        "unfriendly": false,
        "title": m.title,
        "title_expire_time": m.title_expire_time,
        "card_changeable": false,
        "shut_up_timestamp": m.shut_up_timestamp,
        "is_robot": m.is_robot,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::{Arc, Mutex};

    use control::{ControlFrame, ControlReply, ControlRequest, ErrorCode};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    use super::*;

    type Recorded = Arc<Mutex<Vec<ControlCommand>>>;

    fn member_42() -> GroupMemberInfo {
        GroupMemberInfo {
            group_id: 1,
            uin: 42,
            role: "member".into(),
            join_time: 5,
            level: 45,
            title: "t".into(),
            ..GroupMemberInfo::default()
        }
    }

    fn answer(cmd: &ControlCommand, profile: ControlReply) -> ControlReply {
        let members = match cmd {
            ControlCommand::GetGroupMembers { no_cache: true, .. } => vec![member_42()],
            ControlCommand::GetGroupMembers { .. } => vec![],
            _ => return profile,
        };
        ControlReply::Ok(ControlData::GroupMembers { members })
    }

    fn with_profile(cmd: &ControlCommand) -> ControlReply {
        let value = json!({ "sex": "female", "age": 20, "area": "中国 广东" });
        answer(cmd, ControlReply::Ok(ControlData::Json { value }))
    }

    fn without_profile(cmd: &ControlCommand) -> ControlReply {
        let message = "profile timed out".into();
        answer(
            cmd,
            ControlReply::Err {
                code: ErrorCode::BridgeFailed,
                message,
            },
        )
    }

    pub(in crate::action) fn spawn_control(
        label: &str,
        reply: fn(&ControlCommand) -> ControlReply,
    ) -> (ControlClient, Recorded) {
        let sock =
            std::env::temp_dir().join(format!("cym_ob_member_{label}_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind");
        let recorded = Recorded::default();
        let log = Arc::clone(&recorded);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                BufReader::new(read)
                    .read_line(&mut line)
                    .await
                    .expect("read");
                let req: ControlRequest = serde_json::from_str(line.trim()).expect("request");
                let frame = ControlFrame::Reply {
                    id: req.id,
                    reply: reply(&req.command),
                };
                log.lock().expect("lock").push(req.command);
                let out = format!("{}\n", serde_json::to_string(&frame).expect("json"));
                write.write_all(out.as_bytes()).await.expect("write");
            }
        });
        (ControlClient::new(&sock), recorded)
    }

    fn members_cmd(no_cache: bool) -> ControlCommand {
        ControlCommand::GetGroupMembers {
            group_id: 1,
            no_cache,
        }
    }

    fn notice(pinned: bool, confirm_required: bool) -> Option<GroupExtAction> {
        Some(GroupExtAction::SendNotice {
            group_id: 1,
            content: "c".into(),
            image: None,
            pinned,
            confirm_required,
        })
    }

    fn two_groups(_: &ControlCommand) -> ControlReply {
        let named = |group_id, remark: &str, all_shut| GroupInfo {
            group_id,
            remark: remark.into(),
            all_shut,
            ..GroupInfo::default()
        };
        ControlReply::Ok(ControlData::Groups {
            groups: vec![named(1, "work", true), named(2, "", false)],
        })
    }

    #[tokio::test]
    async fn group_list_carries_remark_and_mute_and_can_skip_the_cache() {
        let (client, recorded) = spawn_control("groups", two_groups);
        let resp = handle_group_list(&client, &json!({ "no_cache": true })).await;
        assert_eq!(resp.data[0]["group_remark"], "work");
        assert_eq!(resp.data[0]["group_all_shut"], -1);
        assert_eq!(resp.data[1]["group_all_shut"], 0);
        handle_group_list(&client, &json!({})).await;
        assert_eq!(
            *recorded.lock().expect("lock"),
            [
                ControlCommand::GetGroups { no_cache: true },
                ControlCommand::GetGroups { no_cache: false },
            ]
        );
    }

    #[test]
    fn group_notice_defaults_to_unpinned_with_confirmation() {
        let parse = |params: Value| parse_ext_mutation("_send_group_notice", 1, &params).ok();
        assert_eq!(parse(json!({ "content": "c" })), notice(false, true));
        assert_eq!(
            parse(json!({ "content": "c", "pinned": 1, "confirm_required": "0" })),
            notice(true, false)
        );
        assert_eq!(
            parse(json!({ "content": "c", "pinned": "true", "confirm_required": false })),
            notice(true, false)
        );
    }

    #[test]
    fn ban_duration_defaults_clamps_and_rejects_junk() {
        let parse = |duration: Value| {
            let params = json!({ "group_id": 1, "user_id": 2, "duration": duration });
            parse_basic_admin("set_group_ban", &params).ok()
        };
        let ban = |duration_sec| {
            Some(GroupAdminAction::Ban {
                group_id: 1,
                user_id: 2,
                duration_sec,
            })
        };
        assert_eq!(parse(Value::Null), ban(1800));
        assert_eq!(parse(json!("0")), ban(0));
        assert_eq!(parse(json!(4_294_967_296_u64)), ban(4_294_967_295));
        for junk in [json!("10m"), json!(-1), json!(1.5)] {
            assert_eq!(parse(junk), None);
        }
    }

    #[test]
    fn unreadable_flags_and_missing_remarks_are_rejected() {
        let request = |approve: Value| {
            let params = json!({ "flag": "f", "approve": approve });
            parse_basic_admin("set_group_add_request", &params).ok()
        };
        assert!(request(json!("true")).is_some());
        assert_eq!(request(json!("yes")), None);
        let remark = |params: Value| parse_ext_mutation("set_group_remark", 1, &params).ok();
        assert_eq!(remark(json!({})), None);
        assert_eq!(
            remark(json!({ "remark": "" })),
            Some(GroupExtAction::SetRemark {
                group_id: 1,
                remark: String::new(),
            })
        );
    }

    #[test]
    fn essence_removal_accepts_seq_and_random_without_a_message_id() {
        let by_seq = json!({ "group_id": 1, "msg_seq": 12, "msg_random": "34" });
        assert_eq!(
            parse_essence(&by_seq, EssenceOp::Remove).ok(),
            Some(GroupExtAction::DeleteEssenceBySeq {
                group_id: 1,
                msg_seq: "12".into(),
                msg_random: "34".into(),
            })
        );
        assert_eq!(parse_essence(&by_seq, EssenceOp::Add).ok(), None);
        assert_eq!(
            parse_essence(&json!({ "message_id": 7 }), EssenceOp::Remove).ok(),
            Some(GroupExtAction::DeleteEssence { onebot_id: 7 })
        );
    }

    #[test]
    fn encode_member_emits_every_go_cqhttp_key() {
        let out = encode_member(&member_42());
        for key in [
            "group_id",
            "user_id",
            "nickname",
            "card",
            "join_time",
            "last_sent_time",
            "role",
            "title",
            "title_expire_time",
            "shut_up_timestamp",
            "is_robot",
        ] {
            assert!(out.get(key).is_some(), "missing {key}");
        }
        assert_eq!(
            (out["level"].as_str(), out["sex"].as_str()),
            (Some("45"), Some("unknown"))
        );
        assert_eq!(
            (out["age"].as_u64(), out["area"].as_str()),
            (Some(0), Some(""))
        );
        assert_eq!(
            (
                out["unfriendly"].as_bool(),
                out["card_changeable"].as_bool()
            ),
            (Some(false), Some(false))
        );
    }

    #[tokio::test]
    async fn member_info_retries_from_server_and_merges_profile() {
        let (client, recorded) = spawn_control("retry", with_profile);
        let resp =
            handle_group_member_info(&client, &json!({ "group_id": 1, "user_id": 42 })).await;
        assert_eq!(resp.retcode, 0);
        assert_eq!(
            (resp.data["level"].as_str(), resp.data["join_time"].as_u64()),
            (Some("45"), Some(5))
        );
        assert_eq!(
            (resp.data["sex"].as_str(), resp.data["area"].as_str()),
            (Some("female"), Some("中国 广东"))
        );
        assert_eq!(resp.data["card_changeable"], false);
        let profile = ControlCommand::Account(AccountAction::GetStrangerInfo { user_id: 42 });
        assert_eq!(
            *recorded.lock().expect("lock"),
            vec![members_cmd(false), members_cmd(true), profile]
        );
        let _ = std::fs::remove_file(client.sock_path());
    }

    #[tokio::test]
    async fn member_info_survives_profile_failure_and_no_cache_misses_once() {
        let (client, recorded) = spawn_control("noprof", without_profile);
        let resp =
            handle_group_member_info(&client, &json!({ "group_id": 1, "user_id": 42 })).await;
        assert_eq!(
            (resp.retcode, resp.data["sex"].as_str()),
            (0, Some("unknown"))
        );
        recorded.lock().expect("lock").clear();
        let params = json!({ "group_id": 1, "user_id": 43, "no_cache": true });
        let miss = handle_group_member_info(&client, &params).await;
        assert_eq!(miss.retcode, 1404);
        assert_eq!(*recorded.lock().expect("lock"), vec![members_cmd(true)]);
        let _ = std::fs::remove_file(client.sock_path());
    }
}
