//! End-to-end verification suite exercising the control socket and engine pipeline.

mod check;
mod live_ext;

use std::path::{Path, PathBuf};

use control::{
    ControlClient, ControlCommand, ControlData, ControlError, ConversationId, ForwardNode,
    MessageSegment, OutSegment,
};

use check::{CheckError, CheckLog, fail};

pub use check::SelftestError;

const TINY_PNG_BASE64: &str = "base64://iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

#[derive(Debug, Clone)]
pub struct SelftestOptions {
    pub control_sock: PathBuf,
    pub target_group: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct SelftestReport {
    pub passed: Vec<&'static str>,
}

/// Executes baseline end-to-end checks against a running engine control socket.
pub async fn run_suite(control_sock: &Path) -> Result<SelftestReport, SelftestError> {
    let opts = SelftestOptions {
        control_sock: control_sock.to_path_buf(),
        target_group: None,
    };
    run_suite_with_options(&opts).await
}

/// Executes baseline checks plus optional live round-trip checks against a test group.
pub async fn run_suite_with_options(
    opts: &SelftestOptions,
) -> Result<SelftestReport, SelftestError> {
    let client = &ControlClient::new(&opts.control_sock);
    let mut log = CheckLog::default();

    log.run("engine_status", verify_status(client)).await?;
    let session_ready = log.run("login_state", verify_login_state(client)).await?;
    log.run("outbox_query", verify_outbox_query(client)).await?;
    log.run("alerts_query", verify_alerts_query(client)).await?;
    log.run("forward_100_node_limit", verify_forward_cap(client))
        .await?;

    if let Some(group_id) = opts.target_group {
        log.run("live_session", verify_live_session(session_ready))
            .await?;
        run_live_checks(client, group_id, &mut log).await?;
    }

    Ok(SelftestReport {
        passed: log.into_passed(),
    })
}

async fn run_live_checks(
    client: &ControlClient,
    group_id: u64,
    log: &mut CheckLog,
) -> Result<(), SelftestError> {
    log.run("live_directory", verify_live_directory(client, group_id))
        .await?;
    let text_id = log
        .run(
            "live_text_and_get_msg",
            verify_live_text_roundtrip(client, group_id),
        )
        .await?;
    log.run(
        "live_image_and_media",
        verify_live_image_and_media(client, group_id),
    )
    .await?;
    log.run(
        "live_reply_and_recall",
        verify_live_reply_and_recall(client, group_id, text_id),
    )
    .await?;
    log.run(
        "live_custom_forward_and_expand",
        verify_live_custom_forward(client, group_id),
    )
    .await?;
    live_ext::run_extended_live_checks(client, group_id, text_id, log).await
}

async fn verify_status(client: &ControlClient) -> Result<(), CheckError> {
    match client.request(ControlCommand::GetStatus).await? {
        ControlData::Status(_) => Ok(()),
        other => fail(format!("unexpected reply: {other:?}")),
    }
}

async fn verify_login_state(client: &ControlClient) -> Result<bool, CheckError> {
    match client.request(ControlCommand::GetLoginState).await? {
        ControlData::LoginState(s) => Ok(s.session_ready),
        other => fail(format!("unexpected reply: {other:?}")),
    }
}

async fn verify_outbox_query(client: &ControlClient) -> Result<(), CheckError> {
    match client
        .request(ControlCommand::GetOutbox { limit: 10 })
        .await?
    {
        ControlData::Outbox { .. } => Ok(()),
        other => fail(format!("unexpected reply: {other:?}")),
    }
}

async fn verify_alerts_query(client: &ControlClient) -> Result<(), CheckError> {
    match client
        .request(ControlCommand::GetAlerts {
            include_acked: true,
        })
        .await?
    {
        ControlData::Alerts { .. } => Ok(()),
        other => fail(format!("unexpected reply: {other:?}")),
    }
}

async fn verify_forward_cap(client: &ControlClient) -> Result<(), CheckError> {
    let nodes = vec![
        ForwardNode::Custom {
            content: vec![OutSegment::Text { text: "x".into() }],
        };
        101
    ];
    let cmd = ControlCommand::SendForwardMessage {
        conversation: ConversationId::Group { group_id: 1 },
        nodes,
        temp_group_id: None,
    };
    match client.request(cmd).await {
        Err(ControlError::Remote {
            code: control::ErrorCode::LimitExceeded,
            ..
        }) => Ok(()),
        Err(ControlError::Remote { code, message }) => {
            fail(format!("expected LimitExceeded, got {code:?}: {message}"))
        }
        Ok(_) => fail("expected over-100 node request to be rejected"),
        Err(err) => Err(err.into()),
    }
}

async fn verify_live_session(session_ready: bool) -> Result<(), CheckError> {
    if !session_ready {
        return fail("target_group set but session is not ready");
    }
    Ok(())
}

async fn verify_live_directory(client: &ControlClient, group_id: u64) -> Result<(), CheckError> {
    let ControlData::Friends { .. } = client.request(ControlCommand::GetFriends).await? else {
        return fail("unexpected GetFriends reply");
    };
    let request = ControlCommand::GetGroups { no_cache: false };
    let ControlData::Groups { groups } = client.request(request).await? else {
        return fail("unexpected GetGroups reply");
    };
    if !groups.iter().any(|g| g.group_id == group_id) {
        return fail(format!("group {group_id} not found"));
    }
    let ControlData::GroupMembers { members } = client
        .request(ControlCommand::GetGroupMembers {
            group_id,
            no_cache: false,
        })
        .await?
    else {
        return fail("unexpected GetGroupMembers reply");
    };
    if members.is_empty() {
        return fail("group member list is empty");
    }
    Ok(())
}

async fn verify_live_text_roundtrip(
    client: &ControlClient,
    group_id: u64,
) -> Result<i32, CheckError> {
    let sent = client
        .request(ControlCommand::SendMessage {
            conversation: ConversationId::Group { group_id },
            segments: vec![OutSegment::Text {
                text: "[bench] selftest-text".into(),
            }],
            temp_group_id: None,
        })
        .await?;
    let ControlData::Sent {
        onebot_id: Some(id),
        ..
    } = sent
    else {
        return fail("missing confirmed onebot_id");
    };
    let ControlData::Message(view) = client
        .request(ControlCommand::GetMessage { onebot_id: id })
        .await?
    else {
        return fail("get_msg did not return Message");
    };
    if view.onebot_id != id {
        return fail("returned message id mismatch");
    }
    Ok(id)
}

async fn verify_live_image_and_media(
    client: &ControlClient,
    group_id: u64,
) -> Result<(), CheckError> {
    let sent = client
        .request(ControlCommand::SendMessage {
            conversation: ConversationId::Group { group_id },
            segments: vec![
                OutSegment::Text {
                    text: "[bench] selftest-img ".into(),
                },
                OutSegment::Image {
                    path_or_url: TINY_PNG_BASE64.into(),
                    summary: None,
                    sub_type: None,
                },
            ],
            temp_group_id: None,
        })
        .await?;
    let ControlData::Sent {
        onebot_id: Some(id),
        ..
    } = sent
    else {
        return fail("image send missing onebot_id");
    };
    let ControlData::Message(view) = client
        .request(ControlCommand::GetMessage { onebot_id: id })
        .await?
    else {
        return fail("get_msg failed for image");
    };
    let Some((element_id, file_name)) = view.segments.iter().find_map(|s| match s {
        MessageSegment::Image {
            element_id,
            file_name,
            ..
        } => Some((element_id.clone(), file_name.clone())),
        _ => None,
    }) else {
        return fail("no image segment persisted");
    };
    verify_cached_png_media(client, view.native_msg_id, element_id, &file_name).await
}

async fn verify_cached_png_media(
    client: &ControlClient,
    native_msg_id: u64,
    element_id: String,
    file_name: &str,
) -> Result<(), CheckError> {
    let ControlData::Media(media) = client
        .request(ControlCommand::GetMedia {
            native_msg_id,
            element_id,
        })
        .await?
    else {
        return fail("get_media failed");
    };
    let bytes = match std::fs::read(&media.local_path) {
        Ok(bytes) => bytes,
        Err(err) => return fail(format!("failed reading media cache: {err}")),
    };
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return fail("cached media lacks PNG magic");
    }
    if !file_name.is_empty() {
        let by_name = client
            .request(ControlCommand::GetMediaByFile {
                file_key: file_name.to_string(),
                out_format: None,
            })
            .await?;
        if !matches!(by_name, ControlData::Media(_)) {
            return fail("get_media_by_file by name failed");
        }
    }
    Ok(())
}

async fn verify_live_reply_and_recall(
    client: &ControlClient,
    group_id: u64,
    reply_to: i32,
) -> Result<(), CheckError> {
    let sent = client
        .request(ControlCommand::SendMessage {
            conversation: ConversationId::Group { group_id },
            segments: vec![
                OutSegment::Reply {
                    message_id: reply_to,
                },
                OutSegment::Text {
                    text: "[bench] selftest-reply".into(),
                },
            ],
            temp_group_id: None,
        })
        .await?;
    let ControlData::Sent {
        onebot_id: Some(id),
        ..
    } = sent
    else {
        return fail("reply send missing onebot_id");
    };
    client
        .request(ControlCommand::RecallMessage { onebot_id: id })
        .await?;
    Ok(())
}

async fn verify_live_custom_forward(
    client: &ControlClient,
    group_id: u64,
) -> Result<(), CheckError> {
    let nodes = vec![
        ForwardNode::Custom {
            content: vec![OutSegment::Text {
                text: "[bench] selftest-fwd-1".into(),
            }],
        },
        ForwardNode::Custom {
            content: vec![OutSegment::Text {
                text: "[bench] selftest-fwd-2".into(),
            }],
        },
    ];
    let sent = client
        .request(ControlCommand::SendForwardMessage {
            conversation: ConversationId::Group { group_id },
            nodes,
            temp_group_id: None,
        })
        .await?;
    let ControlData::Sent {
        onebot_id: Some(id),
        ..
    } = sent
    else {
        return fail("forward missing id");
    };
    let ControlData::ForwardMessages {
        nodes: expanded, ..
    } = client
        .request(ControlCommand::GetForwardMsg { id: id.to_string() })
        .await?
    else {
        return fail("unexpected GetForwardMsg reply");
    };
    let count = expanded.len();
    if count != 2 {
        return fail(format!("expected 2 expanded nodes, got {count}"));
    }
    Ok(())
}
