use std::time::Duration;

use control::{CymothoaConfig, HostKind};
use tokio::process::Command;

const SCREEN_CMD_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_TYPED_CHARS: usize = 256;
const MAX_ADB_TEXT_CHARS: usize = 64;

/// Where host screen capture and takeover input are routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenTarget<'a> {
    X11 { display: &'a str },
    Adb { serial: &'a str },
}

/// Human operator input forwarded during takeover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenInput<'a> {
    Click { x: u32, y: u32 },
    Key(&'a str),
    Text(&'a str),
}

/// One encoded still image of the host screen.
pub struct Frame {
    pub mime: &'static str,
    pub bytes: Vec<u8>,
}

pub fn screen_target(cfg: &CymothoaConfig) -> ScreenTarget<'_> {
    match cfg.host.kind {
        HostKind::Desktop => ScreenTarget::X11 {
            display: &cfg.host.display,
        },
        HostKind::Watch => ScreenTarget::Adb {
            serial: &cfg.watch.adb_serial,
        },
    }
}

/// Longest text a single input command may carry on the host.
pub fn max_text_chars(target: ScreenTarget<'_>) -> usize {
    match target {
        ScreenTarget::X11 { .. } => MAX_TYPED_CHARS,
        ScreenTarget::Adb { .. } => MAX_ADB_TEXT_CHARS,
    }
}

/// Captures one PNG frame of the host screen.
pub async fn capture_png(target: ScreenTarget<'_>) -> Option<Vec<u8>> {
    let cmd = match target {
        ScreenTarget::X11 { display } => import_cmd(display, &["png:-"]),
        ScreenTarget::Adb { serial } => screencap_cmd(serial),
    };
    run_capture(cmd).await
}

/// Captures one frame in the cheapest still format the host offers.
pub async fn capture_frame(target: ScreenTarget<'_>) -> Option<Frame> {
    let (cmd, mime) = match target {
        ScreenTarget::X11 { display } => (
            import_cmd(display, &["-quality", "70", "jpeg:-"]),
            "image/jpeg",
        ),
        ScreenTarget::Adb { serial } => (screencap_cmd(serial), "image/png"),
    };
    let bytes = run_capture(cmd).await?;
    Some(Frame { mime, bytes })
}

fn import_cmd(display: &str, output: &[&str]) -> Command {
    let mut c = Command::new("import");
    c.args(["-window", "root"])
        .args(output)
        .env("DISPLAY", display);
    c
}

fn screencap_cmd(serial: &str) -> Command {
    let mut c = Command::new("adb");
    c.args(["-s", serial, "exec-out", "screencap", "-p"]);
    c
}

async fn run_capture(mut cmd: Command) -> Option<Vec<u8>> {
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(SCREEN_CMD_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    (out.status.success() && !out.stdout.is_empty()).then_some(out.stdout)
}

/// Returns the device command arguments for one input, or `None` when the input is rejected.
pub fn input_args(target: ScreenTarget<'_>, input: ScreenInput<'_>) -> Option<Vec<String>> {
    match target {
        ScreenTarget::X11 { .. } => x11_input_args(input),
        ScreenTarget::Adb { serial } => {
            let mut args = adb_input_prefix(serial);
            args.extend(adb_input_args(input)?);
            Some(args)
        }
    }
}

fn x11_input_args(input: ScreenInput<'_>) -> Option<Vec<String>> {
    let args = match input {
        ScreenInput::Click { x, y } => vec![
            "mousemove".into(),
            x.to_string(),
            y.to_string(),
            "click".into(),
            "1".into(),
        ],
        ScreenInput::Key(key) => {
            is_safe_keysym(key).then_some(())?;
            vec!["key".into(), "--".into(), key.into()]
        }
        ScreenInput::Text(text) => {
            is_typable_text(text).then_some(())?;
            ["type", "--delay", "20", "--", text]
                .map(String::from)
                .to_vec()
        }
    };
    Some(args)
}

fn adb_input_args(input: ScreenInput<'_>) -> Option<Vec<String>> {
    let args = match input {
        ScreenInput::Click { x, y } => vec!["tap".into(), x.to_string(), y.to_string()],
        ScreenInput::Key(key) => vec!["keyevent".into(), android_keycode(key)?.into()],
        ScreenInput::Text(text) => vec!["text".into(), adb_text_arg(text)?],
    };
    Some(args)
}

/// Sends one input to the host screen and reports whether the command succeeded.
pub async fn send_input(target: ScreenTarget<'_>, args: &[String]) -> bool {
    let mut cmd = match target {
        ScreenTarget::X11 { display } => {
            let mut c = Command::new("xdotool");
            c.env("DISPLAY", display);
            c
        }
        ScreenTarget::Adb { .. } => Command::new("adb"),
    };
    cmd.args(args).kill_on_drop(true);
    tokio::time::timeout(SCREEN_CMD_TIMEOUT, cmd.status())
        .await
        .is_ok_and(|s| s.is_ok_and(|s| s.success()))
}

pub(crate) fn adb_input_prefix(serial: &str) -> Vec<String> {
    ["-s", serial, "shell", "input"].map(String::from).to_vec()
}

fn is_safe_keysym(raw: &str) -> bool {
    !raw.is_empty()
        && !raw.starts_with('-')
        && raw.len() <= 32
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+'))
}

fn is_typable_text(text: &str) -> bool {
    !text.is_empty()
        && text.chars().count() <= MAX_TYPED_CHARS
        && !text.chars().any(char::is_control)
}

/// Encodes text for `input text`; the device shell re-splits it, so only shell-inert ASCII passes.
pub fn adb_text_arg(text: &str) -> Option<String> {
    let inert = |c: char| c.is_ascii_alphanumeric() || " @+,./:=_-".contains(c);
    let ok = !text.is_empty()
        && !text.starts_with('-')
        && text.chars().count() <= MAX_ADB_TEXT_CHARS
        && text.chars().all(inert);
    ok.then(|| text.replace(' ', "%s"))
}

/// Maps console key names to Android key codes; Escape acts as Back on the device.
pub fn android_keycode(key: &str) -> Option<&'static str> {
    let code = match key {
        "Return" | "Enter" => "KEYCODE_ENTER",
        "Escape" | "Back" => "KEYCODE_BACK",
        "BackSpace" => "KEYCODE_DEL",
        "Tab" => "KEYCODE_TAB",
        "Home" => "KEYCODE_HOME",
        "Up" => "KEYCODE_DPAD_UP",
        "Down" => "KEYCODE_DPAD_DOWN",
        "Left" => "KEYCODE_DPAD_LEFT",
        "Right" => "KEYCODE_DPAD_RIGHT",
        _ => return None,
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_input_by_host_kind() {
        let mut cfg = CymothoaConfig::default();
        let x11 = screen_target(&cfg);
        assert_eq!(
            input_args(x11, ScreenInput::Click { x: 3, y: 4 }),
            Some(
                vec!["mousemove", "3", "4", "click", "1"]
                    .into_iter()
                    .map(String::from)
                    .collect()
            )
        );
        assert_eq!(input_args(x11, ScreenInput::Key("-x")), None);

        cfg.host.kind = HostKind::Watch;
        let adb = screen_target(&cfg);
        let tap = input_args(adb, ScreenInput::Click { x: 240, y: 662 }).expect("tap");
        assert_eq!(tap[tap.len() - 3..], ["tap", "240", "662"]);
        assert_eq!(&tap[..2], ["-s", cfg.watch.adb_serial.as_str()]);
        let back = input_args(adb, ScreenInput::Key("Escape")).expect("back");
        assert_eq!(back.last().map(String::as_str), Some("KEYCODE_BACK"));
        assert_eq!(input_args(adb, ScreenInput::Key("F13")), None);
        assert_eq!(input_args(adb, ScreenInput::Key("KEYCODE_POWER")), None);
    }

    #[test]
    fn typed_text_stays_an_argument_on_both_hosts() {
        let mut cfg = CymothoaConfig::default();
        let x11 = screen_target(&cfg);
        let typed = input_args(x11, ScreenInput::Text("-你好 world")).expect("type");
        assert_eq!(typed[typed.len() - 2..], ["--", "-你好 world"]);
        assert_eq!(input_args(x11, ScreenInput::Text("a\nb")), None);
        assert_eq!(input_args(x11, ScreenInput::Text(&"x".repeat(257))), None);

        cfg.host.kind = HostKind::Watch;
        let adb = screen_target(&cfg);
        let typed = input_args(adb, ScreenInput::Text("me@a.b 1")).expect("text");
        assert_eq!(typed[typed.len() - 2..], ["text", "me@a.b%s1"]);
        for hostile in ["a;reboot", "$(id)", "a`b`", "-e", "x*", "~", "50%s", "中文"] {
            assert_eq!(adb_text_arg(hostile), None, "{hostile}");
        }
    }
}
