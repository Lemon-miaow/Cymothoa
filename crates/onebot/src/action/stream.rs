use control::{ControlClient, ControlCommand, StreamAction, UploadSpec};
use serde_json::Value;

use super::{
    OneBotResponse, Parsed, optional_param, param_flag, param_str, param_u32, param_u64,
    required_param, unwrap_json_reply,
};

pub async fn dispatch(
    client: &ControlClient,
    action: &str,
    params: &Value,
) -> Option<OneBotResponse> {
    Some(match parse(action, params)? {
        Ok(action) => unwrap_json_reply(client.request(ControlCommand::Stream(action)).await),
        Err(resp) => resp,
    })
}

fn parse(action: &str, params: &Value) -> Option<Parsed<StreamAction>> {
    match action {
        "upload_file_stream" => Some(parse_upload(params)),
        "clean_stream_temp_file" => Some(Ok(StreamAction::CleanAll)),
        _ => None,
    }
}

fn parse_upload(params: &Value) -> Parsed<StreamAction> {
    let stream_id = required_param(params, "stream_id", param_str)?;
    if is_set(params, "reset")? {
        return Ok(StreamAction::Reset { stream_id });
    }
    if is_set(params, "verify_only")? {
        return Ok(StreamAction::Status { stream_id });
    }
    let spec = upload_spec(params)?;
    if let Some(base64) = optional_param(params, "chunk_data", param_str)? {
        let index = required_param(params, "chunk_index", param_u32)?;
        return Ok(StreamAction::Chunk {
            stream_id,
            spec,
            index,
            base64,
        });
    }
    if is_set(params, "is_complete")? {
        return Ok(StreamAction::Complete { stream_id });
    }
    Ok(StreamAction::Open { stream_id, spec })
}

fn is_set(params: &Value, key: &str) -> Parsed<bool> {
    Ok(optional_param(params, key, param_flag)?.unwrap_or(false))
}

fn upload_spec(params: &Value) -> Parsed<UploadSpec> {
    Ok(UploadSpec {
        total_chunks: optional_param(params, "total_chunks", param_u32)?,
        file_size: optional_param(params, "file_size", param_u64)?,
        sha256: optional_param(params, "expected_sha256", param_str)?,
        file_name: optional_param(params, "filename", param_str)?,
        retention_ms: optional_param(params, "file_retention", param_u64)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn upload(params: Value) -> Result<StreamAction, i32> {
        parse("upload_file_stream", &params)
            .expect("routed")
            .map_err(|resp| resp.retcode)
    }

    #[test]
    fn a_chunk_carries_its_index_and_the_declared_file() {
        let params = json!({
            "stream_id": "s",
            "chunk_data": "SGk=",
            "chunk_index": 0,
            "total_chunks": 2,
            "file_size": "11",
            "expected_sha256": "ab",
            "filename": "a.txt",
            "file_retention": 0,
            "is_complete": true
        });
        let spec = UploadSpec {
            total_chunks: Some(2),
            file_size: Some(11),
            sha256: Some("ab".into()),
            file_name: Some("a.txt".into()),
            retention_ms: Some(0),
        };
        assert_eq!(
            upload(params),
            Ok(StreamAction::Chunk {
                stream_id: "s".into(),
                spec,
                index: 0,
                base64: "SGk=".into(),
            })
        );
    }

    #[test]
    fn calls_without_a_chunk_follow_their_flags() {
        let stream_id = || "s".to_owned();
        let cases = [
            (
                json!({ "stream_id": "s", "reset": true, "chunk_data": "SGk=" }),
                StreamAction::Reset {
                    stream_id: stream_id(),
                },
            ),
            (
                json!({ "stream_id": "s", "verify_only": "true", "is_complete": true }),
                StreamAction::Status {
                    stream_id: stream_id(),
                },
            ),
            (
                json!({ "stream_id": "s", "is_complete": true, "chunk_data": "" }),
                StreamAction::Complete {
                    stream_id: stream_id(),
                },
            ),
            (
                json!({ "stream_id": "s", "is_complete": false }),
                StreamAction::Open {
                    stream_id: stream_id(),
                    spec: UploadSpec::default(),
                },
            ),
        ];
        for (params, expected) in cases {
            assert_eq!(upload(params), Ok(expected));
        }
    }

    #[test]
    fn unreadable_upload_parameters_are_refused() {
        for params in [
            json!({ "chunk_data": "SGk=", "chunk_index": 0 }),
            json!({ "stream_id": "s", "chunk_data": "SGk=" }),
            json!({ "stream_id": "s", "chunk_data": "SGk=", "chunk_index": -1 }),
            json!({ "stream_id": "s", "is_complete": "maybe" }),
            json!({ "stream_id": "s", "total_chunks": 1.5 }),
        ] {
            assert_eq!(upload(params.clone()), Err(1400), "{params}");
        }
    }
}
