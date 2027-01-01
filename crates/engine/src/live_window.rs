//! Tells live messages from the ones sent while the account was offline.

use serde_json::Value;

use crate::decode::message_time_ms;

/// Hosts stamp whole seconds of server time, which may differ from the local clock.
const CLOCK_SLACK_MS: i64 = 10_000;
/// Bounds the backlog after a drop the host never signalled.
const MAX_LIVE_AGE_MS: i64 = 10 * 60 * 1000;

#[derive(Debug, Default)]
pub(crate) struct LiveWindow {
    online_since_ms: Option<i64>,
    backlog_noted: bool,
}

impl LiveWindow {
    /// Keeps the first moment of the current online period.
    pub(crate) fn track(&mut self, online: bool, now_ms: i64) {
        if !online {
            *self = Self::default();
        } else if self.online_since_ms.is_none() {
            self.online_since_ms = Some(now_ms);
        }
    }

    /// A record without a time never counts as live.
    pub(crate) fn contains(&self, raw: &Value, now_ms: i64) -> bool {
        let online_since = self.online_since_ms.unwrap_or(now_ms) - CLOCK_SLACK_MS;
        let oldest = online_since.max(now_ms - MAX_LIVE_AGE_MS);
        message_time_ms(raw).is_some_and(|sent| sent >= oldest)
    }

    /// True for the first missed message of an online period, so a backlog logs one line.
    pub(crate) fn note_backlog(&mut self) -> bool {
        !std::mem::replace(&mut self.backlog_noted, true)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const NOON: i64 = 1_760_000_000_000;
    const MINUTE: i64 = 60_000;

    fn sent_at(ms: i64) -> Value {
        json!({ "msgTime": (ms / 1000).to_string() })
    }

    #[test]
    fn messages_sent_before_the_account_came_online_are_not_live() {
        let mut window = LiveWindow::default();
        window.track(true, NOON);
        window.track(true, NOON + MINUTE);
        let now = NOON + 2 * MINUTE;
        assert!(!window.contains(&sent_at(NOON - 20_000), now));
        assert!(window.contains(&sent_at(NOON - 5_000), now));
        assert!(window.contains(&sent_at(NOON + 1_000), now));
    }

    #[test]
    fn every_drop_starts_a_new_online_period() {
        let mut window = LiveWindow::default();
        window.track(true, NOON);
        window.track(false, NOON + MINUTE);
        window.track(true, NOON + 5 * MINUTE);
        let now = NOON + 6 * MINUTE;
        assert!(!window.contains(&sent_at(NOON + 2 * MINUTE), now));
        assert!(window.contains(&sent_at(NOON + 5 * MINUTE), now));
    }

    #[test]
    fn old_messages_of_an_unnoticed_drop_are_not_live() {
        let mut window = LiveWindow::default();
        window.track(true, NOON);
        let now = NOON + 60 * MINUTE;
        assert!(!window.contains(&sent_at(now - 11 * MINUTE), now));
        assert!(window.contains(&sent_at(now - 9 * MINUTE), now));
    }

    #[test]
    fn while_offline_only_messages_sent_just_now_are_live() {
        let window = LiveWindow::default();
        assert!(window.contains(&sent_at(NOON - 2_000), NOON));
        assert!(!window.contains(&sent_at(NOON - MINUTE), NOON));
        assert!(!window.contains(&json!({}), NOON));
    }

    #[test]
    fn a_backlog_is_noted_once_per_online_period() {
        let mut window = LiveWindow::default();
        window.track(true, NOON);
        assert!(window.note_backlog());
        assert!(!window.note_backlog());
        window.track(false, NOON);
        window.track(true, NOON);
        assert!(window.note_backlog());
    }
}
