//! Process supervision, entry slot assembly, version locking, and log ring buffer.

pub mod error;
pub mod host_version;
pub mod logs;
pub mod secrets;
pub mod slot;
pub mod version_lock;
pub mod watch_host;
pub mod watchdog;

pub use error::SupervisorError;
pub use host_version::{HostVersionCheck, VERIFIED_HOST_VERSIONS, check_host_version};
pub use logs::LogRing;
pub use secrets::load_or_create_secrets;
pub use slot::{RuntimeSlot, SlotAccess, assemble_runtime_slot, contains_forbidden_keyword};
pub use version_lock::clear_ready_version;
pub use watch_host::{VERIFIED_WATCH_VERSIONS, WATCH_BRIDGE_DEX};
pub use watchdog::{SupervisorRuntime, run_supervisor};
