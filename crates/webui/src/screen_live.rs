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
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::{Interval, MissedTickBehavior};
use tokio_util::io::ReaderStream;

use crate::screen::{ScreenTarget, capture_frame, screen_target};

pub const LIVE_BOUNDARY: &str = "cymframe";
pub const MAX_LIVE_VIEWERS: usize = 2;
const MAX_LIVE_DURATION: Duration = Duration::from_secs(15 * 60);
const FIRST_CHUNK_TIMEOUT: Duration = Duration::from_secs(5);
const STILL_FRAME_INTERVAL: Duration = Duration::from_millis(150);
const CAPTURE_RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_CAPTURE_FAILURES: u32 = 3;
const QUEUED_CHUNKS: usize = 2;

type Chunk = std::io::Result<Bytes>;

/// Streams the host screen, falling back from ffmpeg to repeated still captures.
pub async fn live_response(
    cfg: Arc<CymothoaConfig>,
    slots: &Arc<Semaphore>,
    access_ended: impl Future<Output = ()> + Send + 'static,
) -> Response {
    let Ok(permit) = Arc::clone(slots).try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let encoded = match screen_target(&cfg) {
        ScreenTarget::X11 { display } => ffmpeg_stream(display).await,
        ScreenTarget::Adb { .. } => None,
    };
    let frames = match encoded {
        Some(encoded) => encoded.chain(still_frames(cfg, LivePhase::Showing)).boxed(),
        None => opening_boundary()
            .chain(still_frames(cfg, LivePhase::Opening { failures: 0 }))
            .boxed(),
    };
    let (tx, rx) = mpsc::channel(QUEUED_CHUNKS);
    tokio::spawn(run_live_view(frames, permit, access_ended, tx));
    let body = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    });
    (
        [
            (
                "content-type",
                format!("multipart/x-mixed-replace;boundary={LIVE_BOUNDARY}"),
            ),
            ("cache-control", "no-store".into()),
            ("x-accel-buffering", "no".into()),
        ],
        Body::from_stream(body),
    )
        .into_response()
}

/// Owns the viewer slot outside the response body, which hyper stops polling while the peer stalls.
async fn run_live_view(
    frames: BoxStream<'static, Chunk>,
    _permit: OwnedSemaphorePermit,
    access_ended: impl Future<Output = ()>,
    tx: mpsc::Sender<Chunk>,
) {
    tokio::select! {
        () = tx.closed() => {}
        _ = tokio::time::timeout(MAX_LIVE_DURATION, access_ended) => {}
        () = forward_chunks(frames, &tx) => {}
    }
}

async fn forward_chunks(mut frames: BoxStream<'static, Chunk>, tx: &mpsc::Sender<Chunk>) {
    while let Some(chunk) = frames.next().await {
        if tx.send(chunk).await.is_err() {
            return;
        }
    }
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

fn opening_boundary() -> BoxStream<'static, Chunk> {
    let opening = Bytes::from(format!("--{LIVE_BOUNDARY}\r\n"));
    stream::once(async move { Ok(opening) }).boxed()
}

fn still_frames(cfg: Arc<CymothoaConfig>, phase: LivePhase) -> BoxStream<'static, Chunk> {
    let mut ticker = tokio::time::interval(STILL_FRAME_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let state = StillFrames { cfg, ticker, phase };
    stream::unfold(state, |mut s| async move {
        let part = s.next_part().await?;
        Some((Ok(part), s))
    })
    .boxed()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivePhase {
    /// Nothing painted yet: ending the stream makes the page switch to snapshots.
    Opening { failures: u32 },
    /// A browser keeps the last frame when the stream ends, so failures are retried.
    Showing,
}

fn after_failed_capture(phase: LivePhase) -> Option<LivePhase> {
    match phase {
        LivePhase::Showing => Some(LivePhase::Showing),
        LivePhase::Opening { failures } => {
            let failures = failures + 1;
            (failures < MAX_CAPTURE_FAILURES).then_some(LivePhase::Opening { failures })
        }
    }
}

struct StillFrames {
    cfg: Arc<CymothoaConfig>,
    ticker: Interval,
    phase: LivePhase,
}

impl StillFrames {
    async fn next_part(&mut self) -> Option<Bytes> {
        loop {
            self.ticker.tick().await;
            if let Some(frame) = capture_frame(screen_target(&self.cfg)).await {
                self.phase = LivePhase::Showing;
                return Some(encode_part(frame.mime, &frame.bytes));
            }
            self.phase = after_failed_capture(self.phase)?;
            if self.phase == LivePhase::Showing {
                tokio::time::sleep(CAPTURE_RETRY_DELAY).await;
            }
        }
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
        let cfg = Arc::new(CymothoaConfig::default());
        let resp = live_response(cfg, &slots, std::future::pending()).await;
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn stalled_viewer_frees_its_slot_when_access_ends() {
        let slots = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&slots).try_acquire_owned().expect("permit");
        let frames = stream::repeat_with(|| Ok(Bytes::from_static(b"frame"))).boxed();
        let (tx, mut unread) = mpsc::channel(1);
        let (revoke, revoked) = tokio::sync::oneshot::channel::<()>();
        let access_ended = async move {
            let _ = revoked.await;
        };
        let view = tokio::spawn(run_live_view(frames, permit, access_ended, tx));
        assert!(unread.recv().await.is_some());
        assert_eq!(slots.available_permits(), 0);

        drop(revoke);
        let ended = tokio::time::timeout(Duration::from_secs(5), view).await;
        ended.expect("view ends").expect("view does not panic");
        assert_eq!(slots.available_permits(), 1);
    }

    #[test]
    fn capture_failures_end_the_stream_only_before_the_first_frame() {
        let mut phase = Some(LivePhase::Opening { failures: 0 });
        let mut attempts = 0;
        while let Some(current) = phase {
            phase = after_failed_capture(current);
            attempts += 1;
        }
        assert_eq!(attempts, 3);
        assert_eq!(
            after_failed_capture(LivePhase::Showing),
            Some(LivePhase::Showing)
        );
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
