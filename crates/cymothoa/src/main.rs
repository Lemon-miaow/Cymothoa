//! Single-binary entrypoint for supervisor, engine, selftest, and database tools.

mod hooks;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use control::{ControlClient, CymothoaConfig, GeneratedSecrets, HostKind, allows_any_source};
use engine::silk::{SilkMode, convert_silk};
use engine::{AlertFilter, EngineError, EngineOptions, EngineStore, SocketAccess, run_engine};
use onebot::AdapterManager;
use supervisor::{
    BRIDGE_SOCK_ENV, LogRing, SupervisorRuntime, WATCH_BRIDGE_DEX, ensure_signed_by,
    load_or_create_secrets, run_supervisor,
};
use tokio::net::TcpListener;
use tokio::sync::watch;
use webui::{WebUiState, build_router as build_webui_router};

const ADAPTER_STOP_TIMEOUT: Duration = Duration::from_secs(5);

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        eprintln!(
            "usage: cymothoa <supervisor|engine|db|selftest|bridge-probe|silk|check-package|--version> [args]"
        );
        return ExitCode::FAILURE;
    };

    match cmd {
        "--version" => {
            println!("{}", control::VERSION);
            ExitCode::SUCCESS
        }
        "bridge-probe" => run_bridge_probe_cmd(args.get(1).cloned()).await,
        "engine" => run_engine_cmd(&args[1..]).await,
        "supervisor" => run_supervisor_cmd(&args[1..]).await,
        "selftest" => run_selftest_cmd(&args[1..]).await,
        "db" => run_db_cmd(&args[1..]),
        "silk" => run_silk_cmd(&args[1..]),
        "check-package" => run_check_package_cmd(&args[1..]),
        other => {
            eprintln!("unknown subcommand: {other}");
            ExitCode::FAILURE
        }
    }
}

fn run_silk_cmd(args: &[String]) -> ExitCode {
    let mode = args.first().and_then(|m| SilkMode::parse(m));
    let (Some(mode), Some(input), Some(output)) = (mode, args.get(1), args.get(2)) else {
        eprintln!("usage: cymothoa silk <encode|decode> <input> <output>");
        return ExitCode::FAILURE;
    };
    match convert_silk(mode, Path::new(input), Path::new(output)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn run_check_package_cmd(args: &[String]) -> ExitCode {
    let (config, apk) = match args {
        [apk] if !apk.starts_with('-') => (None, apk),
        [flag, config, apk] if flag == "--config" => (Some(Path::new(config)), apk),
        _ => {
            eprintln!("usage: cymothoa check-package [--config <path>] <apk>");
            return ExitCode::FAILURE;
        }
    };
    let checked = load_config_strict(config).and_then(|cfg| {
        let mut file = std::fs::File::open(apk).map_err(|e| e.to_string())?;
        ensure_signed_by(&mut file, &cfg.watch.apk_signer_sha256).map_err(|e| e.to_string())
    });
    match checked {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{apk}: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run_bridge_probe_cmd(sock_arg: Option<String>) -> ExitCode {
    let Some(sock_path) = sock_arg else {
        eprintln!("usage: cymothoa bridge-probe <sock-path>");
        return ExitCode::FAILURE;
    };
    if let Err(err) = engine::run_bridge_probe(PathBuf::from(sock_path)).await {
        eprintln!("bridge-probe error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

async fn run_engine_cmd(args: &[String]) -> ExitCode {
    let cfg = match load_config_strict(flag_value(args, "--config").as_deref()) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("config error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let mut media_cfg = cfg.media.clone();
    media_cfg.cache_dir = Some(cfg.media.resolved_cache_dir(&cfg.data_dir));
    let (bridge_payload, bridge_access) = bridge_flavor(&cfg);
    let opts = EngineOptions {
        db_path: flag_value(args, "--db").unwrap_or_else(|| cfg.data_dir.join("engine.redb")),
        bridge_sock: flag_value(args, "--bridge-sock")
            .or_else(|| std::env::var_os(BRIDGE_SOCK_ENV).map(PathBuf::from))
            .unwrap_or_else(|| cfg.data_dir.join("bridge.sock")),
        bridge_payload,
        bridge_access,
        bridge_remote_files: matches!(cfg.host.kind, HostKind::Watch),
        auto_login: (&cfg.host).into(),
        control_sock: flag_value(args, "--control-sock")
            .unwrap_or_else(|| cfg.data_dir.join("control.sock")),
        outbox_config: cfg.outbox,
        media_config: media_cfg,
        retention: cfg.storage.retention(),
    };
    if let Err(err) = secure_engine_dirs(&opts) {
        eprintln!("{err}");
        return ExitCode::FAILURE;
    }
    let rx = spawn_shutdown_watcher();
    if let Err(err) = run_engine(opts, rx).await {
        eprintln!("engine error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn secure_engine_dirs(opts: &EngineOptions) -> Result<(), String> {
    let mut private_files = vec![
        ("data dir", &opts.db_path),
        ("socket dir", &opts.control_sock),
    ];
    if opts.bridge_access == SocketAccess::OwnerOnly {
        private_files.push(("socket dir", &opts.bridge_sock));
    }
    for (kind, file) in private_files {
        if let Some(parent) = file.parent() {
            ensure_private_data_dir(parent).map_err(|err| format!("{kind} error: {err}"))?;
        }
    }
    Ok(())
}

// The watch host runs under another uid inside the device, behind a supervisor-made 0711 dir.
fn bridge_flavor(cfg: &CymothoaConfig) -> (Option<PathBuf>, SocketAccess) {
    match cfg.host.kind {
        HostKind::Desktop => (None, SocketAccess::OwnerOnly),
        HostKind::Watch => (
            Some(cfg.watch.artifact_dir.join(WATCH_BRIDGE_DEX)),
            SocketAccess::AnyLocalUser,
        ),
    }
}

fn load_supervisor_config(
    config_path: Option<&Path>,
) -> Result<(CymothoaConfig, GeneratedSecrets), String> {
    let mut config = load_config_strict(config_path)?;
    ensure_private_data_dir(&config.data_dir)?;
    let secrets = load_or_create_secrets(&config.data_dir).map_err(|e| e.to_string())?;
    config.fill_missing_secrets(&secrets);
    config.validate_security()?;
    report_generated_secrets(&config, &secrets);
    warn_open_sources(&config);
    Ok((config, secrets))
}

fn report_generated_secrets(cfg: &CymothoaConfig, secrets: &GeneratedSecrets) {
    if cfg.webui.password == secrets.webui_password {
        eprintln!("generated console password: {}", secrets.webui_password);
    }
    let adapters = cfg.onebot.effective_adapters();
    if adapters.iter().any(|a| a.token == secrets.onebot_token) {
        eprintln!("generated onebot access token: {}", secrets.onebot_token);
    }
}

fn warn_open_sources(cfg: &CymothoaConfig) {
    let lists = [
        ("webui.allowed_ips", &cfg.webui.allowed_ips),
        ("onebot.allowed_ips", &cfg.onebot.allowed_ips),
    ];
    for (field, entries) in lists {
        if allows_any_source(entries) {
            eprintln!("warning: {field} accepts connections from any address");
        }
    }
}

async fn run_supervisor_cmd(args: &[String]) -> ExitCode {
    let config_path = flag_value(args, "--config");
    let (config, secrets) = match load_supervisor_config(config_path.as_deref()) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("config error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let Ok(self_bin) = std::env::current_exe() else {
        eprintln!("failed to resolve current binary path");
        return ExitCode::FAILURE;
    };
    let control_sock = config.data_dir.join("control.sock");
    let logs = LogRing::new(500);
    let shutdown = spawn_shutdown_watcher();
    let (manager, tasks) = match bind_and_spawn_services(
        &config,
        config_path.as_deref(),
        &control_sock,
        &secrets.onebot_token,
        logs.clone(),
        &shutdown,
    )
    .await
    {
        Ok(v) => v,
        Err(err) => {
            eprintln!("bind error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let rt = SupervisorRuntime {
        config,
        config_path,
        self_bin,
        control_sock,
        logs,
    };
    let res = run_supervisor(rt, shutdown).await;
    stop_adapters(&manager).await;
    for t in tasks {
        t.abort();
    }
    if let Err(err) = res {
        eprintln!("supervisor error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

// A peer stalled inside a request holds a graceful shutdown open forever.
async fn stop_adapters(manager: &AdapterManager) {
    let stopped = tokio::time::timeout(ADAPTER_STOP_TIMEOUT, manager.shutdown_all()).await;
    if stopped.is_err() {
        eprintln!("adapters did not stop in time");
    }
}

async fn bind_and_spawn_services(
    cfg: &CymothoaConfig,
    config_path: Option<&Path>,
    control_sock: &Path,
    generated_token: &str,
    logs: LogRing,
    shutdown: &watch::Receiver<bool>,
) -> Result<(AdapterManager, Vec<tokio::task::JoinHandle<()>>), String> {
    let client = ControlClient::new(control_sock);
    let manager = AdapterManager::new(
        client.clone(),
        shutdown.clone(),
        cfg.onebot.allowed_ips.clone(),
    )
    .map_err(|e| format!("media link key: {e}"))?;
    manager.reload(cfg.onebot.effective_adapters()).await?;

    let ui_l = TcpListener::bind(&cfg.webui.bind)
        .await
        .map_err(|e| format!("{}: {e}", cfg.webui.bind))?;
    let net_admin = Arc::new(hooks::LiveNetworkAdmin::new(
        manager.clone(),
        cfg.onebot.effective_adapters(),
        config_path.map(Path::to_path_buf),
        generated_token.to_owned(),
    ));
    let action_runner = Arc::new(hooks::OneBotActionRunner::new(
        client.clone(),
        manager.clone(),
    ));
    let ui_state = WebUiState::with_runtime(client, Arc::new(cfg.clone()), logs)
        .with_hooks(net_admin, action_runner);
    let ui_handle = spawn_bound_server(ui_l, build_webui_router(ui_state), shutdown.clone());
    Ok((manager, vec![ui_handle]))
}

fn spawn_bound_server(
    listener: TcpListener,
    router: axum::Router,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let svc = router.into_make_service_with_connect_info::<SocketAddr>();
        let _ = axum::serve(listener, svc)
            .with_graceful_shutdown(async move {
                let _ = shutdown.changed().await;
            })
            .await;
    })
}

fn spawn_shutdown_watcher() -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        let ctrl_c = tokio::signal::ctrl_c();
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = ctrl_c => {}
            _ = async {
                if let Some(s) = sigterm.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
        let _ = tx.send(true);
    });
    rx
}

async fn run_selftest_cmd(args: &[String]) -> ExitCode {
    let sock = flag_value(args, "--control-sock")
        .unwrap_or_else(|| PathBuf::from("/tmp/cym_control.sock"));
    let target_group = match parse_target_group(args) {
        Ok(group) => group,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    let opts = selftest::SelftestOptions {
        control_sock: sock,
        target_group,
    };
    match selftest::run_suite_with_options(&opts).await {
        Ok(report) => {
            println!("selftest passed: {} checks", report.passed.len());
            for name in report.passed {
                println!("  [PASS] {name}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("selftest failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn parse_target_group(args: &[String]) -> Result<Option<u64>, String> {
    let Some(at) = args.iter().position(|arg| arg == "--target-group") else {
        return Ok(None);
    };
    match args.get(at + 1).map(|value| value.parse::<u64>()) {
        Some(Ok(group)) => Ok(Some(group)),
        Some(Err(_)) | None => Err("--target-group expects a numeric group id".into()),
    }
}

fn run_db_cmd(args: &[String]) -> ExitCode {
    if args.first().map(String::as_str) != Some("dump") {
        eprintln!("usage: cymothoa db dump <db-path>");
        return ExitCode::FAILURE;
    }
    let Some(path) = args.get(1) else {
        eprintln!("usage: cymothoa db dump <db-path>");
        return ExitCode::FAILURE;
    };
    match count_rows(Path::new(path)) {
        Ok(counts) => {
            println!("{counts}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{path}: {err}");
            ExitCode::FAILURE
        }
    }
}

fn count_rows(path: &Path) -> Result<String, EngineError> {
    // Opening a missing path creates an empty database.
    if !path.is_file() {
        return Err(EngineError::NotFound("database file".into()));
    }
    let store = EngineStore::open(path)?;
    let messages = store.messages().count()?;
    let outbox = store.outbox().list(usize::MAX)?.len();
    let alerts = store.alerts().list(AlertFilter::IncludeAcked)?.len();
    Ok(format!(
        "messages={messages} outbox={outbox} alerts={alerts}"
    ))
}

fn flag_value(args: &[String], flag: &str) -> Option<PathBuf> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| PathBuf::from(&w[1]))
}

fn ensure_private_data_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if dir != Path::new("/tmp") && dir != Path::new("/var/tmp") {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    Ok(())
}

fn load_config_strict(path: Option<&Path>) -> Result<CymothoaConfig, String> {
    let Some(p) = path else {
        return Ok(CymothoaConfig::default());
    };
    let raw = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
    toml::from_str(&raw).map_err(|e| format!("{}: {e}", p.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTAINER_CONFIG: &str = include_str!("../../../deploy/docker/config.toml");

    #[test]
    fn container_config_starts_with_generated_secrets_and_reuses_them() {
        let dir = std::env::temp_dir().join(format!("cym_boot_{}", std::process::id()));
        let data_dir = dir.join("data");
        let config_path = dir.join("config.toml");
        std::fs::create_dir_all(&dir).expect("create test dir");
        let raw = CONTAINER_CONFIG.replace("/var/lib/cymothoa", &data_dir.to_string_lossy());
        std::fs::write(&config_path, raw).expect("write test config");

        let (cfg, secrets) = load_supervisor_config(Some(&config_path)).expect("first boot");
        assert_eq!(cfg.webui.password, secrets.webui_password);
        assert_eq!(secrets.webui_password.len(), 32);
        let adapters = cfg.onebot.effective_adapters();
        assert!(!adapters.is_empty());
        assert!(adapters.iter().all(|a| a.token == secrets.onebot_token));

        let (_, again) = load_supervisor_config(Some(&config_path)).expect("second boot");
        assert_eq!(again.webui_password, secrets.webui_password);
        assert_eq!(again.onebot_token, secrets.onebot_token);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn target_group_is_optional_but_never_silently_dropped() {
        let parse = |line: &str| {
            let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            parse_target_group(&args)
        };
        assert_eq!(parse("--control-sock /run/c.sock"), Ok(None));
        assert_eq!(parse("--target-group 123456"), Ok(Some(123_456)));
        assert!(parse("--target-group 12345O").is_err());
        assert!(parse("--target-group").is_err());
    }

    #[test]
    fn dumping_a_missing_database_fails_without_creating_it() {
        let dir = std::env::temp_dir().join(format!("cym_dump_{}", std::process::id()));
        assert!(count_rows(&dir.join("engine.redb")).is_err());
        assert!(!dir.exists());
    }
}
