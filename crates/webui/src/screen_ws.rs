//! Takeover input session: browser pointer and keyboard events replayed on the host.

use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket};
use futures_util::FutureExt;
use serde::Deserialize;
use serde_json::json;
use tokio::time::{Interval, MissedTickBehavior};

use crate::WebUiState;
use crate::access::SESSION_RECHECK;
use crate::screen::{
    ScreenInput, ScreenTarget, adb_input_prefix, input_args, screen_target, send_input,
};

pub const MAX_WS_MESSAGE: usize = 4 * 1024;
const MAX_SESSION: Duration = Duration::from_secs(30 * 60);
const MAX_QUEUED_EVENTS: usize = 64;
const TAP_SLOP_PX: u32 = 10;
const TAP_MAX: Duration = Duration::from_millis(300);
const SWIPE_MIN_MS: u128 = 50;
const SWIPE_MAX_MS: u128 = 3000;
const WHEEL_SWIPE_MS: u32 = 200;
const WHEEL_STEP_PX: u32 = 120;
const MAX_WHEEL_STEPS: u32 = 10;

/// `at` is the browser's event time in milliseconds, because replay lags behind the operator.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum InputEvent {
    Down {
        x: u32,
        y: u32,
        #[serde(default)]
        b: u8,
        at: u64,
    },
    Move {
        x: u32,
        y: u32,
    },
    Up {
        x: u32,
        y: u32,
        #[serde(default)]
        b: u8,
        at: u64,
    },
    Wheel {
        x: u32,
        y: u32,
        #[serde(default)]
        dx: i32,
        #[serde(default)]
        dy: i32,
    },
    Key {
        key: String,
    },
    Text {
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Planned {
    Run(Vec<String>),
    Idle,
    Rejected,
}

impl From<Option<Vec<String>>> for Planned {
    fn from(args: Option<Vec<String>>) -> Self {
        args.map_or(Self::Rejected, Self::Run)
    }
}

/// A touchscreen stroke reduced to what `input` can replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    Tap {
        x: u32,
        y: u32,
    },
    Swipe {
        from: (u32, u32),
        to: (u32, u32),
        ms: u32,
    },
}

/// Classifies a finished stroke; a still finger held past the tap window becomes a long press.
pub fn classify_stroke(from: (u32, u32), to: (u32, u32), held: Duration) -> Gesture {
    let still = from.0.abs_diff(to.0) < TAP_SLOP_PX && from.1.abs_diff(to.1) < TAP_SLOP_PX;
    if still && held < TAP_MAX {
        return Gesture::Tap {
            x: from.0,
            y: from.1,
        };
    }
    let ms = held.as_millis().clamp(SWIPE_MIN_MS, SWIPE_MAX_MS);
    Gesture::Swipe {
        from,
        to,
        ms: u32::try_from(ms).unwrap_or(u32::MAX),
    }
}

/// Appends one event, collapsing runs of pointer moves into their last position.
fn queue_event(queue: &mut VecDeque<InputEvent>, ev: InputEvent) {
    let is_move = matches!(ev, InputEvent::Move { .. });
    if is_move && matches!(queue.back(), Some(InputEvent::Move { .. })) {
        queue.pop_back();
    }
    queue.push_back(ev);
}

/// Per-session translation of browser events into host input commands.
pub struct InputDriver<'a> {
    target: ScreenTarget<'a>,
    held_buttons: u8,
    touch: Option<((u32, u32), u64)>,
}

impl<'a> InputDriver<'a> {
    pub fn new(target: ScreenTarget<'a>) -> Self {
        Self {
            target,
            held_buttons: 0,
            touch: None,
        }
    }

    pub fn plan(&mut self, ev: &InputEvent) -> Planned {
        match ev {
            InputEvent::Key { key } => input_args(self.target, ScreenInput::Key(key)).into(),
            InputEvent::Text { text } => input_args(self.target, ScreenInput::Text(text)).into(),
            _ => match self.target {
                ScreenTarget::X11 { .. } => self.plan_mouse(ev),
                ScreenTarget::Adb { serial } => self.plan_touch(serial, ev),
            },
        }
    }

    /// Commands that let go of every mouse button the session still holds.
    pub fn release(&mut self) -> Vec<Vec<String>> {
        self.touch = None;
        let held = std::mem::take(&mut self.held_buttons);
        (1..=3u8)
            .filter(|b| held & (1 << b) != 0)
            .map(|b| vec!["mouseup".into(), b.to_string()])
            .collect()
    }

    fn plan_mouse(&mut self, ev: &InputEvent) -> Planned {
        let (x, y, tail): (u32, u32, Vec<String>) = match *ev {
            InputEvent::Move { x, y } => (x, y, Vec::new()),
            InputEvent::Down { x, y, b, .. } | InputEvent::Up { x, y, b, .. } => {
                let Some(button) = x11_button(b) else {
                    return Planned::Rejected;
                };
                let down = matches!(ev, InputEvent::Down { .. });
                self.held_buttons = toggle_bit(self.held_buttons, button, down);
                let verb = if down { "mousedown" } else { "mouseup" };
                (x, y, vec![verb.into(), button.to_string()])
            }
            InputEvent::Wheel { x, y, dx, dy } => {
                let Some((button, steps)) = x11_wheel(dx, dy) else {
                    return Planned::Idle;
                };
                let click = vec![
                    "click".into(),
                    "--repeat".into(),
                    steps.to_string(),
                    button.to_string(),
                ];
                (x, y, click)
            }
            InputEvent::Key { .. } | InputEvent::Text { .. } => return Planned::Idle,
        };
        let mut args = vec!["mousemove".into(), x.to_string(), y.to_string()];
        args.extend(tail);
        Planned::Run(args)
    }

    fn plan_touch(&mut self, serial: &str, ev: &InputEvent) -> Planned {
        let gesture = match *ev {
            InputEvent::Down { x, y, b: 0, at } => {
                self.touch = Some(((x, y), at));
                return Planned::Idle;
            }
            InputEvent::Up { x, y, b: 0, at } => {
                let Some((from, pressed_at)) = self.touch.take() else {
                    return Planned::Idle;
                };
                let held = Duration::from_millis(at.saturating_sub(pressed_at));
                classify_stroke(from, (x, y), held)
            }
            InputEvent::Wheel { x, y, dy, .. } if dy != 0 => wheel_swipe(x, y, dy),
            _ => return Planned::Idle,
        };
        let mut args = adb_input_prefix(serial);
        args.extend(gesture_args(gesture));
        Planned::Run(args)
    }
}

fn x11_button(browser_button: u8) -> Option<u8> {
    match browser_button {
        0 => Some(1),
        1 => Some(2),
        2 => Some(3),
        _ => None,
    }
}

fn toggle_bit(mask: u8, bit: u8, on: bool) -> u8 {
    if on {
        mask | (1 << bit)
    } else {
        mask & !(1 << bit)
    }
}

fn x11_wheel(dx: i32, dy: i32) -> Option<(u8, u32)> {
    let (button, steps) = match (dy.signum(), dx.signum()) {
        (1, _) => (5, dy),
        (-1, _) => (4, dy),
        (0, 1) => (7, dx),
        (0, -1) => (6, dx),
        _ => return None,
    };
    Some((button, steps.unsigned_abs().min(MAX_WHEEL_STEPS)))
}

fn wheel_swipe(x: u32, y: u32, dy: i32) -> Gesture {
    let travel = dy.unsigned_abs().min(MAX_WHEEL_STEPS) * WHEEL_STEP_PX;
    let end = if dy > 0 {
        y.saturating_sub(travel)
    } else {
        y.saturating_add(travel)
    };
    Gesture::Swipe {
        from: (x, y),
        to: (x, end),
        ms: WHEEL_SWIPE_MS,
    }
}

fn gesture_args(gesture: Gesture) -> Vec<String> {
    match gesture {
        Gesture::Tap { x, y } => vec!["tap".into(), x.to_string(), y.to_string()],
        Gesture::Swipe { from, to, ms } => {
            let mut args = vec!["swipe".to_owned()];
            args.extend([from.0, from.1, to.0, to.1, ms].map(|n| n.to_string()));
            args
        }
    }
}

/// Input stays allowed while takeover is on and the console session that opened the socket is live.
pub fn session_still_allowed(state: &WebUiState, session: Option<&str>) -> bool {
    state.takeover.load(Ordering::SeqCst) && session.is_none_or(|tok| state.sessions.contains(tok))
}

#[derive(Debug, PartialEq, Eq)]
enum Turn {
    Replay(InputEvent),
    Wait,
    Revoked,
}

/// Permission is checked for every event, since replaying the queue can take seconds.
fn next_turn(state: &WebUiState, session: Option<&str>, queue: &mut VecDeque<InputEvent>) -> Turn {
    if !session_still_allowed(state, session) {
        return Turn::Revoked;
    }
    queue.pop_front().map_or(Turn::Wait, Turn::Replay)
}

/// Runs one takeover input session until the socket closes, takeover ends, or the session expires.
pub async fn run_session(mut socket: WebSocket, state: WebUiState, session: Option<String>) {
    let cfg = state.full_config.clone();
    let target = screen_target(&cfg);
    let mut driver = InputDriver::new(target);
    let mut queue = VecDeque::new();
    let started = Instant::now();
    let mut recheck = tokio::time::interval(SESSION_RECHECK);
    recheck.set_missed_tick_behavior(MissedTickBehavior::Skip);
    while started.elapsed() < MAX_SESSION {
        let received = receive_events(&mut socket, &mut recheck, &mut queue).await;
        if received.is_break() {
            break;
        }
        let failure = match next_turn(&state, session.as_deref(), &mut queue) {
            Turn::Replay(ev) => replay(&mut driver, &ev).await,
            Turn::Wait => None,
            Turn::Revoked => {
                let _ = socket.send(status_frame("readonly")).await;
                break;
            }
        };
        if let Some(code) = failure {
            let _ = socket.send(status_frame(code)).await;
        }
    }
    for args in driver.release() {
        send_input(target, &args).await;
    }
}

/// Queues every frame that already arrived, waiting only while nothing is queued.
async fn receive_events(
    socket: &mut WebSocket,
    recheck: &mut Interval,
    queue: &mut VecDeque<InputEvent>,
) -> ControlFlow<()> {
    if queue.is_empty() {
        tokio::select! {
            _ = recheck.tick() => {}
            frame = socket.recv() => queue_frame(queue, frame)?,
        }
    }
    while queue.len() < MAX_QUEUED_EVENTS {
        let Some(frame) = socket.recv().now_or_never() else {
            break;
        };
        queue_frame(queue, frame)?;
    }
    ControlFlow::Continue(())
}

fn queue_frame(
    queue: &mut VecDeque<InputEvent>,
    frame: Option<Result<Message, axum::Error>>,
) -> ControlFlow<()> {
    match frame {
        None | Some(Ok(Message::Close(_)) | Err(_)) => return ControlFlow::Break(()),
        Some(Ok(Message::Text(text))) => {
            if let Ok(ev) = serde_json::from_str(&text) {
                queue_event(queue, ev);
            }
        }
        Some(Ok(_)) => {}
    }
    ControlFlow::Continue(())
}

async fn replay(driver: &mut InputDriver<'_>, ev: &InputEvent) -> Option<&'static str> {
    match driver.plan(ev) {
        Planned::Run(args) => (!send_input(driver.target, &args).await).then_some("failed"),
        Planned::Idle => None,
        Planned::Rejected => Some("rejected"),
    }
}

fn status_frame(code: &str) -> Message {
    Message::Text(json!({ "error": code }).to_string().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(raw: &str) -> InputEvent {
        serde_json::from_str(raw).expect(raw)
    }

    fn strs(v: &[String]) -> Vec<&str> {
        v.iter().map(String::as_str).collect()
    }

    fn run(planned: Planned) -> Vec<String> {
        match planned {
            Planned::Run(args) => args,
            other => panic!("expected a command, got {other:?}"),
        }
    }

    fn offline_state() -> WebUiState {
        WebUiState::new(
            control::ControlClient::new("/tmp/nonexistent_cym_ws.sock"),
            std::sync::Arc::new(control::WebUiConfig::default()),
        )
    }

    #[test]
    fn revoking_takeover_drops_input_that_is_already_queued() {
        let state = offline_state();
        state.takeover.store(true, Ordering::SeqCst);
        let mut queue = VecDeque::from([
            ev(r#"{"t":"key","key":"Return"}"#),
            ev(r#"{"t":"key","key":"Escape"}"#),
        ]);
        let first = next_turn(&state, None, &mut queue);
        assert_eq!(
            first,
            Turn::Replay(InputEvent::Key {
                key: "Return".into()
            })
        );
        state.takeover.store(false, Ordering::SeqCst);
        assert_eq!(next_turn(&state, None, &mut queue), Turn::Revoked);
    }

    #[test]
    fn session_check_follows_takeover_and_logout() {
        let state = offline_state();
        let token = state.sessions.issue().expect("token");
        assert!(!session_still_allowed(&state, Some(&token)));
        state.takeover.store(true, Ordering::SeqCst);
        assert!(session_still_allowed(&state, Some(&token)));
        assert!(session_still_allowed(&state, None));
        state.sessions.revoke(&token);
        assert!(!session_still_allowed(&state, Some(&token)));
        assert!(session_still_allowed(&state, None));
        state.takeover.store(false, Ordering::SeqCst);
        assert!(!session_still_allowed(&state, None));
    }

    #[test]
    fn coalesces_only_consecutive_moves() {
        let mut out = VecDeque::new();
        for raw in [
            r#"{"t":"down","x":1,"y":1,"at":0}"#,
            r#"{"t":"move","x":2,"y":2}"#,
            r#"{"t":"move","x":3,"y":3}"#,
            r#"{"t":"up","x":3,"y":3,"at":9}"#,
            r#"{"t":"move","x":4,"y":4}"#,
        ] {
            queue_event(&mut out, ev(raw));
        }
        assert_eq!(out.len(), 4);
        assert_eq!(out[1], InputEvent::Move { x: 3, y: 3 });
        assert_eq!(out[3], InputEvent::Move { x: 4, y: 4 });
    }

    #[test]
    fn desktop_drag_holds_and_releases_the_button() {
        let mut d = InputDriver::new(ScreenTarget::X11 { display: ":99" });
        let down = run(d.plan(&ev(r#"{"t":"down","x":5,"y":6,"b":2,"at":0}"#)));
        assert_eq!(strs(&down), ["mousemove", "5", "6", "mousedown", "3"]);
        let moved = run(d.plan(&ev(r#"{"t":"move","x":9,"y":9}"#)));
        assert_eq!(strs(&moved), ["mousemove", "9", "9"]);
        assert_eq!(d.release(), vec![vec!["mouseup".to_owned(), "3".into()]]);
        assert!(d.release().is_empty());

        d.plan(&ev(r#"{"t":"down","x":1,"y":1,"at":0}"#));
        let up = run(d.plan(&ev(r#"{"t":"up","x":2,"y":2,"at":9}"#)));
        assert_eq!(strs(&up), ["mousemove", "2", "2", "mouseup", "1"]);
        assert!(d.release().is_empty());
        assert_eq!(
            d.plan(&ev(r#"{"t":"down","x":1,"y":1,"b":4,"at":0}"#)),
            Planned::Rejected
        );
    }

    #[test]
    fn desktop_wheel_maps_direction_and_caps_steps() {
        let mut d = InputDriver::new(ScreenTarget::X11 { display: ":99" });
        let down = run(d.plan(&ev(r#"{"t":"wheel","x":1,"y":2,"dy":3}"#)));
        assert_eq!(strs(&down)[3..], ["click", "--repeat", "3", "5"]);
        let left = run(d.plan(&ev(r#"{"t":"wheel","x":1,"y":2,"dx":-99}"#)));
        assert_eq!(strs(&left)[3..], ["click", "--repeat", "10", "6"]);
        assert_eq!(d.plan(&ev(r#"{"t":"wheel","x":1,"y":2}"#)), Planned::Idle);
    }

    #[test]
    fn keys_and_text_reuse_the_validated_builders() {
        let mut d = InputDriver::new(ScreenTarget::X11 { display: ":99" });
        assert_eq!(
            d.plan(&ev(r#"{"t":"key","key":"--repeat"}"#)),
            Planned::Rejected
        );
        let typed = run(d.plan(&ev(r#"{"t":"text","text":"你好"}"#)));
        assert_eq!(typed.last().map(String::as_str), Some("你好"));

        let mut w = InputDriver::new(ScreenTarget::Adb { serial: "s1" });
        assert_eq!(
            w.plan(&ev(r#"{"t":"text","text":"a;reboot"}"#)),
            Planned::Rejected
        );
    }

    #[test]
    fn strokes_become_taps_long_presses_or_swipes() {
        let ms = Duration::from_millis;
        assert_eq!(
            classify_stroke((10, 10), (14, 12), ms(120)),
            Gesture::Tap { x: 10, y: 10 }
        );
        assert_eq!(
            classify_stroke((10, 10), (10, 10), ms(800)),
            Gesture::Swipe {
                from: (10, 10),
                to: (10, 10),
                ms: 800
            }
        );
        assert_eq!(
            classify_stroke((10, 300), (10, 40), ms(5)),
            Gesture::Swipe {
                from: (10, 300),
                to: (10, 40),
                ms: 50
            }
        );
        assert_eq!(
            classify_stroke((0, 0), (0, 90), ms(60_000)),
            Gesture::Swipe {
                from: (0, 0),
                to: (0, 90),
                ms: 3000
            }
        );
    }

    #[test]
    fn watch_replays_a_stroke_on_release() {
        let mut d = InputDriver::new(ScreenTarget::Adb { serial: "s1" });
        assert_eq!(
            d.plan(&ev(r#"{"t":"down","x":100,"y":200,"at":7000}"#)),
            Planned::Idle
        );
        assert_eq!(
            d.plan(&ev(r#"{"t":"move","x":100,"y":150}"#)),
            Planned::Idle
        );
        let swipe = run(d.plan(&ev(r#"{"t":"up","x":100,"y":50,"at":7400}"#)));
        assert_eq!(
            strs(&swipe),
            [
                "-s", "s1", "shell", "input", "swipe", "100", "200", "100", "50", "400"
            ]
        );
        assert_eq!(
            d.plan(&ev(r#"{"t":"up","x":1,"y":1,"at":7500}"#)),
            Planned::Idle
        );

        let scroll = run(d.plan(&ev(r#"{"t":"wheel","x":50,"y":100,"dy":2}"#)));
        assert_eq!(strs(&scroll)[4..], ["swipe", "50", "100", "50", "0", "200"]);
    }
}
