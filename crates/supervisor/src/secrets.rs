use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use control::GeneratedSecrets;

use crate::error::SupervisorError;

const SECRETS_FILE: &str = "secrets.json";
const SECRET_BYTES: usize = 16;

/// Loads generated credentials from the data dir, creating them on first start.
pub fn load_or_create_secrets(data_dir: &Path) -> Result<GeneratedSecrets, SupervisorError> {
    let path = data_dir.join(SECRETS_FILE);
    if path.is_file() {
        return read_secrets(&path);
    }
    let secrets = GeneratedSecrets {
        webui_password: random_hex()?,
        onebot_token: random_hex()?,
    };
    write_private(&path, &serde_json::to_string_pretty(&secrets)?)?;
    Ok(secrets)
}

fn read_secrets(path: &Path) -> Result<GeneratedSecrets, SupervisorError> {
    let secrets: GeneratedSecrets = serde_json::from_str(&fs::read_to_string(path)?)?;
    if secrets.webui_password.is_empty() || secrets.onebot_token.is_empty() {
        return Err(SupervisorError::Config(format!(
            "{} holds an empty credential",
            path.display()
        )));
    }
    Ok(secrets)
}

fn random_hex() -> Result<String, SupervisorError> {
    let mut buf = [0u8; SECRET_BYTES];
    File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(hex::encode(buf))
}

fn write_private(path: &Path, body: &str) -> Result<(), SupervisorError> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let written = write_synced(&tmp, body).and_then(|()| fs::rename(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(written?)
}

fn write_synced(path: &Path, body: &str) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(body.as_bytes())?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn creates_private_secrets_once_and_reuses_them() {
        let dir = std::env::temp_dir().join(format!("cym_secrets_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");

        let first = load_or_create_secrets(&dir).expect("create");
        assert_eq!(first.webui_password.len(), SECRET_BYTES * 2);
        assert_ne!(first.webui_password, first.onebot_token);
        let mode = fs::metadata(dir.join(SECRETS_FILE))
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(load_or_create_secrets(&dir).expect("reuse"), first);

        fs::write(
            dir.join(SECRETS_FILE),
            r#"{"webui_password":"","onebot_token":"x"}"#,
        )
        .expect("overwrite");
        assert!(load_or_create_secrets(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
