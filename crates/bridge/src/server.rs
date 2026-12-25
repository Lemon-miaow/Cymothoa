use std::collections::HashMap;
use std::fs::{self, Permissions};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::BRIDGE_JS;
use crate::protocol::{
    BOOTSTRAP_REQUEST_BYTE, BridgeError, BridgeEvent, BridgeFrame, MAX_LINE_BYTES, RpcCall,
    RpcReply, SESSION_FIRST_BYTE, encode_bootstrap_frame,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);
const EVENT_CHANNEL_CAP: usize = 256;
const CALL_CHANNEL_CAP: usize = 128;
const WRITE_CHANNEL_CAP: usize = 256;
const PRUNE_PENDING_THRESHOLD: usize = 64;

struct PendingCall {
    call: RpcCall,
    reply_tx: oneshot::Sender<RpcReply>,
}

enum SessionMsg {
    Frame(u64, BridgeFrame),
    Closed(u64),
}

struct ActiveSession {
    write_tx: mpsc::Sender<String>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
}

impl ActiveSession {
    fn shutdown(self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

/// Clone-friendly handle for issuing RPCs to the active host session.
#[derive(Clone)]
pub struct BridgeHandle {
    call_tx: mpsc::Sender<PendingCall>,
    remote_files: bool,
}

impl BridgeHandle {
    /// Marks a bridge that sees its own filesystem, so files cross through `ReadFile`/`WriteFile`.
    #[must_use]
    pub fn with_remote_files(self) -> Self {
        Self {
            remote_files: true,
            ..self
        }
    }

    pub fn remote_files(&self) -> bool {
        self.remote_files
    }

    pub async fn call(&self, call: RpcCall, limit: Duration) -> Result<Value, BridgeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.call_tx
            .send(PendingCall { call, reply_tx })
            .await
            .map_err(|_| BridgeError::Disconnected)?;

        let reply = timeout(limit, reply_rx)
            .await
            .map_err(|_| BridgeError::Timeout)?
            .map_err(|_| BridgeError::Disconnected)?;

        match reply {
            RpcReply::Ok { data } => Ok(data),
            RpcReply::Err { message } => Err(BridgeError::RpcFailed(message)),
            RpcReply::Unsupported { message } => Err(BridgeError::Unsupported(message)),
        }
    }
}

/// File mode applied to the bound bridge socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SocketAccess {
    #[default]
    OwnerOnly,
    AnyLocalUser,
}

impl SocketAccess {
    const fn mode(self) -> u32 {
        match self {
            Self::OwnerOnly => 0o600,
            Self::AnyLocalUser => 0o666,
        }
    }
}

/// Multiplexed Unix socket server handling bootstrap delivery and NDJSON sessions.
pub struct BridgeServer {
    listener: UnixListener,
    sock_path: PathBuf,
    script_frame: Arc<Vec<u8>>,
    event_tx: mpsc::Sender<BridgeEvent>,
    call_rx: mpsc::Receiver<PendingCall>,
}

impl Drop for BridgeServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.sock_path);
    }
}

impl BridgeServer {
    pub fn bind(
        sock_path: impl Into<PathBuf>,
    ) -> Result<(Self, BridgeHandle, mpsc::Receiver<BridgeEvent>), BridgeError> {
        Self::bind_with_payload(sock_path, BRIDGE_JS.as_bytes(), SocketAccess::OwnerOnly)
    }

    pub fn bind_with_payload(
        sock_path: impl Into<PathBuf>,
        payload: &[u8],
        access: SocketAccess,
    ) -> Result<(Self, BridgeHandle, mpsc::Receiver<BridgeEvent>), BridgeError> {
        let sock_path = sock_path.into();
        let script_frame = Arc::new(encode_bootstrap_frame(payload)?);
        prepare_socket_path(&sock_path)?;

        let listener = UnixListener::bind(&sock_path)?;
        fs::set_permissions(&sock_path, Permissions::from_mode(access.mode()))?;

        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAP);
        let (call_tx, call_rx) = mpsc::channel(CALL_CHANNEL_CAP);
        let server = Self {
            listener,
            sock_path,
            script_frame,
            event_tx,
            call_rx,
        };
        let handle = BridgeHandle {
            call_tx,
            remote_files: false,
        };
        Ok((server, handle, event_rx))
    }

    pub async fn run(mut self) -> Result<(), BridgeError> {
        let (session_tx, mut session_rx) = mpsc::channel::<UnixStream>(8);
        let (msg_tx, mut msg_rx) = mpsc::channel::<SessionMsg>(EVENT_CHANNEL_CAP);
        let mut state = SessionState::new();

        loop {
            tokio::select! {
                stream = next_connection(&self.listener) => {
                    let frame = Arc::clone(&self.script_frame);
                    let tx = session_tx.clone();
                    tokio::spawn(classify_connection(stream, frame, tx));
                }
                Some(stream) = session_rx.recv() => {
                    state.install_session(stream, &msg_tx);
                }
                Some(msg) = msg_rx.recv() => {
                    state.handle_session_msg(msg, &self.event_tx).await;
                }
                maybe_call = self.call_rx.recv() => {
                    let Some(req) = maybe_call else { break };
                    state.dispatch_call(req);
                }
            }
        }
        state.clear_session();
        Ok(())
    }
}

struct SessionState {
    active: Option<ActiveSession>,
    pending: HashMap<u64, oneshot::Sender<RpcReply>>,
    next_call_id: u64,
    session_gen: u64,
}

impl SessionState {
    fn new() -> Self {
        Self {
            active: None,
            pending: HashMap::new(),
            next_call_id: 1,
            session_gen: 0,
        }
    }

    fn clear_session(&mut self) {
        if let Some(prev) = self.active.take() {
            prev.shutdown();
        }
        self.pending.clear();
    }

    fn install_session(&mut self, stream: UnixStream, msg_tx: &mpsc::Sender<SessionMsg>) {
        self.clear_session();
        self.session_gen += 1;
        let generation = self.session_gen;

        let (read_half, write_half) = stream.into_split();
        let (write_tx, write_rx) = mpsc::channel::<String>(WRITE_CHANNEL_CAP);
        let reader_task = tokio::spawn(read_session_loop(generation, read_half, msg_tx.clone()));
        let writer_task = tokio::spawn(write_session_loop(write_half, write_rx));
        self.active = Some(ActiveSession {
            write_tx,
            reader_task,
            writer_task,
        });
    }

    fn dispatch_call(&mut self, req: PendingCall) {
        let Some(active) = &self.active else {
            return;
        };
        if self.pending.len() >= PRUNE_PENDING_THRESHOLD {
            self.pending.retain(|_, tx| !tx.is_closed());
        }

        let id = self.next_call_id;
        self.next_call_id += 1;
        let frame = BridgeFrame::Call { id, call: req.call };
        let Ok(mut line) = serde_json::to_string(&frame) else {
            return;
        };
        if line.len() > MAX_LINE_BYTES {
            let message = "call exceeds the bridge frame limit".to_string();
            let _ = req.reply_tx.send(RpcReply::Err { message });
            return;
        }
        line.push('\n');

        if active.write_tx.try_send(line).is_ok() {
            self.pending.insert(id, req.reply_tx);
        }
    }

    async fn handle_session_msg(&mut self, msg: SessionMsg, event_tx: &mpsc::Sender<BridgeEvent>) {
        match msg {
            SessionMsg::Frame(generation, frame) if generation == self.session_gen => {
                self.route_frame(frame, event_tx).await;
            }
            SessionMsg::Closed(generation) if generation == self.session_gen => {
                self.clear_session();
                let _ = event_tx.send(BridgeEvent::Disconnected).await;
            }
            SessionMsg::Frame(_, _) | SessionMsg::Closed(_) => {}
        }
    }

    async fn route_frame(&mut self, frame: BridgeFrame, event_tx: &mpsc::Sender<BridgeEvent>) {
        match frame {
            BridgeFrame::Event(event) => {
                let _ = event_tx.send(event).await;
            }
            BridgeFrame::Reply { id, reply } => {
                if let Some(tx) = self.pending.remove(&id) {
                    let _ = tx.send(reply);
                }
            }
            BridgeFrame::Call { .. } => {}
        }
    }
}

fn prepare_socket_path(path: &Path) -> Result<(), BridgeError> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.file_type().is_socket() {
        fs::remove_file(path)?;
    }
    Ok(())
}

async fn next_connection(listener: &UnixListener) -> UnixStream {
    loop {
        if let Ok((stream, _)) = listener.accept().await {
            return stream;
        }
        sleep(ACCEPT_RETRY_DELAY).await;
    }
}

async fn classify_connection(
    mut stream: UnixStream,
    script_frame: Arc<Vec<u8>>,
    session_tx: mpsc::Sender<UnixStream>,
) {
    let mut first = [0u8; 1];
    let Ok(Ok(1)) = timeout(HANDSHAKE_TIMEOUT, stream.read(&mut first)).await else {
        return;
    };

    match first[0] {
        BOOTSTRAP_REQUEST_BYTE => {
            if stream.write_all(&script_frame).await.is_ok() {
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
            }
        }
        SESSION_FIRST_BYTE => {
            let _ = session_tx.send(stream).await;
        }
        _ => {}
    }
}

enum InboundLine {
    Complete(Vec<u8>),
    Oversized,
    Eof,
}

/// Reads through the next newline, buffering at most `max_bytes` even while skipping an oversized line.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    first_byte: Option<u8>,
    max_bytes: usize,
) -> std::io::Result<InboundLine> {
    let mut line: Vec<u8> = first_byte.into_iter().collect();
    let mut oversized = false;

    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(InboundLine::Eof);
        }

        let newline = chunk.iter().position(|&b| b == b'\n');
        let body = &chunk[..newline.unwrap_or(chunk.len())];
        oversized |= line.len() + body.len() > max_bytes;
        if !oversized {
            line.extend_from_slice(body);
        }
        let consumed = body.len() + usize::from(newline.is_some());
        reader.consume(consumed);

        match newline {
            Some(_) if oversized => return Ok(InboundLine::Oversized),
            Some(_) => return Ok(InboundLine::Complete(line)),
            None => {}
        }
    }
}

async fn read_session_loop(
    generation: u64,
    read_half: OwnedReadHalf,
    msg_tx: mpsc::Sender<SessionMsg>,
) {
    let mut reader = BufReader::new(read_half);
    let mut first = Some(SESSION_FIRST_BYTE);

    loop {
        let line = match read_bounded_line(&mut reader, first.take(), MAX_LINE_BYTES).await {
            Ok(InboundLine::Complete(line)) => line,
            Ok(InboundLine::Oversized) => continue,
            Ok(InboundLine::Eof) | Err(_) => break,
        };
        let Ok(frame) = serde_json::from_slice::<BridgeFrame>(&line) else {
            continue;
        };
        let routed = msg_tx.send(SessionMsg::Frame(generation, frame)).await;
        if routed.is_err() {
            return;
        }
    }

    let _ = msg_tx.send(SessionMsg::Closed(generation)).await;
}

async fn write_session_loop(mut write_half: OwnedWriteHalf, mut rx: mpsc::Receiver<String>) {
    while let Some(line) = rx.recv().await {
        if write_half.write_all(line.as_bytes()).await.is_err() {
            break;
        }
        if write_half.flush().await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;

    use super::*;

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(1);

    fn temp_sock_path(label: &str) -> PathBuf {
        let n = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("cym_m0_{label}_{}_{n}.sock", std::process::id()))
    }

    async fn read_frame(reader: &mut BufReader<OwnedReadHalf>) -> BridgeFrame {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.expect("read call line");
        assert!(n > 0, "expected non-empty frame");
        serde_json::from_str(line.trim()).expect("valid bridge frame")
    }

    async fn write_events(writer: &mut OwnedWriteHalf, events: impl Iterator<Item = BridgeEvent>) {
        for event in events {
            write_frame(writer, &BridgeFrame::Event(event)).await;
        }
    }

    async fn write_frame(writer: &mut OwnedWriteHalf, frame: &BridgeFrame) {
        let mut line = serde_json::to_string(frame).expect("serialize frame");
        line.push('\n');
        writer
            .write_all(line.as_bytes())
            .await
            .expect("write frame");
        writer.flush().await.expect("flush frame");
    }

    async fn connect_hello(
        sock: &Path,
        events: &mut mpsc::Receiver<BridgeEvent>,
    ) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
        let client = UnixStream::connect(sock).await.expect("connect");
        let (r, mut w) = client.into_split();
        write_frame(
            &mut w,
            &BridgeFrame::Event(BridgeEvent::Hello { protocol: 1 }),
        )
        .await;
        assert_eq!(
            events.recv().await,
            Some(BridgeEvent::Hello { protocol: 1 })
        );
        (BufReader::new(r), w)
    }

    async fn reply_ok(writer: &mut OwnedWriteHalf, id: u64, data: Value) {
        let frame = BridgeFrame::Reply {
            id,
            reply: RpcReply::Ok { data },
        };
        write_frame(writer, &frame).await;
    }

    #[tokio::test]
    async fn bootstrap_byte_delivers_length_prefixed_script() {
        let sock = temp_sock_path("boot");
        let script = "(() => 'ok')";
        let (server, _handle, _events) =
            BridgeServer::bind_with_payload(&sock, script.as_bytes(), SocketAccess::OwnerOnly)
                .expect("bind server");
        let task = tokio::spawn(server.run());

        let mut client = UnixStream::connect(&sock).await.expect("connect");
        client
            .write_all(&[BOOTSTRAP_REQUEST_BYTE])
            .await
            .expect("send B");

        let mut len_buf = [0u8; 4];
        client.read_exact(&mut len_buf).await.expect("read len");
        let len = u32::from_le_bytes(len_buf) as usize;
        assert_eq!(len, script.len());

        let mut payload = vec![0u8; len];
        client.read_exact(&mut payload).await.expect("read script");
        assert_eq!(payload, script.as_bytes());
        task.abort();
    }

    #[tokio::test]
    async fn socket_mode_follows_requested_access() {
        for (access, expected) in [
            (SocketAccess::OwnerOnly, 0o600),
            (SocketAccess::AnyLocalUser, 0o666),
        ] {
            let sock = temp_sock_path("mode");
            let (_server, _handle, _events) =
                BridgeServer::bind_with_payload(&sock, b"\x64\x65\x78", access).expect("bind");
            let mode = fs::metadata(&sock).expect("stat sock").permissions().mode();
            assert_eq!(mode & 0o777, expected);
        }
    }

    #[tokio::test]
    async fn concurrent_rpcs_match_out_of_order_replies() {
        let sock = temp_sock_path("oo_rpc");
        let (server, handle, mut events) = BridgeServer::bind(&sock).expect("bind server");
        let task = tokio::spawn(server.run());
        let (mut reader, mut w) = connect_hello(&sock, &mut events).await;

        let h1 = handle.clone();
        let h2 = handle.clone();
        let c1 = tokio::spawn(async move {
            h1.call(RpcCall::GetLoginState, Duration::from_secs(2))
                .await
        });
        let c2 =
            tokio::spawn(
                async move { h2.call(RpcCall::GetLoginList, Duration::from_secs(2)).await },
            );

        let (BridgeFrame::Call { id: id1, .. }, BridgeFrame::Call { id: id2, .. }) =
            (read_frame(&mut reader).await, read_frame(&mut reader).await)
        else {
            panic!("expected two Call frames");
        };

        reply_ok(&mut w, id2, json!({"second": true})).await;
        reply_ok(&mut w, id1, json!({"first": true})).await;

        assert_eq!(
            c1.await.expect("join c1").expect("rpc 1"),
            json!({"first": true})
        );
        assert_eq!(
            c2.await.expect("join c2").expect("rpc 2"),
            json!({"second": true})
        );
        task.abort();
    }

    #[tokio::test]
    async fn rpc_timeout_returns_timeout_error() {
        let sock = temp_sock_path("timeout");
        let (server, handle, mut events) = BridgeServer::bind(&sock).expect("bind server");
        let task = tokio::spawn(server.run());
        let (_reader, _w) = connect_hello(&sock, &mut events).await;

        let err = handle
            .call(RpcCall::RefreshQr, Duration::from_millis(80))
            .await
            .expect_err("unanswered RPC must time out");
        assert!(matches!(err, BridgeError::Timeout));
        task.abort();
    }

    #[tokio::test]
    async fn malformed_frame_is_dropped_without_closing_session() {
        let sock = temp_sock_path("malformed");
        let (server, handle, mut events) = BridgeServer::bind(&sock).expect("bind server");
        let task = tokio::spawn(server.run());
        let (mut reader, mut w) = connect_hello(&sock, &mut events).await;
        let junk = b"not json\n{\"kind\":\"event\",\"event\":\"no_such_event\"}\n";
        w.write_all(junk).await.expect("write junk");
        tokio::time::sleep(Duration::from_millis(50)).await;

        let call = tokio::spawn(async move {
            handle
                .call(RpcCall::GetLoginState, Duration::from_secs(2))
                .await
        });
        let BridgeFrame::Call { id, .. } = read_frame(&mut reader).await else {
            panic!("expected a Call frame");
        };
        reply_ok(&mut w, id, json!({"alive": true})).await;
        let reply = call.await.expect("join").expect("session survives junk");
        assert_eq!(reply, json!({"alive": true}));
        task.abort();
    }

    #[tokio::test]
    async fn oversized_line_is_skipped_without_closing_session() {
        let sock = temp_sock_path("oversize");
        let (server, _handle, mut events) = BridgeServer::bind(&sock).expect("bind server");
        let task = tokio::spawn(server.run());
        let (_reader, mut w) = connect_hello(&sock, &mut events).await;

        let oversized = format!(
            "{{\"kind\":\"event\",\"event\":\"qr_code\",\"url\":\"{}\"}}\n",
            "x".repeat(MAX_LINE_BYTES)
        );
        w.write_all(oversized.as_bytes())
            .await
            .expect("write oversized line");
        write_frame(&mut w, &BridgeFrame::Event(BridgeEvent::QrScanned)).await;

        assert_eq!(events.recv().await, Some(BridgeEvent::QrScanned));
        task.abort();
    }

    #[tokio::test]
    async fn oversized_call_fails_alone() {
        let sock = temp_sock_path("oversize_call");
        let (server, handle, mut events) = BridgeServer::bind(&sock).expect("bind server");
        let task = tokio::spawn(server.run());
        let (mut reader, mut w) = connect_hello(&sock, &mut events).await;

        let oversized = RpcCall::GetGroupMembers {
            group_code: "1".repeat(MAX_LINE_BYTES),
            force: false,
        };
        let err = handle
            .call(oversized, Duration::from_secs(2))
            .await
            .expect_err("oversized call must be refused");
        assert!(matches!(err, BridgeError::RpcFailed(_)));

        let call = tokio::spawn(async move {
            handle
                .call(RpcCall::GetLoginState, Duration::from_secs(2))
                .await
        });
        let BridgeFrame::Call { id, call: sent } = read_frame(&mut reader).await else {
            panic!("expected a Call frame");
        };
        assert_eq!(sent, RpcCall::GetLoginState);
        reply_ok(&mut w, id, json!({"alive": true})).await;
        let reply = call.await.expect("join").expect("session survives");
        assert_eq!(reply, json!({"alive": true}));
        task.abort();
    }

    #[tokio::test]
    async fn full_event_queue_delays_events_without_losing_any() {
        const EVENTS: usize = 1000;
        let numbered = |n: usize| BridgeEvent::QrCode { url: n.to_string() };
        let sock = temp_sock_path("backpressure");
        let (server, _handle, mut events) = BridgeServer::bind(&sock).expect("bind server");
        let task = tokio::spawn(server.run());
        let (_reader, mut w) = connect_hello(&sock, &mut events).await;

        let host = tokio::spawn(async move {
            write_events(&mut w, (0..EVENTS).map(numbered)).await;
            w
        });
        tokio::time::sleep(Duration::from_millis(100)).await;

        for event in (0..EVENTS).map(numbered) {
            assert_eq!(events.recv().await, Some(event));
        }
        let _w = host.await.expect("join host");
        task.abort();
    }

    #[tokio::test]
    async fn closed_session_fails_its_calls_and_is_reported_once() {
        let sock = temp_sock_path("closed");
        let (server, handle, mut events) = BridgeServer::bind(&sock).expect("bind server");
        let task = tokio::spawn(server.run());
        let (mut reader, w) = connect_hello(&sock, &mut events).await;

        let call = tokio::spawn(async move {
            handle
                .call(RpcCall::GetLoginState, Duration::from_secs(2))
                .await
        });
        let _ = read_frame(&mut reader).await;
        drop((reader, w));

        assert_eq!(events.recv().await, Some(BridgeEvent::Disconnected));
        let err = call.await.expect("join").expect_err("session is gone");
        assert!(matches!(err, BridgeError::Disconnected));
        let more = timeout(Duration::from_millis(50), events.recv()).await;
        assert!(!matches!(more, Ok(Some(_))), "unexpected event: {more:?}");
        task.abort();
    }

    #[tokio::test]
    async fn late_close_of_a_replaced_session_keeps_the_new_one() {
        let (event_tx, mut events) = mpsc::channel(4);
        let (reply_tx, mut reply_rx) = oneshot::channel();
        let mut state = SessionState::new();
        state.session_gen = 2;
        state.pending.insert(7, reply_tx);

        let late = SessionMsg::Closed(1);
        state.handle_session_msg(late, &event_tx).await;
        assert!(events.try_recv().is_err());
        assert_eq!(
            reply_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );

        let current = SessionMsg::Closed(2);
        state.handle_session_msg(current, &event_tx).await;
        assert_eq!(events.try_recv(), Ok(BridgeEvent::Disconnected));
        assert_eq!(
            reply_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
    }

    #[tokio::test]
    async fn reconnect_fails_old_pending_rpc_and_serves_new_session() {
        let sock = temp_sock_path("reconn");
        let (server, handle, mut events) = BridgeServer::bind(&sock).expect("bind server");
        let task = tokio::spawn(server.run());
        let (mut reader1, _w1) = connect_hello(&sock, &mut events).await;

        let h_old = handle.clone();
        let old_rpc = tokio::spawn(async move {
            h_old
                .call(RpcCall::GetLoginState, Duration::from_secs(2))
                .await
        });
        let _ = read_frame(&mut reader1).await;

        let (mut reader2, mut w2) = connect_hello(&sock, &mut events).await;
        let old_err = old_rpc
            .await
            .expect("join old")
            .expect_err("old RPC must fail on replacement");
        assert!(matches!(old_err, BridgeError::Disconnected));

        let h_new = handle.clone();
        let new_rpc = tokio::spawn(async move {
            h_new
                .call(RpcCall::GetLoginState, Duration::from_secs(2))
                .await
        });
        let BridgeFrame::Call { id, .. } = read_frame(&mut reader2).await else {
            panic!("expected Call on new session");
        };
        reply_ok(&mut w2, id, json!({"connected": true})).await;

        assert_eq!(
            new_rpc.await.expect("join new").expect("new rpc"),
            json!({"connected": true})
        );
        task.abort();
    }
}
