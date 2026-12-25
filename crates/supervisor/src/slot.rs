use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, Read};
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

const TOKEN_BYTES: usize = 16;

/// Permission profile for an assembled slot directory and its shared object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotAccess {
    OwnerOnly,
    // Device app uids differ from ours: they may traverse the dir and read the object, never list or write.
    DeviceReadable,
}

impl SlotAccess {
    const fn modes(self) -> (u32, u32) {
        match self {
            Self::OwnerOnly => (0o700, 0o700),
            Self::DeviceReadable => (0o711, 0o644),
        }
    }

    const fn base_mode(self) -> Option<u32> {
        match self {
            Self::OwnerOnly => None,
            Self::DeviceReadable => Some(0o711),
        }
    }
}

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

/// Validates that a slot name contains only safe identifier characters.
pub fn is_valid_slot_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Copies the configured slot shared object into a randomized neutral runtime directory.
pub fn assemble_runtime_slot(
    loader_dir: &Path,
    slot_name: &str,
    base_runtime_dir: &Path,
    access: SlotAccess,
) -> Result<RuntimeSlot, SupervisorError> {
    if !is_valid_slot_name(slot_name) {
        return Err(SupervisorError::UnsafeRuntimePath(slot_name.to_string()));
    }
    let src = loader_dir.join(format!("{slot_name}.so"));
    if !src.is_file() {
        return Err(SupervisorError::SlotNotFound(src.display().to_string()));
    }

    let tokens = [
        random_hex_token()?,
        random_hex_token()?,
        random_hex_token()?,
    ];
    let slot = slot_paths(base_runtime_dir, tokens.each_ref().map(String::as_str));

    for path in [&slot.runtime_dir, &slot.so_path, &slot.ipc_sock] {
        if contains_forbidden_keyword(path) {
            return Err(SupervisorError::UnsafeRuntimePath(
                path.display().to_string(),
            ));
        }
    }

    if let Err(err) = materialize_slot(&src, &slot, base_runtime_dir, access) {
        slot.cleanup();
        return Err(err.into());
    }
    Ok(slot)
}

fn materialize_slot(
    src: &Path,
    slot: &RuntimeSlot,
    base_runtime_dir: &Path,
    access: SlotAccess,
) -> io::Result<()> {
    let (dir_mode, so_mode) = access.modes();
    fs::create_dir_all(base_runtime_dir)?;
    if let Some(mode) = access.base_mode() {
        fs::set_permissions(base_runtime_dir, Permissions::from_mode(mode))?;
    }
    DirBuilder::new().mode(dir_mode).create(&slot.runtime_dir)?;
    fs::set_permissions(&slot.runtime_dir, Permissions::from_mode(dir_mode))?;
    fs::copy(src, &slot.so_path)?;
    fs::set_permissions(&slot.so_path, Permissions::from_mode(so_mode))
}

/// Byte length of the bridge socket path a slot under `base_runtime_dir` will use.
pub fn slot_socket_path_len(base_runtime_dir: &Path) -> usize {
    let token = "0".repeat(TOKEN_BYTES * 2);
    slot_paths(base_runtime_dir, [token.as_str(); 3])
        .ipc_sock
        .as_os_str()
        .len()
}

/// Uses separate tokens so a visible directory name never reveals the object or socket name.
fn slot_paths(base_runtime_dir: &Path, [dir, so, sock]: [&str; 3]) -> RuntimeSlot {
    let runtime_dir = base_runtime_dir.join(format!("rt_{dir}"));
    RuntimeSlot {
        so_path: runtime_dir.join(format!("libm_{so}.so")),
        ipc_sock: runtime_dir.join(format!("ipc_{sock}.sock")),
        runtime_dir,
    }
}

fn random_hex_token() -> Result<String, SupervisorError> {
    let mut buf = [0u8; TOKEN_BYTES];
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

        let slot =
            assemble_runtime_slot(&src_dir, "audit_register", &rt_root, SlotAccess::OwnerOnly)
                .expect("assemble");
        assert!(slot.so_path.is_file());
        assert!(!contains_forbidden_keyword(&slot.so_path));
        assert!(!contains_forbidden_keyword(&slot.ipc_sock));
        assert_eq!(
            slot.ipc_sock.as_os_str().len(),
            slot_socket_path_len(&rt_root)
        );
        assert!(contains_forbidden_keyword(Path::new(
            "/tmp/cymothoa_loader.so"
        )));

        slot.cleanup();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn failed_assembly_leaves_no_runtime_dir() {
        let base = std::env::temp_dir().join(format!("rt_fail_{}", std::process::id()));
        let (src_dir, rt_root) = (base.join("src"), base.join("run"));
        fs::create_dir_all(&src_dir).expect("mkdir src");
        let so = src_dir.join("audit_register.so");
        fs::write(&so, b"ELF").expect("write dummy so");
        fs::set_permissions(&so, Permissions::from_mode(0o000)).expect("chmod");

        let slot =
            assemble_runtime_slot(&src_dir, "audit_register", &rt_root, SlotAccess::OwnerOnly);
        assert!(matches!(slot, Err(SupervisorError::Io(_))));
        assert_eq!(fs::read_dir(&rt_root).expect("run dir").count(), 0);

        let _ = fs::remove_dir_all(&base);
    }

    fn file_token<'p>(path: &'p Path, prefix: &str, suffix: &str) -> &'p str {
        let name = path.file_name().and_then(|n| n.to_str()).expect("name");
        let token = name
            .strip_prefix(prefix)
            .and_then(|n| n.strip_suffix(suffix));
        token.expect("token")
    }

    #[test]
    fn device_readable_slot_socket_name_is_independent_of_dir() {
        let base = std::env::temp_dir().join(format!("rt_dev_{}", std::process::id()));
        let src_dir = base.join("src");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::write(src_dir.join("jvmti_attach.so"), b"ELF").expect("write dummy so");

        let share = base.join("share");
        let slot =
            assemble_runtime_slot(&src_dir, "jvmti_attach", &share, SlotAccess::DeviceReadable)
                .expect("assemble");
        let mode = |p: &Path| fs::metadata(p).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode(&share), 0o711);
        assert_eq!(mode(&slot.runtime_dir), 0o711);
        assert_eq!(mode(&slot.so_path), 0o644);
        let dir = file_token(&slot.runtime_dir, "rt_", "");
        let so = file_token(&slot.so_path, "libm_", ".so");
        let sock = file_token(&slot.ipc_sock, "ipc_", ".sock");
        assert!(dir != so && dir != sock && so != sock);

        slot.cleanup();
        let _ = fs::remove_dir_all(&base);
    }
}
