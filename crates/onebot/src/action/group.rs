use control::{
    AccountAction, ControlClient, ControlCommand, ControlData, GroupAdminAction, GroupExtAction,
    GroupInfo, GroupMemberInfo,
};
use serde_json::{Value, json};

use super::{
    OneBotResponse, map_ctrl_err, param_bool, param_i64, param_str, param_u64, unwrap_json_reply,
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
        "get_group_list" => handle_group_list(client).await,
        "get_group_member_list" => handle_group_members(client, params).await,
        "get_group_member_info" => handle_group_member_info(client, params).await,
        "get_group_system_msg" => unwrap_json_reply(
            client
                .request(ControlCommand::GroupExt(GroupExtAction::GetSystemMsg))
                .await,
        ),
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
            run_group_ext(client, params, |group_id| {
                Some(GroupExtAction::GetGroupInfo { group_id })
            })
            .await
        }
        "get_group_honor_info" => {
            run_group_ext(client, params, |group_id| {
                Some(GroupExtAction::GetHonorInfo {
                    group_id,
                    honor_type: param_str(params, "type").unwrap_or_else(|| "all".into()),
                })
            })
            .await
        }
        "get_group_at_all_remain" => {
            run_group_ext(client, params, |group_id| {
                Some(GroupExtAction::GetAtAllRemain { group_id })
            })
            .await
        }
        "get_group_shut_list" => {
            run_group_ext(client, params, |group_id| {
                Some(GroupExtAction::GetShutList { group_id })
            })
            .await
        }
        "get_essence_msg_list" => {
            run_group_ext(client, params, |group_id| {
                Some(GroupExtAction::GetEssenceList { group_id })
            })
            .await
        }
        "_get_group_notice" => {
            run_group_ext(client, params, |group_id| {
                Some(GroupExtAction::GetNotice { group_id })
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

fn parse_ext_mutation(action: &str, group_id: u64, params: &Value) -> Option<GroupExtAction> {
    match action {
        "set_group_whole_ban" => Some(GroupExtAction::SetWholeBan {
            group_id,
            enable: param_bool(params, "enable", true),
        }),
        "set_group_admin" => Some(GroupExtAction::SetAdmin {
            group_id,
            user_id: param_u64(params, "user_id")?,
            enable: param_bool(params, "enable", true),
        }),
        "set_group_leave" => Some(GroupExtAction::Leave {
            group_id,
            is_dismiss: param_bool(params, "is_dismiss", false),
        }),
        "set_group_remark" => Some(GroupExtAction::SetRemark {
            group_id,
            remark: param_str(params, "remark").unwrap_or_default(),
        }),
        "_send_group_notice" => Some(GroupExtAction::SendNotice {
            group_id,
            content: param_str(params, "content")?,
            image: param_str(params, "image"),
            pinned: param_bool(params, "pinned", false),
            confirm_required: param_bool(params, "confirm_required", true),
        }),
        "_del_group_notice" => Some(GroupExtAction::DeleteNotice {
            group_id,
            notice_id: param_str(params, "notice_id")?,
        }),
        _ => None,
    }
}

async fn run_group_ext(
    client: &ControlClient,
    params: &Value,
    build: impl FnOnce(u64) -> Option<GroupExtAction>,
) -> OneBotResponse {
    let Some(gid) = param_u64(params, "group_id") else {
        return OneBotResponse::err(1400, "missing group_id");
    };
    let Some(act) = build(gid) else {
        return OneBotResponse::err(1400, "missing required group parameter");
    };
    unwrap_json_reply(client.request(ControlCommand::GroupExt(act)).await)
}

#[derive(Clone, Copy)]
enum EssenceOp {
    Add,
    Remove,
}

async fn run_essence(client: &ControlClient, params: &Value, op: EssenceOp) -> OneBotResponse {
    let Some(id) = param_i64(params, "message_id").map(|v| v as i32) else {
        return OneBotResponse::err(1400, "missing message_id");
    };
    let act = match op {
        EssenceOp::Add => GroupExtAction::SetEssence { onebot_id: id },
        EssenceOp::Remove => GroupExtAction::DeleteEssence { onebot_id: id },
    };
    unwrap_json_reply(client.request(ControlCommand::GroupExt(act)).await)
}

async fn handle_basic_admin(
    client: &ControlClient,
    action: &str,
    params: &Value,
) -> OneBotResponse {
    let Some(admin) = parse_basic_admin(action, params) else {
        return OneBotResponse::err(1400, "invalid admin parameters");
    };
    match client.request(ControlCommand::GroupAdmin(admin)).await {
        Ok(_) => OneBotResponse::ok(Value::Null),
        Err(e) => map_ctrl_err(e),
    }
}

fn parse_basic_admin(action: &str, params: &Value) -> Option<GroupAdminAction> {
    match action {
        "set_group_ban" => Some(GroupAdminAction::Ban {
            group_id: param_u64(params, "group_id")?,
            user_id: param_u64(params, "user_id")?,
            duration_sec: param_u64(params, "duration").unwrap_or(1800) as u32,
        }),
        "set_group_kick" => Some(GroupAdminAction::Kick {
            group_id: param_u64(params, "group_id")?,
            user_id: param_u64(params, "user_id")?,
            reject_add_request: param_bool(params, "reject_add_request", false),
        }),
        "set_group_card" => Some(GroupAdminAction::SetCard {
            group_id: param_u64(params, "group_id")?,
            user_id: param_u64(params, "user_id")?,
            card: param_str(params, "card").unwrap_or_default(),
        }),
        "set_group_name" => Some(GroupAdminAction::SetName {
            group_id: param_u64(params, "group_id")?,
            group_name: param_str(params, "group_name")?,
        }),
        "set_group_add_request" => Some(GroupAdminAction::ApproveGroupAdd {
            flag: param_str(params, "flag")?,
            sub_type: param_str(params, "sub_type").unwrap_or_else(|| "add".into()),
            approve: param_bool(params, "approve", true),
            reason: param_str(params, "reason").unwrap_or_default(),
        }),
        _ => None,
    }
}

async fn handle_group_list(client: &ControlClient) -> OneBotResponse {
    match client.request(ControlCommand::GetGroups).await {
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
        "member_count": g.member_count,
        "max_member_count": g.max_member_count,
    })
}

async fn handle_group_members(client: &ControlClient, params: &Value) -> OneBotResponse {
    let Some(group_id) = param_u64(params, "group_id") else {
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
        (param_u64(params, "group_id"), param_u64(params, "user_id"))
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
mod tests {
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

    fn spawn_control(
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

    #[test]
    fn group_notice_defaults_to_unpinned_with_confirmation() {
        let parse = |params: Value| parse_ext_mutation("_send_group_notice", 1, &params);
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
