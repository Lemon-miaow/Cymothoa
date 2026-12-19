//! Wire protocol, Unix socket server, and embedded inline JS bridge for host N-API sessions.

mod protocol;
mod server;

pub use protocol::{
    BOOTSTRAP_REQUEST_BYTE, BridgeError, BridgeEvent, BridgeFrame, ChatType, MAX_LINE_BYTES, Peer,
    RpcCall, RpcReply, SESSION_FIRST_BYTE, encode_bootstrap_frame,
};
pub use server::{BridgeHandle, BridgeServer, SocketAccess};

/// Inline JS factory pushed to the loader over the bridge socket.
pub const BRIDGE_JS: &str = include_str!("bridge.js");
