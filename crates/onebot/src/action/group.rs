use control::{
    ControlClient, ControlCommand, ControlData, GroupAdminAction, GroupExtAction, GroupInfo,
    GroupMemberInfo,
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
    match client
        .request(ControlCommand::GetGroupMembers { group_id })
        .await
    {
        Ok(ControlData::GroupMembers { members }) => {
            let out: Vec<Value> = members.iter().map(encode_member).collect();
            OneBotResponse::ok(Value::Array(out))
        }
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

async fn handle_group_member_info(client: &ControlClient, params: &Value) -> OneBotResponse {
    let (Some(group_id), Some(user_id)) =
        (param_u64(params, "group_id"), param_u64(params, "user_id"))
    else {
        return OneBotResponse::err(1400, "missing group_id or user_id");
    };
    match client
        .request(ControlCommand::GetGroupMembers { group_id })
        .await
    {
        Ok(ControlData::GroupMembers { members }) => {
            match members.iter().find(|m| m.uin == user_id) {
                Some(m) => OneBotResponse::ok(encode_member(m)),
                None => OneBotResponse::err(1404, "member not found"),
            }
        }
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

fn encode_member(m: &GroupMemberInfo) -> Value {
    json!({
        "group_id": m.group_id,
        "user_id": m.uin,
        "nickname": m.nickname,
        "card": m.card,
        "role": m.role,
    })
}
