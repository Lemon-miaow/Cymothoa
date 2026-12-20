use bridge::BridgeError;
use control::ErrorCode;
use serde_json::Value;

const TOP_CODE_KEYS: [&str; 2] = ["result", "errCode"];
const NESTED_CODE_KEYS: [&str; 2] = ["retCode", "errorCode"];
const WORDING_KEYS: [&str; 4] = ["clientWording", "wording", "retMsg", "errMsg"];

/// Maps a bridge failure to the control error code its caller should report.
pub fn bridge_error_code(err: &BridgeError) -> ErrorCode {
    match err {
        BridgeError::Unsupported(_) => ErrorCode::Unsupported,
        _ => ErrorCode::BridgeFailed,
    }
}

/// Returns the host's refusal message when a service reply carries a failure code.
pub fn host_rejection(raw: &Value) -> Option<String> {
    top_level_rejection(raw).or_else(|| nested_rejection(raw))
}

fn top_level_rejection(raw: &Value) -> Option<String> {
    let code = TOP_CODE_KEYS
        .iter()
        .find_map(|key| nonzero_code(raw, key))?;
    let text = first_text(raw, &["errMsg"]);
    Some(text.unwrap_or_else(|| format!("host result {code}")))
}

fn nested_rejection(raw: &Value) -> Option<String> {
    let mut sections = raw.as_object()?.values().filter(|v| v.is_object());
    sections.find_map(section_rejection)
}

fn section_rejection(section: &Value) -> Option<String> {
    status_rejection(section)
        .or_else(|| section.get("result").and_then(status_rejection))
        .or_else(|| failed_files(section))
}

fn status_rejection(status: &Value) -> Option<String> {
    let code = NESTED_CODE_KEYS
        .iter()
        .find_map(|key| nonzero_code(status, key))?;
    let text = first_text(status, &WORDING_KEYS);
    Some(text.unwrap_or_else(|| format!("host code {code}")))
}

fn failed_files(section: &Value) -> Option<String> {
    let failed = section.get("failFileIdList")?.as_array()?;
    if failed.is_empty() {
        return None;
    }
    Some(format!("{} file(s) failed", failed.len()))
}

fn nonzero_code(obj: &Value, key: &str) -> Option<i64> {
    obj.get(key).and_then(Value::as_i64).filter(|&c| c != 0)
}

fn first_text(obj: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|key| obj.get(key).and_then(Value::as_str))
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_unsupported_bridge_errors_map_to_unsupported() {
        let unsupported = BridgeError::Unsupported("send_like".into());
        assert_eq!(bridge_error_code(&unsupported), ErrorCode::Unsupported);
        let failed = BridgeError::RpcFailed("host callback timed out".into());
        assert_eq!(bridge_error_code(&failed), ErrorCode::BridgeFailed);
    }

    #[test]
    fn rejects_nonzero_top_level_result_with_its_message() {
        let raw = json!({ "errMsg": "server upload err", "result": 35 });
        assert_eq!(host_rejection(&raw).as_deref(), Some("server upload err"));
    }

    #[test]
    fn names_the_code_when_the_host_gives_no_message() {
        let raw = json!({ "errMsg": "", "result": 1287 });
        assert_eq!(host_rejection(&raw).as_deref(), Some("host result 1287"));
    }

    #[test]
    fn rejects_essence_error_code_inside_result_object() {
        let raw = json!({
            "errCode": 0, "errMsg": "",
            "result": { "errorCode": 11004, "wording": "该消息不支持设为精华消息" }
        });
        assert_eq!(
            host_rejection(&raw).as_deref(),
            Some("该消息不支持设为精华消息")
        );
    }

    #[test]
    fn rejects_nested_file_ret_code_with_client_wording() {
        let raw = json!({
            "errMsg": "ok", "result": 0,
            "resultWithGroupItem": {
                "groupItem": {},
                "result": { "clientWording": "只允许群主和管理员操作", "retCode": -36, "retMsg": "not group admin" }
            }
        });
        assert_eq!(
            host_rejection(&raw).as_deref(),
            Some("只允许群主和管理员操作")
        );
    }

    #[test]
    fn rejects_trans_and_move_failures() {
        let trans = json!({
            "errMsg": "success", "result": 0,
            "transGroupFileResult": {
                "result": { "clientWording": "源文件不是临时文件不能转为永久文件", "retCode": -145, "retMsg": "src file not temp file" },
                "saveBusId": 0, "saveFilePath": ""
            }
        });
        let moved = json!({
            "errMsg": "ok", "result": 0,
            "moveGroupFileResult": {
                "failFileIdList": ["/896d"],
                "result": { "clientWording": "目标文件夹不存在", "retCode": -136, "retMsg": "folder not exist" },
                "successFileIdList": []
            }
        });
        assert!(host_rejection(&trans).is_some());
        assert_eq!(host_rejection(&moved).as_deref(), Some("目标文件夹不存在"));
    }

    #[test]
    fn rejects_failed_file_ids_even_with_zero_codes() {
        let raw = json!({
            "errMsg": "ok", "result": 0,
            "deleteGroupFileResult": { "failFileIdList": ["/a"], "result": { "retCode": 0 } }
        });
        assert_eq!(host_rejection(&raw).as_deref(), Some("1 file(s) failed"));
    }

    #[test]
    fn member_list_error_code_is_a_rejection() {
        let refused = json!({ "errCode": 3, "errMsg": "not in group", "result": { "infos": {} } });
        assert_eq!(host_rejection(&refused).as_deref(), Some("not in group"));
        let listed = json!({ "errCode": 0, "errMsg": "", "result": { "infos": {} } });
        assert_eq!(host_rejection(&listed), None);
    }

    #[test]
    fn accepts_observed_success_replies() {
        let replies = [
            json!({ "errMsg": "success", "result": 0 }),
            json!({ "errMsg": "", "result": 0, "succCounts": 1 }),
            json!({
                "errMsg": "success", "result": 0,
                "renameGroupFileResult": { "fileId": "", "result": { "clientWording": "", "retCode": 0, "retMsg": "ok" } }
            }),
            json!({
                "errMsg": "ok", "result": 0,
                "transGroupFileResult": { "failFileIdList": [], "result": { "retCode": 0 }, "successFileIdList": ["/a"] }
            }),
            json!({ "errCode": 0, "errMsg": "", "result": { "errorCode": 0, "wording": "" } }),
            Value::Null,
        ];
        for reply in &replies {
            assert_eq!(host_rejection(reply), None, "{reply}");
        }
    }
}
