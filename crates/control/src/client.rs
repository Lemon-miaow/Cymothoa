use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::timeout;

use crate::actions::{AccountAction, GroupExtAction, MessageAction};
use crate::extra_actions::{ChatToolAction, GroupSettingAction, StreamAction, TransferAction};
use crate::protocol::{
    ControlCommand, ControlData, ControlError, ControlEvent, ControlFrame, ControlReply,
    ControlRequest,
};

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(45);
const FILE_REPLY_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Maximum bytes of one control NDJSON line; leaves room for a 50 MiB file as base64.
pub const MAX_CONTROL_LINE_BYTES: usize = 72 * 1024 * 1024;

/// Streaming subscription handle yielding live and replayed control events.
pub struct ControlEventStream {
    reader: BufReader<UnixStream>,
}

impl ControlEventStream {
    pub async fn next_event(&mut self) -> Result<Option<ControlEvent>, ControlError> {
        let Some(line) = read_bounded_line(&mut self.reader, MAX_CONTROL_LINE_BYTES).await? else {
            return Ok(None);
        };
        let frame: ControlFrame = serde_json::from_str(line.trim())?;
        match frame {
            ControlFrame::Event(ev) => Ok(Some(ev)),
            ControlFrame::Reply { .. } => Err(ControlError::UnexpectedFrame),
        }
    }
}

/// Client for issuing typed commands to the engine control Unix socket.
#[derive(Debug, Clone)]
pub struct ControlClient {
    sock_path: PathBuf,
    timeout: Duration,
}

impl ControlClient {
    pub fn new(sock_path: impl Into<PathBuf>) -> Self {
        Self {
            sock_path: sock_path.into(),
            timeout: DEFAULT_RPC_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn sock_path(&self) -> &Path {
        &self.sock_path
    }

    pub async fn request(&self, command: ControlCommand) -> Result<ControlData, ControlError> {
        let reply_wait = reply_timeout(self.timeout, &command);
        let mut reader = BufReader::new(self.send(command).await?);
        let resp_line = timeout(
            reply_wait,
            read_bounded_line(&mut reader, MAX_CONTROL_LINE_BYTES),
        )
        .await
        .map_err(|_| ControlError::Timeout)??
        .ok_or(ControlError::Disconnected)?;

        let frame: ControlFrame = serde_json::from_str(resp_line.trim())?;
        match frame {
            ControlFrame::Reply {
                reply: ControlReply::Ok(data),
                ..
            } => Ok(data),
            ControlFrame::Reply {
                reply: ControlReply::Err { code, message },
                ..
            } => Err(ControlError::Remote { code, message }),
            ControlFrame::Event(_) => Err(ControlError::UnexpectedFrame),
        }
    }

    pub async fn subscribe_events(
        &self,
        after_onebot_id: Option<i32>,
    ) -> Result<ControlEventStream, ControlError> {
        let command = ControlCommand::SubscribeEvents { after_onebot_id };
        Ok(ControlEventStream {
            reader: BufReader::new(self.send(command).await?),
        })
    }

    async fn send(&self, command: ControlCommand) -> Result<UnixStream, ControlError> {
        let line = encode_request(command)?;
        let stream = timeout(self.timeout, deliver(&self.sock_path, &line))
            .await
            .map_err(|_| ControlError::Timeout)??;
        Ok(stream)
    }
}

fn encode_request(command: ControlCommand) -> Result<String, ControlError> {
    let mut line = serde_json::to_string(&ControlRequest { id: 1, command })?;
    if line.len() > MAX_CONTROL_LINE_BYTES {
        return Err(ControlError::LineTooLong(line.len()));
    }
    line.push('\n');
    Ok(line)
}

async fn deliver(sock_path: &Path, line: &str) -> std::io::Result<UnixStream> {
    let mut stream = UnixStream::connect(sock_path).await?;
    stream.write_all(line.as_bytes()).await?;
    stream.flush().await?;
    Ok(stream)
}

// Commands that move whole files wait on queue position and transfer size, which the engine bounds.
fn reply_timeout(default: Duration, command: &ControlCommand) -> Duration {
    match command {
        ControlCommand::SendMessage { .. }
        | ControlCommand::SendForwardMessage { .. }
        | ControlCommand::UploadFile { .. }
        | ControlCommand::GetMedia { .. }
        | ControlCommand::GetMediaByFile { .. }
        | ControlCommand::MessageExt(MessageAction::OcrImage { .. })
        | ControlCommand::Account(AccountAction::SetSelfAvatar { .. })
        | ControlCommand::GroupExt(GroupExtAction::SendNotice { image: Some(_), .. })
        | ControlCommand::GroupSetting(GroupSettingAction::SetPortrait { .. })
        | ControlCommand::ChatTool(ChatToolAction::AddCustomFace { .. })
        | ControlCommand::Stream(StreamAction::Complete { .. })
        | ControlCommand::Transfer(
            TransferAction::CreateFlashTask { .. }
            | TransferAction::SendOnlineFile { .. }
            | TransferAction::SendOnlineFolder { .. },
        ) => FILE_REPLY_TIMEOUT.max(default),
        _ => default,
    }
}

/// Reads one newline-delimited UTF-8 line while enforcing a hard byte cap.
pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, ControlError> {
    let mut buf = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return finish_bounded_line(buf, LineEnd::Eof);
        }
        if let Some(nl) = chunk.iter().position(|&b| b == b'\n') {
            if buf.len() + nl > max_bytes {
                return Err(ControlError::LineTooLong(buf.len() + nl));
            }
            buf.extend_from_slice(&chunk[..nl]);
            reader.consume(nl + 1);
            return finish_bounded_line(buf, LineEnd::Newline);
        }
        if buf.len() + chunk.len() > max_bytes {
            return Err(ControlError::LineTooLong(buf.len() + chunk.len()));
        }
        let len = chunk.len();
        buf.extend_from_slice(chunk);
        reader.consume(len);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineEnd {
    Newline,
    Eof,
}

fn finish_bounded_line(mut buf: Vec<u8>, end: LineEnd) -> Result<Option<String>, ControlError> {
    if buf.is_empty() && end == LineEnd::Eof {
        return Ok(None);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    let text = String::from_utf8(buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ConversationId, OutSegment};

    fn base64_image(file_bytes: usize) -> ControlCommand {
        let encoded = "A".repeat(file_bytes.div_ceil(3) * 4);
        ControlCommand::SendMessage {
            conversation: ConversationId::Group { group_id: 1 },
            segments: vec![OutSegment::Image {
                path_or_url: format!("base64://{encoded}"),
                summary: None,
                sub_type: None,
            }],
            temp_group_id: None,
        }
    }

    #[tokio::test]
    async fn oversized_requests_fail_before_the_socket_is_touched() {
        let client = ControlClient::new("/tmp/nonexistent_cym_client.sock");
        let fits = client.request(base64_image(50 * 1024 * 1024)).await;
        assert!(matches!(fits, Err(ControlError::Io(_))));
        let oversized = client.request(base64_image(55 * 1024 * 1024)).await;
        assert!(matches!(oversized, Err(ControlError::LineTooLong(_))));
    }

    #[test]
    fn commands_that_stage_files_outwait_a_plain_rpc() {
        let plain = Duration::from_secs(45);
        let source = || "https://example.com/a.png".to_owned();
        let notice = |image| {
            ControlCommand::GroupExt(GroupExtAction::SendNotice {
                group_id: 1,
                content: "hi".into(),
                image,
                pinned: false,
                confirm_required: true,
            })
        };
        for command in [
            notice(Some(source())),
            ControlCommand::Account(AccountAction::SetSelfAvatar {
                path_or_url: source(),
            }),
            ControlCommand::GroupSetting(GroupSettingAction::SetPortrait {
                group_id: 1,
                file: source(),
            }),
            ControlCommand::Transfer(TransferAction::CreateFlashTask {
                files: vec![source()],
                name: String::new(),
                thumb: None,
                validity_secs: 60,
            }),
            ControlCommand::Stream(StreamAction::Complete {
                stream_id: "s1".into(),
            }),
        ] {
            assert!(reply_timeout(plain, &command) > plain, "{command:?}");
        }
        assert_eq!(reply_timeout(plain, &notice(None)), plain);
    }
}
