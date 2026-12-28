use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::SupervisorError;

/// Host builds this release has been checked against.
pub const VERIFIED_HOST_VERSIONS: &[&str] = &["3.2.35-54395", "3.2.36-55723"];

const VERSIONS_DIR: &str = ".config/QQ/versions";

#[derive(Debug, PartialEq, Eq)]
pub enum HostVersionCheck {
    Verified(String),
    Unverified(String),
    Unknown(String),
}

pub fn host_versions_config(home: &Path) -> PathBuf {
    home.join(VERSIONS_DIR).join("config.json")
}

pub fn check_host_version(host_bin: &Path, home: Option<&Path>) -> HostVersionCheck {
    match effective_host_version(host_bin, home) {
        Ok(version) if VERIFIED_HOST_VERSIONS.contains(&version.as_str()) => {
            HostVersionCheck::Verified(version)
        }
        Ok(version) => HostVersionCheck::Unverified(version),
        Err(err) => HostVersionCheck::Unknown(err.to_string()),
    }
}

fn effective_host_version(host_bin: &Path, home: Option<&Path>) -> Result<String, SupervisorError> {
    let base = installed_version(host_bin)?;
    let home = home.ok_or_else(|| version_error("host HOME is unset"))?;
    let config_path = host_versions_config(home);
    if !config_path.is_file() {
        return Ok(base);
    }
    let config: Value = serde_json::from_str(&fs::read_to_string(&config_path)?)?;
    hot_update_version(&config, base, &home.join(VERSIONS_DIR))
}

fn installed_version(host_bin: &Path) -> Result<String, SupervisorError> {
    let app_dir = host_bin
        .parent()
        .ok_or_else(|| version_error("host bin has no parent dir"))?;
    let raw = fs::read_to_string(app_dir.join("resources/app/package.json"))?;
    let manifest: Value = serde_json::from_str(&raw)?;
    string_field(&manifest, "version").ok_or_else(|| version_error("package.json has no version"))
}

// The launcher loads curVersion from its own dir when that dir exists.
fn hot_update_version(
    config: &Value,
    base: String,
    versions_dir: &Path,
) -> Result<String, SupervisorError> {
    if string_field(config, "baseVersion").is_some_and(|v| v != base) {
        return Err(version_error(
            "versions config base differs from installed package",
        ));
    }
    match string_field(config, "curVersion") {
        Some(cur) if versions_dir.join(&cur).is_dir() => Ok(cur),
        _ => Ok(base),
    }
}

fn string_field(doc: &Value, key: &str) -> Option<String> {
    let value = doc.get(key).and_then(Value::as_str)?;
    (!value.is_empty()).then(|| value.to_owned())
}

fn version_error(reason: &str) -> SupervisorError {
    SupervisorError::HostVersion(reason.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("cym_hver_{name}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("app/resources/app")).expect("app dir");
            fs::create_dir_all(root.join("home").join(VERSIONS_DIR)).expect("versions dir");
            Self { root }
        }

        fn bin(&self) -> PathBuf {
            self.root.join("app/host")
        }

        fn home(&self) -> PathBuf {
            self.root.join("home")
        }

        fn install(&self, version: &str) {
            let manifest = format!(r#"{{"name":"host","version":"{version}"}}"#);
            fs::write(self.root.join("app/resources/app/package.json"), manifest)
                .expect("package.json");
        }

        fn versions_config(&self, body: &str) {
            fs::write(host_versions_config(&self.home()), body).expect("config.json");
        }

        fn unpack(&self, version: &str) {
            fs::create_dir_all(self.home().join(VERSIONS_DIR).join(version)).expect("version dir");
        }

        fn check(&self) -> HostVersionCheck {
            check_host_version(&self.bin(), Some(&self.home()))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn fresh_install_reports_package_version() {
        let fx = Fixture::new("fresh");
        fx.install("3.2.35-54395");
        assert_eq!(
            fx.check(),
            HostVersionCheck::Verified("3.2.35-54395".into())
        );
    }

    #[test]
    fn unpacked_hot_update_overrides_base() {
        let fx = Fixture::new("hot");
        fx.install("3.2.33-52892");
        fx.unpack("3.2.35-54395");
        fx.versions_config(
            r#"{"baseVersion":"3.2.33-52892","curVersion":"3.2.35-54395","readyVersion":""}"#,
        );
        assert_eq!(
            fx.check(),
            HostVersionCheck::Verified("3.2.35-54395".into())
        );
    }

    #[test]
    fn missing_hot_update_dir_falls_back_to_base() {
        let fx = Fixture::new("nodir");
        fx.install("3.2.35-54395");
        fx.versions_config(r#"{"baseVersion":"3.2.35-54395","curVersion":"3.2.36-55173"}"#);
        assert_eq!(
            fx.check(),
            HostVersionCheck::Verified("3.2.35-54395".into())
        );
    }

    #[test]
    fn other_versions_are_unverified() {
        let fx = Fixture::new("other");
        fx.install("3.2.35-54395");
        fx.unpack("3.2.36-55173");
        fx.versions_config(r#"{"baseVersion":"3.2.35-54395","curVersion":"3.2.36-55173"}"#);
        assert_eq!(
            fx.check(),
            HostVersionCheck::Unverified("3.2.36-55173".into())
        );
    }

    #[test]
    fn conflicting_or_missing_sources_are_unknown() {
        let fx = Fixture::new("unknown");
        assert!(matches!(fx.check(), HostVersionCheck::Unknown(_)));
        fx.install("3.2.35-54395");
        assert!(matches!(
            check_host_version(&fx.bin(), None),
            HostVersionCheck::Unknown(_)
        ));
        fx.versions_config(r#"{"baseVersion":"3.2.33-52892","curVersion":""}"#);
        assert!(matches!(fx.check(), HostVersionCheck::Unknown(_)));
        fx.versions_config("not json");
        assert!(matches!(fx.check(), HostVersionCheck::Unknown(_)));
    }
}
