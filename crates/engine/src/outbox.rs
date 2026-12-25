use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use control::{ConversationId, OutSegment, OutboxConfig, OutboxStatus, OutboxView};

use crate::error::EngineError;
use crate::store::EngineStore;

#[derive(Debug, Clone)]
pub struct QueuedSend {
    pub job_id: u64,
    pub conversation: ConversationId,
    pub segments: Vec<OutSegment>,
    pub temp_group_id: Option<u64>,
}

/// A job already off the queue whose start could not be stored; the caller must fail it.
#[derive(Debug)]
pub struct UnstartedJob {
    pub conversation: ConversationId,
    pub job_id: u64,
    pub error: EngineError,
}

/// Per-conversation FIFO send queue with configurable rate limiting.
pub struct OutboxScheduler {
    config: OutboxConfig,
    queues: HashMap<ConversationId, VecDeque<QueuedSend>>,
    last_sent_ms: HashMap<ConversationId, i64>,
    in_flight: HashMap<ConversationId, u64>,
}

impl OutboxScheduler {
    pub fn new(config: OutboxConfig) -> Self {
        Self {
            config,
            queues: HashMap::new(),
            last_sent_ms: HashMap::new(),
            in_flight: HashMap::new(),
        }
    }

    /// Reloads persisted Queued jobs into memory after an engine restart.
    pub fn restore_queued(&mut self, jobs: Vec<QueuedSend>) {
        for job in jobs {
            self.queues
                .entry(job.conversation)
                .or_default()
                .push_back(job);
        }
    }

    pub fn update_config(&mut self, config: OutboxConfig) {
        self.config = config;
    }

    pub fn send_timeout(&self) -> Duration {
        Duration::from_millis(self.config.send_timeout_ms.max(1000))
    }

    pub fn pending_len(&self) -> usize {
        self.queues.values().map(VecDeque::len).sum::<usize>() + self.in_flight.len()
    }

    pub fn enqueue(
        &mut self,
        store: &EngineStore,
        conversation: ConversationId,
        segments: Vec<OutSegment>,
        temp_group_id: Option<u64>,
        now_ms: i64,
    ) -> Result<OutboxView, EngineError> {
        if self.pending_len() >= self.config.max_queue_len {
            return Err(EngineError::OutboxFull(self.config.max_queue_len));
        }

        let record = store
            .outbox()
            .create(conversation, &segments, temp_group_id, now_ms)?;
        self.queues
            .entry(conversation)
            .or_default()
            .push_back(QueuedSend {
                job_id: record.job_id,
                conversation,
                segments,
                temp_group_id,
            });
        Ok(record)
    }

    /// Pops the next job whose conversation is idle and past its rate-limit window.
    pub fn pop_ready(
        &mut self,
        store: &EngineStore,
        now_ms: i64,
    ) -> Result<Option<QueuedSend>, UnstartedJob> {
        let min_gap = self.config.min_interval_ms as i64;
        let ready_conv = self
            .queues
            .iter()
            .find(|(conv, q)| {
                !q.is_empty()
                    && !self.in_flight.contains_key(conv)
                    && self
                        .last_sent_ms
                        .get(conv)
                        .is_none_or(|&ts| now_ms.saturating_sub(ts) >= min_gap)
            })
            .map(|(conv, _)| *conv);

        let Some(conv) = ready_conv else {
            return Ok(None);
        };
        let Some(job) = self.queues.get_mut(&conv).and_then(VecDeque::pop_front) else {
            return Ok(None);
        };
        if self.queues.get(&conv).is_some_and(VecDeque::is_empty) {
            self.queues.remove(&conv);
        }

        store
            .outbox()
            .update_status(job.job_id, OutboxStatus::Sending, now_ms, None, None, None)
            .map_err(|error| UnstartedJob {
                conversation: conv,
                job_id: job.job_id,
                error,
            })?;
        self.in_flight.insert(conv, job.job_id);
        Ok(Some(job))
    }

    pub fn mark_sent(
        &mut self,
        store: &EngineStore,
        conv: ConversationId,
        job_id: u64,
        native_msg_id: Option<u64>,
        onebot_id: Option<i32>,
        now_ms: i64,
    ) -> Result<(), EngineError> {
        self.in_flight.remove(&conv);
        self.last_sent_ms.insert(conv, now_ms);
        store.outbox().update_status(
            job_id,
            OutboxStatus::Sent,
            now_ms,
            native_msg_id,
            onebot_id,
            None,
        )
    }

    pub fn mark_failed(
        &mut self,
        store: &EngineStore,
        conv: ConversationId,
        job_id: u64,
        error: String,
        now_ms: i64,
    ) -> Result<(), EngineError> {
        self.in_flight.remove(&conv);
        self.last_sent_ms.insert(conv, now_ms);
        store.outbox().update_status(
            job_id,
            OutboxStatus::Failed,
            now_ms,
            None,
            None,
            Some(error),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::store::tests::garble_outbox_row;

    static DB_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_db(label: &str) -> PathBuf {
        let n = DB_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "cym_outbox_{label}_{}_{n}.redb",
            std::process::id()
        ))
    }

    #[test]
    fn enforces_fifo_rate_limit_and_recovers_inflight_and_queued() {
        let path = temp_db("fifo");
        let store = EngineStore::open(&path).expect("open store");
        let conv = ConversationId::Group { group_id: 42 };
        let cfg = OutboxConfig {
            min_interval_ms: 500,
            max_queue_len: 2,
            send_timeout_ms: 5000,
        };
        let mut sched = OutboxScheduler::new(cfg);
        let seg = |s: &str| vec![OutSegment::Text { text: s.into() }];

        let j1 = sched
            .enqueue(&store, conv, seg("one"), None, 1000)
            .expect("enqueue 1");
        let j2 = sched
            .enqueue(&store, conv, seg("two"), None, 1001)
            .expect("enqueue 2");
        assert!(matches!(
            sched.enqueue(&store, conv, vec![], None, 1002),
            Err(EngineError::OutboxFull(2))
        ));

        let popped1 = sched
            .pop_ready(&store, 1000)
            .expect("pop 1")
            .expect("job 1");
        assert_eq!(popped1.job_id, j1.job_id);

        let (recovered, queued) = store.outbox().recover_on_start(1050).expect("recover");
        assert_eq!(recovered, 1);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].job_id, j2.job_id);

        sched
            .mark_sent(&store, conv, j1.job_id, Some(900), Some(1), 1100)
            .expect("sent");
        assert!(sched.pop_ready(&store, 1500).expect("too early").is_none());
        let popped2 = sched
            .pop_ready(&store, 1600)
            .expect("pop 2")
            .expect("job 2");
        assert_eq!(popped2.job_id, j2.job_id);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn unstorable_start_hands_the_job_back_and_frees_the_queue() {
        let path = temp_db("unstarted");
        let store = EngineStore::open(&path).expect("open store");
        let conv = ConversationId::Group { group_id: 42 };
        let mut sched = OutboxScheduler::new(OutboxConfig::default());
        let mut enqueue = |text: &str| {
            let segments = vec![OutSegment::Text { text: text.into() }];
            let job = sched.enqueue(&store, conv, segments, None, 1000);
            job.expect("enqueue").job_id
        };
        let (broken, next) = (enqueue("one"), enqueue("two"));
        garble_outbox_row(&store, broken);

        let unstarted = sched.pop_ready(&store, 1000).expect_err("garbled row");
        assert_eq!((unstarted.conversation, unstarted.job_id), (conv, broken));
        let popped = sched.pop_ready(&store, 1000).expect("pop next");
        assert_eq!(popped.map(|job| job.job_id), Some(next));
        let _ = std::fs::remove_file(&path);
    }
}
