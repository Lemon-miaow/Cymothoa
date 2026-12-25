use control::{
    AccountAction, ControlClient, ControlCommand, ControlData, FriendInfo, GroupAdminAction,
};
use serde_json::{Value, json};

use super::{
    OneBotResponse, Parsed, map_ctrl_err, missing, optional_id, optional_param, param_flag,
    param_str, param_u64, required_id, required_param, unwrap_json_reply,
};

pub async fn dispatch(
    client: &ControlClient,
    action: &str,
    params: &Value,
) -> Option<OneBotResponse> {
    let resp = match action {
        "get_friend_list" => handle_friend_list(client).await,
        "get_friends_with_category" => unwrap_json_reply(
            client
                .request(ControlCommand::Account(
                    AccountAction::GetFriendsWithCategory,
                ))
                .await,
        ),
        "get_stranger_info" => {
            run_user_op(client, params, |user_id| AccountAction::GetStrangerInfo {
                user_id,
            })
            .await
        }
        "send_like" => {
            let times = param_u64(params, "times").unwrap_or(1).min(10) as u32;
            run_user_op(client, params, |user_id| AccountAction::SendLike {
                user_id,
                times,
            })
            .await
        }
        "delete_friend" => match parse_delete_friend(params) {
            Ok(act) => unwrap_json_reply(client.request(ControlCommand::Account(act)).await),
            Err(resp) => resp,
        },
        "set_friend_remark" => match param_str(params, "remark") {
            Some(remark) => {
                run_user_op(client, params, |user_id| AccountAction::SetFriendRemark {
                    user_id,
                    remark,
                })
                .await
            }
            None => missing("remark"),
        },
        "set_friend_add_request" => handle_friend_req(client, params).await,
        _ => return None,
    };
    Some(resp)
}

async fn handle_friend_list(client: &ControlClient) -> OneBotResponse {
    match client.request(ControlCommand::GetFriends).await {
        Ok(ControlData::Friends { friends }) => {
            let out: Vec<Value> = friends.iter().map(encode_friend).collect();
            OneBotResponse::ok(Value::Array(out))
        }
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

fn encode_friend(f: &FriendInfo) -> Value {
    json!({ "user_id": f.uin, "nickname": f.nickname, "remark": f.remark })
}

async fn run_user_op(
    client: &ControlClient,
    params: &Value,
    build: impl FnOnce(u64) -> AccountAction,
) -> OneBotResponse {
    let user_id = match required_id(params, "user_id") {
        Ok(user_id) => user_id,
        Err(resp) => return resp,
    };
    unwrap_json_reply(
        client
            .request(ControlCommand::Account(build(user_id)))
            .await,
    )
}

fn parse_delete_friend(params: &Value) -> Parsed<AccountAction> {
    let user_id = optional_id(params, "user_id")?.or(optional_id(params, "friend_id")?);
    Ok(AccountAction::DeleteFriend {
        user_id: user_id.ok_or_else(|| missing("user_id"))?,
        temp_block: optional_param(params, "temp_block", param_flag)?.unwrap_or(false),
        temp_both_del: optional_param(params, "temp_both_del", param_flag)?.unwrap_or(false),
    })
}

async fn handle_friend_req(client: &ControlClient, params: &Value) -> OneBotResponse {
    let act = match parse_friend_req(params) {
        Ok(act) => act,
        Err(resp) => return resp,
    };
    match client.request(ControlCommand::GroupAdmin(act)).await {
        Ok(_) => OneBotResponse::ok(Value::Null),
        Err(e) => map_ctrl_err(e),
    }
}

fn parse_friend_req(params: &Value) -> Parsed<GroupAdminAction> {
    Ok(GroupAdminAction::ApproveFriendAdd {
        flag: required_param(params, "flag", param_str)?,
        approve: optional_param(params, "approve", param_flag)?.unwrap_or(true),
        remark: optional_param(params, "remark", param_str)?.unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delete(user_id: u64, temp_block: bool, temp_both_del: bool) -> Option<AccountAction> {
        Some(AccountAction::DeleteFriend {
            user_id,
            temp_block,
            temp_both_del,
        })
    }

    #[test]
    fn delete_friend_flags_default_off_and_accept_napcat_forms() {
        assert_eq!(
            parse_delete_friend(&json!({ "user_id": 7 })).ok(),
            delete(7, false, false)
        );
        let napcat_form = json!({ "friend_id": "8", "temp_block": "1", "temp_both_del": 1 });
        assert_eq!(
            parse_delete_friend(&napcat_form).ok(),
            delete(8, true, true)
        );
        let nobody = json!({ "temp_block": true });
        assert_eq!(parse_delete_friend(&nobody).ok(), None);
    }

    #[test]
    fn an_unreadable_approve_never_accepts_a_friend_request() {
        let approve = |params: Value| match parse_friend_req(&params) {
            Ok(GroupAdminAction::ApproveFriendAdd { approve, .. }) => Some(approve),
            _ => None,
        };
        assert_eq!(approve(json!({ "flag": "f" })), Some(true));
        assert_eq!(approve(json!({ "flag": "f", "approve": "0" })), Some(false));
        assert_eq!(approve(json!({ "flag": "f", "approve": "nope" })), None);
    }
}
