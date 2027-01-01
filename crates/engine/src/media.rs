use std::collections::HashMap;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use bridge::{BridgeHandle, RpcCall};
use control::{MediaConfig, MediaView, MessageSegment, MessageView, OutSegment};
use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::error::EngineError;
use crate::peer::{message_peer, peer_json};
use crate::silk::silk_duration_secs;
use crate::store::{EngineStore, ListedGroupFile};
use crate::stored_media::{MediaCtx, fetch_named_media};
use crate::transcode::{VideoMeta, prepare_outbound_audio, prepare_outbound_video};

const MEDIA_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Longer than the bridge waits for a group file, so its own error arrives first.
const GROUP_FILE_RPC_TIMEOUT: Duration = Duration::from_secs(125);
const RELAY_CHUNK_BYTES: usize = 512 * 1024;
const RELAY_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const OUTBOUND_PATH_FIELDS: [(&str, &str); 5] = [
    ("picElement", "sourcePath"),
    ("pttElement", "filePath"),
    ("videoElement", "filePath"),
    ("videoElement", "thumbPath"),
    ("fileElement", "filePath"),
];
const HTTP_MEDIA_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HTTP_REDIRECTS: usize = 5;
const HASH_CHUNK_BYTES: usize = 64 * 1024;
const HEADER_SNIFF_BYTES: usize = 64 * 1024;
// Conservative host upload rate used to size send confirmation waits.
const UPLOAD_BYTES_PER_SEC: u64 = 256 * 1024;
/// Matches how long the watch bridge keeps relayed uploads.
pub(crate) const HOST_READ_GRACE: Duration = Duration::from_secs(60 * 60);
/// Extra engine-side wait so the bridge's own timeout message arrives first.
pub const BRIDGE_REPLY_MARGIN: Duration = Duration::from_secs(3);
/// Counts every entry of an uploaded folder.
const MAX_REQUEST_FILES: usize = 1000;
/// Total size of one request, in multiples of the single-file limit.
const REQUEST_SIZE_FILES: u64 = 10;
/// Total size of all staging directories, in multiples of the single-file limit.
const HELD_SIZE_FILES: u64 = 40;
const MAX_NAME_BYTES: usize = 255;
const MAX_SUFFIX_BYTES: usize = 16;
const TRANSFER_DIR: &str = "dir";
const STREAM_DIR: &str = "stream";
/// Entries only a call or its host reads; everything else in the cache belongs to stored messages.
const STAGE_PREFIXES: [&str; 8] = [
    TRANSFER_DIR,
    STREAM_DIR,
    "out",
    "audio",
    "dec",
    "thumb",
    "listed",
    ".tmp",
];
/// Stands in for the message id of a file that no stored message carries.
pub(crate) const LISTED_FILE_MSG_ID: u64 = 0;
const STREAM_SCHEME: &str = "stream://";
/// A finished upload's fixed name on disk, since the client's name must never become a path.
pub(crate) const STREAMED_FILE: &str = "upload.bin";

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);
/// Each remote fetch holds a bridge worker, and a few must stay free for other calls.
static REMOTE_MEDIA_FETCHES: Semaphore = Semaphore::const_new(8);

// Nonblocking keeps a planted FIFO from hanging the open.
const SAFE_OPEN_FLAGS: i32 = libc::O_NOFOLLOW | libc::O_NONBLOCK;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageMeta {
    pub width: u32,
    pub height: u32,
    pub pic_type: u32,
    pub ext: &'static str,
}

/// What one request may still copy into the cache before it is refused.
#[derive(Debug, Clone)]
pub(crate) struct StageBudget {
    file_bytes: u64,
    total_bytes: u64,
    files: usize,
}

impl StageBudget {
    pub(crate) fn per_request(cfg: &MediaConfig) -> Self {
        Self {
            file_bytes: cfg.max_file_bytes,
            total_bytes: cfg.max_file_bytes.saturating_mul(REQUEST_SIZE_FILES),
            files: MAX_REQUEST_FILES,
        }
    }

    pub(crate) fn take_files(&mut self, count: usize) -> Result<(), EngineError> {
        let left = self.files.checked_sub(count);
        self.files = left.ok_or(EngineError::TooManyFiles(MAX_REQUEST_FILES))?;
        Ok(())
    }

    pub(crate) fn next_file_cap(&self) -> u64 {
        self.file_bytes.min(self.total_bytes)
    }

    pub(crate) fn charge(&mut self, bytes: u64) {
        self.total_bytes = self.total_bytes.saturating_sub(bytes);
    }
}

/// Outbound segments rewritten to staged local files, with automatic temp-file cleanup.
#[derive(Default)]
pub struct PreparedOutbound {
    pub segments: Vec<OutSegment>,
    pub image_meta: HashMap<String, ImageMeta>,
    pub video_meta: HashMap<String, VideoMeta>,
    pub record_secs: HashMap<String, u32>,
    temp_files: Vec<PathBuf>,
}

/// Single staged file from any outbound source, with automatic cleanup.
pub struct StagedFile {
    pub path: String,
    /// The name the source goes by; inline data has none.
    pub name: Option<String>,
    temp_file: Option<PathBuf>,
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if let Some(file) = self.temp_file.take() {
            let _ = fs::remove_file(file);
        }
    }
}

impl StagedFile {
    /// Moves the file into `folder` as `name`, leaving its cleanup to the folder's owner.
    pub(crate) fn settle_in(self, folder: &Path, name: &str) -> Result<PathBuf, EngineError> {
        let target = folder.join(name);
        fs::rename(&self.path, &target)?;
        Ok(target)
    }
}

/// A private directory of staged copies, removed with them when dropped.
pub(crate) struct StageDir {
    path: PathBuf,
}

impl Drop for StageDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

impl StageDir {
    pub(crate) fn for_transfer(cfg: &MediaConfig) -> Result<Self, EngineError> {
        Self::create(cfg, TRANSFER_DIR)
    }

    pub(crate) fn for_stream(cfg: &MediaConfig) -> Result<Self, EngineError> {
        Self::create(cfg, STREAM_DIR)
    }

    fn create(cfg: &MediaConfig, prefix: &str) -> Result<Self, EngineError> {
        let cache_root = ensure_cache_root(cfg)?;
        sweep_stale_stage_dirs(&cache_root);
        let held = staged_dir_bytes(&cache_root);
        if held > cfg.max_file_bytes.saturating_mul(HELD_SIZE_FILES) {
            return Err(EngineError::NotReady(format!(
                "earlier uploads still hold {held} bytes of staged copies"
            )));
        }
        let path = cache_root.join(stage_stem(prefix));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The source that names this directory's finished upload in later calls.
    pub(crate) fn stream_handle(&self, name: &str) -> String {
        let token = self.path.file_name().unwrap_or_default().to_string_lossy();
        format!("{STREAM_SCHEME}{token}/{name}")
    }

    /// Keeps the copies for a host that reads them after the call, even past an engine exit.
    pub(crate) fn linger(mut self) {
        let path = std::mem::take(&mut self.path);
        tokio::spawn(async move {
            tokio::time::sleep(HOST_READ_GRACE).await;
            let _ = fs::remove_dir_all(path);
        });
    }
}

/// The name a source goes by: one plain path component that fits a file system entry.
pub fn source_file_name(source: &str) -> Option<String> {
    if source.starts_with("base64://") {
        return None;
    }
    if let Some(handle) = source.strip_prefix(STREAM_SCHEME) {
        return plain_file_name(handle.split_once('/')?.1);
    }
    if !is_http_url(source) {
        return plain_file_name(&local_source_path(source).to_string_lossy());
    }
    let url = reqwest::Url::parse(source).ok()?;
    plain_file_name(&percent_decoded(url.path_segments()?.next_back()?))
}

pub(crate) fn plain_file_name(path: &str) -> Option<String> {
    let name = Path::new(path).file_name()?.to_string_lossy();
    (!name.contains('\0')).then(|| shortened_name(&name))
}

fn shortened_name(name: &str) -> String {
    if name.len() <= MAX_NAME_BYTES {
        return name.to_owned();
    }
    let suffix = name.rfind('.').map_or("", |dot| &name[dot..]);
    let suffix = if suffix.len() <= MAX_SUFFIX_BYTES {
        suffix
    } else {
        ""
    };
    let stem_end = name.floor_char_boundary(MAX_NAME_BYTES - suffix.len());
    format!("{}{suffix}", &name[..stem_end])
}

/// Decodes `%XX` escapes, keeping invalid ones as they are.
fn percent_decoded(text: &str) -> String {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, tail @ ..] = rest {
        let mut byte = [0u8];
        let digits = tail.get(..2).filter(|_| *first == b'%');
        if digits.is_some_and(|d| hex::decode_to_slice(d, &mut byte).is_ok()) {
            out.push(byte[0]);
            rest = &tail[2..];
        } else {
            out.push(*first);
            rest = tail;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

pub async fn stage_single_file(source: &str, ctx: MediaCtx<'_>) -> Result<StagedFile, EngineError> {
    stage_file_within(source, ctx, &mut StageBudget::per_request(ctx.cfg)).await
}

pub(crate) async fn stage_file_within(
    source: &str,
    ctx: MediaCtx<'_>,
    budget: &mut StageBudget,
) -> Result<StagedFile, EngineError> {
    let mut prepared = PreparedOutbound::default();
    let staged =
        stage_outbound_source(source, ctx, MediaKind::Image, budget, &mut prepared).await?;
    let temp_file = prepared.temp_files.pop();
    Ok(StagedFile {
        path: staged.path,
        name: staged.name,
        temp_file,
    })
}

impl PreparedOutbound {
    pub fn cleanup(self) {
        drop(self);
    }

    /// Returns how long to await host confirmation: the base plus upload time for staged media.
    pub fn send_wait(&self, base: Duration) -> Duration {
        let upload_ms = self.upload_bytes().saturating_mul(1000) / UPLOAD_BYTES_PER_SEC;
        base + Duration::from_millis(upload_ms)
    }

    fn upload_bytes(&self) -> u64 {
        let mut total = 0;
        for path in self.segments.iter().filter_map(staged_media_path) {
            total += fs::metadata(path).map_or(0, |m| m.len());
        }
        total
    }
}

pub fn duration_ms(wait: Duration) -> u64 {
    u64::try_from(wait.as_millis()).unwrap_or(u64::MAX)
}

fn staged_media_path(seg: &OutSegment) -> Option<&str> {
    match seg {
        OutSegment::Image { path_or_url, .. }
        | OutSegment::Record { path_or_url }
        | OutSegment::Video { path_or_url } => Some(path_or_url),
        OutSegment::File { path, .. } => Some(path),
        OutSegment::Text { .. }
        | OutSegment::At { .. }
        | OutSegment::Reply { .. }
        | OutSegment::Face { .. }
        | OutSegment::Json { .. }
        | OutSegment::MarketFace { .. }
        | OutSegment::Dice
        | OutSegment::Rps
        | OutSegment::Contact { .. } => None,
    }
}

impl Drop for PreparedOutbound {
    fn drop(&mut self) {
        for path in &self.temp_files {
            let _ = fs::remove_file(path);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Image,
    File,
    Record,
}

pub fn inspect_image_header(bytes: &[u8]) -> Option<ImageMeta> {
    parse_png(bytes)
        .or_else(|| parse_gif(bytes))
        .or_else(|| parse_jpeg(bytes))
        .or_else(|| parse_webp(bytes))
        .or_else(|| parse_bmp(bytes))
        .filter(|m| m.width > 0 && m.height > 0)
}

fn parse_png(bytes: &[u8]) -> Option<ImageMeta> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Some(ImageMeta {
        width,
        height,
        pic_type: 1001,
        ext: "png",
    })
}

fn parse_gif(bytes: &[u8]) -> Option<ImageMeta> {
    if bytes.len() < 10 || (&bytes[0..6] != b"GIF87a" && &bytes[0..6] != b"GIF89a") {
        return None;
    }
    let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
    let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
    Some(ImageMeta {
        width,
        height,
        pic_type: 2000,
        ext: "gif",
    })
}

fn is_jpeg_sof(marker: u8) -> bool {
    matches!(
        marker,
        0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
    )
}

fn parse_jpeg(bytes: &[u8]) -> Option<ImageMeta> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 1 < bytes.len() {
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > bytes.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            break;
        }
        if is_jpeg_sof(marker) && seg_len >= 7 {
            let height = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return Some(ImageMeta {
                width,
                height,
                pic_type: 1000,
                ext: "jpg",
            });
        }
        i += seg_len;
    }
    None
}

fn parse_webp(bytes: &[u8]) -> Option<ImageMeta> {
    if bytes.len() < 30 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let (width, height) = match &bytes[12..16] {
        b"VP8 " if bytes[23..26] == [0x9d, 0x01, 0x2a] => (
            (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF) as u32,
            (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF) as u32,
        ),
        b"VP8L" => {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            ((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1)
        }
        b"VP8X" => (
            u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]) + 1,
            u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]) + 1,
        ),
        _ => return None,
    };
    Some(ImageMeta {
        width,
        height,
        pic_type: 1002,
        ext: "webp",
    })
}

fn parse_bmp(bytes: &[u8]) -> Option<ImageMeta> {
    if bytes.len() < 26 || &bytes[0..2] != b"BM" {
        return None;
    }
    let width = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]).unsigned_abs();
    let height = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]).unsigned_abs();
    Some(ImageMeta {
        width,
        height,
        pic_type: 1005,
        ext: "bmp",
    })
}

/// Resolves outbound base64, HTTP(S), stored, file URI, or local media segments into staged files.
pub async fn prepare_outbound_segments(
    segments: &[OutSegment],
    ctx: MediaCtx<'_>,
) -> Result<PreparedOutbound, EngineError> {
    prepare_within(segments, ctx, &mut StageBudget::per_request(ctx.cfg)).await
}

pub(crate) async fn prepare_within(
    segments: &[OutSegment],
    ctx: MediaCtx<'_>,
    budget: &mut StageBudget,
) -> Result<PreparedOutbound, EngineError> {
    budget.take_files(segments.iter().filter_map(staged_media_path).count())?;
    let mut prepared = PreparedOutbound::default();
    for seg in segments {
        let next = prepare_single_segment(seg, ctx, budget, &mut prepared).await?;
        prepared.segments.push(next);
    }
    Ok(prepared)
}

async fn prepare_single_segment(
    seg: &OutSegment,
    ctx: MediaCtx<'_>,
    budget: &mut StageBudget,
    out: &mut PreparedOutbound,
) -> Result<OutSegment, EngineError> {
    match seg {
        OutSegment::Image {
            path_or_url,
            summary,
            sub_type,
        } => {
            let staged =
                stage_outbound_source(path_or_url, ctx, MediaKind::Image, budget, out).await?;
            Ok(OutSegment::Image {
                path_or_url: staged.path,
                summary: summary.clone(),
                sub_type: *sub_type,
            })
        }
        OutSegment::Video { path_or_url } => {
            let staged =
                stage_outbound_source(path_or_url, ctx, MediaKind::File, budget, out).await?;
            let path = staged.path;
            let stage_dir = ensure_cache_root(ctx.cfg)?;
            let meta = prepare_outbound_video(Path::new(&path), &stage_dir).await;
            if let Some(thumb) = &meta.thumb_path {
                out.temp_files.push(thumb.clone());
            }
            out.video_meta.insert(path.clone(), meta);
            Ok(OutSegment::Video { path_or_url: path })
        }
        OutSegment::Record { path_or_url } => prepare_record(path_or_url, ctx, budget, out).await,
        OutSegment::File { path, name } => {
            let staged = stage_outbound_source(path, ctx, MediaKind::File, budget, out).await?;
            Ok(OutSegment::File {
                path: staged.path,
                name: name.clone().or(staged.name),
            })
        }
        other => Ok(other.clone()),
    }
}

async fn prepare_record(
    path_or_url: &str,
    ctx: MediaCtx<'_>,
    budget: &mut StageBudget,
    out: &mut PreparedOutbound,
) -> Result<OutSegment, EngineError> {
    let staged = stage_outbound_source(path_or_url, ctx, MediaKind::Record, budget, out).await?;
    let stage_dir = ensure_cache_root(ctx.cfg)?;
    let final_path = prepare_outbound_audio(Path::new(&staged.path), &stage_dir).await?;
    let final_str = final_path.to_string_lossy().into_owned();
    if let Some(secs) = fs::read(&final_path)
        .ok()
        .as_deref()
        .and_then(silk_duration_secs)
    {
        out.record_secs.insert(final_str.clone(), secs);
    }
    if final_str != staged.path {
        out.temp_files.push(final_path);
    }
    Ok(OutSegment::Record {
        path_or_url: final_str,
    })
}

/// The private copy of a source and the name that source goes by.
struct StagedCopy {
    path: String,
    name: Option<String>,
}

async fn stage_outbound_source(
    source: &str,
    ctx: MediaCtx<'_>,
    kind: MediaKind,
    budget: &mut StageBudget,
    out: &mut PreparedOutbound,
) -> Result<StagedCopy, EngineError> {
    let cfg = ctx.cfg;
    if let Some(media) = fetch_named_media(ctx, source).await? {
        let upload = stored_upload(&media, cfg)?;
        let path = stage_local_copy(upload, cfg, kind, budget, out).await?;
        let name = plain_file_name(&media.file_name);
        return Ok(StagedCopy { path, name });
    }
    let path = if let Some(b64) = source.strip_prefix("base64://") {
        stage_base64(b64, cfg, kind, budget, out)?
    } else if is_http_url(source) {
        stage_http(source, cfg, kind, budget, out).await?
    } else {
        stage_local_copy(local_upload(source, cfg)?, cfg, kind, budget, out).await?
    };
    let name = source_file_name(source);
    Ok(StagedCopy { path, name })
}

fn is_http_url(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://")
}

/// A file a client may name, with the directory that confines it.
struct LocalUpload {
    path: PathBuf,
    root: PathBuf,
    ext: String,
}

fn local_upload(source: &str, cfg: &MediaConfig) -> Result<LocalUpload, EngineError> {
    if let Some(handle) = source.strip_prefix(STREAM_SCHEME) {
        return streamed_upload(handle, cfg);
    }
    let root = cfg
        .upload_dir
        .clone()
        .ok_or_else(|| EngineError::NotFound("outbound upload_dir is not configured".into()))?;
    let path = local_source_path(source);
    let ext = staged_extension(&path).to_owned();
    Ok(LocalUpload { path, root, ext })
}

/// Cached media has no type in its own name, so the copy takes it from the original one.
fn stored_upload(media: &MediaView, cfg: &MediaConfig) -> Result<LocalUpload, EngineError> {
    Ok(LocalUpload {
        path: PathBuf::from(&media.local_path),
        root: ensure_cache_root(cfg)?,
        ext: staged_extension(Path::new(&media.file_name)).to_owned(),
    })
}

fn streamed_upload(handle: &str, cfg: &MediaConfig) -> Result<LocalUpload, EngineError> {
    let missing = || EngineError::NotFound("streamed upload unknown or expired".into());
    let (token, name) = handle.split_once('/').ok_or_else(missing)?;
    let plain = token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !plain || stage_prefix(token) != Some(STREAM_DIR) {
        return Err(missing());
    }
    let root = ensure_cache_root(cfg)?.join(token);
    let path = root.join(STREAMED_FILE);
    if !path.is_file() {
        return Err(missing());
    }
    let ext = staged_extension(Path::new(name)).to_owned();
    Ok(LocalUpload { path, root, ext })
}

// The host reads the private copy, so later swaps in upload_dir cannot redirect it.
async fn stage_local_copy(
    upload: LocalUpload,
    cfg: &MediaConfig,
    kind: MediaKind,
    budget: &mut StageBudget,
    out: &mut PreparedOutbound,
) -> Result<String, EngineError> {
    let max_bytes = budget.next_file_cap();
    let src = open_confined_upload(&upload.path, &upload.root, max_bytes)?;
    let dest = next_stage_path(cfg, &upload.ext)?;
    out.temp_files.push(dest.clone());
    let copy_dest = dest.clone();
    let copy = move || stream_copy_and_hash(src, &copy_dest, max_bytes);
    let (size, _) = tokio::task::spawn_blocking(copy)
        .await
        .map_err(|e| EngineError::Storage(e.to_string()))??;
    budget.charge(size);
    let path_str = dest.to_string_lossy().into_owned();
    if kind == MediaKind::Image
        && let Some(meta) = sniff_file_image_header(&dest)
    {
        out.image_meta.insert(path_str.clone(), meta);
    }
    Ok(path_str)
}

fn staged_extension(path: &Path) -> &str {
    path.extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty() && e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("bin")
}

/// The local path a source names; only `file://` URIs carry percent-escapes.
pub(crate) fn local_source_path(source: &str) -> PathBuf {
    let Some(uri_path) = source.strip_prefix("file://") else {
        return PathBuf::from(source);
    };
    let path = uri_path.strip_prefix("localhost").unwrap_or(uri_path);
    PathBuf::from(percent_decoded(path))
}

fn stage_base64(
    encoded: &str,
    cfg: &MediaConfig,
    kind: MediaKind,
    budget: &mut StageBudget,
    out: &mut PreparedOutbound,
) -> Result<String, EngineError> {
    let max_bytes = budget.next_file_cap();
    let compact: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
    let est_bytes = (compact.len() as u64 / 4).saturating_mul(3);
    if est_bytes > max_bytes.saturating_add(3) {
        return Err(EngineError::MediaTooLarge(est_bytes));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&compact)
        .map_err(|e| EngineError::Decode(format!("invalid base64 media: {e}")))?;
    if bytes.len() as u64 > max_bytes {
        return Err(EngineError::MediaTooLarge(bytes.len() as u64));
    }
    let meta = if kind == MediaKind::Image {
        inspect_image_header(&bytes)
    } else {
        None
    };
    let ext = meta.map_or("bin", |m| m.ext);
    let dest = next_stage_path(cfg, ext)?;
    out.temp_files.push(dest.clone());
    fs::write(&dest, &bytes)?;
    budget.charge(bytes.len() as u64);
    let path_str = dest.to_string_lossy().into_owned();
    if let Some(m) = meta {
        out.image_meta.insert(path_str.clone(), m);
    }
    Ok(path_str)
}

/// Returns whether an IP address is globally routable (blocks loopback, private, CGNAT, link-local).
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    let is_cgnat = a == 100 && (b & 0xC0) == 64;
    let is_bench = a == 198 && (b & 0xFE) == 18;
    let is_ietf_protocol = a == 192 && b == 0 && c == 0;
    let is_6to4_relay = a == 192 && b == 88 && c == 99;
    !(v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_unspecified()
        || v4.is_multicast()
        || a == 0
        || is_cgnat
        || is_bench
        || is_ietf_protocol
        || is_6to4_relay
        || a >= 240)
}

fn is_public_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = embedded_ipv4(v6) {
        return is_public_ipv4(v4);
    }
    let s = v6.segments();
    let is_global_unicast = (s[0] & 0xe000) == 0x2000;
    let is_special_2001 = s[0] == 0x2001 && s[1] < 0x0200;
    let is_doc = (s[0] == 0x2001 && s[1] == 0x0db8) || (s[0] == 0x3fff && s[1] < 0x1000);
    let is_6to4 = s[0] == 0x2002;
    is_global_unicast && !is_special_2001 && !is_doc && !is_6to4
}

// Mapped, compatible and NAT64 addresses reach the embedded IPv4 host.
fn embedded_ipv4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = v6.segments();
    let low = Ipv4Addr::from((u32::from(s[6]) << 16) | u32::from(s[7]));
    match s {
        [0, 0, 0, 0, 0, 0xffff | 0, _, _] | [0x64, 0xff9b, 0, 0, 0, 0, _, _] => Some(low),
        _ => None,
    }
}

async fn resolve_public_url(
    raw: &str,
) -> Result<(reqwest::Url, String, Vec<SocketAddr>), EngineError> {
    let parsed =
        reqwest::Url::parse(raw).map_err(|_| EngineError::NotFound("invalid media url".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(EngineError::NotFound("unsupported media url scheme".into()));
    }
    let Some(host_raw) = parsed.host_str().filter(|h| !h.is_empty()) else {
        return Err(EngineError::NotFound("media url missing host".into()));
    };
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| EngineError::NotFound("media url missing port".into()))?;
    let host = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let addrs = resolve_checked_addrs(&host, port).await?;
    Ok((parsed, host, addrs))
}

async fn resolve_checked_addrs(host: &str, port: u16) -> Result<Vec<SocketAddr>, EngineError> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !is_public_ip(ip) {
            return Err(EngineError::NotFound(
                "media url resolves to non-public address".into(),
            ));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| EngineError::NotFound(format!("media host lookup failed: {e}")))?
        .collect();
    if addrs.is_empty() || addrs.iter().any(|addr| !is_public_ip(addr.ip())) {
        return Err(EngineError::NotFound(
            "media url resolves to non-public address".into(),
        ));
    }
    Ok(addrs)
}

async fn fetch_public_http(url: &str) -> Result<reqwest::Response, EngineError> {
    let mut current = url.to_string();
    for _ in 0..=MAX_HTTP_REDIRECTS {
        let (parsed, host, addrs) = resolve_public_url(&current).await?;
        // A proxy would re-resolve the host and bypass the pinned addresses.
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(HTTP_MEDIA_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(&host, &addrs)
            .build()
            .map_err(|e| EngineError::Io(std::io::Error::other(e.to_string())))?;
        let resp = client
            .get(parsed.clone())
            .send()
            .await
            .map_err(|e| EngineError::NotFound(format!("media download failed: {e}")))?;
        if !resp.status().is_redirection() {
            return Ok(resp);
        }
        current = next_redirect_url(&parsed, &resp)?;
    }
    Err(EngineError::NotFound("too many media redirects".into()))
}

fn next_redirect_url(base: &reqwest::Url, resp: &reqwest::Response) -> Result<String, EngineError> {
    let loc = resp
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| EngineError::NotFound("redirect missing location".into()))?;
    base.join(loc)
        .map(|u| u.to_string())
        .map_err(|_| EngineError::NotFound("invalid redirect location".into()))
}

async fn stage_http(
    url: &str,
    cfg: &MediaConfig,
    kind: MediaKind,
    budget: &mut StageBudget,
    out: &mut PreparedOutbound,
) -> Result<String, EngineError> {
    let max_bytes = budget.next_file_cap();
    let resp = fetch_public_http(url).await?;
    if !resp.status().is_success() {
        return Err(EngineError::NotFound(format!(
            "media download HTTP {}",
            resp.status()
        )));
    }
    if let Some(len) = resp.content_length()
        && len > max_bytes
    {
        return Err(EngineError::MediaTooLarge(len));
    }

    let tmp = next_stage_path(cfg, "part")?;
    out.temp_files.push(tmp.clone());
    budget.charge(write_http_stream(resp, &tmp, max_bytes).await?);
    finalize_http_stage(tmp, cfg, kind, out)
}

async fn write_http_stream(
    resp: reqwest::Response,
    dest: &Path,
    max_bytes: u64,
) -> Result<u64, EngineError> {
    let mut file = File::create(dest)?;
    let mut stream = resp.bytes_stream();
    let mut total = 0u64;
    while let Some(chunk) = stream.next().await {
        let data = chunk.map_err(|e| EngineError::NotFound(format!("media stream failed: {e}")))?;
        total = total.saturating_add(data.len() as u64);
        if total > max_bytes {
            return Err(EngineError::MediaTooLarge(total));
        }
        file.write_all(&data)?;
    }
    file.flush()?;
    Ok(total)
}

fn finalize_http_stage(
    tmp: PathBuf,
    cfg: &MediaConfig,
    kind: MediaKind,
    out: &mut PreparedOutbound,
) -> Result<String, EngineError> {
    let meta = if kind == MediaKind::Image {
        sniff_file_image_header(&tmp)
    } else {
        None
    };
    let final_path = match meta {
        Some(m) => {
            let renamed = next_stage_path(cfg, m.ext)?;
            fs::rename(&tmp, &renamed)?;
            out.temp_files.push(renamed.clone());
            renamed
        }
        None => tmp,
    };
    let path_str = final_path.to_string_lossy().into_owned();
    if let Some(m) = meta {
        out.image_meta.insert(path_str.clone(), m);
    }
    Ok(path_str)
}

pub(crate) fn sniff_file_image_header(path: &Path) -> Option<ImageMeta> {
    let mut file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(1024);
    (&mut file)
        .take(HEADER_SNIFF_BYTES as u64)
        .read_to_end(&mut buf)
        .ok()?;
    // Color profiles and previews can push a JPEG's size record past any fixed prefix.
    if inspect_image_header(&buf).is_none() && buf.starts_with(b"\xFF\xD8") {
        file.read_to_end(&mut buf).ok()?;
    }
    inspect_image_header(&buf)
}

fn next_stage_path(cfg: &MediaConfig, ext: &str) -> Result<PathBuf, EngineError> {
    let canon = ensure_cache_root(cfg)?;
    Ok(canon.join(format!("{}.{ext}", stage_stem("out"))))
}

/// A staging name that stays unique when a restarted engine reuses an earlier pid.
fn stage_stem(prefix: &str) -> String {
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{prefix}_{}_{nanos}_{seq}", std::process::id())
}

/// Removes staged entries older than [`HOST_READ_GRACE`], whose owner may have died early.
pub(crate) fn sweep_stale_stage_dirs(cache_root: &Path) {
    let Ok(entries) = fs::read_dir(cache_root) else {
        return;
    };
    for entry in entries.flatten() {
        if !is_stale_stage(&entry) {
            continue;
        }
        let path = entry.path();
        let _ = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
    }
}

fn is_stale_stage(entry: &fs::DirEntry) -> bool {
    let name = entry.file_name();
    if stage_prefix(&name.to_string_lossy()).is_none() {
        return false;
    }
    let modified = entry.metadata().and_then(|meta| meta.modified());
    let age = modified.ok().and_then(|t| t.elapsed().ok());
    age.is_some_and(|age| age >= HOST_READ_GRACE)
}

/// The staging prefix of a cache entry name, or `None` for the media of stored messages.
fn stage_prefix(name: &str) -> Option<&'static str> {
    let (prefix, _) = name.split_once('_')?;
    STAGE_PREFIXES.into_iter().find(|known| *known == prefix)
}

/// Skips loose copies, which end with the call that made them.
fn staged_dir_bytes(cache_root: &Path) -> u64 {
    let mut total = 0;
    let mut pending = vec![cache_root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if dir != cache_root {
                total += entry.metadata().map_or(0, |meta| meta.len());
            }
        }
    }
    total
}

// Paths outside the root and missing ones answer alike, so a client cannot probe for files.
pub(crate) fn open_confined_upload(
    path: &Path,
    allowed_root: &Path,
    max_bytes: u64,
) -> Result<File, EngineError> {
    let root_canon = fs::canonicalize(allowed_root)
        .map_err(|_| EngineError::NotFound("outbound upload directory unavailable".into()))?;
    let missing = || EngineError::NotFound("outbound media file not found".into());
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(SAFE_OPEN_FLAGS)
        .open(path)
        .map_err(|_| missing())?;
    let opened = file.metadata()?;
    let canon = fs::canonicalize(path).map_err(|_| missing())?;
    let resolved = fs::metadata(&canon).map_err(|_| missing())?;
    // The inode check rejects paths swapped between open and canonicalize.
    let same_file = opened.dev() == resolved.dev() && opened.ino() == resolved.ino();
    if !canon.starts_with(&root_canon) || !same_file || !opened_inside(&file, &root_canon) {
        return Err(missing());
    }
    check_upload_metadata(&opened, max_bytes)?;
    Ok(file)
}

// The kernel names where a handle really landed, even when path parts were swapped back.
pub(crate) fn opened_inside(file: &File, root: &Path) -> bool {
    handle_path(file)
        .is_none_or(|link| fs::read_link(link).is_ok_and(|real| real.starts_with(root)))
}

/// A path that reaches an open file through its handle, on platforms that have one.
#[cfg(target_os = "linux")]
pub(crate) fn handle_path(file: &File) -> Option<PathBuf> {
    use std::os::fd::AsRawFd;
    Some(PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd())))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn handle_path(_file: &File) -> Option<PathBuf> {
    None
}

fn check_upload_metadata(meta: &fs::Metadata, max_bytes: u64) -> Result<(), EngineError> {
    if !meta.file_type().is_file() {
        return Err(EngineError::NotFound(
            "outbound media must be a regular file".into(),
        ));
    }
    // A hard link could alias a file outside the upload root.
    if meta.nlink() != 1 {
        return Err(EngineError::NotFound(
            "outbound media must not be hard-linked".into(),
        ));
    }
    if meta.len() > max_bytes {
        return Err(EngineError::MediaTooLarge(meta.len()));
    }
    Ok(())
}

/// Fetches cached or on-demand media into a confined cache dir with atomic size-capped copy.
pub async fn fetch_media(
    store: &EngineStore,
    bridge: &BridgeHandle,
    cfg: &MediaConfig,
    msg: &MessageView,
    element_id: &str,
) -> Result<MediaView, EngineError> {
    let cache_root = ensure_cache_root(cfg)?;
    if let Some(cached) = store.media().get(msg.native_msg_id, element_id)?
        && is_confined_regular_file(Path::new(&cached.local_path), &cache_root)
    {
        return Ok(cached);
    }

    let (file_name, reported_size, existing_path) = find_media_meta(msg, element_id)?;
    if reported_size > cfg.max_file_bytes {
        return Err(EngineError::MediaTooLarge(reported_size));
    }

    let _slot = remote_fetch_slot(bridge).await?;
    let host_path = match existing_path {
        Some(p) if !bridge.remote_files() && is_regular_non_symlink(Path::new(&p)) => p,
        _ => download_via_bridge(store, bridge, msg, element_id).await?,
    };
    let stem = message_cache_stem(msg.native_msg_id, element_id);
    let (dest, actual_size, digest) =
        cache_host_file(bridge, cfg, &host_path, &cache_root.join(stem)).await?;

    let view = MediaView {
        native_msg_id: msg.native_msg_id,
        element_id: element_id.to_string(),
        file_name,
        local_path: dest.to_string_lossy().into_owned(),
        size: actual_size,
        sha256: Some(digest),
        md5: None,
    };
    store.media().save(&view)?;
    Ok(view)
}

/// Downloads a group file that no stored message carries.
pub(crate) async fn fetch_listed_file(
    bridge: &BridgeHandle,
    cfg: &MediaConfig,
    file_id: &str,
    listed: &ListedGroupFile,
) -> Result<MediaView, EngineError> {
    if listed.size > cfg.max_file_bytes {
        return Err(EngineError::MediaTooLarge(listed.size));
    }
    let cache_root = ensure_cache_root(cfg)?;
    sweep_stale_stage_dirs(&cache_root);
    let _slot = remote_fetch_slot(bridge).await?;
    let call = RpcCall::ServiceCall {
        service: "helper".into(),
        fn_name: "downloadGroupFile".into(),
        args: vec![json!(listed.group_id.to_string()), json!(listed.model_id)],
    };
    let host_path = downloaded_path(&bridge.call(call, GROUP_FILE_RPC_TIMEOUT).await?)?;
    let stem = format!("listed_{}", hex::encode(Sha256::digest(file_id)));
    let (dest, size, digest) =
        cache_host_file(bridge, cfg, &host_path, &cache_root.join(stem)).await?;
    Ok(MediaView {
        native_msg_id: LISTED_FILE_MSG_ID,
        element_id: file_id.to_owned(),
        file_name: listed.file_name.clone(),
        local_path: dest.to_string_lossy().into_owned(),
        size,
        sha256: Some(digest),
        md5: None,
    })
}

async fn remote_fetch_slot(
    bridge: &BridgeHandle,
) -> Result<Option<SemaphorePermit<'static>>, EngineError> {
    if !bridge.remote_files() {
        return Ok(None);
    }
    let slot = REMOTE_MEDIA_FETCHES
        .acquire()
        .await
        .map_err(|_| EngineError::NotReady("media fetch limiter closed".into()))?;
    Ok(Some(slot))
}

pub(crate) fn ensure_cache_root(cfg: &MediaConfig) -> Result<PathBuf, EngineError> {
    let root = cfg
        .cache_dir
        .as_deref()
        .ok_or_else(|| EngineError::NotReady("media cache_dir is not configured".into()))?;
    fs::create_dir_all(root)?;
    fs::set_permissions(root, Permissions::from_mode(0o700))?;
    let canon = fs::canonicalize(root)?;
    if is_inside_upload_dir(&canon, cfg) {
        return Err(EngineError::NotReady(
            "media cache_dir must lie outside upload_dir".into(),
        ));
    }
    Ok(canon)
}

// Lexical match: an attacker may have swapped parts of this path for symlinks.
fn is_inside_upload_dir(path: &Path, cfg: &MediaConfig) -> bool {
    let Some(upload) = cfg.upload_dir.as_deref() else {
        return false;
    };
    path.starts_with(upload) || fs::canonicalize(upload).is_ok_and(|canon| path.starts_with(canon))
}

fn is_regular_non_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
}

pub(crate) fn is_confined_regular_file(path: &Path, cache_root: &Path) -> bool {
    is_regular_non_symlink(path)
        && fs::canonicalize(path).is_ok_and(|canon| canon.starts_with(cache_root))
}

fn copy_and_hash_bounded(
    src: &Path,
    dest: &Path,
    max_bytes: u64,
) -> Result<(u64, String), EngineError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(SAFE_OPEN_FLAGS)
        .open(src)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(EngineError::NotFound(
            "media source is not a regular file".into(),
        ));
    }
    if meta.len() > max_bytes {
        return Err(EngineError::MediaTooLarge(meta.len()));
    }
    stream_copy_and_hash(file, dest, max_bytes)
}

fn message_cache_stem(native_msg_id: u64, element_id: &str) -> String {
    let safe_el: String = element_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{native_msg_id}_{safe_el}")
}

/// Copies a file the host wrote into the cache as `<entry>.bin`, never exposing a partial copy.
async fn cache_host_file(
    bridge: &BridgeHandle,
    cfg: &MediaConfig,
    host_path: &str,
    entry: &Path,
) -> Result<(PathBuf, u64, String), EngineError> {
    let tmp_path = entry.with_file_name(stage_stem(".tmp"));
    let copied = if bridge.remote_files() {
        pull_file(bridge, host_path, &tmp_path, cfg.max_file_bytes).await
    } else {
        copy_host_file(host_path, &tmp_path, cfg).await
    };
    let committed = copied.and_then(|(size, digest)| {
        let final_path = entry.with_extension("bin");
        fs::rename(&tmp_path, &final_path)?;
        Ok((final_path, size, digest))
    });
    if committed.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    committed
}

async fn copy_host_file(
    host_path: &str,
    dest: &Path,
    cfg: &MediaConfig,
) -> Result<(u64, String), EngineError> {
    let src = PathBuf::from(host_path);
    if is_inside_upload_dir(&src, cfg) {
        return Err(EngineError::NotFound(
            "media source lies in the writable upload_dir".into(),
        ));
    }
    let (dest, max_bytes) = (dest.to_path_buf(), cfg.max_file_bytes);
    tokio::task::spawn_blocking(move || copy_and_hash_bounded(&src, &dest, max_bytes))
        .await
        .map_err(|e| EngineError::Storage(e.to_string()))?
}

async fn pull_file(
    bridge: &BridgeHandle,
    remote: &str,
    dest: &Path,
    max_bytes: u64,
) -> Result<(u64, String), EngineError> {
    let mut out = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)
        .await?;
    let mut hasher = Sha256::new();
    let mut offset = 0u64;
    loop {
        let call = RpcCall::ReadFile {
            path: remote.to_string(),
            offset,
            length: RELAY_CHUNK_BYTES as u64,
        };
        let reply = bridge.call(call, RELAY_RPC_TIMEOUT).await?;
        let size = reply
            .get("size")
            .and_then(Value::as_u64)
            .ok_or_else(|| EngineError::Decode("read_file reply missing size".into()))?;
        if size > max_bytes {
            return Err(EngineError::MediaTooLarge(size));
        }
        if offset >= size {
            break;
        }
        let chunk = decode_chunk(&reply)?;
        if chunk.is_empty() {
            return Err(EngineError::NotFound("bridge file ended early".into()));
        }
        offset += chunk.len() as u64;
        if offset > size {
            return Err(EngineError::Decode("bridge file grew while reading".into()));
        }
        out.write_all(&chunk).await?;
        hasher.update(&chunk);
    }
    out.flush().await?;
    Ok((offset, hex::encode(hasher.finalize())))
}

fn decode_chunk(reply: &Value) -> Result<Vec<u8>, EngineError> {
    let data = reply
        .get("data")
        .and_then(Value::as_str)
        .unwrap_or_default();
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| EngineError::Decode(format!("invalid read_file chunk: {e}")))
}

/// Copies the files outbound elements name over to a bridge that keeps its own filesystem.
pub async fn relay_outbound_files(
    bridge: &BridgeHandle,
    elements: &mut [Value],
) -> Result<(), EngineError> {
    if !bridge.remote_files() {
        return Ok(());
    }
    for el in elements.iter_mut() {
        keep_local_file_name(el);
        for (element, field) in OUTBOUND_PATH_FIELDS {
            let Some(slot) = el.get_mut(element).and_then(|e| e.get_mut(field)) else {
                continue;
            };
            let Some(local) = slot.as_str().filter(|s| !s.is_empty()).map(str::to_string) else {
                continue;
            };
            *slot = Value::String(push_file(bridge, Path::new(&local)).await?);
        }
    }
    Ok(())
}

/// The path the host can open, after a copy when the bridge keeps its own filesystem.
pub async fn relay_staged_file(
    bridge: &BridgeHandle,
    staged: &StagedFile,
) -> Result<String, EngineError> {
    relay_file(bridge, Path::new(&staged.path)).await
}

pub(crate) async fn relay_file(bridge: &BridgeHandle, path: &Path) -> Result<String, EngineError> {
    if !bridge.remote_files() {
        return Ok(path.to_string_lossy().into_owned());
    }
    push_file(bridge, path).await
}

// The bridge-side copy gets a generated name, so an unnamed file keeps its local one.
fn keep_local_file_name(el: &mut Value) {
    let Some(file) = el.get_mut("fileElement") else {
        return;
    };
    let named = file
        .get("fileName")
        .and_then(Value::as_str)
        .is_some_and(|n| !n.is_empty());
    let local = file
        .get("filePath")
        .and_then(Value::as_str)
        .and_then(|p| Path::new(p).file_name())
        .map(|n| n.to_string_lossy().into_owned());
    if let (false, Some(name)) = (named, local) {
        file["fileName"] = Value::String(name);
    }
}

async fn push_file(bridge: &BridgeHandle, local: &Path) -> Result<String, EngineError> {
    let ext = staged_extension(local).to_string();
    let mut file = tokio::fs::File::open(local).await?;
    let mut remote = String::new();
    let mut offset = 0u64;
    loop {
        let mut chunk = Vec::with_capacity(RELAY_CHUNK_BYTES);
        (&mut file)
            .take(RELAY_CHUNK_BYTES as u64)
            .read_to_end(&mut chunk)
            .await?;
        let call = RpcCall::WriteFile {
            path: remote,
            ext: ext.clone(),
            offset,
            data: base64::engine::general_purpose::STANDARD.encode(&chunk),
        };
        let reply = bridge.call(call, RELAY_RPC_TIMEOUT).await?;
        remote = reply
            .get("path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| EngineError::Decode("write_file reply missing path".into()))?
            .to_string();
        offset += chunk.len() as u64;
        if chunk.len() < RELAY_CHUNK_BYTES {
            return Ok(remote);
        }
    }
}

pub(crate) fn stream_copy_and_hash(
    src_file: File,
    tmp_path: &Path,
    max_bytes: u64,
) -> Result<(u64, String), EngineError> {
    let mut reader = BufReader::new(src_file.take(max_bytes.saturating_add(1)));
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(tmp_path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; HASH_CHUNK_BYTES];
    let mut total = 0u64;

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > max_bytes {
            return Err(EngineError::MediaTooLarge(total));
        }
        out.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
    }
    out.flush()?;
    Ok((total, hex::encode(hasher.finalize())))
}

fn find_media_meta(
    msg: &MessageView,
    element_id: &str,
) -> Result<(String, u64, Option<String>), EngineError> {
    for seg in &msg.segments {
        match seg {
            MessageSegment::Image {
                element_id: id,
                file_name,
                path,
                size,
                ..
            }
            | MessageSegment::File {
                element_id: id,
                file_name,
                path,
                size,
                ..
            }
            | MessageSegment::Record {
                element_id: id,
                file_name,
                path,
                size,
                ..
            }
            | MessageSegment::Video {
                element_id: id,
                file_name,
                path,
                size,
                ..
            } if id == element_id => {
                return Ok((file_name.clone(), *size, path.clone()));
            }
            _ => {}
        }
    }
    Err(EngineError::NotFound(format!("media element {element_id}")))
}

async fn download_via_bridge(
    store: &EngineStore,
    bridge: &BridgeHandle,
    msg: &MessageView,
    element_id: &str,
) -> Result<String, EngineError> {
    let peer = message_peer(store, bridge, msg)
        .await
        .ok_or_else(|| EngineError::NotReady("message peer unresolved".into()))?;
    let peer = peer_json(&peer);
    let params = json!({
        "fileModelId": "0",
        "downSourceType": 0,
        "downloadSourceType": 0,
        "triggerType": 1,
        "msgId": msg.native_msg_id.to_string(),
        "chatType": peer["chatType"],
        "peerUid": peer["peerUid"],
        "elementId": element_id,
        "thumbSize": 0,
        "downloadType": 1,
        "filePath": ""
    });
    let reply = bridge
        .call(RpcCall::DownloadRichMedia { params }, MEDIA_RPC_TIMEOUT)
        .await?;
    downloaded_path(&reply)
}

fn downloaded_path(reply: &Value) -> Result<String, EngineError> {
    let path = reply
        .get("filePath")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| EngineError::NotFound("downloaded filePath missing".into()))?;
    Ok(path.to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use bridge::{BridgeEvent, BridgeFrame, BridgeServer, RpcReply};
    use control::ConversationId;
    use futures_util::future::join_all;
    use tokio::io::AsyncBufReadExt;
    use tokio::net::UnixStream;
    use tokio::task::JoinHandle;

    use super::*;

    static MEDIA_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_path(label: &str, ext: &str) -> PathBuf {
        let n = MEDIA_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "cym_media_{label}_{}_{n}.{ext}",
            std::process::id()
        ))
    }

    pub(crate) fn split_dirs(label: &str) -> (PathBuf, MediaConfig) {
        let base = temp_path(label, "dir");
        fs::create_dir_all(base.join("cache")).expect("mkdir cache");
        fs::create_dir_all(base.join("upload")).expect("mkdir upload");
        let cfg = MediaConfig {
            max_file_bytes: 1024,
            cache_dir: Some(base.join("cache")),
            upload_dir: Some(base.join("upload")),
        };
        (base, cfg)
    }

    /// An empty store and a host nobody answers for, enough to stage paths, URLs and inline data.
    pub(crate) struct IdleHost {
        store: EngineStore,
        bridge: BridgeHandle,
    }

    impl IdleHost {
        pub(crate) fn new() -> Self {
            let (db, sock) = (temp_path("idle", "redb"), temp_path("idle", "sock"));
            let store = EngineStore::open(&db).expect("open store");
            let (_server, bridge, _events) = BridgeServer::bind(&sock).expect("bind");
            let _ = fs::remove_file(&db);
            let _ = fs::remove_file(&sock);
            Self { store, bridge }
        }

        pub(crate) fn ctx<'a>(&'a self, cfg: &'a MediaConfig) -> MediaCtx<'a> {
            MediaCtx::new(&self.store, &self.bridge, cfg)
        }
    }

    fn file_message(path: Option<String>, size: u64) -> MessageView {
        MessageView {
            onebot_id: 1,
            native_msg_id: 77,
            conversation: ConversationId::Group { group_id: 1 },
            peer_name: String::new(),
            sender_uin: Some(100),
            sender_uid: "u1".into(),
            sender_name: "A".into(),
            sender_card: None,
            sender_role: None,
            msg_seq: None,
            temp_group_id: None,
            msg_time_ms: 1_700_000_000_000,
            segments: vec![MessageSegment::File {
                element_id: "e1".into(),
                file_name: "big.bin".into(),
                path,
                md5: None,
                size,
                file_id: None,
            }],
            recalled: false,
        }
    }

    #[tokio::test]
    async fn short_circuits_oversized_media_and_blocks_outside_outbound_paths() {
        let db = temp_path("size", "redb");
        let sock = temp_path("size", "sock");
        let (base, cfg) = split_dirs("size");
        let store = EngineStore::open(&db).expect("open store");
        let (_server, handle, _events) = BridgeServer::bind(&sock).expect("bind");

        let outside = vec![OutSegment::File {
            path: "/etc/hosts".into(),
            name: None,
        }];
        let ctx = MediaCtx::new(&store, &handle, &cfg);
        let refused = prepare_outbound_segments(&outside, ctx).await;
        assert!(matches!(refused, Err(EngineError::NotFound(_))));

        let err = fetch_media(&store, &handle, &cfg, &file_message(None, 2048), "e1")
            .await
            .expect_err("oversized media must fail closed");
        assert!(matches!(err, EngineError::MediaTooLarge(2048)));

        let in_upload = base.join("upload").join("sent.bin");
        fs::write(&in_upload, b"x").expect("write");
        let msg = file_message(Some(in_upload.to_string_lossy().into_owned()), 1);
        let err = fetch_media(&store, &handle, &cfg, &msg, "e1")
            .await
            .expect_err("upload_dir sources must be refused");
        assert!(matches!(err, EngineError::NotFound(_)));
        let _ = fs::remove_file(&db);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn stages_private_copy_of_uploads_and_rejects_aliases() {
        let (base, cfg) = split_dirs("alias");
        let host = IdleHost::new();
        let upload = base.join("upload");
        let original = upload.join("report.txt");
        fs::write(&original, b"hello").expect("write");
        let prepared = prepare_outbound_segments(
            &[OutSegment::File {
                path: original.to_string_lossy().into_owned(),
                name: None,
            }],
            host.ctx(&cfg),
        )
        .await
        .expect("prepare");
        let OutSegment::File { path, name } = &prepared.segments[0] else {
            panic!("expected file");
        };
        let cache = fs::canonicalize(base.join("cache")).expect("canon");
        assert!(Path::new(path).starts_with(&cache));
        assert_eq!(name.as_deref(), Some("report.txt"));
        fs::write(&original, b"swapped").expect("rewrite");
        assert_eq!(fs::read(path).expect("read staged"), b"hello");

        let secret = base.join("secret.txt");
        fs::write(&secret, b"secret").expect("write secret");
        std::os::unix::fs::symlink(&secret, upload.join("link.txt")).expect("symlink");
        std::os::unix::fs::symlink(&base, upload.join("dirlink")).expect("dir symlink");
        fs::hard_link(&secret, upload.join("hard.txt")).expect("hard link");
        for name in ["link.txt", "dirlink/secret.txt", "hard.txt"] {
            let seg = OutSegment::File {
                path: upload.join(name).to_string_lossy().into_owned(),
                name: None,
            };
            let res = prepare_outbound_segments(&[seg], host.ctx(&cfg)).await;
            assert!(matches!(res, Err(EngineError::NotFound(_))), "{name}");
        }
        prepared.cleanup();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn refuses_cache_dir_inside_upload_dir() {
        let (base, mut cfg) = split_dirs("nested");
        cfg.cache_dir = Some(base.join("upload").join("cache"));
        assert!(matches!(
            ensure_cache_root(&cfg),
            Err(EngineError::NotReady(_))
        ));
        let _ = fs::remove_dir_all(&base);
    }

    pub(crate) fn age_entry(path: &Path, by: Duration) {
        let past = std::time::SystemTime::now() - by;
        File::open(path)
            .expect("open")
            .set_modified(past)
            .expect("age");
    }

    #[test]
    fn stale_staged_entries_are_swept_when_the_next_dir_is_made() {
        let (base, cfg) = split_dirs("sweep");
        let cache = base.join("cache");
        for name in ["dir_old", "dir_fresh", "keep_old"] {
            fs::create_dir(cache.join(name)).expect("mkdir");
        }
        for name in ["out_old.png", "out_fresh.png", "77_old.bin"] {
            fs::write(cache.join(name), b"x").expect("write");
        }
        for name in ["dir_old", "keep_old", "out_old.png", "77_old.bin"] {
            age_entry(&cache.join(name), HOST_READ_GRACE * 2);
        }
        let made = StageDir::for_transfer(&cfg).expect("stage dir");
        assert!(made.path().is_dir());
        let expected = [
            ("dir_old", false),
            ("dir_fresh", true),
            ("keep_old", true),
            ("out_old.png", false),
            ("out_fresh.png", true),
            ("77_old.bin", true),
        ];
        for (name, kept) in expected {
            assert_eq!(cache.join(name).exists(), kept, "{name}");
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn lingering_copies_bound_what_may_still_be_staged() {
        let (base, cfg) = split_dirs("held");
        let first = StageDir::for_transfer(&cfg).expect("first");
        let kept = File::create(first.path().join("kept.bin")).expect("create");
        kept.set_len(50 * 1024).expect("grow");
        assert!(matches!(
            StageDir::for_transfer(&cfg),
            Err(EngineError::NotReady(_))
        ));
        drop(first);
        assert!(StageDir::for_transfer(&cfg).is_ok());
        let _ = fs::remove_dir_all(&base);
    }

    fn file_segment(path: impl Into<String>) -> OutSegment {
        OutSegment::File {
            path: path.into(),
            name: None,
        }
    }

    #[tokio::test]
    async fn one_request_shares_a_size_and_count_budget() {
        let (base, cfg) = split_dirs("budget");
        let host = IdleHost::new();
        let source = base.join("upload").join("part.bin");
        fs::write(&source, [7u8; 1000]).expect("write");
        let source = source.to_string_lossy().into_owned();
        let ten = vec![file_segment(source.as_str()); 10];

        let mut budget = StageBudget::per_request(&cfg);
        let staged = prepare_within(&ten, host.ctx(&cfg), &mut budget)
            .await
            .expect("10000 of 10240 bytes");
        let over = prepare_within(&ten[..1], host.ctx(&cfg), &mut budget).await;
        assert!(matches!(over, Err(EngineError::MediaTooLarge(1000))));
        drop(staged);

        let crowd = vec![file_segment(source); 1001];
        let refused = prepare_outbound_segments(&crowd, host.ctx(&cfg)).await;
        assert!(matches!(refused, Err(EngineError::TooManyFiles(1000))));
        let cached = fs::read_dir(base.join("cache")).expect("cache").count();
        assert_eq!(cached, 0);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn paths_outside_the_root_answer_like_missing_ones() {
        let (base, cfg) = split_dirs("probe");
        let host = IdleHost::new();
        let hidden = base.join("hidden.bin");
        fs::write(&hidden, [0u8; 2000]).expect("write");
        let mut answers = Vec::new();
        for path in [hidden.clone(), base.clone(), base.join("absent.bin")] {
            let seg = file_segment(path.to_string_lossy());
            let refused = prepare_outbound_segments(&[seg], host.ctx(&cfg)).await;
            answers.push(refused.err().map(|e| e.to_string()));
        }
        assert!(answers[0].is_some());
        assert_eq!(answers[0], answers[2]);
        assert_eq!(answers[1], answers[2]);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn only_file_uris_are_percent_decoded() {
        let (base, cfg) = split_dirs("escape");
        let upload = base.join("upload");
        fs::write(upload.join("a b.txt"), b"spaced").expect("write");
        fs::write(upload.join("a%20b.txt"), b"literal").expect("write");
        let segments = [
            file_segment(format!("file://{}/a%20b.txt", upload.display())),
            file_segment(format!("{}/a%20b.txt", upload.display())),
        ];
        let host = IdleHost::new();
        let prepared = prepare_outbound_segments(&segments, host.ctx(&cfg))
            .await
            .expect("prepare");
        let staged: Vec<_> = prepared
            .segments
            .iter()
            .map(|segment| match segment {
                OutSegment::File { path, name } => (name.as_deref(), fs::read(path).expect("read")),
                other => panic!("expected file: {other:?}"),
            })
            .collect();
        let expected = [
            (Some("a b.txt"), b"spaced".to_vec()),
            (Some("a%20b.txt"), b"literal".to_vec()),
        ];
        assert_eq!(staged, expected);
        drop(prepared);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn source_names_become_one_plain_component() {
        let cases = [
            ("/up/report.pdf", Some("report.pdf")),
            ("file:///up/a%20b.txt", Some("a b.txt")),
            ("https://h/x/%E6%8A%A5%E5%91%8A.pdf?t=1#f", Some("报告.pdf")),
            ("https://h/x/..%2F..%2Fpasswd", Some("passwd")),
            ("https://h/x/100%.txt", Some("100%.txt")),
            ("https://h/x/%2E%2E", None),
            ("https://h/x/..", None),
            ("https://h/", None),
            ("stream://stream_1/a%20b.zip", Some("a%20b.zip")),
            ("base64://AAAA", None),
        ];
        for (source, expected) in cases {
            assert_eq!(source_file_name(source).as_deref(), expected, "{source}");
        }
        let long = source_file_name(&format!("/up/{}.pdf", "报".repeat(100))).expect("name");
        assert_eq!(long, format!("{}.pdf", "报".repeat(83)));
    }

    #[test]
    fn jpeg_sizes_behind_large_profiles_are_found() {
        let mut jpeg: Vec<u8> = vec![0xFF, 0xD8];
        for _ in 0..2 {
            jpeg.extend_from_slice(&[0xFF, 0xE2, 0xC3, 0x50]);
            jpeg.resize(jpeg.len() + 0xC350 - 2, 0);
        }
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0, 11, 8, 1, 0x2C, 1, 0x90, 1, 1, 0x11, 0]);
        let path = temp_path("profile", "jpg");
        fs::write(&path, &jpeg).expect("write");
        let meta = sniff_file_image_header(&path).expect("size");
        assert_eq!((meta.width, meta.height), (400, 300));
        let _ = fs::remove_file(&path);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn handles_landing_outside_the_upload_root_are_caught() {
        let (base, cfg) = split_dirs("landing");
        let upload = fs::canonicalize(cfg.upload_dir.clone().expect("upload")).expect("canon");
        fs::write(upload.join("in.txt"), b"in").expect("write");
        fs::write(base.join("secret.txt"), b"secret").expect("write");
        std::os::unix::fs::symlink(&base, upload.join("alias")).expect("ln");
        let inside = File::open(upload.join("in.txt")).expect("open");
        let through_link = File::open(upload.join("alias/secret.txt")).expect("open");
        assert!(opened_inside(&inside, &upload));
        assert!(!opened_inside(&through_link, &upload));
        let _ = fs::remove_dir_all(&base);
    }

    fn sample_png_base64(width: u32, height: u32) -> String {
        let mut png = vec![0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
        png.extend_from_slice(&[0, 0, 0, 13, b'I', b'H', b'D', b'R']);
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        format!(
            "base64://{}",
            base64::engine::general_purpose::STANDARD.encode(&png)
        )
    }

    #[tokio::test]
    async fn prepares_base64_and_file_uri_and_cleans_up_temp_files() {
        let (stage, cfg) = split_dirs("stage");
        let local_gif = stage.join("upload").join("anim.gif");
        fs::write(&local_gif, b"GIF89a\x08\x00\x04\x00").expect("write gif");
        let segs = vec![
            OutSegment::Image {
                path_or_url: sample_png_base64(16, 24),
                summary: None,
                sub_type: None,
            },
            OutSegment::Image {
                path_or_url: format!("file://{}", local_gif.display()),
                summary: None,
                sub_type: None,
            },
        ];
        let host = IdleHost::new();
        let prepared = prepare_outbound_segments(&segs, host.ctx(&cfg))
            .await
            .expect("prepare");
        let OutSegment::Image {
            path_or_url: p0, ..
        } = &prepared.segments[0]
        else {
            panic!("expected image");
        };
        let OutSegment::Image {
            path_or_url: p1, ..
        } = &prepared.segments[1]
        else {
            panic!("expected image");
        };
        let p0_path = PathBuf::from(p0);
        assert!(p0_path.exists());
        assert_eq!(prepared.image_meta.get(p0).map(|m| m.pic_type), Some(1001));
        assert_eq!(prepared.image_meta.get(p1).map(|m| m.pic_type), Some(2000));
        let p1_path = PathBuf::from(p1);
        let cache = fs::canonicalize(stage.join("cache")).expect("canon");
        assert!(p1_path.starts_with(&cache));
        prepared.cleanup();
        assert!(!p0_path.exists());
        assert!(!p1_path.exists());
        assert!(local_gif.exists());
        let _ = fs::remove_dir_all(&stage);
    }

    #[tokio::test]
    async fn rejects_oversized_base64_before_decoding() {
        let cfg = MediaConfig {
            max_file_bytes: 1024,
            cache_dir: None,
            upload_dir: None,
        };
        let huge = format!("base64://{}", "A".repeat(2048));
        let err = prepare_outbound_segments(
            &[OutSegment::Image {
                path_or_url: huge,
                summary: None,
                sub_type: None,
            }],
            IdleHost::new().ctx(&cfg),
        )
        .await;
        assert!(matches!(err, Err(EngineError::MediaTooLarge(_))));
    }

    #[test]
    fn public_ip_guard_blocks_internal_ranges() {
        assert!(!is_public_ip("127.0.0.1".parse().expect("ip")));
        assert!(!is_public_ip("10.0.0.1".parse().expect("ip")));
        assert!(!is_public_ip("172.16.5.4".parse().expect("ip")));
        assert!(!is_public_ip("192.168.1.1".parse().expect("ip")));
        assert!(!is_public_ip("169.254.169.254".parse().expect("ip")));
        assert!(!is_public_ip("100.64.0.1".parse().expect("ip")));
        assert!(!is_public_ip("::1".parse().expect("ip")));
        assert!(!is_public_ip("fc00::1".parse().expect("ip")));
        assert!(!is_public_ip("fe80::1".parse().expect("ip")));
        assert!(!is_public_ip("::ffff:127.0.0.1".parse().expect("ip")));
        assert!(is_public_ip("8.8.8.8".parse().expect("ip")));
        assert!(is_public_ip("2606:4700:4700::1111".parse().expect("ip")));
    }

    #[test]
    fn public_ip_guard_blocks_ipv6_tunnels_and_embedded_ipv4() {
        for blocked in [
            "64:ff9b::7f00:1",
            "64:ff9b::a0a:1",
            "64:ff9b:1::a0a:1",
            "::127.0.0.1",
            "::",
            "2002:7f00:1::1",
            "2001::1",
            "2001:2::1",
            "fec0::1",
            "ff02::1",
            "3fff::1",
            "192.0.0.170",
        ] {
            assert!(!is_public_ip(blocked.parse().expect("ip")), "{blocked}");
        }
        assert!(is_public_ip("64:ff9b::808:808".parse().expect("ip")));
        assert!(is_public_ip("2400:3200::1".parse().expect("ip")));
    }

    #[tokio::test]
    async fn blocks_ssrf_urls_and_requires_explicit_upload_dir() {
        let stage = temp_path("ssrf", "dir");
        fs::create_dir_all(&stage).expect("mkdir");
        let cached = stage.join("secret.bin");
        fs::write(&cached, b"secret").expect("write");

        let cfg = MediaConfig {
            max_file_bytes: 1024,
            cache_dir: Some(stage.clone()),
            upload_dir: None,
        };
        let host = IdleHost::new();
        let local = prepare_outbound_segments(
            &[OutSegment::File {
                path: cached.to_string_lossy().into_owned(),
                name: None,
            }],
            host.ctx(&cfg),
        )
        .await;
        assert!(matches!(local, Err(EngineError::NotFound(_))));

        for url in [
            "http://127.0.0.1:1/x",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:127.0.0.1]:80/x",
        ] {
            let res = prepare_outbound_segments(
                &[OutSegment::Image {
                    path_or_url: url.into(),
                    summary: None,
                    sub_type: None,
                }],
                host.ctx(&cfg),
            )
            .await;
            assert!(matches!(res, Err(EngineError::NotFound(_))));
        }
        let _ = fs::remove_dir_all(&stage);
    }

    pub(crate) type RemoteFiles = Arc<Mutex<HashMap<String, Vec<u8>>>>;

    const REMOTE_READ_CAP: usize = 100;

    type HostSocket = (
        tokio::net::unix::OwnedReadHalf,
        tokio::net::unix::OwnedWriteHalf,
    );

    async fn connect_fake_host(label: &str) -> (BridgeHandle, JoinHandle<()>, HostSocket) {
        let (handle, server_task, socket) = connect_local_host(label).await;
        (handle.with_remote_files(), server_task, socket)
    }

    async fn connect_local_host(label: &str) -> (BridgeHandle, JoinHandle<()>, HostSocket) {
        let sock = temp_path(label, "sock");
        let (server, handle, mut events) = BridgeServer::bind(&sock).expect("bind");
        let server_task = tokio::spawn(async move {
            let _ = server.run().await;
        });
        let client = UnixStream::connect(&sock).await.expect("connect");
        let (r, mut w) = client.into_split();
        let hello = serde_json::to_string(&BridgeFrame::Event(BridgeEvent::Hello { protocol: 1 }))
            .expect("json");
        w.write_all(format!("{hello}\n").as_bytes())
            .await
            .expect("hello");
        let _ = events.recv().await;
        (handle, server_task, (r, w))
    }

    pub(crate) async fn remote_bridge(
        label: &str,
        files: RemoteFiles,
    ) -> (BridgeHandle, Vec<JoinHandle<()>>) {
        let (handle, server_task, (r, w)) = connect_fake_host(label).await;
        let host_task = tokio::spawn(serve_remote_files(r, w, files));
        (handle, vec![server_task, host_task])
    }

    pub(crate) type CallLog = Arc<Mutex<Vec<(String, Vec<Value>)>>>;

    pub(crate) type HostScript = fn(&str, &[Value]) -> Value;

    /// Fake host answering service calls from `answer` and logging each `(fn_name, args)`.
    pub(crate) async fn scripted_bridge(
        label: &str,
        answer: HostScript,
    ) -> (BridgeHandle, CallLog, Vec<JoinHandle<()>>) {
        let (handle, server_task, (r, w)) = connect_fake_host(label).await;
        let log = CallLog::default();
        let host_task = tokio::spawn(serve_scripted(r, w, Arc::clone(&log), answer));
        (handle, log, vec![server_task, host_task])
    }

    /// Like [`scripted_bridge`], for a host that opens the engine's own staged paths.
    pub(crate) async fn local_scripted_bridge(
        label: &str,
        answer: HostScript,
    ) -> (BridgeHandle, CallLog, Vec<JoinHandle<()>>) {
        let (handle, server_task, (r, w)) = connect_local_host(label).await;
        let log = CallLog::default();
        let host_task = tokio::spawn(serve_scripted(r, w, Arc::clone(&log), answer));
        (handle, log, vec![server_task, host_task])
    }

    async fn serve_scripted(
        r: tokio::net::unix::OwnedReadHalf,
        w: tokio::net::unix::OwnedWriteHalf,
        log: CallLog,
        answer: HostScript,
    ) {
        serve_calls(r, w, move |call| match call {
            RpcCall::ServiceCall { fn_name, args, .. } => {
                let data = answer(&fn_name, &args);
                log.lock().expect("log").push((fn_name, args));
                RpcReply::Ok { data }
            }
            other => RpcReply::Err {
                message: format!("unscripted call {other:?}"),
            },
        })
        .await;
    }

    pub(crate) type ReplyScript = fn(&str, &[Value]) -> RpcReply;

    /// Fake host answering each service call with the whole reply `answer` picks, failures included.
    pub(crate) async fn reply_bridge(
        label: &str,
        answer: ReplyScript,
    ) -> (BridgeHandle, Vec<JoinHandle<()>>) {
        let (handle, server_task, (r, w)) = connect_fake_host(label).await;
        let host_task = tokio::spawn(serve_calls(r, w, move |call| match call {
            RpcCall::ServiceCall { fn_name, args, .. } => answer(&fn_name, &args),
            other => RpcReply::Err {
                message: format!("unscripted call {other:?}"),
            },
        }));
        (handle, vec![server_task, host_task])
    }

    pub(crate) type RpcLog = Arc<Mutex<Vec<RpcCall>>>;

    pub(crate) type RpcScript = fn(&RpcCall) -> Value;

    /// Fake host answering every bridge RPC from `answer` and logging each call.
    pub(crate) async fn rpc_bridge(
        label: &str,
        answer: RpcScript,
    ) -> (BridgeHandle, RpcLog, Vec<JoinHandle<()>>) {
        let (handle, server_task, (r, w)) = connect_fake_host(label).await;
        let log = RpcLog::default();
        let calls = Arc::clone(&log);
        let host_task = tokio::spawn(serve_calls(r, w, move |call| {
            let data = answer(&call);
            calls.lock().expect("log").push(call);
            RpcReply::Ok { data }
        }));
        (handle, log, vec![server_task, host_task])
    }

    async fn serve_calls(
        r: tokio::net::unix::OwnedReadHalf,
        mut w: tokio::net::unix::OwnedWriteHalf,
        mut reply_to: impl FnMut(RpcCall) -> RpcReply,
    ) {
        let mut reader = tokio::io::BufReader::new(r);
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let frame: BridgeFrame = serde_json::from_str(line.trim()).expect("frame");
            line.clear();
            let BridgeFrame::Call { id, call } = frame else {
                continue;
            };
            let reply = reply_to(call);
            let out = serde_json::to_string(&BridgeFrame::Reply { id, reply }).expect("json");
            w.write_all(format!("{out}\n").as_bytes())
                .await
                .expect("reply");
        }
    }

    // Holds every call for a while before failing it, recording the most calls ever pending at once.
    async fn serve_slow_failures(socket: HostSocket, peak: Arc<AtomicUsize>) {
        let (r, mut w) = socket;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let writer = tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                let _ = w.write_all(line.as_bytes()).await;
            }
        });
        let pending = Arc::new(AtomicUsize::new(0));
        let mut reader = tokio::io::BufReader::new(r);
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let frame: BridgeFrame = serde_json::from_str(line.trim()).expect("frame");
            line.clear();
            let BridgeFrame::Call { id, .. } = frame else {
                continue;
            };
            peak.fetch_max(pending.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            let (tx, pending) = (tx.clone(), Arc::clone(&pending));
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                pending.fetch_sub(1, Ordering::SeqCst);
                let reply = RpcReply::Err {
                    message: "host offline".into(),
                };
                let out = serde_json::to_string(&BridgeFrame::Reply { id, reply }).expect("json");
                let _ = tx.send(format!("{out}\n"));
            });
        }
        writer.abort();
    }

    async fn serve_remote_files(
        r: tokio::net::unix::OwnedReadHalf,
        mut w: tokio::net::unix::OwnedWriteHalf,
        files: RemoteFiles,
    ) {
        let mut reader = tokio::io::BufReader::new(r);
        let mut line = String::new();
        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
            let frame: BridgeFrame = serde_json::from_str(line.trim()).expect("frame");
            line.clear();
            let BridgeFrame::Call { id, call } = frame else {
                continue;
            };
            let reply = remote_reply(call, &files);
            let out = serde_json::to_string(&BridgeFrame::Reply { id, reply }).expect("json");
            w.write_all(format!("{out}\n").as_bytes())
                .await
                .expect("reply");
        }
    }

    fn remote_reply(call: RpcCall, files: &RemoteFiles) -> RpcReply {
        let mut files = files.lock().expect("files");
        match call {
            RpcCall::WriteFile {
                path,
                ext,
                offset,
                data,
            } => remote_write(&mut files, path, &ext, offset, &data),
            RpcCall::ReadFile {
                path,
                offset,
                length,
            } => remote_read(&files, &path, offset, length),
            RpcCall::DownloadRichMedia { params } => {
                assert_eq!(params["msgId"], "77");
                RpcReply::Ok {
                    data: json!({ "filePath": "/device/qq/77.bin" }),
                }
            }
            RpcCall::ServiceCall { args, .. } => remote_service(&files, args),
            other => RpcReply::Err {
                message: format!("unexpected {other:?}"),
            },
        }
    }

    // The host can only open paths it holds, so an engine-side path in the arguments fails the call.
    fn remote_service(files: &HashMap<String, Vec<u8>>, args: Vec<Value>) -> RpcReply {
        let foreign = args
            .iter()
            .filter_map(Value::as_str)
            .find(|a| a.starts_with('/') && !files.contains_key(*a));
        match foreign {
            Some(path) => RpcReply::Err {
                message: format!("host cannot open {path}"),
            },
            None => RpcReply::Ok {
                data: json!({ "args": args }),
            },
        }
    }

    fn remote_write(
        files: &mut HashMap<String, Vec<u8>>,
        path: String,
        ext: &str,
        offset: u64,
        data: &str,
    ) -> RpcReply {
        let path = if path.is_empty() {
            format!("/device/up/{}.{ext}", files.len())
        } else {
            path
        };
        let body = files.entry(path.clone()).or_default();
        if body.len() as u64 != offset {
            return RpcReply::Err {
                message: "offset".into(),
            };
        }
        let chunk = base64::engine::general_purpose::STANDARD
            .decode(data)
            .expect("b64");
        body.extend_from_slice(&chunk);
        RpcReply::Ok {
            data: json!({ "path": path }),
        }
    }

    fn remote_read(
        files: &HashMap<String, Vec<u8>>,
        path: &str,
        offset: u64,
        length: u64,
    ) -> RpcReply {
        let Some(body) = files.get(path) else {
            return RpcReply::Err {
                message: "missing".into(),
            };
        };
        let start = usize::try_from(offset).expect("offset");
        let len = usize::try_from(length)
            .expect("length")
            .min(REMOTE_READ_CAP);
        let end = (start + len).min(body.len());
        let data = base64::engine::general_purpose::STANDARD.encode(&body[start..end]);
        RpcReply::Ok {
            data: json!({ "data": data, "size": body.len() }),
        }
    }

    #[tokio::test]
    async fn relays_each_outbound_file_in_chunks() {
        let files = RemoteFiles::default();
        let (bridge, tasks) = remote_bridge("relay", Arc::clone(&files)).await;
        let local = temp_path("relay_src", "png");
        let body: Vec<u8> = (0..RELAY_CHUNK_BYTES + 300)
            .map(|i| (i % 251) as u8)
            .collect();
        fs::write(&local, &body).expect("write");
        let local_str = local.to_string_lossy().into_owned();
        let mut elements = vec![
            json!({ "elementType": 2, "picElement": { "sourcePath": local_str } }),
            json!({ "elementType": 3, "fileElement": { "filePath": local_str, "fileName": "" } }),
            json!({ "elementType": 5, "videoElement": { "filePath": "", "thumbPath": "" } }),
        ];

        relay_outbound_files(&bridge, &mut elements)
            .await
            .expect("relay");

        assert_eq!(elements[0]["picElement"]["sourcePath"], "/device/up/0.png");
        assert_eq!(elements[1]["fileElement"]["filePath"], "/device/up/1.png");
        let local_name = local.file_name().expect("name").to_string_lossy();
        assert_eq!(elements[1]["fileElement"]["fileName"], local_name.as_ref());
        assert_eq!(elements[2]["videoElement"]["thumbPath"], "");
        let files = files.lock().expect("files");
        assert_eq!(files.len(), 2);
        assert!(files.values().all(|f| *f == body));
        tasks.iter().for_each(JoinHandle::abort);
        let _ = fs::remove_file(&local);
    }

    #[tokio::test]
    async fn local_bridges_keep_engine_paths() {
        let sock = temp_path("norelay", "sock");
        let (_server, handle, _events) = BridgeServer::bind(&sock).expect("bind");
        let mut elements = vec![json!({ "picElement": { "sourcePath": "/var/x.png" } })];
        relay_outbound_files(&handle, &mut elements)
            .await
            .expect("no-op");
        assert_eq!(elements[0]["picElement"]["sourcePath"], "/var/x.png");
    }

    #[tokio::test]
    async fn pulls_remote_downloads_into_the_cache() {
        let db = temp_path("pull", "redb");
        let (base, cfg) = split_dirs("pull");
        let store = EngineStore::open(&db).expect("open store");
        let body: Vec<u8> = (0..(REMOTE_READ_CAP * 3 + 7))
            .map(|i| (i % 13) as u8)
            .collect();
        let files = RemoteFiles::default();
        files
            .lock()
            .expect("files")
            .insert("/device/qq/77.bin".into(), body.clone());
        let (bridge, tasks) = remote_bridge("pull_host", files).await;
        let msg = file_message(Some("/etc/hosts".into()), body.len() as u64);

        let view = fetch_media(&store, &bridge, &cfg, &msg, "e1")
            .await
            .expect("fetch");

        assert_eq!(fs::read(&view.local_path).expect("cached"), body);
        assert_eq!(view.size, body.len() as u64);
        assert_eq!(
            view.sha256.as_deref(),
            Some(hex::encode(Sha256::digest(&body)).as_str())
        );
        tasks.iter().for_each(JoinHandle::abort);
        let _ = fs::remove_file(&db);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn refuses_oversized_remote_downloads_without_leftovers() {
        let db = temp_path("pullbig", "redb");
        let (base, cfg) = split_dirs("pullbig");
        let store = EngineStore::open(&db).expect("open store");
        let files = RemoteFiles::default();
        files
            .lock()
            .expect("files")
            .insert("/device/qq/77.bin".into(), vec![1; 2000]);
        let (bridge, tasks) = remote_bridge("pullbig_host", files).await;

        let err = fetch_media(&store, &bridge, &cfg, &file_message(None, 10), "e1")
            .await
            .expect_err("larger than max_file_bytes");

        assert!(matches!(err, EngineError::MediaTooLarge(2000)));
        let cache = fs::read_dir(base.join("cache")).expect("cache").count();
        assert_eq!(cache, 0);
        tasks.iter().for_each(JoinHandle::abort);
        let _ = fs::remove_file(&db);
        let _ = fs::remove_dir_all(&base);
    }

    fn device_file(call: &RpcCall) -> Value {
        match call {
            RpcCall::UinToUid { .. } => json!({ "20002": "u_b" }),
            RpcCall::ReadFile { .. } => json!({ "data": "SGVsbG8=", "size": 5 }),
            _ => json!({ "filePath": "/device/got.bin" }),
        }
    }

    #[tokio::test]
    async fn temp_chat_media_is_requested_from_its_temp_session() {
        let db = temp_path("temp", "redb");
        let (base, cfg) = split_dirs("temp");
        let store = EngineStore::open(&db).expect("open store");
        let (bridge, log, tasks) = rpc_bridge("temp_host", device_file).await;
        let msg = MessageView {
            conversation: ConversationId::Private { uin: 20002 },
            temp_group_id: Some(700),
            ..file_message(None, 5)
        };

        fetch_media(&store, &bridge, &cfg, &msg, "e1")
            .await
            .expect("fetch");

        let calls = log.lock().expect("log").clone();
        let params = calls.iter().find_map(|call| match call {
            RpcCall::DownloadRichMedia { params } => Some(params),
            _ => None,
        });
        let params = params.expect("download");
        assert_eq!(params["chatType"], 100);
        assert_eq!(params["peerUid"], "u_b");
        tasks.iter().for_each(JoinHandle::abort);
        let _ = fs::remove_file(&db);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn listed_group_files_download_by_model_id() {
        let (base, cfg) = split_dirs("listed");
        let (bridge, log, tasks) = rpc_bridge("listed_host", device_file).await;
        let stale = base.join("cache").join("listed_old.txt");
        fs::write(&stale, b"x").expect("write");
        age_entry(&stale, HOST_READ_GRACE * 2);
        let listed = ListedGroupFile {
            group_id: 700,
            model_id: "42".into(),
            file_name: "plan.txt".into(),
            size: 5,
        };

        let view = fetch_listed_file(&bridge, &cfg, "/f-1", &listed)
            .await
            .expect("fetch");

        assert!(!stale.exists());
        assert_eq!(fs::read(&view.local_path).expect("read"), b"Hello");
        assert_eq!(view.file_name, "plan.txt");
        assert_eq!(view.element_id, "/f-1");
        let calls = log.lock().expect("log").clone();
        let RpcCall::ServiceCall { fn_name, args, .. } = &calls[0] else {
            panic!("expected a helper call");
        };
        assert_eq!(fn_name, "downloadGroupFile");
        assert_eq!(args, &[json!("700"), json!("42")]);
        let oversized = ListedGroupFile {
            size: 5000,
            ..listed
        };
        let refused = fetch_listed_file(&bridge, &cfg, "/f-1", &oversized).await;
        assert!(matches!(refused, Err(EngineError::MediaTooLarge(5000))));
        tasks.iter().for_each(JoinHandle::abort);
        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn caps_concurrent_remote_downloads() {
        let db = temp_path("pullcap", "redb");
        let (base, cfg) = split_dirs("pullcap");
        let store = EngineStore::open(&db).expect("open store");
        let (bridge, server_task, socket) = connect_fake_host("pullcap_host").await;
        let peak = Arc::new(AtomicUsize::new(0));
        let host_task = tokio::spawn(serve_slow_failures(socket, Arc::clone(&peak)));
        let msg = file_message(None, 10);

        let fetches = (0..12).map(|_| fetch_media(&store, &bridge, &cfg, &msg, "e1"));
        let results = join_all(fetches).await;

        assert!(results.iter().all(Result::is_err));
        let peak = peak.load(Ordering::SeqCst);
        assert!((2..=8).contains(&peak), "peak pending downloads {peak}");
        server_task.abort();
        host_task.abort();
        let _ = fs::remove_file(&db);
        let _ = fs::remove_dir_all(&base);
    }
}
