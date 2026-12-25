use control::{ControlClient, ControlCommand, ConversationId, FlashFilePick, TransferAction};
use serde_json::Value;

use super::{
    OneBotResponse, Parsed, missing, optional_id, optional_param, param_str, param_u32, param_u64,
    required_id, required_param, unwrap_json_reply,
};

/// The file set lifetimes the host offers: 14, 90 and 180 days.
const FLASH_VALIDITY_SECS: [u64; 3] = [1_209_600, 7_776_000, 15_552_000];
const MAX_FLASH_FILES: usize = 1000;

pub async fn dispatch(
    client: &ControlClient,
    action: &str,
    params: &Value,
) -> Option<OneBotResponse> {
    Some(match parse(action, params)? {
        Ok(action) => unwrap_json_reply(client.request(ControlCommand::Transfer(action)).await),
        Err(resp) => resp,
    })
}

fn parse(action: &str, params: &Value) -> Option<Parsed<TransferAction>> {
    let fileset = || required_param(params, "fileset_id", param_str);
    Some(match action {
        "get_flash_file_list" => {
            fileset().map(|fileset_id| TransferAction::FlashFileList { fileset_id })
        }
        "get_fileset_info" => {
            fileset().map(|fileset_id| TransferAction::FlashFilesetInfo { fileset_id })
        }
        "get_share_link" => {
            fileset().map(|fileset_id| TransferAction::FlashShareLink { fileset_id })
        }
        "download_fileset" => {
            fileset().map(|fileset_id| TransferAction::DownloadFlash { fileset_id })
        }
        "get_fileset_id" => required_param(params, "share_code", param_str)
            .map(|share_code| TransferAction::FlashFilesetId { share_code }),
        "get_flash_file_url" => fileset().and_then(|fileset_id| {
            let pick = file_pick(params)?;
            Ok(TransferAction::FlashFileUrl { fileset_id, pick })
        }),
        "send_flash_msg" => fileset().and_then(|fileset_id| {
            let target = flash_target(params)?;
            Ok(TransferAction::SendFlash { fileset_id, target })
        }),
        "create_flash_task" => flash_task(params),
        other => online_file(other, params)?,
    })
}

fn online_file(action: &str, params: &Value) -> Option<Parsed<TransferAction>> {
    let user = || required_id(params, "user_id");
    let required = |key| required_param(params, key, param_str);
    Some(match action {
        "get_online_file_msg" => user().map(|user_id| TransferAction::OnlineFiles { user_id }),
        "send_online_file" => user().and_then(|user_id| {
            Ok(TransferAction::SendOnlineFile {
                user_id,
                file: required("file_path")?,
                name: param_str(params, "file_name").unwrap_or_default(),
            })
        }),
        "send_online_folder" => user().and_then(|user_id| {
            Ok(TransferAction::SendOnlineFolder {
                user_id,
                folder: required("folder_path")?,
                name: param_str(params, "folder_name").unwrap_or_default(),
            })
        }),
        "cancel_online_file" => user().and_then(|user_id| {
            let msg_id = required("msg_id")?;
            Ok(TransferAction::CancelOnlineFile { user_id, msg_id })
        }),
        "receive_online_file" | "refuse_online_file" => user().and_then(|user_id| {
            Ok(TransferAction::AnswerOnlineFile {
                user_id,
                msg_id: required("msg_id")?,
                element_id: required("element_id")?,
                accept: action == "receive_online_file",
            })
        }),
        _ => return None,
    })
}

fn flash_task(params: &Value) -> Parsed<TransferAction> {
    let files: Vec<String> = match params.get("files") {
        Some(Value::String(one)) => vec![one.clone()],
        Some(Value::Array(many)) => many
            .iter()
            .map(|v| v.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .ok_or_else(|| OneBotResponse::err(1400, "files must be paths"))?,
        _ => Vec::new(),
    };
    if files.is_empty() || files.iter().any(String::is_empty) {
        return Err(missing("files"));
    }
    if files.len() > MAX_FLASH_FILES {
        return Err(OneBotResponse::err(
            1400,
            format!("files may list at most {MAX_FLASH_FILES} paths"),
        ));
    }
    let validity_secs =
        optional_param(params, "validitySeconds", param_u64)?.unwrap_or(FLASH_VALIDITY_SECS[0]);
    if !FLASH_VALIDITY_SECS.contains(&validity_secs) {
        return Err(OneBotResponse::err(
            1400,
            "validitySeconds must be 1209600, 7776000 or 15552000",
        ));
    }
    Ok(TransferAction::CreateFlashTask {
        files,
        name: param_str(params, "name").unwrap_or_default(),
        thumb: optional_param(params, "thumb_path", param_str)?,
        validity_secs,
    })
}

fn file_pick(params: &Value) -> Parsed<FlashFilePick> {
    if let Some(name) = optional_param(params, "file_name", param_str)? {
        return Ok(FlashFilePick::Name { name });
    }
    optional_param(params, "file_index", param_u32)?
        .map(|index| FlashFilePick::Index { index })
        .ok_or_else(|| missing("file_name or file_index"))
}

fn flash_target(params: &Value) -> Parsed<ConversationId> {
    if let Some(group_id) = optional_id(params, "group_id")? {
        return Ok(ConversationId::Group { group_id });
    }
    optional_id(params, "user_id")?
        .map(|uin| ConversationId::Private { uin })
        .ok_or_else(|| missing("user_id or group_id"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parsed(action: &str, params: &Value) -> Parsed<TransferAction> {
        parse(action, params).expect("routed")
    }

    fn rejected(action: &str, params: &Value) -> String {
        match parsed(action, params) {
            Err(resp) => {
                assert_eq!(resp.retcode, 1400);
                resp.message
            }
            Ok(other) => panic!("{other:?}"),
        }
    }

    #[test]
    fn transfer_actions_parse_into_their_host_requests() {
        let task = parsed(
            "create_flash_task",
            &json!({ "files": "/up/a.txt", "name": "n" }),
        );
        assert_eq!(
            task.ok(),
            Some(TransferAction::CreateFlashTask {
                files: vec!["/up/a.txt".into()],
                name: "n".into(),
                thumb: None,
                validity_secs: 1_209_600,
            })
        );
        let url = parsed(
            "get_flash_file_url",
            &json!({ "fileset_id": "f", "file_index": 0 }),
        );
        let pick = FlashFilePick::Index { index: 0 };
        assert_eq!(
            url.ok(),
            Some(TransferAction::FlashFileUrl {
                fileset_id: "f".into(),
                pick
            })
        );
        let send = parsed(
            "send_flash_msg",
            &json!({ "fileset_id": "f", "group_id": 0, "user_id": "5" }),
        );
        let target = ConversationId::Private { uin: 5 };
        assert_eq!(
            send.ok(),
            Some(TransferAction::SendFlash {
                fileset_id: "f".into(),
                target
            })
        );
    }

    #[test]
    fn online_file_actions_parse_into_their_host_requests() {
        let refuse = parsed(
            "refuse_online_file",
            &json!({ "user_id": 5, "msg_id": "m", "element_id": "e" }),
        );
        assert!(matches!(
            refuse,
            Ok(TransferAction::AnswerOnlineFile { accept: false, .. })
        ));
        let folder = parsed(
            "send_online_folder",
            &json!({ "user_id": 5, "folder_path": "/up/pics" }),
        );
        assert_eq!(
            folder.ok(),
            Some(TransferAction::SendOnlineFolder {
                user_id: 5,
                folder: "/up/pics".into(),
                name: String::new(),
            })
        );
    }

    #[test]
    fn malformed_transfers_are_rejected_before_reaching_the_host() {
        assert!(rejected("create_flash_task", &json!({ "files": [] })).contains("files"));
        assert!(rejected("create_flash_task", &json!({ "files": [1] })).contains("paths"));
        let odd_lifetime = json!({ "files": "/up/a", "validitySeconds": 60 });
        assert!(rejected("create_flash_task", &odd_lifetime).contains("validitySeconds"));
        let float_lifetime = json!({ "files": "/up/a", "validitySeconds": 7_776_000.0 });
        assert!(rejected("create_flash_task", &float_lifetime).contains("validitySeconds"));
        let repeated = json!({ "files": vec!["/up/a"; 1001] });
        assert!(rejected("create_flash_task", &repeated).contains("files"));
        assert!(
            rejected("get_flash_file_url", &json!({ "fileset_id": "f" })).contains("file_index")
        );
        assert!(rejected("send_flash_msg", &json!({ "fileset_id": "f" })).contains("group_id"));
        assert!(rejected("send_online_file", &json!({ "user_id": 5 })).contains("file_path"));
        assert!(rejected("send_online_folder", &json!({ "user_id": 5 })).contains("folder_path"));
        assert!(
            rejected(
                "receive_online_file",
                &json!({ "user_id": 5, "msg_id": "m" })
            )
            .contains("element_id")
        );
    }
}
