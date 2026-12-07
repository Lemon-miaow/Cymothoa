//! Process supervision, entry slot assembly, version locking, and log ring buffer.

pub mod error;
pub mod logs;
pub mod slot;
pub mod version_lock;
pub mod watchdog;

pub use error::SupervisorError;
pub use logs::LogRing;
pub use slot::{RuntimeSlot, assemble_runtime_slot, contains_forbidden_keyword};
pub use version_lock::clear_ready_version;
pub use watchdog::{SupervisorRuntime, run_supervisor};
