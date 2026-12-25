use control::{ControlClient, ControlCommand, ShareTarget, SocialAction};
use serde_json::{Value, json};

use super::{
    OneBotResponse, Parsed, missing, optional_id, optional_param, param_flag, param_i64, param_str,
    param_u32, required_id, required_param, unwrap_json_reply,
};

pub async fn dispatch(
    client: &ControlClient,
    action: &str,
    params: &Value,
) -> Option<OneBotResponse> {
    if matches!(action, "send_group_ark_share" | "ArkShareGroup") {
        return Some(group_ark(client, params).await);
    }
    Some(match parse_social(action, params)? {
        Ok(act) => unwrap_json_reply(client.request(ControlCommand::Social(act)).await),
        Err(resp) => resp,
    })
}

fn parse_social(action: &str, params: &Value) -> Option<Parsed<SocialAction>> {
    let parsed = match action {
        "get_profile_like" => parse_profile_like(params),
        "get_doubt_friends_add_request" => {
            count(params, "count", 50).map(|count| SocialAction::GetDoubtFriendRequests { count })
        }
        "set_doubt_friends_add_request" => parse_doubt_approval(params),
        "get_robot_uin_range" => Ok(SocialAction::GetRobotUinRange),
        "set_online_status" => parse_online_status(params),
        "set_diy_online_status" => parse_custom_status(params),
        "get_clientkey" => Ok(SocialAction::GetClientKey),
        "translate_en2zh" => parse_words(params),
        "send_ark_share" | "ArkSharePeer" => parse_share(params),
        other => return parse_collection(other, params),
    };
    Some(parsed)
}

fn parse_profile_like(params: &Value) -> Parsed<SocialAction> {
    Ok(SocialAction::GetProfileLike {
        user_id: optional_id(params, "user_id")?,
        start: count(params, "start", 0)?,
        count: count(params, "count", 10)?,
    })
}

fn parse_collection(action: &str, params: &Value) -> Option<Parsed<SocialAction>> {
    let parsed = match action {
        "create_collection" => {
            let raw_data = param_str(params, "rawData").or_else(|| param_str(params, "raw_data"));
            match (raw_data, param_str(params, "brief")) {
                (Some(raw_data), Some(brief)) => {
                    Ok(SocialAction::CreateCollection { raw_data, brief })
                }
                _ => Err(missing("rawData or brief")),
            }
        }
        "get_collection_list" => parse_collection_query(params),
        _ => return None,
    };
    Some(parsed)
}

fn parse_collection_query(params: &Value) -> Parsed<SocialAction> {
    Ok(SocialAction::GetCollections {
        category: required_param(params, "category", param_i64)?,
        count: count(params, "count", 50)?,
    })
}

fn parse_doubt_approval(params: &Value) -> Parsed<SocialAction> {
    let uid = required_param(params, "flag", param_str)?;
    if !optional_param(params, "approve", param_flag)?.unwrap_or(true) {
        return Err(OneBotResponse::err(
            1501,
            "no confirmed host call rejects a doubtful friend request",
        ));
    }
    Ok(SocialAction::ApproveDoubtFriend { uid })
}

fn parse_online_status(params: &Value) -> Parsed<SocialAction> {
    Ok(SocialAction::SetOnlineStatus {
        status: required_param(params, "status", param_u32)?,
        ext_status: required_param(params, "ext_status", param_u32)?,
        battery_status: required_param(params, "battery_status", param_u32)?,
    })
}

fn parse_custom_status(params: &Value) -> Parsed<SocialAction> {
    let face_type = optional_param(params, "face_type", param_str)?;
    Ok(SocialAction::SetCustomStatus {
        face_id: required_param(params, "face_id", param_str)?,
        face_type: face_type.unwrap_or_else(|| "1".into()),
        wording: param_str(params, "wording").unwrap_or_else(|| " ".into()),
    })
}

fn parse_words(params: &Value) -> Parsed<SocialAction> {
    let words: Option<Vec<String>> = params
        .get("words")
        .and_then(Value::as_array)
        .and_then(|list| list.iter().map(|w| w.as_str().map(str::to_owned)).collect());
    match words {
        Some(words) => Ok(SocialAction::TranslateEnToZh { words }),
        None => Err(OneBotResponse::err(
            1400,
            "words must be an array of strings",
        )),
    }
}

fn parse_share(params: &Value) -> Parsed<SocialAction> {
    let group_id = optional_id(params, "group_id")?;
    let user_id = optional_id(params, "user_id")?;
    let target = match (group_id, user_id) {
        (Some(group_id), _) => ShareTarget::Group { group_id },
        (None, Some(user_id)) => ShareTarget::User {
            user_id,
            phone: param_str(params, "phone_number").unwrap_or_default(),
        },
        (None, None) => return Err(missing("group_id or user_id")),
    };
    Ok(SocialAction::ShareContact { target })
}

async fn group_ark(client: &ControlClient, params: &Value) -> OneBotResponse {
    let group_id = match required_id(params, "group_id") {
        Ok(group_id) => group_id,
        Err(resp) => return resp,
    };
    let act = SocialAction::ShareContact {
        target: ShareTarget::Group { group_id },
    };
    let resp = unwrap_json_reply(client.request(ControlCommand::Social(act)).await);
    if resp.retcode != 0 {
        return resp;
    }
    match resp.data.get("arkJson").and_then(Value::as_str) {
        Some(ark) if !ark.is_empty() => OneBotResponse::ok(json!(ark)),
        _ => OneBotResponse::err(1500, "host returned no group card"),
    }
}

fn count(params: &Value, key: &str, default: u32) -> Parsed<u32> {
    Ok(optional_param(params, key, param_u32)?.unwrap_or(default))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(action: &str, params: &Value) -> Parsed<SocialAction> {
        parse_social(action, params).expect("routed")
    }

    #[test]
    fn napcat_defaults_fill_omitted_fields() {
        assert_eq!(
            parsed("get_profile_like", &json!({})).ok(),
            Some(SocialAction::GetProfileLike {
                user_id: None,
                start: 0,
                count: 10
            })
        );
        assert_eq!(
            parsed("set_diy_online_status", &json!({ "face_id": 358 })).ok(),
            Some(SocialAction::SetCustomStatus {
                face_id: "358".into(),
                face_type: "1".into(),
                wording: " ".into(),
            })
        );
        assert_eq!(
            parsed(
                "get_collection_list",
                &json!({ "category": "2", "count": "5" })
            )
            .ok(),
            Some(SocialAction::GetCollections {
                category: 2,
                count: 5
            })
        );
    }

    #[test]
    fn share_prefers_the_group_and_keeps_the_phone_for_users() {
        let group = parsed("ArkSharePeer", &json!({ "group_id": "7", "user_id": 8 }));
        assert_eq!(
            group.ok(),
            Some(SocialAction::ShareContact {
                target: ShareTarget::Group { group_id: 7 }
            })
        );
        let user = parsed(
            "send_ark_share",
            &json!({ "group_id": 0, "user_id": 8, "phone_number": 138 }),
        );
        assert_eq!(
            user.ok(),
            Some(SocialAction::ShareContact {
                target: ShareTarget::User {
                    user_id: 8,
                    phone: "138".into()
                }
            })
        );
    }

    #[test]
    fn malformed_requests_are_refused_before_the_engine() {
        let code = |action: &str, params: Value| parsed(action, &params).err().map(|r| r.retcode);
        assert_eq!(
            code("set_online_status", json!({ "status": 10 })),
            Some(1400)
        );
        assert_eq!(
            code("translate_en2zh", json!({ "words": ["a", 1] })),
            Some(1400)
        );
        assert_eq!(
            code("get_profile_like", json!({ "user_id": "12345 " })),
            Some(1400)
        );
        assert_eq!(code("set_doubt_friends_add_request", json!({})), Some(1400));
        let answer = |approve: &str| json!({ "flag": "u_1", "approve": approve });
        assert_eq!(
            code("set_doubt_friends_add_request", answer("False")),
            Some(1501)
        );
        assert_eq!(
            code("set_doubt_friends_add_request", answer("nope")),
            Some(1400)
        );
        assert_eq!(
            code("create_collection", json!({ "brief": "b" })),
            Some(1400)
        );
        assert_eq!(code("send_ark_share", json!({})), Some(1400));
        assert!(parse_social("not_social", &json!({})).is_none());
    }

    #[tokio::test]
    async fn group_card_needs_a_group_id() {
        let client = ControlClient::new("/tmp/nonexistent_cym_social.sock");
        let resp = dispatch(&client, "ArkShareGroup", &json!({}))
            .await
            .expect("routed");
        assert_eq!(resp.retcode, 1400);
    }
}
