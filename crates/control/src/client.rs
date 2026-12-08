use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::timeout;

use crate::protocol::{
    ControlCommand, ControlData, ControlError, ControlEvent, ControlFrame, ControlReply,
    ControlRequest,
};

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(45);
const SEND_REPLY_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Maximum allowed bytes for a single control NDJSON line.
pub const MAX_CONTROL_LINE_BYTES: usize = 4 * 1024 * 1024;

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
        let mut stream = timeout(self.timeout, UnixStream::connect(&self.sock_path))
            .await
            .map_err(|_| ControlError::Timeout)??;

        let reply_wait = reply_timeout(self.timeout, &command);
        let req = ControlRequest { id: 1, command };
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');
        stream.write_all(line.as_bytes()).await?;
        stream.flush().await?;

        let mut reader = BufReader::new(stream);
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
        let mut stream = timeout(self.timeout, UnixStream::connect(&self.sock_path))
            .await
            .map_err(|_| ControlError::Timeout)??;
        let req = ControlRequest {
            id: 1,
            command: ControlCommand::SubscribeEvents { after_onebot_id },
        };
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');
        stream.write_all(line.as_bytes()).await?;
        stream.flush().await?;
        Ok(ControlEventStream {
            reader: BufReader::new(stream),
        })
    }
}

// The engine bounds send waits by queue position and upload size.
fn reply_timeout(default: Duration, command: &ControlCommand) -> Duration {
    match command {
        ControlCommand::SendMessage { .. }
        | ControlCommand::SendForwardMessage { .. }
        | ControlCommand::UploadFile { .. } => SEND_REPLY_TIMEOUT.max(default),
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
