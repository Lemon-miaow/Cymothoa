use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use bridge::{BridgeHandle, Peer, RpcCall};
use control::{ForwardNode, ForwardNodeView, MediaConfig, MessageSegment, OutSegment};
use serde_json::Value;
use tokio::time::Instant;

use crate::decode::{decode_forward_record, encode_out_elements};
use crate::error::EngineError;
use crate::host_result::host_rejection;
use crate::identity::{resolve_uid_to_uin, resolve_uin_to_uid};
use crate::media::{
    BRIDGE_REPLY_MARGIN, PreparedOutbound, duration_ms, prepare_outbound_segments,
    relay_outbound_files,
};
use crate::store::EngineStore;

/// Deepest nesting level expanded inline; deeper cards keep only their id.
pub const MAX_FORWARD_DEPTH: usize = 8;

/// Most nodes pulled for one card across all nesting levels.
pub const MAX_FORWARD_TREE_NODES: usize = 300;

/// Hard cap on custom nodes per multi-forward request.
pub const MAX_CUSTOM_FORWARD_NODES: usize = 100;

/// Time allowed to expand all cards of an inbound message before it is published.
pub const INLINE_FORWARD_BUDGET: Duration = Duration::from_secs(15);

/// Largest serialized size of all cards inlined into one stored message.
pub const MAX_INLINE_FORWARD_BYTES: usize = 1024 * 1024;

const FORWARD_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Host coordinates of a forward card: `root_msg_id` is the stored message, `parent_msg_id` the record holding the card.
#[derive(Debug, Clone)]
pub struct ForwardSource {
    pub peer: Peer,
    pub root_msg_id: u64,
    pub parent_msg_id: u64,
}

/// Pulls a card's nodes and expands nested cards inline until the depth, node or time budget runs out.
pub async fn expand_forward_tree(
    store: &EngineStore,
    bridge: &BridgeHandle,
    source: &ForwardSource,
    budget: Duration,
) -> Result<Vec<ForwardNodeView>, EngineError> {
    let mut walk = TreeWalk::new(store, bridge, &source.peer, source.root_msg_id, budget);
    walk.level(source.parent_msg_id, 0).await
}

/// Expands a new message's top-level cards under one shared time, node and size budget, skipping cards stored inline elsewhere.
pub async fn expand_inline_forwards(
    store: &EngineStore,
    bridge: &BridgeHandle,
    peer: &Peer,
    native_msg_id: u64,
    segments: &mut [MessageSegment],
) {
    let mut walk = TreeWalk::new(store, bridge, peer, native_msg_id, INLINE_FORWARD_BUDGET);
    let mut bytes_left = MAX_INLINE_FORWARD_BYTES;
    for seg in segments {
        let MessageSegment::Forward {
            res_id,
            root_msg_id,
            nodes,
            ..
        } = seg
        else {
            continue;
        };
        if walk.exhausted(*root_msg_id) || res_already_inlined(store, res_id) {
            continue;
        }
        let Ok(expanded) = walk.level(*root_msg_id, 0).await else {
            continue;
        };
        let size = serde_json::to_vec(&expanded).map_or(usize::MAX, |b| b.len());
        if size <= bytes_left {
            bytes_left -= size;
            *nodes = Some(expanded);
        }
    }
}

fn res_already_inlined(store: &EngineStore, res_id: &str) -> bool {
    let Ok(Some(owner)) = store.messages().get_by_forward_res_id(res_id) else {
        return false;
    };
    forward_cards(&owner.segments)
        .iter()
        .any(|card| card.res_id == res_id && card.nodes.is_some())
}

/// A forward card inside a message; `top` marks cards that are not nested in another card.
pub(crate) struct CardRef<'a> {
    pub top: bool,
    pub res_id: &'a str,
    pub root_msg_id: u64,
    pub nodes: Option<&'a [ForwardNodeView]>,
}

/// Lists every forward card in `segments`, top-level cards first.
pub(crate) fn forward_cards(segments: &[MessageSegment]) -> Vec<CardRef<'_>> {
    let mut cards = Vec::new();
    let mut pending = vec![(segments, true)];
    while let Some((segs, top)) = pending.pop() {
        for seg in segs {
            let MessageSegment::Forward {
                res_id,
                root_msg_id,
                nodes,
                ..
            } = seg
            else {
                continue;
            };
            let nodes = nodes.as_deref();
            cards.push(CardRef {
                top,
                res_id,
                root_msg_id: *root_msg_id,
                nodes,
            });
            pending.extend(
                nodes
                    .unwrap_or_default()
                    .iter()
                    .map(|n| (n.segments.as_slice(), false)),
            );
        }
    }
    cards
}

/// Finds an expanded node by its host record id anywhere in the card tree.
pub(crate) fn find_forward_node(
    segments: &[MessageSegment],
    native_msg_id: u64,
) -> Option<&ForwardNodeView> {
    forward_cards(segments)
        .into_iter()
        .flat_map(|card| card.nodes.unwrap_or_default())
        .find(|node| node.native_msg_id == native_msg_id)
}

type LevelFuture<'s> =
    Pin<Box<dyn Future<Output = Result<Vec<ForwardNodeView>, EngineError>> + Send + 's>>;

struct TreeWalk<'a> {
    store: &'a EngineStore,
    bridge: &'a BridgeHandle,
    peer: &'a Peer,
    root: String,
    deadline: Instant,
    nodes_left: usize,
    visited: HashSet<u64>,
    uins: HashMap<String, Option<u64>>,
}

impl<'a> TreeWalk<'a> {
    fn new(
        store: &'a EngineStore,
        bridge: &'a BridgeHandle,
        peer: &'a Peer,
        root_msg_id: u64,
        budget: Duration,
    ) -> Self {
        Self {
            store,
            bridge,
            peer,
            root: root_msg_id.to_string(),
            deadline: Instant::now() + budget,
            nodes_left: MAX_FORWARD_TREE_NODES,
            visited: HashSet::new(),
            uins: HashMap::new(),
        }
    }

    fn exhausted(&self, parent_msg_id: u64) -> bool {
        self.nodes_left == 0 || self.visited.contains(&parent_msg_id)
    }

    fn level(&mut self, parent_msg_id: u64, depth: usize) -> LevelFuture<'_> {
        Box::pin(async move {
            self.visited.insert(parent_msg_id);
            let records = self.fetch(parent_msg_id).await?;
            let mut nodes = self.decode_nodes(&records).await;
            for node in &mut nodes {
                self.expand_children(&mut node.segments, depth + 1).await;
            }
            Ok(nodes)
        })
    }

    async fn decode_nodes(&mut self, records: &[Value]) -> Vec<ForwardNodeView> {
        let mut nodes = Vec::new();
        for record in records {
            if self.nodes_left == 0 {
                break;
            }
            let Some((mut node, sender_uid)) = decode_forward_record(record) else {
                continue;
            };
            self.nodes_left -= 1;
            self.resolve_refs(&mut node, &sender_uid).await;
            nodes.push(node);
        }
        nodes
    }

    async fn fetch(&self, parent_msg_id: u64) -> Result<Vec<Value>, EngineError> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(EngineError::NotReady(
                "forward expansion ran out of time".into(),
            ));
        }
        let call = RpcCall::GetMultiMsg {
            peer: self.peer.clone(),
            root_msg_id: self.root.clone(),
            parent_msg_id: parent_msg_id.to_string(),
        };
        let raw = self
            .bridge
            .call(call, left.min(FORWARD_RPC_TIMEOUT))
            .await?;
        if let Some(reason) = host_rejection(&raw) {
            return Err(EngineError::HostRejected(reason));
        }
        Ok(into_msg_list(raw))
    }

    async fn expand_children(&mut self, segments: &mut [MessageSegment], depth: usize) {
        for seg in segments {
            let MessageSegment::Forward {
                root_msg_id, nodes, ..
            } = seg
            else {
                continue;
            };
            if depth >= MAX_FORWARD_DEPTH || self.exhausted(*root_msg_id) {
                continue;
            }
            if let Ok(children) = self.level(*root_msg_id, depth).await {
                *nodes = Some(children);
            }
        }
    }

    async fn resolve_refs(&mut self, node: &mut ForwardNodeView, sender_uid: &str) {
        if node.sender_uin.is_none() {
            node.sender_uin = self.uin_of(sender_uid).await;
        }
        for seg in &mut node.segments {
            match seg {
                MessageSegment::At {
                    uin,
                    uid: Some(uid),
                    all: false,
                } if uin.is_none() => *uin = self.uin_of(uid).await,
                MessageSegment::Reply {
                    native_msg_id,
                    onebot_id,
                    ..
                } if onebot_id.is_none() => {
                    *onebot_id = self
                        .store
                        .messages()
                        .onebot_id_for_native(*native_msg_id)
                        .ok()
                        .flatten();
                }
                _ => {}
            }
        }
    }

    async fn uin_of(&mut self, uid: &str) -> Option<u64> {
        if uid.is_empty() {
            return None;
        }
        if let Some(known) = self.uins.get(uid) {
            return *known;
        }
        let lookup = resolve_uid_to_uin(self.store, self.bridge, uid);
        let uin = tokio::time::timeout_at(self.deadline, lookup)
            .await
            .ok()
            .flatten();
        self.uins.insert(uid.to_string(), uin);
        uin
    }
}

fn into_msg_list(raw: Value) -> Vec<Value> {
    match raw {
        Value::Array(items) => items,
        Value::Object(mut map) => match map.remove("msgList") {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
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
            let BridgeFrame::Call { id, call } = frame else {
                continue;
            };
            let data = match call {
                RpcCall::GetMultiMsg { parent_msg_id, .. } => mock_forward_payload(&parent_msg_id),
                RpcCall::UidToUin { .. } => json!({ "u_anon": "10009" }),
                _ => continue,
            };
            let reply = BridgeFrame::Reply {
                id,
                reply: RpcReply::Ok { data },
            };
            let out = format!("{}\n", serde_json::to_string(&reply).expect("json"));
            w.write_all(out.as_bytes()).await.expect("write reply");
        }
    }

    fn card_record(msg_id: u64) -> Value {
        json!({ "msgId": msg_id.to_string(), "chatType": 2, "senderUid": "u1", "senderUin": "10001", "msgTime": "1700000000", "elements": [{ "elementType": 16, "elementId": "e1", "multiForwardMsgElement": { "resId": format!("r{msg_id}") } }] })
    }

    fn mock_forward_payload(parent_msg_id: &str) -> Value {
        let parent: u64 = parent_msg_id.parse().expect("numeric parent");
        match parent {
            100 => json!({ "msgList": [card_record(200), card_record(210)] }),
            200 => {
                json!({ "result": 0, "msgList": [{ "msgId": "300", "chatType": 0, "senderUid": "u_anon", "senderUin": "0", "sendNickName": "anon", "msgTime": "1700000001", "elements": [{ "elementType": 1, "elementId": "e2", "textElement": { "content": "leaf", "atType": 0 } }] }] })
            }
            210 | 999 => json!({ "result": 5, "errMsg": "record expired" }),
            500..600 => json!({ "msgList": [card_record(parent + 1)] }),
            _ => json!({ "msgList": [] }),
        }
    }

    fn only_card(node: &ForwardNodeView) -> (u64, Option<&[ForwardNodeView]>) {
        match node.segments.as_slice() {
            [
                MessageSegment::Forward {
                    root_msg_id, nodes, ..
                },
            ] => (*root_msg_id, nodes.as_deref()),
            other => panic!("expected one card, got {other:?}"),
        }
    }

    fn source(root: u64) -> ForwardSource {
        ForwardSource {
            peer: Peer {
                chat_type: ChatType::Group,
                peer_uid: "1".into(),
                guild_id: String::new(),
            },
            root_msg_id: root,
            parent_msg_id: root,
        }
    }

    fn sock_path(name: &str) -> PathBuf {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("cym_fwd_{name}_{}_{n}.sock", std::process::id()))
    }

    #[tokio::test]
    async fn expands_nested_cards_inline_and_truncates_failed_or_deep_branches() {
        let sock = sock_path("depth");
        let db = std::env::temp_dir().join(format!("cym_fwd_tree_{}.redb", std::process::id()));
        let store = EngineStore::open(&db).expect("open");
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
        let budget = Duration::from_secs(5);

        let nodes = expand_forward_tree(&store, &handle, &source(100), budget)
            .await
            .expect("expand");
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].native_msg_id, 200);
        let (child_parent, children) = only_card(&nodes[0]);
        assert_eq!(child_parent, 200);
        let leaf = &children.expect("nested card expanded")[0];
        assert_eq!(leaf.native_msg_id, 300);
        assert_eq!(leaf.sender_uin, Some(10009));
        assert_eq!(leaf.sender_name, "anon");
        assert_eq!(
            leaf.segments,
            vec![MessageSegment::Text {
                text: "leaf".into()
            }]
        );
        assert_eq!(only_card(&nodes[1]), (210, None));

        let err = expand_forward_tree(&store, &handle, &source(999), budget)
            .await
            .expect_err("host refusal must surface");
        assert!(matches!(err, EngineError::HostRejected(ref m) if m == "record expired"));

        let mut level = expand_forward_tree(&store, &handle, &source(500), budget)
            .await
            .expect("expand chain");
        let mut depth = 1;
        while let (_, Some(next)) = only_card(&level[0]) {
            level = next.to_vec();
            depth += 1;
        }
        assert_eq!(depth, MAX_FORWARD_DEPTH);

        mock_host.abort();
        srv_task.abort();
        let _ = std::fs::remove_file(&db);
    }

    fn text_record(msg_id: &str, text: String) -> Value {
        json!({ "msgId": msg_id, "chatType": 2, "senderUid": "u1", "senderUin": "10001",
            "msgTime": "1700000000",
            "elements": [{ "elementType": 1, "elementId": "e1",
                "textElement": { "content": text, "atType": 0 } }] })
    }

    fn inline_host(call: &RpcCall) -> Value {
        let RpcCall::GetMultiMsg { parent_msg_id, .. } = call else {
            return json!({});
        };
        let text = match parent_msg_id.as_str() {
            "102" => "x".repeat(MAX_INLINE_FORWARD_BYTES + 1),
            other => format!("node of {other}"),
        };
        json!({ "msgList": [text_record("9001", text)] })
    }

    fn card(res_id: &str, root_msg_id: u64, nodes: Option<Vec<ForwardNodeView>>) -> MessageSegment {
        MessageSegment::Forward {
            res_id: res_id.into(),
            root_msg_id,
            summary: vec![],
            nodes,
        }
    }

    fn owner_of(native_msg_id: u64, segments: Vec<MessageSegment>) -> crate::store::NewMessage {
        crate::store::NewMessage {
            native_msg_id,
            conversation: control::ConversationId::Group { group_id: 1 },
            peer_uid: "1".into(),
            peer_name: String::new(),
            sender_uin: Some(10001),
            sender_uid: "u1".into(),
            sender_name: "a".into(),
            sender_card: None,
            sender_role: None,
            msg_seq: None,
            temp_group_id: None,
            msg_time_ms: 0,
            segments,
        }
    }

    #[tokio::test]
    async fn inline_cards_share_one_budget_and_skip_known_or_oversized() {
        let (base, _cfg) = crate::media::tests::split_dirs("fwd_inline");
        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        let stored_node = ForwardNodeView {
            native_msg_id: 1,
            sender_uin: None,
            sender_name: String::new(),
            msg_time_ms: 0,
            segments: vec![],
        };
        let owners = [
            owner_of(50, vec![card("r_known", 50, Some(vec![stored_node]))]),
            owner_of(51, vec![card("r_bare", 51, None)]),
        ];
        for owner in &owners {
            store.messages().save(owner).expect("save owner");
        }
        let (bridge, log, tasks) = crate::media::tests::rpc_bridge("fwd_inline", inline_host).await;
        let mut segments = vec![
            card("r_a", 100, None),
            card("r_dup", 100, None),
            card("r_known", 101, None),
            card("r_big", 102, None),
            card("r_bare", 103, None),
        ];
        let peer = source(1).peer;
        expand_inline_forwards(&store, &bridge, &peer, 60, &mut segments).await;
        let expanded: Vec<Option<usize>> = segments
            .iter()
            .map(|seg| match seg {
                MessageSegment::Forward { nodes, .. } => nodes.as_ref().map(Vec::len),
                _ => None,
            })
            .collect();
        assert_eq!(expanded, vec![Some(1), None, None, None, Some(1)]);
        let parents: Vec<String> = log
            .lock()
            .expect("log")
            .iter()
            .filter_map(|call| match call {
                RpcCall::GetMultiMsg { parent_msg_id, .. } => Some(parent_msg_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(parents, ["100", "102", "103"]);
        tasks.iter().for_each(tokio::task::JoinHandle::abort);
        let _ = std::fs::remove_dir_all(&base);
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
