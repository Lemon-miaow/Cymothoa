use bridge::BridgeError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("bridge error: {0}")]
    Bridge(#[from] BridgeError),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("decode error: {0}")]
    Decode(String),
    #[error("outbox limit exceeded: {0}")]
    OutboxFull(usize),
    #[error("host rejected: {0}")]
    HostRejected(String),
    #[error("custom forward node count exceeds limit ({0})")]
    ForwardNodesExceeded(usize),
    #[error("media file exceeds size limit ({0} bytes)")]
    MediaTooLarge(u64),
    #[error("one request may upload at most {0} files")]
    TooManyFiles(usize),
    #[error("not ready: {0}")]
    NotReady(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<redb::DatabaseError> for EngineError {
    fn from(err: redb::DatabaseError) -> Self {
        Self::Storage(err.to_string())
    }
}

impl From<redb::TransactionError> for EngineError {
    fn from(err: redb::TransactionError) -> Self {
        Self::Storage(err.to_string())
    }
}

impl From<redb::TableError> for EngineError {
    fn from(err: redb::TableError) -> Self {
        Self::Storage(err.to_string())
    }
}

impl From<redb::StorageError> for EngineError {
    fn from(err: redb::StorageError) -> Self {
        Self::Storage(err.to_string())
    }
}

impl From<redb::CommitError> for EngineError {
    fn from(err: redb::CommitError) -> Self {
        Self::Storage(err.to_string())
    }
}
