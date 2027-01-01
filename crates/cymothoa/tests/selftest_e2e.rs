use std::time::Duration;

use control::{MediaConfig, OutboxConfig};
use engine::{EngineOptions, run_engine};
use tokio::sync::watch;

#[tokio::test]
async fn selftest_suite_passes_against_live_engine() {
    let base = std::env::temp_dir().join(format!("cym_e2e_{}", std::process::id()));
    std::fs::create_dir_all(&base).expect("mkdir");
    let opts = EngineOptions {
        db_path: base.join("engine.redb"),
        bridge_sock: base.join("bridge.sock"),
        bridge_payload: None,
        bridge_access: engine::SocketAccess::OwnerOnly,
        bridge_remote_files: false,
        auto_login: engine::AutoLogin::Off,
        control_sock: base.join("control.sock"),
        outbox_config: OutboxConfig::default(),
        media_config: MediaConfig::default(),
        retention: None,
    };
    let ctrl_sock = opts.control_sock.clone();
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move { run_engine(opts, rx).await });

    tokio::time::sleep(Duration::from_millis(80)).await;
    let report = selftest::run_suite(&ctrl_sock)
        .await
        .expect("selftest passes");
    assert_eq!(report.passed.len(), 5);

    let _ = tx.send(true);
    let _ = task.await;
    let _ = std::fs::remove_dir_all(&base);
}
