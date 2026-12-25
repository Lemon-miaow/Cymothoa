use control::{AccountAction, ControlClient, ControlCommand, ControlData};
use serde_json::{Value, json};

use super::{
    OneBotResponse, Parsed, map_ctrl_err, optional_param, param_str, param_u32, param_u64,
    required_id, unwrap_json_reply,
};

pub async fn dispatch(
    client: &ControlClient,
    action: &str,
    params: &Value,
) -> Option<OneBotResponse> {
    let resp = match action {
        "get_version_info" => OneBotResponse::ok(json!({
            "app_name": "cymothoa",
            "app_version": control::VERSION,
            "protocol_version": "v11"
        })),
        "can_send_image" | "can_send_record" => OneBotResponse::ok(json!({ "yes": true })),
        "get_login_info" => handle_login_info(client).await,
        "get_status" => handle_status(client).await,
        "set_qq_profile" => handle_set_profile(client, params).await,
        "set_qq_avatar" => handle_set_avatar(client, params).await,
        "nc_get_user_status" => handle_user_status(client, params).await,
        "get_cookies" => {
            handle_account_json(
                client,
                AccountAction::GetCookies {
                    domain: param_str(params, "domain").unwrap_or_default(),
                },
            )
            .await
        }
        "get_csrf_token" => {
            handle_account_json(
                client,
                AccountAction::GetCsrfToken {
                    domain: param_str(params, "domain").unwrap_or_default(),
                },
            )
            .await
        }
        "get_credentials" => handle_credentials(client, params).await,
        "get_online_clients" => handle_account_json(client, AccountAction::GetOnlineClients).await,
        "clean_cache" => handle_account_ack(client, AccountAction::CleanCache).await,
        "set_self_longnick" => match parse_long_nick(params) {
            Some(act) => handle_account_ack(client, act).await,
            None => OneBotResponse::err(1400, "missing longNick"),
        },
        "set_restart" => handle_set_restart(client, params).await,
        _ => return None,
    };
    Some(resp)
}

fn parse_long_nick(params: &Value) -> Option<AccountAction> {
    let long_nick = param_str(params, "longNick").or_else(|| param_str(params, "long_nick"))?;
    Some(AccountAction::SetLongNick { long_nick })
}

async fn handle_login_info(client: &ControlClient) -> OneBotResponse {
    match client.request(ControlCommand::GetLoginState).await {
        Ok(ControlData::LoginState(s)) => match s.uin {
            Some(uin) => OneBotResponse::ok(json!({ "user_id": uin, "nickname": s.nickname })),
            None => OneBotResponse::err(1503, "account not logged in"),
        },
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

async fn handle_status(client: &ControlClient) -> OneBotResponse {
    match client.request(ControlCommand::GetStatus).await {
        Ok(ControlData::Status(s)) => OneBotResponse::ok(json!({
            "online": s.session_ready,
            "good": s.bridge_connected && s.session_ready
        })),
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

async fn handle_user_status(client: &ControlClient, params: &Value) -> OneBotResponse {
    match required_id(params, "user_id") {
        Ok(user_id) => handle_account_json(client, AccountAction::GetUserStatus { user_id }).await,
        Err(resp) => resp,
    }
}

async fn handle_set_profile(client: &ControlClient, params: &Value) -> OneBotResponse {
    match parse_profile(params) {
        Ok(act) => handle_account_json(client, act).await,
        Err(resp) => resp,
    }
}

fn parse_profile(params: &Value) -> Parsed<AccountAction> {
    Ok(AccountAction::SetSelfProfile {
        nickname: param_str(params, "nickname").unwrap_or_default(),
        company: param_str(params, "company").unwrap_or_default(),
        email: param_str(params, "email").unwrap_or_default(),
        college: param_str(params, "college").unwrap_or_default(),
        personal_note: param_str(params, "personal_note").unwrap_or_default(),
        sex: optional_param(params, "sex", param_sex)?,
    })
}

/// Reads the host's code: 0 unset, 1 male, 2 female.
fn param_sex(params: &Value, key: &str) -> Option<u32> {
    param_u32(params, key).filter(|code| *code <= 2)
}

async fn handle_set_avatar(client: &ControlClient, params: &Value) -> OneBotResponse {
    let Some(file) = param_str(params, "file") else {
        return OneBotResponse::err(1400, "missing file");
    };
    handle_account_json(client, AccountAction::SetSelfAvatar { path_or_url: file }).await
}

async fn handle_credentials(client: &ControlClient, params: &Value) -> OneBotResponse {
    let domain = param_str(params, "domain").unwrap_or_default();
    match client
        .request(ControlCommand::Account(AccountAction::GetCookies {
            domain,
        }))
        .await
    {
        Ok(ControlData::Json { value: c }) => {
            let cookie_str = c.get("cookies").and_then(Value::as_str).unwrap_or_default();
            let bkn = c.get("bkn").cloned().unwrap_or(json!(0));
            OneBotResponse::ok(json!({
                "cookies": cookie_str,
                "csrf_token": bkn,
            }))
        }
        Err(e) => map_ctrl_err(e),
        _ => OneBotResponse::err(1500, "unexpected reply"),
    }
}

async fn handle_set_restart(client: &ControlClient, params: &Value) -> OneBotResponse {
    let delay_ms = param_u64(params, "delay").unwrap_or(0).min(30_000);
    if delay_ms > 0 {
        let client = client.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            let _ = client.request(ControlCommand::RestartEngine).await;
        });
        return OneBotResponse::ok(json!({ "scheduled": true, "delay": delay_ms }));
    }
    match client.request(ControlCommand::RestartEngine).await {
        Ok(_) => OneBotResponse::ok(json!({ "scheduled": true, "delay": 0 })),
        Err(e) => map_ctrl_err(e),
    }
}

async fn handle_account_json(client: &ControlClient, action: AccountAction) -> OneBotResponse {
    unwrap_json_reply(client.request(ControlCommand::Account(action)).await)
}

async fn handle_account_ack(client: &ControlClient, action: AccountAction) -> OneBotResponse {
    match client.request(ControlCommand::Account(action)).await {
        Ok(_) => OneBotResponse::ok(Value::Null),
        Err(e) => map_ctrl_err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_nick_reads_napcat_name_and_snake_case_alias() {
        let set = |s: &str| {
            Some(AccountAction::SetLongNick {
                long_nick: s.into(),
            })
        };
        assert_eq!(
            parse_long_nick(&json!({ "longNick": "新签名" })),
            set("新签名")
        );
        assert_eq!(parse_long_nick(&json!({ "long_nick": "b" })), set("b"));
        assert_eq!(parse_long_nick(&json!({ "longNick": 5 })), set("5"));
    }

    #[test]
    fn profile_sex_is_optional_and_limited_to_the_host_codes() {
        let sex = |params: Value| match parse_profile(&params) {
            Ok(AccountAction::SetSelfProfile { sex, .. }) => Ok(sex),
            Ok(_) => Err(0),
            Err(resp) => Err(resp.retcode),
        };
        assert_eq!(sex(json!({ "nickname": "n" })), Ok(None));
        assert_eq!(sex(json!({ "sex": "2" })), Ok(Some(2)));
        assert_eq!(sex(json!({ "sex": 0 })), Ok(Some(0)));
        assert_eq!(sex(json!({ "sex": 3 })), Err(1400));
        assert_eq!(sex(json!({ "sex": "male" })), Err(1400));
    }

    #[tokio::test]
    async fn missing_long_nick_is_rejected_before_the_engine() {
        let client = ControlClient::new("/tmp/nonexistent_cym_longnick.sock");
        let resp = dispatch(&client, "set_self_longnick", &json!({}))
            .await
            .expect("routed");
        assert_eq!(resp.retcode, 1400);
    }
}
