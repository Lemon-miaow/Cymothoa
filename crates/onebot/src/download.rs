//! Actions that answer with a file cut into frames.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use control::{ControlClient, ControlCommand, ControlData};
use futures_util::stream::{self, Stream, StreamExt};
use serde_json::{Value, json};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, Take};

use crate::action::{
    OneBotResponse, Parsed, map_ctrl_err, optional_param, param_str, param_u64, required_param,
};

const DEFAULT_CHUNK_BYTES: u64 = 64 * 1024;
const MIN_CHUNK_BYTES: u64 = 1024;
const MAX_CHUNK_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DownloadKind {
    File,
    Record,
}

impl DownloadKind {
    pub(crate) fn of(action: &str) -> Option<Self> {
        match action {
            "download_file_stream" | "download_file_image_stream" => Some(Self::File),
            "download_file_record_stream" => Some(Self::Record),
            _ => None,
        }
    }
}

enum Stage {
    Resolve {
        client: ControlClient,
        kind: DownloadKind,
        params: Value,
    },
    Transfer(Transfer),
    Finished,
}

type Step = (OneBotResponse, Stage);

/// Frames are produced on demand, so the file is read no faster than the peer accepts it.
pub(crate) fn download_frames(
    client: ControlClient,
    kind: DownloadKind,
    params: Value,
    echo: Option<Value>,
) -> impl Stream<Item = String> + Send + 'static {
    let first = Stage::Resolve {
        client,
        kind,
        params,
    };
    stream::unfold(first, next_frame).map(move |frame| encode_frame(&frame, echo.as_ref()))
}

async fn next_frame(stage: Stage) -> Option<Step> {
    let step = match stage {
        Stage::Resolve {
            client,
            kind,
            params,
        } => open_transfer(&client, kind, &params).await,
        Stage::Transfer(transfer) => transfer.advance().await,
        Stage::Finished => return None,
    };
    Some(step.unwrap_or_else(|failure| (error_frame(failure), Stage::Finished)))
}

async fn open_transfer(client: &ControlClient, kind: DownloadKind, params: &Value) -> Parsed<Step> {
    let file_key = match optional_param(params, "file", param_str)? {
        Some(file_key) => file_key,
        None => required_param(params, "file_id", param_str)?,
    };
    let out_format = match kind {
        DownloadKind::File => None,
        DownloadKind::Record => optional_param(params, "out_format", param_str)?,
    };
    let chunk_bytes = optional_param(params, "chunk_size", param_u64)?
        .unwrap_or(DEFAULT_CHUNK_BYTES)
        .clamp(MIN_CHUNK_BYTES, MAX_CHUNK_BYTES);
    let cmd = ControlCommand::GetMediaByFile {
        file_key,
        out_format: out_format.clone(),
    };
    let media = match client.request(cmd).await {
        Ok(ControlData::Media(media)) => media,
        Ok(_) => return Err(OneBotResponse::err(1500, "unexpected reply")),
        Err(err) => return Err(map_ctrl_err(err)),
    };
    let file = File::open(&media.local_path).await.map_err(unreadable)?;
    let size = file.metadata().await.map_err(unreadable)?.len();
    let mut info = json!({
        "type": "stream",
        "data_type": "file_info",
        "file_name": media.file_name,
        "file_size": size,
        "chunk_size": chunk_bytes,
    });
    if let Some(format) = out_format {
        info["out_format"] = json!(format);
    }
    let transfer = Transfer {
        file: file.take(size),
        size,
        chunk_bytes,
        sent_chunks: 0,
        sent_bytes: 0,
    };
    Ok((OneBotResponse::ok(info), Stage::Transfer(transfer)))
}

struct Transfer {
    file: Take<File>,
    size: u64,
    chunk_bytes: u64,
    sent_chunks: u64,
    sent_bytes: u64,
}

impl Transfer {
    async fn advance(mut self) -> Parsed<Step> {
        let mut chunk = Vec::new();
        (&mut self.file)
            .take(self.chunk_bytes)
            .read_to_end(&mut chunk)
            .await
            .map_err(unreadable)?;
        if chunk.is_empty() {
            return Ok((self.completion(), Stage::Finished));
        }
        let index = self.sent_chunks;
        self.sent_chunks += 1;
        self.sent_bytes += chunk.len() as u64;
        let encoded = STANDARD.encode(&chunk);
        let frame = json!({
            "type": "stream",
            "data_type": "file_chunk",
            "index": index,
            "data": encoded,
            "size": chunk.len(),
            "progress": (self.sent_bytes * 100 + self.size / 2) / self.size,
            "base64_size": encoded.len(),
        });
        Ok((OneBotResponse::ok(frame), Stage::Transfer(self)))
    }

    fn completion(&self) -> OneBotResponse {
        OneBotResponse::ok(json!({
            "type": "response",
            "data_type": "file_complete",
            "total_chunks": self.sent_chunks,
            "total_bytes": self.sent_bytes,
            "message": "Download completed",
        }))
    }
}

fn unreadable(err: std::io::Error) -> OneBotResponse {
    OneBotResponse::err(1500, format!("media file unreadable: {err}"))
}

fn error_frame(failure: OneBotResponse) -> OneBotResponse {
    OneBotResponse {
        data: json!({ "type": "error", "data_type": "error" }),
        message: format!("Download failed: {}", failure.message),
        ..failure
    }
}

fn encode_frame(frame: &OneBotResponse, echo: Option<&Value>) -> String {
    let mut envelope = json!({
        "status": frame.status,
        "retcode": frame.retcode,
        "data": frame.data,
        "message": frame.message,
        "wording": frame.message,
        "stream": "stream-action",
    });
    if let Some(echo) = echo {
        envelope["echo"] = echo.clone();
    }
    envelope.to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex};

    use control::{ControlFrame, ControlReply, ControlRequest, MediaView};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    use super::*;

    pub(crate) type Requests = Arc<Mutex<Vec<ControlCommand>>>;

    pub(crate) fn engine_with_media(label: &str, content: &[u8]) -> (ControlClient, Requests) {
        let stem = std::env::temp_dir().join(format!("cym_dl_{label}_{}", std::process::id()));
        let media_path = stem.with_extension("bin");
        std::fs::write(&media_path, content).expect("media file");
        let sock = stem.with_extension("sock");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind");
        let media = MediaView {
            native_msg_id: 7,
            element_id: "el".into(),
            file_name: "song.mp3".into(),
            local_path: media_path.to_string_lossy().into_owned(),
            size: content.len() as u64,
            sha256: None,
            md5: None,
        };
        let requests = Requests::default();
        let seen = Arc::clone(&requests);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                let mut reader = BufReader::new(read);
                reader.read_line(&mut line).await.expect("read");
                let req: ControlRequest = serde_json::from_str(line.trim()).expect("request");
                seen.lock().expect("lock").push(req.command);
                let frame = ControlFrame::Reply {
                    id: req.id,
                    reply: ControlReply::Ok(ControlData::Media(Box::new(media.clone()))),
                };
                let reply = format!("{}\n", serde_json::to_string(&frame).expect("json"));
                write.write_all(reply.as_bytes()).await.expect("write");
            }
        });
        (ControlClient::new(&sock), requests)
    }

    async fn collect_frames(
        client: ControlClient,
        kind: DownloadKind,
        params: Value,
    ) -> Vec<Value> {
        download_frames(client, kind, params, Some(json!("e1")))
            .map(|text| serde_json::from_str(&text).expect("frame json"))
            .collect()
            .await
    }

    fn chunk(index: u64, base64: String, size: u64, progress: u64) -> Value {
        json!({
            "type": "stream",
            "data_type": "file_chunk",
            "index": index,
            "base64_size": base64.len(),
            "data": base64,
            "size": size,
            "progress": progress,
        })
    }

    #[tokio::test]
    async fn records_arrive_as_numbered_chunks_between_info_and_completion() {
        let (client, requests) = engine_with_media("frames", &[b'a'; 2500]);
        let params = json!({ "file": "song.amr", "out_format": "mp3", "chunk_size": "1" });
        let frames = collect_frames(client, DownloadKind::Record, params).await;

        let full = format!("{}YQ==", "YWFh".repeat(341));
        let rest = format!("{}YWE=", "YWFh".repeat(150));
        let expected = [
            json!({
                "type": "stream",
                "data_type": "file_info",
                "file_name": "song.mp3",
                "file_size": 2500,
                "chunk_size": 1024,
                "out_format": "mp3",
            }),
            chunk(0, full.clone(), 1024, 41),
            chunk(1, full, 1024, 82),
            chunk(2, rest, 452, 100),
            json!({
                "type": "response",
                "data_type": "file_complete",
                "total_chunks": 3,
                "total_bytes": 2500,
                "message": "Download completed",
            }),
        ];
        let bodies: Vec<Value> = frames.iter().map(|frame| frame["data"].clone()).collect();
        assert_eq!(bodies, expected);
        for frame in &frames {
            assert_eq!(frame["echo"], "e1");
            assert_eq!(frame["stream"], "stream-action");
            assert_eq!(frame["status"], "ok");
        }
        let asked = ControlCommand::GetMediaByFile {
            file_key: "song.amr".into(),
            out_format: Some("mp3".into()),
        };
        assert_eq!(*requests.lock().expect("lock"), [asked]);
    }

    #[tokio::test]
    async fn a_download_without_a_file_fails_in_one_frame() {
        let client = ControlClient::new("/tmp/nonexistent_cym_dl.sock");
        let frames = collect_frames(client, DownloadKind::File, json!({})).await;
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["status"], "failed");
        assert_eq!(frames[0]["retcode"], 1400);
        assert_eq!(frames[0]["data"]["data_type"], "error");
        assert_eq!(frames[0]["echo"], "e1");
    }
}
