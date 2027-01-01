use std::path::{Path, PathBuf};
use std::sync::Arc;

use control::{
    AdapterConfig, AdapterRuntimeStatus, ControlClient, CymothoaConfig, MessageFormat,
    OneBotConfig, fill_listener_tokens,
};
use onebot::{AdapterManager, ReplyStyle, dispatch_action};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use webui::hooks::{ActionRunner, BoxFuture, NetworkAdmin};

use crate::load_config_strict;

/// Bridges WebUI `/network` adapter edits to `AdapterManager` and atomic `config.toml` saves.
#[derive(Clone)]
pub struct LiveNetworkAdmin {
    manager: AdapterManager,
    /// Adapters as last read from or written to `config.toml`.
    saved: Arc<Mutex<Vec<AdapterConfig>>>,
    config_path: Option<PathBuf>,
    generated_token: String,
}

impl LiveNetworkAdmin {
    pub fn new(
        manager: AdapterManager,
        saved: Vec<AdapterConfig>,
        config_path: Option<PathBuf>,
        generated_token: String,
    ) -> Self {
        Self {
            manager,
            saved: Arc::new(Mutex::new(saved)),
            config_path,
            generated_token,
        }
    }

    async fn reload_and_save(&self, adapters: Vec<AdapterConfig>) -> Result<(), String> {
        let mut saved = self.saved.lock().await;
        let Some(path) = &self.config_path else {
            return self.manager.reload(adapters).await;
        };
        let mut config = load_with_adapters(path, &saved, &self.generated_token)?;
        self.manager.reload(adapters.clone()).await?;
        config.onebot.adapters = Some(adapters.clone());
        save_config_atomic(path, &config)?;
        *saved = adapters;
        Ok(())
    }
}

impl NetworkAdmin for LiveNetworkAdmin {
    fn statuses(&self) -> BoxFuture<'_, Vec<AdapterRuntimeStatus>> {
        Box::pin(async move { self.manager.statuses().await })
    }

    fn adapters(&self) -> BoxFuture<'_, Vec<AdapterConfig>> {
        Box::pin(async move { self.manager.current_adapters().await })
    }

    /// Runs in its own task, so a closed browser tab cannot leave an edit applied but unsaved.
    fn apply_adapters(
        &self,
        mut adapters: Vec<AdapterConfig>,
    ) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            fill_listener_tokens(&mut adapters, &self.generated_token);
            OneBotConfig::validate_adapters(&adapters)?;
            let admin = self.clone();
            tokio::spawn(async move { admin.reload_and_save(adapters).await })
                .await
                .map_err(|err| format!("adapter edit aborted: {err}"))?
        })
    }
}

/// Re-reads the config file, refusing when its adapters differ from `expected`.
fn load_with_adapters(
    path: &Path,
    expected: &[AdapterConfig],
    generated_token: &str,
) -> Result<CymothoaConfig, String> {
    let config = load_config_strict(Some(path))?;
    let mut on_disk = config.onebot.effective_adapters();
    fill_listener_tokens(&mut on_disk, generated_token);
    if on_disk != expected {
        return Err("配置文件中的适配器已在控制台之外修改，重启服务后方可继续编辑".into());
    }
    Ok(config)
}

/// Bridges WebUI `/debug` arbitrary OneBot action calls directly to `onebot::dispatch_action`.
pub struct OneBotActionRunner {
    client: ControlClient,
    manager: AdapterManager,
}

impl OneBotActionRunner {
    pub fn new(client: ControlClient, manager: AdapterManager) -> Self {
        Self { client, manager }
    }
}

impl ActionRunner for OneBotActionRunner {
    fn execute(&self, action: String, params: Value) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            let style = ReplyStyle {
                media_links: self.manager.media_links().await,
                format: MessageFormat::Array,
            };
            let resp = dispatch_action(&self.client, &action, &params, &style).await;
            serde_json::to_value(resp).unwrap_or_else(|_| {
                json!({
                    "status": "failed",
                    "retcode": 1500,
                    "data": null,
                    "message": "failed to serialize response",
                })
            })
        })
    }
}

/// Atomically persists `config.toml` with 0600 permissions via sibling temp file and rename.
pub fn save_config_atomic(path: &Path, cfg: &CymothoaConfig) -> Result<(), String> {
    use std::fs::{OpenOptions, Permissions};
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let serialized = toml::to_string_pretty(cfg).map_err(|e| format!("serialize config: {e}"))?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    let tmp = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| format!("write temp config: {e}"))?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(serialized.as_bytes())?;
        file.set_permissions(Permissions::from_mode(0o600))?;
        file.sync_all()
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write temp config: {e}"));
    }
    drop(file);
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename config: {e}")
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use control::{AdapterKind, WsRole};
    use tokio::sync::watch;

    use super::*;

    fn disabled_adapter(name: &str) -> AdapterConfig {
        AdapterConfig {
            name: name.into(),
            enabled: false,
            ..AdapterConfig::default()
        }
    }

    fn seeded_admin(dir: &Path) -> (LiveNetworkAdmin, CymothoaConfig, watch::Sender<bool>) {
        std::fs::create_dir_all(dir).expect("create test dir");
        let path = dir.join("config.toml");
        let mut cfg = CymothoaConfig::default();
        cfg.onebot.adapters = Some(vec![disabled_adapter("first")]);
        save_config_atomic(&path, &cfg).expect("seed config");
        let (shutdown_tx, shutdown) = watch::channel(false);
        let client = ControlClient::new(dir.join("absent.sock"));
        let admin = LiveNetworkAdmin::new(
            AdapterManager::new(client, shutdown, Vec::new()).expect("manager"),
            cfg.onebot.effective_adapters(),
            Some(path),
            "generated".into(),
        );
        (admin, cfg, shutdown_tx)
    }

    #[tokio::test]
    async fn an_abandoned_console_edit_is_still_saved() {
        let dir = std::env::temp_dir().join(format!("cym_admin_drop_{}", std::process::id()));
        let (admin, _cfg, _shutdown_tx) = seeded_admin(&dir);
        let held = admin.saved.lock().await;
        let edit = admin.apply_adapters(Vec::new());
        let abandoned = tokio::time::timeout(Duration::from_millis(50), edit).await;
        assert!(abandoned.is_err());
        drop(held);
        assert!(admin.saved.lock().await.is_empty());
        let on_disk = load_config_strict(Some(&dir.join("config.toml"))).expect("read");
        assert!(on_disk.onebot.effective_adapters().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn console_edits_never_overwrite_outside_changes_to_the_config_file() {
        let dir = std::env::temp_dir().join(format!("cym_admin_{}", std::process::id()));
        let path = dir.join("config.toml");
        let (admin, mut cfg, _shutdown_tx) = seeded_admin(&dir);

        cfg.webui.password = "rotated".into();
        save_config_atomic(&path, &cfg).expect("rotate the password by hand");
        let removed = admin.apply_adapters(Vec::new()).await;
        assert_eq!(removed, Ok(()));
        let mut on_disk = load_config_strict(Some(&path)).expect("read after removal");
        assert_eq!(on_disk.webui.password, "rotated");
        assert!(on_disk.onebot.effective_adapters().is_empty());

        on_disk.onebot.adapters = Some(vec![disabled_adapter("by-hand")]);
        save_config_atomic(&path, &on_disk).expect("edit the adapters by hand");
        let refused = admin.apply_adapters(vec![disabled_adapter("console")]);
        assert!(refused.await.is_err());
        let kept = load_config_strict(Some(&path)).expect("read after refusal");
        assert_eq!(kept, on_disk);
        assert!(admin.adapters().await.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trips_config_toml_atomically_with_adapters() {
        let dir = std::env::temp_dir().join(format!("cym_cfg_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");

        let mut cfg = CymothoaConfig::default();
        cfg.onebot.adapters = Some(vec![AdapterConfig {
            name: "rws-main".into(),
            kind: AdapterKind::WsClient,
            url: "ws://127.0.0.1:8080/onebot/v11/ws".into(),
            role: WsRole::Universal,
            heartbeat_ms: 12_000,
            ..AdapterConfig::default()
        }]);
        save_config_atomic(&path, &cfg).expect("save atomic");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let raw = std::fs::read_to_string(&path).expect("read");
        let parsed: CymothoaConfig = toml::from_str(&raw).expect("parse");
        assert_eq!(parsed.onebot.adapters, cfg.onebot.adapters);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }
}
