use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use control::{
    AdapterConfig, AdapterKind, AdapterRuntimeStatus, ControlClient, ControlCommand, ControlData,
    ControlEvent, ControlEventStream, LoginStateView, OneBotConfig,
};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{interval, sleep};

use crate::action::{ReplyStyle, run_quick_operation};
use crate::event::{
    encode_heartbeat_event, encode_message_event, encode_notice_event, encode_recall_event,
    encode_request_event,
};
use crate::media_link::{LinkKey, MediaLinks};
use crate::runtime::{
    ReverseSession, build_rws_request, connect_reverse_ws, http_post_client, pump_rws_connection,
    send_http_post,
};
use crate::server::{OneBotState, build_http_router, build_ws_router, default_ws_semaphore};
use crate::session::{drained, stopped};

const HTTP_POST_QUEUE_CAP: usize = 256;
const MAX_HTTP_POST_INFLIGHT: usize = 8;
const MAX_PENDING_QUICK_OPERATIONS: usize = 64;

#[derive(Debug, Clone)]
enum HubSignal {
    Control(Box<ControlEvent>),
}

#[derive(Default)]
struct AdapterErrorState {
    count: u64,
    last: Option<String>,
}

struct RunningAdapter {
    config: AdapterConfig,
    stop_tx: watch::Sender<bool>,
    handle: JoinHandle<()>,
    errors: Arc<StdMutex<AdapterErrorState>>,
}

struct ManagerInner {
    configured: Vec<AdapterConfig>,
    running: HashMap<String, RunningAdapter>,
    last_errors: HashMap<String, String>,
    media_links: Option<MediaLinks>,
}

#[derive(Clone)]
pub struct AdapterManager {
    client: ControlClient,
    link_key: LinkKey,
    http: reqwest::Client,
    signal_tx: broadcast::Sender<HubSignal>,
    self_id_tx: watch::Sender<u64>,
    online_tx: watch::Sender<bool>,
    allowed_ips: Arc<Vec<String>>,
    inner: Arc<Mutex<ManagerInner>>,
}

impl AdapterManager {
    pub fn new(
        client: ControlClient,
        shutdown: watch::Receiver<bool>,
        allowed_ips: Vec<String>,
    ) -> io::Result<Self> {
        let http = http_post_client();
        let (signal_tx, _) = broadcast::channel(256);
        let (self_id_tx, _) = watch::channel(0u64);
        let (online_tx, _) = watch::channel(false);
        let mgr = Self {
            client: client.clone(),
            link_key: LinkKey::generate()?,
            http,
            signal_tx: signal_tx.clone(),
            self_id_tx: self_id_tx.clone(),
            online_tx: online_tx.clone(),
            allowed_ips: Arc::new(allowed_ips),
            inner: Arc::new(Mutex::new(ManagerInner {
                configured: Vec::new(),
                running: HashMap::new(),
                last_errors: HashMap::new(),
                media_links: None,
            })),
        };
        tokio::spawn(run_control_pump(
            client, signal_tx, self_id_tx, online_tx, shutdown,
        ));
        Ok(mgr)
    }

    /// Swaps adapters in its own task, so a caller that goes away cannot leave them half stopped.
    pub async fn reload(&self, adapters: Vec<AdapterConfig>) -> Result<(), String> {
        OneBotConfig::validate_adapters(&adapters)?;
        let manager = self.clone();
        tokio::spawn(async move { manager.swap_adapters(adapters).await })
            .await
            .map_err(|err| format!("adapter reload aborted: {err}"))?
    }

    async fn swap_adapters(&self, adapters: Vec<AdapterConfig>) -> Result<(), String> {
        let media_links =
            media_base(&adapters).map(|base| MediaLinks::new(base, self.link_key.clone()));
        let mut guard = self.inner.lock().await;
        let prev_configured = guard.configured.clone();
        let prev_media_links = guard.media_links.clone();
        let media_changed = media_links != prev_media_links;
        let to_stop = collect_adapters_to_stop(&mut guard.running, &adapters, media_changed);
        let stopped_cfgs: Vec<AdapterConfig> = to_stop.iter().map(|r| r.config.clone()).collect();
        stop_adapters(to_stop).await;

        let mut started_names = Vec::new();
        let mut start_errors = Vec::new();
        for adapter in &adapters {
            if !adapter.enabled || guard.running.contains_key(&adapter.name) {
                continue;
            }
            match self
                .spawn_adapter(adapter.clone(), media_links.clone())
                .await
            {
                Ok(running) => {
                    guard.last_errors.remove(&adapter.name);
                    started_names.push(adapter.name.clone());
                    guard.running.insert(adapter.name.clone(), running);
                }
                Err(err) => {
                    guard.last_errors.insert(adapter.name.clone(), err.clone());
                    start_errors.push(format!("{}: {err}", adapter.name));
                }
            }
        }
        if !start_errors.is_empty() {
            self.rollback_failed_reload(
                &mut guard,
                &started_names,
                &stopped_cfgs,
                &prev_media_links,
            )
            .await;
            guard.configured = prev_configured;
            return Err(start_errors.join("; "));
        }
        guard.configured = adapters;
        guard.media_links = media_links;
        Ok(())
    }

    async fn rollback_failed_reload(
        &self,
        guard: &mut ManagerInner,
        started_names: &[String],
        stopped_cfgs: &[AdapterConfig],
        prev_media_links: &Option<MediaLinks>,
    ) {
        let started = started_names
            .iter()
            .filter_map(|name| guard.running.remove(name))
            .collect();
        stop_adapters(started).await;
        for old in stopped_cfgs {
            if old.enabled
                && !guard.running.contains_key(&old.name)
                && let Ok(restored) = self
                    .spawn_adapter(old.clone(), prev_media_links.clone())
                    .await
            {
                guard.running.insert(old.name.clone(), restored);
            }
        }
    }

    pub async fn current_adapters(&self) -> Vec<AdapterConfig> {
        self.inner.lock().await.configured.clone()
    }

    pub async fn media_links(&self) -> Option<MediaLinks> {
        self.inner.lock().await.media_links.clone()
    }

    pub async fn statuses(&self) -> Vec<AdapterRuntimeStatus> {
        let guard = self.inner.lock().await;
        guard
            .configured
            .iter()
            .map(|cfg| {
                let (running, error_count, last_error) = match guard.running.get(&cfg.name) {
                    Some(r) => {
                        let errs = r.errors.lock().ok();
                        let count = errs.as_ref().map_or(0, |e| e.count);
                        let last = errs.and_then(|e| e.last.clone());
                        (!r.handle.is_finished(), count, last)
                    }
                    None => (
                        false,
                        u64::from(guard.last_errors.contains_key(&cfg.name)),
                        guard.last_errors.get(&cfg.name).cloned(),
                    ),
                };
                AdapterRuntimeStatus {
                    name: cfg.name.clone(),
                    kind: cfg.kind,
                    enabled: cfg.enabled,
                    running,
                    endpoint: cfg.endpoint_label(),
                    format: cfg.format,
                    role: cfg.role,
                    error_count,
                    last_error,
                }
            })
            .collect()
    }

    pub async fn shutdown_all(&self) {
        let mut guard = self.inner.lock().await;
        let running = guard.running.drain().map(|(_, adapter)| adapter).collect();
        stop_adapters(running).await;
    }

    async fn spawn_adapter(
        &self,
        adapter: AdapterConfig,
        media_links: Option<MediaLinks>,
    ) -> Result<RunningAdapter, String> {
        let (stop_tx, stop_rx) = watch::channel(false);
        let errors = Arc::new(StdMutex::new(AdapterErrorState::default()));
        let style = ReplyStyle {
            media_links,
            format: adapter.format,
        };
        let handle = match adapter.kind {
            AdapterKind::HttpServer => {
                self.spawn_http_server(adapter.clone(), style, stop_rx)
                    .await?
            }
            AdapterKind::WsServer => {
                self.spawn_ws_server(adapter.clone(), style, stop_rx)
                    .await?
            }
            AdapterKind::WsClient => {
                self.spawn_ws_client(adapter.clone(), style, Arc::clone(&errors), stop_rx)
            }
            AdapterKind::HttpPost => {
                self.spawn_http_post(adapter.clone(), style, Arc::clone(&errors), stop_rx)
            }
        };
        Ok(RunningAdapter {
            config: adapter,
            stop_tx,
            handle,
            errors,
        })
    }

    async fn spawn_http_server(
        &self,
        adapter: AdapterConfig,
        style: ReplyStyle,
        stop_rx: watch::Receiver<bool>,
    ) -> Result<JoinHandle<()>, String> {
        let addr = adapter.bind_addr();
        let listener = TcpListener::bind(&addr)
            .await
            .map_err(|e| format!("bind {addr}: {e}"))?;
        let (event_tx, _) = broadcast::channel(16);
        let state = OneBotState {
            client: self.client.clone(),
            config: Arc::new(adapter_to_onebot_config(&adapter, &self.allowed_ips)),
            event_tx,
            self_id_rx: self.self_id_tx.subscribe(),
            stop_rx: stop_rx.clone(),
            style,
            ws_sem: default_ws_semaphore(),
        };
        let router = build_http_router(state);
        Ok(tokio::spawn(serve_until_stopped(listener, router, stop_rx)))
    }

    async fn spawn_ws_server(
        &self,
        adapter: AdapterConfig,
        style: ReplyStyle,
        stop_rx: watch::Receiver<bool>,
    ) -> Result<JoinHandle<()>, String> {
        let addr = adapter.bind_addr();
        let listener = TcpListener::bind(&addr)
            .await
            .map_err(|e| format!("bind {addr}: {e}"))?;
        let (event_tx, _) = broadcast::channel(256);
        let feed_handle = tokio::spawn(run_adapter_event_feed(
            adapter.clone(),
            style.clone(),
            self.signal_tx.subscribe(),
            self.self_id_tx.subscribe(),
            self.online_tx.subscribe(),
            event_tx.clone(),
            stop_rx.clone(),
        ));
        let state = OneBotState {
            client: self.client.clone(),
            config: Arc::new(adapter_to_onebot_config(&adapter, &self.allowed_ips)),
            event_tx,
            self_id_rx: self.self_id_tx.subscribe(),
            stop_rx: stop_rx.clone(),
            style,
            ws_sem: default_ws_semaphore(),
        };
        let router = build_ws_router(state);
        Ok(tokio::spawn(async move {
            serve_until_stopped(listener, router, stop_rx).await;
            feed_handle.abort();
        }))
    }

    fn spawn_ws_client(
        &self,
        adapter: AdapterConfig,
        style: ReplyStyle,
        errors: Arc<StdMutex<AdapterErrorState>>,
        stop_rx: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        let (event_tx, event_rx) = broadcast::channel(256);
        let feed_handle = tokio::spawn(run_adapter_event_feed(
            adapter.clone(),
            style.clone(),
            self.signal_tx.subscribe(),
            self.self_id_tx.subscribe(),
            self.online_tx.subscribe(),
            event_tx,
            stop_rx.clone(),
        ));
        let link = ReverseLink {
            adapter,
            client: self.client.clone(),
            style,
            errors,
            self_id_rx: self.self_id_tx.subscribe(),
            stop_rx,
        };
        tokio::spawn(async move {
            link_until_stopped(link, event_rx).await;
            feed_handle.abort();
        })
    }

    fn spawn_http_post(
        &self,
        adapter: AdapterConfig,
        style: ReplyStyle,
        errors: Arc<StdMutex<AdapterErrorState>>,
        mut stop_rx: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        let (event_tx, mut event_rx) = broadcast::channel(256);
        let feed_handle = tokio::spawn(run_adapter_event_feed(
            adapter.clone(),
            style.clone(),
            self.signal_tx.subscribe(),
            self.self_id_tx.subscribe(),
            self.online_tx.subscribe(),
            event_tx,
            stop_rx.clone(),
        ));
        let (post_tx, post_rx) = mpsc::channel::<(u64, Vec<u8>)>(HTTP_POST_QUEUE_CAP);
        let target = HttpPostTarget {
            http: self.http.clone(),
            url: adapter.url.clone(),
            secret: adapter.post_secret.clone(),
            errors: Arc::clone(&errors),
            client: self.client.clone(),
            style,
            quick_operations: Arc::new(Semaphore::new(MAX_PENDING_QUICK_OPERATIONS)),
        };
        let worker_handle = tokio::spawn(run_http_post_workers(post_rx, target, stop_rx.clone()));
        let self_id_rx = self.self_id_tx.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    res = event_rx.recv() => match res {
                        Ok(body) => {
                            let self_id = *self_id_rx.borrow();
                            if post_tx.try_send((self_id, body.into_bytes())).is_err() {
                                record_error(&errors, "http post queue full".into());
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
            worker_handle.abort();
            feed_handle.abort();
        })
    }
}

#[derive(Clone)]
struct HttpPostTarget {
    http: reqwest::Client,
    url: String,
    secret: String,
    errors: Arc<StdMutex<AdapterErrorState>>,
    client: ControlClient,
    style: ReplyStyle,
    quick_operations: Arc<Semaphore>,
}

impl HttpPostTarget {
    /// The permit covers only the POST, since a quick operation may wait minutes for the outbox.
    async fn deliver(&self, self_id: u64, body: Vec<u8>, permit: OwnedSemaphorePermit) {
        let event = body.clone();
        let delivery = send_http_post(&self.http, &self.url, &self.secret, self_id, body).await;
        drop(permit);
        let operation = match delivery {
            Ok(operation) => operation,
            Err(err) => return record_error(&self.errors, err),
        };
        clear_last_error(&self.errors);
        if let Some(op) = operation {
            self.apply_quick_operation(&event, &op).await;
        }
    }

    async fn apply_quick_operation(&self, event: &[u8], op: &serde_json::Value) {
        let Ok(_permit) = self.quick_operations.try_acquire() else {
            record_error(&self.errors, "too many pending quick operations".into());
            return;
        };
        let Ok(context) = serde_json::from_slice::<serde_json::Value>(event) else {
            return;
        };
        let resp = run_quick_operation(&self.client, &context, op, &self.style).await;
        if resp.retcode != 0 {
            record_error(
                &self.errors,
                format!("quick operation failed: {}", resp.message),
            );
        }
    }
}

async fn run_http_post_workers(
    mut rx: mpsc::Receiver<(u64, Vec<u8>)>,
    target: HttpPostTarget,
    mut stop_rx: watch::Receiver<bool>,
) {
    let sem = Arc::new(Semaphore::new(MAX_HTTP_POST_INFLIGHT));
    loop {
        tokio::select! {
            _ = stop_rx.changed() => break,
            item = rx.recv() => {
                let Some((self_id, body)) = item else { break };
                let Ok(permit) = Arc::clone(&sem).acquire_owned().await else { break };
                let t = target.clone();
                tokio::spawn(async move { t.deliver(self_id, body, permit).await });
            }
        }
    }
}

fn collect_adapters_to_stop(
    running: &mut HashMap<String, RunningAdapter>,
    desired: &[AdapterConfig],
    media_changed: bool,
) -> Vec<RunningAdapter> {
    let desired_map: HashMap<&str, &AdapterConfig> =
        desired.iter().map(|a| (a.name.as_str(), a)).collect();
    let names_to_stop: Vec<String> = running
        .iter()
        .filter_map(|(name, item)| match desired_map.get(name.as_str()) {
            Some(next) if !media_changed && next.enabled && *next == &item.config => None,
            _ => Some(name.clone()),
        })
        .collect();
    names_to_stop
        .into_iter()
        .filter_map(|name| running.remove(&name))
        .collect()
}

/// Signals every adapter before waiting, so their grace periods overlap.
async fn stop_adapters(adapters: Vec<RunningAdapter>) {
    for adapter in &adapters {
        adapter.stop_tx.send_replace(true);
    }
    for adapter in adapters {
        let _ = adapter.handle.await;
    }
}

/// Graceful shutdown alone would wait forever for a peer that never finishes its request.
async fn serve_until_stopped(
    listener: TcpListener,
    router: Router,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut close_rx = stop_rx.clone();
    let service = router.into_make_service_with_connect_info::<SocketAddr>();
    let serving = axum::serve(listener, service)
        .with_graceful_shutdown(async move { stopped(&mut close_rx).await });
    tokio::select! {
        _ = serving => {}
        () = drained(&mut stop_rx) => {}
    }
}

struct ReverseLink {
    adapter: AdapterConfig,
    client: ControlClient,
    style: ReplyStyle,
    errors: Arc<StdMutex<AdapterErrorState>>,
    self_id_rx: watch::Receiver<u64>,
    stop_rx: watch::Receiver<bool>,
}

async fn link_until_stopped(link: ReverseLink, event_rx: broadcast::Receiver<String>) {
    let mut stop_rx = link.stop_rx.clone();
    tokio::select! {
        () = stopped(&mut stop_rx) => {}
        () = keep_linked(link, event_rx) => {}
    }
}

async fn keep_linked(link: ReverseLink, mut event_rx: broadcast::Receiver<String>) {
    let backoff = Duration::from_millis(link.adapter.reconnect_ms.max(500));
    loop {
        let self_id = *link.self_id_rx.borrow();
        if self_id > 0
            && let Err(err) = run_reverse_session(&link, self_id, &mut event_rx).await
        {
            record_error(&link.errors, err);
        }
        sleep(backoff).await;
    }
}

async fn run_reverse_session(
    link: &ReverseLink,
    self_id: u64,
    event_rx: &mut broadcast::Receiver<String>,
) -> Result<(), String> {
    let adapter = &link.adapter;
    let req = build_rws_request(&adapter.url, &adapter.token, self_id, adapter.role)
        .map_err(|()| "invalid websocket request")?;
    let ws = connect_reverse_ws(req).await?;
    clear_last_error(&link.errors);
    let session = ReverseSession {
        client: link.client.clone(),
        self_id,
        role: adapter.role,
        style: link.style.clone(),
        self_id_rx: link.self_id_rx.clone(),
        stop_rx: link.stop_rx.clone(),
    };
    pump_rws_connection(ws, session, event_rx).await;
    Ok(())
}

fn record_error(errors: &Arc<StdMutex<AdapterErrorState>>, msg: String) {
    if let Ok(mut guard) = errors.lock() {
        guard.count += 1;
        guard.last = Some(msg);
    }
}

/// Keeps the count, so the console still shows how often the link failed.
fn clear_last_error(errors: &Arc<StdMutex<AdapterErrorState>>) {
    if let Ok(mut guard) = errors.lock() {
        guard.last = None;
    }
}

fn adapter_to_onebot_config(adapter: &AdapterConfig, allowed_ips: &[String]) -> OneBotConfig {
    OneBotConfig {
        access_token: adapter.token.clone(),
        post_secret: adapter.post_secret.clone(),
        heartbeat_interval_ms: adapter.heartbeat_ms,
        message_format: adapter.format,
        allowed_ips: allowed_ips.to_vec(),
        ..OneBotConfig::default()
    }
}

fn media_base(adapters: &[AdapterConfig]) -> Option<String> {
    let bind = adapters
        .iter()
        .find(|a| a.enabled && a.kind == AdapterKind::HttpServer)?
        .bind_addr();
    let host_port = bind
        .strip_prefix("0.0.0.0:")
        .map(|p| format!("127.0.0.1:{p}"))
        .or_else(|| bind.strip_prefix("[::]:").map(|p| format!("127.0.0.1:{p}")))
        .unwrap_or(bind);
    Some(format!("http://{host_port}"))
}

async fn run_adapter_event_feed(
    adapter: AdapterConfig,
    style: ReplyStyle,
    mut signal_rx: broadcast::Receiver<HubSignal>,
    self_id_rx: watch::Receiver<u64>,
    online_rx: watch::Receiver<bool>,
    out_tx: broadcast::Sender<String>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let hb_ms = adapter.heartbeat_ms;
    let mut hb_tick = interval(Duration::from_millis(hb_ms.max(1000)));
    loop {
        tokio::select! {
            _ = stop_rx.changed() => return,
            _ = hb_tick.tick(), if hb_ms > 0 => {
                let self_id = *self_id_rx.borrow();
                if self_id > 0 {
                    let hb = encode_heartbeat_event(self_id, hb_ms, *online_rx.borrow(), now_sec());
                    let _ = out_tx.send(hb.to_string());
                }
            }
            res = signal_rx.recv() => match res {
                Ok(HubSignal::Control(ev)) => {
                    let self_id = *self_id_rx.borrow();
                    if let Some(payload) = encode_for_adapter(&ev, self_id, &style, &adapter) {
                        let _ = out_tx.send(payload.to_string());
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    }
}

fn encode_for_adapter(
    ev: &ControlEvent,
    self_id: u64,
    style: &ReplyStyle,
    adapter: &AdapterConfig,
) -> Option<serde_json::Value> {
    match ev {
        ControlEvent::Message(msg) => {
            if !adapter.report_self && self_id > 0 && msg.sender_uin == Some(self_id) {
                return None;
            }
            encode_message_event(msg, self_id, style.media_links.as_ref(), style.format)
        }
        ControlEvent::Recall {
            onebot_id,
            conversation,
            ..
        } => Some(encode_recall_event(
            *onebot_id,
            *conversation,
            self_id,
            now_sec(),
        )),
        ControlEvent::Notice(n) => Some(encode_notice_event(n, self_id, now_sec())),
        ControlEvent::Request(r) => Some(encode_request_event(r, self_id, now_sec())),
        ControlEvent::LoginChanged(_) | ControlEvent::StatusChanged(_) | ControlEvent::Alert(_) => {
            None
        }
    }
}

async fn run_control_pump(
    client: ControlClient,
    signal_tx: broadcast::Sender<HubSignal>,
    self_id_tx: watch::Sender<u64>,
    online_tx: watch::Sender<bool>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut cursor: Option<i32> = None;
    while !*shutdown.borrow() {
        let Some((mut stream, login)) = subscribe_session(&client, cursor).await else {
            tokio::select! {
                _ = shutdown.changed() => return,
                _ = sleep(Duration::from_secs(2)) => continue,
            }
        };
        self_id_tx.send_replace(login.uin.unwrap_or(0));
        online_tx.send_replace(login.online());
        loop {
            tokio::select! {
                _ = shutdown.changed() => return,
                next = stream.next_event() => match next {
                    Ok(Some(ev)) => {
                        match &ev {
                            ControlEvent::LoginChanged(s) => {
                                self_id_tx.send_replace(s.uin.unwrap_or(0));
                                online_tx.send_replace(s.online());
                            }
                            ControlEvent::StatusChanged(st) => {
                                if let Some(u) = st.self_uin {
                                    self_id_tx.send_replace(u);
                                }
                                online_tx.send_replace(st.online);
                            }
                            ControlEvent::Message(m) => {
                                cursor = Some(cursor.map_or(m.onebot_id, |c| c.max(m.onebot_id)));
                            }
                            _ => {}
                        }
                        let _ = signal_tx.send(HubSignal::Control(Box::new(ev)));
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        }
        online_tx.send_replace(false);
    }
}

async fn subscribe_session(
    client: &ControlClient,
    cursor: Option<i32>,
) -> Option<(ControlEventStream, LoginStateView)> {
    let stream = client.subscribe_events(cursor).await.ok()?;
    match client.request(ControlCommand::GetLoginState).await {
        Ok(ControlData::LoginState(login)) => Some((stream, *login)),
        _ => None,
    }
}

fn now_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use futures_util::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UnixListener};
    use tokio::time::timeout;

    use super::*;

    async fn free_port() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        l.local_addr().expect("addr").port()
    }

    fn offline_manager() -> (AdapterManager, watch::Sender<bool>) {
        let (shutdown_tx, shutdown) = watch::channel(false);
        let client = ControlClient::new("/tmp/nonexistent_cym_stop.sock");
        let mgr = AdapterManager::new(client, shutdown, control::local_network_sources())
            .expect("manager");
        (mgr, shutdown_tx)
    }

    #[tokio::test]
    async fn reload_ends_open_forward_ws_sessions() {
        let (mgr, _shutdown_tx) = offline_manager();
        let port = free_port().await;
        let forward = AdapterConfig {
            name: "ws-1".into(),
            kind: AdapterKind::WsServer,
            port,
            ..AdapterConfig::default()
        };
        mgr.reload(vec![forward]).await.expect("start ws-1");
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/"))
            .await
            .expect("connect");

        mgr.reload(Vec::new()).await.expect("stop ws-1");
        let end = timeout(Duration::from_secs(1), ws.next())
            .await
            .expect("session must end with its adapter");
        assert!(!matches!(end, Some(Ok(_))));
    }

    #[tokio::test]
    async fn stalled_requests_are_cut_so_a_reload_can_finish() {
        let (mgr, _shutdown_tx) = offline_manager();
        let port = free_port().await;
        let http = AdapterConfig {
            name: "http-1".into(),
            port,
            ..AdapterConfig::default()
        };
        mgr.reload(vec![http]).await.expect("start http-1");
        let mut peer = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let head = "POST /get_status HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 10\r\n\r\n";
        peer.write_all(head.as_bytes()).await.expect("send head");
        sleep(Duration::from_millis(200)).await;

        timeout(Duration::from_secs(10), mgr.reload(Vec::new()))
            .await
            .expect("reload must not wait for the peer")
            .expect("stop http-1");
        let mut status_line = [0; 12];
        timeout(Duration::from_secs(2), peer.read_exact(&mut status_line))
            .await
            .expect("answered")
            .expect("status line");
        assert_eq!(&status_line, b"HTTP/1.1 503");
    }

    #[tokio::test]
    async fn reload_abandons_a_reverse_peer_that_never_answers_the_handshake() {
        let (mgr, _shutdown_tx) = offline_manager();
        mgr.self_id_tx.send_replace(10001);
        let silent = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let reverse = AdapterConfig {
            name: "rws-1".into(),
            kind: AdapterKind::WsClient,
            url: format!("ws://{}/", silent.local_addr().expect("addr")),
            ..AdapterConfig::default()
        };
        mgr.reload(vec![reverse]).await.expect("start rws-1");
        let _peer = silent.accept().await.expect("dialled");

        timeout(Duration::from_secs(2), mgr.reload(Vec::new()))
            .await
            .expect("reload must not wait for the handshake")
            .expect("stop rws-1");
    }

    async fn post_receiver(posts: Arc<Semaphore>, answer: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let reply = move || {
            posts.add_permits(1);
            async move { answer }
        };
        let app = Router::new().route("/", axum::routing::post(reply));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}/")
    }

    fn post_target(url: String, sock: &Path) -> HttpPostTarget {
        HttpPostTarget {
            http: http_post_client(),
            url,
            secret: String::new(),
            errors: Arc::default(),
            client: ControlClient::new(sock),
            style: ReplyStyle::default(),
            quick_operations: Arc::new(Semaphore::new(MAX_PENDING_QUICK_OPERATIONS)),
        }
    }

    #[tokio::test]
    async fn a_delivered_post_drops_the_last_error() {
        let url = post_receiver(Arc::new(Semaphore::new(0)), "").await;
        let target = post_target(url, Path::new("/tmp/nonexistent_cym_mgr.sock"));
        record_error(&target.errors, "refused".into());
        let permit = Arc::new(Semaphore::new(1)).acquire_owned().await;
        let body = br#"{"post_type":"message"}"#.to_vec();
        target.deliver(1, body, permit.expect("permit")).await;
        let errors = target.errors.lock().expect("errors");
        assert_eq!((errors.count, errors.last.as_deref()), (1, None));
    }

    #[tokio::test]
    async fn unanswered_quick_operations_leave_room_for_further_posts() {
        let sock = std::env::temp_dir().join(format!("cym_mgr_quick_{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let _silent_engine = UnixListener::bind(&sock).expect("bind");
        let posts = Arc::new(Semaphore::new(0));
        let url = post_receiver(Arc::clone(&posts), r#"{"reply":"hi"}"#).await;
        let target = post_target(url, &sock);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let (post_tx, post_rx) = mpsc::channel(HTTP_POST_QUEUE_CAP);
        tokio::spawn(run_http_post_workers(post_rx, target, stop_rx));

        let event = br#"{"post_type":"message","message_type":"private","user_id":7}"#;
        for _ in 0..20 {
            post_tx.send((1, event.to_vec())).await.expect("queued");
        }
        let _all_posted = timeout(Duration::from_secs(5), posts.acquire_many(20))
            .await
            .expect("every event must be posted")
            .expect("open semaphore");
    }

    #[tokio::test]
    async fn a_reconnected_reverse_link_drops_its_last_error() {
        let (mgr, _shutdown_tx) = offline_manager();
        mgr.self_id_tx.send_replace(10001);
        let port = free_port().await;
        let reverse = AdapterConfig {
            name: "rws-1".into(),
            kind: AdapterKind::WsClient,
            url: format!("ws://127.0.0.1:{port}/"),
            reconnect_ms: 500,
            ..AdapterConfig::default()
        };
        mgr.reload(vec![reverse]).await.expect("start rws-1");
        sleep(Duration::from_millis(200)).await;
        assert!(mgr.statuses().await[0].last_error.is_some());

        let listener = TcpListener::bind(("127.0.0.1", port)).await.expect("bind");
        let (peer, _) = timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("redialled")
            .expect("accept");
        let _ws = tokio_tungstenite::accept_async(peer)
            .await
            .expect("handshake");
        sleep(Duration::from_millis(200)).await;
        let status = mgr.statuses().await.remove(0);
        assert_eq!(status.last_error, None);
        assert!(status.error_count > 0);
    }

    #[tokio::test]
    async fn hot_reloads_http_adapter_releases_port_and_rejects_invalid_config() {
        let (stop_tx, stop_rx) = watch::channel(false);
        let mgr = AdapterManager::new(
            ControlClient::new("/tmp/nonexistent_cym_mgr.sock"),
            stop_rx,
            control::local_network_sources(),
        )
        .expect("manager");

        let port1 = free_port().await;
        let port2 = free_port().await;

        let a1 = AdapterConfig {
            name: "http-1".into(),
            kind: AdapterKind::HttpServer,
            host: "127.0.0.1".into(),
            port: port1,
            ..AdapterConfig::default()
        };
        mgr.reload(vec![a1.clone()]).await.expect("start http-1");

        let client = reqwest::Client::new();
        let ok1 = client
            .get(format!("http://127.0.0.1:{port1}/get_version_info"))
            .send()
            .await
            .expect("http1");
        assert_eq!(ok1.status(), 200);

        let invalid = AdapterConfig {
            name: "".into(),
            ..a1.clone()
        };
        assert!(mgr.reload(vec![invalid]).await.is_err());
        let still_ok = client
            .get(format!("http://127.0.0.1:{port1}/get_version_info"))
            .send()
            .await
            .expect("still running");
        assert_eq!(still_ok.status(), 200);

        let a2 = AdapterConfig { port: port2, ..a1 };
        mgr.reload(vec![a2]).await.expect("rebind http-1");
        let link = mgr.media_links().await.expect("links").url(7, "e1");
        let moved = format!("http://127.0.0.1:{port2}/media/7/e1?");
        assert!(link.starts_with(&moved), "{link}");
        assert!(TcpListener::bind(("127.0.0.1", port1)).await.is_ok());
        let ok2 = client
            .get(format!("http://127.0.0.1:{port2}/get_version_info"))
            .send()
            .await
            .expect("http2");
        assert_eq!(ok2.status(), 200);

        mgr.shutdown_all().await;
        let _ = stop_tx.send(true);
    }

    #[tokio::test]
    async fn rolls_back_previous_adapter_when_reload_bind_fails() {
        let (stop_tx, stop_rx) = watch::channel(false);
        let mgr = AdapterManager::new(
            ControlClient::new("/tmp/nonexistent_cym_rb.sock"),
            stop_rx,
            control::local_network_sources(),
        )
        .expect("manager");
        let port = free_port().await;
        let initial = AdapterConfig {
            name: "http-1".into(),
            kind: AdapterKind::HttpServer,
            host: "127.0.0.1".into(),
            port,
            ..AdapterConfig::default()
        };
        mgr.reload(vec![initial]).await.expect("start");

        let busy = TcpListener::bind("127.0.0.1:0").await.expect("busy");
        let busy_port = busy.local_addr().expect("busy addr").port();
        let bad = AdapterConfig {
            name: "http-1".into(),
            kind: AdapterKind::HttpServer,
            host: "127.0.0.1".into(),
            port: busy_port,
            ..AdapterConfig::default()
        };
        assert!(mgr.reload(vec![bad]).await.is_err());

        let resp = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/get_version_info"))
            .send()
            .await
            .expect("rolled back");
        assert_eq!(resp.status(), 200);
        drop(busy);
        mgr.shutdown_all().await;
        let _ = stop_tx.send(true);
    }
}
