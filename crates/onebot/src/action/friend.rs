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
        "delete_friend" => {
            run_user_op(client, params, |user_id| AccountAction::DeleteFriend {
                user_id,
            })
            .await
        }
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
