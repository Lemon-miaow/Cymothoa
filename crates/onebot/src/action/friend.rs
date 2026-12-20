use control::{
    AccountAction, ControlClient, ControlCommand, ControlData, FriendInfo, GroupAdminAction,
};
use serde_json::{Value, json};

use super::{OneBotResponse, map_ctrl_err, param_bool, param_str, param_u64, unwrap_json_reply};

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
            Some(act) => unwrap_json_reply(client.request(ControlCommand::Account(act)).await),
            None => OneBotResponse::err(1400, "missing user_id"),
        },
        "set_friend_remark" => {
            let remark = param_str(params, "remark").unwrap_or_default();
            run_user_op(client, params, |user_id| AccountAction::SetFriendRemark {
                user_id,
                remark,
            })
            .await
        }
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
    let Some(user_id) = param_u64(params, "user_id") else {
        return OneBotResponse::err(1400, "missing user_id");
    };
    unwrap_json_reply(
        client
            .request(ControlCommand::Account(build(user_id)))
            .await,
    )
}

fn parse_delete_friend(params: &Value) -> Option<AccountAction> {
    let user_id = param_u64(params, "user_id").or_else(|| param_u64(params, "friend_id"))?;
    Some(AccountAction::DeleteFriend {
        user_id,
        temp_block: param_bool(params, "temp_block", false),
        temp_both_del: param_bool(params, "temp_both_del", false),
    })
}

async fn handle_friend_req(client: &ControlClient, params: &Value) -> OneBotResponse {
    let Some(flag) = param_str(params, "flag") else {
        return OneBotResponse::err(1400, "missing flag");
    };
    let act = GroupAdminAction::ApproveFriendAdd {
        flag,
        approve: param_bool(params, "approve", true),
        remark: param_str(params, "remark").unwrap_or_default(),
    };
    match client.request(ControlCommand::GroupAdmin(act)).await {
        Ok(_) => OneBotResponse::ok(Value::Null),
        Err(e) => map_ctrl_err(e),
    }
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
            parse_delete_friend(&json!({ "user_id": 7 })),
            delete(7, false, false)
        );
        assert_eq!(
            parse_delete_friend(
                &json!({ "friend_id": "8", "temp_block": "1", "temp_both_del": 1 })
            ),
            delete(8, true, true)
        );
        assert_eq!(parse_delete_friend(&json!({ "temp_block": true })), None);
    }
}
