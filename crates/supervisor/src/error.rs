use thiserror::Error;

#[derive(Debug, Error)]
pub enum SupervisorError {
    #[error("loader slot not found: {0}")]
    SlotNotFound(String),
    #[error("generated runtime path contains forbidden keyword: {0}")]
    UnsafeRuntimePath(String),
    #[error("config parse error: {0}")]
    Config(String),
    #[error("host version unreadable: {0}")]
    HostVersion(String),
    #[error("device command failed: {0}")]
    Device(String),
    #[error("package digest mismatch: expected {expected}, found {actual}")]
    PackageDigest { expected: String, actual: String },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}
