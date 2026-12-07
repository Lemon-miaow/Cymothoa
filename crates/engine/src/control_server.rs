use std::fs::{self, Permissions};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use control::{
    ControlCommand, ControlEvent, ControlFrame, ControlReply, ControlRequest,
    MAX_CONTROL_LINE_BYTES, MessageOrder, read_bounded_line,
};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::sleep;

use crate::error::EngineError;
use crate::store::EngineStore;

const EVENT_BROADCAST_CAP: usize = 256;
const CMD_CHANNEL_CAP: usize = 128;
const REPLAY_BATCH_SIZE: usize = 200;

pub struct IncomingCommand {
    pub command: ControlCommand,
    pub reply_tx: oneshot::Sender<ControlReply>,
}

/// Multi-client Unix socket server exposing engine commands and event streams.
pub struct ControlServer {
    listener: UnixListener,
    sock_path: PathBuf,
    store: Arc<EngineStore>,
    cmd_tx: mpsc::Sender<IncomingCommand>,
    event_tx: broadcast::Sender<ControlEvent>,
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.sock_path);
    }
}

impl ControlServer {
    pub fn bind(
        sock_path: impl Into<PathBuf>,
        store: Arc<EngineStore>,
    ) -> Result<
        (
            Self,
            mpsc::Receiver<IncomingCommand>,
            broadcast::Sender<ControlEvent>,
        ),
        EngineError,
    > {
        let sock_path = sock_path.into();
        remove_stale_socket(&sock_path)?;
        let listener = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, Permissions::from_mode(0o600))?;

        let (cmd_tx, cmd_rx) = mpsc::channel(CMD_CHANNEL_CAP);
        let (event_tx, _) = broadcast::channel(EVENT_BROADCAST_CAP);
        let server = Self {
            listener,
            sock_path,
            store,
            cmd_tx,
            event_tx: event_tx.clone(),
        };
        Ok((server, cmd_rx, event_tx))
    }

    pub async fn run(self) -> Result<(), EngineError> {
        loop {
            let stream = match self.listener.accept().await {
                Ok((stream, _)) => stream,
                Err(_) => {
                    sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let store = Arc::clone(&self.store);
            let cmd_tx = self.cmd_tx.clone();
            let event_tx = self.event_tx.clone();
            tokio::spawn(handle_client(stream, store, cmd_tx, event_tx));
        }
    }
}

fn remove_stale_socket(path: &Path) -> Result<(), EngineError> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.file_type().is_socket() {
        fs::remove_file(path)?;
    }
    Ok(())
}

async fn handle_client(
    stream: UnixStream,
    store: Arc<EngineStore>,
    cmd_tx: mpsc::Sender<IncomingCommand>,
    event_tx: broadcast::Sender<ControlEvent>,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    while let Ok(Some(line)) = read_bounded_line(&mut reader, MAX_CONTROL_LINE_BYTES).await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<ControlRequest>(line.trim()) else {
            return;
        };

        if let ControlCommand::SubscribeEvents { after_onebot_id } = req.command {
            let _ = stream_events(&mut write_half, &store, &event_tx, after_onebot_id).await;
            return;
        }

        let reply = dispatch_command(&cmd_tx, req.command).await;
        if write_frame(&mut write_half, &ControlFrame::Reply { id: req.id, reply })
            .await
            .is_err()
        {
            return;
        }
    }
}

async fn dispatch_command(
    cmd_tx: &mpsc::Sender<IncomingCommand>,
    command: ControlCommand,
) -> ControlReply {
    let (reply_tx, reply_rx) = oneshot::channel();
    if cmd_tx
        .send(IncomingCommand { command, reply_tx })
        .await
        .is_err()
    {
        return ControlReply::Err {
            code: control::ErrorCode::Internal,
            message: "engine shut down".into(),
        };
    }
    reply_rx.await.unwrap_or(ControlReply::Err {
        code: control::ErrorCode::Internal,
        message: "engine dropped reply".into(),
    })
}

async fn stream_events(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    store: &EngineStore,
    event_tx: &broadcast::Sender<ControlEvent>,
    after_onebot_id: Option<i32>,
) -> Result<(), EngineError> {
    let mut rx = event_tx.subscribe();
    let mut last_sent_id = after_onebot_id.unwrap_or(0);

    if after_onebot_id.is_some() {
        last_sent_id = replay_missed(writer, store, last_sent_id).await?;
    }

    loop {
        match rx.recv().await {
            Ok(ControlEvent::Message(msg)) if msg.onebot_id <= last_sent_id => continue,
            Ok(ControlEvent::Message(msg)) => {
                last_sent_id = msg.onebot_id;
                write_frame(writer, &ControlFrame::Event(ControlEvent::Message(msg))).await?;
            }
            Ok(ev) => write_frame(writer, &ControlFrame::Event(ev)).await?,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                last_sent_id = replay_missed(writer, store, last_sent_id).await?;
            }
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
        }
    }
}

async fn replay_missed(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    store: &EngineStore,
    mut cursor: i32,
) -> Result<i32, EngineError> {
    loop {
        let batch = store.messages().list(
            None,
            Some(cursor),
            None,
            MessageOrder::Forward,
            REPLAY_BATCH_SIZE,
        )?;
        if batch.is_empty() {
            return Ok(cursor);
        }
        for msg in &batch {
            cursor = cursor.max(msg.onebot_id);
            write_frame(
                writer,
                &ControlFrame::Event(ControlEvent::Message(msg.clone())),
            )
            .await?;
        }
        if batch.len() < REPLAY_BATCH_SIZE {
            return Ok(cursor);
        }
    }
}

async fn write_frame(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    frame: &ControlFrame,
) -> Result<(), EngineError> {
    let mut line = serde_json::to_string(frame)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}
