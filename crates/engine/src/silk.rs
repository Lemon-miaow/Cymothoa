use std::fs;
use std::path::Path;

use crate::error::EngineError;

/// Sample rate of the mono s16le PCM on both sides of a SILK conversion.
pub const SILK_PCM_RATE: i32 = 24000;
const SILK_BIT_RATE: i32 = 24000;
const SILK_FRAME_MS: u32 = 20;
const SILK_END_MARK: usize = 0xFFFF;
/// Counted in 20 ms frames, so empty frames cannot inflate decoder output.
pub const MAX_VOICE_SECS: u32 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilkMode {
    Encode,
    Decode,
}

impl SilkMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "encode" => Some(Self::Encode),
            "decode" => Some(Self::Decode),
            _ => None,
        }
    }

    pub fn as_arg(self) -> &'static str {
        match self {
            Self::Encode => "encode",
            Self::Decode => "decode",
        }
    }
}

pub fn convert_silk(mode: SilkMode, input: &Path, output: &Path) -> Result<(), EngineError> {
    let src = fs::read(input)?;
    let out = match mode {
        SilkMode::Encode => silk_rs::encode_silk(src, SILK_PCM_RATE, SILK_BIT_RATE, true),
        SilkMode::Decode => silk_rs::decode_silk(bounded_voice(&src)?, SILK_PCM_RATE),
    }
    .map_err(|e| EngineError::Decode(format!("silk {}: {e}", mode.as_arg())))?;
    fs::write(output, out)?;
    Ok(())
}

/// The part the decoder can read: it fails on the end marker many voices carry.
fn bounded_voice(src: &[u8]) -> Result<&[u8], EngineError> {
    let (frames, end) =
        silk_frames(src).ok_or_else(|| EngineError::Decode("input is not a SILK voice".into()))?;
    let secs = frames_to_secs(frames);
    if secs > MAX_VOICE_SECS {
        return Err(EngineError::Decode(format!(
            "silk voice of {secs}s exceeds the {MAX_VOICE_SECS}s decode limit"
        )));
    }
    Ok(&src[..end])
}

/// Voice length in whole seconds, or `None` without a single SILK frame.
pub fn silk_duration_secs(bytes: &[u8]) -> Option<u32> {
    let (frames, _) = silk_frames(bytes)?;
    (frames > 0).then(|| frames_to_secs(frames))
}

fn frames_to_secs(frames: u32) -> u32 {
    frames.saturating_mul(SILK_FRAME_MS).div_ceil(1000)
}

/// Counts whole frames and the bytes up to the end of the last one.
fn silk_frames(bytes: &[u8]) -> Option<(u32, usize)> {
    let body = bytes.strip_prefix(b"\x02").unwrap_or(bytes);
    let mut rest = body.strip_prefix(b"#!SILK_V3")?;
    let mut frames: u32 = 0;
    while let [lo, hi, tail @ ..] = rest {
        let len = usize::from(u16::from_le_bytes([*lo, *hi]));
        let Some(next) = tail.get(len..).filter(|_| len != SILK_END_MARK) else {
            break;
        };
        rest = next;
        frames += 1;
    }
    Some((frames, bytes.len() - rest.len()))
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_file(label: &str) -> std::path::PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("silk_test_{}_{n}_{label}", std::process::id()))
    }

    fn tone_pcm(seconds: usize) -> Vec<u8> {
        let samples = SILK_PCM_RATE as usize * seconds;
        let mut out = Vec::with_capacity(samples * 2);
        for i in 0..samples {
            let phase = TAU * 440.0 * i as f32 / SILK_PCM_RATE as f32;
            let sample = (phase.sin() * 8000.0) as i16;
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    #[test]
    fn round_trips_pcm_through_tencent_silk() {
        let (pcm, silk, back) = (
            temp_file("in.pcm"),
            temp_file("out.silk"),
            temp_file("back.pcm"),
        );
        let input = tone_pcm(1);
        fs::write(&pcm, &input).expect("write test pcm");
        convert_silk(SilkMode::Encode, &pcm, &silk).expect("encode tone");
        let mut encoded = fs::read(&silk).expect("read silk");
        assert!(encoded.starts_with(b"\x02#!SILK_V3"));
        encoded.extend_from_slice(b"\xFF\xFF");
        fs::write(&silk, &encoded).expect("append end marker");
        convert_silk(SilkMode::Decode, &silk, &back).expect("decode tone");
        let decoded = fs::read(&back).expect("read decoded pcm");
        for p in [&pcm, &silk, &back] {
            let _ = fs::remove_file(p);
        }
        assert!(decoded.len().abs_diff(input.len()) <= input.len() / 10);
    }

    #[test]
    fn counts_voice_seconds_from_silk_frames() {
        let (pcm, silk) = (temp_file("dur.pcm"), temp_file("dur.silk"));
        fs::write(&pcm, tone_pcm(3)).expect("write test pcm");
        convert_silk(SilkMode::Encode, &pcm, &silk).expect("encode tone");
        let encoded = fs::read(&silk).expect("read silk");
        for p in [&pcm, &silk] {
            let _ = fs::remove_file(p);
        }
        assert_eq!(silk_duration_secs(&encoded), Some(3));
        assert_eq!(silk_duration_secs(b"\x02#!SILK_V3"), None);
        assert_eq!(silk_duration_secs(b"RIFF....WAVE"), None);
    }

    #[test]
    fn refuses_to_decode_voices_longer_than_the_limit() {
        let frames = (MAX_VOICE_SECS as usize * 1000 / SILK_FRAME_MS as usize) + 50;
        let mut bomb = b"\x02#!SILK_V3".to_vec();
        bomb.resize(bomb.len() + frames * 2, 0);
        let (bad, out) = (temp_file("bomb.silk"), temp_file("bomb.pcm"));
        fs::write(&bad, &bomb).expect("write empty-frame silk");
        let res = convert_silk(SilkMode::Decode, &bad, &out);
        let _ = fs::remove_file(&bad);
        assert!(matches!(res, Err(EngineError::Decode(m)) if m.contains("decode limit")));
        assert!(!out.exists());
    }

    #[test]
    fn rejects_non_silk_input_on_decode() {
        let (bad, out) = (temp_file("bad.silk"), temp_file("bad.pcm"));
        fs::write(&bad, b"not a silk file").expect("write bad input");
        let res = convert_silk(SilkMode::Decode, &bad, &out);
        let _ = fs::remove_file(&bad);
        assert!(res.is_err());
        assert!(!out.exists());
    }
}
