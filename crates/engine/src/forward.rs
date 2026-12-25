use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use bridge::{BridgeHandle, ChatType, Peer, RpcCall};
use control::{
    ConversationId, ForwardNode, ForwardNodeView, MessageSegment, MessageView, OutSegment,
};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::decode::{decode_element, decode_forward_record, encode_out_elements, is_chat_record};
use crate::error::EngineError;
use crate::ext_commands::{ExtCtx, call_svc, persist_history_item};
use crate::ext_social::resolve_contacts;
use crate::host_result::host_rejection;
use crate::identity::{resolve_uid_to_uin, resolve_uin_to_uid};
use crate::media::{
    BRIDGE_REPLY_MARGIN, PreparedOutbound, StageBudget, duration_ms, fetch_media, prepare_within,
    relay_outbound_files,
};
use crate::peer::{message_peer, peer_json};
use crate::store::EngineStore;

/// Deepest nesting level expanded inline; deeper cards keep only their id.
pub const MAX_FORWARD_DEPTH: usize = 8;

/// Most nodes pulled for one card across all nesting levels.
pub const MAX_FORWARD_TREE_NODES: usize = 300;

/// Hard cap on nodes per multi-forward request, counting nested ones.
pub const MAX_CUSTOM_FORWARD_NODES: usize = 100;

/// Deepest nesting of cards inside an outgoing card.
const MAX_OUTGOING_CARD_DEPTH: usize = 3;

/// Time allowed to expand all cards of an inbound message before it is published.
pub const INLINE_FORWARD_BUDGET: Duration = Duration::from_secs(15);

/// Largest serialized size of all cards inlined into one stored message.
pub const MAX_INLINE_FORWARD_BYTES: usize = 1024 * 1024;

const FORWARD_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// How long both bridges wait for the host to confirm a forwarded card.
const CARD_CONFIRM_WAIT: Duration = Duration::from_secs(15);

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

enum PlannedNode<'a> {
    Stored(i32),
    Custom(&'a [OutSegment]),
    /// Index of the level that becomes this card.
    Card(usize),
}

struct StoredNode {
    msg: MessageView,
    peer: Peer,
}

impl StoredNode {
    fn native_id(&self) -> String {
        self.msg.native_msg_id.to_string()
    }
}

/// Elements ready to send to the self chat, with the staged files they point at.
struct Draft {
    elements: Vec<Value>,
    media: PreparedOutbound,
}

enum ReadyNode {
    InSelfChat(String),
    Draft(Box<Draft>),
    Card(usize),
}

enum ReadyLevel {
    Direct { src: Peer, msg_ids: Vec<String> },
    Staged(Vec<ReadyNode>),
}

/// Sends `nodes` to `dst` as one card, drafting in the self chat what no single chat already holds.
pub(crate) async fn send_custom_forward(
    ctx: &ExtCtx<'_>,
    dst: &Peer,
    nodes: &[ForwardNode],
    self_uid: &str,
) -> Result<Option<Value>, EngineError> {
    let mut planned = Vec::new();
    plan_level(nodes, 0, &mut planned)?;
    let total: usize = planned.iter().map(Vec::len).sum();
    if total > MAX_CUSTOM_FORWARD_NODES {
        return Err(EngineError::ForwardNodesExceeded(total));
    }
    let self_peer = Peer {
        chat_type: ChatType::C2c,
        peer_uid: self_uid.into(),
        guild_id: String::new(),
    };
    let stored = resolve_stored_nodes(ctx, &planned).await?;
    let mut budget = StageBudget::per_request(ctx.media_cfg);
    let mut levels = Vec::with_capacity(planned.len());
    for level in &planned {
        levels.push(prepare_level(ctx, &self_peer, level, &stored, &mut budget).await?);
    }

    let mut staging = Staging {
        ctx,
        self_peer,
        drafts: Vec::new(),
    };
    let sent = staging.forward(&levels, dst).await;
    staging.recall_drafts().await;
    Ok(sent?.get("raw").cloned())
}

/// Pushes inner cards before the level holding them, so the outermost level comes last.
fn plan_level<'a>(
    nodes: &'a [ForwardNode],
    depth: usize,
    levels: &mut Vec<Vec<PlannedNode<'a>>>,
) -> Result<usize, EngineError> {
    if nodes.is_empty() {
        return Err(EngineError::Decode("forward node list is empty".into()));
    }
    if depth > MAX_OUTGOING_CARD_DEPTH {
        return Err(EngineError::Decode(format!(
            "forward nodes nest deeper than {MAX_OUTGOING_CARD_DEPTH} levels"
        )));
    }
    let mut level = Vec::with_capacity(nodes.len());
    for node in nodes {
        level.push(match node {
            ForwardNode::Existing { message_id } => PlannedNode::Stored(*message_id),
            ForwardNode::Custom { content } => PlannedNode::Custom(content),
            ForwardNode::Nested { nodes } => {
                PlannedNode::Card(plan_level(nodes, depth + 1, levels)?)
            }
        });
    }
    levels.push(level);
    Ok(levels.len() - 1)
}

async fn resolve_stored_nodes(
    ctx: &ExtCtx<'_>,
    levels: &[Vec<PlannedNode<'_>>],
) -> Result<HashMap<i32, StoredNode>, EngineError> {
    let mut stored = HashMap::new();
    for node in levels.iter().flatten() {
        let PlannedNode::Stored(id) = node else {
            continue;
        };
        let msg = ctx
            .store
            .messages()
            .get_by_onebot_id(*id)?
            .ok_or_else(|| EngineError::NotFound(format!("message {id}")))?;
        let peer = message_peer(ctx.store, ctx.bridge, &msg)
            .await
            .ok_or_else(|| EngineError::NotReady(format!("chat of message {id} unresolved")))?;
        stored.insert(*id, StoredNode { msg, peer });
    }
    Ok(stored)
}

async fn prepare_level(
    ctx: &ExtCtx<'_>,
    self_peer: &Peer,
    level: &[PlannedNode<'_>],
    stored: &HashMap<i32, StoredNode>,
    budget: &mut StageBudget,
) -> Result<ReadyLevel, EngineError> {
    if let Some(direct) = common_source(level, stored) {
        return Ok(direct);
    }
    let mut nodes = Vec::with_capacity(level.len());
    for node in level {
        nodes.push(match node {
            PlannedNode::Card(inner) => ReadyNode::Card(*inner),
            PlannedNode::Stored(id) if stored[id].peer == *self_peer => {
                ReadyNode::InSelfChat(stored[id].native_id())
            }
            PlannedNode::Stored(id) => {
                ReadyNode::Draft(Box::new(clone_draft(ctx, &stored[id], budget).await?))
            }
            PlannedNode::Custom(content) => {
                ReadyNode::Draft(Box::new(custom_draft(ctx, content, budget).await?))
            }
        });
    }
    Ok(ReadyLevel::Staged(nodes))
}

fn common_source(
    level: &[PlannedNode<'_>],
    stored: &HashMap<i32, StoredNode>,
) -> Option<ReadyLevel> {
    let mut src = None;
    let mut msg_ids = Vec::with_capacity(level.len());
    for node in level {
        let PlannedNode::Stored(id) = node else {
            return None;
        };
        let source = stored.get(id)?;
        if *src.get_or_insert(&source.peer) != &source.peer {
            return None;
        }
        msg_ids.push(source.native_id());
    }
    let src = src?.clone();
    Some(ReadyLevel::Direct { src, msg_ids })
}

async fn custom_draft(
    ctx: &ExtCtx<'_>,
    content: &[OutSegment],
    budget: &mut StageBudget,
) -> Result<Draft, EngineError> {
    let content = resolve_contacts(ctx.bridge, content).await?;
    let media = prepare_within(&content, ctx.media_cfg, budget).await?;
    let (reply_id, uid_map) = resolve_node_refs(ctx.store, ctx.bridge, &media.segments).await;
    let elements = encode_prepared(&media, reply_id, &uid_map)?;
    Ok(Draft { elements, media })
}

/// Copies a stored message, staging its media again because both bridges only send local files.
async fn clone_draft(
    ctx: &ExtCtx<'_>,
    source: &StoredNode,
    budget: &mut StageBudget,
) -> Result<Draft, EngineError> {
    let mut elements = host_elements(ctx.bridge, source).await?;
    let mut uploads = Vec::new();
    let mut slots = Vec::new();
    for (slot, element) in elements.iter().enumerate() {
        if let Some(upload) = media_upload(ctx, &source.msg, element).await? {
            uploads.push(upload);
            slots.push(slot);
        }
    }
    let media = prepare_within(&uploads, ctx.media_cfg, budget).await?;
    let encoded = encode_prepared(&media, None, &HashMap::new())?;
    for (slot, element) in slots.into_iter().zip(encoded) {
        elements[slot] = element;
    }
    Ok(Draft { elements, media })
}

async fn host_elements(
    bridge: &BridgeHandle,
    source: &StoredNode,
) -> Result<Vec<Value>, EngineError> {
    let args = vec![peer_json(&source.peer), json!([source.native_id()])];
    let reply = call_svc(bridge, "msg", "getMsgsByMsgId", args).await?;
    if let Some(reason) = host_rejection(&reply) {
        return Err(EngineError::HostRejected(reason));
    }
    let record = reply
        .pointer("/msgList/0")
        .filter(|record| is_chat_record(record));
    let elements = record
        .and_then(|record| record.get("elements")?.as_array())
        .filter(|elements| !elements.is_empty());
    elements.cloned().ok_or_else(|| {
        EngineError::NotFound(format!("message {} on the host", source.msg.onebot_id))
    })
}

async fn media_upload(
    ctx: &ExtCtx<'_>,
    msg: &MessageView,
    element: &Value,
) -> Result<Option<OutSegment>, EngineError> {
    let upload = match decode_element(element, msg.native_msg_id) {
        Some(MessageSegment::Image {
            element_id,
            summary,
            sub_type,
            ..
        }) => OutSegment::Image {
            path_or_url: inline_media(ctx, msg, &element_id).await?,
            summary,
            sub_type,
        },
        Some(MessageSegment::File {
            element_id,
            file_name,
            ..
        }) => OutSegment::File {
            path: inline_media(ctx, msg, &element_id).await?,
            name: Some(file_name),
        },
        Some(MessageSegment::Record { element_id, .. }) => OutSegment::Record {
            path_or_url: inline_media(ctx, msg, &element_id).await?,
        },
        Some(MessageSegment::Video { element_id, .. }) => OutSegment::Video {
            path_or_url: inline_media(ctx, msg, &element_id).await?,
        },
        _ => return Ok(None),
    };
    Ok(Some(upload))
}

async fn inline_media(
    ctx: &ExtCtx<'_>,
    msg: &MessageView,
    element_id: &str,
) -> Result<String, EngineError> {
    let media = fetch_media(ctx.store, ctx.bridge, ctx.media_cfg, msg, element_id).await?;
    let bytes = tokio::fs::read(&media.local_path).await?;
    Ok(format!("base64://{}", B64.encode(bytes)))
}

fn encode_prepared(
    media: &PreparedOutbound,
    reply_id: Option<u64>,
    uid_map: &HashMap<u64, String>,
) -> Result<Vec<Value>, EngineError> {
    encode_out_elements(
        &media.segments,
        reply_id,
        uid_map,
        &media.image_meta,
        &media.video_meta,
        &media.record_secs,
    )
}

/// Tracks what one forward sent to the self chat, so that all of it is recalled.
struct Staging<'a> {
    ctx: &'a ExtCtx<'a>,
    self_peer: Peer,
    drafts: Vec<String>,
}

impl Staging<'_> {
    async fn forward(&mut self, levels: &[ReadyLevel], dst: &Peer) -> Result<Value, EngineError> {
        let Some((outermost, inner)) = levels.split_last() else {
            return Err(EngineError::Decode("forward node list is empty".into()));
        };
        let self_peer = self.self_peer.clone();
        let mut cards = Vec::with_capacity(inner.len());
        for level in inner {
            let reply = self.forward_level(level, &cards, &self_peer).await?;
            cards.push(self.keep_draft(&reply).await?);
        }
        self.forward_level(outermost, &cards, dst).await
    }

    async fn forward_level(
        &mut self,
        level: &ReadyLevel,
        cards: &[String],
        dst: &Peer,
    ) -> Result<Value, EngineError> {
        let (src, msg_ids) = match level {
            ReadyLevel::Direct { src, msg_ids } => (src.clone(), msg_ids.clone()),
            ReadyLevel::Staged(nodes) => {
                let staged = self.stage(nodes, cards).await?;
                (self.self_peer.clone(), staged)
            }
        };
        let call = RpcCall::MultiForward {
            src,
            dst: dst.clone(),
            msg_ids,
        };
        let limit = CARD_CONFIRM_WAIT + BRIDGE_REPLY_MARGIN;
        Ok(self.ctx.bridge.call(call, limit).await?)
    }

    async fn stage(
        &mut self,
        nodes: &[ReadyNode],
        cards: &[String],
    ) -> Result<Vec<String>, EngineError> {
        let mut msg_ids = Vec::with_capacity(nodes.len());
        for node in nodes {
            msg_ids.push(match node {
                ReadyNode::InSelfChat(id) => id.clone(),
                ReadyNode::Card(level) => cards[*level].clone(),
                ReadyNode::Draft(draft) => {
                    let reply = self.send_draft(draft).await?;
                    self.keep_draft(&reply).await?
                }
            });
        }
        Ok(msg_ids)
    }

    async fn send_draft(&self, draft: &Draft) -> Result<Value, EngineError> {
        let mut elements = draft.elements.clone();
        relay_outbound_files(self.ctx.bridge, &mut elements).await?;
        let wait = draft.media.send_wait(FORWARD_RPC_TIMEOUT);
        let call = RpcCall::SendMsg {
            peer: self.self_peer.clone(),
            elements,
            wait_ms: duration_ms(wait),
        };
        let limit = wait + BRIDGE_REPLY_MARGIN;
        Ok(self.ctx.bridge.call(call, limit).await?)
    }

    /// Stores the draft, because only a stored message can be marked recalled in advance.
    async fn keep_draft(&mut self, reply: &Value) -> Result<String, EngineError> {
        let id = confirmed_msg_id(reply)?;
        self.drafts.push(id.clone());
        if let (Some(uin), Some(raw)) = (self.ctx.self_uin, reply.get("raw")) {
            let self_chat = ConversationId::Private { uin };
            persist_history_item(self.ctx.store, self.ctx.bridge, self_chat, raw).await;
        }
        Ok(id)
    }

    /// Marks the drafts recalled first, so the host's recall push finds nothing left to report.
    async fn recall_drafts(self) {
        if self.drafts.is_empty() {
            return;
        }
        for native_id in self.drafts.iter().filter_map(|id| id.parse().ok()) {
            let _ = self.ctx.store.messages().mark_recalled(native_id);
        }
        let call = RpcCall::RecallMsg {
            peer: self.self_peer,
            msg_ids: self.drafts,
        };
        let _ = self.ctx.bridge.call(call, FORWARD_RPC_TIMEOUT).await;
    }
}

fn confirmed_msg_id(reply: &Value) -> Result<String, EngineError> {
    let status = reply.get("sendStatus").and_then(Value::as_i64);
    if status != Some(2) {
        return Err(EngineError::Decode(format!(
            "staged send not confirmed (status={})",
            status.unwrap_or(-1)
        )));
    }
    reply
        .get("msgId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or_else(|| EngineError::Decode("staged send missing msgId".into()))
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use bridge::{BridgeEvent, BridgeFrame, BridgeServer, RpcReply};
    use control::{MediaConfig, MediaView};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::media::tests::{RpcLog, rpc_bridge, split_dirs};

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

    fn group_peer(group_id: &str) -> Peer {
        Peer {
            chat_type: ChatType::Group,
            peer_uid: group_id.into(),
            guild_id: String::new(),
        }
    }

    fn self_ctx<'a>(
        store: &'a EngineStore,
        bridge: &'a BridgeHandle,
        media_cfg: &'a MediaConfig,
    ) -> ExtCtx<'a> {
        ExtCtx {
            store,
            bridge,
            media_cfg,
            self_uid: Some("u_self"),
            self_uin: Some(10001),
            self_nick: "Bot",
        }
    }

    struct SendFixture {
        base: PathBuf,
        media_cfg: MediaConfig,
        store: EngineStore,
        bridge: BridgeHandle,
        log: RpcLog,
        tasks: Vec<JoinHandle<()>>,
    }

    impl Drop for SendFixture {
        fn drop(&mut self) {
            self.tasks.iter().for_each(JoinHandle::abort);
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    impl SendFixture {
        async fn new(label: &str) -> Self {
            let (base, media_cfg) = split_dirs(label);
            let store = EngineStore::open(&base.join("engine.redb")).expect("open");
            let (bridge, log, tasks) = rpc_bridge(label, drafting_host).await;
            Self {
                base,
                media_cfg,
                store,
                bridge,
                log,
                tasks,
            }
        }

        fn stored_in_group(&self, group_id: u64, native_msg_id: u64) -> ForwardNode {
            let mut msg = owner_of(native_msg_id, vec![]);
            msg.conversation = ConversationId::Group { group_id };
            let view = self.store.messages().save(&msg).expect("save");
            ForwardNode::Existing {
                message_id: view.onebot_id,
            }
        }

        async fn send(&self, nodes: &[ForwardNode]) -> Result<Option<Value>, EngineError> {
            let ctx = self_ctx(&self.store, &self.bridge, &self.media_cfg);
            send_custom_forward(&ctx, &group_peer("2"), nodes, "u_self").await
        }

        fn calls(&self) -> Vec<RpcCall> {
            self.log.lock().expect("log").clone()
        }

        fn cards(&self) -> Vec<RpcCall> {
            let mut calls = self.calls();
            calls.retain(|call| matches!(call, RpcCall::MultiForward { .. }));
            calls
        }
    }

    fn self_chat() -> Peer {
        Peer {
            chat_type: ChatType::C2c,
            peer_uid: "u_self".into(),
            guild_id: String::new(),
        }
    }

    fn sent_card(src: Peer, dst: Peer, msg_ids: &[&str]) -> RpcCall {
        RpcCall::MultiForward {
            src,
            dst,
            msg_ids: msg_ids.iter().map(|id| (*id).into()).collect(),
        }
    }

    fn text_node(text: &str) -> ForwardNode {
        ForwardNode::Custom {
            content: vec![OutSegment::Text { text: text.into() }],
        }
    }

    fn self_chat_reply(msg_id: &str) -> Value {
        let raw = json!({
            "msgId": msg_id, "chatType": 1, "peerUid": "u_self", "senderUid": "u_self",
            "senderUin": "10001", "msgTime": "1700000000", "sendStatus": 2,
            "elements": [{ "elementType": 1, "textElement": { "content": "x", "atType": 0 } }],
        });
        json!({ "msgId": msg_id, "sendStatus": 2, "raw": raw })
    }

    /// Host that names each draft after its text; the text of group message N is `70N`.
    fn drafting_host(call: &RpcCall) -> Value {
        match call {
            RpcCall::SendMsg { elements, .. } => {
                let mut texts = elements
                    .iter()
                    .filter_map(|el| el["textElement"]["content"].as_str());
                self_chat_reply(texts.next().expect("draft text"))
            }
            RpcCall::MultiForward { dst, .. } => match dst.peer_uid.as_str() {
                "u_self" => self_chat_reply("7100"),
                _ => self_chat_reply("7200"),
            },
            RpcCall::WriteFile { .. } => json!({ "path": "/host/copy.bin" }),
            RpcCall::ServiceCall { fn_name, args, .. } if fn_name == "getMsgsByMsgId" => {
                let asked = args[1][0].as_str().expect("message id");
                let mut record = text_record(asked, format!("70{asked}"));
                if asked == "12" {
                    let picture = json!({ "elementType": 2, "elementId": "p1",
                        "picElement": { "sourcePath": "/gone.png", "fileUuid": "group-only" } });
                    record["elements"]
                        .as_array_mut()
                        .expect("elements")
                        .insert(0, picture);
                }
                json!({ "result": 0, "msgList": [record] })
            }
            _ => json!({}),
        }
    }

    #[tokio::test]
    async fn stored_nodes_of_one_chat_are_forwarded_from_there() {
        let fx = SendFixture::new("fwd_direct").await;
        let nodes = [fx.stored_in_group(1, 11), fx.stored_in_group(1, 12)];
        fx.send(&nodes).await.expect("forward");
        let expected = sent_card(group_peer("1"), group_peer("2"), &["11", "12"]);
        assert_eq!(fx.calls(), [expected]);
    }

    #[tokio::test]
    async fn stored_nodes_of_two_chats_are_cloned_into_the_self_chat() {
        let fx = SendFixture::new("fwd_two_chats").await;
        let nodes = [fx.stored_in_group(1, 11), fx.stored_in_group(3, 13)];
        fx.send(&nodes).await.expect("forward");
        let expected = sent_card(self_chat(), group_peer("2"), &["7011", "7013"]);
        assert_eq!(fx.cards(), [expected]);
    }

    #[tokio::test]
    async fn mixed_nodes_are_drafted_in_order_and_recalled_without_a_notice() {
        let fx = SendFixture::new("fwd_mixed").await;
        let nodes = [
            fx.stored_in_group(1, 11),
            text_node("7001"),
            ForwardNode::Nested {
                nodes: vec![text_node("7002")],
            },
        ];
        fx.send(&nodes).await.expect("forward");

        let inner = sent_card(self_chat(), self_chat(), &["7002"]);
        let outer = sent_card(self_chat(), group_peer("2"), &["7011", "7001", "7100"]);
        assert_eq!(fx.cards(), [inner, outer]);

        let Some(RpcCall::RecallMsg { msg_ids, .. }) = fx.calls().pop() else {
            panic!("drafts must be recalled last");
        };
        assert_eq!(msg_ids, ["7002", "7100", "7011", "7001"]);
        for draft in [7001, 7002, 7011, 7100] {
            let messages = fx.store.messages();
            let known = messages.onebot_id_for_native(draft).expect("lookup");
            assert!(known.is_some(), "draft {draft} is stored");
            let transition = messages.mark_recalled(draft).expect("mark");
            assert!(transition.is_none(), "draft {draft} is already recalled");
        }
    }

    #[tokio::test]
    async fn cloned_media_is_sent_from_a_fresh_copy() {
        let fx = SendFixture::new("fwd_clone_media").await;
        let picture = MessageSegment::Image {
            element_id: "p1".into(),
            file_name: "a.png".into(),
            path: None,
            md5: None,
            size: 6,
            is_gif: false,
            summary: None,
            sub_type: None,
        };
        let msg = owner_of(12, vec![picture]);
        let view = fx.store.messages().save(&msg).expect("save");
        let cache_dir = fx.media_cfg.cache_dir.as_deref().expect("cache dir");
        let cached = std::fs::canonicalize(cache_dir)
            .expect("canonical cache")
            .join("12_p1.bin");
        std::fs::write(&cached, b"pixels").expect("cache file");
        let media = MediaView {
            native_msg_id: 12,
            element_id: "p1".into(),
            file_name: "a.png".into(),
            local_path: cached.to_string_lossy().into_owned(),
            size: 6,
            sha256: None,
            md5: None,
        };
        fx.store.media().save(&media).expect("cache row");

        let stored = ForwardNode::Existing {
            message_id: view.onebot_id,
        };
        fx.send(&[stored, text_node("7001")])
            .await
            .expect("forward");

        let calls = fx.calls();
        let clone = calls.iter().find_map(|call| match call {
            RpcCall::SendMsg { elements, .. } => Some(elements),
            _ => None,
        });
        let clone = clone.expect("clone sent");
        assert_eq!(clone[0]["picElement"]["sourcePath"], "/host/copy.bin");
        assert!(clone[0]["picElement"].get("fileUuid").is_none());
        assert_eq!(clone[1]["textElement"]["content"], "7012");
        let relayed = calls.iter().find_map(|call| match call {
            RpcCall::WriteFile { data, .. } => Some(data.as_str()),
            _ => None,
        });
        assert_eq!(relayed, Some("cGl4ZWxz"));
    }

    #[tokio::test]
    async fn an_unknown_stored_node_fails_before_any_rpc() {
        let fx = SendFixture::new("fwd_unknown").await;
        let unknown = ForwardNode::Existing { message_id: 404 };
        let err = fx.send(&[text_node("7001"), unknown]).await;
        assert!(matches!(err, Err(EngineError::NotFound(_))));
        assert!(fx.calls().is_empty());
    }

    #[tokio::test]
    async fn cards_nest_three_levels_deep_at_most() {
        let fx = SendFixture::new("fwd_depth").await;
        let nest = |nodes: Vec<ForwardNode>| vec![ForwardNode::Nested { nodes }];
        let three_deep = nest(nest(nest(vec![text_node("7001")])));
        fx.send(&three_deep).await.expect("three levels");
        let sent = fx.calls().len();
        assert!(fx.send(&nest(three_deep)).await.is_err());
        assert_eq!(fx.calls().len(), sent);
    }

    #[tokio::test]
    async fn custom_forward_rejects_over_100_nodes_before_rpc() {
        let sock = sock_path("cap100");
        let db = std::env::temp_dir().join(format!("cym_fwd_cap_{}.redb", std::process::id()));
        let store = EngineStore::open(&db).expect("open");
        let (_server, handle, _events) = BridgeServer::bind(&sock).expect("bind");
        let media_cfg = MediaConfig::default();
        let nodes = [ForwardNode::Nested {
            nodes: vec![ForwardNode::Custom { content: vec![] }; 100],
        }];

        let ctx = self_ctx(&store, &handle, &media_cfg);
        let err = send_custom_forward(&ctx, &group_peer("2"), &nodes, "u_self")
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

        let nodes = vec![
            ForwardNode::Custom { content: vec![] },
            ForwardNode::Custom { content: vec![] },
        ];
        let media_cfg = MediaConfig::default();
        let ctx = self_ctx(&store, &handle, &media_cfg);
        let err = send_custom_forward(&ctx, &group_peer("2"), &nodes, "u_self").await;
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
