use std::path::{Path, PathBuf};
use std::sync::Arc;

use control::{
    AdapterConfig, AdapterRuntimeStatus, ControlClient, CymothoaConfig, OneBotConfig,
    fill_listener_tokens,
};
use onebot::{AdapterManager, dispatch_action};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use webui::hooks::{ActionRunner, BoxFuture, NetworkAdmin};

/// Bridges WebUI `/network` adapter edits to `AdapterManager` and atomic `config.toml` saves.
pub struct LiveNetworkAdmin {
    manager: AdapterManager,
    config: Arc<Mutex<CymothoaConfig>>,
    config_path: Option<PathBuf>,
    generated_token: String,
}

impl LiveNetworkAdmin {
    pub fn new(
        manager: AdapterManager,
        config: CymothoaConfig,
        config_path: Option<PathBuf>,
        generated_token: String,
    ) -> Self {
        Self {
            manager,
            config: Arc::new(Mutex::new(config)),
            config_path,
            generated_token,
        }
    }
}

impl NetworkAdmin for LiveNetworkAdmin {
    fn statuses(&self) -> BoxFuture<'_, Vec<AdapterRuntimeStatus>> {
        Box::pin(async move { self.manager.statuses().await })
    }

    fn adapters(&self) -> BoxFuture<'_, Vec<AdapterConfig>> {
        Box::pin(async move { self.manager.current_adapters().await })
    }

    fn apply_adapters(
        &self,
        mut adapters: Vec<AdapterConfig>,
    ) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            fill_listener_tokens(&mut adapters, &self.generated_token);
            OneBotConfig::validate_adapters(&adapters)?;
            self.manager.reload(adapters.clone()).await?;
            let mut guard = self.config.lock().await;
            guard.onebot.adapters = adapters;
            if let Some(path) = &self.config_path {
                save_config_atomic(path, &guard)?;
            }
            Ok(())
        })
    }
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
            let media_base = self.manager.media_base().await;
            let resp = dispatch_action(&self.client, &action, &params, media_base.as_deref()).await;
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
    use control::{AdapterKind, WsRole};

    use super::*;

    #[test]
    fn round_trips_config_toml_atomically_with_adapters() {
        let dir = std::env::temp_dir().join(format!("cym_cfg_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");

        let mut cfg = CymothoaConfig::default();
        cfg.onebot.adapters = vec![AdapterConfig {
            name: "rws-main".into(),
            kind: AdapterKind::WsClient,
            url: "ws://127.0.0.1:8080/onebot/v11/ws".into(),
            role: WsRole::Universal,
            heartbeat_ms: 12_000,
            ..AdapterConfig::default()
        }];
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
