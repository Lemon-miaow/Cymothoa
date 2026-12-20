//! Live `multipart/x-mixed-replace` view of the host screen.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use control::CymothoaConfig;
use futures_util::stream::{self, BoxStream};
use futures_util::{Stream, StreamExt};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::time::{Interval, MissedTickBehavior};
use tokio_util::io::ReaderStream;

use crate::screen::{ScreenTarget, capture_frame, screen_target};

pub const LIVE_BOUNDARY: &str = "cymframe";
pub const MAX_LIVE_VIEWERS: usize = 2;
const MAX_LIVE_DURATION: Duration = Duration::from_secs(15 * 60);
const FIRST_CHUNK_TIMEOUT: Duration = Duration::from_secs(5);
const STILL_FRAME_INTERVAL: Duration = Duration::from_millis(150);
const MAX_CAPTURE_FAILURES: u32 = 3;

type Chunk = std::io::Result<Bytes>;

/// Streams the host screen, falling back from ffmpeg to repeated still captures.
pub async fn live_response(cfg: Arc<CymothoaConfig>, slots: &Arc<Semaphore>) -> Response {
    let Ok(permit) = Arc::clone(slots).try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let encoded = match screen_target(&cfg) {
        ScreenTarget::X11 { display } => ffmpeg_stream(display).await,
        ScreenTarget::Adb { .. } => None,
    };
    let frames = encoded.unwrap_or_else(|| still_frames(cfg));
    let capped = frames.take_until(Box::pin(tokio::time::sleep(MAX_LIVE_DURATION)));
    (
        [
            (
                "content-type",
                format!("multipart/x-mixed-replace;boundary={LIVE_BOUNDARY}"),
            ),
            ("cache-control", "no-store".into()),
            ("x-accel-buffering", "no".into()),
        ],
        Body::from_stream(hold(capped, permit)),
    )
        .into_response()
}

/// Wraps one image as a part closed by the next boundary, so browsers paint it without waiting.
pub fn encode_part(mime: &str, image: &[u8]) -> Bytes {
    let mut part = format!(
        "Content-Type: {mime}\r\nContent-Length: {}\r\n\r\n",
        image.len()
    )
    .into_bytes();
    part.extend_from_slice(image);
    part.extend_from_slice(format!("\r\n--{LIVE_BOUNDARY}\r\n").as_bytes());
    part.into()
}

/// ffmpeg's mpjpeg muxer already ends every frame with the boundary.
pub fn ffmpeg_x11_args(display: &str) -> Vec<String> {
    [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-f",
        "x11grab",
        "-framerate",
        "8",
        "-i",
        display,
        // Unchanged frames are dropped, but one still goes out every 5 s to keep proxies open.
        "-vf",
        "mpdecimate=max=40",
        "-fps_mode",
        "passthrough",
        "-pix_fmt",
        "yuvj420p",
        "-c:v",
        "mjpeg",
        "-q:v",
        "7",
        "-f",
        "mpjpeg",
        "-boundary_tag",
        LIVE_BOUNDARY,
        "-flush_packets",
        "1",
        "pipe:1",
    ]
    .map(String::from)
    .to_vec()
}

async fn ffmpeg_stream(display: &str) -> Option<BoxStream<'static, Chunk>> {
    let mut child = Command::new("ffmpeg")
        .args(ffmpeg_x11_args(display))
        .env("DISPLAY", display)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut reader = ReaderStream::new(child.stdout.take()?);
    let first = tokio::time::timeout(FIRST_CHUNK_TIMEOUT, reader.next())
        .await
        .ok()??
        .ok()?;
    let rest = hold(reader, child);
    Some(stream::once(async move { Ok(first) }).chain(rest).boxed())
}

fn still_frames(cfg: Arc<CymothoaConfig>) -> BoxStream<'static, Chunk> {
    let mut ticker = tokio::time::interval(STILL_FRAME_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let opening = Bytes::from(format!("--{LIVE_BOUNDARY}\r\n"));
    let state = StillFrames {
        cfg,
        ticker,
        failures: 0,
    };
    let parts = stream::unfold(state, |mut s| async move {
        let part = s.next_part().await?;
        Some((Ok(part), s))
    });
    stream::once(async move { Ok(opening) })
        .chain(parts)
        .boxed()
}

struct StillFrames {
    cfg: Arc<CymothoaConfig>,
    ticker: Interval,
    failures: u32,
}

impl StillFrames {
    async fn next_part(&mut self) -> Option<Bytes> {
        while self.failures < MAX_CAPTURE_FAILURES {
            self.ticker.tick().await;
            match capture_frame(screen_target(&self.cfg)).await {
                Some(frame) => {
                    self.failures = 0;
                    return Some(encode_part(frame.mime, &frame.bytes));
                }
                None => self.failures += 1,
            }
        }
        None
    }
}

/// Keeps `guard` alive for exactly as long as the stream is consumed.
fn hold<S, G>(inner: S, guard: G) -> impl Stream<Item = S::Item> + Send + 'static
where
    S: Stream + Unpin + Send + 'static,
    S::Item: Send,
    G: Send + 'static,
{
    stream::unfold((inner, guard), |(mut inner, guard)| async move {
        let item = inner.next().await?;
        Some((item, (inner, guard)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn part_is_closed_by_the_next_boundary() {
        let part = encode_part("image/png", b"PNG");
        assert_eq!(
            &part[..],
            b"Content-Type: image/png\r\nContent-Length: 3\r\n\r\nPNG\r\n--cymframe\r\n"
        );
    }

    #[test]
    fn ffmpeg_grabs_the_configured_display_into_the_shared_boundary() {
        let args = ffmpeg_x11_args(":98");
        let after = |flag: &str| {
            let i = args.iter().position(|a| a == flag).expect(flag);
            args[i + 1].as_str()
        };
        assert_eq!(after("-i"), ":98");
        assert_eq!(after("-f"), "x11grab");
        assert_eq!(after("-boundary_tag"), LIVE_BOUNDARY);
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
    }

    #[tokio::test]
    async fn refuses_viewers_beyond_the_slot_limit() {
        let slots = Arc::new(Semaphore::new(0));
        let resp = live_response(Arc::new(CymothoaConfig::default()), &slots).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn guard_lives_until_the_stream_is_dropped() {
        let slots = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&slots).try_acquire_owned().expect("permit");
        let mut held = Box::pin(hold(stream::iter([1, 2]), permit));
        assert_eq!(held.next().await, Some(1));
        assert_eq!(slots.available_permits(), 0);
        drop(held);
        assert_eq!(slots.available_permits(), 1);
    }
}
