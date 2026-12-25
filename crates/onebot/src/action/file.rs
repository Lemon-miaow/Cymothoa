use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use control::{ControlClient, ControlCommand, ControlData, ConversationId, FileAction, MediaView};
use serde_json::{Value, json};

use super::{
    OneBotResponse, Parsed, TargetKind, map_ctrl_err, missing, optional_id, optional_param,
    param_str, param_u64, required_id, required_param, unwrap_json_reply,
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
        Err(resp) => resp,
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
        "get_group_file_url" | "get_private_file_url" => {
            handle_file_url(client, params, media_base).await
        }
        _ => return None,
    };
    Some(resp)
}

async fn handle_file_url(
    client: &ControlClient,
    params: &Value,
    media_base: Option<&str>,
) -> OneBotResponse {
    let file_key = match required_param(params, "file_id", param_str) {
        Ok(file_key) => file_key,
        Err(resp) => return resp,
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
        path_segment(&m.element_id)
    )
}

/// Ids of listed group files contain slashes, which would split the media route.
fn path_segment(id: &str) -> String {
    id.replace('%', "%25").replace('/', "%2F")
}

fn parse_group_file_action(action: &str, params: &Value) -> Option<Parsed<FileAction>> {
    if !is_group_file_action(action) {
        return None;
    }
    let group_id = required_id(params, "group_id");
    Some(group_id.and_then(|group_id| build_group_file_action(action, group_id, params)))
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

fn build_group_file_action(action: &str, group_id: u64, params: &Value) -> Parsed<FileAction> {
    match action {
        "get_group_file_system_info" => Ok(FileAction::GetFsInfo { group_id }),
        "get_group_root_files" => Ok(FileAction::GetFiles {
            group_id,
            folder_id: None,
            limit: file_count(params),
        }),
        "get_group_files_by_folder" => Ok(FileAction::GetFiles {
            group_id,
            folder_id: first_param(params, &["folder_id", "folder"]),
            limit: file_count(params),
        }),
        "create_group_file_folder" => Ok(FileAction::CreateFolder {
            group_id,
            name: required_first(params, &["folder_name", "name"])?,
        }),
        "delete_group_folder" => Ok(FileAction::DeleteFolder {
            group_id,
            folder_id: required_first(params, &["folder", "folder_id"])?,
        }),
        "rename_group_folder" => Ok(FileAction::RenameFolder {
            group_id,
            folder_id: required_param(params, "folder_id", param_str)?,
            name: required_first(params, &["new_folder_name", "name"])?,
        }),
        _ => build_group_file_mutation(action, group_id, params),
    }
}

fn build_group_file_mutation(action: &str, group_id: u64, params: &Value) -> Parsed<FileAction> {
    let file_id = required_param(params, "file_id", param_str)?;
    match action {
        "delete_group_file" => Ok(FileAction::DeleteFile {
            group_id,
            file_id,
            busid: file_busid(params)?,
        }),
        "move_group_file" => Ok(FileAction::MoveFile {
            group_id,
            file_id,
            parent_dir: parent_directory(params),
            target_dir: required_first(params, &["target_parent_directory", "target_directory"])?,
        }),
        "rename_group_file" => Ok(FileAction::RenameFile {
            group_id,
            file_id,
            parent_dir: parent_directory(params),
            name: required_first(params, &["new_name", "name"])?,
        }),
        "trans_group_file" => Ok(FileAction::TransFile { group_id, file_id }),
        other => Err(OneBotResponse::err(
            1404,
            format!("unsupported action: {other}"),
        )),
    }
}

fn file_busid(params: &Value) -> Parsed<Option<i32>> {
    let read = |params: &Value, key: &str| i32::try_from(param_u64(params, key)?).ok();
    let bus_id = optional_param(params, "bus_id", read)?.filter(|id| *id > 0);
    let busid = optional_param(params, "busid", read)?.filter(|id| *id > 0);
    match (bus_id, busid) {
        (Some(one), Some(other)) if one != other => {
            Err(OneBotResponse::err(1400, "bus_id and busid differ"))
        }
        _ => Ok(bus_id.or(busid)),
    }
}

fn first_param(params: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| param_str(params, key).filter(|text| !text.is_empty()))
}

fn required_first(params: &Value, keys: &[&str]) -> Parsed<String> {
    first_param(params, keys).ok_or_else(|| missing(&keys.join(" or ")))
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
    let Some(file_key) = first_param(params, &["file", "file_id"]) else {
        return missing("file");
    };
    let out_format = match action {
        "get_record" => record_format(params),
        _ => None,
    };
    let cmd = ControlCommand::GetMediaByFile {
        file_key,
        out_format: out_format.clone(),
    };
    let media = match client.request(cmd).await {
        Ok(ControlData::Media(media)) => media,
        Ok(_) => return OneBotResponse::err(1500, "unexpected reply"),
        Err(e) => return map_ctrl_err(e),
    };
    let url = media_base.map(|base| media_url(base, &media));
    match out_format {
        Some(format) => converted_record(&media, url, &format).await,
        None => OneBotResponse::ok(media_body(&media, url)),
    }
}

/// Voice media is stored as SILK, so that format selects the original file.
fn record_format(params: &Value) -> Option<String> {
    first_param(params, &["out_format"]).filter(|f| !f.eq_ignore_ascii_case("silk"))
}

async fn converted_record(media: &MediaView, url: Option<String>, format: &str) -> OneBotResponse {
    let bytes = match tokio::fs::read(&media.local_path).await {
        Ok(bytes) => bytes,
        Err(e) => return OneBotResponse::err(1500, format!("converted record unreadable: {e}")),
    };
    let mut body = media_body(media, url.map(|url| format!("{url}?format={format}")));
    body["base64"] = json!(STANDARD.encode(bytes));
    OneBotResponse::ok(body)
}

fn media_body(m: &MediaView, url: Option<String>) -> Value {
    json!({
        "file": m.local_path,
        "url": url,
        "file_size": m.size,
        "file_name": m.file_name,
    })
}

async fn handle_upload(
    client: &ControlClient,
    params: &Value,
    target: TargetKind,
) -> OneBotResponse {
    match parse_upload(params, target) {
        Ok(cmd) => unwrap_json_reply(client.request(cmd).await),
        Err(resp) => resp,
    }
}

fn parse_upload(params: &Value, target: TargetKind) -> Parsed<ControlCommand> {
    let (conversation, temp_group_id) = match target {
        TargetKind::Group => {
            let group_id = required_id(params, "group_id")?;
            (ConversationId::Group { group_id }, None)
        }
        TargetKind::Private => {
            let uin = required_id(params, "user_id")?;
            let temp_group_id = optional_id(params, "group_id")?;
            (ConversationId::Private { uin }, temp_group_id)
        }
    };
    Ok(ControlCommand::UploadFile {
        conversation,
        path_or_url: required_param(params, "file", param_str)?,
        name: required_param(params, "name", param_str)?,
        folder: first_param(params, &["folder", "folder_id"]),
        temp_group_id,
    })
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
    fn media_urls_keep_slashes_of_listed_file_ids_inside_one_segment() {
        assert_eq!(media_url("http://h:1/", &record()), "http://h:1/media/7/e1");
        let listed = MediaView {
            native_msg_id: 0,
            element_id: "/f-1".into(),
            ..record()
        };
        assert_eq!(
            media_url("http://h:1", &listed),
            "http://h:1/media/0/%2Ff-1"
        );
    }

    #[tokio::test]
    async fn converted_records_reach_clients_that_share_no_files() {
        let path = std::env::temp_dir().join(format!("cym_record_{}.mp3", std::process::id()));
        std::fs::write(&path, b"ID3").expect("write record");
        let media = MediaView {
            local_path: path.to_string_lossy().into_owned(),
            ..record()
        };
        let url = Some("http://h:1/media/7/e1".to_owned());
        let resp = converted_record(&media, url.clone(), "mp3").await;
        assert_eq!(resp.data["url"], "http://h:1/media/7/e1?format=mp3");
        assert_eq!(resp.data["base64"], "SUQz");
        std::fs::remove_file(&path).expect("remove record");
        assert_eq!(converted_record(&media, url, "mp3").await.retcode, 1500);
    }

    #[test]
    fn group_file_listing_reads_file_count_and_folder_alias() {
        let listing = build_group_file_action(
            "get_group_files_by_folder",
            1,
            &json!({ "folder": "/abc", "file_count": 30 }),
        );
        assert_eq!(
            listing.ok(),
            Some(FileAction::GetFiles {
                group_id: 1,
                folder_id: Some("/abc".into()),
                limit: Some(30),
            })
        );
        assert_eq!(
            build_group_file_action("get_group_root_files", 1, &json!({})).ok(),
            Some(FileAction::GetFiles {
                group_id: 1,
                folder_id: None,
                limit: None,
            })
        );
    }

    #[test]
    fn deleting_a_file_never_guesses_its_bus_id() {
        let busid = |params: Value| file_busid(&params).map_err(|resp| resp.retcode);
        assert_eq!(busid(json!({})), Ok(None));
        assert_eq!(busid(json!({ "bus_id": "104" })), Ok(Some(104)));
        assert_eq!(busid(json!({ "bus_id": 104, "busid": 104 })), Ok(Some(104)));
        assert_eq!(busid(json!({ "bus_id": 104, "busid": 102 })), Err(1400));
        assert_eq!(busid(json!({ "busid": 4_294_967_398_u64 })), Err(1400));
    }

    #[test]
    fn private_uploads_carry_the_group_of_a_temp_session() {
        let params = json!({ "user_id": 5, "group_id": "9", "file": "/up/a", "name": "a" });
        let upload = |target| match parse_upload(&params, target) {
            Ok(ControlCommand::UploadFile {
                conversation,
                temp_group_id,
                ..
            }) => Some((conversation, temp_group_id)),
            _ => None,
        };
        assert_eq!(
            upload(TargetKind::Private),
            Some((ConversationId::Private { uin: 5 }, Some(9)))
        );
        assert_eq!(
            upload(TargetKind::Group),
            Some((ConversationId::Group { group_id: 9 }, None))
        );
    }
}
