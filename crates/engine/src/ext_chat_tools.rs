use std::time::Duration;

use bridge::BridgeHandle;
use control::{
    ChatToolAction, ControlData, ControlReply, ConversationId, ErrorCode, MessageView,
    RecentContactView,
};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use crate::ext_commands::{
    ExtCtx, emoji_target, emoji_type, err, persist_history_item, svc_ack, svc_call, svc_value,
    value_u64,
};
use crate::identity::resolve_uid_to_uin;
use crate::media::{relay_staged_file, source_file_name, stage_single_file};
use crate::peer::{message_peer, peer_json};

const EMOJI_LIKE_PAGE: u32 = 15;
/// Leaves room for one last 15 s host call inside the control client's 45 s timeout.
const PAGING_BUDGET: Duration = Duration::from_secs(25);
const PTT_ELEMENT: u64 = 4;

pub async fn execute_chat_tool(ctx: &ExtCtx<'_>, action: ChatToolAction) -> ControlReply {
    match action {
        ChatToolAction::MarkAllRead => {
            svc_ack(ctx.bridge, "msg", "setAllC2CAndGroupMsgRead", vec![]).await
        }
        ChatToolAction::ClickInlineButton {
            group_id,
            bot_appid,
            button_id,
            callback_data,
            msg_seq,
        } => {
            let req = json!({
                "buttonId": button_id, "peerId": group_id.to_string(), "botAppid": bot_appid,
                "msgSeq": msg_seq, "callback_data": callback_data, "dmFlag": 0, "chatType": 2,
            });
            svc_call(ctx.bridge, "msg", "clickInlineKeyboardButton", vec![req]).await
        }
        ChatToolAction::GetEmojiLikes {
            onebot_id,
            emoji_id,
            emoji_type: chosen_type,
            count,
        } => {
            let kind = chosen_type.unwrap_or_else(|| emoji_type(&emoji_id).to_owned());
            json_reply(emoji_likes(ctx, onebot_id, &emoji_id, &kind, count).await)
        }
        ChatToolAction::FetchPttText { onebot_id } => json_reply(ptt_text(ctx, onebot_id).await),
        ChatToolAction::GetRecentContacts { count } => {
            match recent_contacts(ctx, count, Instant::now() + PAGING_BUDGET).await {
                Ok(contacts) => ControlReply::Ok(ControlData::RecentContacts { contacts }),
                Err(failure) => failure,
            }
        }
        other => execute_custom_face(ctx, other).await,
    }
}

async fn execute_custom_face(ctx: &ExtCtx<'_>, action: ChatToolAction) -> ControlReply {
    match action {
        ChatToolAction::FetchCustomFaces { count } => {
            let args = vec![json!(""), json!(count), json!(true), json!(true)];
            let faces = svc_list(
                ctx.bridge,
                "msg",
                "fetchFavEmojiList",
                args,
                "/emojiInfoList",
            )
            .await;
            json_reply(faces.map(Value::Array))
        }
        ChatToolAction::AddCustomFace {
            path_or_url,
            emoji_id,
            package_id,
            file_name,
            is_mark_face,
            is_origin,
        } => {
            let given_name = file_name.filter(|name| !name.is_empty());
            let file_name = given_name.or_else(|| source_file_name(&path_or_url));
            let req = json!({
                "emojiId": emoji_id, "packageId": package_id, "fileName": file_name.unwrap_or_default(),
                "isMarkFace": is_mark_face, "isOrigin": is_origin,
            });
            add_custom_face(ctx, &path_or_url, req).await
        }
        ChatToolAction::DeleteCustomFaces { ids } => {
            svc_call(ctx.bridge, "msg", "deleteFavEmoji", vec![json!(ids)]).await
        }
        ChatToolAction::SetCustomFaceDesc {
            emoji_id,
            res_id,
            md5,
            desc,
        } => {
            let item = json!({ "emojiId": emoji_id, "resId": res_id, "md5": md5, "desc": desc });
            svc_call(ctx.bridge, "msg", "modifyFavEmojiDesc", vec![json!([item])]).await
        }
        _ => err(ErrorCode::Internal, "chat tool action already handled"),
    }
}

async fn emoji_likes(
    ctx: &ExtCtx<'_>,
    onebot_id: i32,
    emoji_id: &str,
    kind: &str,
    count: u32,
) -> Result<Value, ControlReply> {
    let (peer, seq) = emoji_target(ctx.store, ctx.bridge, onebot_id).await?;
    let wanted = match count {
        0 => usize::MAX,
        n => n as usize,
    };
    let deadline = Instant::now() + PAGING_BUDGET;
    let mut likes = Vec::new();
    let mut cookie = String::new();
    loop {
        if Instant::now() >= deadline {
            return Err(err(
                ErrorCode::LimitExceeded,
                "emoji like paging ran out of time",
            ));
        }
        let args = vec![
            peer.clone(),
            json!(seq),
            json!(emoji_id),
            json!(kind),
            json!(cookie),
            json!(false),
            json!(EMOJI_LIKE_PAGE),
        ];
        let page = svc_value(ctx.bridge, "msg", "getMsgEmojiLikesList", args).await?;
        let Some(likers) = page.get("emojiLikesList").and_then(Value::as_array) else {
            return Err(err(
                ErrorCode::HostRejected,
                "the host returned no emojiLikesList",
            ));
        };
        likes.extend(likers.iter().map(emoji_liker));
        match next_cookie(&page) {
            Some(next) if likes.len() < wanted => cookie = next,
            _ => break,
        }
    }
    likes.truncate(wanted);
    Ok(json!({ "emoji_like_list": likes }))
}

fn emoji_liker(like: &Value) -> Value {
    json!({ "user_id": text(like, "tinyId"), "nick_name": text(like, "nickName") })
}

fn next_cookie(page: &Value) -> Option<String> {
    let last = page.get("isLastPage").and_then(Value::as_bool) == Some(true);
    let cookie = text(page, "cookie");
    (!last && !cookie.is_empty()).then(|| cookie.to_owned())
}

async fn ptt_text(ctx: &ExtCtx<'_>, onebot_id: i32) -> Result<Value, ControlReply> {
    let Ok(Some(msg)) = ctx.store.messages().get_by_onebot_id(onebot_id) else {
        return Err(err(ErrorCode::NotFound, "message not found"));
    };
    let Some(peer) = message_peer(ctx.store, ctx.bridge, &msg).await else {
        return Err(err(ErrorCode::NotReady, "peer uid unresolved"));
    };
    let peer = peer_json(&peer);
    let msg_id = msg.native_msg_id.to_string();
    let element = host_ptt_element(ctx, &peer, &msg_id).await?;
    let args = vec![json!(msg_id), peer.clone(), element];
    svc_value(ctx.bridge, "msg", "translatePtt2Text", args).await?;
    let converted = host_ptt_element(ctx, &peer, &msg_id).await?;
    match converted
        .pointer("/pttElement/text")
        .and_then(Value::as_str)
    {
        Some(text) if !text.is_empty() => Ok(json!({ "text": text })),
        _ => Err(err(
            ErrorCode::HostRejected,
            "host returned no voice transcript",
        )),
    }
}

async fn host_ptt_element(
    ctx: &ExtCtx<'_>,
    peer: &Value,
    msg_id: &str,
) -> Result<Value, ControlReply> {
    let args = vec![peer.clone(), json!([msg_id])];
    let records = svc_list(ctx.bridge, "msg", "getMsgsByMsgId", args, "/msgList").await?;
    let Some(record) = records.first() else {
        return Err(err(ErrorCode::NotFound, "message not found on host"));
    };
    let elements = record.get("elements").and_then(Value::as_array);
    elements
        .into_iter()
        .flatten()
        .find(|el| el.get("elementType").and_then(value_u64) == Some(PTT_ELEMENT))
        .cloned()
        .ok_or_else(|| err(ErrorCode::InvalidArgument, "message carries no voice"))
}

/// Lists every contact; latest messages are only looked up until `deadline`.
async fn recent_contacts(
    ctx: &ExtCtx<'_>,
    count: u32,
    deadline: Instant,
) -> Result<Vec<RecentContactView>, ControlReply> {
    let items = svc_list(
        ctx.bridge,
        "recent_contact",
        "getRecentContactListSnapShot",
        vec![json!(count)],
        "/info/changedList",
    )
    .await?;
    let mut contacts = Vec::with_capacity(items.len());
    for item in &items {
        let latest = if Instant::now() < deadline {
            let lookup = latest_message(ctx, item);
            timeout_at(deadline, lookup).await.unwrap_or_default()
        } else {
            None
        };
        contacts.push(recent_contact(item, latest));
    }
    Ok(contacts)
}

async fn latest_message(ctx: &ExtCtx<'_>, item: &Value) -> Option<MessageView> {
    let conversation = contact_conversation(ctx, item).await?;
    let peer = conversation.to_peer(text(item, "peerUid").to_owned());
    let args = vec![peer_json(&peer), json!([text(item, "msgId")])];
    let raw = svc_value(ctx.bridge, "msg", "getMsgsByMsgId", args)
        .await
        .ok()?;
    let record = raw.pointer("/msgList/0")?;
    persist_history_item(ctx.store, ctx.bridge, conversation, record).await
}

async fn contact_conversation(ctx: &ExtCtx<'_>, item: &Value) -> Option<ConversationId> {
    let known_id = |key: &str| item.get(key).and_then(value_u64).filter(|&id| id > 0);
    match item.get("chatType").and_then(value_u64)? {
        1 => {
            let uin = match known_id("peerUin") {
                Some(uin) => uin,
                None => resolve_uid_to_uin(ctx.store, ctx.bridge, text(item, "peerUid")).await?,
            };
            Some(ConversationId::Private { uin })
        }
        2 => known_id("peerUid").map(|group_id| ConversationId::Group { group_id }),
        _ => None,
    }
}

fn recent_contact(item: &Value, latest: Option<MessageView>) -> RecentContactView {
    let chat_type = item.get("chatType").and_then(value_u64).unwrap_or(0);
    RecentContactView {
        latest,
        peer_uin: loose_text(item, "peerUin"),
        peer_name: loose_text(item, "peerName"),
        remark: loose_text(item, "remark"),
        chat_type: u32::try_from(chat_type).unwrap_or(0),
        msg_id: loose_text(item, "msgId"),
        msg_time: loose_text(item, "msgTime"),
        send_nick_name: loose_text(item, "sendNickName"),
        send_member_name: loose_text(item, "sendMemberName"),
    }
}

async fn add_custom_face(ctx: &ExtCtx<'_>, source: &str, mut req: Value) -> ControlReply {
    let staged = match stage_single_file(source, ctx.media_cfg).await {
        Ok(staged) => staged,
        Err(e) => return err(ErrorCode::InvalidArgument, e.to_string()),
    };
    let path = match relay_staged_file(ctx.bridge, &staged).await {
        Ok(path) => path,
        Err(e) => return err(ErrorCode::BridgeFailed, e.to_string()),
    };
    if let Some(obj) = req.as_object_mut() {
        obj.insert("emojiPath".into(), json!(path));
    }
    svc_call(ctx.bridge, "helper", "addFavEmoji", vec![req]).await
}

/// Calls the host for the list at `path`; a reply without that list is an error.
pub(crate) async fn svc_list(
    bridge: &BridgeHandle,
    service: &str,
    method: &str,
    args: Vec<Value>,
    path: &str,
) -> Result<Vec<Value>, ControlReply> {
    let mut raw = svc_value(bridge, service, method, args).await?;
    match raw.pointer_mut(path).map(Value::take) {
        Some(Value::Array(items)) => Ok(items),
        _ => Err(err(
            ErrorCode::HostRejected,
            format!("{service}.{method} returned no {path}"),
        )),
    }
}

fn text<'v>(item: &'v Value, key: &str) -> &'v str {
    item.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Renders a host field that may arrive as a string, a number, or nothing.
fn loose_text(item: &Value, key: &str) -> String {
    match item.get(key) {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(other) => other.to_string(),
    }
}

pub(crate) fn json_reply(outcome: Result<Value, ControlReply>) -> ControlReply {
    match outcome {
        Ok(value) => ControlReply::Ok(ControlData::Json { value }),
        Err(failure) => failure,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::path::PathBuf;

    use control::MediaConfig;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::media::tests::{
        CallLog, HostScript, local_scripted_bridge, scripted_bridge, split_dirs,
    };
    use crate::store::{EngineStore, NewMessage};

    pub(crate) struct Fixture {
        base: PathBuf,
        pub(crate) cfg: MediaConfig,
        pub(crate) store: EngineStore,
        pub(crate) bridge: BridgeHandle,
        log: CallLog,
        tasks: Vec<JoinHandle<()>>,
    }

    impl Fixture {
        pub(crate) async fn new(label: &str, host: HostScript) -> Self {
            Self::with_bridge(label, scripted_bridge(label, host).await)
        }

        pub(crate) async fn local(label: &str, host: HostScript) -> Self {
            Self::with_bridge(label, local_scripted_bridge(label, host).await)
        }

        fn with_bridge(label: &str, host: (BridgeHandle, CallLog, Vec<JoinHandle<()>>)) -> Self {
            let (base, cfg) = split_dirs(label);
            let store = EngineStore::open(&base.join("engine.redb")).expect("open");
            let (bridge, log, tasks) = host;
            Self {
                base,
                cfg,
                store,
                bridge,
                log,
                tasks,
            }
        }

        pub(crate) fn ctx(&self) -> ExtCtx<'_> {
            ExtCtx {
                store: &self.store,
                bridge: &self.bridge,
                media_cfg: &self.cfg,
                self_uid: Some("u_self"),
                self_uin: Some(1),
                self_nick: "me",
            }
        }

        fn group_message(&self) -> i32 {
            let msg = NewMessage {
                native_msg_id: 70,
                conversation: ConversationId::Group { group_id: 900 },
                peer_uid: "900".into(),
                peer_name: String::new(),
                sender_uin: Some(11),
                sender_uid: "u1".into(),
                sender_name: "a".into(),
                sender_card: None,
                sender_role: None,
                msg_seq: Some(77),
                temp_group_id: None,
                msg_time_ms: 0,
                segments: vec![],
            };
            let saved = self.store.messages().save(&msg).expect("save");
            saved.onebot_id
        }

        pub(crate) fn calls(&self) -> Vec<(String, Vec<Value>)> {
            self.log.lock().expect("log").clone()
        }

        pub(crate) fn finish(self) {
            self.tasks.iter().for_each(JoinHandle::abort);
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn chat_host(fn_name: &str, args: &[Value]) -> Value {
        match fn_name {
            "getMsgEmojiLikesList" => match args[4].as_str() {
                Some("") => json!({ "result": 0, "isLastPage": false, "cookie": "c1",
                    "emojiLikesList": [{ "tinyId": "5", "nickName": "a" }, { "tinyId": "6", "nickName": "b" }] }),
                _ => json!({ "result": 0, "isLastPage": true, "cookie": "",
                    "emojiLikesList": [{ "tinyId": "7", "nickName": "c" }] }),
            },
            "getMsgsByMsgId" => json!({ "result": 0, "msgList": [{
                "msgId": "70", "msgSeq": "77", "chatType": 2, "peerUid": "900", "senderUid": "u1",
                "senderUin": "11", "msgTime": "1700000000", "elements": [
                    { "elementType": 1, "textElement": { "content": "x" } },
                    { "elementType": 4, "pttElement": { "text": "hello" } },
                ],
            }] }),
            "getRecentContactListSnapShot" => json!({ "result": 0, "info": { "changedList": [
                { "chatType": 9, "peerUin": "3", "peerName": "svc", "msgId": "1", "msgTime": 5 },
                { "chatType": 2, "peerUid": "900", "peerUin": "900", "remark": null, "msgId": "70" },
            ] } }),
            _ => json!({ "result": 0 }),
        }
    }

    #[tokio::test]
    async fn emoji_likes_follow_the_cookie_until_the_last_page() {
        let fx = Fixture::new("chat_likes", chat_host).await;
        let id = fx.group_message();
        assert_eq!(liked_by(&fx, likes(id, 0)).await, ["5", "6", "7"]);
        let calls = fx.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            &calls[1].1[1..],
            &[
                json!("77"),
                json!("76"),
                json!("1"),
                json!("c1"),
                json!(false),
                json!(15)
            ]
        );
        assert_eq!(liked_by(&fx, likes(id, 1)).await, ["5"]);
        assert_eq!(fx.calls().len(), 3);
        fx.finish();
    }

    #[tokio::test]
    async fn a_short_page_does_not_end_the_likes_before_count() {
        let fx = Fixture::new("chat_likes_short", chat_host).await;
        let id = fx.group_message();
        assert_eq!(liked_by(&fx, likes(id, 3)).await, ["5", "6", "7"]);
        fx.finish();
    }

    async fn liked_by(fx: &Fixture, action: ChatToolAction) -> Vec<String> {
        let reply = execute_chat_tool(&fx.ctx(), action).await;
        let ControlReply::Ok(ControlData::Json { value }) = reply else {
            panic!("{reply:?}");
        };
        let likers = value["emoji_like_list"].as_array().expect("list");
        likers
            .iter()
            .map(|liker| text(liker, "user_id").to_owned())
            .collect()
    }

    fn likes(onebot_id: i32, count: u32) -> ChatToolAction {
        ChatToolAction::GetEmojiLikes {
            onebot_id,
            emoji_id: "76".into(),
            emoji_type: None,
            count,
        }
    }

    #[tokio::test]
    async fn voice_transcript_is_converted_from_the_ptt_element() {
        let fx = Fixture::new("chat_ptt", chat_host).await;
        let id = fx.group_message();
        let reply =
            execute_chat_tool(&fx.ctx(), ChatToolAction::FetchPttText { onebot_id: id }).await;
        let ControlReply::Ok(ControlData::Json { value }) = reply else {
            panic!("{reply:?}");
        };
        assert_eq!(value, json!({ "text": "hello" }));
        let calls = fx.calls();
        let names: Vec<&str> = calls.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(
            names,
            ["getMsgsByMsgId", "translatePtt2Text", "getMsgsByMsgId"]
        );
        assert_eq!(calls[1].1[0], json!("70"));
        assert_eq!(calls[1].1[2]["elementType"], json!(4));
        let missing =
            execute_chat_tool(&fx.ctx(), ChatToolAction::FetchPttText { onebot_id: 999 }).await;
        assert!(
            matches!(
                missing,
                ControlReply::Err {
                    code: ErrorCode::NotFound,
                    ..
                }
            ),
            "{missing:?}"
        );
        fx.finish();
    }

    #[tokio::test]
    async fn recent_contacts_carry_the_latest_message_when_the_host_has_it() {
        let fx = Fixture::new("chat_recent", chat_host).await;
        let reply =
            execute_chat_tool(&fx.ctx(), ChatToolAction::GetRecentContacts { count: 2 }).await;
        let ControlReply::Ok(ControlData::RecentContacts { contacts }) = reply else {
            panic!("{reply:?}");
        };
        assert_eq!(contacts.len(), 2);
        assert!(contacts[0].latest.is_none());
        assert_eq!(
            (contacts[0].msg_time.as_str(), contacts[0].chat_type),
            ("5", 9)
        );
        assert_eq!(contacts[1].remark, "");
        let latest = contacts[1].latest.as_ref().expect("latest message");
        assert_eq!(latest.conversation, ConversationId::Group { group_id: 900 });
        let fetched: Vec<Value> = fx
            .calls()
            .into_iter()
            .filter(|c| c.0 == "getMsgsByMsgId")
            .map(|c| c.1[0].clone())
            .collect();
        assert_eq!(
            fetched,
            [json!({ "chatType": 2, "peerUid": "900", "guildId": "" })]
        );
        fx.finish();
    }

    #[tokio::test]
    async fn an_exhausted_budget_still_lists_every_contact() {
        let fx = Fixture::new("chat_budget", chat_host).await;
        let listed = recent_contacts(&fx.ctx(), 2, Instant::now()).await;
        let contacts = listed.expect("contacts");
        assert_eq!(contacts.len(), 2);
        assert!(contacts.iter().all(|c| c.latest.is_none()));
        assert_eq!(fx.calls().len(), 1);
        fx.finish();
    }

    fn unloaded_uin_host(fn_name: &str, args: &[Value]) -> Value {
        match fn_name {
            "getRecentContactListSnapShot" => json!({ "result": 0, "info": { "changedList": [
                { "chatType": 1, "peerUid": "u_x", "peerUin": "0", "msgId": "70" },
            ] } }),
            _ => chat_host(fn_name, args),
        }
    }

    #[tokio::test]
    async fn private_contacts_without_a_uin_resolve_through_their_uid() {
        let fx = Fixture::new("chat_unloaded_uin", unloaded_uin_host).await;
        let far = Instant::now() + PAGING_BUDGET;
        let unresolved = recent_contacts(&fx.ctx(), 1, far).await.expect("contacts");
        assert!(unresolved[0].latest.is_none());
        let known = [("u_x".to_owned(), 5)];
        fx.store.identities().put(&known).expect("put");
        let resolved = recent_contacts(&fx.ctx(), 1, far).await.expect("contacts");
        let latest = resolved[0].latest.as_ref().expect("latest message");
        assert_eq!(latest.conversation, ConversationId::Private { uin: 5 });
        fx.finish();
    }

    fn positional_host(_fn_name: &str, _args: &[Value]) -> Value {
        json!({ "result": 0, "errMsg": "", "arg2": [] })
    }

    #[tokio::test]
    async fn replies_without_their_named_list_are_errors() {
        let fx = Fixture::new("chat_positional", positional_host).await;
        let id = fx.group_message();
        let actions = [
            ChatToolAction::GetRecentContacts { count: 2 },
            ChatToolAction::FetchCustomFaces { count: 2 },
            likes(id, 0),
        ];
        for action in actions {
            let reply = execute_chat_tool(&fx.ctx(), action).await;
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

    #[tokio::test]
    async fn added_faces_default_to_the_source_file_name() {
        let fx = Fixture::local("chat_face_name", chat_host).await;
        let upload_dir = fx.cfg.upload_dir.as_deref().expect("upload dir");
        let source = upload_dir.join("cat.png");
        fs::write(&source, b"face").expect("write");
        let action = ChatToolAction::AddCustomFace {
            path_or_url: source.to_string_lossy().into_owned(),
            emoji_id: String::new(),
            package_id: 0,
            file_name: None,
            is_mark_face: false,
            is_origin: true,
        };
        let reply = execute_chat_tool(&fx.ctx(), action).await;
        assert!(matches!(reply, ControlReply::Ok(_)), "{reply:?}");
        assert_eq!(fx.calls()[0].1[0]["fileName"], json!("cat.png"));
        fx.finish();
    }

    #[tokio::test]
    async fn custom_face_edits_reach_the_host_in_its_shape() {
        let fx = Fixture::new("chat_faces", chat_host).await;
        let desc = ChatToolAction::SetCustomFaceDesc {
            emoji_id: 3,
            res_id: "r".into(),
            md5: "m".into(),
            desc: "d".into(),
        };
        let delete = ChatToolAction::DeleteCustomFaces {
            ids: vec!["r".into()],
        };
        for action in [desc, delete, ChatToolAction::MarkAllRead] {
            let reply = execute_chat_tool(&fx.ctx(), action).await;
            assert!(matches!(reply, ControlReply::Ok(_)), "{reply:?}");
        }
        let expected = [
            (
                "modifyFavEmojiDesc",
                vec![json!([{ "emojiId": 3, "resId": "r", "md5": "m", "desc": "d" }])],
            ),
            ("deleteFavEmoji", vec![json!(["r"])]),
            ("setAllC2CAndGroupMsgRead", vec![]),
        ];
        let calls = fx.calls();
        for (call, (name, args)) in calls.iter().zip(expected) {
            assert_eq!((call.0.as_str(), &call.1), (name, &args));
        }
        fx.finish();
    }
}
