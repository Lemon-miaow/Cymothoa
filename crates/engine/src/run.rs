use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use bridge::{BRIDGE_JS, BridgeEvent, BridgeHandle, BridgeServer, ChatType, RpcCall, SocketAccess};
use control::{
    AccountAction, AlertSeverity, ControlCommand, ControlData, ControlEvent, ControlReply,
    ConversationId, EngineStatusView, ErrorCode, ForwardNode, FriendInfo, GroupAdminAction,
    GroupInfo, LoginStateView, MediaConfig, MediaView, MessageOrder, MessageSegment, MessageView,
    NoticeEvent, OutSegment, OutboxConfig,
};
use serde_json::Value;
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot, watch};

use crate::control_server::{ControlServer, IncomingCommand};
use crate::decode::{DecodedMessage, decode_raw_message, encode_out_elements, is_chat_record};
use crate::error::EngineError;
use crate::ext_commands::SkeyCache;
use crate::ext_normalize::parse_group_members;
use crate::ext_social::resolve_contacts;
use crate::ext_stream::UploadStreams;
use crate::forward::{
    CardRef, ForwardSource, MAX_CUSTOM_FORWARD_NODES, expand_forward_tree, expand_inline_forwards,
    forward_cards, send_custom_forward,
};
use crate::host_result::{bridge_error_code, host_rejection};
use crate::identity::{resolve_group_member_uin, resolve_uid_to_uin, resolve_uin_to_uid};
use crate::live_window::LiveWindow;
use crate::media::{
    BRIDGE_REPLY_MARGIN, PreparedOutbound, duration_ms, prepare_outbound_segments,
    relay_outbound_files, sweep_stale_stage_dirs,
};
use crate::notice::{
    FRIEND_FLAG_SEP, NoticeDedup, spawn_buddy_req, spawn_group_file_upload,
    spawn_group_member_change, spawn_group_notify, spawn_input_status_notice,
    spawn_message_notices, spawn_recall_notice,
};
use crate::outbox::{OutboxScheduler, QueuedSend, UnstartedJob};
use crate::peer::{message_peer, open_send_peer, record_peer};
use crate::presence::{Presence, PresenceChange};
use crate::quick_login::{AutoLogin, AutoLoginRun, saved_accounts};
use crate::refs::resolve_segment_refs;
use crate::retention::{RetentionTask, spawn_retention};
use crate::store::{AlertFilter, EngineStore};
use crate::stored_media::{MediaCtx, fetch_keyed_media, fetch_message_media};

const RPC_TIMEOUT: Duration = Duration::from_secs(15);
const FORWARD_QUERY_BUDGET: Duration = Duration::from_secs(30);
const OUTBOX_TICK: Duration = Duration::from_millis(100);
const MAX_CONCURRENT_ASYNC_COMMANDS: usize = 32;
const MAX_CONCURRENT_INBOUND_EXPANSIONS: usize = 2;
const MAX_CONCURRENT_STAGINGS: usize = 4;
const FORCED_MEMBER_PULL_COOLDOWN: Duration = Duration::from_secs(60);
const LOGOUT_WITHOUT_TIPS: &str = "账号已退出登录，宿主没有给出原因";
const AUTO_LOGIN_ALERT_KEY: &str = "auto_login_failed";
const AUTO_LOGIN_ALERT_TEXT: &str =
    "宿主启动后自动快捷登录未成功，不会再次尝试，请在控制台「会话登录」页快捷登录或扫码登录。";
const MAX_QR_PNG_BYTES: usize = 64 * 1024;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug, Clone)]
pub struct EngineOptions {
    pub db_path: PathBuf,
    pub bridge_sock: PathBuf,
    pub bridge_payload: Option<PathBuf>,
    pub bridge_access: SocketAccess,
    pub bridge_remote_files: bool,
    pub auto_login: AutoLogin,
    pub control_sock: PathBuf,
    pub outbox_config: OutboxConfig,
    pub media_config: MediaConfig,
    /// Age after which stored messages are pruned hourly; `None` keeps everything.
    pub retention: Option<Duration>,
}

struct SendOutcome {
    conversation: ConversationId,
    job_id: u64,
    result: Result<(Option<u64>, Option<i32>), String>,
}

struct EngineRuntime {
    store: Arc<EngineStore>,
    bridge: BridgeHandle,
    event_tx: broadcast::Sender<ControlEvent>,
    send_done_tx: mpsc::Sender<SendOutcome>,
    nick_tx: mpsc::Sender<String>,
    send_waiters: HashMap<u64, oneshot::Sender<ControlReply>>,
    inbound_sem: Arc<Semaphore>,
    forward_gate: Arc<Semaphore>,
    async_cmd_sem: Arc<Semaphore>,
    stage_gate: Arc<Semaphore>,
    notice_dedup: Arc<StdMutex<NoticeDedup>>,
    request_dedup: Arc<StdMutex<NoticeDedup>>,
    skeys: Arc<SkeyCache>,
    uploads: Arc<UploadStreams>,
    outbox: OutboxScheduler,
    media_config: MediaConfig,
    login: LoginStateView,
    presence: Presence,
    live_window: LiveWindow,
    auto_login: AutoLoginRun,
    dropped_unresolved: Arc<AtomicU64>,
    restart_requested: bool,
}

/// Runs the single engine orchestration loop wiring bridge, store, outbox, and control socket.
pub async fn run_engine(
    opts: EngineOptions,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), EngineError> {
    let (store, _retention) = open_store(&opts)?;
    let (_, queued_jobs) = store.outbox().recover_on_start(now_ms())?;
    let payload = load_bridge_payload(opts.bridge_payload.as_deref())?;
    let (bridge_server, bridge_handle, mut bridge_events) =
        BridgeServer::bind_with_payload(&opts.bridge_sock, &payload, opts.bridge_access)?;
    let bridge_handle = if opts.bridge_remote_files {
        bridge_handle.with_remote_files()
    } else {
        bridge_handle
    };
    let (ctrl_server, mut cmd_rx, event_tx) =
        ControlServer::bind(&opts.control_sock, Arc::clone(&store))?;

    let bridge_task = tokio::spawn(async move { bridge_server.run().await });
    let ctrl_task = tokio::spawn(async move { ctrl_server.run().await });
    let mut outbox_tick = tokio::time::interval(OUTBOX_TICK);
    let (send_done_tx, mut send_done_rx) = mpsc::channel::<SendOutcome>(64);
    let (nick_tx, mut nick_rx) = mpsc::channel::<String>(8);

    let mut rt = EngineRuntime::new(store, bridge_handle, event_tx, send_done_tx, nick_tx, opts);
    rt.outbox.restore_queued(queued_jobs);

    loop {
        tokio::select! {
            _ = shutdown.changed() => if *shutdown.borrow() { break; },
            Some(ev) = bridge_events.recv() => handle_bridge_event(&mut rt, ev),
            Some(cmd) = cmd_rx.recv() => {
                handle_control_command(&mut rt, cmd);
                if rt.restart_requested {
                    // Let control_server flush the Ack reply before exiting.
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    break;
                }
            }
            Some(done) = send_done_rx.recv() => finish_outbox_send(&mut rt, done),
            Some(nick) = nick_rx.recv() => update_login_state(&mut rt, |l| l.nickname = nick),
            _ = outbox_tick.tick() => handle_tick(&mut rt, Instant::now()),
        }
    }

    drain_waiters(&mut rt);
    bridge_task.abort();
    ctrl_task.abort();
    Ok(())
}

fn open_store(opts: &EngineOptions) -> Result<(Arc<EngineStore>, RetentionTask), EngineError> {
    let store = Arc::new(EngineStore::open(&opts.db_path)?);
    if let Some(cache_dir) = opts.media_config.cache_dir.as_deref() {
        sweep_stale_stage_dirs(cache_dir);
    }
    let retention = spawn_retention(Arc::clone(&store), &opts.media_config, opts.retention);
    Ok((store, retention))
}

fn load_bridge_payload(path: Option<&Path>) -> Result<Vec<u8>, EngineError> {
    match path {
        Some(p) => Ok(std::fs::read(p)?),
        None => Ok(BRIDGE_JS.as_bytes().to_vec()),
    }
}

impl EngineRuntime {
    fn new(
        store: Arc<EngineStore>,
        bridge: BridgeHandle,
        event_tx: broadcast::Sender<ControlEvent>,
        send_done_tx: mpsc::Sender<SendOutcome>,
        nick_tx: mpsc::Sender<String>,
        opts: EngineOptions,
    ) -> Self {
        Self {
            store,
            bridge,
            event_tx,
            send_done_tx,
            nick_tx,
            send_waiters: HashMap::new(),
            inbound_sem: Arc::new(Semaphore::new(16)),
            forward_gate: Arc::new(Semaphore::new(MAX_CONCURRENT_INBOUND_EXPANSIONS)),
            async_cmd_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_ASYNC_COMMANDS)),
            stage_gate: Arc::new(Semaphore::new(MAX_CONCURRENT_STAGINGS)),
            notice_dedup: Arc::new(StdMutex::new(NoticeDedup::default())),
            request_dedup: Arc::new(StdMutex::new(NoticeDedup::default())),
            skeys: Arc::default(),
            uploads: Arc::default(),
            outbox: OutboxScheduler::new(opts.outbox_config),
            media_config: opts.media_config,
            login: LoginStateView::default(),
            presence: Presence::default(),
            live_window: LiveWindow::default(),
            auto_login: AutoLoginRun::new(opts.auto_login),
            dropped_unresolved: Arc::new(AtomicU64::new(0)),
            restart_requested: false,
        }
    }

    fn async_ctx(&self) -> AsyncCtx {
        AsyncCtx {
            store: Arc::clone(&self.store),
            bridge: self.bridge.clone(),
            event_tx: self.event_tx.clone(),
            nick_tx: self.nick_tx.clone(),
            media_cfg: self.media_config.clone(),
            stage_gate: Arc::clone(&self.stage_gate),
            skeys: Arc::clone(&self.skeys),
            uploads: Arc::clone(&self.uploads),
            self_uid: self.login.uid.clone(),
            self_uin: self.login.uin,
            self_nick: self.login.nickname.clone(),
        }
    }
}

fn drain_waiters(rt: &mut EngineRuntime) {
    for (_, waiter) in rt.send_waiters.drain() {
        send_reply(
            waiter,
            err_reply(ErrorCode::NotReady, "engine shutting down"),
        );
    }
}

fn handle_bridge_event(rt: &mut EngineRuntime, event: BridgeEvent) {
    rt.presence.observe(&event);
    track_live_window(rt);
    rt.auto_login.observe(&event, Instant::now());
    match event {
        BridgeEvent::Hello { .. } => {
            rt.login.connected = true;
            rt.login.session_ready = false;
            broadcast_status(rt);
        }
        BridgeEvent::Disconnected => {
            rt.login.connected = false;
            rt.login.session_ready = false;
            broadcast_status(rt);
        }
        BridgeEvent::LoginConnected { .. } => update_login_state(rt, |l| l.connected = true),
        BridgeEvent::QrCode { url } => update_login_state(rt, |l| {
            l.qr_url = Some(url);
            l.scanned = false;
        }),
        BridgeEvent::QrImage { png } => {
            let Some(png) = accept_qr_png(png) else {
                return;
            };
            update_login_state(rt, |l| {
                l.qr_png = Some(png);
                l.scanned = false;
            });
        }
        BridgeEvent::QrScanned => update_login_state(rt, |l| l.scanned = true),
        BridgeEvent::LoginReady { uin, uid } => {
            rt.skeys.clear();
            handle_login_ready(rt, &uin, uid);
        }
        BridgeEvent::SessionReady => {
            rt.login.session_ready = true;
            broadcast_status(rt);
            spawn_fetch_self_nick(rt);
        }
        BridgeEvent::SessionLost => {
            rt.skeys.clear();
            rt.login.session_ready = false;
            broadcast_status(rt);
        }
        BridgeEvent::KickedOffline { tips } => {
            rt.skeys.clear();
            handle_kicked_offline(rt, tips);
        }
        other => handle_bridge_message_or_notice(rt, other),
    }
}

fn handle_bridge_message_or_notice(rt: &mut EngineRuntime, event: BridgeEvent) {
    match event {
        BridgeEvent::RecvMsg { raw } if !rt.live_window.contains(&raw, now_ms()) => {
            spawn_missed_message(rt, raw);
        }
        BridgeEvent::RecvMsg { raw } => {
            spawn_message_notices(
                &rt.store,
                &rt.bridge,
                &rt.event_tx,
                &rt.notice_dedup,
                rt.login.uin,
                raw.clone(),
            );
            spawn_inbound_message(rt, raw);
        }
        BridgeEvent::MsgRecall { raw } => {
            spawn_recall_notice(&rt.store, &rt.bridge, &rt.event_tx, raw);
        }
        BridgeEvent::MsgUpdate { raw } => {
            spawn_message_notices(
                &rt.store,
                &rt.bridge,
                &rt.event_tx,
                &rt.notice_dedup,
                rt.login.uin,
                raw.clone(),
            );
            // Hosts also push updates for old records, such as a late reaction.
            if is_delivered(&raw) && rt.live_window.contains(&raw, now_ms()) {
                spawn_inbound_message(rt, raw);
            }
        }
        BridgeEvent::BuddyReq { raw } => {
            spawn_buddy_req(&rt.store, &rt.bridge, &rt.event_tx, &rt.request_dedup, raw);
        }
        BridgeEvent::GroupNotify { raw } => {
            spawn_group_notify(&rt.store, &rt.bridge, &rt.event_tx, &rt.request_dedup, raw);
        }
        BridgeEvent::GroupMemberChange { raw } => {
            spawn_group_member_change(&rt.store, &rt.bridge, &rt.event_tx, raw);
        }
        BridgeEvent::GroupFileUpload { raw } => {
            spawn_group_file_upload(&rt.store, &rt.bridge, &rt.event_tx, &rt.notice_dedup, raw);
        }
        BridgeEvent::InputStatus { raw } => {
            spawn_input_status_notice(&rt.store, &rt.bridge, &rt.event_tx, raw);
        }
        _ => {}
    }
}

fn is_delivered(raw: &Value) -> bool {
    raw.get("sendStatus").and_then(Value::as_i64) == Some(2)
}

fn track_live_window(rt: &mut EngineRuntime) {
    let online = rt.presence.is_up(&rt.login);
    rt.live_window.track(online, now_ms());
}

fn spawn_fetch_self_nick(rt: &EngineRuntime) {
    let bridge = rt.bridge.clone();
    let nick_tx = rt.nick_tx.clone();
    tokio::spawn(async move { fetch_self_nick(&bridge, &nick_tx).await });
}

async fn fetch_self_nick(bridge: &BridgeHandle, nick_tx: &mpsc::Sender<String>) {
    let Ok(val) = bridge.call(RpcCall::GetSelfInfo, RPC_TIMEOUT).await else {
        return;
    };
    if let Some(nick) = val.get("nickname").and_then(Value::as_str)
        && !nick.is_empty()
    {
        let _ = nick_tx.send(nick.to_string()).await;
    }
}

/// Keeps a host QR image only when it is canonical base64 of a bounded PNG.
fn accept_qr_png(encoded: String) -> Option<String> {
    let bytes = B64.decode(encoded.as_bytes()).ok()?;
    let fits = bytes.len() <= MAX_QR_PNG_BYTES && bytes.starts_with(PNG_SIGNATURE);
    fits.then_some(encoded)
}

fn update_login_state(rt: &mut EngineRuntime, f: impl FnOnce(&mut LoginStateView)) {
    f(&mut rt.login);
    let _ = rt
        .event_tx
        .send(ControlEvent::LoginChanged(rt.login.clone()));
}

fn handle_login_ready(rt: &mut EngineRuntime, uin: &str, uid: String) {
    close_alert(rt, AUTO_LOGIN_ALERT_KEY);
    rt.login.uin = uin.parse::<u64>().ok();
    rt.login.uid = Some(uid.clone());
    rt.login.offline_tips = None;
    rt.login.qr_url = None;
    rt.login.qr_png = None;
    rt.login.scanned = false;
    if let Some(u) = rt.login.uin {
        let _ = rt.store.identities().put(&[(uid, u)]);
    }
    if rt.login.nickname.is_empty() {
        spawn_fetch_self_nick(rt);
    }
    let _ = rt
        .event_tx
        .send(ControlEvent::LoginChanged(rt.login.clone()));
}

fn handle_kicked_offline(rt: &mut EngineRuntime, tips: String) {
    rt.login.session_ready = false;
    rt.presence.logged_out();
    let tips = Some(tips)
        .filter(|tips| !tips.is_empty())
        .unwrap_or_else(|| LOGOUT_WITHOUT_TIPS.to_string());
    announce_offline(rt, "kicked_offline", "kicked", tips);
}

fn handle_tick(rt: &mut EngineRuntime, now: Instant) {
    review_presence(rt, now);
    track_live_window(rt);
    run_auto_login(rt, now);
    pump_outbox(rt);
}

fn run_auto_login(rt: &mut EngineRuntime, now: Instant) {
    if let Some(reason) = rt.auto_login.advance(&rt.bridge, now) {
        eprintln!("auto login failed: {reason}");
        let text = format!("{AUTO_LOGIN_ALERT_TEXT}原因：{reason}");
        raise_error_alert(rt, AUTO_LOGIN_ALERT_KEY, &text);
    }
}

fn review_presence(rt: &mut EngineRuntime, now: Instant) {
    match rt.presence.review(&rt.login, now) {
        Some(PresenceChange::WentOffline(cause)) => {
            announce_offline(rt, "account_offline", cause.tag(), cause.message().into());
        }
        Some(PresenceChange::CameBack) => update_login_state(rt, |l| l.offline_tips = None),
        None => {}
    }
}

fn raise_error_alert(rt: &EngineRuntime, key: &str, message: &str) {
    if let Ok(alert) = rt
        .store
        .alerts()
        .raise(key, AlertSeverity::Error, message, now_ms())
    {
        let _ = rt.event_tx.send(ControlEvent::Alert(alert));
    }
}

fn close_alert(rt: &EngineRuntime, key: &str) {
    let alerts = rt.store.alerts();
    let Ok(active) = alerts.list(AlertFilter::ActiveOnly) else {
        return;
    };
    for alert in active.iter().filter(|a| a.key == key) {
        let _ = alerts.ack(alert.alert_id);
    }
}

fn announce_offline(rt: &mut EngineRuntime, alert_key: &str, tag: &str, tips: String) {
    raise_error_alert(rt, alert_key, &tips);
    update_login_state(rt, |l| l.offline_tips = Some(tips.clone()));
    if let Some(user_id) = rt.login.uin {
        let notice = NoticeEvent::BotOffline {
            user_id,
            tag: tag.into(),
            message: tips,
        };
        let _ = rt.event_tx.send(ControlEvent::Notice(notice));
    }
}

fn spawn_inbound_message(rt: &EngineRuntime, raw: Value) {
    let store = Arc::clone(&rt.store);
    let bridge = rt.bridge.clone();
    let event_tx = rt.event_tx.clone();
    let sem = Arc::clone(&rt.inbound_sem);
    let forward_gate = Arc::clone(&rt.forward_gate);
    let dropped = Arc::clone(&rt.dropped_unresolved);
    tokio::spawn(async move {
        let Ok(_permit) = sem.acquire_owned().await else {
            return;
        };
        persist_inbound(&store, &bridge, &event_tx, &raw, &dropped, &forward_gate).await;
    });
}

/// Keeps a message sent while the account was offline for later lookups, without announcing it.
fn spawn_missed_message(rt: &mut EngineRuntime, raw: Value) {
    if rt.live_window.note_backlog() {
        eprintln!(
            "messages sent before the account came online or over 10 minutes ago are stored but not reported; if live messages go missing too, check the system clock"
        );
    }
    let store = Arc::clone(&rt.store);
    let bridge = rt.bridge.clone();
    let sem = Arc::clone(&rt.inbound_sem);
    tokio::spawn(async move {
        let Ok(_permit) = sem.acquire_owned().await else {
            return;
        };
        store_missed_message(&store, &bridge, &raw).await;
    });
}

async fn store_missed_message(
    store: &EngineStore,
    bridge: &BridgeHandle,
    raw: &Value,
) -> Option<MessageView> {
    let (conversation, decoded) = decode_chat_record(store, bridge, raw, None).await?;
    let view = store
        .messages()
        .save(&decoded.into_new_message(conversation))
        .ok()?;
    if store.take_early_recall(view.native_msg_id).is_some() {
        let _ = store.messages().mark_recalled(view.native_msg_id);
    }
    Some(view)
}

// Counts stored messages whose sender uin stays unresolved, since OneBot never reports them.
async fn persist_inbound(
    store: &Arc<EngineStore>,
    bridge: &BridgeHandle,
    event_tx: &broadcast::Sender<ControlEvent>,
    raw: &Value,
    dropped: &AtomicU64,
    forward_gate: &Semaphore,
) {
    let view = persist_raw_message(store, bridge, event_tx, raw, None, Some(forward_gate)).await;
    if view.is_some_and(|v| v.sender_uin.is_none()) {
        dropped.fetch_add(1, Ordering::Relaxed);
    }
}

/// `forward_gate` caps concurrent card expansions; a message that finds it full is stored unexpanded.
async fn persist_raw_message(
    store: &Arc<EngineStore>,
    bridge: &BridgeHandle,
    event_tx: &broadcast::Sender<ControlEvent>,
    raw: &Value,
    fallback_sender_uin: Option<u64>,
    forward_gate: Option<&Semaphore>,
) -> Option<MessageView> {
    let (conversation, mut decoded) =
        decode_chat_record(store, bridge, raw, fallback_sender_uin).await?;
    expand_cards_of_new_message(store, bridge, &mut decoded, forward_gate).await;
    let new_msg = decoded.into_new_message(conversation);
    let (view, first_announced) = store.messages().save_live(&new_msg).ok()?;
    if !first_announced {
        return Some(view);
    }
    let _ = event_tx.send(ControlEvent::Message(view.clone()));
    if let Some(recall) = store.take_early_recall(view.native_msg_id) {
        spawn_recall_notice(store, bridge, event_tx, recall);
    }
    Some(view)
}

/// Decodes a chat record and resolves its conversation, sender, mentions and quoted message.
async fn decode_chat_record(
    store: &EngineStore,
    bridge: &BridgeHandle,
    raw: &Value,
    fallback_sender_uin: Option<u64>,
) -> Option<(ConversationId, DecodedMessage)> {
    if !is_chat_record(raw) {
        return None;
    }
    let mut decoded = decode_raw_message(raw).ok()?;
    let conversation = resolve_conversation(
        store,
        bridge,
        decoded.chat_type,
        &decoded.peer_uid,
        decoded.peer_uin,
    )
    .await?;
    if decoded.sender_uin.is_none() {
        decoded.sender_uin = resolve_sender_uin(store, bridge, conversation, &decoded.sender_uid)
            .await
            .or(fallback_sender_uin);
    }
    resolve_segment_refs(store, bridge, conversation, &mut decoded.segments).await;
    Some((conversation, decoded))
}

async fn expand_cards_of_new_message(
    store: &EngineStore,
    bridge: &BridgeHandle,
    decoded: &mut DecodedMessage,
    forward_gate: Option<&Semaphore>,
) {
    let has_card = decoded
        .segments
        .iter()
        .any(|seg| matches!(seg, MessageSegment::Forward { .. }));
    let announced = || {
        store
            .announced()
            .contains(decoded.native_msg_id)
            .is_ok_and(|announced| announced)
    };
    if !has_card || announced() {
        return;
    }
    let _permit = match forward_gate.map(Semaphore::try_acquire) {
        Some(Err(_)) => return,
        permit => permit,
    };
    let peer = record_peer(decoded);
    expand_inline_forwards(
        store,
        bridge,
        &peer,
        decoded.native_msg_id,
        &mut decoded.segments,
    )
    .await;
}

async fn resolve_sender_uin(
    store: &EngineStore,
    bridge: &BridgeHandle,
    conversation: ConversationId,
    uid: &str,
) -> Option<u64> {
    match conversation {
        ConversationId::Group { group_id } => {
            resolve_group_member_uin(store, bridge, group_id, uid).await
        }
        ConversationId::Private { .. } => resolve_uid_to_uin(store, bridge, uid).await,
    }
}

async fn resolve_conversation(
    store: &EngineStore,
    bridge: &BridgeHandle,
    chat_type: ChatType,
    peer_uid: &str,
    peer_uin: Option<u64>,
) -> Option<ConversationId> {
    match chat_type {
        ChatType::Group => peer_uid
            .parse::<u64>()
            .ok()
            .or(peer_uin)
            .map(|group_id| ConversationId::Group { group_id }),
        ChatType::C2c | ChatType::Temp => {
            let uin = match peer_uin {
                Some(u) => Some(u),
                None => resolve_uid_to_uin(store, bridge, peer_uid).await,
            }?;
            Some(ConversationId::Private { uin })
        }
    }
}

/// Dispatches fast store commands inline and spawns slow bridge RPCs to avoid blocking the loop.
fn handle_control_command(rt: &mut EngineRuntime, incoming: IncomingCommand) {
    if matches!(incoming.command, ControlCommand::QuickLogin { .. }) {
        rt.auto_login.stand_down();
    }
    if let ControlCommand::SendMessage {
        conversation,
        segments,
        temp_group_id,
    } = incoming.command
    {
        enqueue_send_and_wait(rt, conversation, segments, temp_group_id, incoming.reply_tx);
        return;
    }
    match try_handle_sync_command(rt, incoming.command) {
        Ok(reply) => send_reply(incoming.reply_tx, reply),
        Err(async_cmd) => spawn_async_command(rt, *async_cmd, incoming.reply_tx),
    }
}

fn try_handle_sync_command(
    rt: &mut EngineRuntime,
    cmd: ControlCommand,
) -> Result<ControlReply, Box<ControlCommand>> {
    let reply = match cmd {
        ControlCommand::GetStatus => ControlReply::Ok(ControlData::Status(build_status(rt))),
        ControlCommand::GetLoginState => handle_get_login_state(rt),
        ControlCommand::GetMessage { onebot_id } => get_single_message(rt, onebot_id),
        ControlCommand::GetOutbox { limit } => map_store(rt.store.outbox().list(limit), |jobs| {
            ControlData::Outbox { jobs }
        }),
        ControlCommand::UpdateOutboxConfig { config } => {
            rt.outbox.update_config(config);
            ControlReply::Ok(ControlData::Ack)
        }
        ControlCommand::GetAlerts { include_acked } => handle_get_alerts(rt, include_acked),
        ControlCommand::AckAlert { alert_id } => ack_single_alert(rt, alert_id),
        ControlCommand::RestartEngine => {
            rt.restart_requested = true;
            ControlReply::Ok(ControlData::Ack)
        }
        ControlCommand::SubscribeEvents { .. } => err_reply(
            ErrorCode::InvalidArgument,
            "subscribe handled by control server",
        ),
        async_cmd => return Err(Box::new(async_cmd)),
    };
    Ok(reply)
}

fn handle_get_login_state(rt: &EngineRuntime) -> ControlReply {
    if rt.login.session_ready && rt.login.nickname.is_empty() {
        spawn_fetch_self_nick(rt);
    }
    ControlReply::Ok(ControlData::LoginState(Box::new(rt.login.clone())))
}

fn handle_get_alerts(rt: &EngineRuntime, include_acked: bool) -> ControlReply {
    let filter = if include_acked {
        AlertFilter::IncludeAcked
    } else {
        AlertFilter::ActiveOnly
    };
    map_store(rt.store.alerts().list(filter), |alerts| {
        ControlData::Alerts { alerts }
    })
}

struct AsyncCtx {
    store: Arc<EngineStore>,
    bridge: BridgeHandle,
    event_tx: broadcast::Sender<ControlEvent>,
    nick_tx: mpsc::Sender<String>,
    media_cfg: MediaConfig,
    stage_gate: Arc<Semaphore>,
    skeys: Arc<SkeyCache>,
    uploads: Arc<UploadStreams>,
    self_uid: Option<String>,
    self_uin: Option<u64>,
    self_nick: String,
}

impl AsyncCtx {
    fn ext(&self) -> crate::ext_commands::ExtCtx<'_> {
        crate::ext_commands::ExtCtx {
            store: &self.store,
            bridge: &self.bridge,
            media_cfg: &self.media_cfg,
            self_uid: self.self_uid.as_deref(),
            self_uin: self.self_uin,
            self_nick: &self.self_nick,
        }
    }

    fn media(&self) -> MediaCtx<'_> {
        self.ext().media()
    }
}

fn spawn_async_command(
    rt: &EngineRuntime,
    cmd: ControlCommand,
    reply_tx: oneshot::Sender<ControlReply>,
) {
    let Ok(permit) = Arc::clone(&rt.async_cmd_sem).try_acquire_owned() else {
        send_reply(
            reply_tx,
            err_reply(
                ErrorCode::LimitExceeded,
                "too many concurrent engine commands",
            ),
        );
        return;
    };
    let ctx = rt.async_ctx();

    tokio::spawn(async move {
        let _permit = permit;
        let reply = execute_async_command(&ctx, cmd).await;
        send_reply(reply_tx, reply);
    });
}

async fn execute_async_command(ctx: &AsyncCtx, cmd: ControlCommand) -> ControlReply {
    match cmd {
        ControlCommand::GetLoginList => fetch_login_list(&ctx.bridge).await,
        ControlCommand::RefreshQr => call_bridge_ack(&ctx.bridge, RpcCall::RefreshQr).await,
        ControlCommand::QuickLogin { uin } => {
            call_bridge_ack(&ctx.bridge, RpcCall::QuickLogin { uin }).await
        }
        ControlCommand::GetMessages {
            conversation,
            after_onebot_id,
            before_onebot_id,
            order,
            limit,
        } => {
            let store = Arc::clone(&ctx.store);
            let (after, before) = (after_onebot_id, before_onebot_id);
            list_messages(store, conversation, after, before, order, limit).await
        }
        ControlCommand::RecallMessage { onebot_id } => {
            execute_recall(&ctx.store, &ctx.bridge, onebot_id).await
        }
        ControlCommand::GetForwardMsg { id } => {
            execute_get_forward(&ctx.store, &ctx.bridge, &id).await
        }
        ControlCommand::SendForwardMessage {
            conversation,
            nodes,
            temp_group_id,
        } => execute_send_forward(ctx, conversation, temp_group_id, &nodes).await,
        ControlCommand::GetFriends => fetch_friends(&ctx.bridge).await,
        ControlCommand::GetGroups { no_cache } => fetch_groups(&ctx.bridge, no_cache).await,
        ControlCommand::GetGroupMembers { group_id, no_cache } => {
            fetch_group_members(&ctx.store, &ctx.bridge, group_id, no_cache).await
        }
        ControlCommand::GroupAdmin(action) => {
            execute_group_admin(&ctx.store, &ctx.bridge, action).await
        }
        other => execute_async_media_or_fallback(ctx, other).await,
    }
}

async fn execute_async_media_or_fallback(ctx: &AsyncCtx, cmd: ControlCommand) -> ControlReply {
    match cmd {
        ControlCommand::GetMedia {
            native_msg_id,
            element_id,
        } => match fetch_message_media(ctx.media(), native_msg_id, &element_id).await {
            Ok(media) => ControlReply::Ok(ControlData::Media(Box::new(media))),
            Err(e) => media_err_reply(e),
        },
        ControlCommand::GetMediaByFile {
            file_key,
            out_format,
        } => execute_get_media_by_file(ctx, &file_key, out_format.as_deref()).await,
        ControlCommand::UploadFile {
            conversation,
            path_or_url,
            name,
            folder,
            temp_group_id,
        } => {
            let upload = FileUpload {
                conversation,
                temp_group_id,
                path_or_url,
                name,
                folder: folder.filter(|f| !f.is_empty() && f != "/"),
            };
            execute_upload_file(ctx, upload).await
        }
        other => execute_ext_command(ctx, other).await,
    }
}

async fn execute_ext_command(ctx: &AsyncCtx, cmd: ControlCommand) -> ControlReply {
    match cmd {
        ControlCommand::MessageExt(a) => {
            crate::ext_commands::execute_message_ext(&ctx.store, &ctx.bridge, &ctx.media_cfg, a)
                .await
        }
        ControlCommand::Account(a) => execute_account(ctx, a).await,
        ControlCommand::GroupExt(a) => {
            crate::ext_commands::execute_group_ext(&ctx.store, &ctx.bridge, &ctx.media_cfg, a).await
        }
        ControlCommand::File(a) => crate::ext_commands::execute_file_action(&ctx.ext(), a).await,
        ControlCommand::Stream(a) => {
            crate::ext_stream::execute_stream(&ctx.uploads, &ctx.media_cfg, a).await
        }
        ControlCommand::Social(a) => crate::ext_social::execute_social_action(&ctx.ext(), a).await,
        ControlCommand::ChatTool(a) => {
            crate::ext_chat_tools::execute_chat_tool(&ctx.ext(), a).await
        }
        ControlCommand::GroupSetting(a) => {
            crate::ext_group_settings::execute_group_setting(&ctx.ext(), a).await
        }
        ControlCommand::Album(a) => crate::ext_album::execute_album_action(&ctx.ext(), a).await,
        ControlCommand::Transfer(a) => crate::ext_transfer::execute_transfer(&ctx.ext(), a).await,
        _ => err_reply(ErrorCode::Internal, "sync command routed to async path"),
    }
}

async fn execute_account(ctx: &AsyncCtx, action: AccountAction) -> ControlReply {
    let renames = matches!(action, AccountAction::SetSelfProfile { .. });
    let reply = crate::ext_commands::execute_account_action(
        &ctx.store,
        &ctx.bridge,
        &ctx.media_cfg,
        &ctx.skeys,
        action,
    )
    .await;
    if renames && matches!(reply, ControlReply::Ok(_)) {
        fetch_self_nick(&ctx.bridge, &ctx.nick_tx).await;
    }
    reply
}

fn send_reply(tx: oneshot::Sender<ControlReply>, reply: ControlReply) {
    let _ = tx.send(reply);
}

fn get_single_message(rt: &EngineRuntime, onebot_id: i32) -> ControlReply {
    match rt.store.messages().get_by_onebot_id(onebot_id) {
        Ok(Some(msg)) => ControlReply::Ok(ControlData::Message(Box::new(msg))),
        Ok(None) => err_reply(ErrorCode::NotFound, "message not found"),
        Err(e) => err_reply(ErrorCode::Internal, e.to_string()),
    }
}

async fn list_messages(
    store: Arc<EngineStore>,
    conversation: Option<ConversationId>,
    after: Option<i32>,
    before: Option<i32>,
    order: MessageOrder,
    limit: usize,
) -> ControlReply {
    let listing = tokio::task::spawn_blocking(move || {
        store
            .messages()
            .list(conversation, after, before, order, limit)
    });
    match listing.await {
        Ok(listed) => map_store(listed, |messages| ControlData::Messages { messages }),
        Err(e) => err_reply(ErrorCode::Internal, e.to_string()),
    }
}

fn enqueue_send_and_wait(
    rt: &mut EngineRuntime,
    conversation: ConversationId,
    segments: Vec<OutSegment>,
    temp_group_id: Option<u64>,
    reply_tx: oneshot::Sender<ControlReply>,
) {
    if !rt.login.session_ready {
        send_reply(
            reply_tx,
            err_reply(ErrorCode::NotReady, "host session is not ready"),
        );
        return;
    }
    if !rt.presence.admits_send(Instant::now()) {
        send_reply(
            reply_tx,
            err_reply(ErrorCode::NotReady, "account is offline"),
        );
        return;
    }
    match rt
        .outbox
        .enqueue(&rt.store, conversation, segments, temp_group_id, now_ms())
    {
        Ok(job) => {
            rt.send_waiters.insert(job.job_id, reply_tx);
            pump_outbox(rt);
        }
        Err(EngineError::OutboxFull(cap)) => {
            send_reply(
                reply_tx,
                err_reply(ErrorCode::LimitExceeded, format!("outbox full ({cap})")),
            );
        }
        Err(e) => send_reply(reply_tx, err_reply(ErrorCode::Internal, e.to_string())),
    }
}

fn ack_single_alert(rt: &EngineRuntime, alert_id: u64) -> ControlReply {
    match rt.store.alerts().ack(alert_id) {
        Ok(true) => ControlReply::Ok(ControlData::Ack),
        Ok(false) => err_reply(ErrorCode::NotFound, "alert not found"),
        Err(e) => err_reply(ErrorCode::Internal, e.to_string()),
    }
}

async fn execute_recall(
    store: &EngineStore,
    bridge: &BridgeHandle,
    onebot_id: i32,
) -> ControlReply {
    let Ok(Some(msg)) = store.messages().get_by_onebot_id(onebot_id) else {
        return err_reply(ErrorCode::NotFound, "message not found");
    };
    let Some(peer) = message_peer(store, bridge, &msg).await else {
        return err_reply(ErrorCode::NotReady, "peer uid unresolved");
    };
    call_bridge_ack(
        bridge,
        RpcCall::RecallMsg {
            peer,
            msg_ids: vec![msg.native_msg_id.to_string()],
        },
    )
    .await
}

async fn execute_get_forward(store: &EngineStore, bridge: &BridgeHandle, id: &str) -> ControlReply {
    let Some((msg, target)) = find_forward_card(store, id) else {
        return err_reply(ErrorCode::NotFound, "forward message not found");
    };
    let cards = forward_cards(&msg.segments);
    let card = cards.iter().find(|card| target.matches(card));
    let parent_msg_id = match (card, target) {
        (Some(card), _) => match card.nodes {
            Some(nodes) => {
                return ControlReply::Ok(ControlData::ForwardMessages {
                    onebot_id: msg.onebot_id,
                    nodes: nodes.to_vec(),
                });
            }
            None => card.root_msg_id,
        },
        (None, CardTarget::Parent(parent)) => parent,
        (None, _) => return err_reply(ErrorCode::NotFound, "forward message not found"),
    };
    let Some(peer) = message_peer(store, bridge, &msg).await else {
        return err_reply(ErrorCode::NotReady, "peer uid unresolved");
    };
    let source = ForwardSource {
        peer,
        root_msg_id: msg.native_msg_id,
        parent_msg_id,
    };
    match expand_forward_tree(store, bridge, &source, FORWARD_QUERY_BUDGET).await {
        Ok(nodes) => ControlReply::Ok(ControlData::ForwardMessages {
            onebot_id: msg.onebot_id,
            nodes,
        }),
        Err(e) => host_err_reply(e),
    }
}

/// Which card of a stored message a forward id points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CardTarget<'a> {
    Top,
    Parent(u64),
    ResId(&'a str),
}

impl CardTarget<'_> {
    fn matches(self, card: &CardRef<'_>) -> bool {
        match self {
            Self::Top => card.top,
            Self::Parent(parent) => !card.top && card.root_msg_id == parent,
            Self::ResId(res_id) => card.res_id == res_id,
        }
    }
}

/// Resolves `<onebot_id>` or `<onebot_id>_<parent_msg_id>` first, then a host res_id.
fn find_forward_card<'a>(
    store: &EngineStore,
    id: &'a str,
) -> Option<(MessageView, CardTarget<'a>)> {
    if let Some((onebot_id, target)) = parse_forward_id(id)
        && let Ok(Some(msg)) = store.messages().get_by_onebot_id(onebot_id)
        && forward_cards(&msg.segments)
            .first()
            .is_some_and(|card| card.top)
    {
        return Some((msg, target));
    }
    let msg = store.messages().get_by_forward_res_id(id).ok().flatten()?;
    Some((msg, CardTarget::ResId(id)))
}

fn parse_forward_id(id: &str) -> Option<(i32, CardTarget<'static>)> {
    match id.split_once('_') {
        Some((msg, parent)) => Some((msg.parse().ok()?, CardTarget::Parent(parent.parse().ok()?))),
        None => Some((id.parse().ok()?, CardTarget::Top)),
    }
}

async fn execute_get_media_by_file(
    ctx: &AsyncCtx,
    file_key: &str,
    out_format: Option<&str>,
) -> ControlReply {
    let mut media = match fetch_keyed_media(ctx.media(), file_key).await {
        Ok(media) => media,
        Err(e) => return media_err_reply(e),
    };
    let Some(fmt) = out_format else {
        return ControlReply::Ok(ControlData::Media(Box::new(media)));
    };
    let out_dir = match crate::media::ensure_cache_root(&ctx.media_cfg) {
        Ok(dir) => dir,
        Err(e) => return err_reply(ErrorCode::NotReady, e.to_string()),
    };
    match crate::transcode::decode_audio_to_format(Path::new(&media.local_path), fmt, &out_dir)
        .await
    {
        Ok(converted) => {
            if converted != Path::new(&media.local_path) {
                retarget_media(&mut media, &converted, fmt);
            }
            ControlReply::Ok(ControlData::Media(Box::new(media)))
        }
        Err(EngineError::NotReady(m)) => err_reply(ErrorCode::NotReady, m),
        Err(e) => err_reply(ErrorCode::InvalidArgument, e.to_string()),
    }
}

/// Points a media view at its transcoded copy, whose size, name and hashes differ from the original.
fn retarget_media(view: &mut MediaView, converted: &Path, fmt: &str) {
    view.local_path = converted.to_string_lossy().into_owned();
    view.size = std::fs::metadata(converted).map_or(0, |meta| meta.len());
    view.file_name = Path::new(&view.file_name)
        .with_extension(fmt)
        .to_string_lossy()
        .into_owned();
    view.md5 = None;
    view.sha256 = None;
}

async fn execute_upload_file(ctx: &AsyncCtx, upload: FileUpload) -> ControlReply {
    let target = open_send_peer(&ctx.ext(), upload.conversation, upload.temp_group_id).await;
    let peer = match target {
        Ok(peer) => peer,
        Err(e) => return host_err_reply(e),
    };
    let prepared = match stage_upload(ctx, upload.path_or_url, upload.name).await {
        Ok(p) => p,
        Err(reply) => return reply,
    };
    let mut elements = match encode_upload(&prepared, upload.folder) {
        Ok(elements) => elements,
        Err(e) => return err_reply(ErrorCode::InvalidArgument, e.to_string()),
    };
    if let Err(e) = relay_outbound_files(&ctx.bridge, &mut elements).await {
        return err_reply(ErrorCode::BridgeFailed, e.to_string());
    }
    let wait = prepared.send_wait(RPC_TIMEOUT);
    let call = RpcCall::SendMsg {
        peer,
        elements,
        wait_ms: duration_ms(wait),
    };
    let data = match ctx.bridge.call(call, wait + BRIDGE_REPLY_MARGIN).await {
        Ok(data) => data,
        Err(e) => return err_reply(ErrorCode::BridgeFailed, e.to_string()),
    };
    let raw = data.get("raw").cloned().unwrap_or(Value::Null);
    persist_raw_message(
        &ctx.store,
        &ctx.bridge,
        &ctx.event_tx,
        &raw,
        ctx.self_uin,
        None,
    )
    .await;
    ControlReply::Ok(ControlData::Json {
        value: serde_json::json!({ "file_id": sent_file_uuid(&raw) }),
    })
}

fn encode_upload(
    prepared: &PreparedOutbound,
    folder: Option<String>,
) -> Result<Vec<Value>, EngineError> {
    let mut elements = encode_out_elements(
        &prepared.segments,
        None,
        &HashMap::new(),
        &prepared.image_meta,
        &prepared.video_meta,
        &prepared.record_secs,
    )?;
    if let (Some(folder), Some(file_el)) = (folder, elements.first_mut()) {
        file_el["fileElement"]["folderId"] = Value::String(folder);
    }
    Ok(elements)
}

struct FileUpload {
    conversation: ConversationId,
    temp_group_id: Option<u64>,
    path_or_url: String,
    name: String,
    folder: Option<String>,
}

async fn stage_upload(
    ctx: &AsyncCtx,
    path_or_url: String,
    name: String,
) -> Result<PreparedOutbound, ControlReply> {
    let segs = vec![OutSegment::File {
        path: path_or_url,
        name: Some(name),
    }];
    match stage_segments(ctx, &segs).await {
        Ok(p) => Ok(p),
        Err(EngineError::MediaTooLarge(sz)) => Err(err_reply(
            ErrorCode::LimitExceeded,
            format!("file too large ({sz})"),
        )),
        Err(e) => Err(err_reply(ErrorCode::InvalidArgument, e.to_string())),
    }
}

fn sent_file_uuid(raw: &Value) -> Option<&str> {
    let elements = raw.get("elements")?.as_array()?;
    elements
        .iter()
        .find_map(|el| el.get("fileElement")?.get("fileUuid")?.as_str())
        .filter(|s| !s.is_empty())
}

fn media_err_reply(err: EngineError) -> ControlReply {
    match err {
        EngineError::MediaTooLarge(sz) => err_reply(
            ErrorCode::LimitExceeded,
            format!("media exceeds size limit ({sz})"),
        ),
        EngineError::TooManyFiles(_) => err_reply(ErrorCode::LimitExceeded, err.to_string()),
        EngineError::NotFound(reason) => err_reply(ErrorCode::NotFound, reason),
        e => host_err_reply(e),
    }
}

async fn execute_send_forward(
    ctx: &AsyncCtx,
    conversation: ConversationId,
    temp_group_id: Option<u64>,
    nodes: &[ForwardNode],
) -> ControlReply {
    if nodes.is_empty() {
        return err_reply(ErrorCode::InvalidArgument, "forward node list is empty");
    }
    if nodes.len() > MAX_CUSTOM_FORWARD_NODES {
        return err_reply(
            ErrorCode::LimitExceeded,
            format!("too many forward nodes ({})", nodes.len()),
        );
    }
    let Some(self_uid) = ctx.self_uid.as_deref() else {
        return err_reply(ErrorCode::NotReady, "self uid unavailable");
    };
    let dst = match open_send_peer(&ctx.ext(), conversation, temp_group_id).await {
        Ok(peer) => peer,
        Err(e) => return host_err_reply(e),
    };
    let res = send_custom_forward(&ctx.ext(), &dst, nodes, self_uid).await;
    finish_send_forward(ctx, res).await
}

async fn finish_send_forward(
    ctx: &AsyncCtx,
    res: Result<Option<Value>, EngineError>,
) -> ControlReply {
    match res {
        Ok(raw) => {
            let onebot_id = match raw {
                Some(ref val) => {
                    let (store, bridge, events) = (&ctx.store, &ctx.bridge, &ctx.event_tx);
                    persist_raw_message(store, bridge, events, val, ctx.self_uin, None)
                        .await
                        .map(|v| v.onebot_id)
                }
                None => None,
            };
            ControlReply::Ok(ControlData::Sent {
                job_id: 0,
                onebot_id,
            })
        }
        Err(EngineError::ForwardNodesExceeded(n)) => err_reply(
            ErrorCode::LimitExceeded,
            format!("too many forward nodes ({n})"),
        ),
        Err(e) => media_err_reply(e),
    }
}

async fn execute_group_admin(
    store: &EngineStore,
    bridge: &BridgeHandle,
    action: GroupAdminAction,
) -> ControlReply {
    let remark = approved_friend_remark(&action);
    let (name, params) = match encode_admin_rpc(store, bridge, action).await {
        Ok(pair) => pair,
        Err(reply) => return reply,
    };
    let reply = call_bridge_ack(
        bridge,
        RpcCall::GroupAdmin {
            action: name.into(),
            params,
        },
    )
    .await;
    match (reply, remark) {
        (ControlReply::Ok(_), Some((uid, remark))) => {
            apply_friend_remark(bridge, &uid, &remark).await
        }
        (reply, _) => reply,
    }
}

async fn encode_admin_rpc(
    store: &EngineStore,
    bridge: &BridgeHandle,
    action: GroupAdminAction,
) -> Result<(&'static str, Value), ControlReply> {
    if let Some(pair) = try_encode_stateless_admin(&action) {
        return Ok(pair);
    }
    match action {
        GroupAdminAction::Ban {
            group_id,
            user_id,
            duration_sec,
        } => {
            let uid = require_uid(store, bridge, user_id).await?;
            Ok(admin_ban_payload(group_id, uid, duration_sec))
        }
        GroupAdminAction::Kick {
            group_id,
            user_id,
            reject_add_request,
        } => {
            let uid = require_uid(store, bridge, user_id).await?;
            Ok(admin_kick_payload(group_id, uid, reject_add_request))
        }
        GroupAdminAction::SetCard {
            group_id,
            user_id,
            card,
        } => {
            let uid = require_uid(store, bridge, user_id).await?;
            Ok((
                "set_card",
                serde_json::json!({ "group_id": group_id, "uid": uid, "card": card }),
            ))
        }
        GroupAdminAction::ApproveFriendAdd { flag, approve, .. } => {
            friend_approval_payload(&flag, approve).ok_or_else(|| {
                err_reply(ErrorCode::InvalidArgument, "malformed friend request flag")
            })
        }
        GroupAdminAction::SetName { .. } | GroupAdminAction::ApproveGroupAdd { .. } => {
            Err(err_reply(
                ErrorCode::Internal,
                "stateless admin action already handled",
            ))
        }
    }
}

fn friend_approval_payload(flag: &str, approve: bool) -> Option<(&'static str, Value)> {
    let parts = flag.split_once(FRIEND_FLAG_SEP);
    let (uid, req_time) = parts.filter(|(u, t)| !u.is_empty() && !t.is_empty())?;
    Some((
        "approve_friend_add",
        serde_json::json!({ "friend_uid": uid, "req_time": req_time, "approve": approve }),
    ))
}

fn approved_friend_remark(action: &GroupAdminAction) -> Option<(String, String)> {
    let GroupAdminAction::ApproveFriendAdd {
        flag,
        approve: true,
        remark,
    } = action
    else {
        return None;
    };
    let (uid, _) = flag.split_once(FRIEND_FLAG_SEP)?;
    (!uid.is_empty() && !remark.is_empty()).then(|| (uid.to_string(), remark.clone()))
}

async fn apply_friend_remark(bridge: &BridgeHandle, uid: &str, remark: &str) -> ControlReply {
    match crate::ext_commands::set_buddy_remark(bridge, uid, remark).await {
        ControlReply::Err { code, message } => err_reply(
            code,
            format!("friend request approved but remark not set: {message}"),
        ),
        ok => ok,
    }
}

fn try_encode_stateless_admin(action: &GroupAdminAction) -> Option<(&'static str, Value)> {
    let pair = match action {
        GroupAdminAction::SetName {
            group_id,
            group_name,
        } => (
            "set_name",
            serde_json::json!({ "group_id": group_id, "group_name": group_name }),
        ),
        GroupAdminAction::ApproveGroupAdd {
            flag,
            sub_type,
            approve,
            reason,
        } => (
            "approve_group_add",
            group_approval_payload(flag, sub_type, *approve, reason),
        ),
        _ => return None,
    };
    Some(pair)
}

// Flags carry `seq|notify type|group`, with `|1` appended when the request came from the host's doubtful list.
fn group_approval_payload(flag: &str, sub_type: &str, approve: bool, reason: &str) -> Value {
    let mut parts = flag.splitn(4, FRIEND_FLAG_SEP);
    let seq = parts.next().unwrap_or_default();
    let notify_type = parts.next().and_then(|t| t.parse::<u64>().ok());
    let group_id = parts.next().and_then(|g| g.parse::<u64>().ok());
    let doubt = parts.next() == Some("1");
    serde_json::json!({
        "flag": seq, "notify_type": notify_type, "group_id": group_id, "doubt": doubt,
        "sub_type": sub_type, "approve": approve, "reason": reason,
    })
}

fn admin_ban_payload(group_id: u64, uid: String, duration_sec: u32) -> (&'static str, Value) {
    (
        "ban",
        serde_json::json!({ "group_id": group_id, "uid": uid, "duration_sec": duration_sec }),
    )
}

fn admin_kick_payload(
    group_id: u64,
    uid: String,
    reject_add_request: bool,
) -> (&'static str, Value) {
    (
        "kick",
        serde_json::json!({ "group_id": group_id, "uid": uid, "reject_add_request": reject_add_request }),
    )
}

async fn require_uid(
    store: &EngineStore,
    bridge: &BridgeHandle,
    user_id: u64,
) -> Result<String, ControlReply> {
    resolve_uin_to_uid(store, bridge, user_id)
        .await
        .ok_or_else(|| err_reply(ErrorCode::NotFound, "member uid unresolved"))
}

async fn fetch_login_list(bridge: &BridgeHandle) -> ControlReply {
    match bridge.call(RpcCall::GetLoginList, RPC_TIMEOUT).await {
        Ok(val) => ControlReply::Ok(ControlData::LoginList {
            accounts: saved_accounts(&val),
        }),
        Err(e) => err_reply(ErrorCode::BridgeFailed, e.to_string()),
    }
}

async fn fetch_friends(bridge: &BridgeHandle) -> ControlReply {
    match bridge.call(RpcCall::GetFriends, RPC_TIMEOUT).await {
        Ok(val) => {
            let friends = parse_friends_list(&val);
            ControlReply::Ok(ControlData::Friends { friends })
        }
        Err(e) => err_reply(ErrorCode::BridgeFailed, e.to_string()),
    }
}

fn parse_friends_list(val: &Value) -> Vec<FriendInfo> {
    let items = val
        .get("buddyList")
        .and_then(Value::as_array)
        .or_else(|| val.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    items
        .iter()
        .filter_map(|v| {
            let uin = parse_json_u64(v.get("uin")?)?;
            Some(FriendInfo {
                uin,
                uid: v
                    .get("uid")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
                nickname: v
                    .get("nick")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
                remark: v
                    .get("remark")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
            })
        })
        .collect()
}

async fn fetch_groups(bridge: &BridgeHandle, force: bool) -> ControlReply {
    match bridge.call(RpcCall::GetGroups { force }, RPC_TIMEOUT).await {
        Ok(val) => {
            let items = val.as_array().map(Vec::as_slice).unwrap_or(&[]);
            let groups = items.iter().filter_map(parse_group).collect();
            ControlReply::Ok(ControlData::Groups { groups })
        }
        Err(e) => err_reply(ErrorCode::BridgeFailed, e.to_string()),
    }
}

fn parse_group(v: &Value) -> Option<GroupInfo> {
    let text = |key: &str| v.get(key).and_then(Value::as_str).unwrap_or_default();
    let count = |key: &str| v.get(key).and_then(Value::as_u64).unwrap_or(0) as u32;
    let muted_until = v.get("groupShutupExpireTime").and_then(parse_json_u64);
    Some(GroupInfo {
        group_id: parse_json_u64(v.get("groupCode")?)?,
        group_name: text("groupName").into(),
        remark: text("remarkName").into(),
        all_shut: muted_until.is_some_and(|until| until > 0),
        member_count: count("memberCount"),
        max_member_count: count("maxMember"),
    })
}

async fn fetch_group_members(
    store: &EngineStore,
    bridge: &BridgeHandle,
    group_id: u64,
    no_cache: bool,
) -> ControlReply {
    let force = no_cache
        && store.claim_forced_member_pull(group_id, Instant::now(), FORCED_MEMBER_PULL_COOLDOWN);
    let call = RpcCall::GetGroupMembers {
        group_code: group_id.to_string(),
        force,
    };
    let val = match bridge.call(call, RPC_TIMEOUT).await {
        Ok(val) => val,
        Err(e) => return err_reply(bridge_error_code(&e), e.to_string()),
    };
    if let Some(reason) = host_rejection(&val) {
        return err_reply(ErrorCode::HostRejected, reason);
    }
    ControlReply::Ok(ControlData::GroupMembers {
        members: parse_group_members(&val, group_id),
    })
}

fn parse_json_u64(val: &Value) -> Option<u64> {
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.parse::<u64>().ok()))
        .filter(|&u| u > 0)
}

fn pump_outbox(rt: &mut EngineRuntime) {
    if !rt.login.session_ready {
        return;
    }
    let ts = now_ms();
    loop {
        match rt.outbox.pop_ready(&rt.store, ts) {
            Ok(Some(job)) => spawn_outbox_job(rt, job),
            Ok(None) => return,
            Err(job) => fail_unstarted_job(rt, job, ts),
        }
    }
}

fn fail_unstarted_job(rt: &mut EngineRuntime, job: UnstartedJob, ts: i64) {
    let reason = job.error.to_string();
    let _ = rt
        .outbox
        .mark_failed(&rt.store, job.conversation, job.job_id, reason.clone(), ts);
    answer_waiter(rt, job.job_id, err_reply(ErrorCode::Internal, reason));
}

fn spawn_outbox_job(rt: &EngineRuntime, job: QueuedSend) {
    let ctx = rt.async_ctx();
    let send_timeout = rt.outbox.send_timeout();
    let done_tx = rt.send_done_tx.clone();
    tokio::spawn(async move {
        let result = send_outbox_payload(&ctx, send_timeout, &job).await;
        let outcome = SendOutcome {
            conversation: job.conversation,
            job_id: job.job_id,
            result,
        };
        let _ = done_tx.send(outcome).await;
    });
}

fn answer_waiter(rt: &mut EngineRuntime, job_id: u64, reply: ControlReply) {
    if let Some(waiter) = rt.send_waiters.remove(&job_id) {
        send_reply(waiter, reply);
    }
}

/// Media segments stage under a shared gate; plain messages never wait for it.
async fn stage_segments(
    ctx: &AsyncCtx,
    segments: &[OutSegment],
) -> Result<PreparedOutbound, EngineError> {
    let segments = resolve_contacts(&ctx.bridge, segments).await?;
    let _permit = if segments.iter().any(needs_staging) {
        let permit = ctx.stage_gate.acquire().await;
        Some(permit.map_err(|e| EngineError::NotReady(e.to_string()))?)
    } else {
        None
    };
    prepare_outbound_segments(&segments, ctx.media()).await
}

fn needs_staging(segment: &OutSegment) -> bool {
    matches!(
        segment,
        OutSegment::Image { .. }
            | OutSegment::Record { .. }
            | OutSegment::Video { .. }
            | OutSegment::File { .. }
    )
}

async fn send_outbox_payload(
    ctx: &AsyncCtx,
    send_timeout: Duration,
    job: &QueuedSend,
) -> Result<(Option<u64>, Option<i32>), String> {
    let (store, bridge) = (&ctx.store, &ctx.bridge);
    let peer = open_send_peer(&ctx.ext(), job.conversation, job.temp_group_id)
        .await
        .map_err(|e| e.to_string())?;
    let prepared = stage_segments(ctx, &job.segments)
        .await
        .map_err(|e| e.to_string())?;
    let (reply_native, uid_map) = prepare_send_refs(store, bridge, &prepared.segments).await;
    let mut elements = encode_out_elements(
        &prepared.segments,
        reply_native,
        &uid_map,
        &prepared.image_meta,
        &prepared.video_meta,
        &prepared.record_secs,
    )
    .map_err(|e| e.to_string())?;
    relay_outbound_files(bridge, &mut elements)
        .await
        .map_err(|e| e.to_string())?;
    let wait = prepared.send_wait(send_timeout);
    let call = RpcCall::SendMsg {
        peer,
        elements,
        wait_ms: duration_ms(wait),
    };
    let data = bridge
        .call(call, wait + BRIDGE_REPLY_MARGIN)
        .await
        .map_err(|e| e.to_string())?;
    prepared.cleanup();
    let (native_id, raw) = validate_send_reply(&data)?;
    let onebot_id = match raw {
        Some(ref val) => persist_raw_message(store, bridge, &ctx.event_tx, val, ctx.self_uin, None)
            .await
            .map(|v| v.onebot_id),
        None => native_id.and_then(|n| store.messages().onebot_id_for_native(n).ok().flatten()),
    };
    Ok((native_id, onebot_id))
}

fn validate_send_reply(data: &Value) -> Result<(Option<u64>, Option<Value>), String> {
    let status = data.get("sendStatus").and_then(Value::as_i64).unwrap_or(-1);
    if status != 2 {
        return Err(format!("host did not confirm send (status={status})"));
    }
    let native_id = data
        .get("msgId")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u64>().ok());
    Ok((native_id, data.get("raw").cloned()))
}

fn finish_outbox_send(rt: &mut EngineRuntime, outcome: SendOutcome) {
    let ts = now_ms();
    let reply = match outcome.result {
        Ok((native_id, onebot_id)) => {
            rt.presence.clear_signals();
            let _ = rt.outbox.mark_sent(
                &rt.store,
                outcome.conversation,
                outcome.job_id,
                native_id,
                onebot_id,
                ts,
            );
            ControlReply::Ok(ControlData::Sent {
                job_id: outcome.job_id,
                onebot_id,
            })
        }
        Err(err) => {
            let _ = rt.outbox.mark_failed(
                &rt.store,
                outcome.conversation,
                outcome.job_id,
                err.clone(),
                ts,
            );
            err_reply(ErrorCode::BridgeFailed, err)
        }
    };
    answer_waiter(rt, outcome.job_id, reply);
    pump_outbox(rt);
}

async fn prepare_send_refs(
    store: &EngineStore,
    bridge: &BridgeHandle,
    segments: &[OutSegment],
) -> (Option<u64>, HashMap<u64, String>) {
    let mut reply_native = None;
    let mut uid_map = HashMap::new();
    for seg in segments {
        match seg {
            OutSegment::Reply { message_id } => {
                if let Ok(Some(m)) = store.messages().get_by_onebot_id(*message_id) {
                    reply_native = Some(m.native_msg_id);
                }
            }
            OutSegment::At {
                uin: Some(u),
                all: false,
            } => {
                if let Some(uid) = resolve_uin_to_uid(store, bridge, *u).await {
                    uid_map.insert(*u, uid);
                }
            }
            _ => {}
        }
    }
    (reply_native, uid_map)
}

async fn call_bridge_ack(bridge: &BridgeHandle, call: RpcCall) -> ControlReply {
    let data = match bridge.call(call, RPC_TIMEOUT).await {
        Ok(data) => data,
        Err(e) => return err_reply(bridge_error_code(&e), e.to_string()),
    };
    match host_rejection(&data) {
        Some(reason) => err_reply(ErrorCode::HostRejected, reason),
        None => ControlReply::Ok(ControlData::Ack),
    }
}

fn build_status(rt: &EngineRuntime) -> EngineStatusView {
    EngineStatusView {
        bridge_connected: rt.login.connected,
        session_ready: rt.login.session_ready,
        online: rt.login.online(),
        self_uin: rt.login.uin,
        self_uid: rt.login.uid.clone(),
        message_count: rt.store.messages().count().unwrap_or(0),
        pending_outbox: rt.outbox.pending_len(),
        unacked_alerts: rt
            .store
            .alerts()
            .list(AlertFilter::ActiveOnly)
            .map(|a| a.len())
            .unwrap_or(0),
        dropped_unresolved: rt.dropped_unresolved.load(Ordering::Relaxed),
    }
}

fn broadcast_status(rt: &EngineRuntime) {
    let _ = rt
        .event_tx
        .send(ControlEvent::StatusChanged(build_status(rt)));
}

fn map_store<T>(res: Result<T, EngineError>, f: impl FnOnce(T) -> ControlData) -> ControlReply {
    match res {
        Ok(val) => ControlReply::Ok(f(val)),
        Err(e) => err_reply(ErrorCode::Internal, e.to_string()),
    }
}

fn host_err_reply(err: EngineError) -> ControlReply {
    match err {
        EngineError::HostRejected(reason) => err_reply(ErrorCode::HostRejected, reason),
        EngineError::Bridge(e) => err_reply(bridge_error_code(&e), e.to_string()),
        EngineError::NotReady(reason) => err_reply(ErrorCode::NotReady, reason),
        e => err_reply(ErrorCode::BridgeFailed, e.to_string()),
    }
}

fn err_reply(code: ErrorCode, msg: impl Into<String>) -> ControlReply {
    ControlReply::Err {
        code,
        message: msg.into(),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicI64;

    use bridge::{BridgeFrame, RpcReply};
    use control::{ControlClient, ControlError, NoticeEvent};
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    use super::*;
    use crate::identity::tests::member_list_host;
    use crate::media::tests::{RpcLog, age_entry, rpc_bridge, split_dirs};
    use crate::media::{HOST_READ_GRACE, LISTED_FILE_MSG_ID};
    use crate::quick_login::tests::refusing_host;
    use crate::store::tests::garble_outbox_row;
    use crate::store::{ListedGroupFile, NewMessage};
    use crate::stored_media::media_owner;

    #[test]
    fn transcoded_records_report_the_converted_file() {
        let dir = std::env::temp_dir().join(format!("cym_retarget_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let converted = dir.join("x.mp3");
        std::fs::write(&converted, b"12345").expect("write");
        let mut view = MediaView {
            native_msg_id: 1,
            element_id: "e".into(),
            file_name: "a.amr".into(),
            local_path: "/orig/a.amr".into(),
            size: 999,
            sha256: Some("s".into()),
            md5: Some("m".into()),
        };
        retarget_media(&mut view, &converted, "mp3");
        assert_eq!(view.size, 5);
        assert_eq!(view.file_name, "a.mp3");
        assert_eq!(view.local_path, converted.to_string_lossy());
        assert_eq!((view.md5, view.sha256), (None, None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn forward_store(label: &str) -> (EngineStore, PathBuf) {
        let db = std::env::temp_dir().join(format!("cym_run_{label}_{}.redb", std::process::id()));
        let store = EngineStore::open(&db).expect("open");
        let leaf = control::ForwardNodeView {
            native_msg_id: 7002,
            sender_uin: Some(3),
            sender_name: "leaf".into(),
            msg_time_ms: 0,
            segments: vec![MessageSegment::Text {
                text: "deep".into(),
            }],
        };
        let nested = MessageSegment::Forward {
            res_id: "res_nested".into(),
            root_msg_id: 7001,
            summary: vec![],
            nodes: Some(vec![leaf]),
        };
        let top = control::ForwardNodeView {
            native_msg_id: 7001,
            sender_uin: Some(2),
            sender_name: "top".into(),
            msg_time_ms: 0,
            segments: vec![nested],
        };
        let mut msg = NewMessage {
            native_msg_id: 5001,
            conversation: ConversationId::Group { group_id: 999 },
            peer_uid: "999".into(),
            peer_name: String::new(),
            sender_uin: Some(1),
            sender_uid: "u1".into(),
            sender_name: "a".into(),
            sender_card: None,
            sender_role: None,
            msg_seq: None,
            temp_group_id: None,
            msg_time_ms: 1,
            segments: vec![MessageSegment::Forward {
                res_id: "res_top".into(),
                root_msg_id: 5001,
                summary: vec![],
                nodes: Some(vec![top]),
            }],
        };
        store.messages().save(&msg).expect("save card");
        msg.native_msg_id = 5002;
        msg.segments = vec![MessageSegment::Text { text: "7".into() }];
        store.messages().save(&msg).expect("save plain");
        (store, db)
    }

    #[test]
    fn forward_ids_resolve_to_the_owning_card() {
        assert_eq!(parse_forward_id("41"), Some((41, CardTarget::Top)));
        assert_eq!(
            parse_forward_id("41_700"),
            Some((41, CardTarget::Parent(700)))
        );
        assert_eq!(parse_forward_id("Pq_3f"), None);
        fn target<'a>(store: &EngineStore, id: &'a str) -> Option<(u64, CardTarget<'a>)> {
            find_forward_card(store, id).map(|(m, t)| (m.native_msg_id, t))
        }
        let (store, db) = forward_store("fwdid");
        assert_eq!(target(&store, "1"), Some((5001, CardTarget::Top)));
        assert_eq!(
            target(&store, "1_7001"),
            Some((5001, CardTarget::Parent(7001)))
        );
        let by_res = target(&store, "res_nested");
        assert_eq!(by_res, Some((5001, CardTarget::ResId("res_nested"))));
        assert_eq!(target(&store, "2"), None);
        let node_msg = media_owner(&store, 7002).expect("node owner");
        assert_eq!(
            node_msg.conversation,
            ConversationId::Group { group_id: 999 }
        );
        assert_eq!(
            node_msg.segments,
            vec![MessageSegment::Text {
                text: "deep".into()
            }]
        );
        assert!(media_owner(&store, 9999).is_none());
        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn stored_card_trees_answer_without_asking_the_host() {
        let (store, db) = forward_store("fwdcache");
        let sock = std::env::temp_dir().join(format!("cym_run_fwd_{}.sock", std::process::id()));
        let (_server, bridge, _events) = BridgeServer::bind(&sock).expect("bind");
        let names = |reply: ControlReply| match reply {
            ControlReply::Ok(ControlData::ForwardMessages { onebot_id, nodes }) => (
                onebot_id,
                nodes.into_iter().map(|n| n.sender_name).collect::<Vec<_>>(),
            ),
            other => panic!("unexpected {other:?}"),
        };
        let top = execute_get_forward(&store, &bridge, "1").await;
        assert_eq!(names(top), (1, vec!["top".to_string()]));
        let nested = execute_get_forward(&store, &bridge, "1_7001").await;
        assert_eq!(names(nested), (1, vec!["leaf".to_string()]));
        let missing = execute_get_forward(&store, &bridge, "2").await;
        assert!(matches!(
            missing,
            ControlReply::Err {
                code: ErrorCode::NotFound,
                ..
            }
        ));
        let _ = std::fs::remove_file(&db);
        let _ = std::fs::remove_file(&sock);
    }

    #[tokio::test]
    async fn group_senders_resolve_through_member_list_and_misses_are_counted() {
        let db = std::env::temp_dir().join(format!("cym_run_sender_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let store = Arc::new(EngineStore::open(&db).expect("open"));
        let (bridge, _log, tasks) = rpc_bridge("run_sender", member_list_host).await;
        let (event_tx, _events) = broadcast::channel(8);
        let msg = |id: &str, uid: &str| {
            json!({ "msgId": id, "chatType": 2, "peerUid": "900", "senderUid": uid,
                "msgTime": "1700000000",
                "elements": [{ "elementType": 1, "textElement": { "content": "hi" } }] })
        };
        let view = persist_raw_message(&store, &bridge, &event_tx, &msg("880", "u_a"), None, None)
            .await
            .expect("stored");
        assert_eq!(view.sender_uin, Some(1001));
        let dropped = AtomicU64::new(0);
        let gate = Semaphore::new(1);
        persist_inbound(
            &store,
            &bridge,
            &event_tx,
            &msg("881", "u_b"),
            &dropped,
            &gate,
        )
        .await;
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        persist_inbound(
            &store,
            &bridge,
            &event_tx,
            &msg("882", "u_gone"),
            &dropped,
            &gate,
        )
        .await;
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_file(&db);
    }

    /// A delivered group file message, which also yields an upload notice when it is live.
    fn group_file(msg_id: u64, age_secs: i64) -> Value {
        json!({ "msgId": msg_id.to_string(), "chatType": 2, "peerUid": "900", "senderUid": "u_a",
            "senderUin": "1001", "msgTime": (now_ms() / 1000 - age_secs).to_string(),
            "sendStatus": 2, "elements": [{ "elementType": 3, "elementId": "e1", "fileElement": {
                "fileName": "a.txt", "fileSize": "1", "fileUuid": format!("/f{msg_id}") } }] })
    }

    async fn wait_until(reached: impl Fn() -> bool) {
        for _ in 0..200 {
            if reached() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition never reached");
    }

    /// The ids of announced messages and the files of announced uploads.
    fn announced(events: &[ControlEvent]) -> (Vec<u64>, Vec<String>) {
        let mut messages = Vec::new();
        let mut uploads = Vec::new();
        for event in events {
            match event {
                ControlEvent::Message(view) => messages.push(view.native_msg_id),
                ControlEvent::Notice(NoticeEvent::GroupUpload { file_id, .. }) => {
                    uploads.push(file_id.clone());
                }
                _ => {}
            }
        }
        (messages, uploads)
    }

    /// Delivers `missed`, sent `age_secs` ago, then a live message; only the live one may show up.
    async fn expect_missed(rt: &mut EngineRuntime, missed: u64, age_secs: i64) {
        let store = Arc::clone(&rt.store);
        let is_stored = |id| {
            let found = store.messages().onebot_id_for_native(id);
            found.is_ok_and(|id| id.is_some())
        };
        let live = missed + 1;
        let mut events = rt.event_tx.subscribe();
        for (id, age_secs) in [(missed, age_secs), (live, 0)] {
            let raw = group_file(id, age_secs);
            handle_bridge_event(rt, BridgeEvent::RecvMsg { raw });
            wait_until(|| is_stored(id)).await;
        }
        wait_until(|| events.len() >= 2).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let seen = announced(&drain_events(&mut events));
        assert_eq!(seen, (vec![live], vec![format!("/f{live}")]));
        assert!(!store.announced().contains(missed).expect("ledger"));

        let raw = group_file(missed, age_secs);
        handle_bridge_event(rt, BridgeEvent::MsgUpdate { raw });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(announced(&drain_events(&mut events)).0.is_empty());
    }

    #[tokio::test]
    async fn messages_sent_while_offline_are_stored_but_never_announced() {
        let (mut rt, _nicks, base, tasks) = scripted_runtime("backlog", member_list_host).await;
        log_in(&mut rt);
        expect_missed(&mut rt, 801, 60).await;

        rt.live_window = LiveWindow::default();
        rt.live_window.track(true, now_ms() - 3_600_000);
        expect_missed(&mut rt, 803, 20_000).await;

        handle_bridge_event(&mut rt, BridgeEvent::LoginDisconnected);
        handle_bridge_event(&mut rt, BridgeEvent::LoginConnected { fresh: false });
        expect_missed(&mut rt, 805, 60).await;
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn a_missed_message_recalled_while_offline_is_stored_as_recalled() {
        let (mut rt, _nicks, base, tasks) = scripted_runtime("missed", member_list_host).await;
        log_in(&mut rt);
        let mut events = rt.event_tx.subscribe();
        rt.store.park_early_recall(811, json!({ "msgId": "811" }));
        let raw = group_file(811, 3600);
        handle_bridge_event(&mut rt, BridgeEvent::RecvMsg { raw });
        let store = Arc::clone(&rt.store);
        wait_until(|| {
            let id = store.messages().onebot_id_for_native(811).expect("read");
            let view = id.and_then(|id| store.messages().get_by_onebot_id(id).expect("read"));
            view.is_some_and(|view| view.recalled)
        })
        .await;
        assert_eq!(drain_events(&mut events), []);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn updates_of_undelivered_messages_are_not_announced() {
        let (mut rt, _nicks, base, tasks) = scripted_runtime("unsent", member_list_host).await;
        log_in(&mut rt);
        let mut events = rt.event_tx.subscribe();
        let mut sending = group_file(821, 0);
        sending["sendStatus"] = json!(1);
        for raw in [sending, group_file(822, 0)] {
            handle_bridge_event(&mut rt, BridgeEvent::MsgUpdate { raw });
        }
        wait_until(|| events.len() >= 3).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(announced(&drain_events(&mut events)).0, [822]);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn recall_that_outran_its_message_is_announced_after_it() {
        let db = std::env::temp_dir().join(format!("cym_run_early_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let store = Arc::new(EngineStore::open(&db).expect("open"));
        let (bridge, _log, tasks) = rpc_bridge("run_early", member_list_host).await;
        let (event_tx, mut events) = broadcast::channel(8);
        let recall = json!({ "msgId": "890", "operatorUid": "u_b", "operatorUin": "2002" });
        store.park_early_recall(890, recall);
        let raw = json!({ "msgId": "890", "chatType": 2, "peerUid": "900", "senderUid": "u_a",
            "senderUin": "1001", "msgTime": "1700000000",
            "elements": [{ "elementType": 1, "textElement": { "content": "hi" } }] });
        persist_raw_message(&store, &bridge, &event_tx, &raw, None, None)
            .await
            .expect("stored");
        let ControlEvent::Message(message) = events.recv().await.expect("message") else {
            panic!("the message must come first");
        };
        let notice = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("recall in time")
            .expect("recall");
        let expected = ControlEvent::Notice(NoticeEvent::GroupRecall {
            group_id: 900,
            user_id: 1001,
            operator_id: 2002,
            message_id: message.onebot_id,
        });
        assert_eq!(notice, expected);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_file(&db);
    }

    fn card_host(call: &RpcCall) -> Value {
        match call {
            RpcCall::GetMultiMsg { .. } => json!({ "msgList": [{ "msgId": "9001", "chatType": 2,
                "senderUid": "u1", "senderUin": "10001", "msgTime": "1700000000",
                "elements": [{ "elementType": 1, "elementId": "e1",
                    "textElement": { "content": "inner", "atType": 0 } }] }] }),
            _ => json!({}),
        }
    }

    fn card_msg(id: &str) -> Value {
        json!({ "msgId": id, "chatType": 2, "peerUid": "900", "senderUid": "u1",
            "senderUin": "10001", "msgTime": "1700000000",
            "elements": [{ "elementType": 16, "elementId": "e1",
                "multiForwardMsgElement": { "resId": format!("r{id}") } }] })
    }

    fn stored_card_nodes(store: &EngineStore, native: u64) -> Option<usize> {
        let messages = store.messages();
        let id = messages
            .onebot_id_for_native(native)
            .expect("id")
            .expect("stored");
        let view = messages.get_by_onebot_id(id).expect("get").expect("view");
        match &view.segments[0] {
            MessageSegment::Forward { nodes, .. } => nodes.as_ref().map(Vec::len),
            other => panic!("expected a card: {other:?}"),
        }
    }

    #[tokio::test]
    async fn full_forward_gate_stores_cards_unexpanded() {
        let db = std::env::temp_dir().join(format!("cym_run_gate_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let store = Arc::new(EngineStore::open(&db).expect("open"));
        let (bridge, log, tasks) = rpc_bridge("run_gate", card_host).await;
        let (event_tx, _events) = broadcast::channel(8);
        let gate = Semaphore::new(1);
        let dropped = AtomicU64::new(0);
        let held = gate.try_acquire().expect("permit");
        persist_inbound(
            &store,
            &bridge,
            &event_tx,
            &card_msg("700"),
            &dropped,
            &gate,
        )
        .await;
        drop(held);
        persist_inbound(
            &store,
            &bridge,
            &event_tx,
            &card_msg("701"),
            &dropped,
            &gate,
        )
        .await;
        let nodes = (
            stored_card_nodes(&store, 700),
            stored_card_nodes(&store, 701),
        );
        assert_eq!(nodes, (None, Some(1)));
        assert_eq!(card_pulls(&log), 1);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_file(&db);
    }

    fn card_pulls(log: &RpcLog) -> usize {
        let calls = log.lock().expect("log");
        calls
            .iter()
            .filter(|call| matches!(call, RpcCall::GetMultiMsg { .. }))
            .count()
    }

    #[tokio::test]
    async fn a_repeated_record_is_neither_announced_nor_expanded_again() {
        let db = std::env::temp_dir().join(format!("cym_run_repeat_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let store = Arc::new(EngineStore::open(&db).expect("open"));
        let (bridge, log, tasks) = rpc_bridge("run_repeat", card_host).await;
        let (event_tx, mut events) = broadcast::channel(8);
        let raw = card_msg("700");
        let full = Semaphore::new(0);
        for gate in [Some(&full), None] {
            let view = persist_raw_message(&store, &bridge, &event_tx, &raw, None, gate).await;
            assert!(view.is_some());
        }
        assert!(matches!(events.try_recv(), Ok(ControlEvent::Message(_))));
        assert!(events.try_recv().is_err());
        assert_eq!(card_pulls(&log), 0);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn startup_sweeps_copies_staged_by_an_earlier_run() {
        let (base, media_config) = split_dirs("startup_sweep");
        let stale = base.join("cache").join("out_old.png");
        std::fs::write(&stale, b"x").expect("write");
        age_entry(&stale, HOST_READ_GRACE * 2);
        let opts = EngineOptions {
            media_config,
            ..test_engine_options(&base)
        };
        let _opened = open_store(&opts).expect("open");
        assert!(!stale.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn forced_member_pull_is_throttled_per_group() {
        let db = std::env::temp_dir().join(format!("cym_run_force_{}.redb", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let store = EngineStore::open(&db).expect("open");
        let (bridge, log, tasks) = rpc_bridge("run_force", member_list_host).await;
        for group in [555, 555, 556] {
            let reply = fetch_group_members(&store, &bridge, group, true).await;
            assert!(matches!(reply, ControlReply::Ok(_)), "{reply:?}");
        }
        let forces: Vec<bool> = log
            .lock()
            .expect("log")
            .iter()
            .filter_map(|c| match c {
                RpcCall::GetGroupMembers { force, .. } => Some(*force),
                _ => None,
            })
            .collect();
        assert_eq!(forces, [true, false, true]);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn friend_approval_splits_uid_and_request_time() {
        let (name, params) = friend_approval_payload("u_abc|1700000000", true).expect("valid flag");
        assert_eq!(name, "approve_friend_add");
        assert_eq!(params["friend_uid"], "u_abc");
        assert_eq!(params["req_time"], "1700000000");
        assert!(friend_approval_payload("u_abc", true).is_none());
        assert!(friend_approval_payload("|1700000000", true).is_none());
    }

    fn approve_friend(flag: &str, approve: bool, remark: &str) -> GroupAdminAction {
        GroupAdminAction::ApproveFriendAdd {
            flag: flag.into(),
            approve,
            remark: remark.into(),
        }
    }

    #[test]
    fn approved_friend_remark_needs_approval_remark_and_uid() {
        let flag = "u_abc|1700000000";
        assert_eq!(
            approved_friend_remark(&approve_friend(flag, true, "mate")),
            Some(("u_abc".to_string(), "mate".to_string()))
        );
        assert_eq!(
            approved_friend_remark(&approve_friend(flag, false, "mate")),
            None
        );
        assert_eq!(
            approved_friend_remark(&approve_friend(flag, true, "")),
            None
        );
        assert_eq!(
            approved_friend_remark(&approve_friend("u_abc", true, "mate")),
            None
        );
    }

    #[tokio::test]
    async fn friend_approval_applies_remark_then_reports_remark_failure() {
        let base = std::env::temp_dir().join(format!("cym_run_remark_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("mkdir");
        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        let (server, bridge, mut events) = BridgeServer::bind(base.join("b.sock")).expect("bind");
        let srv = tokio::spawn(server.run());
        let (r, mut w) = UnixStream::connect(base.join("b.sock"))
            .await
            .expect("connect")
            .into_split();
        let hello = BridgeFrame::Event(BridgeEvent::Hello { protocol: 1 });
        write_frame(&mut w, &hello).await;
        let _ = events.recv().await;
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let remark_code = Arc::new(AtomicI64::new(0));
        let host = tokio::spawn(serve_friend_admin_host(
            r,
            w,
            Arc::clone(&calls),
            Arc::clone(&remark_code),
        ));
        let flag = "u_abc|1700000000";

        let ok = execute_group_admin(&store, &bridge, approve_friend(flag, true, "mate")).await;
        assert_eq!(ok, ControlReply::Ok(ControlData::Ack));
        let remark_call = RpcCall::ServiceCall {
            service: "buddy".into(),
            fn_name: "setBuddyRemark".into(),
            args: vec![json!({ "uid": "u_abc", "remark": "mate" })],
        };
        assert_eq!(calls.lock().expect("lock").get(1), Some(&remark_call));

        remark_code.store(1, Ordering::Relaxed);
        let failed = execute_group_admin(&store, &bridge, approve_friend(flag, true, "mate")).await;
        assert!(matches!(
            failed,
            ControlReply::Err { code: ErrorCode::HostRejected, ref message }
                if message.contains("friend request approved")
        ));

        calls.lock().expect("lock").clear();
        let bare = execute_group_admin(&store, &bridge, approve_friend(flag, true, "")).await;
        assert_eq!(bare, ControlReply::Ok(ControlData::Ack));
        assert_eq!(calls.lock().expect("lock").len(), 1);
        host.abort();
        srv.abort();
        let _ = std::fs::remove_dir_all(&base);
    }

    async fn serve_friend_admin_host(
        r: tokio::net::unix::OwnedReadHalf,
        mut w: tokio::net::unix::OwnedWriteHalf,
        calls: Arc<StdMutex<Vec<RpcCall>>>,
        remark_code: Arc<AtomicI64>,
    ) {
        let mut reader = BufReader::new(r);
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let frame: BridgeFrame = serde_json::from_str(line.trim()).expect("frame");
            line.clear();
            let BridgeFrame::Call { id, call } = frame else {
                continue;
            };
            let code = match call {
                RpcCall::ServiceCall { .. } => remark_code.load(Ordering::Relaxed),
                _ => 0,
            };
            calls.lock().expect("lock").push(call);
            let data =
                json!({ "result": code, "errMsg": if code == 0 { "" } else { "not friend" } });
            let reply = BridgeFrame::Reply {
                id,
                reply: RpcReply::Ok { data },
            };
            write_frame(&mut w, &reply).await;
        }
    }

    #[test]
    fn group_approval_splits_seq_type_and_group() {
        let params = group_approval_payload("1700000000123456|7|123456", "add", false, "no");
        assert_eq!(params["flag"], "1700000000123456");
        assert_eq!(params["notify_type"], 7);
        assert_eq!(params["group_id"], 123_456);
        assert_eq!(params["reason"], "no");
        assert_eq!(params["doubt"], false);
        let doubtful = group_approval_payload("1700000000123456|7|123456|1", "add", false, "no");
        assert_eq!(doubtful["group_id"], 123_456);
        assert_eq!(doubtful["doubt"], true);
        let bare = group_approval_payload("1700000000123456", "add", true, "");
        assert_eq!(bare["flag"], "1700000000123456");
        assert!(bare["notify_type"].is_null() && bare["group_id"].is_null());
    }

    #[test]
    fn qr_png_accepts_bounded_png_and_rejects_others() {
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend_from_slice(b"IHDR");
        assert!(accept_qr_png(B64.encode(&png)).is_some());
        assert!(accept_qr_png(B64.encode(b"GIF89a....")).is_none());
        assert!(accept_qr_png("not base64!".into()).is_none());
        let mut huge = PNG_SIGNATURE.to_vec();
        huge.resize(MAX_QR_PNG_BYTES + 1, 0);
        assert!(accept_qr_png(B64.encode(&huge)).is_none());
        huge.truncate(MAX_QR_PNG_BYTES);
        assert!(accept_qr_png(B64.encode(&huge)).is_some());
    }

    #[tokio::test]
    async fn dex_payload_is_served_on_a_shared_socket() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncReadExt;

        let base = std::env::temp_dir().join(format!("cym_run_dex_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("mkdir");
        let dex = base.join("payload.bin");
        let payload: &[u8] = b"dex\n035\0body";
        std::fs::write(&dex, payload).expect("write payload");
        let mut opts = test_engine_options(&base);
        opts.bridge_payload = Some(dex);
        opts.bridge_access = SocketAccess::AnyLocalUser;
        let sock = opts.bridge_sock.clone();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(run_engine(opts, rx));

        let mut client = connect_with_retry(&sock).await;
        let mode = std::fs::metadata(&sock).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o666);
        client.write_all(b"B").await.expect("send B");
        let mut frame = Vec::new();
        client.read_to_end(&mut frame).await.expect("read frame");
        assert_eq!(&frame[..4], &(payload.len() as u32).to_le_bytes());
        assert_eq!(&frame[4..], payload);

        let _ = tx.send(true);
        let _ = task.await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn missing_payload_file_fails_engine_start() {
        let base = std::env::temp_dir().join(format!("cym_run_nodex_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("mkdir");
        let mut opts = test_engine_options(&base);
        opts.bridge_payload = Some(base.join("absent.dex"));
        let (_tx, rx) = watch::channel(false);
        let err = run_engine(opts, rx).await.expect_err("absent payload");
        assert!(matches!(err, EngineError::Io(_)));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn upload_reply_reads_file_uuid_from_echo() {
        let raw = json!({ "elements": [{ "fileElement": { "fileUuid": "/f-1" } }] });
        assert_eq!(sent_file_uuid(&raw), Some("/f-1"));
        assert_eq!(sent_file_uuid(&json!({ "elements": [] })), None);
    }

    #[tokio::test]
    async fn send_message_waits_for_confirmation_persists_once_and_returns_onebot_id() {
        let base = std::env::temp_dir().join(format!("cym_run_send_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("mkdir");
        let opts = test_engine_options(&base);
        let (bridge_sock, ctrl_sock) = (opts.bridge_sock.clone(), opts.control_sock.clone());
        let (stop_tx, stop_rx) = watch::channel(false);
        let eng = tokio::spawn(async move { run_engine(opts, stop_rx).await });

        tokio::time::sleep(Duration::from_millis(60)).await;
        let mock = tokio::spawn(serve_mock_send_bridge(bridge_sock));
        tokio::time::sleep(Duration::from_millis(60)).await;

        let client = ControlClient::new(&ctrl_sock);
        let mut events = client.subscribe_events(None).await.expect("subscribe");
        let ob_id = send_hello_and_assert_persisted(&client).await;
        let first = tokio::time::timeout(Duration::from_secs(1), events.next_event())
            .await
            .expect("first")
            .expect("ok");
        assert!(matches!(first, Some(ControlEvent::Message(m)) if m.onebot_id == ob_id));
        assert!(
            tokio::time::timeout(Duration::from_millis(120), events.next_event())
                .await
                .is_err()
        );

        let _ = stop_tx.send(true);
        mock.abort();
        let _ = eng.await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn restored_jobs_wait_for_the_session_while_new_sends_fail_fast() {
        let base = std::env::temp_dir().join(format!("cym_run_restore_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("mkdir");
        let opts = test_engine_options(&base);
        queue_job_for_group(&opts.db_path, 901);
        let (bridge_sock, client) = (
            opts.bridge_sock.clone(),
            ControlClient::new(&opts.control_sock),
        );
        let (stop_tx, stop_rx) = watch::channel(false);
        let eng = tokio::spawn(run_engine(opts, stop_rx));

        let (r, mut w) = connect_with_retry(&bridge_sock).await.into_split();
        let mut frames = BufReader::new(r).lines();
        let hello = BridgeFrame::Event(BridgeEvent::Hello { protocol: 1 });
        write_frame(&mut w, &hello).await;
        let refused = client.request(hello_command()).await;
        assert!(matches!(
            refused,
            Err(ControlError::Remote {
                code: ErrorCode::NotReady,
                ..
            })
        ));
        let early = tokio::time::timeout(OUTBOX_TICK * 3, next_sent_peer(&mut frames)).await;
        assert!(early.is_err(), "sent without a session: {early:?}");

        write_frame(&mut w, &BridgeFrame::Event(BridgeEvent::SessionReady)).await;
        let peer = tokio::time::timeout(Duration::from_secs(2), next_sent_peer(&mut frames))
            .await
            .expect("restored job sent");
        assert_eq!(peer, "901");

        let _ = stop_tx.send(true);
        let _ = eng.await;
        let _ = std::fs::remove_dir_all(&base);
    }

    fn drain_events(rx: &mut broadcast::Receiver<ControlEvent>) -> Vec<ControlEvent> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    fn offline_notices(events: &[ControlEvent]) -> Vec<(u64, &str, &str)> {
        events
            .iter()
            .filter_map(|ev| match ev {
                ControlEvent::Notice(NoticeEvent::BotOffline {
                    user_id,
                    tag,
                    message,
                }) => Some((*user_id, tag.as_str(), message.as_str())),
                _ => None,
            })
            .collect()
    }

    fn signed_in() -> BridgeEvent {
        BridgeEvent::LoginReady {
            uin: "10001".into(),
            uid: "u_self".into(),
        }
    }

    fn log_in(rt: &mut EngineRuntime) {
        for event in [
            BridgeEvent::Hello { protocol: 1 },
            signed_in(),
            BridgeEvent::SessionReady,
        ] {
            handle_bridge_event(rt, event);
        }
        review_presence(rt, Instant::now());
    }

    fn open_login_page(rt: &mut EngineRuntime, fresh: bool) {
        handle_bridge_event(rt, BridgeEvent::Hello { protocol: 1 });
        handle_bridge_event(rt, BridgeEvent::LoginConnected { fresh });
    }

    /// Runs the periodic work at one moment while the host answers in between.
    async fn work_through(rt: &mut EngineRuntime, at: Instant) {
        for _ in 0..10 {
            handle_tick(rt, at);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn active_alerts(rt: &EngineRuntime) -> Vec<String> {
        let alerts = rt.store.alerts().list(AlertFilter::ActiveOnly);
        let keys = alerts.expect("alerts").into_iter().map(|alert| alert.key);
        keys.collect()
    }

    #[tokio::test]
    async fn a_failed_automatic_login_alerts_once_and_a_later_login_closes_the_alert() {
        static LOGINS: AtomicU64 = AtomicU64::new(0);
        let host = |call: &RpcCall| {
            let is_login = matches!(call, RpcCall::QuickLogin { .. });
            LOGINS.fetch_add(u64::from(is_login), Ordering::Relaxed);
            refusing_host(call)
        };
        let (mut rt, _nicks, base, tasks) = scripted_runtime("auto_fail", host).await;
        rt.auto_login = AutoLoginRun::new(AutoLogin::OnlyAccount);
        open_login_page(&mut rt, true);
        work_through(&mut rt, Instant::now() + Duration::from_secs(20)).await;
        assert_eq!(active_alerts(&rt), ["auto_login_failed"]);

        handle_bridge_event(&mut rt, signed_in());
        assert!(active_alerts(&rt).is_empty());

        let tips = "signed in elsewhere".into();
        handle_bridge_event(&mut rt, BridgeEvent::KickedOffline { tips });
        handle_bridge_event(&mut rt, BridgeEvent::LoginConnected { fresh: true });
        work_through(&mut rt, Instant::now() + Duration::from_secs(3600)).await;
        assert_eq!(LOGINS.load(Ordering::Relaxed), 1);
        assert_eq!(active_alerts(&rt), ["kicked_offline"]);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn only_an_untouched_login_page_of_a_new_host_is_signed_in() {
        static QUERIES: AtomicU64 = AtomicU64::new(0);
        let host = |call: &RpcCall| {
            let is_query = matches!(call, RpcCall::GetLoginList);
            QUERIES.fetch_add(u64::from(is_query), Ordering::Relaxed);
            refusing_host(call)
        };
        let (mut rt, _nicks, base, tasks) = scripted_runtime("auto_acted", host).await;
        rt.auto_login = AutoLoginRun::new(AutoLogin::OnlyAccount);
        let later = Instant::now() + Duration::from_secs(20);

        open_login_page(&mut rt, false);
        work_through(&mut rt, later).await;
        let tips = String::new();
        for act in [
            BridgeEvent::QrScanned,
            signed_in(),
            BridgeEvent::KickedOffline { tips },
            BridgeEvent::Disconnected,
        ] {
            let name = format!("{act:?}");
            open_login_page(&mut rt, true);
            handle_bridge_event(&mut rt, act);
            work_through(&mut rt, later).await;
            assert_eq!(QUERIES.load(Ordering::Relaxed), 0, "{name}");
        }
        open_login_page(&mut rt, true);
        let (reply_tx, _reply) = oneshot::channel();
        let command = ControlCommand::QuickLogin {
            uin: "10001".into(),
        };
        handle_control_command(&mut rt, IncomingCommand { command, reply_tx });
        work_through(&mut rt, later).await;
        assert_eq!(QUERIES.load(Ordering::Relaxed), 0);

        open_login_page(&mut rt, true);
        work_through(&mut rt, later).await;
        assert_eq!(QUERIES.load(Ordering::Relaxed), 1);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn a_lasting_drop_is_announced_once_and_a_message_brings_the_account_back() {
        let signals = [
            (BridgeEvent::LoginDisconnected, "link_lost"),
            (
                BridgeEvent::OnlineStatus { online: false },
                "status_offline",
            ),
            (BridgeEvent::SelfStatus { status: 20 }, "status_offline"),
        ];
        let (mut rt, _nicks, base, tasks) = scripted_runtime("drop", member_list_host).await;
        log_in(&mut rt);
        for (signal, tag) in signals {
            let mut events = rt.event_tx.subscribe();
            let start = Instant::now();
            handle_bridge_event(&mut rt, signal);
            review_presence(&mut rt, start);
            assert!(build_status(&rt).online, "{tag} reported without delay");
            review_presence(&mut rt, start + Duration::from_secs(60));
            review_presence(&mut rt, start + Duration::from_secs(61));
            assert!(!build_status(&rt).online);

            let seen = drain_events(&mut events);
            let notices = offline_notices(&seen);
            assert_eq!(notices.len(), 1);
            assert_eq!((notices[0].0, notices[0].1), (10001, tag));
            let alerts = rt.store.alerts().list(AlertFilter::ActiveOnly);
            let alerts = alerts.expect("alerts");
            assert_eq!(alerts.len(), 1);
            assert_eq!(alerts[0].message, notices[0].2);

            handle_bridge_event(&mut rt, BridgeEvent::RecvMsg { raw: json!({}) });
            handle_tick(&mut rt, start + Duration::from_secs(62));
            assert!(build_status(&rt).online, "{tag} did not clear");
        }
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn a_logout_is_announced_at_once_with_the_host_reason() {
        let (mut rt, _nicks, base, tasks) = scripted_runtime("logout", member_list_host).await;
        for (tips, shown) in [("已在别处登录", "已在别处登录"), ("", LOGOUT_WITHOUT_TIPS)]
        {
            log_in(&mut rt);
            assert!(build_status(&rt).online);
            let mut events = rt.event_tx.subscribe();
            handle_bridge_event(&mut rt, BridgeEvent::KickedOffline { tips: tips.into() });
            handle_bridge_event(&mut rt, BridgeEvent::Disconnected);
            let later = Instant::now();
            review_presence(&mut rt, later);
            review_presence(&mut rt, later + Duration::from_secs(120));
            let seen = drain_events(&mut events);
            assert_eq!(offline_notices(&seen), [(10001, "kicked", shown)]);
            assert_eq!(rt.login.offline_tips.as_deref(), Some(shown));
            assert!(!build_status(&rt).online);
        }
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn offline_account_refuses_sends_after_one_trial() {
        let (mut rt, _nicks, base, tasks) = scripted_runtime("trial", member_list_host).await;
        log_in(&mut rt);
        let start = Instant::now();
        handle_bridge_event(&mut rt, BridgeEvent::LoginDisconnected);
        review_presence(&mut rt, start);
        review_presence(&mut rt, start + Duration::from_secs(60));

        let mut send = || {
            let (reply_tx, reply_rx) = oneshot::channel();
            let conversation = ConversationId::Group { group_id: 900 };
            let segments = vec![OutSegment::Text { text: "hi".into() }];
            enqueue_send_and_wait(&mut rt, conversation, segments, None, reply_tx);
            reply_rx
        };
        let mut trial = send();
        let mut refused = send();
        assert!(
            trial.try_recv().is_err(),
            "the trial send answered too early"
        );
        assert!(matches!(
            refused.try_recv(),
            Ok(ControlReply::Err {
                code: ErrorCode::NotReady,
                ..
            })
        ));

        let delivered = SendOutcome {
            conversation: ConversationId::Group { group_id: 900 },
            job_id: 1,
            result: Ok((Some(1), Some(1))),
        };
        finish_outbox_send(&mut rt, delivered);
        review_presence(&mut rt, start + Duration::from_secs(61));
        assert!(build_status(&rt).online);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn job_whose_start_cannot_be_stored_answers_its_waiter() {
        let (mut rt, _nicks, base, tasks) = scripted_runtime("stuck", member_list_host).await;
        let store = Arc::clone(&rt.store);
        rt.login.session_ready = true;
        let conversation = ConversationId::Group { group_id: 900 };
        let segments = vec![OutSegment::Text { text: "hi".into() }];
        let job = rt
            .outbox
            .enqueue(&store, conversation, segments, None, 1)
            .expect("enqueue");
        let (reply_tx, mut reply_rx) = oneshot::channel();
        rt.send_waiters.insert(job.job_id, reply_tx);
        garble_outbox_row(&store, job.job_id);

        pump_outbox(&mut rt);

        assert!(matches!(
            reply_rx.try_recv(),
            Ok(ControlReply::Err {
                code: ErrorCode::Internal,
                ..
            })
        ));
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn media_of_a_listed_file_needs_no_stored_message() {
        let host = |call: &RpcCall| match call {
            RpcCall::ReadFile { .. } => json!({ "data": "SGVsbG8=", "size": 5 }),
            _ => json!({ "filePath": "/device/plan.txt" }),
        };
        let (rt, _nicks, base, tasks) = scripted_runtime("listed", host).await;
        let listed = ListedGroupFile {
            group_id: 700,
            model_id: "42".into(),
            file_name: "plan.txt".into(),
            size: 5,
        };
        rt.store
            .remember_listed_files(vec![("/f-1".into(), listed)]);
        let by_element = |element_id: &str| ControlCommand::GetMedia {
            native_msg_id: LISTED_FILE_MSG_ID,
            element_id: element_id.into(),
        };
        let by_key = |file_key: &str| ControlCommand::GetMediaByFile {
            file_key: file_key.into(),
            out_format: None,
        };
        for known in [by_element("/f-1"), by_key("/f-1")] {
            let served = execute_async_command(&rt.async_ctx(), known).await;
            assert!(matches!(
                served,
                ControlReply::Ok(ControlData::Media(media)) if media.file_name == "plan.txt"
            ));
        }
        for unknown in [by_element("/f-2"), by_key("/f-2")] {
            let refused = execute_async_command(&rt.async_ctx(), unknown).await;
            assert!(matches!(
                refused,
                ControlReply::Err {
                    code: ErrorCode::NotFound,
                    ..
                }
            ));
        }
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn group_list_reads_remark_and_mute_and_can_be_forced() {
        let host = |call: &RpcCall| match call {
            RpcCall::GetGroups { force: true } => json!([{
                "groupCode": "1", "groupName": "g", "remarkName": "work",
                "groupShutupExpireTime": "4294967295", "memberCount": 3, "maxMember": 200,
            }]),
            _ => json!([{ "groupCode": "2", "groupName": "h", "groupShutupExpireTime": "0" }]),
        };
        let (rt, _nicks, base, tasks) = scripted_runtime("groups", host).await;
        let ctx = rt.async_ctx();
        let forced = execute_async_command(&ctx, ControlCommand::GetGroups { no_cache: true });
        let group = GroupInfo {
            group_id: 1,
            group_name: "g".into(),
            remark: "work".into(),
            all_shut: true,
            member_count: 3,
            max_member_count: 200,
        };
        let groups = vec![group];
        assert_eq!(
            forced.await,
            ControlReply::Ok(ControlData::Groups { groups })
        );
        let cached = execute_async_command(&ctx, ControlCommand::GetGroups { no_cache: false });
        let groups = vec![GroupInfo {
            group_id: 2,
            group_name: "h".into(),
            ..GroupInfo::default()
        }];
        assert_eq!(
            cached.await,
            ControlReply::Ok(ControlData::Groups { groups })
        );
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn renaming_the_account_refreshes_its_nickname() {
        let host = |call: &RpcCall| match call {
            RpcCall::GetSelfInfo => json!({ "nickname": "new name" }),
            _ => json!({ "result": 0, "errMsg": "" }),
        };
        let (rt, mut nicks, base, tasks) = scripted_runtime("rename", host).await;
        let rename = ControlCommand::Account(AccountAction::SetSelfProfile {
            nickname: "new name".into(),
            company: String::new(),
            email: String::new(),
            college: String::new(),
            personal_note: String::new(),
            sex: None,
        });
        let reply = execute_async_command(&rt.async_ctx(), rename).await;
        assert!(matches!(reply, ControlReply::Ok(_)), "{reply:?}");
        assert_eq!(nicks.try_recv().as_deref(), Ok("new name"));
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_dir_all(&base);
    }

    async fn scripted_runtime(
        label: &str,
        host: fn(&RpcCall) -> Value,
    ) -> (
        EngineRuntime,
        mpsc::Receiver<String>,
        PathBuf,
        Vec<tokio::task::JoinHandle<()>>,
    ) {
        let label = format!("run_{label}");
        let (base, media) = split_dirs(&label);
        let store = Arc::new(EngineStore::open(&base.join("engine.redb")).expect("open"));
        let (bridge, _log, tasks) = rpc_bridge(&label, host).await;
        let (nick_tx, nicks) = mpsc::channel(1);
        let opts = EngineOptions {
            media_config: media,
            ..test_engine_options(&base)
        };
        let rt = EngineRuntime::new(
            store,
            bridge,
            broadcast::channel(8).0,
            mpsc::channel(1).0,
            nick_tx,
            opts,
        );
        (rt, nicks, base, tasks)
    }

    fn queue_job_for_group(db: &Path, group_id: u64) {
        let store = EngineStore::open(db).expect("open");
        let segments = [OutSegment::Text {
            text: "queued".into(),
        }];
        store
            .outbox()
            .create(ConversationId::Group { group_id }, &segments, None, 1)
            .expect("queue");
    }

    async fn next_sent_peer(
        frames: &mut tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    ) -> String {
        loop {
            let line = frames.next_line().await.expect("read").expect("open");
            let frame: BridgeFrame = serde_json::from_str(&line).expect("frame");
            if let BridgeFrame::Call {
                call: RpcCall::SendMsg { peer, .. },
                ..
            } = frame
            {
                return peer.peer_uid;
            }
        }
    }

    fn hello_command() -> ControlCommand {
        ControlCommand::SendMessage {
            conversation: ConversationId::Group { group_id: 900 },
            segments: vec![OutSegment::Text {
                text: "hello".into(),
            }],
            temp_group_id: None,
        }
    }

    async fn send_hello_and_assert_persisted(client: &ControlClient) -> i32 {
        let sent = client.request(hello_command()).await.expect("send");
        let ControlData::Sent {
            onebot_id: Some(ob_id),
            ..
        } = sent
        else {
            panic!("expected confirmed onebot_id");
        };
        let ControlData::Message(view) = client
            .request(ControlCommand::GetMessage { onebot_id: ob_id })
            .await
            .expect("get_msg")
        else {
            panic!("expected Message");
        };
        assert_eq!((view.native_msg_id, view.sender_uin), (777001, Some(10001)));
        ob_id
    }

    async fn connect_with_retry(sock: &Path) -> UnixStream {
        for _ in 0..50 {
            if let Ok(stream) = UnixStream::connect(sock).await {
                return stream;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("bridge socket never accepted connections");
    }

    fn test_engine_options(base: &std::path::Path) -> EngineOptions {
        EngineOptions {
            db_path: base.join("engine.redb"),
            bridge_sock: base.join("bridge.sock"),
            bridge_payload: None,
            bridge_access: SocketAccess::OwnerOnly,
            bridge_remote_files: false,
            auto_login: AutoLogin::Off,
            control_sock: base.join("control.sock"),
            outbox_config: OutboxConfig::default(),
            media_config: MediaConfig::default(),
            retention: None,
        }
    }

    fn mock_sent_raw() -> Value {
        json!({
            "msgId": "777001", "chatType": 2, "peerUid": "900",
            "senderUid": "u_self", "senderUin": "10001", "sendNickName": "Bot",
            "msgTime": (now_ms() / 1000).to_string(), "sendStatus": 2,
            "elements": [{ "elementType": 1, "elementId": "e1", "textElement": { "content": "hello", "atType": 0 } }]
        })
    }

    async fn serve_mock_send_bridge(sock: PathBuf) {
        let (r, mut w) = UnixStream::connect(&sock)
            .await
            .expect("connect")
            .into_split();
        write_frame(
            &mut w,
            &BridgeFrame::Event(BridgeEvent::Hello { protocol: 1 }),
        )
        .await;
        write_frame(
            &mut w,
            &BridgeFrame::Event(BridgeEvent::LoginReady {
                uin: "10001".into(),
                uid: "u_self".into(),
            }),
        )
        .await;
        write_frame(&mut w, &BridgeFrame::Event(BridgeEvent::SessionReady)).await;
        let mut reader = BufReader::new(r);
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let frame: BridgeFrame = serde_json::from_str(line.trim()).expect("frame");
            line.clear();
            let BridgeFrame::Call {
                id,
                call: RpcCall::SendMsg { .. },
            } = frame
            else {
                continue;
            };
            let raw = mock_sent_raw();
            write_frame(
                &mut w,
                &BridgeFrame::Event(BridgeEvent::MsgUpdate { raw: raw.clone() }),
            )
            .await;
            let data = json!({ "msgId": "777001", "sendStatus": 2, "raw": raw });
            write_frame(
                &mut w,
                &BridgeFrame::Reply {
                    id,
                    reply: RpcReply::Ok { data },
                },
            )
            .await;
        }
    }

    async fn write_frame(w: &mut tokio::net::unix::OwnedWriteHalf, frame: &BridgeFrame) {
        let out = format!("{}\n", serde_json::to_string(frame).expect("json"));
        w.write_all(out.as_bytes()).await.expect("write");
    }
}
