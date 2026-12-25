use std::borrow::Cow;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use bridge::BridgeHandle;
use control::{ControlReply, ErrorCode, OutSegment, ShareTarget, SocialAction};
use serde_json::{Value, json};

use crate::error::EngineError;
use crate::ext_chat_tools::{json_reply, svc_list};
use crate::ext_commands::{ExtCtx, bridge_err, call_svc, err, svc_ack, svc_call, svc_value};
use crate::host_result::host_rejection;
use crate::identity::{resolve_uids_to_uins, resolve_uin_to_uid};

const LIKER_LISTS: [&str; 2] = ["/voteInfo/userInfos", "/favoriteInfo/userInfos"];

pub async fn execute_social_action(ctx: &ExtCtx<'_>, action: SocialAction) -> ControlReply {
    match action {
        SocialAction::GetProfileLike {
            user_id,
            start,
            count,
        } => json_reply(profile_like(ctx, user_id, start, count).await),
        SocialAction::GetDoubtFriendRequests { count } => {
            json_reply(doubt_friend_requests(ctx, count).await)
        }
        SocialAction::ApproveDoubtFriend { uid } => {
            let args = vec![json!(uid), json!(""), json!("")];
            svc_ack(ctx.bridge, "buddy", "approvalDoubtBuddyReq", args).await
        }
        SocialAction::GetRobotUinRange => {
            let req = json!({ "justFetchMsgConfig": "1", "type": 1, "version": 0, "aioKeywordVersion": 0 });
            let ranges = svc_list(
                ctx.bridge,
                "robot",
                "getRobotUinRange",
                vec![req],
                "/response/robotUinRanges",
            )
            .await;
            json_reply(ranges.map(Value::Array))
        }
        SocialAction::SetOnlineStatus {
            status,
            ext_status,
            battery_status,
        } => {
            let req = json!({ "status": status, "extStatus": ext_status, "batteryStatus": battery_status });
            svc_ack(ctx.bridge, "msg", "setStatus", vec![req]).await
        }
        SocialAction::SetCustomStatus {
            face_id,
            face_type,
            wording,
        } => {
            let req = json!({
                "status": 10, "extStatus": 2000, "batteryStatus": 0,
                "customStatus": { "faceId": face_id, "wording": wording, "faceType": face_type },
            });
            svc_ack(ctx.bridge, "msg", "setStatus", vec![req]).await
        }
        other => execute_social_extras(ctx, other).await,
    }
}

async fn execute_social_extras(ctx: &ExtCtx<'_>, action: SocialAction) -> ControlReply {
    match action {
        SocialAction::GetClientKey => json_reply(client_key(ctx).await),
        SocialAction::TranslateEnToZh { words } => {
            let translated = svc_list(
                ctx.bridge,
                "rich_media",
                "translateEnWordToZn",
                vec![json!(words)],
                "/words",
            )
            .await;
            json_reply(translated.map(|words| json!({ "words": words })))
        }
        SocialAction::ShareContact { target } => share_contact(ctx.bridge, &target).await,
        SocialAction::CreateCollection { raw_data, brief } => {
            create_collection(ctx, &raw_data, &brief).await
        }
        SocialAction::GetCollections { category, count } => {
            let req = json!({
                "category": category, "groupId": -1, "forceSync": true,
                "forceFromDb": false, "timeStamp": "0", "count": count, "searchDown": true,
            });
            json_reply(collections(ctx, req).await)
        }
        _ => err(ErrorCode::Internal, "social action already handled"),
    }
}

async fn profile_like(
    ctx: &ExtCtx<'_>,
    user_id: Option<u64>,
    start: u32,
    count: u32,
) -> Result<Value, ControlReply> {
    let other = user_id.filter(|&uin| Some(uin) != ctx.self_uin);
    let uid = match other {
        None => ctx.self_uid.map(str::to_owned),
        Some(uin) => resolve_uin_to_uid(ctx.store, ctx.bridge, uin).await,
    };
    let Some(uid) = uid else {
        return Err(err(ErrorCode::NotFound, "user uid unresolved"));
    };
    let req = json!({
        "friendUids": [uid], "basic": 1, "vote": 1, "favorite": 0, "userProfile": 1,
        "type": if other.is_none() { 2 } else { 1 }, "start": start, "limit": count,
    });
    let infos = svc_list(
        ctx.bridge,
        "profile_like",
        "getBuddyProfileLike",
        vec![req],
        "/info/userLikeInfos",
    )
    .await?;
    let Some(mut info) = infos.into_iter().next() else {
        return Err(err(
            ErrorCode::NotFound,
            "host returned no profile like info",
        ));
    };
    let uins = resolve_uids_to_uins(ctx.store, ctx.bridge, &liker_uids(&info)).await;
    attach_liker_uins(&mut info, &uins);
    Ok(info)
}

fn liker_uids(info: &Value) -> Vec<String> {
    LIKER_LISTS
        .iter()
        .filter_map(|path| info.pointer(path).and_then(Value::as_array))
        .flatten()
        .filter_map(|user| user.get("uid").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn attach_liker_uins(info: &mut Value, uins: &HashMap<String, u64>) {
    for path in LIKER_LISTS {
        let Some(users) = info.pointer_mut(path).and_then(Value::as_array_mut) else {
            continue;
        };
        for user in users.iter_mut().filter_map(Value::as_object_mut) {
            let uid = user.get("uid").and_then(Value::as_str).unwrap_or_default();
            let uin = uins.get(uid).copied().unwrap_or(0);
            user.insert("uin".into(), json!(uin));
        }
    }
}

async fn doubt_friend_requests(ctx: &ExtCtx<'_>, count: u32) -> Result<Value, ControlReply> {
    let args = vec![json!(count)];
    let items = svc_list(ctx.bridge, "helper", "getDoubtBuddyReq", args, "/doubtList").await?;
    let uids: Vec<String> = items.iter().map(|i| text(i, "uid").to_owned()).collect();
    let uins = resolve_uids_to_uins(ctx.store, ctx.bridge, &uids).await;
    Ok(items.iter().map(|i| doubt_request(i, &uins)).collect())
}

fn doubt_request(item: &Value, uins: &HashMap<String, u64>) -> Value {
    let field = |key: &str| item.get(key).cloned().unwrap_or(Value::Null);
    let uid = text(item, "uid");
    json!({
        "flag": uid,
        "uin": uins.get(uid).copied().unwrap_or(0),
        "nick": field("nick"),
        "source": field("source"),
        "reason": field("reason"),
        "msg": field("msg"),
        "group_code": field("groupCode"),
        "time": field("reqTime"),
        "type": "doubt",
    })
}

async fn client_key(ctx: &ExtCtx<'_>) -> Result<Value, ControlReply> {
    let args = vec![json!("")];
    let raw = svc_value(ctx.bridge, "ticket", "forceFetchClientKey", args).await?;
    match raw.get("clientKey").and_then(Value::as_str) {
        Some(key) if !key.is_empty() => Ok(json!({ "clientkey": key })),
        _ => Err(err(ErrorCode::HostRejected, "host returned no clientkey")),
    }
}

async fn collections(ctx: &ExtCtx<'_>, req: Value) -> Result<Value, ControlReply> {
    let raw = svc_value(ctx.bridge, "collection", "getCollectionItemList", vec![req]).await?;
    let items = raw.pointer("/collectionSearchList/collectionItemList");
    if items.is_some_and(Value::is_array) {
        Ok(raw)
    } else {
        Err(err(
            ErrorCode::HostRejected,
            "host returned no collection list",
        ))
    }
}

/// Replaces every `Contact` segment by its card, borrowing when there is none.
pub(crate) async fn resolve_contacts<'a>(
    bridge: &BridgeHandle,
    segments: &'a [OutSegment],
) -> Result<Cow<'a, [OutSegment]>, EngineError> {
    let is_contact = |segment: &OutSegment| matches!(segment, OutSegment::Contact { .. });
    if !segments.iter().any(is_contact) {
        return Ok(Cow::Borrowed(segments));
    }
    let mut resolved = Vec::with_capacity(segments.len());
    for segment in segments {
        let sendable = match segment {
            OutSegment::Contact { target } => OutSegment::Json {
                data: contact_card(bridge, target).await?.ark,
            },
            other => other.clone(),
        };
        resolved.push(sendable);
    }
    Ok(Cow::Owned(resolved))
}

async fn share_contact(bridge: &BridgeHandle, target: &ShareTarget) -> ControlReply {
    let card = contact_card(bridge, target).await;
    json_reply(card.map(|card| card.reply).map_err(|e| match e {
        EngineError::HostRejected(reason) => err(ErrorCode::HostRejected, reason),
        EngineError::Bridge(e) => bridge_err(&e),
        e => err(ErrorCode::BridgeFailed, e.to_string()),
    }))
}

struct ContactCard {
    reply: Value,
    ark: String,
}

async fn contact_card(
    bridge: &BridgeHandle,
    target: &ShareTarget,
) -> Result<ContactCard, EngineError> {
    let (service, method, args, ark_key) = match target {
        ShareTarget::Group { group_id } => (
            "group",
            "getGroupRecommendContactArkJson",
            vec![json!(group_id.to_string())],
            "arkJson",
        ),
        ShareTarget::User { user_id, phone } => (
            "buddy",
            "getBuddyRecommendContactArkJson",
            vec![json!(user_id.to_string()), json!(phone)],
            "arkMsg",
        ),
    };
    let reply = call_svc(bridge, service, method, args).await?;
    if let Some(reason) = host_rejection(&reply) {
        return Err(EngineError::HostRejected(reason));
    }
    let ark = text(&reply, ark_key).to_owned();
    if ark.is_empty() {
        return Err(EngineError::HostRejected(format!(
            "{service}.{method} returned no {ark_key}"
        )));
    }
    Ok(ContactCard { reply, ark })
}

async fn create_collection(ctx: &ExtCtx<'_>, raw_data: &str, brief: &str) -> ControlReply {
    let (Some(uin), Some(uid)) = (ctx.self_uin, ctx.self_uid) else {
        return err(ErrorCode::NotReady, "account not logged in");
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
        .to_string();
    let req = json!({
        "commInfo": {
            "bid": 1, "category": 2,
            "author": {
                "type": 1, "numId": uin.to_string(), "strId": ctx.self_nick,
                "groupId": "0", "groupName": "", "uid": uid,
            },
            "customGroupId": "0", "createTime": now_ms, "sequence": now_ms,
        },
        "richMediaSummary": {
            "originalUri": "", "publisher": "", "richMediaVersion": 0, "subTitle": "",
            "title": "", "brief": brief, "picList": [], "contentType": 1,
        },
        "richMediaContent": { "rawData": raw_data, "bizDataList": [], "picList": [], "fileList": [] },
        "need_share_url": false,
    });
    svc_call(
        ctx.bridge,
        "collection",
        "createNewCollectionItem",
        vec![req],
    )
    .await
}

fn text<'v>(item: &'v Value, key: &str) -> &'v str {
    item.get(key).and_then(Value::as_str).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use control::ControlData;

    use super::*;
    use crate::ext_chat_tools::tests::Fixture;

    fn social_host(fn_name: &str, args: &[Value]) -> Value {
        match fn_name {
            "getBuddyProfileLike" => json!({ "result": 0, "info": { "userLikeInfos": [{
                "uid": args[0]["friendUids"][0], "voteInfo": { "userInfos": [{ "uid": "u_l" }] },
            }] } }),
            "getDoubtBuddyReq" => json!({ "doubtList": [
                { "uid": "u_l", "nick": "n", "reqTime": "9", "groupCode": "3", "msg": "hi" },
            ] }),
            "forceFetchClientKey" => json!({ "result": 0, "clientKey": "" }),
            _ => json!({ "result": 0 }),
        }
    }

    async fn fixture(label: &str) -> Fixture {
        let fx = Fixture::new(label, social_host).await;
        let known = [("u_x".to_owned(), 5), ("u_l".to_owned(), 8)];
        fx.store.identities().put(&known).expect("put");
        fx
    }

    fn json_of(reply: ControlReply) -> Value {
        match reply {
            ControlReply::Ok(ControlData::Json { value }) => value,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn profile_likes_ask_for_self_or_a_resolved_friend() {
        let fx = fixture("social_like").await;
        for user_id in [None, Some(1), Some(5)] {
            let action = SocialAction::GetProfileLike {
                user_id,
                start: 0,
                count: 3,
            };
            let info = json_of(execute_social_action(&fx.ctx(), action).await);
            assert_eq!(info["voteInfo"]["userInfos"][0]["uin"], json!(8));
        }
        let asked: Vec<(Value, Value)> = fx
            .calls()
            .into_iter()
            .map(|c| (c.1[0]["friendUids"][0].clone(), c.1[0]["type"].clone()))
            .collect();
        let me = (json!("u_self"), json!(2));
        assert_eq!(asked, [me.clone(), me, (json!("u_x"), json!(1))]);
        fx.finish();
    }

    #[tokio::test]
    async fn doubt_requests_map_to_flags_and_uins() {
        let fx = fixture("social_doubt").await;
        let list = json_of(
            execute_social_action(&fx.ctx(), SocialAction::GetDoubtFriendRequests { count: 4 })
                .await,
        );
        assert_eq!(
            list,
            json!([{ "flag": "u_l", "uin": 8, "nick": "n", "source": null, "reason": null,
                "msg": "hi", "group_code": "3", "time": "9", "type": "doubt" }])
        );
        assert_eq!(fx.calls()[0].1, [json!(4)]);
        fx.finish();
    }

    fn positional_host(_fn_name: &str, _args: &[Value]) -> Value {
        json!({ "result": 0, "errMsg": "", "arg2": [] })
    }

    #[tokio::test]
    async fn replies_without_their_named_field_are_errors() {
        let fx = Fixture::new("social_positional", positional_host).await;
        let group = ShareTarget::Group { group_id: 900 };
        let actions = [
            SocialAction::GetRobotUinRange,
            SocialAction::GetDoubtFriendRequests { count: 4 },
            SocialAction::TranslateEnToZh {
                words: vec!["cat".into()],
            },
            SocialAction::GetCollections {
                category: 1,
                count: 2,
            },
            SocialAction::ShareContact { target: group },
        ];
        for action in actions {
            let reply = execute_social_action(&fx.ctx(), action).await;
            assert!(
                matches!(
                    reply,
                    ControlReply::Err {
                        code: ErrorCode::HostRejected,
                        ..
                    }
                ),
                "{reply:?}"
            );
        }
        fx.finish();
    }

    fn card_host(fn_name: &str, _args: &[Value]) -> Value {
        match fn_name {
            "getBuddyRecommendContactArkJson" => json!({ "result": 0, "arkMsg": "friend card" }),
            "getGroupRecommendContactArkJson" => json!({ "result": 0, "arkJson": "group card" }),
            other => panic!("unexpected call {other}"),
        }
    }

    #[tokio::test]
    async fn contact_segments_become_cards_in_place() {
        let fx = Fixture::new("social_cards", card_host).await;
        let hi = OutSegment::Text { text: "hi".into() };
        let friend = ShareTarget::User {
            user_id: 5,
            phone: String::new(),
        };
        let segments = [
            OutSegment::Contact { target: friend },
            hi.clone(),
            OutSegment::Contact {
                target: ShareTarget::Group { group_id: 900 },
            },
        ];
        let resolved = resolve_contacts(&fx.bridge, &segments).await;
        let card = |data: &str| OutSegment::Json { data: data.into() };
        assert_eq!(
            *resolved.expect("cards"),
            [card("friend card"), hi.clone(), card("group card")]
        );
        let plain = [hi];
        let untouched = resolve_contacts(&fx.bridge, &plain).await;
        assert!(matches!(untouched, Ok(Cow::Borrowed(_))));
        fx.finish();
    }

    #[tokio::test]
    async fn empty_client_key_and_logged_out_collection_are_errors() {
        let fx = fixture("social_errors").await;
        let key = execute_social_action(&fx.ctx(), SocialAction::GetClientKey).await;
        assert!(
            matches!(
                key,
                ControlReply::Err {
                    code: ErrorCode::HostRejected,
                    ..
                }
            ),
            "{key:?}"
        );
        let logged_out = ExtCtx {
            self_uin: None,
            ..fx.ctx()
        };
        let create = SocialAction::CreateCollection {
            raw_data: "r".into(),
            brief: "b".into(),
        };
        let reply = execute_social_action(&logged_out, create.clone()).await;
        assert!(
            matches!(
                reply,
                ControlReply::Err {
                    code: ErrorCode::NotReady,
                    ..
                }
            ),
            "{reply:?}"
        );
        assert_eq!(fx.calls().len(), 1);
        execute_social_action(&fx.ctx(), create).await;
        let sent = &fx.calls()[1].1[0];
        assert_eq!(
            sent["commInfo"]["author"],
            json!({
                "type": 1, "numId": "1", "strId": "me", "groupId": "0", "groupName": "", "uid": "u_self",
            })
        );
        assert_eq!(sent["richMediaContent"]["rawData"], json!("r"));
        fx.finish();
    }
}
