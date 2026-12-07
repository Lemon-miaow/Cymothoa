use std::future::Future;
use std::pin::Pin;

use control::{AdapterConfig, AdapterRuntimeStatus, OneBotConfig};
use serde_json::{Value, json};
use tokio::sync::Mutex;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Abstraction for querying and hot-reloading OneBot adapters without sibling crate dependencies.
pub trait NetworkAdmin: Send + Sync {
    fn statuses(&self) -> BoxFuture<'_, Vec<AdapterRuntimeStatus>>;
    fn adapters(&self) -> BoxFuture<'_, Vec<AdapterConfig>>;
    fn apply_adapters(&self, adapters: Vec<AdapterConfig>) -> BoxFuture<'_, Result<(), String>>;
}

/// Abstraction for invoking OneBot v11 actions from WebUI `/debug`.
pub trait ActionRunner: Send + Sync {
    fn execute(&self, action: String, params: Value) -> BoxFuture<'_, Value>;
}

/// In-memory `NetworkAdmin` used in tests or when no live `AdapterManager` is attached.
pub struct StaticNetworkAdmin {
    adapters: Mutex<Vec<AdapterConfig>>,
}

impl StaticNetworkAdmin {
    pub fn from_config(cfg: &OneBotConfig) -> Self {
        Self {
            adapters: Mutex::new(cfg.effective_adapters()),
        }
    }
}

impl NetworkAdmin for StaticNetworkAdmin {
    fn statuses(&self) -> BoxFuture<'_, Vec<AdapterRuntimeStatus>> {
        Box::pin(async move {
            self.adapters
                .lock()
                .await
                .iter()
                .map(|a| AdapterRuntimeStatus {
                    name: a.name.clone(),
                    kind: a.kind,
                    enabled: a.enabled,
                    running: a.enabled,
                    endpoint: a.endpoint_label(),
                    format: a.format,
                    role: a.role,
                    error_count: 0,
                    last_error: None,
                })
                .collect()
        })
    }

    fn adapters(&self) -> BoxFuture<'_, Vec<AdapterConfig>> {
        Box::pin(async move { self.adapters.lock().await.clone() })
    }

    fn apply_adapters(&self, adapters: Vec<AdapterConfig>) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            OneBotConfig::validate_adapters(&adapters)?;
            *self.adapters.lock().await = adapters;
            Ok(())
        })
    }
}

/// Fallback `ActionRunner` returning explicit 1501 when not wired to an OneBot dispatcher.
pub struct UnwiredActionRunner;

impl ActionRunner for UnwiredActionRunner {
    fn execute(&self, action: String, _params: Value) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            json!({
                "status": "failed",
                "retcode": 1501,
                "data": null,
                "message": format!("action runner unavailable for {action}"),
            })
        })
    }
}
