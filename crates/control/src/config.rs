use std::collections::HashSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::events::MessageFormat;
use crate::source::{local_network_sources, validate_sources};
use crate::types::OutboxConfig;

/// Returns true when the bind address targets a loopback interface.
pub fn is_loopback_bind(bind: &str) -> bool {
    let host = split_host_port(bind).map(|(h, _)| h).unwrap_or_else(|| {
        bind.trim()
            .trim_matches(|c| c == '[' || c == ']')
            .to_string()
    });
    let host = host.trim();
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Returns true when an HTTP Host header value names a loopback address.
pub fn is_loopback_host(host_header: &str) -> bool {
    is_loopback_bind(host_header)
}

/// Returns true when a `Sec-Fetch-Site` value marks a request started by another origin.
pub fn is_foreign_fetch_site(sec_fetch_site: &str) -> bool {
    let site = sec_fetch_site.trim();
    !(site.eq_ignore_ascii_case("same-origin") || site.eq_ignore_ascii_case("none"))
}

/// Returns true for empty credentials or untouched `config.example.toml` placeholders.
pub fn is_weak_secret(secret: &str) -> bool {
    let trimmed = secret.trim();
    trimmed.is_empty() || is_placeholder_secret(trimmed)
}

fn is_placeholder_secret(secret: &str) -> bool {
    secret.trim().starts_with("replace-with-")
}

impl CymothoaConfig {
    /// Rejects example placeholders anywhere and weak credentials beyond loopback.
    pub fn validate_security(&self) -> Result<(), String> {
        if is_placeholder_secret(&self.webui.password) {
            return Err("webui password still holds the example placeholder".into());
        }
        if !is_loopback_bind(&self.webui.bind) && is_weak_secret(&self.webui.password) {
            return Err(format!(
                "webui bind '{}' requires a strong non-empty password",
                self.webui.bind
            ));
        }
        validate_sources("webui.allowed_ips", &self.webui.allowed_ips)?;
        validate_sources("onebot.allowed_ips", &self.onebot.allowed_ips)?;
        self.media.validate_dirs(&self.data_dir)?;
        if self.host.kind == HostKind::Watch {
            self.watch.validate()?;
        }
        OneBotConfig::validate_adapters(&self.onebot.effective_adapters())
    }
}

/// Top-level runtime configuration shared by supervisor, engine, onebot, and webui.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CymothoaConfig {
    pub data_dir: PathBuf,
    pub loader: LoaderConfig,
    pub host: HostConfig,
    pub watch: WatchConfig,
    pub outbox: OutboxConfig,
    pub media: MediaConfig,
    pub storage: StorageConfig,
    pub onebot: OneBotConfig,
    pub webui: WebUiConfig,
}

impl Default for CymothoaConfig {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("/var/lib/cymothoa"),
            loader: LoaderConfig::default(),
            host: HostConfig::default(),
            watch: WatchConfig::default(),
            outbox: OutboxConfig::default(),
            media: MediaConfig::default(),
            storage: StorageConfig::default(),
            onebot: OneBotConfig::default(),
            webui: WebUiConfig::default(),
        }
    }
}

/// Message database limits; `retain_days` unset or 0 keeps every message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    pub retain_days: Option<u32>,
}

impl StorageConfig {
    /// Returns the retention window when pruning is enabled.
    pub fn retention(&self) -> Option<std::time::Duration> {
        let days = self.retain_days.filter(|d| *d > 0)?;
        Some(std::time::Duration::from_secs(u64::from(days) * 86_400))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoaderConfig {
    pub slot: String,
    pub dir: PathBuf,
}

impl Default for LoaderConfig {
    fn default() -> Self {
        Self {
            slot: "audit_register".into(),
            dir: PathBuf::from("/usr/lib/cymothoa/loaders"),
        }
    }
}

/// Selects the official client the supervisor launches and attaches to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostKind {
    #[default]
    Desktop,
    Watch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostConfig {
    pub kind: HostKind,
    pub bin: PathBuf,
    pub display: String,
    pub home_dir: Option<PathBuf>,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            kind: HostKind::Desktop,
            bin: PathBuf::from("/opt/QQ/qq"),
            display: ":99".into(),
            home_dir: None,
        }
    }
}

/// SHA-256 of the certificate that signs official `com.tencent.qqlite` packages.
pub const WATCH_CLIENT_SIGNER_SHA256: &str =
    "ea6e97ad6c34f7039a9c6daba732c97d0e098e83ede2b4d52c76eb0184ac7a38";

/// Android device reached over adb that runs the official watch client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchConfig {
    pub adb_serial: String,
    pub apk_path: Option<PathBuf>,
    pub apk_signer_sha256: String,
    pub shared_dir: PathBuf,
    pub device_dir: PathBuf,
    pub artifact_dir: PathBuf,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            adb_serial: "redroid:5555".into(),
            apk_path: None,
            apk_signer_sha256: WATCH_CLIENT_SIGNER_SHA256.into(),
            shared_dir: PathBuf::from("/srv/share"),
            device_dir: PathBuf::from("/data/local/tmp/share"),
            artifact_dir: PathBuf::from("/usr/lib/cymothoa/watch"),
        }
    }
}

impl WatchConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.adb_serial.trim().is_empty() || self.adb_serial.starts_with('-') {
            return Err("watch.adb_serial must name a device".into());
        }
        let signer = &self.apk_signer_sha256;
        if signer.len() != 64 || !signer.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("watch.apk_signer_sha256 must be 64 hex characters".into());
        }
        for (field, path) in [
            ("watch.shared_dir", &self.shared_dir),
            ("watch.device_dir", &self.device_dir),
            ("watch.artifact_dir", &self.artifact_dir),
        ] {
            if !path.is_absolute() {
                return Err(format!("{field} must be an absolute path"));
            }
        }
        if !is_plain_device_path(&self.device_dir) {
            return Err("watch.device_dir may only use [A-Za-z0-9_./-]".into());
        }
        Ok(())
    }
}

// Device paths travel through `adb shell`, so restrict them to shell-inert bytes.
fn is_plain_device_path(path: &Path) -> bool {
    path.to_str().is_some_and(|s| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'-'))
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    pub max_file_bytes: u64,
    pub cache_dir: Option<PathBuf>,
    pub upload_dir: Option<PathBuf>,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: 50 * 1024 * 1024,
            cache_dir: None,
            upload_dir: None,
        }
    }
}

impl MediaConfig {
    /// Returns the configured cache directory or `<data_dir>/media`.
    pub fn resolved_cache_dir(&self, data_dir: &Path) -> PathBuf {
        self.cache_dir
            .clone()
            .unwrap_or_else(|| data_dir.join("media"))
    }

    /// Rejects a cache directory placed inside the caller-writable upload directory.
    pub fn validate_dirs(&self, data_dir: &Path) -> Result<(), String> {
        let Some(upload) = self.upload_dir.as_deref() else {
            return Ok(());
        };
        let cache = self.resolved_cache_dir(data_dir);
        if cache.starts_with(upload) {
            return Err(format!(
                "media cache_dir '{}' must lie outside upload_dir '{}'",
                cache.display(),
                upload.display()
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterKind {
    #[default]
    HttpServer,
    WsServer,
    WsClient,
    HttpPost,
}

impl AdapterKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HttpServer => "http_server",
            Self::WsServer => "ws_server",
            Self::WsClient => "ws_client",
            Self::HttpPost => "http_post",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw {
            "http_server" => Some(Self::HttpServer),
            "ws_server" => Some(Self::WsServer),
            "ws_client" => Some(Self::WsClient),
            "http_post" => Some(Self::HttpPost),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WsRole {
    #[default]
    Universal,
    Api,
    Event,
}

impl WsRole {
    pub const fn header_value(self) -> &'static str {
        match self {
            Self::Universal => "Universal",
            Self::Api => "API",
            Self::Event => "Event",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Universal => "universal",
            Self::Api => "api",
            Self::Event => "event",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "universal" => Some(Self::Universal),
            "api" => Some(Self::Api),
            "event" => Some(Self::Event),
            _ => None,
        }
    }
}

/// Independent OneBot v11 transport adapter entry under `[[onebot.adapters]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdapterConfig {
    pub name: String,
    pub kind: AdapterKind,
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub url: String,
    pub token: String,
    pub post_secret: String,
    pub format: MessageFormat,
    pub report_self: bool,
    pub heartbeat_ms: u64,
    pub reconnect_ms: u64,
    pub role: WsRole,
}

impl Default for AdapterConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: AdapterKind::HttpServer,
            enabled: true,
            host: "127.0.0.1".into(),
            port: 5700,
            url: String::new(),
            token: String::new(),
            post_secret: String::new(),
            format: MessageFormat::Array,
            report_self: false,
            heartbeat_ms: 15_000,
            reconnect_ms: 2_000,
            role: WsRole::Universal,
        }
    }
}

impl AdapterConfig {
    pub fn bind_addr(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub fn endpoint_label(&self) -> String {
        match self.kind {
            AdapterKind::HttpServer | AdapterKind::WsServer => self.bind_addr(),
            AdapterKind::WsClient | AdapterKind::HttpPost => self.url.clone(),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("adapter name must not be empty".into());
        }
        self.validate_endpoint()?;
        if self.heartbeat_ms > 0 && self.heartbeat_ms < 1_000 {
            return Err(format!(
                "adapter '{}' heartbeat_ms must be 0 or >= 1000",
                self.name
            ));
        }
        if self.reconnect_ms < 500 {
            return Err(format!(
                "adapter '{}' reconnect_ms must be >= 500",
                self.name
            ));
        }
        Ok(())
    }

    fn validate_endpoint(&self) -> Result<(), String> {
        match self.kind {
            AdapterKind::HttpServer | AdapterKind::WsServer => {
                if self.host.trim().is_empty() || self.port == 0 {
                    return Err(format!(
                        "adapter '{}' requires host and port > 0",
                        self.name
                    ));
                }
                self.validate_listener_token()?;
            }
            AdapterKind::WsClient => {
                if !self.url.starts_with("ws://") && !self.url.starts_with("wss://") {
                    return Err(format!(
                        "adapter '{}' ws_client url must start with ws:// or wss://",
                        self.name
                    ));
                }
            }
            AdapterKind::HttpPost => {
                if !self.url.starts_with("http://") && !self.url.starts_with("https://") {
                    return Err(format!(
                        "adapter '{}' http_post url must start with http:// or https://",
                        self.name
                    ));
                }
            }
        }
        Ok(())
    }

    fn validate_listener_token(&self) -> Result<(), String> {
        if !self.enabled {
            return Ok(());
        }
        if is_placeholder_secret(&self.token) {
            return Err(format!(
                "adapter '{}' token still holds the example placeholder",
                self.name
            ));
        }
        if !is_loopback_bind(&self.bind_addr()) && is_weak_secret(&self.token) {
            return Err(format!(
                "adapter '{}' listening on '{}' requires a strong non-empty token",
                self.name,
                self.bind_addr()
            ));
        }
        Ok(())
    }
}

/// Runtime status snapshot reported by `AdapterManager` to WebUI `/network`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterRuntimeStatus {
    pub name: String,
    pub kind: AdapterKind,
    pub enabled: bool,
    pub running: bool,
    pub endpoint: String,
    pub format: MessageFormat,
    pub role: WsRole,
    pub error_count: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OneBotConfig {
    pub http_bind: Option<String>,
    pub ws_bind: Option<String>,
    pub access_token: String,
    pub post_secret: String,
    pub post_urls: Vec<String>,
    pub ws_reverse_urls: Vec<String>,
    pub heartbeat_interval_ms: u64,
    #[serde(default)]
    pub message_format: MessageFormat,
    #[serde(default)]
    pub adapters: Vec<AdapterConfig>,
    pub allowed_ips: Vec<String>,
}

impl Default for OneBotConfig {
    fn default() -> Self {
        Self {
            http_bind: Some("127.0.0.1:5700".into()),
            ws_bind: Some("127.0.0.1:6700".into()),
            access_token: String::new(),
            post_secret: String::new(),
            post_urls: Vec::new(),
            ws_reverse_urls: Vec::new(),
            heartbeat_interval_ms: 15_000,
            message_format: MessageFormat::Array,
            adapters: Vec::new(),
            allowed_ips: local_network_sources(),
        }
    }
}

impl OneBotConfig {
    /// Returns explicit `[[onebot.adapters]]` entries or synthesizes them from legacy fields.
    pub fn effective_adapters(&self) -> Vec<AdapterConfig> {
        if !self.adapters.is_empty() {
            return self.adapters.clone();
        }
        let mut out = Vec::new();
        if let Some((host, port)) = self.http_bind.as_deref().and_then(split_host_port) {
            out.push(self.legacy_listener("default-http", AdapterKind::HttpServer, host, port));
        }
        if let Some((host, port)) = self.ws_bind.as_deref().and_then(split_host_port) {
            out.push(self.legacy_listener("default-ws", AdapterKind::WsServer, host, port));
        }
        for (idx, url) in self.ws_reverse_urls.iter().enumerate() {
            out.push(AdapterConfig {
                name: format!("legacy-rws-{}", idx + 1),
                kind: AdapterKind::WsClient,
                url: url.clone(),
                token: self.access_token.clone(),
                format: self.message_format,
                heartbeat_ms: self.heartbeat_interval_ms,
                ..AdapterConfig::default()
            });
        }
        for (idx, url) in self.post_urls.iter().enumerate() {
            out.push(AdapterConfig {
                name: format!("legacy-post-{}", idx + 1),
                kind: AdapterKind::HttpPost,
                url: url.clone(),
                post_secret: self.post_secret.clone(),
                format: self.message_format,
                heartbeat_ms: self.heartbeat_interval_ms,
                ..AdapterConfig::default()
            });
        }
        out
    }

    fn legacy_listener(
        &self,
        name: &str,
        kind: AdapterKind,
        host: String,
        port: u16,
    ) -> AdapterConfig {
        AdapterConfig {
            name: name.into(),
            kind,
            host,
            port,
            token: self.access_token.clone(),
            post_secret: self.post_secret.clone(),
            format: self.message_format,
            heartbeat_ms: self.heartbeat_interval_ms,
            ..AdapterConfig::default()
        }
    }

    pub fn validate_adapters(adapters: &[AdapterConfig]) -> Result<(), String> {
        let mut seen = HashSet::new();
        for adapter in adapters {
            adapter.validate()?;
            if !seen.insert(adapter.name.as_str()) {
                return Err(format!("duplicate adapter name '{}'", adapter.name));
            }
        }
        Ok(())
    }
}

fn split_host_port(bind: &str) -> Option<(String, u16)> {
    let trimmed = bind.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let (host, port_str) = rest.split_once("]:")?;
        let port = port_str.parse::<u16>().ok()?;
        return Some((host.to_string(), port));
    }
    let (host, port_str) = trimmed.rsplit_once(':')?;
    let port = port_str.parse::<u16>().ok()?;
    Some((host.to_string(), port))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebUiConfig {
    pub bind: String,
    pub password: String,
    pub allowed_ips: Vec<String>,
    pub trusted_proxies: Vec<String>,
}

impl Default for WebUiConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:3000".into(),
            password: String::new(),
            allowed_ips: local_network_sources(),
            trusted_proxies: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesizes_adapters_from_legacy_onebot_fields() {
        let cfg = OneBotConfig {
            http_bind: Some("0.0.0.0:5700".into()),
            ws_bind: Some("[::1]:6700".into()),
            access_token: "tok".into(),
            post_secret: "sec".into(),
            ws_reverse_urls: vec!["ws://127.0.0.1:8080/ws".into()],
            post_urls: vec!["http://127.0.0.1:9000/ev".into()],
            heartbeat_interval_ms: 10_000,
            message_format: MessageFormat::String,
            adapters: Vec::new(),
            allowed_ips: Vec::new(),
        };
        let list = cfg.effective_adapters();
        assert_eq!(list.len(), 4);
        assert_eq!(list[0].kind, AdapterKind::HttpServer);
        assert_eq!(list[0].bind_addr(), "0.0.0.0:5700");
        assert_eq!(list[1].kind, AdapterKind::WsServer);
        assert_eq!(list[1].bind_addr(), "[::1]:6700");
        assert_eq!(list[2].kind, AdapterKind::WsClient);
        assert_eq!(list[2].token, "tok");
        assert_eq!(list[3].kind, AdapterKind::HttpPost);
        assert_eq!(list[3].post_secret, "sec");
        assert_eq!(list[0].format, MessageFormat::String);
    }

    #[test]
    fn explicit_adapters_override_legacy_synthesis_and_validate() {
        let a1 = AdapterConfig {
            name: "main-ws".into(),
            kind: AdapterKind::WsClient,
            url: "wss://bot.example/ws".into(),
            role: WsRole::Event,
            ..AdapterConfig::default()
        };
        let cfg = OneBotConfig {
            adapters: vec![a1.clone()],
            ..OneBotConfig::default()
        };
        assert_eq!(cfg.effective_adapters(), vec![a1.clone()]);
        assert!(OneBotConfig::validate_adapters(std::slice::from_ref(&a1)).is_ok());
        assert!(OneBotConfig::validate_adapters(&[a1.clone(), a1]).is_err());

        let bad_url = AdapterConfig {
            name: "bad".into(),
            kind: AdapterKind::WsClient,
            url: "http://wrong-scheme".into(),
            ..AdapterConfig::default()
        };
        assert!(bad_url.validate().is_err());
    }

    #[test]
    fn rejects_weak_secrets_on_non_loopback_binds() {
        let mut cfg = CymothoaConfig::default();
        assert!(cfg.validate_security().is_ok());

        cfg.webui.password = "replace-with-strong-password".into();
        assert!(cfg.validate_security().is_err());
        cfg.webui.password = String::new();
        cfg.onebot.access_token = "replace-with-token".into();
        assert!(cfg.validate_security().is_err());
        cfg.onebot.access_token = String::new();

        cfg.webui.bind = "0.0.0.0:3000".into();
        assert!(cfg.validate_security().is_err());

        cfg.webui.password = "replace-with-strong-password".into();
        assert!(cfg.validate_security().is_err());

        cfg.webui.password = "real-secret-value".into();
        assert!(cfg.validate_security().is_ok());

        cfg.onebot.http_bind = Some("0.0.0.0:5700".into());
        assert!(cfg.validate_security().is_err());

        cfg.onebot.access_token = "strong-ob-token".into();
        assert!(cfg.validate_security().is_ok());

        cfg.onebot.allowed_ips = vec!["lan".into()];
        assert!(cfg.validate_security().is_err());
    }

    #[test]
    fn watch_section_parses_and_validates_only_for_watch_hosts() {
        let raw = "[host]\nkind = \"watch\"\n[watch]\nadb_serial = \"10.0.0.5:5555\"\n";
        let mut cfg: CymothoaConfig = toml::from_str(raw).expect("parse watch config");
        assert_eq!(cfg.host.kind, HostKind::Watch);
        assert_eq!(cfg.watch.adb_serial, "10.0.0.5:5555");
        assert_eq!(cfg.watch.apk_signer_sha256, WATCH_CLIENT_SIGNER_SHA256);
        assert!(cfg.validate_security().is_ok());

        cfg.watch.device_dir = PathBuf::from("/data/local/tmp/a b");
        assert!(cfg.validate_security().is_err());
        cfg.host.kind = HostKind::Desktop;
        assert!(cfg.validate_security().is_ok());

        cfg.host.kind = HostKind::Watch;
        cfg.watch.device_dir = PathBuf::from("relative/dir");
        assert!(cfg.validate_security().is_err());
        cfg.watch.device_dir = PathBuf::from("/data/local/tmp/share");
        cfg.watch.apk_signer_sha256 = "abc".into();
        assert!(cfg.validate_security().is_err());
        cfg.watch.apk_signer_sha256 = WATCH_CLIENT_SIGNER_SHA256.into();
        cfg.watch.adb_serial = "-H evil".into();
        assert!(cfg.validate_security().is_err());
    }

    #[test]
    fn desktop_config_without_watch_keys_round_trips() {
        let cfg: CymothoaConfig = toml::from_str("[host]\nbin = \"/opt/QQ/qq\"\n").expect("parse");
        assert_eq!(cfg.host.kind, HostKind::Desktop);
        let text = toml::to_string(&cfg).expect("serialize");
        let again: CymothoaConfig = toml::from_str(&text).expect("reparse");
        assert_eq!(again, cfg);
    }

    #[test]
    fn retention_is_off_unless_a_positive_day_count_is_set() {
        let parse = |raw: &str| {
            toml::from_str::<CymothoaConfig>(raw)
                .expect("parse")
                .storage
                .retention()
        };
        assert_eq!(parse(""), None);
        assert_eq!(parse("[storage]\nretain_days = 0\n"), None);
        assert_eq!(
            parse("[storage]\nretain_days = 2\n"),
            Some(std::time::Duration::from_secs(2 * 86_400))
        );
    }

    #[test]
    fn rejects_cache_dir_inside_upload_dir_at_load() {
        let mut cfg = CymothoaConfig {
            data_dir: PathBuf::from("/srv/cym"),
            ..CymothoaConfig::default()
        };
        cfg.media.upload_dir = Some(PathBuf::from("/srv/cym/upload"));
        assert!(cfg.validate_security().is_ok());

        cfg.media.cache_dir = Some(PathBuf::from("/srv/cym/upload/media"));
        assert!(cfg.validate_security().is_err());

        cfg.media.cache_dir = None;
        cfg.media.upload_dir = Some(PathBuf::from("/srv/cym"));
        assert!(cfg.validate_security().is_err());
    }
}
