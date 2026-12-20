//! End-to-end verification suite exercising the control socket and engine pipeline.

mod live_ext;

use std::path::{Path, PathBuf};

use control::{
    ControlClient, ControlCommand, ControlData, ControlError, ConversationId, ForwardNode,
    MessageSegment, OutSegment,
};
use thiserror::Error;

const TINY_PNG_BASE64: &str = "base64://iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

#[derive(Debug, Error)]
pub enum SelftestError {
    #[error("control error: {0}")]
    Control(#[from] ControlError),
    #[error("assertion failed in {check}: {detail}")]
    Assertion { check: &'static str, detail: String },
}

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
    let client = ControlClient::new(&opts.control_sock);
    let mut passed = Vec::new();

    verify_status(&client).await?;
    passed.push("engine_status");

    let ready = verify_login_state(&client).await?;
    passed.push("login_state");

    verify_outbox_query(&client).await?;
    passed.push("outbox_query");

    verify_alerts_query(&client).await?;
    passed.push("alerts_query");

    verify_forward_cap(&client).await?;
    passed.push("forward_100_node_limit");

    if let Some(group_id) = opts.target_group {
        if !ready {
            return Err(SelftestError::Assertion {
                check: "live_session",
                detail: "target_group set but session is not ready".into(),
            });
        }
        run_live_checks(&client, group_id, &mut passed).await?;
    }

    Ok(SelftestReport { passed })
}

async fn run_live_checks(
    client: &ControlClient,
    group_id: u64,
    passed: &mut Vec<&'static str>,
) -> Result<(), SelftestError> {
    verify_live_directory(client, group_id).await?;
    passed.push("live_directory");

    let text_id = verify_live_text_roundtrip(client, group_id).await?;
    passed.push("live_text_and_get_msg");

    verify_live_image_and_media(client, group_id).await?;
    passed.push("live_image_and_media");

    verify_live_reply_and_recall(client, group_id, text_id).await?;
    passed.push("live_reply_and_recall");

    verify_live_custom_forward(client, group_id).await?;
    passed.push("live_custom_forward_and_expand");

    live_ext::run_extended_live_checks(client, group_id, text_id, passed).await?;
    Ok(())
}

async fn verify_status(client: &ControlClient) -> Result<(), SelftestError> {
    match client.request(ControlCommand::GetStatus).await? {
        ControlData::Status(_) => Ok(()),
        other => fail("engine_status", format!("unexpected reply: {other:?}")),
    }
}

async fn verify_login_state(client: &ControlClient) -> Result<bool, SelftestError> {
    match client.request(ControlCommand::GetLoginState).await? {
        ControlData::LoginState(s) => Ok(s.session_ready),
        other => fail("login_state", format!("unexpected reply: {other:?}")),
    }
}

async fn verify_outbox_query(client: &ControlClient) -> Result<(), SelftestError> {
    match client
        .request(ControlCommand::GetOutbox { limit: 10 })
        .await?
    {
        ControlData::Outbox { .. } => Ok(()),
        other => fail("outbox_query", format!("unexpected reply: {other:?}")),
    }
}

async fn verify_alerts_query(client: &ControlClient) -> Result<(), SelftestError> {
    match client
        .request(ControlCommand::GetAlerts {
            include_acked: true,
        })
        .await?
    {
        ControlData::Alerts { .. } => Ok(()),
        other => fail("alerts_query", format!("unexpected reply: {other:?}")),
    }
}

async fn verify_forward_cap(client: &ControlClient) -> Result<(), SelftestError> {
    let nodes = vec![
        ForwardNode::Custom {
            content: vec![OutSegment::Text { text: "x".into() }],
        };
        101
    ];
    let cmd = ControlCommand::SendForwardMessage {
        conversation: ConversationId::Group { group_id: 1 },
        nodes,
    };
    match client.request(cmd).await {
        Err(ControlError::Remote {
            code: control::ErrorCode::LimitExceeded,
            ..
        }) => Ok(()),
        Err(ControlError::Remote { code, message }) => fail(
            "forward_100_node_limit",
            format!("expected LimitExceeded, got {code:?}: {message}"),
        ),
        Ok(_) => fail(
            "forward_100_node_limit",
            "expected over-100 node request to be rejected",
        ),
        Err(err) => Err(SelftestError::Control(err)),
    }
}

async fn verify_live_directory(client: &ControlClient, group_id: u64) -> Result<(), SelftestError> {
    let ControlData::Friends { .. } = client.request(ControlCommand::GetFriends).await? else {
        return fail("live_directory", "unexpected GetFriends reply");
    };
    let ControlData::Groups { groups } = client.request(ControlCommand::GetGroups).await? else {
        return fail("live_directory", "unexpected GetGroups reply");
    };
    if !groups.iter().any(|g| g.group_id == group_id) {
        return fail("live_directory", format!("group {group_id} not found"));
    }
    let ControlData::GroupMembers { members } = client
        .request(ControlCommand::GetGroupMembers {
            group_id,
            no_cache: false,
        })
        .await?
    else {
        return fail("live_directory", "unexpected GetGroupMembers reply");
    };
    if members.is_empty() {
        return fail("live_directory", "group member list is empty");
    }
    Ok(())
}

async fn verify_live_text_roundtrip(
    client: &ControlClient,
    group_id: u64,
) -> Result<i32, SelftestError> {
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
        return fail("live_text_and_get_msg", "missing confirmed onebot_id");
    };
    let ControlData::Message(view) = client
        .request(ControlCommand::GetMessage { onebot_id: id })
        .await?
    else {
        return fail("live_text_and_get_msg", "get_msg did not return Message");
    };
    if view.onebot_id != id {
        return fail("live_text_and_get_msg", "returned message id mismatch");
    }
    Ok(id)
}

async fn verify_live_image_and_media(
    client: &ControlClient,
    group_id: u64,
) -> Result<(), SelftestError> {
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
        return fail("live_image_and_media", "image send missing onebot_id");
    };
    let ControlData::Message(view) = client
        .request(ControlCommand::GetMessage { onebot_id: id })
        .await?
    else {
        return fail("live_image_and_media", "get_msg failed for image");
    };
    let (element_id, file_name) = view
        .segments
        .iter()
        .find_map(|s| match s {
            MessageSegment::Image {
                element_id,
                file_name,
                ..
            } => Some((element_id.clone(), file_name.clone())),
            _ => None,
        })
        .ok_or_else(|| SelftestError::Assertion {
            check: "live_image_and_media",
            detail: "no image segment persisted".into(),
        })?;
    verify_cached_png_media(client, view.native_msg_id, element_id, &file_name).await
}

async fn verify_cached_png_media(
    client: &ControlClient,
    native_msg_id: u64,
    element_id: String,
    file_name: &str,
) -> Result<(), SelftestError> {
    let ControlData::Media(media) = client
        .request(ControlCommand::GetMedia {
            native_msg_id,
            element_id,
        })
        .await?
    else {
        return fail("live_image_and_media", "get_media failed");
    };
    let bytes = std::fs::read(&media.local_path).map_err(|e| SelftestError::Assertion {
        check: "live_image_and_media",
        detail: format!("failed reading media cache: {e}"),
    })?;
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return fail("live_image_and_media", "cached media lacks PNG magic");
    }
    if !file_name.is_empty() {
        let by_name = client
            .request(ControlCommand::GetMediaByFile {
                file_key: file_name.to_string(),
                out_format: None,
            })
            .await?;
        if !matches!(by_name, ControlData::Media(_)) {
            return fail("live_image_and_media", "get_media_by_file by name failed");
        }
    }
    Ok(())
}

async fn verify_live_reply_and_recall(
    client: &ControlClient,
    group_id: u64,
    reply_to: i32,
) -> Result<(), SelftestError> {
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
        return fail("live_reply_and_recall", "reply send missing onebot_id");
    };
    client
        .request(ControlCommand::RecallMessage { onebot_id: id })
        .await?;
    Ok(())
}

async fn verify_live_custom_forward(
    client: &ControlClient,
    group_id: u64,
) -> Result<(), SelftestError> {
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
        })
        .await?;
    let ControlData::Sent {
        onebot_id: Some(id),
        ..
    } = sent
    else {
        return fail("live_custom_forward_and_expand", "forward missing id");
    };
    let ControlData::ForwardMessages {
        nodes: expanded, ..
    } = client
        .request(ControlCommand::GetForwardMsg { id: id.to_string() })
        .await?
    else {
        return fail(
            "live_custom_forward_and_expand",
            "unexpected GetForwardMsg reply",
        );
    };
    if expanded.len() != 2 {
        return fail(
            "live_custom_forward_and_expand",
            format!("expected 2 expanded nodes, got {}", expanded.len()),
        );
    }
    Ok(())
}

pub(crate) fn fail<T>(check: &'static str, detail: impl Into<String>) -> Result<T, SelftestError> {
    Err(SelftestError::Assertion {
        check,
        detail: detail.into(),
    })
}
