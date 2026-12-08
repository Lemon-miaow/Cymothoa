use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::process::Command;

use crate::error::EngineError;
use crate::media::inspect_image_header;
use crate::silk::SilkMode;

static TRANSCODE_SEQ: AtomicU64 = AtomicU64::new(1);
const MP4_PROBE_LIMIT: usize = 2 * 1024 * 1024;
const TRANSCODE_TIMEOUT: Duration = Duration::from_secs(30);
// Demuxers behind the magic checks; ID3 tags can otherwise smuggle playlist demuxers.
const AUDIO_DEMUXERS: &str = "mp3,wav,ogg,flac,mov,matroska";
const VIDEO_DEMUXERS: &str = "mov,matroska,avi,flv,mpegts";
// Video elements carry a thumbnail even when ffmpeg is absent.
const DEFAULT_VIDEO_THUMB: &[u8] = include_bytes!("../assets/video_thumb.jpg");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioKind {
    Silk,
    Amr,
    Other,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoMeta {
    pub duration_sec: u32,
    pub width: u32,
    pub height: u32,
    pub thumb_path: Option<PathBuf>,
}

/// Inspects audio header magic bytes to determine if SILK/AMR passthrough applies.
pub fn detect_audio_kind(bytes: &[u8]) -> AudioKind {
    if bytes.starts_with(b"#!SILK_V3") || bytes.starts_with(b"\x02#!SILK_V3") {
        return AudioKind::Silk;
    }
    if bytes.starts_with(b"#!AMR\n") || bytes.starts_with(b"#!AMR-WB\n") {
        return AudioKind::Amr;
    }
    AudioKind::Other
}

/// Verifies common audio container magic headers before passing files to ffmpeg.
pub fn is_supported_audio_container(head: &[u8]) -> bool {
    let mp3 = head.starts_with(b"ID3")
        || (head.len() >= 2 && head[0] == 0xFF && (head[1] & 0xE0) == 0xE0);
    let wav = head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE";
    let ogg = head.starts_with(b"OggS");
    let flac = head.starts_with(b"fLaC");
    let mp4 = head.len() >= 8 && &head[4..8] == b"ftyp";
    let mkv = head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]);
    mp3 || wav || ogg || flac || mp4 || mkv
}

/// Verifies common video container magic headers before passing files to ffmpeg.
pub fn is_supported_video_container(head: &[u8]) -> bool {
    let mp4 = head.len() >= 8 && &head[4..8] == b"ftyp";
    let mkv = head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]);
    let avi = head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"AVI ";
    let flv = head.starts_with(b"FLV\x01");
    let ts = head.len() >= 189 && head[0] == 0x47 && head[188] == 0x47;
    mp4 || mkv || avi || flv || ts
}

fn temp_pair(prefix: &str, out_ext: &str, out_dir: &Path) -> (PathBuf, PathBuf) {
    let seq = TRANSCODE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let pcm_path = out_dir.join(format!("{prefix}_{pid}_{seq}.pcm"));
    let out_path = out_dir.join(format!("{prefix}_{pid}_{seq}.{out_ext}"));
    (pcm_path, out_path)
}

async fn run_silk_tool(mode: SilkMode, input: &Path, output: &Path) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let args = [
        OsString::from("silk"),
        OsString::from(mode.as_arg()),
        input.as_os_str().to_os_string(),
        output.as_os_str().to_os_string(),
    ];
    run_bounded_cmd(&exe, &args).await.unwrap_or(false)
}

async fn run_bounded_cmd(
    program: impl AsRef<OsStr>,
    args: &[OsString],
) -> Result<bool, std::io::Error> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    match tokio::time::timeout(TRANSCODE_TIMEOUT, child.wait()).await {
        Ok(Ok(status)) => Ok(status.success()),
        Ok(Err(err)) => Err(err),
        Err(_) => Ok(false),
    }
}

/// Ensures an outbound audio file is SILK/AMR, failing closed if external tools are missing.
pub async fn prepare_outbound_audio(input: &Path, out_dir: &Path) -> Result<PathBuf, EngineError> {
    let header = read_header_bytes(input, 32)?;
    if matches!(detect_audio_kind(&header), AudioKind::Silk | AudioKind::Amr) {
        return Ok(input.to_path_buf());
    }
    if !is_supported_audio_container(&header) {
        return Err(EngineError::Decode("unsupported audio container".into()));
    }
    let (pcm_path, silk_path) = temp_pair("audio", "silk", out_dir);
    let ff_args = vec![
        "-nostdin".into(),
        "-y".into(),
        "-protocol_whitelist".into(),
        "file".into(),
        "-format_whitelist".into(),
        AUDIO_DEMUXERS.into(),
        "-i".into(),
        input.as_os_str().to_os_string(),
        "-f".into(),
        "s16le".into(),
        "-ar".into(),
        "24000".into(),
        "-ac".into(),
        "1".into(),
        pcm_path.as_os_str().to_os_string(),
    ];
    let ff_ok = run_bounded_cmd("ffmpeg", &ff_args)
        .await
        .map_err(|_| EngineError::NotReady("ffmpeg not installed for audio transcode".into()))?;
    if !ff_ok {
        let _ = fs::remove_file(&pcm_path);
        return Err(EngineError::NotReady("ffmpeg audio decode failed".into()));
    }
    let enc_ok = run_silk_tool(SilkMode::Encode, &pcm_path, &silk_path).await;
    let _ = fs::remove_file(&pcm_path);
    finish_transcode_output(enc_ok, silk_path, "SILK encode failed")
}

/// Decodes cached SILK audio to the requested target format out-of-process.
pub async fn decode_audio_to_format(
    input: &Path,
    out_format: &str,
    out_dir: &Path,
) -> Result<PathBuf, EngineError> {
    if out_format.eq_ignore_ascii_case("silk") {
        return Ok(input.to_path_buf());
    }
    if !matches!(out_format, "mp3" | "wav" | "ogg") {
        return Err(EngineError::Decode(format!(
            "unsupported audio out_format: {out_format}"
        )));
    }
    let (pcm_path, out_path) = temp_pair("dec", out_format, out_dir);
    if !run_silk_tool(SilkMode::Decode, input, &pcm_path).await {
        let _ = fs::remove_file(&pcm_path);
        return Err(EngineError::NotReady("SILK decode failed".into()));
    }
    let ff_args = vec![
        "-nostdin".into(),
        "-y".into(),
        "-protocol_whitelist".into(),
        "file".into(),
        "-f".into(),
        "s16le".into(),
        "-ar".into(),
        "24000".into(),
        "-ac".into(),
        "1".into(),
        "-i".into(),
        pcm_path.as_os_str().to_os_string(),
        out_path.as_os_str().to_os_string(),
    ];
    let ff_run = run_bounded_cmd("ffmpeg", &ff_args).await;
    let _ = fs::remove_file(&pcm_path);
    let ff_ok = ff_run
        .map_err(|_| EngineError::NotReady("ffmpeg not installed for audio transcode".into()))?;
    finish_transcode_output(ff_ok, out_path, "ffmpeg failed encoding output audio")
}

fn finish_transcode_output(
    ok: bool,
    out_path: PathBuf,
    err_msg: &'static str,
) -> Result<PathBuf, EngineError> {
    if ok && out_path.is_file() {
        return Ok(out_path);
    }
    let _ = fs::remove_file(&out_path);
    Err(EngineError::NotReady(err_msg.into()))
}

/// Probes MP4 duration and attaches a first-frame thumbnail, or the bundled one without ffmpeg.
pub async fn prepare_outbound_video(input: &Path, out_dir: &Path) -> VideoMeta {
    let mut meta = VideoMeta::default();
    let Ok(bytes) = read_header_bytes(input, MP4_PROBE_LIMIT) else {
        return meta;
    };
    meta.duration_sec = probe_mp4_duration_sec(&bytes).unwrap_or(0);
    let seq = TRANSCODE_SEQ.fetch_add(1, Ordering::Relaxed);
    let thumb = out_dir.join(format!("thumb_{}_{seq}.jpg", std::process::id()));
    let extracted =
        is_supported_video_container(&bytes) && extract_first_frame(input, &thumb).await;
    if !extracted && fs::write(&thumb, DEFAULT_VIDEO_THUMB).is_err() {
        let _ = fs::remove_file(&thumb);
        return meta;
    }
    let head = read_header_bytes(&thumb, 64 * 1024).unwrap_or_default();
    if let Some(img) = inspect_image_header(&head) {
        meta.width = img.width;
        meta.height = img.height;
    }
    meta.thumb_path = Some(thumb);
    meta
}

async fn extract_first_frame(input: &Path, thumb: &Path) -> bool {
    let args = vec![
        "-nostdin".into(),
        "-y".into(),
        "-protocol_whitelist".into(),
        "file".into(),
        "-format_whitelist".into(),
        VIDEO_DEMUXERS.into(),
        "-i".into(),
        input.as_os_str().to_os_string(),
        "-vframes".into(),
        "1".into(),
        "-f".into(),
        "image2".into(),
        thumb.as_os_str().to_os_string(),
    ];
    let ok = run_bounded_cmd("ffmpeg", &args).await.unwrap_or(false);
    ok && thumb.is_file()
}

/// Probes basic MP4 duration from `mvhd` atom when ffprobe is unavailable.
pub fn probe_mp4_duration_sec(bytes: &[u8]) -> Option<u32> {
    let pos = bytes.windows(4).position(|w| w == b"mvhd")?;
    let payload = bytes.get(pos + 4..)?;
    let version = *payload.first()?;
    let (timescale, duration) = if version == 0 {
        let ts = u32::from_be_bytes(payload.get(12..16)?.try_into().ok()?) as u64;
        let dur = u32::from_be_bytes(payload.get(16..20)?.try_into().ok()?) as u64;
        (ts, dur)
    } else if version == 1 {
        let ts = u32::from_be_bytes(payload.get(20..24)?.try_into().ok()?) as u64;
        let dur = u64::from_be_bytes(payload.get(24..32)?.try_into().ok()?);
        (ts, dur)
    } else {
        return None;
    };
    (timescale > 0).then(|| (duration / timescale) as u32)
}

fn read_header_bytes(path: &Path, n: usize) -> Result<Vec<u8>, EngineError> {
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    let mut buf = vec![0u8; n];
    let read = f.read(&mut buf)?;
    buf.truncate(read);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_silk_and_amr_magic_headers() {
        assert_eq!(detect_audio_kind(b"\x02#!SILK_V3rest"), AudioKind::Silk);
        assert_eq!(detect_audio_kind(b"#!SILK_V3rest"), AudioKind::Silk);
        assert_eq!(detect_audio_kind(b"#!AMR\nrest"), AudioKind::Amr);
        assert_eq!(detect_audio_kind(b"RIFF....WAVE"), AudioKind::Other);
    }

    #[test]
    fn probes_mp4_mvhd_v0_duration() {
        let mut fake_mp4 = vec![0u8; 8];
        fake_mp4.extend_from_slice(b"mvhd");
        fake_mp4.extend_from_slice(&[0u8; 12]);
        fake_mp4.extend_from_slice(&1000u32.to_be_bytes());
        fake_mp4.extend_from_slice(&12_000u32.to_be_bytes());
        assert_eq!(probe_mp4_duration_sec(&fake_mp4), Some(12));
    }

    #[tokio::test]
    async fn rejects_hls_and_ffconcat_playlists_before_ffmpeg() {
        let hls = b"#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n/etc/passwd\n";
        let ffconcat = b"ffconcat version 1.0\nfile '/etc/passwd'\n";
        assert!(!is_supported_audio_container(hls));
        assert!(!is_supported_audio_container(ffconcat));
        assert!(!is_supported_video_container(hls));
        assert!(!is_supported_video_container(ffconcat));
        assert!(is_supported_audio_container(b"ID3\x04\x00"));
        assert!(is_supported_video_container(b"\x00\x00\x00\x18ftypmp42"));

        let dir = std::env::temp_dir().join(format!("cym_trans_sec_{}", std::process::id()));
        fs::create_dir_all(&dir).expect("mkdir");
        let fake_hls = dir.join("evil.mp3");
        fs::write(&fake_hls, hls).expect("write");
        let err = prepare_outbound_audio(&fake_hls, &dir)
            .await
            .expect_err("must reject playlist before spawning ffmpeg");
        assert!(matches!(err, EngineError::Decode(_)));
        let _ = fs::remove_dir_all(&dir);
    }
}
