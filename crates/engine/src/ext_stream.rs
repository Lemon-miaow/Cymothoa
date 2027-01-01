use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use control::{ControlData, ControlReply, ErrorCode, MediaConfig, StreamAction, UploadSpec};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::error::EngineError;
use crate::ext_commands::err;
use crate::ext_transfer::stage_failure;
use crate::media::{HOST_READ_GRACE, STREAMED_FILE, StageDir, plain_file_name};

const IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DEFAULT_RETENTION: Duration = Duration::from_secs(5 * 60);
const MAX_OPEN_UPLOADS: usize = 8;
const MAX_CHUNKS: u32 = 10_000;

/// Files that clients send in chunks, each in a directory whose name only the engine chooses.
#[derive(Default)]
pub(crate) struct UploadStreams {
    table: Mutex<StreamTable>,
}

#[derive(Default)]
struct StreamTable {
    uploads: HashMap<String, Upload>,
    finished: Vec<(StageDir, Instant)>,
}

struct Upload {
    dir: StageDir,
    name: String,
    total_chunks: u32,
    file_size: Option<u64>,
    max_bytes: u64,
    sha256: Option<String>,
    retention: Duration,
    received: HashSet<u32>,
    received_bytes: u64,
    last_chunk: Instant,
}

pub(crate) async fn execute_stream(
    streams: &UploadStreams,
    media_cfg: &MediaConfig,
    action: StreamAction,
) -> ControlReply {
    let mut table = streams.table.lock().await;
    table.drop_expired(Instant::now());
    let reply = match action {
        StreamAction::Open { stream_id, spec } => table.open(&stream_id, spec, media_cfg).await,
        StreamAction::Chunk {
            stream_id,
            spec,
            index,
            base64,
        } => match table.find_or_begin(&stream_id, spec, media_cfg) {
            Ok(upload) => upload.store_chunk(&stream_id, index, &base64).await,
            Err(refusal) => Err(refusal),
        },
        StreamAction::Complete { stream_id } => table.complete(&stream_id).await,
        StreamAction::Status { stream_id } => table.status(&stream_id),
        StreamAction::Reset { stream_id } => {
            table.uploads.remove(&stream_id);
            Ok(ControlData::Ack)
        }
        StreamAction::CleanAll => {
            *table = StreamTable::default();
            Ok(ControlData::Ack)
        }
    };
    match reply {
        Ok(data) => ControlReply::Ok(data),
        Err(failure) => failure,
    }
}

impl StreamTable {
    fn drop_expired(&mut self, now: Instant) {
        self.uploads
            .retain(|_, upload| now.duration_since(upload.last_chunk) < IDLE_TIMEOUT);
        self.finished.retain(|(_, expires)| *expires > now);
    }

    async fn open(
        &mut self,
        stream_id: &str,
        spec: UploadSpec,
        cfg: &MediaConfig,
    ) -> Result<ControlData, ControlReply> {
        let upload = self.find_or_begin(stream_id, spec, cfg)?;
        if upload.missing_chunks() > 0 {
            return Ok(upload.progress(stream_id, "file_created"));
        }
        self.complete(stream_id).await
    }

    fn find_or_begin(
        &mut self,
        stream_id: &str,
        spec: UploadSpec,
        cfg: &MediaConfig,
    ) -> Result<&mut Upload, ControlReply> {
        let full = self.uploads.len() >= MAX_OPEN_UPLOADS;
        match self.uploads.entry(stream_id.to_owned()) {
            Entry::Occupied(known) => Ok(known.into_mut()),
            Entry::Vacant(_) if full => Err(err(
                ErrorCode::LimitExceeded,
                format!("{MAX_OPEN_UPLOADS} uploads are already in progress"),
            )),
            Entry::Vacant(free) => Ok(free.insert(Upload::begin(spec, cfg)?)),
        }
    }

    fn status(&self, stream_id: &str) -> Result<ControlData, ControlReply> {
        let upload = self.uploads.get(stream_id).ok_or_else(unknown_stream)?;
        Ok(upload.progress(stream_id, "file_created"))
    }

    /// Received chunks cannot be replaced, so an upload that fails its checks is dropped.
    async fn complete(&mut self, stream_id: &str) -> Result<ControlData, ControlReply> {
        let Entry::Occupied(known) = self.uploads.entry(stream_id.to_owned()) else {
            return Err(unknown_stream());
        };
        let missing = known.get().missing_chunks();
        if missing > 0 {
            return Err(err(
                ErrorCode::InvalidArgument,
                format!("{missing} chunks are still missing"),
            ));
        }
        let upload = known.remove();
        let digest = upload.checked_digest().await?;
        let value = json!({
            "type": "response", "stream_id": stream_id, "status": "file_complete",
            "received_chunks": upload.received.len(), "total_chunks": upload.total_chunks,
            "file_path": upload.dir.stream_handle(&upload.name),
            "file_size": upload.received_bytes, "sha256": digest,
        });
        let expires = Instant::now() + upload.retention;
        self.finished.push((upload.dir, expires));
        Ok(ControlData::Json { value })
    }
}

impl Upload {
    fn begin(spec: UploadSpec, cfg: &MediaConfig) -> Result<Self, ControlReply> {
        let Some(total_chunks) = spec.total_chunks.filter(|count| *count > 0) else {
            return Err(err(
                ErrorCode::InvalidArgument,
                "a new upload needs total_chunks",
            ));
        };
        if total_chunks > MAX_CHUNKS {
            return Err(err(
                ErrorCode::LimitExceeded,
                format!("an upload may have at most {MAX_CHUNKS} chunks"),
            ));
        }
        let max_bytes = spec.file_size.unwrap_or(cfg.max_file_bytes);
        if max_bytes > cfg.max_file_bytes {
            return Err(stage_failure(EngineError::MediaTooLarge(max_bytes)));
        }
        let name = spec.file_name.as_deref().and_then(plain_file_name);
        Ok(Self {
            dir: StageDir::for_stream(cfg).map_err(stage_failure)?,
            name: name.unwrap_or_else(|| STREAMED_FILE.to_owned()),
            total_chunks,
            file_size: spec.file_size,
            max_bytes,
            sha256: spec.sha256,
            retention: retention(spec.retention_ms),
            received: HashSet::new(),
            received_bytes: 0,
            last_chunk: Instant::now(),
        })
    }

    async fn store_chunk(
        &mut self,
        stream_id: &str,
        index: u32,
        base64: &str,
    ) -> Result<ControlData, ControlReply> {
        let invalid = |reason: String| err(ErrorCode::InvalidArgument, reason);
        if index >= self.total_chunks {
            let last = self.total_chunks - 1;
            return Err(invalid(format!("chunk_index {index} is beyond {last}")));
        }
        if self.received.contains(&index) {
            return Ok(self.progress(stream_id, "file_created"));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(base64)
            .map_err(|e| invalid(format!("invalid base64 chunk: {e}")))?;
        let received_bytes = self.received_bytes + bytes.len() as u64;
        if received_bytes > self.max_bytes {
            return Err(stage_failure(EngineError::MediaTooLarge(received_bytes)));
        }
        tokio::fs::write(chunk_path(self.dir.path(), index), bytes)
            .await
            .map_err(|e| stage_failure(e.into()))?;
        self.received.insert(index);
        self.received_bytes = received_bytes;
        self.last_chunk = Instant::now();
        Ok(self.progress(stream_id, "chunk_received"))
    }

    fn missing_chunks(&self) -> usize {
        self.total_chunks as usize - self.received.len()
    }

    fn progress(&self, stream_id: &str, status: &str) -> ControlData {
        let value = json!({
            "type": "stream", "stream_id": stream_id, "status": status,
            "received_chunks": self.received.len(), "total_chunks": self.total_chunks,
        });
        ControlData::Json { value }
    }

    /// Joins the chunks into the finished file, whose SHA-256 must match the declared one.
    async fn checked_digest(&self) -> Result<String, ControlReply> {
        let mismatch = |reason: String| err(ErrorCode::InvalidArgument, reason);
        let received = self.received_bytes;
        if let Some(declared) = self.file_size.filter(|size| *size != received) {
            let reason = format!("received {received} bytes of a {declared}-byte file");
            return Err(mismatch(reason));
        }
        let (dir, chunks) = (self.dir.path().to_path_buf(), self.total_chunks);
        let digest = tokio::task::spawn_blocking(move || join_chunks(&dir, chunks))
            .await
            .map_err(|e| stage_failure(EngineError::Storage(e.to_string())))?
            .map_err(stage_failure)?;
        match &self.sha256 {
            Some(expected) if !expected.eq_ignore_ascii_case(&digest) => {
                Err(mismatch(format!("the file's SHA-256 is {digest}")))
            }
            _ => Ok(digest),
        }
    }
}

fn join_chunks(dir: &Path, chunks: u32) -> Result<String, EngineError> {
    let mut joined = File::create_new(dir.join(STREAMED_FILE))?;
    let mut hasher = Sha256::new();
    for index in 0..chunks {
        let path = chunk_path(dir, index);
        let bytes = fs::read(&path)?;
        joined.write_all(&bytes)?;
        hasher.update(&bytes);
        fs::remove_file(&path)?;
    }
    Ok(hex::encode(hasher.finalize()))
}

fn chunk_path(dir: &Path, index: u32) -> PathBuf {
    dir.join(format!("{index}.part"))
}

/// Zero asks for no expiry, but the stage sweep removes any copy after [`HOST_READ_GRACE`].
fn retention(requested_ms: Option<u64>) -> Duration {
    match requested_ms {
        None => DEFAULT_RETENTION,
        Some(0) => HOST_READ_GRACE,
        Some(ms) => Duration::from_millis(ms).min(HOST_READ_GRACE),
    }
}

fn unknown_stream() -> ControlReply {
    err(ErrorCode::NotFound, "upload stream unknown or expired")
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::media::stage_single_file;
    use crate::media::tests::{IdleHost, split_dirs};

    const HELLO_WORLD_SHA256: &str =
        "B94D27B9934D3E08A52E52D7DA7DABFAC484EFE37A5380EE9088F7ACE2EFCDE9";

    struct Client {
        base: PathBuf,
        cfg: MediaConfig,
        streams: UploadStreams,
    }

    impl Client {
        fn new(label: &str) -> Self {
            let (base, cfg) = split_dirs(label);
            let streams = UploadStreams::default();
            Self { base, cfg, streams }
        }

        async fn send(&self, action: StreamAction) -> Result<Value, ErrorCode> {
            match execute_stream(&self.streams, &self.cfg, action).await {
                ControlReply::Ok(ControlData::Json { value }) => Ok(value),
                ControlReply::Ok(_) => Ok(Value::Null),
                ControlReply::Err { code, .. } => Err(code),
            }
        }

        async fn chunk(
            &self,
            spec: &UploadSpec,
            index: u32,
            base64: &str,
        ) -> Result<Value, ErrorCode> {
            self.send(StreamAction::Chunk {
                stream_id: "s".into(),
                spec: spec.clone(),
                index,
                base64: base64.into(),
            })
            .await
        }

        async fn complete(&self) -> Result<Value, ErrorCode> {
            let stream_id = "s".to_owned();
            self.send(StreamAction::Complete { stream_id }).await
        }

        async fn upload_hello(&self, spec: &UploadSpec) -> Result<Value, ErrorCode> {
            self.chunk(spec, 1, "d29ybGQ=").await?;
            self.chunk(spec, 0, "aGVsbG8g").await?;
            self.complete().await
        }

        fn cached_entries(&self) -> usize {
            fs::read_dir(self.base.join("cache")).expect("ls").count()
        }

        fn finish(self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn two_chunks() -> UploadSpec {
        UploadSpec {
            total_chunks: Some(2),
            file_size: Some(11),
            sha256: Some(HELLO_WORLD_SHA256.into()),
            file_name: Some("../../报告.txt".into()),
            retention_ms: None,
        }
    }

    #[tokio::test]
    async fn chunks_in_any_order_become_a_usable_source() {
        let client = Client::new("stream_ok");
        let first = client.chunk(&two_chunks(), 1, "d29ybGQ=").await;
        let expected = json!({
            "type": "stream", "stream_id": "s", "status": "chunk_received",
            "received_chunks": 1, "total_chunks": 2,
        });
        assert_eq!(first, Ok(expected));
        let repeated = client.chunk(&two_chunks(), 1, "eA==").await;
        assert_eq!(repeated.expect("repeat")["received_chunks"], 1);
        assert_eq!(client.complete().await, Err(ErrorCode::InvalidArgument));

        let done = client.upload_hello(&two_chunks()).await.expect("complete");
        assert_eq!(done["type"], "response");
        assert_eq!(done["status"], "file_complete");
        assert_eq!(done["file_size"], 11);
        let handle = done["file_path"].as_str().expect("handle");
        assert!(handle.starts_with("stream://stream_"), "{handle}");
        assert!(handle.ends_with("/报告.txt"), "{handle}");
        let host = IdleHost::new();
        let staged = stage_single_file(handle, host.ctx(&client.cfg)).await;
        let staged = staged.expect("stage");
        assert_eq!(fs::read(&staged.path).expect("read"), b"hello world");
        drop(staged);
        assert_eq!(client.cached_entries(), 1);
        assert_eq!(fs::read_dir(&client.base).expect("ls").count(), 2);
        client.finish();
    }

    #[tokio::test]
    async fn files_unlike_their_declaration_are_refused_and_dropped() {
        let client = Client::new("stream_bad");
        let wrong_hash = UploadSpec {
            sha256: Some("00".repeat(32)),
            ..two_chunks()
        };
        let wrong_size = UploadSpec {
            file_size: Some(12),
            ..two_chunks()
        };
        for spec in [wrong_hash, wrong_size] {
            let refused = client.upload_hello(&spec).await;
            assert_eq!(refused, Err(ErrorCode::InvalidArgument), "{spec:?}");
            assert_eq!(client.cached_entries(), 0, "{spec:?}");
        }
        client.finish();
    }

    #[tokio::test]
    async fn uploads_stay_within_their_limits() {
        use ErrorCode::{InvalidArgument, LimitExceeded};
        let client = Client::new("stream_limits");
        let sized = |total_chunks, file_size| UploadSpec {
            total_chunks,
            file_size,
            ..UploadSpec::default()
        };
        let six_bytes = "aGVsbG8g";
        let over_1024 = "AAAA".repeat(342);
        let cases = [
            (sized(None, None), 0, six_bytes, InvalidArgument),
            (sized(Some(0), None), 0, six_bytes, InvalidArgument),
            (sized(Some(10_001), None), 0, six_bytes, LimitExceeded),
            (sized(Some(1), Some(1025)), 0, six_bytes, LimitExceeded),
            (sized(Some(1), Some(5)), 0, six_bytes, LimitExceeded),
            (sized(Some(1), None), 0, over_1024.as_str(), LimitExceeded),
            (sized(Some(1), None), 1, six_bytes, InvalidArgument),
            (sized(Some(1), None), 0, "aGVs bG8g", InvalidArgument),
        ];
        for (spec, index, base64, expected) in cases {
            let refused = client.chunk(&spec, index, base64).await;
            assert_eq!(refused, Err(expected), "{spec:?}");
            let stream_id = "s".to_owned();
            let reset = client.send(StreamAction::Reset { stream_id }).await;
            assert_eq!(reset, Ok(Value::Null));
            assert_eq!(client.cached_entries(), 0);
        }
        client.finish();
    }

    #[tokio::test]
    async fn only_a_few_uploads_run_at_once() {
        let client = Client::new("stream_crowd");
        let open = |i: u32| StreamAction::Open {
            stream_id: format!("s{i}"),
            spec: two_chunks(),
        };
        for i in 0..8 {
            assert!(client.send(open(i)).await.is_ok(), "{i}");
        }
        assert_eq!(client.send(open(8)).await, Err(ErrorCode::LimitExceeded));
        assert!(client.send(open(0)).await.is_ok());
        let idle = Instant::now() + Duration::from_secs(601);
        client.streams.table.lock().await.drop_expired(idle);
        assert_eq!(client.cached_entries(), 0);
        client.finish();
    }

    #[tokio::test]
    async fn finished_files_last_until_they_expire_or_are_cleaned() {
        let client = Client::new("stream_expiry");
        for minutes in [4, 6] {
            let done = client.upload_hello(&two_chunks()).await.expect("complete");
            let handle = done["file_path"].as_str().expect("handle").to_owned();
            let later = Instant::now() + Duration::from_secs(minutes * 60);
            client.streams.table.lock().await.drop_expired(later);
            let host = IdleHost::new();
            let media = host.ctx(&client.cfg);
            let kept = stage_single_file(&handle, media).await.is_ok();
            assert_eq!(kept, minutes == 4);
            assert_eq!(client.send(StreamAction::CleanAll).await, Ok(Value::Null));
            assert!(stage_single_file(&handle, media).await.is_err());
        }
        assert_eq!(client.cached_entries(), 0);
        client.finish();
    }
}
