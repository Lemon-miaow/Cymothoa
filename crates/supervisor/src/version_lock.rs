use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::Value;

use crate::atomic_file::replace_file;
use crate::error::SupervisorError;

/// Clears `readyVersion` in the host version config to prevent silent swaps.
pub fn clear_ready_version(config_path: &Path) -> Result<bool, SupervisorError> {
    if !config_path.is_file() {
        return Ok(false);
    }
    let raw = fs::read_to_string(config_path)?;
    let mut doc: Value = serde_json::from_str(&raw)?;
    let Some(obj) = doc.as_object_mut() else {
        return Ok(false);
    };

    let needs_clear = obj
        .get("readyVersion")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if !needs_clear {
        return Ok(false);
    }

    obj.insert("readyVersion".into(), Value::String(String::new()));
    let updated = serde_json::to_string_pretty(&doc)?;
    let mode = fs::metadata(config_path)?.permissions().mode();
    replace_file(config_path, &updated, mode & 0o777)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_in_a_new_file_and_keeps_the_mode() {
        let dir = std::env::temp_dir().join(format!("cym_vlock_swap_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let (path, old) = (dir.join("config.json"), dir.join("old.json"));
        let raw = r#"{"curVersion":"3.2.15","readyVersion":"3.2.99"}"#;
        fs::write(&path, raw).expect("write");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).expect("chmod");
        fs::hard_link(&path, &old).expect("link");

        assert!(clear_ready_version(&path).expect("clear"));
        assert_eq!(fs::read_to_string(&old).expect("read"), raw);
        let mode = fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o640);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clears_ready_version_while_preserving_current_version() {
        let path = std::env::temp_dir().join(format!("cym_vlock_{}.json", std::process::id()));
        fs::write(
            &path,
            r#"{"curVersion":"3.2.15","readyVersion":"3.2.99","buildId":"100"}"#,
        )
        .expect("write");

        assert!(clear_ready_version(&path).expect("clear"));
        let doc: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(doc["curVersion"], "3.2.15");
        assert_eq!(doc["readyVersion"], "");
        assert!(!clear_ready_version(&path).expect("second call is no-op"));

        let _ = fs::remove_file(&path);
    }
}
