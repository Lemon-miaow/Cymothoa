use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use control::{
    AdapterConfig, AdapterKind, AdapterRuntimeStatus, ControlClient, ControlCommand, ControlData,
    ControlEvent, OneBotConfig,
};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore, broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{interval, sleep};

use crate::event::{
    encode_heartbeat_event, encode_message_event, encode_notice_event, encode_recall_event,
    encode_request_event,
};
use crate::runtime::{build_rws_request, pump_rws_connection, send_http_post};
use crate::server::{OneBotState, build_http_router, build_ws_router, default_ws_semaphore};

const HTTP_POST_QUEUE_CAP: usize = 256;
const MAX_HTTP_POST_INFLIGHT: usize = 8;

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
    media_base: Option<String>,
}

/// Manages OneBot v11 transport adapters with zero-restart diff-based hot reload.
#[derive(Clone)]
pub struct AdapterManager {
    client: ControlClient,
    http: reqwest::Client,
    signal_tx: broadcast::Sender<HubSignal>,
    self_id_tx: watch::Sender<u64>,
    ready_tx: watch::Sender<bool>,
    allowed_ips: Arc<Vec<String>>,
    inner: Arc<Mutex<ManagerInner>>,
}

impl AdapterManager {
    pub fn new(
        client: ControlClient,
        shutdown: watch::Receiver<bool>,
        allowed_ips: Vec<String>,
    ) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let (signal_tx, _) = broadcast::channel(256);
        let (self_id_tx, _) = watch::channel(0u64);
        let (ready_tx, _) = watch::channel(false);
        let mgr = Self {
            client: client.clone(),
            http,
            signal_tx: signal_tx.clone(),
            self_id_tx: self_id_tx.clone(),
            ready_tx: ready_tx.clone(),
            allowed_ips: Arc::new(allowed_ips),
            inner: Arc::new(Mutex::new(ManagerInner {
                configured: Vec::new(),
                running: HashMap::new(),
                last_errors: HashMap::new(),
                media_base: None,
            })),
        };
        tokio::spawn(run_control_pump(
            client, signal_tx, self_id_tx, ready_tx, shutdown,
        ));
        mgr
    }

    /// Validates and hot-reloads adapters, refreshing media URLs and rolling back on bind failure.
    pub async fn reload(&self, adapters: Vec<AdapterConfig>) -> Result<(), String> {
        OneBotConfig::validate_adapters(&adapters)?;
        let media_base = compute_media_base(&adapters);
        let mut guard = self.inner.lock().await;
        let prev_configured = guard.configured.clone();
        let prev_media_base = guard.media_base.clone();
        let media_changed = media_base != prev_media_base;
        let to_stop = collect_adapters_to_stop(&mut guard.running, &adapters, media_changed);
        let stopped_cfgs: Vec<AdapterConfig> =
            to_stop.iter().map(|(_, r)| r.config.clone()).collect();
        for (_, running) in to_stop {
            let _ = running.stop_tx.send(true);
            let _ = running.handle.await;
        }

        let mut started_names = Vec::new();
        let mut start_errors = Vec::new();
        for adapter in &adapters {
            if !adapter.enabled || guard.running.contains_key(&adapter.name) {
                continue;
            }
            match self
                .spawn_adapter(adapter.clone(), media_base.clone())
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
                &prev_media_base,
            )
            .await;
            guard.configured = prev_configured;
            return Err(start_errors.join("; "));
        }
        guard.configured = adapters;
        guard.media_base = media_base;
        Ok(())
    }

    async fn rollback_failed_reload(
        &self,
        guard: &mut ManagerInner,
        started_names: &[String],
        stopped_cfgs: &[AdapterConfig],
        prev_media_base: &Option<String>,
    ) {
        for name in started_names {
            if let Some(running) = guard.running.remove(name) {
                let _ = running.stop_tx.send(true);
                let _ = running.handle.await;
            }
        }
        for old in stopped_cfgs {
            if old.enabled
                && !guard.running.contains_key(&old.name)
                && let Ok(restored) = self
                    .spawn_adapter(old.clone(), prev_media_base.clone())
                    .await
            {
                guard.running.insert(old.name.clone(), restored);
            }
        }
    }

    pub async fn current_adapters(&self) -> Vec<AdapterConfig> {
        self.inner.lock().await.configured.clone()
    }

    pub async fn media_base(&self) -> Option<String> {
        self.inner.lock().await.media_base.clone()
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
        let drained: Vec<_> = guard.running.drain().collect();
        for (_, running) in drained {
            let _ = running.stop_tx.send(true);
            let _ = running.handle.await;
        }
    }

    async fn spawn_adapter(
        &self,
        adapter: AdapterConfig,
        media_base: Option<String>,
    ) -> Result<RunningAdapter, String> {
        let (stop_tx, stop_rx) = watch::channel(false);
        let errors = Arc::new(StdMutex::new(AdapterErrorState::default()));
        let handle = match adapter.kind {
            AdapterKind::HttpServer => {
                self.spawn_http_server(adapter.clone(), media_base, stop_rx)
                    .await?
            }
            AdapterKind::WsServer => {
                self.spawn_ws_server(adapter.clone(), media_base, stop_rx)
                    .await?
            }
            AdapterKind::WsClient => {
                self.spawn_ws_client(adapter.clone(), media_base, Arc::clone(&errors), stop_rx)
            }
            AdapterKind::HttpPost => {
                self.spawn_http_post(adapter.clone(), media_base, Arc::clone(&errors), stop_rx)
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
        media_base: Option<String>,
        mut stop_rx: watch::Receiver<bool>,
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
            media_base,
            ws_sem: default_ws_semaphore(),
        };
        let router = build_http_router(state);
        Ok(tokio::spawn(async move {
            let svc = router.into_make_service_with_connect_info::<SocketAddr>();
            let _ = axum::serve(listener, svc)
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.changed().await;
                })
                .await;
        }))
    }

    async fn spawn_ws_server(
        &self,
        adapter: AdapterConfig,
        media_base: Option<String>,
        mut stop_rx: watch::Receiver<bool>,
    ) -> Result<JoinHandle<()>, String> {
        let addr = adapter.bind_addr();
        let listener = TcpListener::bind(&addr)
            .await
            .map_err(|e| format!("bind {addr}: {e}"))?;
        let (event_tx, _) = broadcast::channel(256);
        let feed_handle = tokio::spawn(run_adapter_event_feed(
            adapter.clone(),
            media_base.clone(),
            self.signal_tx.subscribe(),
            self.self_id_tx.subscribe(),
            self.ready_tx.subscribe(),
            event_tx.clone(),
            stop_rx.clone(),
        ));
        let state = OneBotState {
            client: self.client.clone(),
            config: Arc::new(adapter_to_onebot_config(&adapter, &self.allowed_ips)),
            event_tx,
            self_id_rx: self.self_id_tx.subscribe(),
            media_base,
            ws_sem: default_ws_semaphore(),
        };
        let router = build_ws_router(state);
        Ok(tokio::spawn(async move {
            let svc = router.into_make_service_with_connect_info::<SocketAddr>();
            let _ = axum::serve(listener, svc)
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.changed().await;
                })
                .await;
            feed_handle.abort();
        }))
    }

    fn spawn_ws_client(
        &self,
        adapter: AdapterConfig,
        media_base: Option<String>,
        errors: Arc<StdMutex<AdapterErrorState>>,
        stop_rx: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        let (event_tx, event_rx) = broadcast::channel(256);
        let feed_handle = tokio::spawn(run_adapter_event_feed(
            adapter.clone(),
            media_base.clone(),
            self.signal_tx.subscribe(),
            self.self_id_tx.subscribe(),
            self.ready_tx.subscribe(),
            event_tx,
            stop_rx.clone(),
        ));
        let client = self.client.clone();
        let self_id_rx = self.self_id_tx.subscribe();
        tokio::spawn(run_ws_client_loop(
            adapter,
            client,
            media_base,
            errors,
            event_rx,
            self_id_rx,
            stop_rx,
            feed_handle,
        ))
    }

    fn spawn_http_post(
        &self,
        adapter: AdapterConfig,
        media_base: Option<String>,
        errors: Arc<StdMutex<AdapterErrorState>>,
        mut stop_rx: watch::Receiver<bool>,
    ) -> JoinHandle<()> {
        let (event_tx, mut event_rx) = broadcast::channel(256);
        let feed_handle = tokio::spawn(run_adapter_event_feed(
            adapter.clone(),
            media_base,
            self.signal_tx.subscribe(),
            self.self_id_tx.subscribe(),
            self.ready_tx.subscribe(),
            event_tx,
            stop_rx.clone(),
        ));
        let (post_tx, post_rx) = mpsc::channel::<(u64, Vec<u8>)>(HTTP_POST_QUEUE_CAP);
        let target = HttpPostTarget {
            http: self.http.clone(),
            url: adapter.url.clone(),
            secret: adapter.post_secret.clone(),
            errors: Arc::clone(&errors),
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
                tokio::spawn(async move {
                    let _permit = permit;
                    if send_http_post(&t.http, &t.url, &t.secret, self_id, body).await.is_err() {
                        record_error(&t.errors, "http post delivery failed".into());
                    }
                });
            }
        }
    }
}

fn collect_adapters_to_stop(
    running: &mut HashMap<String, RunningAdapter>,
    desired: &[AdapterConfig],
    media_changed: bool,
) -> Vec<(String, RunningAdapter)> {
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
        .filter_map(|name| running.remove(&name).map(|r| (name, r)))
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn run_ws_client_loop(
    adapter: AdapterConfig,
    client: ControlClient,
    media_base: Option<String>,
    errors: Arc<StdMutex<AdapterErrorState>>,
    mut event_rx: broadcast::Receiver<String>,
    mut self_id_rx: watch::Receiver<u64>,
    mut stop_rx: watch::Receiver<bool>,
    feed_handle: JoinHandle<()>,
) {
    let backoff = Duration::from_millis(adapter.reconnect_ms.max(500));
    while !*stop_rx.borrow() {
        let self_id = *self_id_rx.borrow();
        if self_id > 0 {
            try_connect_rws(
                &adapter,
                &client,
                self_id,
                media_base.as_deref(),
                &errors,
                &mut event_rx,
                &mut self_id_rx,
                &mut stop_rx,
            )
            .await;
        }
        tokio::select! {
            _ = stop_rx.changed() => break,
            _ = sleep(backoff) => {}
        }
    }
    feed_handle.abort();
}

#[allow(clippy::too_many_arguments)]
async fn try_connect_rws(
    adapter: &AdapterConfig,
    client: &ControlClient,
    self_id: u64,
    media_base: Option<&str>,
    errors: &Arc<StdMutex<AdapterErrorState>>,
    event_rx: &mut broadcast::Receiver<String>,
    self_id_rx: &mut watch::Receiver<u64>,
    stop_rx: &mut watch::Receiver<bool>,
) {
    let Ok(req) = build_rws_request(&adapter.url, &adapter.token, self_id, adapter.role) else {
        record_error(errors, "invalid websocket request".into());
        return;
    };
    match tokio_tungstenite::connect_async(req).await {
        Ok((ws, _)) => {
            pump_rws_connection(
                ws,
                client,
                self_id,
                adapter.role,
                media_base,
                event_rx,
                self_id_rx,
                stop_rx,
            )
            .await;
        }
        Err(err) => record_error(errors, err.to_string()),
    }
}

fn record_error(errors: &Arc<StdMutex<AdapterErrorState>>, msg: String) {
    if let Ok(mut guard) = errors.lock() {
        guard.count += 1;
        guard.last = Some(msg);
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

fn compute_media_base(adapters: &[AdapterConfig]) -> Option<String> {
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
    media_base: Option<String>,
    mut signal_rx: broadcast::Receiver<HubSignal>,
    self_id_rx: watch::Receiver<u64>,
    ready_rx: watch::Receiver<bool>,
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
                    let hb = encode_heartbeat_event(self_id, hb_ms, *ready_rx.borrow(), now_sec());
                    let _ = out_tx.send(hb.to_string());
                }
            }
            res = signal_rx.recv() => match res {
                Ok(HubSignal::Control(ev)) => {
                    let self_id = *self_id_rx.borrow();
                    if let Some(payload) = encode_for_adapter(&ev, self_id, media_base.as_deref(), &adapter) {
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
    media_base: Option<&str>,
    adapter: &AdapterConfig,
) -> Option<serde_json::Value> {
    match ev {
        ControlEvent::Message(msg) => {
            if !adapter.report_self && self_id > 0 && msg.sender_uin == Some(self_id) {
                return None;
            }
            encode_message_event(msg, self_id, media_base, adapter.format)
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
    ready_tx: watch::Sender<bool>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut cursor: Option<i32> = None;
    while !*shutdown.borrow() {
        let Ok(mut stream) = client.subscribe_events(cursor).await else {
            tokio::select! {
                _ = shutdown.changed() => return,
                _ = sleep(Duration::from_secs(2)) => continue,
            }
        };
        if let Ok(ControlData::LoginState(s)) = client.request(ControlCommand::GetLoginState).await
        {
            let _ = self_id_tx.send(s.uin.unwrap_or(0));
            let _ = ready_tx.send(s.session_ready);
        }
        loop {
            tokio::select! {
                _ = shutdown.changed() => return,
                next = stream.next_event() => match next {
                    Ok(Some(ev)) => {
                        match &ev {
                            ControlEvent::LoginChanged(s) => {
                                let _ = self_id_tx.send(s.uin.unwrap_or(0));
                                let _ = ready_tx.send(s.session_ready);
                            }
                            ControlEvent::StatusChanged(st) => {
                                if let Some(u) = st.self_uin {
                                    let _ = self_id_tx.send(u);
                                }
                                let _ = ready_tx.send(st.session_ready);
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
    use tokio::net::TcpListener;

    use super::*;

    async fn free_port() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        l.local_addr().expect("addr").port()
    }

    #[tokio::test]
    async fn hot_reloads_http_adapter_releases_port_and_rejects_invalid_config() {
        let (stop_tx, stop_rx) = watch::channel(false);
        let mgr = AdapterManager::new(
            ControlClient::new("/tmp/nonexistent_cym_mgr.sock"),
            stop_rx,
            control::local_network_sources(),
        );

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

        // Invalid reload must be rejected without stopping http-1.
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

        // Move http-1 from port1 to port2; port1 must be released and media_base updated.
        let a2 = AdapterConfig { port: port2, ..a1 };
        mgr.reload(vec![a2]).await.expect("rebind http-1");
        assert_eq!(
            mgr.media_base().await.as_deref(),
            Some(format!("http://127.0.0.1:{port2}").as_str())
        );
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
        );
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
