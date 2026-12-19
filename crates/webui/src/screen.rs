use std::time::Duration;

use control::{CymothoaConfig, HostKind};
use tokio::process::Command;

const SCREEN_CMD_TIMEOUT: Duration = Duration::from_secs(5);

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

/// Captures one PNG frame of the host screen.
pub async fn capture_png(target: ScreenTarget<'_>) -> Option<Vec<u8>> {
    let mut cmd = match target {
        ScreenTarget::X11 { display } => {
            let mut c = Command::new("import");
            c.args(["-window", "root", "png:-"]).env("DISPLAY", display);
            c
        }
        ScreenTarget::Adb { serial } => {
            let mut c = Command::new("adb");
            c.args(["-s", serial, "exec-out", "screencap", "-p"]);
            c
        }
    };
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(SCREEN_CMD_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    (out.status.success() && !out.stdout.is_empty()).then_some(out.stdout)
}

/// Returns the device command arguments for one input, or `None` for an unsupported key.
pub fn input_args(target: ScreenTarget<'_>, input: ScreenInput<'_>) -> Option<Vec<String>> {
    let args: Vec<String> = match (target, input) {
        (ScreenTarget::X11 { .. }, ScreenInput::Click { x, y }) => {
            vec![
                "mousemove".into(),
                x.to_string(),
                y.to_string(),
                "click".into(),
                "1".into(),
            ]
        }
        (ScreenTarget::X11 { .. }, ScreenInput::Key(key)) => {
            is_safe_keysym(key).then_some(())?;
            vec!["key".into(), "--".into(), key.into()]
        }
        (ScreenTarget::Adb { serial }, ScreenInput::Click { x, y }) => {
            let mut v = adb_input_prefix(serial);
            v.extend(["tap".into(), x.to_string(), y.to_string()]);
            v
        }
        (ScreenTarget::Adb { serial }, ScreenInput::Key(key)) => {
            let mut v = adb_input_prefix(serial);
            v.extend(["keyevent".into(), android_keycode(key)?.into()]);
            v
        }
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

fn adb_input_prefix(serial: &str) -> Vec<String> {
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
}
