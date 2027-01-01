//! Decides from host signals when the logged-in account counts as offline.

use std::time::{Duration, Instant};

use bridge::BridgeEvent;
use control::LoginStateView;

/// Short drops and host restarts usually recover within this time.
const OFFLINE_GRACE: Duration = Duration::from_secs(60);
const TRIAL_SEND_INTERVAL: Duration = Duration::from_secs(30);
const HOST_STATUS_OFFLINE: i64 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OfflineCause {
    HostGone,
    SessionGone,
    LinkLost,
    StatusOffline,
}

impl OfflineCause {
    pub(crate) fn tag(self) -> &'static str {
        match self {
            Self::HostGone => "host_gone",
            Self::SessionGone => "session_gone",
            Self::LinkLost => "link_lost",
            Self::StatusOffline => "status_offline",
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::HostGone => "宿主进程已断开，一分钟内没有恢复",
            Self::SessionGone => "登录会话已失效，一分钟内没有恢复",
            Self::LinkLost => "与服务器的连接已断开，一分钟内没有恢复",
            Self::StatusOffline => "账号状态已变为离线，一分钟内没有恢复",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PresenceChange {
    WentOffline(OfflineCause),
    CameBack,
}

#[derive(Debug, Default)]
struct Signals {
    link_lost: bool,
    kernel_offline: bool,
    status_offline: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Presence {
    signals: Signals,
    had_session: bool,
    down_since: Option<Instant>,
    offline: bool,
    last_trial: Option<Instant>,
}

impl Presence {
    pub(crate) fn observe(&mut self, event: &BridgeEvent) {
        match event {
            BridgeEvent::LoginConnected { .. } => self.signals.link_lost = false,
            BridgeEvent::LoginDisconnected => self.signals.link_lost = true,
            BridgeEvent::OnlineStatus { online } => self.signals.kernel_offline = !online,
            BridgeEvent::SelfStatus { status } => {
                self.signals.status_offline = *status == HOST_STATUS_OFFLINE;
            }
            BridgeEvent::Hello { .. }
            | BridgeEvent::LoginReady { .. }
            | BridgeEvent::RecvMsg { .. } => self.clear_signals(),
            _ => {}
        }
    }

    /// A delivered message outweighs any earlier offline signal.
    pub(crate) fn clear_signals(&mut self) {
        self.signals = Signals::default();
    }

    /// The caller reports an explicit logout itself, so the grace period must not report it again.
    pub(crate) fn logged_out(&mut self) {
        self.clear_signals();
        self.had_session = true;
        self.offline = true;
    }

    pub(crate) fn review(
        &mut self,
        login: &LoginStateView,
        now: Instant,
    ) -> Option<PresenceChange> {
        self.had_session |= login.session_ready;
        let Some(cause) = self.cause(login) else {
            self.down_since = None;
            self.last_trial = None;
            return std::mem::take(&mut self.offline).then_some(PresenceChange::CameBack);
        };
        if !self.had_session || self.offline {
            return None;
        }
        let since = *self.down_since.get_or_insert(now);
        if now.duration_since(since) < OFFLINE_GRACE {
            return None;
        }
        self.offline = true;
        Some(PresenceChange::WentOffline(cause))
    }

    /// Unlike [`Self::review`], this answers at once, without the grace period.
    pub(crate) fn is_up(&self, login: &LoginStateView) -> bool {
        self.cause(login).is_none()
    }

    /// While offline, one send per interval still goes out, so a wrong verdict corrects itself.
    pub(crate) fn admits_send(&mut self, now: Instant) -> bool {
        if !self.offline {
            return true;
        }
        let due = self
            .last_trial
            .is_none_or(|last| now.duration_since(last) >= TRIAL_SEND_INTERVAL);
        if due {
            self.last_trial = Some(now);
        }
        due
    }

    fn cause(&self, login: &LoginStateView) -> Option<OfflineCause> {
        if !login.connected {
            return Some(OfflineCause::HostGone);
        }
        if !login.session_ready {
            return Some(OfflineCause::SessionGone);
        }
        if self.signals.link_lost {
            return Some(OfflineCause::LinkLost);
        }
        (self.signals.kernel_offline || self.signals.status_offline)
            .then_some(OfflineCause::StatusOffline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALMOST: Duration = Duration::from_secs(59);
    const KERNEL_OFFLINE: BridgeEvent = BridgeEvent::OnlineStatus { online: false };
    const STATUS_OFFLINE: BridgeEvent = BridgeEvent::SelfStatus { status: 20 };

    fn ready() -> LoginStateView {
        LoginStateView {
            connected: true,
            session_ready: true,
            ..LoginStateView::default()
        }
    }

    fn online_at(now: Instant) -> Presence {
        let mut presence = Presence::default();
        assert_eq!(presence.review(&ready(), now), None);
        presence
    }

    fn went(cause: OfflineCause) -> Option<PresenceChange> {
        Some(PresenceChange::WentOffline(cause))
    }

    #[test]
    fn each_signal_counts_only_after_the_grace_period() {
        let signals = [
            (BridgeEvent::LoginDisconnected, OfflineCause::LinkLost),
            (KERNEL_OFFLINE, OfflineCause::StatusOffline),
            (STATUS_OFFLINE, OfflineCause::StatusOffline),
        ];
        for (signal, cause) in signals {
            let start = Instant::now();
            let mut presence = online_at(start);
            presence.observe(&signal);
            assert_eq!(presence.review(&ready(), start), None);
            assert_eq!(presence.review(&ready(), start + ALMOST), None);
            let due = start + OFFLINE_GRACE;
            assert_eq!(presence.review(&ready(), due), went(cause));
            assert_eq!(presence.review(&ready(), due + OFFLINE_GRACE), None);
        }
    }

    #[test]
    fn a_short_drop_restarts_the_grace_period() {
        let start = Instant::now();
        let mut presence = online_at(start);
        presence.observe(&BridgeEvent::LoginDisconnected);
        assert_eq!(presence.review(&ready(), start), None);
        presence.observe(&BridgeEvent::LoginConnected { fresh: false });
        assert_eq!(presence.review(&ready(), start + ALMOST), None);
        presence.observe(&BridgeEvent::LoginDisconnected);
        let again = start + OFFLINE_GRACE;
        assert_eq!(presence.review(&ready(), again), None);
        assert_eq!(presence.review(&ready(), again + ALMOST), None);
    }

    #[test]
    fn losing_the_host_or_session_is_reported_with_its_own_cause() {
        let cases = [
            (false, OfflineCause::HostGone),
            (true, OfflineCause::SessionGone),
        ];
        for (connected, cause) in cases {
            let start = Instant::now();
            let mut presence = online_at(start);
            let login = LoginStateView {
                connected,
                ..LoginStateView::default()
            };
            assert_eq!(presence.review(&login, start), None);
            assert_eq!(presence.review(&login, start + OFFLINE_GRACE), went(cause));
        }
    }

    #[test]
    fn an_account_that_never_logged_in_is_not_reported() {
        let start = Instant::now();
        let mut presence = Presence::default();
        let waiting = LoginStateView::default();
        assert_eq!(presence.review(&waiting, start), None);
        assert_eq!(presence.review(&waiting, start + OFFLINE_GRACE * 2), None);
    }

    #[test]
    fn an_account_already_down_when_the_engine_starts_is_reported() {
        let start = Instant::now();
        let mut presence = Presence::default();
        presence.observe(&BridgeEvent::LoginDisconnected);
        assert_eq!(presence.review(&ready(), start), None);
        assert_eq!(
            presence.review(&ready(), start + OFFLINE_GRACE),
            went(OfflineCause::LinkLost)
        );
    }

    #[test]
    fn a_logout_is_not_reported_twice_and_the_next_login_clears_it() {
        let start = Instant::now();
        let mut presence = online_at(start);
        presence.logged_out();
        let waiting = LoginStateView {
            connected: true,
            ..LoginStateView::default()
        };
        assert_eq!(presence.review(&waiting, start), None);
        assert_eq!(presence.review(&waiting, start + OFFLINE_GRACE * 2), None);
        let back = presence.review(&ready(), start + OFFLINE_GRACE * 3);
        assert_eq!(back, Some(PresenceChange::CameBack));
    }

    #[test]
    fn a_message_or_a_fresh_login_ends_the_offline_state() {
        let fresh = [
            BridgeEvent::RecvMsg {
                raw: serde_json::Value::Null,
            },
            BridgeEvent::Hello { protocol: 1 },
            BridgeEvent::LoginReady {
                uin: "10001".into(),
                uid: "u_self".into(),
            },
        ];
        for event in fresh {
            let start = Instant::now();
            let mut presence = online_at(start);
            for signal in [
                BridgeEvent::LoginDisconnected,
                KERNEL_OFFLINE,
                STATUS_OFFLINE,
            ] {
                presence.observe(&signal);
            }
            presence.review(&ready(), start);
            presence.review(&ready(), start + OFFLINE_GRACE);
            presence.observe(&event);
            let back = presence.review(&ready(), start + OFFLINE_GRACE);
            assert_eq!(back, Some(PresenceChange::CameBack));
        }
    }

    #[test]
    fn other_self_statuses_keep_the_account_online() {
        let start = Instant::now();
        let mut presence = online_at(start);
        for status in [10, 30, 40, 50, 60, 70] {
            presence.observe(&STATUS_OFFLINE);
            presence.observe(&BridgeEvent::SelfStatus { status });
            presence.review(&ready(), start);
            assert_eq!(presence.review(&ready(), start + OFFLINE_GRACE), None);
        }
    }

    #[test]
    fn offline_accounts_admit_one_trial_send_per_interval() {
        let start = Instant::now();
        let mut presence = online_at(start);
        assert!(presence.admits_send(start) && presence.admits_send(start));
        presence.logged_out();
        assert!(presence.admits_send(start));
        assert!(!presence.admits_send(start + TRIAL_SEND_INTERVAL - Duration::from_secs(1)));
        assert!(presence.admits_send(start + TRIAL_SEND_INTERVAL));
        assert!(!presence.admits_send(start + TRIAL_SEND_INTERVAL));
    }
}
