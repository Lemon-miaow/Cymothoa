use std::collections::BTreeSet;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use control::{
    ControlCommand, ControlError, ControlEvent, ControlFrame, ControlReply, ControlRequest,
    ErrorCode, MAX_CONTROL_LINE_BYTES, read_bounded_line,
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::{sleep, timeout};

use crate::error::EngineError;
use crate::store::EngineStore;

const EVENT_BROADCAST_CAP: usize = 256;
const CMD_CHANNEL_CAP: usize = 128;
const REPLAY_BATCH_SIZE: usize = 200;
/// Exceeds `EVENT_BROADCAST_CAP`, so an id outlives its own event still waiting in the channel.
const DELIVERED_WINDOW: usize = 1024;
const LONG_LINE_DRAIN: Duration = Duration::from_secs(10);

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

    loop {
        let line = match read_bounded_line(&mut reader, MAX_CONTROL_LINE_BYTES).await {
            Ok(Some(line)) => line,
            Err(ControlError::LineTooLong(_)) => {
                refuse_long_request(&mut reader, &mut write_half).await;
                return;
            }
            Ok(None) | Err(_) => return,
        };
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

/// Reads the line to its end first, because the client reads a reply only after its write ends.
async fn refuse_long_request(
    reader: &mut (impl AsyncBufRead + Unpin),
    writer: &mut OwnedWriteHalf,
) {
    let _ = timeout(LONG_LINE_DRAIN, skip_line(reader)).await;
    // The request id sits inside the unread line.
    let refusal = limit_exceeded(0, "request exceeds the control line limit");
    let _ = write_frame(writer, &refusal).await;
}

async fn skip_line(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<()> {
    loop {
        let chunk = reader.fill_buf().await?;
        let (len, newline) = (chunk.len(), chunk.iter().position(|&b| b == b'\n'));
        reader.consume(newline.map_or(len, |at| at + 1));
        if newline.is_some() || len == 0 {
            return Ok(());
        }
    }
}

fn limit_exceeded(id: u64, message: &str) -> ControlFrame {
    ControlFrame::Reply {
        id,
        reply: ControlReply::Err {
            code: ErrorCode::LimitExceeded,
            message: message.into(),
        },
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
            code: ErrorCode::Internal,
            message: "engine shut down".into(),
        };
    }
    reply_rx.await.unwrap_or(ControlReply::Err {
        code: ErrorCode::Internal,
        message: "engine dropped reply".into(),
    })
}

/// Message ids sent to one subscriber; `recent` holds every sent id above `floor`.
struct Delivered {
    floor: i32,
    recent: BTreeSet<i32>,
}

impl Delivered {
    fn after(floor: i32) -> Self {
        Self {
            floor,
            recent: BTreeSet::new(),
        }
    }

    /// False for an id already sent; one at or below the floor is a stored message announced late.
    fn claim(&mut self, onebot_id: i32) -> bool {
        if onebot_id <= self.floor {
            return true;
        }
        let unsent = self.recent.insert(onebot_id);
        if self.recent.len() > DELIVERED_WINDOW
            && let Some(oldest) = self.recent.pop_first()
        {
            self.floor = oldest;
        }
        unsent
    }
}

async fn stream_events(
    writer: &mut OwnedWriteHalf,
    store: &EngineStore,
    event_tx: &broadcast::Sender<ControlEvent>,
    after_onebot_id: Option<i32>,
) -> Result<(), EngineError> {
    // Subscribing before the store is read leaves no gap between replay and live events.
    let mut rx = event_tx.subscribe();
    let floor = match after_onebot_id {
        Some(id) => id,
        None => store.announced().last_id()?,
    };
    let mut delivered = Delivered::after(floor);
    replay_missed(writer, store, &mut delivered).await?;

    loop {
        let event = match rx.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                replay_missed(writer, store, &mut delivered).await?;
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => return Ok(()),
        };
        if let ControlEvent::Message(msg) = &event
            && !delivered.claim(msg.onebot_id)
        {
            continue;
        }
        write_frame(writer, &ControlFrame::Event(event)).await?;
    }
}

async fn replay_missed(
    writer: &mut OwnedWriteHalf,
    store: &EngineStore,
    delivered: &mut Delivered,
) -> Result<(), EngineError> {
    let mut cursor = delivered.floor;
    while let Some(page) = store.announced().page_after(cursor, REPLAY_BATCH_SIZE)? {
        for msg in page.messages {
            if delivered.claim(msg.onebot_id) {
                write_frame(writer, &ControlFrame::Event(ControlEvent::Message(msg))).await?;
            }
        }
        cursor = page.scanned_to;
    }
    Ok(())
}

async fn write_frame(writer: &mut OwnedWriteHalf, frame: &ControlFrame) -> Result<(), EngineError> {
    let Some(line) = encode_line(frame, MAX_CONTROL_LINE_BYTES)? else {
        return Ok(());
    };
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

/// `None` drops an oversized event; a subscriber failing on it would replay it forever.
fn encode_line(frame: &ControlFrame, max_bytes: usize) -> Result<Option<String>, EngineError> {
    let mut line = serde_json::to_string(frame)?;
    if line.len() > max_bytes {
        let id = match frame {
            ControlFrame::Reply { id, .. } => *id,
            ControlFrame::Event(_) => return Ok(None),
        };
        let refusal = limit_exceeded(id, "reply exceeds the control line limit");
        line = serde_json::to_string(&refusal)?;
    }
    line.push('\n');
    Ok(Some(line))
}

#[cfg(test)]
mod tests {
    use control::{ControlClient, ControlData, ControlEventStream};
    use tokio::io::AsyncReadExt;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::media::tests::split_dirs;
    use crate::store::tests::group_message;

    struct Fixture {
        base: PathBuf,
        store: Arc<EngineStore>,
        event_tx: broadcast::Sender<ControlEvent>,
        server: JoinHandle<Result<(), EngineError>>,
        _commands: mpsc::Receiver<IncomingCommand>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.abort();
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn serve(label: &str) -> Fixture {
        let (base, _cfg) = split_dirs(label);
        let store = Arc::new(EngineStore::open(&base.join("engine.redb")).expect("open"));
        let (server, commands, event_tx) =
            ControlServer::bind(base.join("c.sock"), Arc::clone(&store)).expect("bind");
        Fixture {
            base,
            store,
            event_tx,
            server: tokio::spawn(server.run()),
            _commands: commands,
        }
    }

    impl Fixture {
        fn announce(&self, native_msg_id: u64) {
            let msg = group_message(native_msg_id, vec![]);
            let (view, first) = self.store.messages().save_live(&msg).expect("save");
            assert!(first);
            let _ = self.event_tx.send(ControlEvent::Message(view));
        }

        async fn subscribe(&self, after: Option<i32>) -> ControlEventStream {
            let client = ControlClient::new(self.base.join("c.sock"));
            let events = client.subscribe_events(after).await.expect("subscribe");
            while self.event_tx.receiver_count() == 0 {
                tokio::task::yield_now().await;
            }
            events
        }
    }

    async fn next_native_id(events: &mut ControlEventStream) -> u64 {
        let next = timeout(Duration::from_secs(5), events.next_event()).await;
        match next.expect("event in time").expect("frame") {
            Some(ControlEvent::Message(msg)) => msg.native_msg_id,
            other => panic!("expected a message: {other:?}"),
        }
    }

    #[tokio::test]
    async fn late_and_out_of_order_announcements_arrive_exactly_once() {
        let fx = serve("ctl_order");
        let quiet = |native| fx.store.messages().save(&group_message(native, vec![]));
        fx.announce(1);
        quiet(2).expect("quiet");
        fx.announce(3);
        let mut events = fx.subscribe(Some(0)).await;
        assert_eq!(next_native_id(&mut events).await, 1);
        assert_eq!(next_native_id(&mut events).await, 3);

        let save = |native| {
            fx.store
                .messages()
                .save_live(&group_message(native, vec![]))
        };
        let (lower, higher) = (save(4).expect("lower").0, save(5).expect("higher").0);
        for view in [higher.clone(), lower, higher] {
            let _ = fx.event_tx.send(ControlEvent::Message(view));
        }
        fx.announce(2);
        fx.announce(6);
        let mut arrived = Vec::new();
        for _ in 0..4 {
            arrived.push(next_native_id(&mut events).await);
        }
        arrived.sort_unstable();
        assert_eq!(arrived, [2, 4, 5, 6]);
    }

    #[test]
    fn delivered_ids_stay_bounded_and_keep_the_newest() {
        let mut delivered = Delivered::after(10);
        for id in 11..=5000 {
            assert!(delivered.claim(id));
        }
        assert!(!delivered.claim(4900));
        assert!(delivered.claim(7));
        assert!(delivered.recent.len() < 2000);
    }

    #[test]
    fn oversized_reply_becomes_an_error_and_oversized_event_is_dropped() {
        let json = |line: Option<String>| -> ControlFrame {
            serde_json::from_str(&line.expect("a line")).expect("frame")
        };
        let reply = ControlFrame::Reply {
            id: 9,
            reply: ControlReply::Ok(ControlData::Json {
                value: "x".repeat(500).into(),
            }),
        };
        assert_eq!(json(encode_line(&reply, 1000).expect("fits")), reply);
        let refused = json(encode_line(&reply, 300).expect("refused"));
        assert!(matches!(
            refused,
            ControlFrame::Reply {
                id: 9,
                reply: ControlReply::Err {
                    code: ErrorCode::LimitExceeded,
                    ..
                }
            }
        ));
        let event = ControlFrame::Event(ControlEvent::Recall {
            onebot_id: 1,
            native_msg_id: 2,
            conversation: control::ConversationId::Group { group_id: 3 },
        });
        assert_eq!(encode_line(&event, 10).expect("dropped"), None);
    }

    #[tokio::test]
    async fn long_request_is_read_to_its_end_and_refused() {
        let (client, server) = UnixStream::pair().expect("pair");
        let (read_half, mut write_half) = server.into_split();
        let mut reader = BufReader::new(read_half);
        let (mut replies, mut requests) = client.into_split();
        let sender = async move {
            let line = [vec![b'x'; 4 * 1024 * 1024], b"\n".to_vec()].concat();
            requests.write_all(&line).await
        };
        let (sent, ()) = tokio::join!(sender, refuse_long_request(&mut reader, &mut write_half));
        sent.expect("the whole line is accepted");
        drop((reader, write_half));
        let mut reply = String::new();
        replies.read_to_string(&mut reply).await.expect("reply");
        let frame: ControlFrame = serde_json::from_str(&reply).expect("frame");
        assert!(matches!(
            frame,
            ControlFrame::Reply {
                reply: ControlReply::Err {
                    code: ErrorCode::LimitExceeded,
                    ..
                },
                ..
            }
        ));
    }
}
