//! OneBot v11 HTTP, WebSocket, reverse WS, HTTP POST, and media adapters.

pub mod action;
pub mod auth;
pub mod cq;
pub mod event;
pub mod manager;
pub mod runtime;
pub mod segment;
pub mod server;

pub use action::{OneBotResponse, dispatch_action};
pub use auth::{AuthFailure, compute_post_signature, verify_access_token};
pub use cq::{parse_cq_string, unescape_cq};
pub use event::{
    encode_heartbeat_event, encode_lifecycle_connect, encode_message_event, encode_notice_event,
    encode_request_event,
};
pub use manager::AdapterManager;
pub use runtime::run_event_hub;
pub use segment::{
    SegmentCtx, encode_forward_nodes, parse_forward_nodes, parse_out_segments, render_raw_message,
    to_onebot_segments,
};
pub use server::{OneBotState, build_router, media_base_from_config};
