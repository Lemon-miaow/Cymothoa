//! Out-of-process message store, bridge server, and pipeline orchestration.

pub mod control_server;
pub mod decode;
pub mod error;
pub mod essence;
mod ext_album;
mod ext_chat_tools;
pub mod ext_commands;
mod ext_group_settings;
pub mod ext_normalize;
mod ext_social;
mod ext_stream;
mod ext_transfer;
pub mod forward;
pub mod host_result;
pub mod identity;
mod live_window;
pub mod media;
mod media_folder;
pub mod notice;
pub mod outbox;
mod peer;
mod presence;
mod quick_login;
mod refs;
mod retention;
pub mod run;
pub mod silk;
pub mod store;
pub mod stored_media;
pub mod transcode;

use std::path::PathBuf;
use std::time::Duration;

use bridge::{BridgeError, BridgeEvent, BridgeServer, RpcCall};

pub use bridge::{BRIDGE_JS, SocketAccess};
pub use error::EngineError;
pub use quick_login::AutoLogin;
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
