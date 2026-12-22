//! Out-of-process message store, bridge server, and pipeline orchestration.

pub mod control_server;
pub mod decode;
pub mod error;
pub mod essence;
pub mod ext_commands;
pub mod ext_normalize;
pub mod forward;
pub mod host_result;
pub mod identity;
pub mod media;
pub mod notice;
pub mod outbox;
mod refs;
mod retention;
pub mod run;
pub mod silk;
pub mod store;
pub mod transcode;

use std::path::PathBuf;
use std::time::Duration;

use bridge::{BridgeError, BridgeEvent, BridgeServer, RpcCall};

pub use bridge::{BRIDGE_JS, SocketAccess};
pub use error::EngineError;
pub use run::{EngineOptions, run_engine};
pub use store::{AlertFilter, EngineStore};

const PROBE_RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs a diagnostic bridge server printing host events and probing login state.
pub async fn run_bridge_probe(sock_path: PathBuf) -> Result<(), BridgeError> {
    let (server, handle, mut events) = BridgeServer::bind(sock_path)?;
    let server_task = tokio::spawn(async move { server.run().await });
    let mut probed = false;

    while let Some(event) = events.recv().await {
        println!("event: {event:?}");
        if !probed && matches!(event, BridgeEvent::Hello { .. }) {
            probed = true;
            let reply = handle.call(RpcCall::GetLoginState, PROBE_RPC_TIMEOUT).await;
            println!("get_login_state: {reply:?}");
        }
        if matches!(event, BridgeEvent::QrCode { .. }) {
            let reply = handle.call(RpcCall::GetLoginState, PROBE_RPC_TIMEOUT).await;
            println!("get_login_state_after_qr: {reply:?}");
            break;
        }
    }

    server_task.abort();
    let _ = server_task.await;
    Ok(())
}
