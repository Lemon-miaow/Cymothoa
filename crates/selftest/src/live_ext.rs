use control::{
    AccountAction, ControlClient, ControlCommand, ControlData, ConversationId, FileAction,
    GroupExtAction, MessageAction, OutSegment,
};

use crate::check::{CheckError, CheckLog, SelftestError, fail};

pub(crate) async fn run_extended_live_checks(
    client: &ControlClient,
    group_id: u64,
    text_id: i32,
    log: &mut CheckLog,
) -> Result<(), SelftestError> {
    log.run("live_face_segment", verify_face_segment(client, group_id))
        .await?;
    log.run("live_group_history", verify_history(client, group_id))
        .await?;
    log.run("live_emoji_like", verify_emoji_like(client, text_id))
        .await?;
    log.run(
        "live_group_info_and_fs",
        verify_group_ext_and_fs(client, group_id),
    )
    .await?;
    log.run("live_csrf_and_cookies", verify_csrf_and_cookies(client))
        .await?;
    log.run(
        "live_friends_category_and_clients",
        verify_friends_and_clients(client),
    )
    .await
}

async fn verify_face_segment(client: &ControlClient, group_id: u64) -> Result<(), CheckError> {
    let sent = client
        .request(ControlCommand::SendMessage {
            conversation: ConversationId::Group { group_id },
            segments: vec![
                OutSegment::Text {
                    text: "[bench] selftest-face ".into(),
                },
                OutSegment::Face { id: 178 },
            ],
            temp_group_id: None,
        })
        .await?;
    match sent {
        ControlData::Sent {
            onebot_id: Some(_), ..
        } => Ok(()),
        _ => fail("face message missing confirmed id"),
    }
}

async fn verify_history(client: &ControlClient, group_id: u64) -> Result<(), CheckError> {
    let cmd = ControlCommand::MessageExt(MessageAction::GetHistory {
        conversation: ConversationId::Group { group_id },
        message_seq: None,
        count: 5,
        reverse_order: false,
    });
    match client.request(cmd).await? {
        ControlData::Messages { messages } if !messages.is_empty() => Ok(()),
        ControlData::Messages { .. } => fail("empty history returned"),
        other => fail(format!("unexpected reply: {other:?}")),
    }
}

async fn verify_emoji_like(client: &ControlClient, onebot_id: i32) -> Result<(), CheckError> {
    let cmd = ControlCommand::MessageExt(MessageAction::SetEmojiLike {
        onebot_id,
        emoji_id: "76".into(),
        set: true,
    });
    match client.request(cmd).await? {
        ControlData::Json { .. } | ControlData::Ack => Ok(()),
        other => fail(format!("unexpected reply: {other:?}")),
    }
}

async fn verify_group_ext_and_fs(client: &ControlClient, group_id: u64) -> Result<(), CheckError> {
    for cmd in [
        ControlCommand::GroupExt(GroupExtAction::GetGroupInfo { group_id }),
        ControlCommand::GroupExt(GroupExtAction::GetAtAllRemain { group_id }),
        ControlCommand::GroupExt(GroupExtAction::GetEssenceList { group_id }),
        ControlCommand::GroupExt(GroupExtAction::GetNotice { group_id }),
        ControlCommand::GroupExt(GroupExtAction::GetShutList { group_id }),
        ControlCommand::GroupExt(GroupExtAction::GetSystemMsg { doubt: false }),
        ControlCommand::File(FileAction::GetFsInfo { group_id }),
        ControlCommand::File(FileAction::GetFiles {
            group_id,
            folder_id: None,
            limit: None,
        }),
    ] {
        let query = format!("{cmd:?}");
        match client.request(cmd).await {
            Ok(ControlData::Json { .. }) => {}
            other => return fail(format!("{query}: {other:?}")),
        }
    }
    Ok(())
}

async fn verify_csrf_and_cookies(client: &ControlClient) -> Result<(), CheckError> {
    let csrf = client
        .request(ControlCommand::Account(AccountAction::GetCsrfToken {
            domain: "qun.qq.com".into(),
        }))
        .await?;
    let ControlData::Json { value: v } = csrf else {
        return fail(format!("unexpected csrf: {csrf:?}"));
    };
    if v.get("token").and_then(|t| t.as_i64()).is_none() {
        return fail(format!("missing token: {v}"));
    }
    let ck = client
        .request(ControlCommand::Account(AccountAction::GetCookies {
            domain: "qun.qq.com".into(),
        }))
        .await?;
    match ck {
        ControlData::Json { value }
            if value
                .get("cookies")
                .and_then(|s| s.as_str())
                .is_some_and(|s| s.contains("p_skey=")) =>
        {
            Ok(())
        }
        other => fail(format!("unexpected cookies: {other:?}")),
    }
}

async fn verify_friends_and_clients(client: &ControlClient) -> Result<(), CheckError> {
    let cats = client
        .request(ControlCommand::Account(
            AccountAction::GetFriendsWithCategory,
        ))
        .await?;
    if !matches!(cats, ControlData::Json { value } if value.is_array()) {
        return fail("expected category array");
    }
    let clients = client
        .request(ControlCommand::Account(AccountAction::GetOnlineClients))
        .await?;
    match clients {
        ControlData::Json { value } if value.get("clients").is_some() => Ok(()),
        other => fail(format!("unexpected clients: {other:?}")),
    }
}
