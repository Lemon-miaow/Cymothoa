use std::collections::{BTreeMap, HashMap};
use std::fs::Permissions;
use std::ops::{Bound, ControlFlow};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use control::{
    AlertSeverity, AlertView, ConversationId, ConversationRecord, MediaView, MessageOrder,
    MessageSegment, MessageView, OutSegment, OutboxStatus, OutboxView,
};
use redb::{AccessGuard, Database, ReadableTable, ReadableTableMetadata, TableDefinition};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::EngineError;
use crate::forward::forward_cards;
use crate::outbox::QueuedSend;

const MESSAGES: TableDefinition<(&str, i64, u64), &[u8]> = TableDefinition::new("messages");
const MSG_BY_NATIVE: TableDefinition<u64, &[u8]> = TableDefinition::new("msg_by_native");
const ONEBOT_IDS: TableDefinition<i32, u64> = TableDefinition::new("onebot_ids");
const NATIVE_BY_ONEBOT: TableDefinition<u64, i32> = TableDefinition::new("native_by_onebot");
/// Native ids stored without an event; a message missing here counts as announced.
const QUIET: TableDefinition<u64, ()> = TableDefinition::new("quiet_messages");
const FORWARD_INDEX: TableDefinition<&str, u64> = TableDefinition::new("forward_index");
const FORWARD_NODES: TableDefinition<u64, u64> = TableDefinition::new("forward_nodes");
const CONVERSATIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("conversations");
const UID_TO_UIN: TableDefinition<&str, u64> = TableDefinition::new("uid_to_uin");
const UIN_TO_UID: TableDefinition<u64, &str> = TableDefinition::new("uin_to_uid");
const OUTBOX: TableDefinition<u64, &[u8]> = TableDefinition::new("outbox");
const MEDIA: TableDefinition<&str, &[u8]> = TableDefinition::new("media");
const MEDIA_BY_NAME: TableDefinition<&str, &[u8]> = TableDefinition::new("media_by_name");
/// File keys are sender-controlled, so they live apart from the image names in `MEDIA_BY_NAME`.
const MEDIA_BY_FILE: TableDefinition<&str, &[u8]> = TableDefinition::new("media_by_file");
const ALERTS: TableDefinition<u64, &[u8]> = TableDefinition::new("alerts");
const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
const MEMBER_CARDS: TableDefinition<(u64, u64), &[u8]> = TableDefinition::new("member_cards");

const META_NEXT_ONEBOT_ID: &str = "next_onebot_id";
const META_NEXT_JOB_ID: &str = "next_job_id";
const META_NEXT_ALERT_ID: &str = "next_alert_id";
const SEQ_SCAN_LIMIT: usize = 500;
/// Keeps a page of expanded forward cards far below the control line cap.
const LIST_BYTE_BUDGET: usize = 4 * 1024 * 1024;
const LISTED_FILES_CAP: usize = 10_000;
const EARLY_RECALLS_CAP: usize = 256;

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
    #[serde(default)]
    owner_time_ms: i64,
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

/// A group file known only from a host listing, addressed by the model id its download needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedGroupFile {
    pub group_id: u64,
    pub model_id: String,
    pub file_name: String,
    pub size: u64,
}

/// Persistent single-file redb store owned by the engine process.
pub struct EngineStore {
    db: Database,
    /// In-memory, never persisted: last full member-list pull per group.
    member_pulls: Mutex<HashMap<u64, Instant>>,
    forced_member_pulls: Mutex<HashMap<u64, Instant>>,
    member_pull_gates: Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>,
    listed_files: Mutex<HashMap<String, ListedGroupFile>>,
    early_recalls: Mutex<BTreeMap<u64, Value>>,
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
            listed_files: Mutex::new(HashMap::new()),
            early_recalls: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn messages(&self) -> MessageRepo<'_> {
        MessageRepo { db: &self.db }
    }

    pub fn announced(&self) -> AnnouncedRepo<'_> {
        AnnouncedRepo { db: &self.db }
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

    /// Remembers listed files by file id; a listing that no longer fits replaces all earlier ones.
    pub fn remember_listed_files(&self, files: Vec<(String, ListedGroupFile)>) {
        let Ok(mut known) = self.listed_files.lock() else {
            return;
        };
        if known.len() + files.len() > LISTED_FILES_CAP {
            known.clear();
        }
        known.extend(files.into_iter().take(LISTED_FILES_CAP));
    }

    pub fn listed_file(&self, file_id: &str) -> Option<ListedGroupFile> {
        self.listed_files.lock().ok()?.get(file_id).cloned()
    }

    /// Keeps the recall push of a message not stored yet; the lowest (oldest) ids drop out first.
    pub fn park_early_recall(&self, native_msg_id: u64, raw: Value) {
        let Ok(mut parked) = self.early_recalls.lock() else {
            return;
        };
        parked.insert(native_msg_id, raw);
        if parked.len() > EARLY_RECALLS_CAP {
            parked.pop_first();
        }
    }

    pub fn take_early_recall(&self, native_msg_id: u64) -> Option<Value> {
        self.early_recalls.lock().ok()?.remove(&native_msg_id)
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
    /// Stores a message that no event reports; an existing row is returned unchanged.
    pub fn save(&self, msg: &NewMessage) -> Result<MessageView, EngineError> {
        let tx = self.db.begin_write()?;
        let view = save_quiet_tx(&tx, msg)?;
        tx.commit()?;
        Ok(view)
    }

    /// Stores a live message; the flag is true once, when the caller must announce it.
    pub fn save_live(&self, msg: &NewMessage) -> Result<(MessageView, bool), EngineError> {
        let tx = self.db.begin_write()?;
        let announced = save_live_tx(&tx, msg)?;
        tx.commit()?;
        Ok(announced)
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
        for table in [MEDIA_BY_NAME, MEDIA_BY_FILE] {
            let Some(raw) = rx.open_table(table)?.get(name)? else {
                continue;
            };
            let ptr: MediaPointer = serde_json::from_slice(raw.value())?;
            return Ok(Some((ptr.native_msg_id, ptr.element_id)));
        }
        Ok(None)
    }

    /// Lists one conversation by message time, or all of them by id, within a byte budget per page.
    pub fn list(
        &self,
        conversation: Option<ConversationId>,
        after_onebot_id: Option<i32>,
        before_onebot_id: Option<i32>,
        order: MessageOrder,
        limit: usize,
    ) -> Result<Vec<MessageView>, EngineError> {
        let rx = self.db.begin_read()?;
        let anchors = (after_onebot_id, before_onebot_id);
        match conversation {
            Some(conversation) => list_conversation(&rx, conversation, anchors, order, limit),
            None => list_all(&rx, anchors, order, limit),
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

/// Read side of event replay: messages whose event has been, or is about to be, broadcast.
pub struct AnnouncedRepo<'a> {
    db: &'a Database,
}

impl AnnouncedRepo<'_> {
    pub fn contains(&self, native_msg_id: u64) -> Result<bool, EngineError> {
        let rx = self.db.begin_read()?;
        let stored = rx.open_table(MSG_BY_NATIVE)?.get(native_msg_id)?.is_some();
        Ok(stored && rx.open_table(QUIET)?.get(native_msg_id)?.is_none())
    }

    /// Highest id assigned so far, 0 for an empty store.
    pub fn last_id(&self) -> Result<i32, EngineError> {
        let rx = self.db.begin_read()?;
        let ids = rx.open_table(ONEBOT_IDS)?;
        Ok(ids.last()?.map_or(0, |(id, _)| id.value()))
    }

    /// Scans up to `limit` rows after `after_id`; `None` means the store holds no later row.
    pub fn page_after(
        &self,
        after_id: i32,
        limit: usize,
    ) -> Result<Option<ReplayPage>, EngineError> {
        let rx = self.db.begin_read()?;
        let ids = rx.open_table(ONEBOT_IDS)?;
        let quiet = rx.open_table(QUIET)?;
        let mut page = MessagePage::new(limit);
        let mut scanned_to = None;
        let later = (Bound::Excluded(after_id), Bound::Unbounded);
        for entry in ids.range(later)?.take(limit) {
            let (id, native) = entry?;
            if quiet.get(native.value())?.is_none()
                && let Some(row) = message_row(&rx, native.value())?
                && page.offer(row.value())?.is_break()
            {
                break;
            }
            scanned_to = Some(id.value());
        }
        page.messages.retain(|msg| !msg.recalled);
        Ok(scanned_to.map(|scanned_to| ReplayPage {
            messages: page.messages,
            scanned_to,
        }))
    }
}

/// Replayable messages of one scan; `scanned_to` also covers the quiet and recalled rows.
#[derive(Debug)]
pub struct ReplayPage {
    pub messages: Vec<MessageView>,
    pub scanned_to: i32,
}

/// Rows of one list reply, bounded by count and by serialized size.
struct MessagePage {
    messages: Vec<MessageView>,
    bytes: usize,
    limit: usize,
}

impl MessagePage {
    fn new(limit: usize) -> Self {
        Self {
            messages: Vec::new(),
            bytes: 0,
            limit,
        }
    }

    /// Adds a row unless the page is full; the first row fits whatever its size.
    fn offer(&mut self, row: &[u8]) -> Result<ControlFlow<()>, EngineError> {
        let over_budget = !self.messages.is_empty() && self.bytes + row.len() > LIST_BYTE_BUDGET;
        if over_budget || self.messages.len() >= self.limit {
            return Ok(ControlFlow::Break(()));
        }
        self.messages.push(serde_json::from_slice(row)?);
        self.bytes += row.len();
        Ok(ControlFlow::Continue(()))
    }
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

    /// Deletes all finished jobs except the newest `keep`.
    pub fn prune_finished(&self, keep: usize) -> Result<usize, EngineError> {
        let tx = self.db.begin_write()?;
        let removed = prune_outbox_tx(&tx, keep)?;
        tx.commit()?;
        Ok(removed)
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
        let _ = tx.open_table(QUIET)?;
        let _ = tx.open_table(FORWARD_INDEX)?;
        let _ = tx.open_table(FORWARD_NODES)?;
        let _ = tx.open_table(CONVERSATIONS)?;
        let _ = tx.open_table(UID_TO_UIN)?;
        let _ = tx.open_table(UIN_TO_UID)?;
        let _ = tx.open_table(OUTBOX)?;
        let _ = tx.open_table(MEDIA)?;
        let _ = tx.open_table(MEDIA_BY_NAME)?;
        let _ = tx.open_table(MEDIA_BY_FILE)?;
        let _ = tx.open_table(ALERTS)?;
        let _ = tx.open_table(META)?;
        let _ = tx.open_table(MEMBER_CARDS)?;
    }
    tx.commit()?;
    Ok(())
}

/// `(after, before)` message ids, both exclusive.
type Anchors = (Option<i32>, Option<i32>);

fn list_all(
    rx: &redb::ReadTransaction,
    (after, before): Anchors,
    order: MessageOrder,
    limit: usize,
) -> Result<Vec<MessageView>, EngineError> {
    let start = after.map_or(Bound::Unbounded, Bound::Excluded);
    let end = before.map_or(Bound::Unbounded, Bound::Excluded);
    let mut rows = rx.open_table(ONEBOT_IDS)?.range((start, end))?;
    let mut page = MessagePage::new(limit);
    while let Some(entry) = next_row(&mut rows, order) {
        let (_, native) = entry?;
        if let Some(row) = message_row(rx, native.value())?
            && page.offer(row.value())?.is_break()
        {
            break;
        }
    }
    Ok(page.messages)
}

fn list_conversation(
    rx: &redb::ReadTransaction,
    conversation: ConversationId,
    (after, before): Anchors,
    order: MessageOrder,
    limit: usize,
) -> Result<Vec<MessageView>, EngineError> {
    let start = match after {
        Some(id) => Bound::Excluded(time_position(rx, id)?),
        None => Bound::Included((i64::MIN, u64::MIN)),
    };
    let end = match before {
        Some(id) => Bound::Excluded(time_position(rx, id)?),
        None => Bound::Included((i64::MAX, u64::MAX)),
    };
    let key = conversation.key();
    let row_key = |(time, native): (i64, u64)| (key.as_str(), time, native);
    let mut rows = rx
        .open_table(MESSAGES)?
        .range((start.map(row_key), end.map(row_key)))?;
    let mut page = MessagePage::new(limit);
    while let Some(entry) = next_row(&mut rows, order) {
        let (_, row) = entry?;
        if page.offer(row.value())?.is_break() {
            break;
        }
    }
    Ok(page.messages)
}

fn next_row<I: DoubleEndedIterator>(rows: &mut I, order: MessageOrder) -> Option<I::Item> {
    match order {
        MessageOrder::Forward => rows.next(),
        MessageOrder::Recent => rows.next_back(),
    }
}

/// Backfilled history gets new ids for old messages, so an id alone gives no place in time order.
fn time_position(rx: &redb::ReadTransaction, onebot_id: i32) -> Result<(i64, u64), EngineError> {
    let unknown = || EngineError::NotFound(format!("message {onebot_id}"));
    let ids = rx.open_table(ONEBOT_IDS)?;
    let native = ids.get(onebot_id)?.ok_or_else(unknown)?.value();
    let by_native = rx.open_table(MSG_BY_NATIVE)?;
    let raw = by_native.get(native)?.ok_or_else(unknown)?;
    let index: NativeIndex = serde_json::from_slice(raw.value())?;
    Ok((index.msg_time_ms, native))
}

fn save_quiet_tx(
    tx: &redb::WriteTransaction,
    msg: &NewMessage,
) -> Result<MessageView, EngineError> {
    if let Some(stored) = stored_message_tx(tx, msg.native_msg_id)? {
        return Ok(stored);
    }
    tx.open_table(QUIET)?.insert(msg.native_msg_id, ())?;
    insert_message_tx(tx, msg)
}

fn save_live_tx(
    tx: &redb::WriteTransaction,
    msg: &NewMessage,
) -> Result<(MessageView, bool), EngineError> {
    let Some(mut view) = stored_message_tx(tx, msg.native_msg_id)? else {
        return Ok((insert_message_tx(tx, msg)?, true));
    };
    let was_quiet = tx.open_table(QUIET)?.remove(msg.native_msg_id)?.is_some();
    let changed = if was_quiet {
        promote_quiet_view(&mut view, msg);
        true
    } else {
        adopt_forward_nodes(&mut view.segments, &msg.segments)
    };
    if changed {
        put_message_row_tx(tx, &view)?;
        index_message_tx(tx, &view)?;
    }
    let announce = was_quiet && !view.recalled;
    Ok((view, announce))
}

/// Quiet rows may hold unresolved mentions and senders, so the live copy replaces those parts.
fn promote_quiet_view(view: &mut MessageView, msg: &NewMessage) {
    let mut segments = msg.segments.clone();
    adopt_forward_nodes(&mut segments, &view.segments);
    view.segments = segments;
    view.sender_uin = msg.sender_uin.or(view.sender_uin);
}

/// Fills unexpanded cards of `target` from the same cards in `source` and reports any change.
fn adopt_forward_nodes(target: &mut [MessageSegment], source: &[MessageSegment]) -> bool {
    let mut changed = false;
    for (bare, expanded) in target.iter_mut().zip(source) {
        if let (
            MessageSegment::Forward {
                res_id,
                nodes: missing @ None,
                ..
            },
            MessageSegment::Forward {
                res_id: source_id,
                nodes: Some(nodes),
                ..
            },
        ) = (bare, expanded)
            && res_id == source_id
        {
            *missing = Some(nodes.clone());
            changed = true;
        }
    }
    changed
}

fn insert_message_tx(
    tx: &redb::WriteTransaction,
    msg: &NewMessage,
) -> Result<MessageView, EngineError> {
    let raw_id = next_counter(&mut tx.open_table(META)?, META_NEXT_ONEBOT_ID)?;
    let onebot_id = i32::try_from(raw_id)
        .map_err(|_| EngineError::Storage("onebot_id counter overflowed i32".into()))?;
    let conv_key = msg.conversation.key();
    let view = build_message_view(msg, onebot_id);
    let index = serde_json::to_vec(&NativeIndex {
        conv_key: conv_key.clone(),
        msg_time_ms: msg.msg_time_ms,
        onebot_id,
    })?;

    put_message_row_tx(tx, &view)?;
    tx.open_table(MSG_BY_NATIVE)?
        .insert(msg.native_msg_id, index.as_slice())?;
    tx.open_table(ONEBOT_IDS)?
        .insert(onebot_id, msg.native_msg_id)?;
    tx.open_table(NATIVE_BY_ONEBOT)?
        .insert(msg.native_msg_id, onebot_id)?;
    upsert_conversation_tx(tx, &conv_key, msg)?;
    index_message_tx(tx, &view)?;
    Ok(view)
}

fn put_message_row_tx(tx: &redb::WriteTransaction, view: &MessageView) -> Result<(), EngineError> {
    let conv_key = view.conversation.key();
    let row = serde_json::to_vec(view)?;
    tx.open_table(MESSAGES)?.insert(
        (conv_key.as_str(), view.msg_time_ms, view.native_msg_id),
        row.as_slice(),
    )?;
    Ok(())
}

fn index_message_tx(tx: &redb::WriteTransaction, view: &MessageView) -> Result<(), EngineError> {
    index_forward_segments_tx(tx, view)?;
    index_media_tx(tx, view.native_msg_id, view.msg_time_ms, &view.segments)?;
    if let Some(uin) = view.sender_uin {
        put_identities_tx(tx, &[(view.sender_uid.clone(), uin)])?;
    }
    Ok(())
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
    view: &MessageView,
) -> Result<(), EngineError> {
    let mut by_res = tx.open_table(FORWARD_INDEX)?;
    let mut by_node = tx.open_table(FORWARD_NODES)?;
    for card in forward_cards(&view.segments) {
        let res_taken = card.res_id.is_empty() || by_res.get(card.res_id)?.is_some();
        if !res_taken {
            by_res.insert(card.res_id, view.native_msg_id)?;
        }
        for node in card.nodes.unwrap_or_default() {
            if node.native_msg_id == 0 || node.native_msg_id == view.native_msg_id {
                continue;
            }
            let node_taken = by_node.get(node.native_msg_id)?.is_some();
            if !node_taken {
                by_node.insert(node.native_msg_id, view.native_msg_id)?;
            }
            index_media_tx(tx, node.native_msg_id, view.msg_time_ms, &node.segments)?;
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

/// Drops a message's id and forward index rows, returning it and its owned nodes as media holders.
fn unindex_message_tx<'v>(
    tx: &redb::WriteTransaction,
    view: &'v MessageView,
) -> Result<Vec<(u64, &'v [MessageSegment])>, EngineError> {
    let native = view.native_msg_id;
    tx.open_table(QUIET)?.remove(native)?;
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
    drop_media_keys_tx(tx, holder, segments)?;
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

fn drop_media_keys_tx(
    tx: &redb::WriteTransaction,
    holder: u64,
    segments: &[MessageSegment],
) -> Result<(), EngineError> {
    let lookups = segments.iter().filter_map(media_lookup);
    let keys: Vec<&str> = lookups.flat_map(|m| m.keys.into_iter().flatten()).collect();
    for table in [MEDIA_BY_NAME, MEDIA_BY_FILE] {
        let mut pointers = tx.open_table(table)?;
        for key in &keys {
            if media_pointer(&pointers, key)?.is_some_and(|ptr| ptr.native_msg_id == holder) {
                pointers.remove(*key)?;
            }
        }
    }
    Ok(())
}

/// `holder` is a message or forward node; `owner_time_ms` is the time of the stored message.
fn index_media_tx(
    tx: &redb::WriteTransaction,
    holder: u64,
    owner_time_ms: i64,
    segments: &[MessageSegment],
) -> Result<(), EngineError> {
    let mut by_name = tx.open_table(MEDIA_BY_NAME)?;
    let mut by_file = tx.open_table(MEDIA_BY_FILE)?;
    for lookup in segments.iter().filter_map(media_lookup) {
        let ptr = MediaPointer {
            native_msg_id: holder,
            element_id: lookup.element_id.to_string(),
            owner_time_ms,
        };
        for key in lookup.keys.into_iter().flatten() {
            match lookup.kind {
                MediaKind::Image => claim_image_key(&mut by_name, key, &ptr)?,
                MediaKind::File => claim_file_key(&mut by_file, key, &ptr)?,
            }
        }
    }
    Ok(())
}

/// The newest message holds an image key, so pruning an older copy keeps the key alive.
fn claim_image_key(
    by_name: &mut redb::Table<&str, &[u8]>,
    key: &str,
    ptr: &MediaPointer,
) -> Result<(), EngineError> {
    let held = media_pointer(by_name, key)?;
    if held.is_none_or(|held| held.owner_time_ms <= ptr.owner_time_ms) {
        by_name.insert(key, serde_json::to_vec(ptr)?.as_slice())?;
    }
    Ok(())
}

/// The first message holds a file key, so a later sender cannot take it over.
fn claim_file_key(
    by_file: &mut redb::Table<&str, &[u8]>,
    key: &str,
    ptr: &MediaPointer,
) -> Result<(), EngineError> {
    if media_pointer(by_file, key)?.is_none() {
        by_file.insert(key, serde_json::to_vec(ptr)?.as_slice())?;
    }
    Ok(())
}

fn media_pointer(
    pointers: &redb::Table<&str, &[u8]>,
    key: &str,
) -> Result<Option<MediaPointer>, EngineError> {
    let Some(raw) = pointers.get(key)? else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_slice(raw.value())?))
}

#[derive(Clone, Copy)]
enum MediaKind {
    Image,
    File,
}

struct MediaLookup<'s> {
    kind: MediaKind,
    element_id: &'s str,
    keys: [Option<&'s str>; 2],
}

/// Sender-chosen file names are never keys, so one sender cannot shadow another's media.
fn media_lookup(seg: &MessageSegment) -> Option<MediaLookup<'_>> {
    let (kind, element_id, keys) = match seg {
        MessageSegment::Image {
            element_id, md5, ..
        } => (
            MediaKind::Image,
            element_id,
            [seg.md5_image_name(), md5.as_deref()],
        ),
        MessageSegment::File {
            element_id,
            md5,
            file_id,
            ..
        } => (
            MediaKind::File,
            element_id,
            [md5.as_deref(), file_id.as_deref()],
        ),
        _ => return None,
    };
    let keys = keys.map(|key| key.filter(|k| !k.is_empty()));
    (!element_id.is_empty()).then_some(MediaLookup {
        kind,
        element_id,
        keys,
    })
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

fn stored_message_tx(
    tx: &redb::WriteTransaction,
    native_msg_id: u64,
) -> Result<Option<MessageView>, EngineError> {
    let by_native = tx.open_table(MSG_BY_NATIVE)?;
    let Some(existing) = by_native.get(native_msg_id)? else {
        return Ok(None);
    };
    let idx: NativeIndex = serde_json::from_slice(existing.value())?;
    let msgs = tx.open_table(MESSAGES)?;
    let Some(raw) = msgs.get((idx.conv_key.as_str(), idx.msg_time_ms, native_msg_id))? else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_slice(raw.value())?))
}

fn mark_recalled_tx(
    tx: &redb::WriteTransaction,
    native_msg_id: u64,
) -> Result<Option<MessageView>, EngineError> {
    let stored = stored_message_tx(tx, native_msg_id)?;
    let Some(mut view) = stored.filter(|view| !view.recalled) else {
        return Ok(None);
    };
    view.recalled = true;
    put_message_row_tx(tx, &view)?;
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
    if status.is_terminal() {
        stored.segments.clear();
    }
    let bytes = serde_json::to_vec(&stored)?;
    outbox.insert(job_id, bytes.as_slice())?;
    Ok(())
}

fn recover_outbox_tx(
    tx: &redb::WriteTransaction,
    now_ms: i64,
) -> Result<(usize, Vec<QueuedSend>), EngineError> {
    let mut outbox = tx.open_table(OUTBOX)?;
    let (mut interrupted, mut queued, mut finished) = (0, Vec::new(), Vec::new());
    for entry in outbox.iter()? {
        let (_, raw) = entry?;
        let mut stored: StoredOutbox = serde_json::from_slice(raw.value())?;
        match stored.view.status {
            OutboxStatus::Queued => {
                queued.push(QueuedSend {
                    job_id: stored.view.job_id,
                    conversation: stored.view.conversation,
                    segments: stored.segments,
                    temp_group_id: stored.temp_group_id,
                });
                continue;
            }
            OutboxStatus::Sending => {
                stored.view.status = OutboxStatus::Unknown;
                stored.view.updated_ms = now_ms;
                stored.view.error = Some("engine restarted during send".into());
                interrupted += 1;
            }
            OutboxStatus::Sent | OutboxStatus::Failed | OutboxStatus::Unknown
                if stored.segments.is_empty() =>
            {
                continue;
            }
            OutboxStatus::Sent | OutboxStatus::Failed | OutboxStatus::Unknown => {}
        }
        stored.segments.clear();
        finished.push(stored);
    }
    for stored in finished {
        let bytes = serde_json::to_vec(&stored)?;
        outbox.insert(stored.view.job_id, bytes.as_slice())?;
    }
    Ok((interrupted, queued))
}

fn prune_outbox_tx(tx: &redb::WriteTransaction, keep: usize) -> Result<usize, EngineError> {
    let mut outbox = tx.open_table(OUTBOX)?;
    let mut newest_first = Vec::new();
    for entry in outbox.iter()?.rev() {
        let (job_id, raw) = entry?;
        let stored: StoredOutbox = serde_json::from_slice(raw.value())?;
        if stored.view.status.is_terminal() {
            newest_first.push(job_id.value());
        }
    }
    let expired = newest_first.get(keep..).unwrap_or_default();
    for job_id in expired {
        outbox.remove(*job_id)?;
    }
    Ok(expired.len())
}

/// An unacknowledged alert with the same key takes over the new message and time.
fn raise_alert_tx(
    tx: &redb::WriteTransaction,
    key: &str,
    severity: AlertSeverity,
    message: &str,
    now_ms: i64,
) -> Result<AlertView, EngineError> {
    let mut alerts = tx.open_table(ALERTS)?;
    let alert_id = match find_active_alert(&alerts, key)? {
        Some(existing) => existing.alert_id,
        None => next_counter(&mut tx.open_table(META)?, META_NEXT_ALERT_ID)?,
    };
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
    let Some(raw) = message_row(rx, native_id)? else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_slice(raw.value())?))
}

fn message_row(
    rx: &redb::ReadTransaction,
    native_id: u64,
) -> Result<Option<AccessGuard<'static, &'static [u8]>>, EngineError> {
    let by_native = rx.open_table(MSG_BY_NATIVE)?;
    let Some(idx_raw) = by_native.get(native_id)? else {
        return Ok(None);
    };
    let idx: NativeIndex = serde_json::from_slice(idx_raw.value())?;
    let msgs = rx.open_table(MESSAGES)?;
    Ok(msgs.get((idx.conv_key.as_str(), idx.msg_time_ms, native_id))?)
}

fn next_counter(meta: &mut redb::Table<&str, u64>, key: &str) -> Result<u64, EngineError> {
    let next = meta.get(key)?.map_or(1, |v| v.value() + 1);
    meta.insert(key, next)?;
    Ok(next)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use control::ForwardNodeView;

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

    pub(crate) fn group_message(native_msg_id: u64, segments: Vec<MessageSegment>) -> NewMessage {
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
        let rx = store.db.begin_read().expect("read");
        let quiet = rx.open_table(QUIET).expect("quiet");
        assert_eq!(quiet.len().expect("len"), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn image_key_follows_its_newest_holder_through_pruning() {
        let path = temp_db("image_owner");
        let store = EngineStore::open(&path).expect("open");
        let old = group_message(5001, vec![image("e_old", "sticker")]);
        let node = forward_node(7001, vec![image("e_node", "sticker")]);
        let mut newer = group_message(5002, vec![card("res_new", 5002, vec![node])]);
        newer.msg_time_ms += 10_000;
        let mut backfilled = group_message(5000, vec![image("e_back", "sticker")]);
        backfilled.msg_time_ms -= 1000;
        for msg in [old, newer, backfilled] {
            store.messages().save(&msg).expect("save");
        }
        let cutoff = 1_700_000_005_000;
        let pruned = store.messages().prune_before(cutoff, 10).expect("prune");
        let holder = store.messages().lookup_media_by_name("sticker");
        let _ = std::fs::remove_file(&path);
        assert_eq!(pruned.messages, 2);
        assert_eq!(holder.expect("lookup"), Some((7001, "e_node".to_string())));
    }

    #[test]
    fn quiet_row_is_announced_once_with_the_details_of_the_live_copy() {
        let path = temp_db("quiet_live");
        let store = EngineStore::open(&path).expect("open");
        let messages = store.messages();
        let mention = |uin| MessageSegment::At {
            uin,
            uid: Some("u_bot".into()),
            all: false,
        };
        let bare = MessageSegment::Forward {
            res_id: "res_top".into(),
            root_msg_id: 5001,
            summary: vec![],
            nodes: None,
        };
        let expanded = card("res_top", 5001, vec![forward_node(7001, vec![])]);
        let mut quiet = group_message(5001, vec![mention(None), bare]);
        quiet.sender_uin = None;
        let live = group_message(5001, vec![mention(Some(77)), expanded]);

        let stored = messages.save(&quiet).expect("quiet");
        assert!(!store.announced().contains(5001).expect("quiet"));
        let (view, first) = messages.save_live(&live).expect("live");
        assert!(first);
        assert_eq!(view.onebot_id, stored.onebot_id);
        assert_eq!(view.sender_uin, Some(12345));
        assert_eq!(view.segments, live.segments);
        let owner = messages.forward_node_owner(7001).expect("owner");
        assert_eq!(owner, Some(view));
        assert!(store.announced().contains(5001).expect("live"));
        assert!(!messages.save_live(&live).expect("again").1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn quiet_row_recalled_before_its_live_copy_is_not_announced() {
        let path = temp_db("quiet_recalled");
        let store = EngineStore::open(&path).expect("open");
        let messages = store.messages();
        let msg = group_message(5001, vec![]);
        messages.save(&msg).expect("quiet");
        messages.mark_recalled(5001).expect("recall");
        let (view, first) = messages.save_live(&msg).expect("live");
        assert!(view.recalled);
        assert!(!first);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn replay_scans_past_quiet_and_recalled_rows() {
        let path = temp_db("replay");
        let store = EngineStore::open(&path).expect("open");
        let messages = store.messages();
        let live = |native| messages.save_live(&group_message(native, vec![]));
        live(1).expect("first");
        messages.save(&group_message(2, vec![])).expect("quiet");
        live(3).expect("third");
        messages.mark_recalled(3).expect("recall");
        live(4).expect("fourth");
        let scan = |after| {
            let page = store.announced().page_after(after, 3).expect("page")?;
            let ids: Vec<u64> = page.messages.iter().map(|m| m.native_msg_id).collect();
            Some((ids, page.scanned_to))
        };
        assert_eq!(scan(0), Some((vec![1], 3)));
        assert_eq!(scan(3), Some((vec![4], 4)));
        assert_eq!(scan(4), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn pages_stop_at_the_byte_budget_but_never_come_back_empty() {
        let path = temp_db("budget");
        let store = EngineStore::open(&path).expect("open");
        let text = |len: usize| MessageSegment::Text {
            text: "x".repeat(len),
        };
        for (native, len) in [(1, 5 * 1024 * 1024), (2, 10)] {
            let msg = group_message(native, vec![text(len)]);
            store.messages().save_live(&msg).expect("save");
        }
        let page = |before| {
            let listed = store
                .messages()
                .list(None, None, before, MessageOrder::Recent, 10)
                .expect("page");
            listed.iter().map(|m| m.onebot_id).collect::<Vec<_>>()
        };
        assert_eq!(page(None), [2]);
        assert_eq!(page(Some(2)), [1]);
        let replayed = store.announced().page_after(0, 10).expect("replay");
        assert_eq!(replayed.map(|p| p.scanned_to), Some(1));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn conversation_pages_follow_message_time_within_one_chat() {
        let path = temp_db("conv_pages");
        let store = EngineStore::open(&path).expect("open");
        let at = |native, group_id, offset: i64| NewMessage {
            conversation: ConversationId::Group { group_id },
            msg_time_ms: 1_700_000_000_000 + offset,
            ..group_message(native, vec![])
        };
        for msg in [
            at(11, 999, 1000),
            at(12, 999, 2000),
            at(10, 999, 0),
            at(20, 1000, 1500),
        ] {
            store.messages().save(&msg).expect("save");
        }
        let page = |after, before, order| {
            let conversation = Some(ConversationId::Group { group_id: 999 });
            let listed = store.messages().list(conversation, after, before, order, 2);
            listed.map(|rows| rows.iter().map(|m| m.native_msg_id).collect::<Vec<_>>())
        };
        let recent = |before| page(None, before, MessageOrder::Recent).expect("recent");
        assert_eq!(recent(None), [12, 11]);
        assert_eq!(recent(Some(1)), [10]);
        assert!(recent(Some(3)).is_empty());
        let forward = page(Some(3), None, MessageOrder::Forward).expect("forward");
        assert_eq!(forward, [11, 12]);
        assert!(matches!(
            page(None, Some(99), MessageOrder::Recent),
            Err(EngineError::NotFound(_))
        ));
        let _ = std::fs::remove_file(&path);
    }

    pub(crate) fn garble_outbox_row(store: &EngineStore, job_id: u64) {
        let tx = store.db.begin_write().expect("begin");
        tx.open_table(OUTBOX)
            .expect("outbox")
            .insert(job_id, b"{".as_slice())
            .expect("insert");
        tx.commit().expect("commit");
    }

    fn payload_len(store: &EngineStore, job_id: u64) -> usize {
        let rx = store.db.begin_read().expect("read");
        let outbox = rx.open_table(OUTBOX).expect("outbox");
        let raw = outbox.get(job_id).expect("get").expect("row");
        let stored: StoredOutbox = serde_json::from_slice(raw.value()).expect("decode");
        stored.segments.len()
    }

    #[test]
    fn finished_jobs_lose_their_payload_and_only_the_newest_are_kept() {
        let path = temp_db("finished_jobs");
        let store = EngineStore::open(&path).expect("open");
        let outbox = store.outbox();
        let conversation = ConversationId::Group { group_id: 1 };
        let payload = [OutSegment::Text { text: "hi".into() }];
        for _ in 0..4 {
            outbox
                .create(conversation, &payload, None, 10)
                .expect("create");
        }
        let advance = |job_id, status| {
            outbox
                .update_status(job_id, status, 20, None, None, None)
                .expect("update");
        };
        advance(1, OutboxStatus::Sent);
        advance(2, OutboxStatus::Failed);
        advance(3, OutboxStatus::Sending);
        assert_eq!([1, 2, 3, 4].map(|id| payload_len(&store, id)), [0, 0, 1, 1]);

        let (interrupted, queued) = outbox.recover_on_start(30).expect("recover");
        assert_eq!(interrupted, 1);
        assert_eq!(queued.iter().map(|j| j.job_id).collect::<Vec<_>>(), [4]);
        assert_eq!(payload_len(&store, 3), 0);

        assert_eq!(outbox.prune_finished(1).expect("prune"), 2);
        let kept = outbox.list(10).expect("list");
        assert_eq!(kept.iter().map(|j| j.job_id).collect::<Vec<_>>(), [4, 3]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn restart_clears_payloads_that_finished_jobs_still_hold() {
        let path = temp_db("legacy_payload");
        let store = EngineStore::open(&path).expect("open");
        let conversation = ConversationId::Group { group_id: 1 };
        let payload = vec![OutSegment::Text { text: "hi".into() }];
        let mut view = store
            .outbox()
            .create(conversation, &payload, None, 10)
            .expect("create");
        view.status = OutboxStatus::Sent;
        let job_id = view.job_id;
        let row = serde_json::to_vec(&StoredOutbox {
            view,
            segments: payload,
            temp_group_id: None,
        });
        let tx = store.db.begin_write().expect("begin");
        tx.open_table(OUTBOX)
            .expect("outbox")
            .insert(job_id, row.expect("encode").as_slice())
            .expect("insert");
        tx.commit().expect("commit");

        let (interrupted, queued) = store.outbox().recover_on_start(30).expect("recover");
        assert_eq!((interrupted, queued.len()), (0, 0));
        assert_eq!(payload_len(&store, job_id), 0);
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
            .raise("kicked", AlertSeverity::Error, "kicked again", 20)
            .expect("a2");
        assert_eq!(a1.alert_id, a2.alert_id);
        let active = store
            .alerts()
            .list(AlertFilter::ActiveOnly)
            .expect("active");
        assert_eq!(active.len(), 1);
        assert_eq!(
            (active[0].message.as_str(), active[0].created_ms),
            ("kicked again", 20)
        );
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
        let (image_md5, image_name) = (format!("{:032x}", 1), format!("{:032x}.png", 1));
        let mut forged = sample_image_msg(2);
        forged.segments = vec![
            MessageSegment::File {
                element_id: "el_f".into(),
                file_name: image_name.clone(),
                path: None,
                md5: Some(image_md5.clone()),
                size: 10,
                file_id: Some(image_name.clone()),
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
        assert_eq!(lookup(&image_md5), Some((7001, "el_1".into())));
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
