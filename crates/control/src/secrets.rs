use serde::{Deserialize, Serialize};

use crate::config::{AdapterConfig, AdapterKind, CymothoaConfig, WebUiConfig, is_loopback_bind};

/// Credentials generated once per data dir for listeners left without one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedSecrets {
    pub webui_password: String,
    pub onebot_token: String,
}

impl CymothoaConfig {
    /// Fills empty credentials on non-loopback listeners with generated ones.
    pub fn fill_missing_secrets(&mut self, secrets: &GeneratedSecrets) {
        self.webui.fill_missing_password(&secrets.webui_password);
        let mut adapters = self.onebot.effective_adapters();
        if fill_listener_tokens(&mut adapters, &secrets.onebot_token) {
            self.onebot.adapters = Some(adapters);
        }
    }
}

impl WebUiConfig {
    fn fill_missing_password(&mut self, generated: &str) {
        if is_loopback_bind(&self.bind) || !self.password.trim().is_empty() {
            return;
        }
        self.password = generated.to_owned();
    }
}

impl AdapterConfig {
    pub fn fill_missing_token(&mut self, generated: &str) -> bool {
        let listens = matches!(self.kind, AdapterKind::HttpServer | AdapterKind::WsServer);
        if !listens || is_loopback_bind(&self.bind_addr()) || !self.token.trim().is_empty() {
            return false;
        }
        self.token = generated.to_owned();
        true
    }
}

pub fn fill_listener_tokens(adapters: &mut [AdapterConfig], generated: &str) -> bool {
    let mut filled = false;
    for adapter in adapters {
        filled |= adapter.fill_missing_token(generated);
    }
    filled
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secrets() -> GeneratedSecrets {
        GeneratedSecrets {
            webui_password: "gen-pass".into(),
            onebot_token: "gen-token".into(),
        }
    }

    fn token_of(cfg: &CymothoaConfig, name: &str) -> Option<String> {
        let adapters = cfg.onebot.effective_adapters();
        let adapter = adapters.into_iter().find(|a| a.name == name)?;
        Some(adapter.token)
    }

    #[test]
    fn loopback_defaults_stay_untouched() {
        let mut cfg = CymothoaConfig::default();
        cfg.fill_missing_secrets(&secrets());
        assert_eq!(cfg, CymothoaConfig::default());
    }

    #[test]
    fn exposed_listeners_get_generated_secrets_and_pass_validation() {
        let mut cfg = CymothoaConfig::default();
        cfg.webui.bind = "0.0.0.0:3000".into();
        cfg.onebot.http_bind = Some("0.0.0.0:5700".into());
        cfg.onebot.ws_reverse_urls = vec!["ws://10.0.0.2:8080/ws".into()];
        assert!(cfg.validate_security().is_err());

        cfg.fill_missing_secrets(&secrets());
        assert_eq!(cfg.webui.password, "gen-pass");
        assert_eq!(token_of(&cfg, "default-http").as_deref(), Some("gen-token"));
        assert_eq!(token_of(&cfg, "default-ws").as_deref(), Some(""));
        assert_eq!(token_of(&cfg, "legacy-rws-1").as_deref(), Some(""));
        assert!(cfg.validate_security().is_ok());
    }

    #[test]
    fn explicit_secrets_win_over_generated_ones() {
        let mut cfg = CymothoaConfig::default();
        cfg.webui.bind = "0.0.0.0:3000".into();
        cfg.webui.password = "mine".into();
        cfg.onebot.http_bind = Some("0.0.0.0:5700".into());
        cfg.onebot.access_token = "own-token".into();
        let before = cfg.clone();
        cfg.fill_missing_secrets(&secrets());
        assert_eq!(cfg, before);
        assert_eq!(token_of(&cfg, "default-http").as_deref(), Some("own-token"));
    }
}
