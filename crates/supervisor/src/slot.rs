use std::fs::{self, DirBuilder, Permissions};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::error::SupervisorError;

const FORBIDDEN_KEYWORDS: &[&str] = &[
    "bot",
    "onebot",
    "napcat",
    "napi2native",
    "liteloader",
    "llone",
    "llrobot",
    "frida",
    "loader",
    "cymothoa",
];

/// Materialized neutral runtime paths passed to the host process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSlot {
    pub runtime_dir: PathBuf,
    pub so_path: PathBuf,
    pub ipc_sock: PathBuf,
}

impl RuntimeSlot {
    pub fn cleanup(&self) {
        let _ = fs::remove_file(&self.so_path);
        let _ = fs::remove_file(&self.ipc_sock);
        let _ = fs::remove_dir(&self.runtime_dir);
    }
}

/// Checks whether a path string contains any forbidden feature keyword.
pub fn contains_forbidden_keyword(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    FORBIDDEN_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

/// Copies the configured slot shared object into a randomized neutral runtime directory.
/// Validates that a slot name contains only safe identifier characters.
pub fn is_valid_slot_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub fn assemble_runtime_slot(
    loader_dir: &Path,
    slot_name: &str,
    base_runtime_dir: &Path,
) -> Result<RuntimeSlot, SupervisorError> {
    if !is_valid_slot_name(slot_name) {
        return Err(SupervisorError::UnsafeRuntimePath(slot_name.to_string()));
    }
    let src = loader_dir.join(format!("{slot_name}.so"));
    if !src.is_file() {
        return Err(SupervisorError::SlotNotFound(src.display().to_string()));
    }

    let token = random_hex_token()?;
    let runtime_dir = base_runtime_dir.join(format!("rt_{token}"));
    let so_path = runtime_dir.join(format!("libm_{token}.so"));
    let ipc_sock = runtime_dir.join(format!("ipc_{token}.sock"));

    for path in [&runtime_dir, &so_path, &ipc_sock] {
        if contains_forbidden_keyword(path) {
            return Err(SupervisorError::UnsafeRuntimePath(
                path.display().to_string(),
            ));
        }
    }

    fs::create_dir_all(base_runtime_dir)?;
    DirBuilder::new().mode(0o700).create(&runtime_dir)?;
    fs::copy(&src, &so_path)?;
    fs::set_permissions(&so_path, Permissions::from_mode(0o700))?;

    Ok(RuntimeSlot {
        runtime_dir,
        so_path,
        ipc_sock,
    })
}

fn random_hex_token() -> Result<String, SupervisorError> {
    let mut buf = [0u8; 16];
    let mut f = fs::File::open("/dev/urandom")?;
    f.read_exact(&mut buf)?;
    Ok(hex::encode(buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assembled_slot_uses_neutral_paths_free_of_keywords() {
        let base = std::env::temp_dir().join(format!("rt_test_{}", std::process::id()));
        let src_dir = base.join("src");
        let rt_root = base.join("run");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::write(src_dir.join("audit_register.so"), b"ELF").expect("write dummy so");

        let slot = assemble_runtime_slot(&src_dir, "audit_register", &rt_root).expect("assemble");
        assert!(slot.so_path.is_file());
        assert!(!contains_forbidden_keyword(&slot.so_path));
        assert!(!contains_forbidden_keyword(&slot.ipc_sock));
        assert!(contains_forbidden_keyword(Path::new(
            "/tmp/cymothoa_loader.so"
        )));

        slot.cleanup();
        let _ = fs::remove_dir_all(&base);
    }
}
