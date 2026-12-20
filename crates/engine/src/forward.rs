use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use bridge::{BridgeHandle, Peer, RpcCall};
use control::{ForwardNode, ForwardNodeView, MediaConfig, MessageSegment, OutSegment};
use serde_json::Value;

use crate::decode::{decode_raw_message, encode_out_elements};
use crate::error::EngineError;
use crate::identity::resolve_uin_to_uid;
use crate::media::{
    BRIDGE_REPLY_MARGIN, PreparedOutbound, duration_ms, prepare_outbound_segments,
    relay_outbound_files,
};
use crate::store::EngineStore;

/// Default maximum recursion depth for nested multi-forward cards.
pub const MAX_FORWARD_DEPTH: usize = 8;

/// Hard cap on custom nodes per multi-forward request.
pub const MAX_CUSTOM_FORWARD_NODES: usize = 100;

const FORWARD_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Recursively expands nested multi-forward cards with depth and cycle guards.
pub async fn expand_forward_tree(
    bridge: &BridgeHandle,
    peer: &Peer,
    root_msg_id: &str,
    max_depth: usize,
) -> Result<Vec<ForwardNodeView>, EngineError> {
    let mut visited = HashSet::new();
    expand_level(
        bridge,
        peer,
        root_msg_id,
        root_msg_id,
        0,
        max_depth,
        &mut visited,
    )
    .await
}

fn expand_level<'a>(
    bridge: &'a BridgeHandle,
    peer: &'a Peer,
    root_msg_id: &'a str,
    parent_msg_id: &'a str,
    depth: usize,
    max_depth: usize,
    visited: &'a mut HashSet<String>,
) -> Pin<Box<dyn Future<Output = Result<Vec<ForwardNodeView>, EngineError>> + Send + 'a>> {
    Box::pin(async move {
        if depth >= max_depth {
            return Err(EngineError::ForwardDepthExceeded(max_depth));
        }
        if !visited.insert(parent_msg_id.to_string()) {
            return Ok(Vec::new());
        }

        let raw = bridge
            .call(
                RpcCall::GetMultiMsg {
                    peer: peer.clone(),
                    root_msg_id: root_msg_id.to_string(),
                    parent_msg_id: parent_msg_id.to_string(),
                },
                FORWARD_RPC_TIMEOUT,
            )
            .await?;

        let items = extract_msg_list(&raw);
        let mut nodes = Vec::with_capacity(items.len());
        for item in items {
            let Ok(decoded) = decode_raw_message(item) else {
                continue;
            };
            let nested = expand_nested_segments(
                bridge,
                peer,
                root_msg_id,
                &decoded.segments,
                depth + 1,
                max_depth,
                visited,
            )
            .await?;
            nodes.push(ForwardNodeView {
                sender_uin: decoded.sender_uin,
                sender_name: decoded.sender_name,
                msg_time_ms: decoded.msg_time_ms,
                segments: decoded.segments,
                nested,
            });
        }
        Ok(nodes)
    })
}

async fn expand_nested_segments(
    bridge: &BridgeHandle,
    peer: &Peer,
    root_msg_id: &str,
    segments: &[MessageSegment],
    next_depth: usize,
    max_depth: usize,
    visited: &mut HashSet<String>,
) -> Result<Vec<ForwardNodeView>, EngineError> {
    let mut nested = Vec::new();
    for seg in segments {
        if let MessageSegment::Forward {
            root_msg_id: child_id,
            ..
        } = seg
        {
            let child_key = child_id.to_string();
            let children = expand_level(
                bridge,
                peer,
                root_msg_id,
                &child_key,
                next_depth,
                max_depth,
                visited,
            )
            .await?;
            nested.extend(children);
        }
    }
    Ok(nested)
}

fn extract_msg_list(raw: &Value) -> &[Value] {
    raw.get("msgList")
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

enum PreparedNode {
    Existing { message_id: i32 },
    Custom(PreparedOutbound),
}

/// Stages custom nodes into self-chat, forwards to dst, and cleans up staged messages.
pub async fn send_custom_forward(
    store: &EngineStore,
    bridge: &BridgeHandle,
    media_cfg: &MediaConfig,
    self_peer: &Peer,
    dst: &Peer,
    nodes: &[ForwardNode],
) -> Result<Option<Value>, EngineError> {
    if nodes.is_empty() {
        return Err(EngineError::Decode("forward node list is empty".into()));
    }
    if nodes.len() > MAX_CUSTOM_FORWARD_NODES {
        return Err(EngineError::ForwardNodesExceeded(nodes.len()));
    }
    let prepared_nodes = prepare_forward_nodes(nodes, media_cfg).await?;

    let mut staged_self_ids = Vec::new();
    let mut forward_ids = Vec::with_capacity(prepared_nodes.len());

    for node in &prepared_nodes {
        match stage_single_node(store, bridge, self_peer, node).await {
            Ok((msg_id, is_staged)) => {
                if is_staged {
                    staged_self_ids.push(msg_id.clone());
                }
                forward_ids.push(msg_id);
            }
            Err(err) => {
                rollback_staged(bridge, self_peer, &staged_self_ids).await;
                return Err(err);
            }
        }
    }

    let send_res = bridge
        .call(
            RpcCall::MultiForward {
                src: self_peer.clone(),
                dst: dst.clone(),
                msg_ids: forward_ids,
            },
            FORWARD_RPC_TIMEOUT,
        )
        .await;
    rollback_staged(bridge, self_peer, &staged_self_ids).await;
    let reply = send_res?;
    Ok(reply.get("raw").cloned())
}

async fn prepare_forward_nodes(
    nodes: &[ForwardNode],
    media_cfg: &MediaConfig,
) -> Result<Vec<PreparedNode>, EngineError> {
    let mut out = Vec::with_capacity(nodes.len());
    for node in nodes {
        match node {
            ForwardNode::Existing { message_id } => out.push(PreparedNode::Existing {
                message_id: *message_id,
            }),
            ForwardNode::Custom { content } => {
                let prepared = prepare_outbound_segments(content, media_cfg).await?;
                out.push(PreparedNode::Custom(prepared));
            }
        }
    }
    Ok(out)
}

async fn stage_single_node(
    store: &EngineStore,
    bridge: &BridgeHandle,
    self_peer: &Peer,
    node: &PreparedNode,
) -> Result<(String, bool), EngineError> {
    match node {
        PreparedNode::Existing { message_id } => {
            let msg = store
                .messages()
                .get_by_onebot_id(*message_id)?
                .ok_or_else(|| EngineError::NotFound(format!("message {message_id}")))?;
            if msg.sender_uid != self_peer.peer_uid {
                return Err(EngineError::Decode(
                    "existing node must belong to self-chat peer".into(),
                ));
            }
            Ok((msg.native_msg_id.to_string(), false))
        }
        PreparedNode::Custom(prepared) => {
            let (reply_id, uid_map) = resolve_node_refs(store, bridge, &prepared.segments).await;
            let mut elements = encode_out_elements(
                &prepared.segments,
                reply_id,
                &uid_map,
                &prepared.image_meta,
                &prepared.video_meta,
                &prepared.record_secs,
            );
            relay_outbound_files(bridge, &mut elements).await?;
            let wait = prepared.send_wait(FORWARD_RPC_TIMEOUT);
            let call = RpcCall::SendMsg {
                peer: self_peer.clone(),
                elements,
                wait_ms: duration_ms(wait),
            };
            let data = bridge.call(call, wait + BRIDGE_REPLY_MARGIN).await?;
            let status = data.get("sendStatus").and_then(Value::as_i64).unwrap_or(-1);
            if status != 2 {
                return Err(EngineError::Decode(format!(
                    "staged send not confirmed (status={status})"
                )));
            }
            let id = data
                .get("msgId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| EngineError::Decode("staged send missing msgId".into()))?;
            Ok((id.to_string(), true))
        }
    }
}

async fn resolve_node_refs(
    store: &EngineStore,
    bridge: &BridgeHandle,
    segments: &[OutSegment],
) -> (Option<u64>, HashMap<u64, String>) {
    let mut reply_id = None;
    let mut uid_map = HashMap::new();
    for seg in segments {
        match seg {
            OutSegment::Reply { message_id } => {
                if let Ok(Some(m)) = store.messages().get_by_onebot_id(*message_id) {
                    reply_id = Some(m.native_msg_id);
                }
            }
            OutSegment::At {
                uin: Some(u),
                all: false,
            } => {
                if let Some(uid) = resolve_uin_to_uid(store, bridge, *u).await {
                    uid_map.insert(*u, uid);
                }
            }
            _ => {}
        }
    }
    (reply_id, uid_map)
}

async fn rollback_staged(bridge: &BridgeHandle, self_peer: &Peer, staged_ids: &[String]) {
    if staged_ids.is_empty() {
        return;
    }
    let _ = bridge
        .call(
            RpcCall::RecallMsg {
                peer: self_peer.clone(),
                msg_ids: staged_ids.to_vec(),
            },
            FORWARD_RPC_TIMEOUT,
        )
        .await;
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use bridge::{BridgeEvent, BridgeFrame, BridgeServer, ChatType, RpcReply};
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    use super::*;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    async fn serve_mock_forward(
        r: tokio::net::unix::OwnedReadHalf,
        mut w: tokio::net::unix::OwnedWriteHalf,
    ) {
        let mut reader = BufReader::new(r);
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let frame: BridgeFrame = serde_json::from_str(line.trim()).expect("frame");
            line.clear();
            let BridgeFrame::Call {
                id,
                call: RpcCall::GetMultiMsg { parent_msg_id, .. },
            } = frame
            else {
                continue;
            };
            let data = mock_forward_payload(&parent_msg_id);
            let reply = BridgeFrame::Reply {
                id,
                reply: RpcReply::Ok { data },
            };
            let out = format!("{}\n", serde_json::to_string(&reply).expect("json"));
            w.write_all(out.as_bytes()).await.expect("write reply");
        }
    }

    fn mock_forward_payload(parent_msg_id: &str) -> Value {
        match parent_msg_id {
            "100" => {
                json!({ "msgList": [{ "msgId": "200", "chatType": 2, "peerUid": "1", "senderUid": "u1", "senderUin": "10001", "msgTime": "1700000000", "elements": [{ "elementType": 16, "elementId": "e1", "multiForwardMsgElement": { "resId": "r2" } }] }] })
            }
            "200" => {
                json!({ "msgList": [{ "msgId": "300", "chatType": 2, "peerUid": "1", "senderUid": "u2", "senderUin": "10002", "msgTime": "1700000001", "elements": [{ "elementType": 1, "elementId": "e2", "textElement": { "content": "leaf", "atType": 0 } }] }] })
            }
            _ => json!({ "msgList": [] }),
        }
    }

    fn sock_path(name: &str) -> PathBuf {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("cym_fwd_{name}_{}_{n}.sock", std::process::id()))
    }

    #[tokio::test]
    async fn expands_nested_forward_and_blocks_excessive_depth() {
        let sock = sock_path("depth");
        let (server, handle, mut events) = BridgeServer::bind(&sock).expect("bind");
        let srv_task = tokio::spawn(server.run());

        let client = UnixStream::connect(&sock).await.expect("connect");
        let (r, mut w) = client.into_split();
        let hello = serde_json::to_string(&BridgeFrame::Event(BridgeEvent::Hello { protocol: 1 }))
            .expect("json");
        w.write_all(format!("{hello}\n").as_bytes())
            .await
            .expect("write");
        let _ = events.recv().await;

        let mock_host = tokio::spawn(serve_mock_forward(r, w));

        let peer = Peer {
            chat_type: ChatType::Group,
            peer_uid: "1".into(),
            guild_id: String::new(),
        };
        let nodes = expand_forward_tree(&handle, &peer, "100", 4)
            .await
            .expect("expand");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].nested.len(), 1);

        let err = expand_forward_tree(&handle, &peer, "100", 1)
            .await
            .expect_err("depth 1 must reject 2-level nesting");
        assert!(matches!(err, EngineError::ForwardDepthExceeded(1)));

        mock_host.abort();
        srv_task.abort();
    }

    #[tokio::test]
    async fn custom_forward_rejects_over_100_nodes_before_rpc() {
        let sock = sock_path("cap100");
        let db = std::env::temp_dir().join(format!("cym_fwd_cap_{}.redb", std::process::id()));
        let store = EngineStore::open(&db).expect("open");
        let (_server, handle, _events) = BridgeServer::bind(&sock).expect("bind");
        let peer = Peer {
            chat_type: ChatType::C2c,
            peer_uid: "u_self".into(),
            guild_id: String::new(),
        };
        let nodes = vec![ForwardNode::Custom { content: vec![] }; MAX_CUSTOM_FORWARD_NODES + 1];

        let err = send_custom_forward(
            &store,
            &handle,
            &MediaConfig::default(),
            &peer,
            &peer,
            &nodes,
        )
        .await
        .expect_err("over 100 nodes must fail closed");
        assert!(matches!(err, EngineError::ForwardNodesExceeded(101)));
        let _ = std::fs::remove_file(&db);
    }

    #[tokio::test]
    async fn custom_forward_rolls_back_staged_messages_on_failure() {
        let sock = sock_path("rollback");
        let db = std::env::temp_dir().join(format!("cym_fwd_rb_{}.redb", std::process::id()));
        let store = EngineStore::open(&db).expect("open");
        let (server, handle, mut events) = BridgeServer::bind(&sock).expect("bind");
        let srv = tokio::spawn(server.run());

        let client = UnixStream::connect(&sock).await.expect("connect");
        let (r, mut w) = client.into_split();
        let hello = serde_json::to_string(&BridgeFrame::Event(BridgeEvent::Hello { protocol: 1 }))
            .expect("json");
        w.write_all(format!("{hello}\n").as_bytes())
            .await
            .expect("write");
        let _ = events.recv().await;

        let recalled = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let rec_clone = std::sync::Arc::clone(&recalled);
        let mock = tokio::spawn(serve_mock_rollback(r, w, rec_clone));

        let peer = Peer {
            chat_type: ChatType::C2c,
            peer_uid: "u_self".into(),
            guild_id: String::new(),
        };
        let nodes = vec![
            ForwardNode::Custom { content: vec![] },
            ForwardNode::Custom { content: vec![] },
        ];
        let err = send_custom_forward(
            &store,
            &handle,
            &MediaConfig::default(),
            &peer,
            &peer,
            &nodes,
        )
        .await;
        assert!(err.is_err());
        assert_eq!(
            *recalled.lock().expect("lock"),
            vec!["staged_1".to_string()]
        );

        mock.abort();
        srv.abort();
        let _ = std::fs::remove_file(&db);
    }

    async fn serve_mock_rollback(
        r: tokio::net::unix::OwnedReadHalf,
        mut w: tokio::net::unix::OwnedWriteHalf,
        recalled: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let mut reader = BufReader::new(r);
        let mut line = String::new();
        let mut sends = 0usize;
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let frame: BridgeFrame = serde_json::from_str(line.trim()).expect("frame");
            line.clear();
            let BridgeFrame::Call { id, call } = frame else {
                continue;
            };
            let reply = next_rollback_reply(call, &mut sends, &recalled);
            let out = format!(
                "{}\n",
                serde_json::to_string(&BridgeFrame::Reply { id, reply }).expect("json")
            );
            w.write_all(out.as_bytes()).await.expect("write");
        }
    }

    fn next_rollback_reply(
        call: RpcCall,
        sends: &mut usize,
        recalled: &std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) -> RpcReply {
        match call {
            RpcCall::SendMsg { .. } => {
                *sends += 1;
                if *sends == 1 {
                    RpcReply::Ok {
                        data: json!({ "msgId": "staged_1", "sendStatus": 2 }),
                    }
                } else {
                    RpcReply::Err {
                        message: "boom".into(),
                    }
                }
            }
            RpcCall::RecallMsg { msg_ids, .. } => {
                recalled.lock().expect("lock").extend(msg_ids);
                RpcReply::Ok { data: json!({}) }
            }
            _ => RpcReply::Err {
                message: "unexpected".into(),
            },
        }
    }
}
