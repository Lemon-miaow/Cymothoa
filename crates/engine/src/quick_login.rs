use std::time::{Duration, Instant};

use bridge::{BridgeError, BridgeEvent, BridgeHandle, RpcCall};
use control::{HostConfig, LoginAccount};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::host_result::host_rejection;

/// Lets a host that signs in by itself, or a person with a phone, go first.
const START_DELAY: Duration = Duration::from_secs(15);
const LIST_TIMEOUT: Duration = Duration::from_secs(15);
const LOGIN_DEADLINE: Duration = Duration::from_secs(60);

/// Which saved account the engine signs in once after each host start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AutoLogin {
    Off,
    #[default]
    OnlyAccount,
    Account(u64),
}

impl From<&HostConfig> for AutoLogin {
    fn from(host: &HostConfig) -> Self {
        match (host.auto_login, host.auto_login_uin) {
            (false, _) => Self::Off,
            (true, None) => Self::OnlyAccount,
            (true, Some(uin)) => Self::Account(uin),
        }
    }
}

#[derive(Debug)]
enum Attempt {
    /// The host took the request, and only its sign-in event proves success.
    Requested,
    /// No account is saved, or the host went away.
    Abandoned,
    Failed(String),
}

#[derive(Debug, Default)]
enum Phase {
    #[default]
    Idle,
    Waiting(Instant),
    /// Dropping the receiver cancels the attempt.
    Trying {
        attempt: oneshot::Receiver<Attempt>,
        deadline: Instant,
    },
    Done,
}

/// Runs at most one automatic quick login per host connection.
#[derive(Debug, Default)]
pub(crate) struct AutoLoginRun {
    choice: AutoLogin,
    phase: Phase,
}

impl AutoLoginRun {
    pub(crate) fn new(choice: AutoLogin) -> Self {
        Self {
            choice,
            phase: Phase::Idle,
        }
    }

    pub(crate) fn observe(&mut self, event: &BridgeEvent, now: Instant) {
        match event {
            BridgeEvent::Hello { .. } => self.phase = Phase::Idle,
            BridgeEvent::LoginConnected { fresh } => self.reach_login_page(*fresh, now),
            BridgeEvent::QrScanned
            | BridgeEvent::LoginReady { .. }
            | BridgeEvent::KickedOffline { .. }
            | BridgeEvent::Disconnected => self.stand_down(),
            _ => {}
        }
    }

    /// Schedules the attempt when nobody has tried to sign in since the host started.
    fn reach_login_page(&mut self, fresh: bool, now: Instant) {
        if fresh && self.choice != AutoLogin::Off && matches!(self.phase, Phase::Idle) {
            self.phase = Phase::Waiting(now + START_DELAY);
        }
    }

    /// Gives up for this connection, cancelling an attempt in flight.
    pub(crate) fn stand_down(&mut self) {
        self.phase = Phase::Done;
    }

    /// Starts the attempt once due, and returns the reason when it has failed.
    pub(crate) fn advance(&mut self, bridge: &BridgeHandle, now: Instant) -> Option<String> {
        match &mut self.phase {
            Phase::Waiting(due) if now >= *due => {
                self.phase = Phase::Trying {
                    attempt: spawn_attempt(bridge, self.choice),
                    deadline: now + LOGIN_DEADLINE,
                };
                None
            }
            Phase::Trying { attempt, deadline } => {
                let failure = match attempt.try_recv() {
                    Ok(Attempt::Failed(reason)) => Some(reason),
                    Ok(Attempt::Abandoned) => None,
                    _ if now >= *deadline => Some("宿主在 60 秒内没有完成登录".into()),
                    _ => return None,
                };
                self.phase = Phase::Done;
                failure
            }
            Phase::Idle | Phase::Waiting(_) | Phase::Done => None,
        }
    }
}

fn spawn_attempt(bridge: &BridgeHandle, choice: AutoLogin) -> oneshot::Receiver<Attempt> {
    let bridge = bridge.clone();
    let (attempt_tx, attempt_rx) = oneshot::channel();
    tokio::spawn(run_attempt(bridge, choice, attempt_tx));
    attempt_rx
}

async fn run_attempt(
    bridge: BridgeHandle,
    choice: AutoLogin,
    mut attempt_tx: oneshot::Sender<Attempt>,
) {
    tokio::select! {
        attempt = try_quick_login(&bridge, choice) => { let _ = attempt_tx.send(attempt); }
        () = attempt_tx.closed() => {}
    }
}

async fn try_quick_login(bridge: &BridgeHandle, choice: AutoLogin) -> Attempt {
    let list = match bridge.call(RpcCall::GetLoginList, LIST_TIMEOUT).await {
        Ok(list) => list,
        Err(e) => return call_failure(&e),
    };
    if let Some(reason) = host_rejection(&list) {
        return Attempt::Failed(reason);
    }
    let uin = match choose_account(choice, &saved_accounts(&list)) {
        Ok(Some(uin)) => uin,
        Ok(None) => return Attempt::Abandoned,
        Err(reason) => return Attempt::Failed(reason.into()),
    };
    eprintln!("auto login: signing in the saved account");
    let call = RpcCall::QuickLogin { uin };
    match bridge.call(call, LOGIN_DEADLINE).await {
        Ok(reply) => refusal(&reply).map_or(Attempt::Requested, Attempt::Failed),
        Err(e) => call_failure(&e),
    }
}

fn call_failure(err: &BridgeError) -> Attempt {
    match err {
        BridgeError::Disconnected => Attempt::Abandoned,
        other => Attempt::Failed(other.to_string()),
    }
}

/// Picks the account to sign in; `None` means that none was ever saved.
fn choose_account(
    choice: AutoLogin,
    saved: &[LoginAccount],
) -> Result<Option<String>, &'static str> {
    let wanted = match choice {
        AutoLogin::Off => return Ok(None),
        AutoLogin::OnlyAccount => None,
        AutoLogin::Account(uin) => Some(uin.to_string()),
    };
    if wanted.is_none() && saved.is_empty() {
        return Ok(None);
    }
    let mut usable = saved
        .iter()
        .filter(|a| a.quick_login && wanted.as_ref().is_none_or(|uin| *uin == a.uin));
    match (usable.next(), usable.next()) {
        (Some(account), None) => Ok(Some(account.uin.clone())),
        (Some(_), Some(_)) => Err("保存的账号不止一个，需要用 host.auto_login_uin 指定其中一个"),
        (None, _) if wanted.is_some() => {
            Err("host.auto_login_uin 指定的账号未保存或不支持快捷登录")
        }
        (None, _) => Err("保存的账号都不支持快捷登录"),
    }
}

/// Reads the accounts a `GetLoginList` reply offers.
pub(crate) fn saved_accounts(reply: &Value) -> Vec<LoginAccount> {
    let items = reply
        .get("LocalLoginInfoList")
        .and_then(Value::as_array)
        .or_else(|| reply.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default();
    items.iter().filter_map(saved_account).collect()
}

fn saved_account(item: &Value) -> Option<LoginAccount> {
    let text = |key: &str| item.get(key).and_then(Value::as_str);
    Some(LoginAccount {
        uin: text("uin")?.into(),
        nickname: text("nickName").unwrap_or_default().into(),
        quick_login: item.get("isQuickLogin").and_then(Value::as_bool) == Some(true),
    })
}

/// Reads a refused quick login; the desktop host sends its code as text.
fn refusal(reply: &Value) -> Option<String> {
    let text = |path: &str| {
        let text = reply.pointer(path).and_then(Value::as_str);
        text.filter(|s| !s.is_empty())
    };
    let code = text("/result").filter(|code| *code != "0");
    text("/loginErrorInfo/errMsg")
        .map(str::to_owned)
        .or_else(|| code.map(|code| format!("宿主返回码 {code}")))
        .or_else(|| host_rejection(reply))
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::media::tests::{RpcLog, rpc_bridge};

    fn saved(uin: &str, quick_login: bool) -> LoginAccount {
        LoginAccount {
            uin: uin.into(),
            nickname: String::new(),
            quick_login,
        }
    }

    fn listed_accounts() -> Value {
        json!({ "result": 0, "LocalLoginInfoList": [
            { "uin": "10001", "nickName": "bot", "isQuickLogin": true },
            { "uin": "10002", "nickName": "old", "isQuickLogin": false },
        ] })
    }

    fn accepting_host(call: &RpcCall) -> Value {
        match call {
            RpcCall::GetLoginList => listed_accounts(),
            _ => json!({ "result": "0", "loginErrorInfo": { "errMsg": "" } }),
        }
    }

    pub(crate) fn refusing_host(call: &RpcCall) -> Value {
        match call {
            RpcCall::GetLoginList => listed_accounts(),
            _ => json!({ "result": "1", "loginErrorInfo": { "errMsg": "expired" } }),
        }
    }

    fn quick_logins(log: &RpcLog) -> Vec<String> {
        let calls = log.lock().expect("log");
        let uins = calls.iter().filter_map(|call| match call {
            RpcCall::QuickLogin { uin } => Some(uin.clone()),
            _ => None,
        });
        uins.collect()
    }

    /// Opens a fresh login page and starts the attempt that follows it.
    async fn started_run(
        label: &str,
        host: fn(&RpcCall) -> Value,
        now: Instant,
    ) -> (AutoLoginRun, BridgeHandle, RpcLog, Vec<JoinHandle<()>>) {
        let (bridge, log, tasks) = rpc_bridge(label, host).await;
        let mut run = AutoLoginRun::new(AutoLogin::OnlyAccount);
        run.reach_login_page(true, now);
        let early = now + START_DELAY.saturating_sub(Duration::from_secs(1));
        assert_eq!(run.advance(&bridge, early), None);
        assert!(matches!(run.phase, Phase::Waiting(_)), "started too early");
        assert_eq!(run.advance(&bridge, now + START_DELAY), None);
        (run, bridge, log, tasks)
    }

    async fn let_host_answer() {
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    #[test]
    fn the_setting_picks_off_the_only_account_or_a_named_one() {
        let choice = |auto_login, auto_login_uin| {
            AutoLogin::from(&HostConfig {
                auto_login,
                auto_login_uin,
                ..HostConfig::default()
            })
        };
        assert_eq!(choice(true, None), AutoLogin::OnlyAccount);
        assert_eq!(choice(true, Some(10001)), AutoLogin::Account(10001));
        assert_eq!(choice(false, Some(10001)), AutoLogin::Off);
    }

    #[test]
    fn several_usable_accounts_are_never_guessed_between() {
        let both = [saved("10001", true), saved("10002", true)];
        assert!(choose_account(AutoLogin::OnlyAccount, &both).is_err());
        let named = choose_account(AutoLogin::Account(10002), &both);
        assert_eq!(named, Ok(Some("10002".into())));

        let one = [saved("10001", true), saved("10002", false)];
        let only = choose_account(AutoLogin::OnlyAccount, &one);
        assert_eq!(only, Ok(Some("10001".into())));
        for absent in [10002, 10003] {
            assert!(choose_account(AutoLogin::Account(absent), &one).is_err());
        }
    }

    #[test]
    fn a_first_start_without_saved_accounts_is_no_failure() {
        assert_eq!(choose_account(AutoLogin::OnlyAccount, &[]), Ok(None));
        let expired = [saved("10001", false)];
        assert!(choose_account(AutoLogin::OnlyAccount, &expired).is_err());
        assert!(choose_account(AutoLogin::Account(10001), &[]).is_err());
    }

    #[test]
    fn refusals_are_read_from_both_hosts() {
        for accepted in [
            json!({ "result": "0", "loginErrorInfo": { "errMsg": "" } }),
            json!({ "result": 0 }),
            Value::Null,
        ] {
            assert_eq!(refusal(&accepted), None, "{accepted}");
        }
        for (refused, reason) in [
            (
                refusing_host(&RpcCall::QuickLogin { uin: "1".into() }),
                "expired",
            ),
            (json!({ "result": "7" }), "宿主返回码 7"),
            (json!({ "result": 7, "errMsg": "busy" }), "busy"),
        ] {
            assert_eq!(refusal(&refused).as_deref(), Some(reason), "{refused}");
        }
    }

    #[tokio::test]
    async fn the_only_usable_account_is_signed_in_once_and_silence_is_one_failure() {
        let t0 = Instant::now();
        let (mut run, bridge, log, tasks) = started_run("auto_once", accepting_host, t0).await;
        let_host_answer().await;
        let deadline = t0 + START_DELAY + LOGIN_DEADLINE;
        assert_eq!(
            run.advance(&bridge, deadline - Duration::from_secs(1)),
            None
        );
        assert!(run.advance(&bridge, deadline).is_some());

        for hour in 1..=3 {
            let later = deadline + Duration::from_secs(hour * 3600);
            run.reach_login_page(true, later);
            assert_eq!(run.advance(&bridge, later + START_DELAY), None);
            let_host_answer().await;
        }
        assert_eq!(quick_logins(&log), ["10001"]);
        tasks.iter().for_each(JoinHandle::abort);
    }

    #[tokio::test]
    async fn a_refusal_is_reported_without_waiting_for_the_deadline() {
        let t0 = Instant::now();
        let (mut run, bridge, log, tasks) = started_run("auto_refused", refusing_host, t0).await;
        let_host_answer().await;
        let at = t0 + START_DELAY + Duration::from_secs(1);
        assert_eq!(run.advance(&bridge, at).as_deref(), Some("expired"));
        assert_eq!(run.advance(&bridge, at + LOGIN_DEADLINE), None);
        assert_eq!(quick_logins(&log), ["10001"]);
        tasks.iter().for_each(JoinHandle::abort);
    }

    #[tokio::test]
    async fn standing_down_during_the_account_query_stops_the_login() {
        let t0 = Instant::now();
        let (mut run, bridge, log, tasks) = started_run("auto_scan", accepting_host, t0).await;
        run.stand_down();
        let_host_answer().await;
        assert_eq!(
            run.advance(&bridge, t0 + START_DELAY + LOGIN_DEADLINE),
            None
        );
        assert!(quick_logins(&log).is_empty());
        tasks.iter().for_each(JoinHandle::abort);
    }

    #[test]
    fn a_used_login_page_or_the_off_setting_schedules_nothing() {
        let now = Instant::now();
        for (choice, fresh) in [
            (AutoLogin::OnlyAccount, false),
            (AutoLogin::Account(10001), false),
            (AutoLogin::Off, true),
        ] {
            let mut run = AutoLoginRun::new(choice);
            run.reach_login_page(fresh, now);
            assert!(matches!(run.phase, Phase::Idle), "{choice:?}");
        }
    }
}
