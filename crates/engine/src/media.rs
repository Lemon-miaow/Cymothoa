use std::collections::HashMap;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use bridge::{BridgeHandle, ChatType, RpcCall};
use control::{ConversationId, MediaConfig, MediaView, MessageSegment, MessageView, OutSegment};
use futures_util::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::EngineError;
use crate::identity::resolve_uin_to_uid;
use crate::silk::silk_duration_secs;
use crate::store::EngineStore;
use crate::transcode::{VideoMeta, prepare_outbound_audio, prepare_outbound_video};

const MEDIA_RPC_TIMEOUT: Duration = Duration::from_secs(30);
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
/// Extra engine-side wait so the bridge's own timeout message arrives first.
pub const BRIDGE_REPLY_MARGIN: Duration = Duration::from_secs(3);

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);
/// Each remote fetch holds one bridge worker while the host downloads, so a few must stay free for other calls.
static REMOTE_MEDIA_FETCHES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

// Nonblocking keeps a planted FIFO from hanging the open.
const SAFE_OPEN_FLAGS: i32 = libc::O_NOFOLLOW | libc::O_NONBLOCK;

/// Parsed image header dimensions and host picType code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageMeta {
    pub width: u32,
    pub height: u32,
    pub pic_type: u32,
    pub ext: &'static str,
}

/// Outbound segments rewritten to staged local files, with automatic temp-file cleanup.
pub struct PreparedOutbound {
    pub segments: Vec<OutSegment>,
    pub image_meta: HashMap<String, ImageMeta>,
    pub video_meta: HashMap<String, VideoMeta>,
    pub record_secs: HashMap<String, u32>,
    temp_files: Vec<PathBuf>,
}

/// Single staged file (local confined path, base64, or HTTP download) with automatic cleanup.
pub struct StagedFile {
    pub path: String,
    temp_file: Option<PathBuf>,
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if let Some(p) = &self.temp_file {
            let _ = fs::remove_file(p);
        }
    }
}

/// Stages a single media/file argument for extended RPCs (OCR, avatar, notice image).
pub async fn stage_single_file(source: &str, cfg: &MediaConfig) -> Result<StagedFile, EngineError> {
    let mut prepared = PreparedOutbound {
        segments: Vec::new(),
        image_meta: HashMap::new(),
        video_meta: HashMap::new(),
        record_secs: HashMap::new(),
        temp_files: Vec::new(),
    };
    let path = stage_outbound_source(source, cfg, MediaKind::Image, &mut prepared).await?;
    let temp_file = prepared.temp_files.pop();
    Ok(StagedFile { path, temp_file })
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

/// Converts a wait into the millisecond count the bridge expects.
pub fn duration_ms(wait: Duration) -> u64 {
    u64::try_from(wait.as_millis()).unwrap_or(u64::MAX)
}

fn staged_media_path(seg: &OutSegment) -> Option<&str> {
    match seg {
        OutSegment::Image { path_or_url, .. }
        | OutSegment::Record { path_or_url }
        | OutSegment::Video { path_or_url } => Some(path_or_url),
        OutSegment::File { path, .. } => Some(path),
        _ => None,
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

/// Inspects image magic bytes and dimensions without full decoding.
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

/// Resolves outbound base64, HTTP(S), file URI, or local media segments into staged files.
pub async fn prepare_outbound_segments(
    segments: &[OutSegment],
    cfg: &MediaConfig,
) -> Result<PreparedOutbound, EngineError> {
    let mut prepared = PreparedOutbound {
        segments: Vec::with_capacity(segments.len()),
        image_meta: HashMap::new(),
        video_meta: HashMap::new(),
        record_secs: HashMap::new(),
        temp_files: Vec::new(),
    };
    for seg in segments {
        let next = prepare_single_segment(seg, cfg, &mut prepared).await?;
        prepared.segments.push(next);
    }
    Ok(prepared)
}

async fn prepare_single_segment(
    seg: &OutSegment,
    cfg: &MediaConfig,
    out: &mut PreparedOutbound,
) -> Result<OutSegment, EngineError> {
    match seg {
        OutSegment::Image {
            path_or_url,
            summary,
            sub_type,
        } => {
            let path = stage_outbound_source(path_or_url, cfg, MediaKind::Image, out).await?;
            Ok(OutSegment::Image {
                path_or_url: path,
                summary: summary.clone(),
                sub_type: *sub_type,
            })
        }
        OutSegment::Video { path_or_url } => {
            let path = stage_outbound_source(path_or_url, cfg, MediaKind::File, out).await?;
            let stage_dir = ensure_cache_root(cfg)?;
            let meta = prepare_outbound_video(Path::new(&path), &stage_dir).await;
            if let Some(thumb) = &meta.thumb_path {
                out.temp_files.push(thumb.clone());
            }
            out.video_meta.insert(path.clone(), meta);
            Ok(OutSegment::Video { path_or_url: path })
        }
        OutSegment::Record { path_or_url } => prepare_record(path_or_url, cfg, out).await,
        OutSegment::File { path, name } => {
            let staged = stage_outbound_source(path, cfg, MediaKind::File, out).await?;
            Ok(OutSegment::File {
                path: staged,
                name: name.clone().or_else(|| local_file_name(path)),
            })
        }
        other => Ok(other.clone()),
    }
}

async fn prepare_record(
    path_or_url: &str,
    cfg: &MediaConfig,
    out: &mut PreparedOutbound,
) -> Result<OutSegment, EngineError> {
    let staged = stage_outbound_source(path_or_url, cfg, MediaKind::Record, out).await?;
    let stage_dir = ensure_cache_root(cfg)?;
    let final_path = prepare_outbound_audio(Path::new(&staged), &stage_dir).await?;
    let final_str = final_path.to_string_lossy().into_owned();
    if let Some(secs) = fs::read(&final_path)
        .ok()
        .as_deref()
        .and_then(silk_duration_secs)
    {
        out.record_secs.insert(final_str.clone(), secs);
    }
    if final_str != staged {
        out.temp_files.push(final_path);
    }
    Ok(OutSegment::Record {
        path_or_url: final_str,
    })
}

async fn stage_outbound_source(
    source: &str,
    cfg: &MediaConfig,
    kind: MediaKind,
    out: &mut PreparedOutbound,
) -> Result<String, EngineError> {
    if let Some(b64) = source.strip_prefix("base64://") {
        return stage_base64(b64, cfg, kind, out);
    }
    if source.starts_with("http://") || source.starts_with("https://") {
        return stage_http(source, cfg, kind, out).await;
    }
    stage_local_copy(Path::new(strip_file_uri(source)), cfg, kind, out).await
}

// The host reads the private copy, so later swaps in upload_dir cannot redirect it.
async fn stage_local_copy(
    local: &Path,
    cfg: &MediaConfig,
    kind: MediaKind,
    out: &mut PreparedOutbound,
) -> Result<String, EngineError> {
    let allowed_root = outbound_allowed_root(cfg)
        .ok_or_else(|| EngineError::NotFound("outbound upload_dir is not configured".into()))?;
    let src = open_confined_upload(local, &allowed_root, cfg.max_file_bytes)?;
    let dest = next_stage_path(cfg, staged_extension(local))?;
    out.temp_files.push(dest.clone());
    let copy_dest = dest.clone();
    let max_bytes = cfg.max_file_bytes;
    tokio::task::spawn_blocking(move || stream_copy_and_hash(src, &copy_dest, max_bytes))
        .await
        .map_err(|e| EngineError::Storage(e.to_string()))??;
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

fn local_file_name(source: &str) -> Option<String> {
    let is_remote = source.starts_with("base64://")
        || source.starts_with("http://")
        || source.starts_with("https://");
    if is_remote {
        return None;
    }
    Path::new(strip_file_uri(source))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
}

fn strip_file_uri(source: &str) -> &str {
    if let Some(rest) = source.strip_prefix("file://localhost") {
        return rest;
    }
    source.strip_prefix("file://").unwrap_or(source)
}

fn stage_base64(
    encoded: &str,
    cfg: &MediaConfig,
    kind: MediaKind,
    out: &mut PreparedOutbound,
) -> Result<String, EngineError> {
    let compact: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
    let est_bytes = (compact.len() as u64 / 4).saturating_mul(3);
    if est_bytes > cfg.max_file_bytes.saturating_add(3) {
        return Err(EngineError::MediaTooLarge(est_bytes));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&compact)
        .map_err(|e| EngineError::Decode(format!("invalid base64 media: {e}")))?;
    if bytes.len() as u64 > cfg.max_file_bytes {
        return Err(EngineError::MediaTooLarge(bytes.len() as u64));
    }
    let meta = if kind == MediaKind::Image {
        inspect_image_header(&bytes)
    } else {
        None
    };
    let ext = meta.map_or("bin", |m| m.ext);
    let dest = next_stage_path(cfg, ext)?;
    fs::write(&dest, &bytes)?;
    out.temp_files.push(dest.clone());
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
    out: &mut PreparedOutbound,
) -> Result<String, EngineError> {
    let resp = fetch_public_http(url).await?;
    if !resp.status().is_success() {
        return Err(EngineError::NotFound(format!(
            "media download HTTP {}",
            resp.status()
        )));
    }
    if let Some(len) = resp.content_length()
        && len > cfg.max_file_bytes
    {
        return Err(EngineError::MediaTooLarge(len));
    }

    let tmp = next_stage_path(cfg, "part")?;
    let write_res = write_http_stream(resp, &tmp, cfg.max_file_bytes).await;
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    finalize_http_stage(tmp, cfg, kind, out)
}

async fn write_http_stream(
    resp: reqwest::Response,
    dest: &Path,
    max_bytes: u64,
) -> Result<(), EngineError> {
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
    Ok(())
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
            renamed
        }
        None => tmp,
    };
    out.temp_files.push(final_path.clone());
    let path_str = final_path.to_string_lossy().into_owned();
    if let Some(m) = meta {
        out.image_meta.insert(path_str.clone(), m);
    }
    Ok(path_str)
}

fn sniff_file_image_header(path: &Path) -> Option<ImageMeta> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(1024);
    file.take(HEADER_SNIFF_BYTES as u64)
        .read_to_end(&mut buf)
        .ok()?;
    inspect_image_header(&buf)
}

fn outbound_allowed_root(cfg: &MediaConfig) -> Option<PathBuf> {
    cfg.upload_dir.clone()
}

fn next_stage_path(cfg: &MediaConfig, ext: &str) -> Result<PathBuf, EngineError> {
    let canon = ensure_cache_root(cfg)?;
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(canon.join(format!("out_{}_{seq}.{ext}", std::process::id())))
}

/// Validates outbound file/image/record paths against the configured upload directory.
pub fn validate_outbound_segments(
    segments: &[OutSegment],
    cfg: &MediaConfig,
) -> Result<(), EngineError> {
    for seg in segments {
        let path_str = match seg {
            OutSegment::Image { path_or_url, .. }
            | OutSegment::Record { path_or_url }
            | OutSegment::Video { path_or_url } => path_or_url,
            OutSegment::File { path, .. } => path,
            OutSegment::Text { .. }
            | OutSegment::At { .. }
            | OutSegment::Reply { .. }
            | OutSegment::Face { .. }
            | OutSegment::Json { .. }
            | OutSegment::MarketFace { .. } => continue,
        };
        if path_str.starts_with("base64://")
            || path_str.starts_with("http://")
            || path_str.starts_with("https://")
        {
            continue;
        }
        let allowed_root = outbound_allowed_root(cfg)
            .ok_or_else(|| EngineError::NotFound("outbound upload_dir is not configured".into()))?;
        let local = strip_file_uri(path_str);
        open_confined_upload(Path::new(local), &allowed_root, cfg.max_file_bytes)?;
    }
    Ok(())
}

// The inode check rejects paths swapped between open and canonicalize.
fn open_confined_upload(
    path: &Path,
    allowed_root: &Path,
    max_bytes: u64,
) -> Result<File, EngineError> {
    let root_canon = fs::canonicalize(allowed_root)
        .map_err(|_| EngineError::NotFound("outbound upload directory unavailable".into()))?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(SAFE_OPEN_FLAGS)
        .open(path)
        .map_err(|_| EngineError::NotFound("outbound media file not found".into()))?;
    let opened = file.metadata()?;
    check_upload_metadata(&opened, max_bytes)?;
    let canon = fs::canonicalize(path)?;
    let resolved = fs::metadata(&canon)?;
    let same_file = opened.dev() == resolved.dev() && opened.ino() == resolved.ino();
    if !canon.starts_with(&root_canon) || !same_file {
        return Err(EngineError::NotFound(
            "outbound media path outside upload root".into(),
        ));
    }
    Ok(file)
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

    let (dest, actual_size, digest) = if bridge.remote_files() {
        pull_remote_media(store, bridge, msg, element_id, &cache_root, cfg).await?
    } else {
        copy_local_media(
            store,
            bridge,
            msg,
            element_id,
            cache_root,
            cfg,
            existing_path,
        )
        .await?
    };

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
    cache_root: &Path,
    native_msg_id: u64,
    element_id: &str,
    max_bytes: u64,
) -> Result<(PathBuf, u64, String), EngineError> {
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

    let (tmp_path, final_path) = cache_entry_paths(cache_root, native_msg_id, element_id);
    let copy_res = stream_copy_and_hash(file, &tmp_path, max_bytes);
    commit_cache_entry(copy_res, &tmp_path, &final_path)
}

fn cache_entry_paths(
    cache_root: &Path,
    native_msg_id: u64,
    element_id: &str,
) -> (PathBuf, PathBuf) {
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
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = cache_root.join(format!(".tmp_{native_msg_id}_{safe_el}_{seq}"));
    let final_path = cache_root.join(format!("{native_msg_id}_{safe_el}.bin"));
    (tmp_path, final_path)
}

fn commit_cache_entry(
    written: Result<(u64, String), EngineError>,
    tmp_path: &Path,
    final_path: &Path,
) -> Result<(PathBuf, u64, String), EngineError> {
    let (size, digest) = match written {
        Ok(pair) => pair,
        Err(err) => {
            let _ = fs::remove_file(tmp_path);
            return Err(err);
        }
    };
    fs::rename(tmp_path, final_path)?;
    Ok((fs::canonicalize(final_path)?, size, digest))
}

async fn copy_local_media(
    store: &EngineStore,
    bridge: &BridgeHandle,
    msg: &MessageView,
    element_id: &str,
    cache_root: PathBuf,
    cfg: &MediaConfig,
    existing_path: Option<String>,
) -> Result<(PathBuf, u64, String), EngineError> {
    let source_path = match existing_path {
        Some(p) if is_regular_non_symlink(Path::new(&p)) => p,
        _ => download_via_bridge(store, bridge, msg, element_id).await?,
    };
    if is_inside_upload_dir(Path::new(&source_path), cfg) {
        return Err(EngineError::NotFound(
            "media source lies in the writable upload_dir".into(),
        ));
    }
    let src = PathBuf::from(source_path);
    let max_bytes = cfg.max_file_bytes;
    let msg_id = msg.native_msg_id;
    let el_owned = element_id.to_string();
    tokio::task::spawn_blocking(move || {
        copy_and_hash_bounded(&src, &cache_root, msg_id, &el_owned, max_bytes)
    })
    .await
    .map_err(|e| EngineError::Storage(e.to_string()))?
}

async fn pull_remote_media(
    store: &EngineStore,
    bridge: &BridgeHandle,
    msg: &MessageView,
    element_id: &str,
    cache_root: &Path,
    cfg: &MediaConfig,
) -> Result<(PathBuf, u64, String), EngineError> {
    let _slot = REMOTE_MEDIA_FETCHES
        .acquire()
        .await
        .map_err(|_| EngineError::NotReady("media fetch limiter closed".into()))?;
    let remote = download_via_bridge(store, bridge, msg, element_id).await?;
    let (tmp_path, final_path) = cache_entry_paths(cache_root, msg.native_msg_id, element_id);
    let pulled = pull_file(bridge, &remote, &tmp_path, cfg.max_file_bytes).await;
    commit_cache_entry(pulled, &tmp_path, &final_path)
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

/// Returns the path the host can open for a staged file, copying it over when the bridge keeps its own filesystem.
pub async fn relay_staged_file(
    bridge: &BridgeHandle,
    staged: &StagedFile,
) -> Result<String, EngineError> {
    if !bridge.remote_files() {
        return Ok(staged.path.clone());
    }
    push_file(bridge, Path::new(&staged.path)).await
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

fn stream_copy_and_hash(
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
    let peer_uid = match msg.conversation {
        ConversationId::Group { group_id } => group_id.to_string(),
        ConversationId::Private { uin } => resolve_uin_to_uid(store, bridge, uin)
            .await
            .ok_or_else(|| EngineError::NotReady("private peer uid unresolved".into()))?,
    };
    let params = json!({
        "fileModelId": "0",
        "downSourceType": 0,
        "downloadSourceType": 0,
        "triggerType": 1,
        "msgId": msg.native_msg_id.to_string(),
        "chatType": match msg.conversation.chat_type() {
            ChatType::C2c => 1,
            ChatType::Group => 2,
            ChatType::Temp => 100,
        },
        "peerUid": peer_uid,
        "elementId": element_id,
        "thumbSize": 0,
        "downloadType": 1,
        "filePath": ""
    });
    let reply = bridge
        .call(RpcCall::DownloadRichMedia { params }, MEDIA_RPC_TIMEOUT)
        .await?;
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
        assert!(validate_outbound_segments(&outside, &cfg).is_err());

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
        let upload = base.join("upload");
        let original = upload.join("report.txt");
        fs::write(&original, b"hello").expect("write");
        let prepared = prepare_outbound_segments(
            &[OutSegment::File {
                path: original.to_string_lossy().into_owned(),
                name: None,
            }],
            &cfg,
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
            let res = prepare_outbound_segments(&[seg], &cfg).await;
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
        let prepared = prepare_outbound_segments(&segs, &cfg)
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
            &cfg,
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
        let local_err = validate_outbound_segments(
            &[OutSegment::File {
                path: cached.to_string_lossy().into_owned(),
                name: None,
            }],
            &cfg,
        )
        .expect_err("must reject local path without upload_dir");
        assert!(matches!(local_err, EngineError::NotFound(_)));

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
                &cfg,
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
        (handle.with_remote_files(), server_task, (r, w))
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
