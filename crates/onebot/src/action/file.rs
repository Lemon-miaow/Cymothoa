use control::{ControlClient, ControlCommand, ControlData, ConversationId, FileAction, MediaView};
use serde_json::{Value, json};

use super::{
    OneBotResponse, TargetKind, map_ctrl_err, param_i64, param_str, param_u64, unwrap_json_reply,
};

pub async fn dispatch(
    client: &ControlClient,
    action: &str,
    params: &Value,
    media_base: Option<&str>,
) -> Option<OneBotResponse> {
    if let Some(resp) = dispatch_media_and_upload(client, action, params, media_base).await {
        return Some(resp);
    }
    let act = parse_group_file_action(action, params)?;
    Some(match act {
        Ok(file_act) => unwrap_json_reply(client.request(ControlCommand::File(file_act)).await),
        Err(msg) => OneBotResponse::err(1400, msg),
    })
}

async fn dispatch_media_and_upload(
    client: &ControlClient,
    action: &str,
    params: &Value,
    media_base: Option<&str>,
) -> Option<OneBotResponse> {
    let resp = match action {
        "get_image" | "get_record" | "get_file" => {
            handle_get_media(client, action, params, media_base).await
        }
        "upload_private_file" => handle_upload(client, params, TargetKind::Private).await,
        "upload_group_file" => handle_upload(client, params, TargetKind::Group).await,
        "get_group_file_url" => handle_group_file_url(client, params, media_base).await,
        _ => return None,
    };
    Some(resp)
}

async fn handle_group_file_url(
    client: &ControlClient,
    params: &Value,
    media_base: Option<&str>,
) -> OneBotResponse {
    let Some(file_key) = param_str(params, "file_id") else {
        return OneBotResponse::err(1400, "missing file_id");
    };
    let Some(base) = media_base else {
        return OneBotResponse::err(1503, "no HTTP endpoint serves media URLs");
    };
    let cmd = ControlCommand::GetMediaByFile {
        file_key,
        out_format: None,
    };
    match client.request(cmd).await {
        Ok(ControlData::Media(m)) => OneBotResponse::ok(json!({ "url": media_url(base, &m) })),
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

fn media_url(base: &str, m: &MediaView) -> String {
    format!(
        "{}/media/{}/{}",
        base.trim_end_matches('/'),
        m.native_msg_id,
        m.element_id
    )
}

fn parse_group_file_action(
    action: &str,
    params: &Value,
) -> Option<Result<FileAction, &'static str>> {
    if !is_group_file_action(action) {
        return None;
    }
    let Some(group_id) = param_u64(params, "group_id") else {
        return Some(Err("missing group_id"));
    };
    let parsed = build_group_file_action(action, group_id, params);
    Some(parsed.ok_or("missing required file parameter"))
}

fn is_group_file_action(action: &str) -> bool {
    matches!(
        action,
        "get_group_file_system_info"
            | "get_group_root_files"
            | "get_group_files_by_folder"
            | "create_group_file_folder"
            | "delete_group_folder"
            | "rename_group_folder"
            | "delete_group_file"
            | "move_group_file"
            | "rename_group_file"
            | "trans_group_file"
    )
}

fn build_group_file_action(action: &str, group_id: u64, params: &Value) -> Option<FileAction> {
    let busid = param_i64(params, "busid").unwrap_or(102) as i32;
    match action {
        "get_group_file_system_info" => Some(FileAction::GetFsInfo { group_id }),
        "get_group_root_files" => Some(FileAction::GetFiles {
            group_id,
            folder_id: None,
            limit: file_count(params),
        }),
        "get_group_files_by_folder" => Some(FileAction::GetFiles {
            group_id,
            folder_id: first_param(params, &["folder_id", "folder"]),
            limit: file_count(params),
        }),
        "create_group_file_folder" => Some(FileAction::CreateFolder {
            group_id,
            name: first_param(params, &["folder_name", "name"])?,
        }),
        "delete_group_folder" => Some(FileAction::DeleteFolder {
            group_id,
            folder_id: param_str(params, "folder_id")?,
        }),
        "rename_group_folder" => Some(FileAction::RenameFolder {
            group_id,
            folder_id: param_str(params, "folder_id")?,
            name: first_param(params, &["new_folder_name", "name"])?,
        }),
        _ => build_group_file_mutation(action, group_id, busid, params),
    }
}

fn build_group_file_mutation(
    action: &str,
    group_id: u64,
    busid: i32,
    params: &Value,
) -> Option<FileAction> {
    let file_id = param_str(params, "file_id")?;
    match action {
        "delete_group_file" => Some(FileAction::DeleteFile {
            group_id,
            file_id,
            busid,
        }),
        "move_group_file" => Some(FileAction::MoveFile {
            group_id,
            file_id,
            parent_dir: parent_directory(params),
            target_dir: first_param(params, &["target_parent_directory", "target_directory"])?,
        }),
        "rename_group_file" => Some(FileAction::RenameFile {
            group_id,
            file_id,
            parent_dir: parent_directory(params),
            name: first_param(params, &["new_name", "name"])?,
        }),
        "trans_group_file" => Some(FileAction::TransFile { group_id, file_id }),
        _ => None,
    }
}

fn first_param(params: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| param_str(params, k))
}

fn file_count(params: &Value) -> Option<u32> {
    param_u64(params, "file_count")
        .filter(|&n| n > 0)
        .map(|n| u32::try_from(n).unwrap_or(u32::MAX))
}

fn parent_directory(params: &Value) -> String {
    first_param(params, &["current_parent_directory", "parent_directory"])
        .unwrap_or_else(|| "/".into())
}

async fn handle_get_media(
    client: &ControlClient,
    action: &str,
    params: &Value,
    media_base: Option<&str>,
) -> OneBotResponse {
    let Some(file_key) = param_str(params, "file").or_else(|| param_str(params, "file_id")) else {
        return OneBotResponse::err(1400, "missing file");
    };
    let out_format = if action == "get_record" {
        param_str(params, "out_format")
    } else {
        None
    };
    let converted = out_format
        .as_deref()
        .is_some_and(|f| !f.eq_ignore_ascii_case("silk"));
    match client
        .request(ControlCommand::GetMediaByFile {
            file_key,
            out_format,
        })
        .await
    {
        Ok(ControlData::Media(m)) => OneBotResponse::ok(media_body(&m, media_base, converted)),
        Ok(_) => OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => map_ctrl_err(e),
    }
}

/// The media route serves only the original file, so a converted record gets no URL.
fn media_body(m: &MediaView, media_base: Option<&str>, converted: bool) -> Value {
    let mut body = json!({
        "file": m.local_path,
        "file_size": m.size,
        "file_name": m.file_name,
    });
    if !converted {
        body["url"] = json!(media_base.map(|b| media_url(b, m)));
    }
    body
}

async fn handle_upload(
    client: &ControlClient,
    params: &Value,
    target: TargetKind,
) -> OneBotResponse {
    let conv = match target {
        TargetKind::Group => {
            param_u64(params, "group_id").map(|group_id| ConversationId::Group { group_id })
        }
        TargetKind::Private => {
            param_u64(params, "user_id").map(|uin| ConversationId::Private { uin })
        }
    };
    let (Some(conversation), Some(path_or_url), Some(name)) =
        (conv, param_str(params, "file"), param_str(params, "name"))
    else {
        return OneBotResponse::err(1400, "missing target id, file, or name");
    };
    let cmd = ControlCommand::UploadFile {
        conversation,
        path_or_url,
        name,
        folder: param_str(params, "folder").or_else(|| param_str(params, "folder_id")),
    };
    unwrap_json_reply(client.request(cmd).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> MediaView {
        MediaView {
            native_msg_id: 7,
            element_id: "e1".into(),
            file_name: "a.mp3".into(),
            local_path: "/m/a.mp3".into(),
            size: 5,
            sha256: None,
            md5: None,
        }
    }

    #[test]
    fn converted_records_carry_no_url_to_the_original_file() {
        let base = Some("http://h:1");
        assert!(media_body(&record(), base, true).get("url").is_none());
        let plain = media_body(&record(), base, false);
        assert_eq!(plain["url"], "http://h:1/media/7/e1");
        assert_eq!(plain["file_size"], 5);
        assert_eq!(plain["file_name"], "a.mp3");
    }

    #[test]
    fn group_file_listing_reads_file_count_and_folder_alias() {
        assert_eq!(
            build_group_file_action(
                "get_group_files_by_folder",
                1,
                &json!({ "folder": "/abc", "file_count": 30 })
            ),
            Some(FileAction::GetFiles {
                group_id: 1,
                folder_id: Some("/abc".into()),
                limit: Some(30),
            })
        );
        assert_eq!(
            build_group_file_action("get_group_root_files", 1, &json!({})),
            Some(FileAction::GetFiles {
                group_id: 1,
                folder_id: None,
                limit: None,
            })
        );
    }
}
