use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use control::MediaConfig;
use tokio::task::JoinHandle;

use crate::media::is_confined_regular_file;
use crate::store::EngineStore;
use crate::transcode::converted_copies;

const PRUNE_INTERVAL: Duration = Duration::from_secs(3600);
const PRUNE_BATCH: usize = 2000;
const FINISHED_JOBS_KEPT: usize = 1000;

/// Hourly pruning task that is aborted when dropped.
pub(crate) struct RetentionTask(JoinHandle<()>);

impl Drop for RetentionTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Starts the hourly pruning; messages expire only with `retention` set, finished sends always do.
pub(crate) fn spawn_retention(
    store: Arc<EngineStore>,
    media: &MediaConfig,
    retention: Option<Duration>,
) -> RetentionTask {
    let cache_dir = media.cache_dir.clone();
    RetentionTask(tokio::spawn(prune_hourly(store, cache_dir, retention)))
}

async fn prune_hourly(
    store: Arc<EngineStore>,
    cache_dir: Option<PathBuf>,
    retention: Option<Duration>,
) {
    let mut tick = tokio::time::interval(PRUNE_INTERVAL);
    loop {
        tick.tick().await;
        let (store, cache_dir) = (Arc::clone(&store), cache_dir.clone());
        let cutoff = retention.map(|window| cutoff_ms(SystemTime::now(), window));
        let pass = move || prune_pass(&store, cutoff, cache_dir.as_deref());
        let _ = tokio::task::spawn_blocking(pass).await;
    }
}

fn prune_pass(store: &EngineStore, cutoff_ms: Option<i64>, cache_dir: Option<&Path>) {
    let _ = store.outbox().prune_finished(FINISHED_JOBS_KEPT);
    if let Some(cutoff_ms) = cutoff_ms {
        prune_expired(store, cutoff_ms, cache_dir);
    }
}

/// Prunes in batches until no expired message is left, deleting their files inside the media cache.
pub(crate) fn prune_expired(
    store: &EngineStore,
    cutoff_ms: i64,
    cache_dir: Option<&Path>,
) -> usize {
    let cache_root = cache_dir.and_then(|dir| std::fs::canonicalize(dir).ok());
    let mut total = 0;
    loop {
        let Ok(report) = store.messages().prune_before(cutoff_ms, PRUNE_BATCH) else {
            return total;
        };
        total += report.messages;
        let in_cache = |path: &&Path| {
            cache_root
                .as_deref()
                .is_some_and(|root| is_confined_regular_file(path, root))
        };
        for path in report.media_paths.iter().map(Path::new).filter(in_cache) {
            let _ = std::fs::remove_file(path);
            for copy in converted_copies(path) {
                let _ = std::fs::remove_file(copy);
            }
        }
        if report.messages < PRUNE_BATCH {
            return total;
        }
    }
}

fn cutoff_ms(now: SystemTime, retention: Duration) -> i64 {
    now.checked_sub(retention)
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use control::{ConversationId, MediaView, MessageSegment};

    use super::*;
    use crate::media::tests::split_dirs;
    use crate::store::NewMessage;

    fn image_msg(native_msg_id: u64, msg_time_ms: i64) -> NewMessage {
        NewMessage {
            native_msg_id,
            conversation: ConversationId::Group { group_id: 1 },
            peer_uid: "1".into(),
            peer_name: String::new(),
            sender_uin: Some(10001),
            sender_uid: "u1".into(),
            sender_name: "a".into(),
            sender_card: None,
            sender_role: None,
            msg_seq: None,
            temp_group_id: None,
            msg_time_ms,
            segments: vec![MessageSegment::Text { text: "hi".into() }],
        }
    }

    fn cache_file(store: &EngineStore, native_msg_id: u64, path: &Path) {
        fs::write(path, b"x").expect("write cache file");
        let view = MediaView {
            native_msg_id,
            element_id: "e1".into(),
            file_name: String::new(),
            local_path: path.to_string_lossy().into_owned(),
            size: 1,
            sha256: None,
            md5: None,
        };
        store.media().save(&view).expect("media row");
    }

    #[test]
    fn expired_messages_lose_cache_files_but_outside_paths_survive() {
        let (base, cfg) = split_dirs("retention");
        let cache = cfg.cache_dir.clone().expect("cache dir");
        let store = EngineStore::open(&base.join("engine.redb")).expect("open");
        let (old_file, fresh_file, outside) = (
            cache.join("1_e1.bin"),
            cache.join("3_e1.bin"),
            base.join("outside.bin"),
        );
        for (native, time) in [(1, 1_000), (2, 2_000), (3, 9_000)] {
            store
                .messages()
                .save(&image_msg(native, time))
                .expect("save");
        }
        let converted = old_file.with_extension("mp3");
        fs::write(&converted, b"x").expect("write converted voice");
        cache_file(&store, 1, &old_file);
        cache_file(&store, 2, &outside);
        cache_file(&store, 3, &fresh_file);
        assert_eq!(prune_expired(&store, 5_000, cfg.cache_dir.as_deref()), 2);
        assert!(!old_file.exists() && !converted.exists());
        assert!(outside.exists());
        assert!(fresh_file.exists());
        assert_eq!(store.messages().count().expect("count"), 1);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cutoff_subtracts_the_window_and_floors_at_the_epoch() {
        let now = UNIX_EPOCH + Duration::from_secs(10 * 86_400);
        let day = Duration::from_secs(86_400);
        assert_eq!(cutoff_ms(now, day * 3), 7 * 86_400_000);
        assert_eq!(cutoff_ms(now, day * 30), 0);
    }
}
