use std::collections::HashMap;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use control::{
    AlertSeverity, AlertView, ConversationId, ConversationRecord, ForwardNodeView, MediaView,
    MessageOrder, MessageSegment, MessageView, OutSegment, OutboxStatus, OutboxView,
};
use redb::{Database, ReadableTable, ReadableTableMetadata, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::error::EngineError;
use crate::forward::forward_cards;
use crate::outbox::QueuedSend;

const MESSAGES: TableDefinition<(&str, i64, u64), &[u8]> = TableDefinition::new("messages");
const MSG_BY_NATIVE: TableDefinition<u64, &[u8]> = TableDefinition::new("msg_by_native");
const ONEBOT_IDS: TableDefinition<i32, u64> = TableDefinition::new("onebot_ids");
const NATIVE_BY_ONEBOT: TableDefinition<u64, i32> = TableDefinition::new("native_by_onebot");
const FORWARD_INDEX: TableDefinition<&str, u64> = TableDefinition::new("forward_index");
const FORWARD_NODES: TableDefinition<u64, u64> = TableDefinition::new("forward_nodes");
const CONVERSATIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("conversations");
const UID_TO_UIN: TableDefinition<&str, u64> = TableDefinition::new("uid_to_uin");
const UIN_TO_UID: TableDefinition<u64, &str> = TableDefinition::new("uin_to_uid");
const OUTBOX: TableDefinition<u64, &[u8]> = TableDefinition::new("outbox");
const MEDIA: TableDefinition<&str, &[u8]> = TableDefinition::new("media");
const MEDIA_BY_NAME: TableDefinition<&str, &[u8]> = TableDefinition::new("media_by_name");
const ALERTS: TableDefinition<u64, &[u8]> = TableDefinition::new("alerts");
const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
const MEMBER_CARDS: TableDefinition<(u64, u64), &[u8]> = TableDefinition::new("member_cards");

const META_NEXT_ONEBOT_ID: &str = "next_onebot_id";
const META_NEXT_JOB_ID: &str = "next_job_id";
const META_NEXT_ALERT_ID: &str = "next_alert_id";
const SEQ_SCAN_LIMIT: usize = 500;

#[derive(Debug, Clone)]
pub struct NewMessage {
    pub native_msg_id: u64,
    pub conversation: ConversationId,
    pub peer_uid: String,
    pub peer_name: String,
    pub sender_uin: Option<u64>,
    pub sender_uid: String,
    pub sender_name: String,
    pub sender_card: Option<String>,
    pub sender_role: Option<String>,
    pub msg_seq: Option<u64>,
    pub temp_group_id: Option<u64>,
    pub msg_time_ms: i64,
    pub segments: Vec<MessageSegment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NativeIndex {
    conv_key: String,
    msg_time_ms: i64,
    onebot_id: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MediaPointer {
    native_msg_id: u64,
    element_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredOutbox {
    view: OutboxView,
    #[serde(default)]
    segments: Vec<OutSegment>,
    #[serde(default)]
    temp_group_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MemberCard {
    #[serde(default)]
    card: String,
    #[serde(default)]
    at_ms: i64,
}

/// A group card that differs from the last observed one: `(uin, card_old, card_new)`.
pub type CardChange = (u64, String, String);

/// Persistent single-file redb store owned by the engine process.
pub struct EngineStore {
    db: Database,
    /// In-memory, never persisted: last full member-list pull per group.
    member_pulls: Mutex<HashMap<u64, Instant>>,
    forced_member_pulls: Mutex<HashMap<u64, Instant>>,
    member_pull_gates: Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>,
}

impl EngineStore {
    pub fn open(path: &Path) -> Result<Self, EngineError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let db = Database::create(path)?;
        std::fs::set_permissions(path, Permissions::from_mode(0o600))?;
        init_tables(&db)?;
        Ok(Self {
            db,
            member_pulls: Mutex::new(HashMap::new()),
            forced_member_pulls: Mutex::new(HashMap::new()),
            member_pull_gates: Mutex::new(HashMap::new()),
        })
    }

    pub fn messages(&self) -> MessageRepo<'_> {
        MessageRepo { db: &self.db }
    }

    pub fn identities(&self) -> IdentityRepo<'_> {
        IdentityRepo { db: &self.db }
    }

    pub fn outbox(&self) -> OutboxRepo<'_> {
        OutboxRepo { db: &self.db }
    }

    pub fn media(&self) -> MediaRepo<'_> {
        MediaRepo { db: &self.db }
    }

    pub fn alerts(&self) -> AlertRepo<'_> {
        AlertRepo { db: &self.db }
    }

    pub fn members(&self) -> MemberRepo<'_> {
        MemberRepo { db: &self.db }
    }

    /// Claims a group's member-list pull unless another one started within `cooldown`.
    pub fn claim_member_pull(&self, group_id: u64, now: Instant, cooldown: Duration) -> bool {
        claim_slot(&self.member_pulls, group_id, now, cooldown)
    }

    /// Claims a caller-requested forced member refresh, tracked apart from identity fallbacks.
    pub fn claim_forced_member_pull(
        &self,
        group_id: u64,
        now: Instant,
        cooldown: Duration,
    ) -> bool {
        claim_slot(&self.forced_member_pulls, group_id, now, cooldown)
    }

    /// Serializes member-list fallbacks within one group so later callers reuse the first pull.
    pub fn member_pull_gate(&self, group_id: u64) -> Arc<tokio::sync::Mutex<()>> {
        let Ok(mut gates) = self.member_pull_gates.lock() else {
            return Arc::default();
        };
        gates.retain(|_, gate| Arc::strong_count(gate) > 1);
        Arc::clone(gates.entry(group_id).or_default())
    }
}

fn claim_slot(
    slots: &Mutex<HashMap<u64, Instant>>,
    group_id: u64,
    now: Instant,
    cooldown: Duration,
) -> bool {
    let Ok(mut pulls) = slots.lock() else {
        return false;
    };
    let cooling = |at: &Instant| now.saturating_duration_since(*at) < cooldown;
    if pulls.get(&group_id).is_some_and(cooling) {
        return false;
    }
    pulls.retain(|_, at| cooling(at));
    pulls.insert(group_id, now);
    true
}

pub struct MessageRepo<'a> {
    db: &'a Database,
}

impl MessageRepo<'_> {
    pub fn save(&self, msg: &NewMessage) -> Result<MessageView, EngineError> {
        let (view, _) = self.save_if_new(msg)?;
        Ok(view)
    }

    /// Saves a message idempotently and reports whether a new row was inserted.
    pub fn save_if_new(&self, msg: &NewMessage) -> Result<(MessageView, bool), EngineError> {
        let tx = self.db.begin_write()?;
        let res = insert_message_tx(&tx, msg)?;
        tx.commit()?;
        Ok(res)
    }

    /// Returns the view only on the first transition to recalled, so each recall reports once.
    pub fn mark_recalled(&self, native_msg_id: u64) -> Result<Option<MessageView>, EngineError> {
        let tx = self.db.begin_write()?;
        let updated = mark_recalled_tx(&tx, native_msg_id)?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn get_by_onebot_id(&self, onebot_id: i32) -> Result<Option<MessageView>, EngineError> {
        let rx = self.db.begin_read()?;
        let ob_ids = rx.open_table(ONEBOT_IDS)?;
        let Some(native) = ob_ids.get(onebot_id)? else {
            return Ok(None);
        };
        read_message_by_native(&rx, native.value())
    }

    pub fn get_by_forward_res_id(&self, res_id: &str) -> Result<Option<MessageView>, EngineError> {
        let rx = self.db.begin_read()?;
        let fwd = rx.open_table(FORWARD_INDEX)?;
        let Some(native) = fwd.get(res_id)? else {
            return Ok(None);
        };
        read_message_by_native(&rx, native.value())
    }

    /// Returns the stored message whose expanded forward tree holds the node record `node_msg_id`.
    pub fn forward_node_owner(&self, node_msg_id: u64) -> Result<Option<MessageView>, EngineError> {
        let rx = self.db.begin_read()?;
        let nodes = rx.open_table(FORWARD_NODES)?;
        let Some(owner) = nodes.get(node_msg_id)? else {
            return Ok(None);
        };
        read_message_by_native(&rx, owner.value())
    }

    pub fn onebot_id_for_native(&self, native_msg_id: u64) -> Result<Option<i32>, EngineError> {
        let rx = self.db.begin_read()?;
        let tbl = rx.open_table(NATIVE_BY_ONEBOT)?;
        Ok(tbl.get(native_msg_id)?.map(|v| v.value()))
    }

    /// Finds a message by `msg_seq` among the newest stored messages of one conversation.
    pub fn onebot_id_for_seq(
        &self,
        conversation: ConversationId,
        seq: u64,
    ) -> Result<Option<i32>, EngineError> {
        let key = conversation.key();
        let rx = self.db.begin_read()?;
        let msgs = rx.open_table(MESSAGES)?;
        let range = (key.as_str(), i64::MIN, 0u64)..=(key.as_str(), i64::MAX, u64::MAX);
        for entry in msgs.range(range)?.rev().take(SEQ_SCAN_LIMIT) {
            let (_, raw) = entry?;
            let view: MessageView = serde_json::from_slice(raw.value())?;
            if view.msg_seq == Some(seq) {
                return Ok(Some(view.onebot_id));
            }
        }
        Ok(None)
    }

    pub fn lookup_media_by_name(&self, name: &str) -> Result<Option<(u64, String)>, EngineError> {
        let rx = self.db.begin_read()?;
        let tbl = rx.open_table(MEDIA_BY_NAME)?;
        let Some(raw) = tbl.get(name)? else {
            return Ok(None);
        };
        let ptr: MediaPointer = serde_json::from_slice(raw.value())?;
        Ok(Some((ptr.native_msg_id, ptr.element_id)))
    }

    pub fn list(
        &self,
        conversation: Option<ConversationId>,
        after_onebot_id: Option<i32>,
        before_onebot_id: Option<i32>,
        order: MessageOrder,
        limit: usize,
    ) -> Result<Vec<MessageView>, EngineError> {
        let rx = self.db.begin_read()?;
        let ob_ids = rx.open_table(ONEBOT_IDS)?;
        match order {
            MessageOrder::Forward => {
                list_forward(&rx, &ob_ids, conversation, after_onebot_id, limit)
            }
            MessageOrder::Recent => {
                list_recent(&rx, &ob_ids, conversation, before_onebot_id, limit)
            }
        }
    }

    pub fn count(&self) -> Result<u64, EngineError> {
        let rx = self.db.begin_read()?;
        let tbl = rx.open_table(ONEBOT_IDS)?;
        Ok(tbl.len()?)
    }

    /// Deletes up to `limit` messages older than `cutoff_ms` with the index and media rows they own.
    pub fn prune_before(&self, cutoff_ms: i64, limit: usize) -> Result<PruneReport, EngineError> {
        let tx = self.db.begin_write()?;
        let (removed, victims) = take_old_messages_tx(&tx, cutoff_ms, limit)?;
        let mut media_paths = Vec::new();
        for view in &victims {
            for (holder, segments) in unindex_message_tx(&tx, view)? {
                media_paths.extend(drop_media_rows_tx(&tx, holder, segments)?);
            }
        }
        tx.commit()?;
        Ok(PruneReport {
            messages: removed,
            media_paths,
        })
    }
}

/// One prune batch: removed message rows and the cache files their media rows pointed at.
#[derive(Debug, Default)]
pub struct PruneReport {
    pub messages: usize,
    pub media_paths: Vec<String>,
}

pub struct IdentityRepo<'a> {
    db: &'a Database,
}

impl IdentityRepo<'_> {
    pub fn lookup_uin(&self, uid: &str) -> Result<Option<u64>, EngineError> {
        let rx = self.db.begin_read()?;
        let tbl = rx.open_table(UID_TO_UIN)?;
        Ok(tbl.get(uid)?.map(|v| v.value()))
    }

    pub fn lookup_uid(&self, uin: u64) -> Result<Option<String>, EngineError> {
        let rx = self.db.begin_read()?;
        let tbl = rx.open_table(UIN_TO_UID)?;
        Ok(tbl.get(uin)?.map(|v| v.value().to_string()))
    }

    pub fn put(&self, pairs: &[(String, u64)]) -> Result<(), EngineError> {
        let tx = self.db.begin_write()?;
        put_identities_tx(&tx, pairs)?;
        tx.commit()?;
        Ok(())
    }
}

pub struct MemberRepo<'a> {
    db: &'a Database,
}

impl MemberRepo<'_> {
    /// Records observed cards and returns changes; first sightings and older observations report nothing.
    pub fn observe_cards(
        &self,
        group_id: u64,
        at_ms: i64,
        cards: &[(u64, String)],
    ) -> Result<Vec<CardChange>, EngineError> {
        let tx = self.db.begin_write()?;
        let changes = observe_cards_tx(&tx, group_id, at_ms, cards)?;
        tx.commit()?;
        Ok(changes)
    }
}

pub struct OutboxRepo<'a> {
    db: &'a Database,
}

impl OutboxRepo<'_> {
    pub fn create(
        &self,
        conversation: ConversationId,
        segments: &[OutSegment],
        temp_group_id: Option<u64>,
        now_ms: i64,
    ) -> Result<OutboxView, EngineError> {
        let tx = self.db.begin_write()?;
        let record = create_outbox_tx(&tx, conversation, segments, temp_group_id, now_ms)?;
        tx.commit()?;
        Ok(record)
    }

    pub fn update_status(
        &self,
        job_id: u64,
        status: OutboxStatus,
        now_ms: i64,
        native_msg_id: Option<u64>,
        onebot_id: Option<i32>,
        error: Option<String>,
    ) -> Result<(), EngineError> {
        let tx = self.db.begin_write()?;
        update_outbox_tx(&tx, job_id, status, now_ms, native_msg_id, onebot_id, error)?;
        tx.commit()?;
        Ok(())
    }

    /// Marks in-flight Sending jobs Unknown and returns persisted Queued jobs for replay.
    pub fn recover_on_start(&self, now_ms: i64) -> Result<(usize, Vec<QueuedSend>), EngineError> {
        let tx = self.db.begin_write()?;
        let result = recover_outbox_tx(&tx, now_ms)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn list(&self, limit: usize) -> Result<Vec<OutboxView>, EngineError> {
        let rx = self.db.begin_read()?;
        let outbox = rx.open_table(OUTBOX)?;
        let mut out = Vec::new();
        for entry in outbox.iter()?.rev() {
            let (_, v) = entry?;
            let stored: StoredOutbox = serde_json::from_slice(v.value())?;
            out.push(stored.view);
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }
}

pub struct MediaRepo<'a> {
    db: &'a Database,
}

impl MediaRepo<'_> {
    pub fn save(&self, media: &MediaView) -> Result<(), EngineError> {
        let key = format!("{}:{}", media.native_msg_id, media.element_id);
        let bytes = serde_json::to_vec(media)?;
        let tx = self.db.begin_write()?;
        tx.open_table(MEDIA)?
            .insert(key.as_str(), bytes.as_slice())?;
        tx.commit()?;
        Ok(())
    }

    pub fn get(
        &self,
        native_msg_id: u64,
        element_id: &str,
    ) -> Result<Option<MediaView>, EngineError> {
        let key = format!("{native_msg_id}:{element_id}");
        let rx = self.db.begin_read()?;
        let tbl = rx.open_table(MEDIA)?;
        match tbl.get(key.as_str())? {
            Some(raw) => Ok(Some(serde_json::from_slice(raw.value())?)),
            None => Ok(None),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertFilter {
    ActiveOnly,
    IncludeAcked,
}

pub struct AlertRepo<'a> {
    db: &'a Database,
}

impl AlertRepo<'_> {
    pub fn raise(
        &self,
        key: &str,
        severity: AlertSeverity,
        message: &str,
        now_ms: i64,
    ) -> Result<AlertView, EngineError> {
        let tx = self.db.begin_write()?;
        let alert = raise_alert_tx(&tx, key, severity, message, now_ms)?;
        tx.commit()?;
        Ok(alert)
    }

    pub fn ack(&self, alert_id: u64) -> Result<bool, EngineError> {
        let tx = self.db.begin_write()?;
        let found = ack_alert_tx(&tx, alert_id)?;
        tx.commit()?;
        Ok(found)
    }

    pub fn list(&self, filter: AlertFilter) -> Result<Vec<AlertView>, EngineError> {
        let rx = self.db.begin_read()?;
        let alerts = rx.open_table(ALERTS)?;
        let mut out = Vec::new();
        for entry in alerts.iter()?.rev() {
            let (_, v) = entry?;
            let rec: AlertView = serde_json::from_slice(v.value())?;
            if filter == AlertFilter::IncludeAcked || !rec.acked {
                out.push(rec);
            }
        }
        Ok(out)
    }
}

fn init_tables(db: &Database) -> Result<(), EngineError> {
    let tx = db.begin_write()?;
    {
        let _ = tx.open_table(MESSAGES)?;
        let _ = tx.open_table(MSG_BY_NATIVE)?;
        let _ = tx.open_table(ONEBOT_IDS)?;
        let _ = tx.open_table(NATIVE_BY_ONEBOT)?;
        let _ = tx.open_table(FORWARD_INDEX)?;
        let _ = tx.open_table(FORWARD_NODES)?;
        let _ = tx.open_table(CONVERSATIONS)?;
        let _ = tx.open_table(UID_TO_UIN)?;
        let _ = tx.open_table(UIN_TO_UID)?;
        let _ = tx.open_table(OUTBOX)?;
        let _ = tx.open_table(MEDIA)?;
        let _ = tx.open_table(MEDIA_BY_NAME)?;
        let _ = tx.open_table(ALERTS)?;
        let _ = tx.open_table(META)?;
        let _ = tx.open_table(MEMBER_CARDS)?;
    }
    tx.commit()?;
    Ok(())
}

fn list_forward(
    rx: &redb::ReadTransaction,
    ob_ids: &redb::ReadOnlyTable<i32, u64>,
    conversation: Option<ConversationId>,
    after_onebot_id: Option<i32>,
    limit: usize,
) -> Result<Vec<MessageView>, EngineError> {
    let start = after_onebot_id.map_or(1, |id| id.saturating_add(1));
    let mut out = Vec::new();
    for entry in ob_ids.range(start..)? {
        let (_, native_guard) = entry?;
        if let Some(msg) = read_message_by_native(rx, native_guard.value())?
            && conversation.is_none_or(|c| c == msg.conversation)
        {
            out.push(msg);
            if out.len() >= limit {
                break;
            }
        }
    }
    Ok(out)
}

fn list_recent(
    rx: &redb::ReadTransaction,
    ob_ids: &redb::ReadOnlyTable<i32, u64>,
    conversation: Option<ConversationId>,
    before_onebot_id: Option<i32>,
    limit: usize,
) -> Result<Vec<MessageView>, EngineError> {
    let mut out = Vec::new();
    let iter = match before_onebot_id {
        Some(before) => ob_ids.range(..before)?,
        None => ob_ids.iter()?,
    };
    for entry in iter.rev() {
        let (_, native_guard) = entry?;
        if let Some(msg) = read_message_by_native(rx, native_guard.value())?
            && conversation.is_none_or(|c| c == msg.conversation)
        {
            out.push(msg);
            if out.len() >= limit {
                break;
            }
        }
    }
    Ok(out)
}

fn insert_message_tx(
    tx: &redb::WriteTransaction,
    msg: &NewMessage,
) -> Result<(MessageView, bool), EngineError> {
    let mut msgs = tx.open_table(MESSAGES)?;
    let mut by_native = tx.open_table(MSG_BY_NATIVE)?;
    if let Some(existing) = lookup_existing_message(&by_native, &msgs, msg.native_msg_id)? {
        return Ok((existing, false));
    }

    let mut meta = tx.open_table(META)?;
    let raw_id = next_counter(&mut meta, META_NEXT_ONEBOT_ID)?;
    let onebot_id = i32::try_from(raw_id)
        .map_err(|_| EngineError::Storage("onebot_id counter overflowed i32".into()))?;
    let conv_key = msg.conversation.key();
    let view = build_message_view(msg, onebot_id);
    let encoded = serde_json::to_vec(&view)?;
    let index = serde_json::to_vec(&NativeIndex {
        conv_key: conv_key.clone(),
        msg_time_ms: msg.msg_time_ms,
        onebot_id,
    })?;

    msgs.insert(
        (conv_key.as_str(), msg.msg_time_ms, msg.native_msg_id),
        encoded.as_slice(),
    )?;
    by_native.insert(msg.native_msg_id, index.as_slice())?;
    tx.open_table(ONEBOT_IDS)?
        .insert(onebot_id, msg.native_msg_id)?;
    tx.open_table(NATIVE_BY_ONEBOT)?
        .insert(msg.native_msg_id, onebot_id)?;
    upsert_conversation_tx(tx, &conv_key, msg)?;
    index_forward_segments_tx(tx, msg)?;
    index_media_segments_tx(tx, msg)?;
    if let Some(uin) = msg.sender_uin {
        put_identities_tx(tx, &[(msg.sender_uid.clone(), uin)])?;
    }
    Ok((view, true))
}

fn upsert_conversation_tx(
    tx: &redb::WriteTransaction,
    conv_key: &str,
    msg: &NewMessage,
) -> Result<(), EngineError> {
    let mut convs = tx.open_table(CONVERSATIONS)?;
    let existing_title = convs
        .get(conv_key)?
        .and_then(|v| serde_json::from_slice::<ConversationRecord>(v.value()).ok())
        .map(|r| r.title);
    let title = match msg.conversation {
        _ if !msg.peer_name.is_empty() => msg.peer_name.clone(),
        ConversationId::Group { group_id } => {
            existing_title.unwrap_or_else(|| format!("Group {group_id}"))
        }
        ConversationId::Private { .. } => msg.sender_name.clone(),
    };
    let rec = serde_json::to_vec(&ConversationRecord {
        id: msg.conversation,
        peer_uid: msg.peer_uid.clone(),
        title,
        last_msg_time_ms: msg.msg_time_ms,
    })?;
    convs.insert(conv_key, rec.as_slice())?;
    Ok(())
}

fn index_forward_segments_tx(
    tx: &redb::WriteTransaction,
    msg: &NewMessage,
) -> Result<(), EngineError> {
    let mut by_res = tx.open_table(FORWARD_INDEX)?;
    let mut by_node = tx.open_table(FORWARD_NODES)?;
    let mut by_name = tx.open_table(MEDIA_BY_NAME)?;
    for card in forward_cards(&msg.segments) {
        let res_taken = card.res_id.is_empty() || by_res.get(card.res_id)?.is_some();
        if !res_taken {
            by_res.insert(card.res_id, msg.native_msg_id)?;
        }
        for node in card.nodes.unwrap_or_default() {
            if node.native_msg_id == 0 || node.native_msg_id == msg.native_msg_id {
                continue;
            }
            let node_taken = by_node.get(node.native_msg_id)?.is_some();
            if !node_taken {
                by_node.insert(node.native_msg_id, msg.native_msg_id)?;
            }
            index_node_media_tx(&mut by_name, node)?;
        }
    }
    Ok(())
}

fn take_old_messages_tx(
    tx: &redb::WriteTransaction,
    cutoff_ms: i64,
    limit: usize,
) -> Result<(usize, Vec<MessageView>), EngineError> {
    let conv_keys = tx
        .open_table(CONVERSATIONS)?
        .iter()?
        .map(|entry| entry.map(|(key, _)| key.value().to_owned()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut msgs = tx.open_table(MESSAGES)?;
    let (mut removed, mut views) = (0, Vec::new());
    for conv in &conv_keys {
        let range = (conv.as_str(), i64::MIN, 0u64)..(conv.as_str(), cutoff_ms, 0u64);
        let old = msgs
            .range(range)?
            .take(limit - removed)
            .map(|entry| {
                entry.map(|(key, raw)| {
                    let (_, time, native) = key.value();
                    (time, native, raw.value().to_vec())
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (time, native, raw) in old {
            msgs.remove((conv.as_str(), time, native))?;
            removed += 1;
            views.extend(serde_json::from_slice::<MessageView>(&raw).ok());
        }
        if removed >= limit {
            break;
        }
    }
    Ok((removed, views))
}

/// Drops a message's id and forward index rows, returning itself and the forward nodes it owned as media holders.
fn unindex_message_tx<'v>(
    tx: &redb::WriteTransaction,
    view: &'v MessageView,
) -> Result<Vec<(u64, &'v [MessageSegment])>, EngineError> {
    let native = view.native_msg_id;
    tx.open_table(MSG_BY_NATIVE)?.remove(native)?;
    tx.open_table(ONEBOT_IDS)?.remove(view.onebot_id)?;
    tx.open_table(NATIVE_BY_ONEBOT)?.remove(native)?;
    let mut by_res = tx.open_table(FORWARD_INDEX)?;
    let mut by_node = tx.open_table(FORWARD_NODES)?;
    let mut holders = vec![(native, view.segments.as_slice())];
    for card in forward_cards(&view.segments) {
        if by_res
            .get(card.res_id)?
            .is_some_and(|o| o.value() == native)
        {
            by_res.remove(card.res_id)?;
        }
        for node in card.nodes.unwrap_or_default() {
            if by_node
                .get(node.native_msg_id)?
                .is_some_and(|o| o.value() == native)
            {
                by_node.remove(node.native_msg_id)?;
                holders.push((node.native_msg_id, node.segments.as_slice()));
            }
        }
    }
    Ok(holders)
}

fn drop_media_rows_tx(
    tx: &redb::WriteTransaction,
    holder: u64,
    segments: &[MessageSegment],
) -> Result<Vec<String>, EngineError> {
    let mut by_name = tx.open_table(MEDIA_BY_NAME)?;
    for (_, keys) in segments.iter().filter_map(media_lookup_keys) {
        for key in keys.into_iter().flatten() {
            let points_here = by_name
                .get(key)?
                .and_then(|raw| serde_json::from_slice::<MediaPointer>(raw.value()).ok())
                .is_some_and(|ptr| ptr.native_msg_id == holder);
            if points_here {
                by_name.remove(key)?;
            }
        }
    }
    let mut media = tx.open_table(MEDIA)?;
    let (start, end) = (format!("{holder}:"), format!("{holder};"));
    let rows = media
        .range(start.as_str()..end.as_str())?
        .map(|entry| entry.map(|(key, raw)| (key.value().to_owned(), raw.value().to_vec())))
        .collect::<Result<Vec<_>, _>>()?;
    let mut paths = Vec::new();
    for (key, raw) in rows {
        media.remove(key.as_str())?;
        paths.extend(serde_json::from_slice::<MediaView>(&raw).map(|m| m.local_path));
    }
    Ok(paths)
}

fn index_node_media_tx(
    by_name: &mut redb::Table<&str, &[u8]>,
    node: &ForwardNodeView,
) -> Result<(), EngineError> {
    for seg in &node.segments {
        let Some((el_id, keys)) = media_lookup_keys(seg) else {
            continue;
        };
        let ptr = serde_json::to_vec(&MediaPointer {
            native_msg_id: node.native_msg_id,
            element_id: el_id.to_string(),
        })?;
        for key in keys.into_iter().flatten() {
            let taken = by_name.get(key)?.is_some();
            if !taken {
                by_name.insert(key, ptr.as_slice())?;
            }
        }
    }
    Ok(())
}

fn index_media_segments_tx(
    tx: &redb::WriteTransaction,
    msg: &NewMessage,
) -> Result<(), EngineError> {
    let mut by_name = tx.open_table(MEDIA_BY_NAME)?;
    for seg in &msg.segments {
        let Some((el_id, keys)) = media_lookup_keys(seg) else {
            continue;
        };
        let ptr = serde_json::to_vec(&MediaPointer {
            native_msg_id: msg.native_msg_id,
            element_id: el_id.to_string(),
        })?;
        for key in keys.into_iter().flatten() {
            by_name.insert(key, ptr.as_slice())?;
        }
    }
    Ok(())
}

/// Sender-chosen file names are never keys, so one sender cannot shadow another's media.
fn media_lookup_keys(seg: &MessageSegment) -> Option<(&str, [Option<&str>; 3])> {
    let (el_id, keys) = match seg {
        MessageSegment::Image {
            element_id, md5, ..
        } => (element_id, [seg.md5_image_name(), md5.as_deref(), None]),
        MessageSegment::File {
            element_id,
            md5,
            file_id,
            ..
        } => (element_id, [None, md5.as_deref(), file_id.as_deref()]),
        _ => return None,
    };
    let keys = keys.map(|k| k.filter(|s| !s.is_empty()));
    (!el_id.is_empty()).then_some((el_id.as_str(), keys))
}

fn build_message_view(msg: &NewMessage, onebot_id: i32) -> MessageView {
    MessageView {
        onebot_id,
        native_msg_id: msg.native_msg_id,
        conversation: msg.conversation,
        peer_name: msg.peer_name.clone(),
        sender_uin: msg.sender_uin,
        sender_uid: msg.sender_uid.clone(),
        sender_name: msg.sender_name.clone(),
        sender_card: msg.sender_card.clone(),
        sender_role: msg.sender_role.clone(),
        msg_seq: msg.msg_seq,
        temp_group_id: msg.temp_group_id,
        msg_time_ms: msg.msg_time_ms,
        segments: msg.segments.clone(),
        recalled: false,
    }
}

fn lookup_existing_message(
    by_native: &redb::Table<u64, &[u8]>,
    msgs: &redb::Table<(&str, i64, u64), &[u8]>,
    native_msg_id: u64,
) -> Result<Option<MessageView>, EngineError> {
    let Some(existing) = by_native.get(native_msg_id)? else {
        return Ok(None);
    };
    let idx: NativeIndex = serde_json::from_slice(existing.value())?;
    let Some(raw) = msgs.get((idx.conv_key.as_str(), idx.msg_time_ms, native_msg_id))? else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_slice(raw.value())?))
}

fn mark_recalled_tx(
    tx: &redb::WriteTransaction,
    native_msg_id: u64,
) -> Result<Option<MessageView>, EngineError> {
    let by_native = tx.open_table(MSG_BY_NATIVE)?;
    let Some(idx_raw) = by_native.get(native_msg_id)? else {
        return Ok(None);
    };
    let idx: NativeIndex = serde_json::from_slice(idx_raw.value())?;
    let mut msgs = tx.open_table(MESSAGES)?;
    let mut view: MessageView = {
        let Some(msg_raw) = msgs.get((idx.conv_key.as_str(), idx.msg_time_ms, native_msg_id))?
        else {
            return Ok(None);
        };
        serde_json::from_slice(msg_raw.value())?
    };
    if view.recalled {
        return Ok(None);
    }
    view.recalled = true;
    let bytes = serde_json::to_vec(&view)?;
    msgs.insert(
        (idx.conv_key.as_str(), idx.msg_time_ms, native_msg_id),
        bytes.as_slice(),
    )?;
    Ok(Some(view))
}

fn put_identities_tx(
    tx: &redb::WriteTransaction,
    pairs: &[(String, u64)],
) -> Result<(), EngineError> {
    let mut u2n = tx.open_table(UID_TO_UIN)?;
    let mut n2u = tx.open_table(UIN_TO_UID)?;
    for (uid, uin) in pairs {
        if uid.is_empty() || *uin == 0 {
            continue;
        }
        u2n.insert(uid.as_str(), *uin)?;
        n2u.insert(*uin, uid.as_str())?;
    }
    Ok(())
}

fn observe_cards_tx(
    tx: &redb::WriteTransaction,
    group_id: u64,
    at_ms: i64,
    cards: &[(u64, String)],
) -> Result<Vec<CardChange>, EngineError> {
    let mut table = tx.open_table(MEMBER_CARDS)?;
    let mut changes = Vec::new();
    for (uin, card) in cards {
        let old: Option<MemberCard> = match table.get((group_id, *uin))? {
            Some(raw) => Some(serde_json::from_slice(raw.value())?),
            None => None,
        };
        if old.as_ref().is_some_and(|o| o.at_ms > at_ms) {
            continue;
        }
        let new = MemberCard {
            card: card.clone(),
            at_ms,
        };
        table.insert((group_id, *uin), serde_json::to_vec(&new)?.as_slice())?;
        if let Some(old) = old.filter(|o| o.card != *card) {
            changes.push((*uin, old.card, new.card));
        }
    }
    Ok(changes)
}

fn create_outbox_tx(
    tx: &redb::WriteTransaction,
    conversation: ConversationId,
    segments: &[OutSegment],
    temp_group_id: Option<u64>,
    now_ms: i64,
) -> Result<OutboxView, EngineError> {
    let mut meta = tx.open_table(META)?;
    let job_id = next_counter(&mut meta, META_NEXT_JOB_ID)?;
    let view = OutboxView {
        job_id,
        conversation,
        status: OutboxStatus::Queued,
        created_ms: now_ms,
        updated_ms: now_ms,
        native_msg_id: None,
        onebot_id: None,
        error: None,
    };
    let stored = StoredOutbox {
        view: view.clone(),
        segments: segments.to_vec(),
        temp_group_id,
    };
    let bytes = serde_json::to_vec(&stored)?;
    tx.open_table(OUTBOX)?.insert(job_id, bytes.as_slice())?;
    Ok(view)
}

fn update_outbox_tx(
    tx: &redb::WriteTransaction,
    job_id: u64,
    status: OutboxStatus,
    now_ms: i64,
    native_msg_id: Option<u64>,
    onebot_id: Option<i32>,
    error: Option<String>,
) -> Result<(), EngineError> {
    let mut outbox = tx.open_table(OUTBOX)?;
    let mut stored: StoredOutbox = {
        let Some(raw) = outbox.get(job_id)? else {
            return Ok(());
        };
        serde_json::from_slice(raw.value())?
    };
    stored.view.status = status;
    stored.view.updated_ms = now_ms;
    if native_msg_id.is_some() {
        stored.view.native_msg_id = native_msg_id;
    }
    if onebot_id.is_some() {
        stored.view.onebot_id = onebot_id;
    }
    stored.view.error = error;
    let bytes = serde_json::to_vec(&stored)?;
    outbox.insert(job_id, bytes.as_slice())?;
    Ok(())
}

fn recover_outbox_tx(
    tx: &redb::WriteTransaction,
    now_ms: i64,
) -> Result<(usize, Vec<QueuedSend>), EngineError> {
    let mut recovered = Vec::new();
    let mut queued = Vec::new();
    {
        let outbox = tx.open_table(OUTBOX)?;
        for entry in outbox.iter()? {
            let (k, v) = entry?;
            let mut stored: StoredOutbox = serde_json::from_slice(v.value())?;
            if stored.view.status == OutboxStatus::Queued {
                queued.push(QueuedSend {
                    job_id: stored.view.job_id,
                    conversation: stored.view.conversation,
                    segments: stored.segments,
                    temp_group_id: stored.temp_group_id,
                });
                continue;
            }
            if stored.view.status == OutboxStatus::Sending {
                stored.view.status = OutboxStatus::Unknown;
                stored.view.updated_ms = now_ms;
                stored.view.error = Some("engine restarted during send".into());
                recovered.push((k.value(), serde_json::to_vec(&stored)?));
            }
        }
    }
    let count = recovered.len();
    let mut outbox = tx.open_table(OUTBOX)?;
    for (k, bytes) in recovered {
        outbox.insert(k, bytes.as_slice())?;
    }
    Ok((count, queued))
}

fn raise_alert_tx(
    tx: &redb::WriteTransaction,
    key: &str,
    severity: AlertSeverity,
    message: &str,
    now_ms: i64,
) -> Result<AlertView, EngineError> {
    let mut alerts = tx.open_table(ALERTS)?;
    if let Some(existing) = find_active_alert(&alerts, key)? {
        return Ok(existing);
    }
    let mut meta = tx.open_table(META)?;
    let alert_id = next_counter(&mut meta, META_NEXT_ALERT_ID)?;
    let alert = AlertView {
        alert_id,
        key: key.to_string(),
        severity,
        message: message.to_string(),
        created_ms: now_ms,
        acked: false,
    };
    let bytes = serde_json::to_vec(&alert)?;
    alerts.insert(alert_id, bytes.as_slice())?;
    Ok(alert)
}

fn find_active_alert(
    alerts: &redb::Table<u64, &[u8]>,
    key: &str,
) -> Result<Option<AlertView>, EngineError> {
    for entry in alerts.iter()? {
        let (_, v) = entry?;
        let existing: AlertView = serde_json::from_slice(v.value())?;
        if existing.key == key && !existing.acked {
            return Ok(Some(existing));
        }
    }
    Ok(None)
}

fn ack_alert_tx(tx: &redb::WriteTransaction, alert_id: u64) -> Result<bool, EngineError> {
    let mut alerts = tx.open_table(ALERTS)?;
    let mut rec: AlertView = {
        let Some(raw) = alerts.get(alert_id)? else {
            return Ok(false);
        };
        serde_json::from_slice(raw.value())?
    };
    rec.acked = true;
    let bytes = serde_json::to_vec(&rec)?;
    alerts.insert(alert_id, bytes.as_slice())?;
    Ok(true)
}

fn read_message_by_native(
    rx: &redb::ReadTransaction,
    native_id: u64,
) -> Result<Option<MessageView>, EngineError> {
    let by_native = rx.open_table(MSG_BY_NATIVE)?;
    let Some(idx_raw) = by_native.get(native_id)? else {
        return Ok(None);
    };
    let idx: NativeIndex = serde_json::from_slice(idx_raw.value())?;
    let msgs = rx.open_table(MESSAGES)?;
    match msgs.get((idx.conv_key.as_str(), idx.msg_time_ms, native_id))? {
        Some(raw) => Ok(Some(serde_json::from_slice(raw.value())?)),
        None => Ok(None),
    }
}

fn next_counter(meta: &mut redb::Table<&str, u64>, key: &str) -> Result<u64, EngineError> {
    let next = meta.get(key)?.map_or(1, |v| v.value() + 1);
    meta.insert(key, next)?;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static STORE_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_db(label: &str) -> PathBuf {
        let n = STORE_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("cym_store_{label}_{}_{n}.redb", std::process::id()))
    }

    #[test]
    fn saves_messages_atomically_and_indexes_forwards() {
        let path = temp_db("atomic");
        let store = EngineStore::open(&path).expect("open");
        let msg = NewMessage {
            native_msg_id: 5001,
            conversation: ConversationId::Group { group_id: 999 },
            peer_uid: "999".into(),
            peer_name: "测试群".into(),
            sender_uin: Some(12345),
            sender_uid: "u_alice".into(),
            sender_name: "Alice".into(),
            sender_card: None,
            sender_role: None,
            msg_seq: None,
            temp_group_id: None,
            msg_time_ms: 1_700_000_000_000,
            segments: vec![MessageSegment::Forward {
                res_id: "res_99".into(),
                root_msg_id: 5001,
                summary: vec![],
                nodes: None,
            }],
        };
        let saved = store.messages().save(&msg).expect("save");
        assert_eq!(saved.onebot_id, 1);
        let reread = store.messages().get_by_onebot_id(1).expect("get");
        assert_eq!(reread.map(|m| m.peer_name).as_deref(), Some("测试群"));
        assert_eq!(
            store.identities().lookup_uin("u_alice").expect("uin"),
            Some(12345)
        );
        assert!(
            store
                .messages()
                .get_by_forward_res_id("res_99")
                .expect("fwd")
                .is_some()
        );
        let _ = std::fs::remove_file(&path);
    }

    fn forward_node(native_msg_id: u64, segments: Vec<MessageSegment>) -> ForwardNodeView {
        ForwardNodeView {
            native_msg_id,
            sender_uin: Some(10001),
            sender_name: "n".into(),
            msg_time_ms: 0,
            segments,
        }
    }

    fn card(res_id: &str, root_msg_id: u64, nodes: Vec<ForwardNodeView>) -> MessageSegment {
        MessageSegment::Forward {
            res_id: res_id.into(),
            root_msg_id,
            summary: vec![],
            nodes: Some(nodes),
        }
    }

    fn group_message(native_msg_id: u64, segments: Vec<MessageSegment>) -> NewMessage {
        NewMessage {
            native_msg_id,
            conversation: ConversationId::Group { group_id: 999 },
            peer_uid: "999".into(),
            peer_name: String::new(),
            sender_uin: Some(12345),
            sender_uid: "u_alice".into(),
            sender_name: "Alice".into(),
            sender_card: None,
            sender_role: None,
            msg_seq: None,
            temp_group_id: None,
            msg_time_ms: 1_700_000_000_000,
            segments,
        }
    }

    #[test]
    fn indexes_expanded_forward_nodes_and_keeps_the_first_card_owner() {
        let path = temp_db("fwdtree");
        let store = EngineStore::open(&path).expect("open");
        let image = MessageSegment::Image {
            element_id: "e_img".into(),
            file_name: "node.png".into(),
            path: None,
            md5: Some("node_md5".into()),
            size: 1,
            is_gif: false,
            summary: None,
            sub_type: None,
        };
        let nested = card("res_nested", 7001, vec![forward_node(7002, vec![])]);
        let tree = vec![forward_node(7001, vec![image, nested])];
        let mut msg = group_message(5001, vec![card("res_top", 5001, tree)]);
        store.messages().save(&msg).expect("save");
        msg.native_msg_id = 5002;
        msg.segments = vec![card("res_top", 5002, vec![forward_node(7001, vec![])])];
        store.messages().save(&msg).expect("save forged");

        let messages = store.messages();
        let owner_of_res = |res: &str| {
            messages
                .get_by_forward_res_id(res)
                .expect("res")
                .map(|m| m.native_msg_id)
        };
        assert_eq!(owner_of_res("res_top"), Some(5001));
        assert_eq!(owner_of_res("res_nested"), Some(5001));
        let owner_of_node = |node: u64| {
            messages
                .forward_node_owner(node)
                .expect("node")
                .map(|m| m.native_msg_id)
        };
        assert_eq!(owner_of_node(7001), Some(5001));
        assert_eq!(owner_of_node(7002), Some(5001));
        assert_eq!(
            messages.lookup_media_by_name("node_md5").expect("media"),
            Some((7001, "e_img".to_string()))
        );
        let _ = std::fs::remove_file(&path);
    }

    fn image(element_id: &str, md5: &str) -> MessageSegment {
        MessageSegment::Image {
            element_id: element_id.into(),
            file_name: format!("{md5}.png"),
            path: None,
            md5: Some(md5.into()),
            size: 1,
            is_gif: false,
            summary: None,
            sub_type: None,
        }
    }

    fn cached(native_msg_id: u64, element_id: &str) -> MediaView {
        MediaView {
            native_msg_id,
            element_id: element_id.into(),
            file_name: String::new(),
            local_path: format!("/cache/{native_msg_id}"),
            size: 1,
            sha256: None,
            md5: None,
        }
    }

    fn save_prune_fixture(store: &EngineStore) {
        let node = forward_node(7001, vec![image("e_img", "node_md5")]);
        let top = vec![image("e_top", "shared"), card("res_top", 5001, vec![node])];
        let private = |native: u64| NewMessage {
            conversation: ConversationId::Private { uin: 7 },
            ..group_message(native, vec![image("e_p", "private")])
        };
        let mut fresh = group_message(5003, vec![image("e_c", "shared")]);
        fresh.msg_time_ms += 10_000;
        for msg in [
            group_message(5001, top),
            private(5002),
            private(5004),
            fresh,
        ] {
            store.messages().save(&msg).expect("save");
        }
        for (native, el) in [(5001, "e_top"), (7001, "e_img"), (5003, "e_c")] {
            store.media().save(&cached(native, el)).expect("media");
        }
    }

    #[test]
    fn prune_drops_old_rows_in_batches_and_keeps_keys_owned_by_newer_messages() {
        let path = temp_db("prune");
        let store = EngineStore::open(&path).expect("open");
        save_prune_fixture(&store);
        let messages = store.messages();
        let cutoff = 1_700_000_005_000;
        let first = messages.prune_before(cutoff, 1).expect("prune");
        let rest = messages.prune_before(cutoff, 10).expect("prune");
        assert_eq!((first.messages, rest.messages), (1, 2));
        assert_eq!(messages.prune_before(cutoff, 10).expect("idle").messages, 0);
        let mut paths = [first.media_paths, rest.media_paths].concat();
        paths.sort();
        assert_eq!(paths, ["/cache/5001", "/cache/7001"]);
        assert_eq!(messages.count().expect("count"), 1);
        assert_eq!(messages.onebot_id_for_native(5001).expect("id"), None);
        assert!(
            messages
                .get_by_forward_res_id("res_top")
                .expect("res")
                .is_none()
        );
        assert!(messages.forward_node_owner(7001).expect("node").is_none());
        assert_eq!(
            messages.lookup_media_by_name("node_md5").expect("name"),
            None
        );
        assert_eq!(
            messages.lookup_media_by_name("shared").expect("name"),
            Some((5003, "e_c".to_string()))
        );
        assert!(store.media().get(7001, "e_img").expect("media").is_none());
        assert!(store.media().get(5003, "e_c").expect("media").is_some());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn deduplicates_and_acknowledges_alerts() {
        let path = temp_db("alerts");
        let store = EngineStore::open(&path).expect("open");
        let a1 = store
            .alerts()
            .raise("kicked", AlertSeverity::Error, "kicked", 10)
            .expect("a1");
        let a2 = store
            .alerts()
            .raise("kicked", AlertSeverity::Error, "kicked", 20)
            .expect("a2");
        assert_eq!(a1.alert_id, a2.alert_id);
        assert!(store.alerts().ack(a1.alert_id).expect("ack"));
        assert!(
            store
                .alerts()
                .list(AlertFilter::ActiveOnly)
                .expect("active")
                .is_empty()
        );
        let _ = std::fs::remove_file(&path);
    }

    fn sample_image_msg(idx: u64) -> NewMessage {
        NewMessage {
            native_msg_id: 7000 + idx,
            conversation: ConversationId::Group { group_id: 42 },
            peer_uid: "42".into(),
            peer_name: String::new(),
            sender_uin: Some(100),
            sender_uid: "u_100".into(),
            sender_name: "U".into(),
            sender_card: None,
            sender_role: None,
            msg_seq: Some(idx),
            temp_group_id: None,
            msg_time_ms: 1_700_000_000_000 + idx as i64,
            segments: vec![MessageSegment::Image {
                element_id: format!("el_{idx}"),
                file_name: format!("{idx:032x}.png"),
                path: None,
                md5: Some(format!("{idx:032x}")),
                size: 123,
                is_gif: false,
                summary: None,
                sub_type: None,
            }],
        }
    }

    #[test]
    fn sender_named_file_cannot_take_over_image_name() {
        let path = temp_db("name_takeover");
        let store = EngineStore::open(&path).expect("open");
        store.messages().save(&sample_image_msg(1)).expect("save");
        let image_name = format!("{:032x}.png", 1);
        let mut forged = sample_image_msg(2);
        forged.segments = vec![
            MessageSegment::File {
                element_id: "el_f".into(),
                file_name: image_name.clone(),
                path: None,
                md5: None,
                size: 10,
                file_id: None,
            },
            MessageSegment::Image {
                element_id: "el_p".into(),
                file_name: "plain.png".into(),
                path: None,
                md5: None,
                size: 1,
                is_gif: false,
                summary: None,
                sub_type: None,
            },
        ];
        store.messages().save(&forged).expect("save forged");
        let lookup = |key: &str| store.messages().lookup_media_by_name(key).expect("key");
        assert_eq!(lookup(&image_name), Some((7001, "el_1".into())));
        assert_eq!(lookup("plain.png"), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn indexes_file_segments_by_file_id() {
        let path = temp_db("file_id");
        let store = EngineStore::open(&path).expect("open");
        let mut msg = sample_image_msg(9);
        msg.segments = vec![MessageSegment::File {
            element_id: "el_f".into(),
            file_name: "report.pdf".into(),
            path: None,
            md5: None,
            size: 10,
            file_id: Some("/uuid-9".into()),
        }];
        store.messages().save(&msg).expect("save");
        let hit = store
            .messages()
            .lookup_media_by_name("/uuid-9")
            .expect("id");
        let _ = std::fs::remove_file(&path);
        assert_eq!(hit, Some((7009, "el_f".into())));
    }

    #[test]
    fn finds_onebot_id_by_conversation_seq() {
        let path = temp_db("by_seq");
        let store = EngineStore::open(&path).expect("open");
        let mut first = group_message(8001, vec![]);
        first.msg_seq = Some(74711);
        let mut other_group = first.clone();
        other_group.native_msg_id = 8002;
        other_group.conversation = ConversationId::Group { group_id: 1000 };
        let a = store.messages().save(&first).expect("save a");
        let b = store.messages().save(&other_group).expect("save b");
        let lookup = |group_id, seq| {
            store
                .messages()
                .onebot_id_for_seq(ConversationId::Group { group_id }, seq)
                .expect("lookup")
        };
        assert_eq!(lookup(999, 74711), Some(a.onebot_id));
        assert_eq!(lookup(1000, 74711), Some(b.onebot_id));
        assert_eq!(lookup(999, 74712), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn observes_member_cards_with_time_order() {
        let path = temp_db("cards");
        let store = EngineStore::open(&path).expect("open");
        let observe = |at_ms, card: &str| {
            store
                .members()
                .observe_cards(555, at_ms, &[(1001, card.to_string())])
                .expect("observe")
        };
        let change = |old: &str, new: &str| vec![(1001, old.to_string(), new.to_string())];
        assert!(observe(1000, "A").is_empty());
        assert!(observe(1000, "A").is_empty());
        assert_eq!(observe(2000, "B"), change("A", "B"));
        assert!(observe(1500, "C").is_empty());
        assert!(observe(3000, "B").is_empty());
        assert_eq!(observe(4000, ""), change("B", ""));
        let other_group = store
            .members()
            .observe_cards(556, 5000, &[(1001, "Z".to_string())])
            .expect("observe other group");
        assert!(other_group.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn mark_recalled_reports_only_first_transition() {
        let path = temp_db("recall_once");
        let store = EngineStore::open(&path).expect("open");
        store
            .messages()
            .save(&group_message(8101, vec![]))
            .expect("save");
        let first = store.messages().mark_recalled(8101).expect("first");
        assert!(first.is_some_and(|v| v.recalled));
        assert!(
            store
                .messages()
                .mark_recalled(8101)
                .expect("again")
                .is_none()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn member_pulls_cool_down_per_group() {
        let path = temp_db("pull_gate");
        let store = EngineStore::open(&path).expect("open");
        let cooldown = Duration::from_secs(60);
        let t0 = Instant::now();
        assert!(store.claim_member_pull(555, t0, cooldown));
        assert!(!store.claim_member_pull(555, t0 + Duration::from_secs(59), cooldown));
        assert!(store.claim_member_pull(556, t0, cooldown));
        assert!(store.claim_member_pull(555, t0 + Duration::from_secs(61), cooldown));

        let t1 = t0 + Duration::from_secs(200);
        assert!(store.claim_forced_member_pull(555, t1, cooldown));
        assert!(!store.claim_forced_member_pull(555, t1, cooldown));
        assert!(store.claim_member_pull(555, t1, cooldown));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn indexes_media_by_file_name_and_paginates_recent_descending() {
        let path = temp_db("media_page");
        let store = EngineStore::open(&path).expect("open");
        for idx in 1..=3u64 {
            store.messages().save(&sample_image_msg(idx)).expect("save");
        }
        let lookup = |key: String| store.messages().lookup_media_by_name(&key).expect("key");
        assert_eq!(
            lookup(format!("{:032x}.png", 2)),
            Some((7002, "el_2".into()))
        );
        assert_eq!(lookup(format!("{:032x}", 3)), Some((7003, "el_3".into())));
        let page1 = store
            .messages()
            .list(None, None, None, MessageOrder::Recent, 2)
            .expect("page1");
        assert_eq!(
            page1.iter().map(|m| m.onebot_id).collect::<Vec<_>>(),
            vec![3, 2]
        );
        let page2 = store
            .messages()
            .list(None, None, Some(2), MessageOrder::Recent, 2)
            .expect("page2");
        assert_eq!(
            page2.iter().map(|m| m.onebot_id).collect::<Vec<_>>(),
            vec![1]
        );
        let _ = std::fs::remove_file(&path);
    }
}
