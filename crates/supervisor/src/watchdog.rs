use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use control::{CymothoaConfig, HostKind};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::{Instant, sleep, timeout};

use crate::error::SupervisorError;
use crate::host_version::{
    HostVersionCheck, VERIFIED_HOST_VERSIONS, check_host_version, host_versions_config,
};
use crate::logs::LogRing;
use crate::slot::{RuntimeSlot, SlotAccess, assemble_runtime_slot, contains_forbidden_keyword};
use crate::version_lock::clear_ready_version;
use crate::watch_host::run_watch_supervisor;

const RESTART_BACKOFF: Duration = Duration::from_secs(2);
const SOCKET_WAIT_REPORT_INTERVAL: Duration = Duration::from_secs(10);
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(5);
const RELAUNCH_ADOPT_WINDOW: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const MAX_LOG_LINE_BYTES: usize = 8 * 1024;

/// Environment variable through which the supervisor hands the engine its bridge socket path.
pub const BRIDGE_SOCK_ENV: &str = "APP_BRIDGE_SOCK";

pub struct SupervisorRuntime {
    pub config: CymothoaConfig,
    pub config_path: Option<PathBuf>,
    pub self_bin: PathBuf,
    pub control_sock: PathBuf,
    pub logs: LogRing,
}

pub(crate) struct SlotGuard(pub(crate) RuntimeSlot);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.0.cleanup();
    }
}

enum HostProcess {
    Child(Child),
    Adopted(u32),
}

/// Supervises engine and host processes independently so engine restarts keep the host alive.
pub async fn run_supervisor(
    rt: SupervisorRuntime,
    shutdown: watch::Receiver<bool>,
) -> Result<(), SupervisorError> {
    match rt.config.host.kind {
        HostKind::Desktop => run_desktop_supervisor(rt, shutdown).await,
        HostKind::Watch => run_watch_supervisor(rt, shutdown).await,
    }
}

async fn run_desktop_supervisor(
    rt: SupervisorRuntime,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), SupervisorError> {
    validate_host_paths(&rt.config)?;
    let slot = SlotGuard(assemble_runtime_slot(
        &rt.config.loader.dir,
        &rt.config.loader.slot,
        Path::new("/tmp"),
        SlotAccess::OwnerOnly,
    )?);
    apply_host_version_lock(&rt.config, &rt.logs);
    report_host_version(&rt.config, &rt.logs);

    let Some(mut engine_child) = start_engine(&rt, &slot.0, &mut shutdown).await? else {
        return Ok(());
    };
    let mut host = HostProcess::Child(spawn_host(&rt.config, &slot.0, &rt.logs)?);
    rt.logs.push("supervisor started engine and host processes");

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() { break; }
            }
            status = engine_child.wait() => {
                rt.logs.push(format!("engine exited: {status:?}; restarting"));
                sleep(RESTART_BACKOFF).await;
                engine_child = spawn_engine(&rt, &slot.0)?;
            }
            reason = wait_host_exit(&mut host) => {
                rt.logs.push(format!("host exited ({reason}); checking self-relaunch"));
                let relaunch = recover_or_relaunch_host(&rt.config, &slot.0, &rt.logs);
                match unless_shutdown(&mut shutdown, relaunch).await {
                    Some(next) => host = next?,
                    None => break,
                }
            }
        }
    }

    tokio::join!(
        terminate_host(&mut host),
        terminate_child_gracefully(&mut engine_child)
    );
    Ok(())
}

pub(crate) async fn shutdown_requested(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stop| *stop).await;
}

pub(crate) async fn unless_shutdown<T>(
    shutdown: &mut watch::Receiver<bool>,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        out = work => Some(out),
        () = shutdown_requested(shutdown) => None,
    }
}

async fn wait_host_exit(host: &mut HostProcess) -> String {
    match host {
        HostProcess::Child(child) => match child.wait().await {
            Ok(status) => status.to_string(),
            Err(err) => err.to_string(),
        },
        HostProcess::Adopted(pid) => {
            let pid_val = *pid;
            while is_pid_alive(pid_val) {
                sleep(POLL_INTERVAL).await;
            }
            format!("adopted pid {pid_val} ended")
        }
    }
}

async fn recover_or_relaunch_host(
    cfg: &CymothoaConfig,
    slot: &RuntimeSlot,
    logs: &LogRing,
) -> Result<HostProcess, SupervisorError> {
    if let Some(pid) = wait_for_self_relaunch(&cfg.host.bin, RELAUNCH_ADOPT_WINDOW).await {
        logs.push(format!("adopted self-relaunched host pid={pid}"));
        report_host_version(cfg, logs);
        return Ok(HostProcess::Adopted(pid));
    }
    apply_host_version_lock(cfg, logs);
    report_host_version(cfg, logs);
    logs.push("relaunching host process");
    Ok(HostProcess::Child(spawn_host(cfg, slot, logs)?))
}

async fn wait_for_self_relaunch(host_bin: &Path, window: Duration) -> Option<u32> {
    let uid = current_effective_uid()?;
    let deadline = Instant::now() + window;
    while Instant::now() < deadline {
        if let Some(pid) = find_main_host_pid(host_bin, uid) {
            return Some(pid);
        }
        sleep(POLL_INTERVAL).await;
    }
    None
}

fn current_effective_uid() -> Option<u32> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    parse_uid_from_proc_status(&status)
}

fn find_main_host_pid(host_bin: &Path, uid: u32) -> Option<u32> {
    let entries = fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if proc_matches_main_host(&entry.path(), host_bin, uid) {
            return Some(pid);
        }
    }
    None
}

fn proc_matches_main_host(proc_dir: &Path, host_bin: &Path, uid: u32) -> bool {
    let Ok(status) = fs::read_to_string(proc_dir.join("status")) else {
        return false;
    };
    if parse_uid_from_proc_status(&status) != Some(uid) {
        return false;
    }
    let Ok(cmdline) = fs::read(proc_dir.join("cmdline")) else {
        return false;
    };
    cmdline_is_main_host(&cmdline, host_bin)
}

/// Checks whether a NUL-separated `/proc/<pid>/cmdline` belongs to the main host process.
pub fn cmdline_is_main_host(cmdline: &[u8], host_bin: &Path) -> bool {
    let mut parts = cmdline.split(|&b| b == 0).filter(|s| !s.is_empty());
    let Some(argv0) = parts.next().and_then(|b| std::str::from_utf8(b).ok()) else {
        return false;
    };
    let target = host_bin.to_string_lossy();
    if argv0 != target.as_ref() {
        return false;
    }
    !parts.any(|arg| arg.starts_with(b"--type="))
}

fn parse_uid_from_proc_status(status: &str) -> Option<u32> {
    status
        .lines()
        .find(|line| line.starts_with("Uid:"))
        .and_then(|line| line.split_whitespace().nth(2))
        .and_then(|euid| euid.parse::<u32>().ok())
}

fn is_pid_alive(pid: u32) -> bool {
    fs::read(format!("/proc/{pid}/stat"))
        .is_ok_and(|stat| stat_is_live(&String::from_utf8_lossy(&stat)))
}

/// An exited process keeps its `/proc` entry until its parent reaps it.
fn stat_is_live(stat: &str) -> bool {
    let Some((_, after_comm)) = stat.rsplit_once(')') else {
        return false;
    };
    let state = after_comm.split_whitespace().next();
    !matches!(state, None | Some("Z" | "X"))
}

fn validate_host_paths(cfg: &CymothoaConfig) -> Result<(), SupervisorError> {
    if let Some(home) = &cfg.host.home_dir
        && contains_forbidden_keyword(home)
    {
        return Err(SupervisorError::UnsafeRuntimePath(
            home.display().to_string(),
        ));
    }
    Ok(())
}

/// Returns `None` when shutdown is requested before the bridge socket is up.
pub(crate) async fn start_engine(
    rt: &SupervisorRuntime,
    slot: &RuntimeSlot,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<Option<Child>, SupervisorError> {
    let mut engine_child = spawn_engine(rt, slot)?;
    let ready = wait_for_socket(&slot.ipc_sock, &mut engine_child, &rt.logs);
    let Some(ready) = unless_shutdown(shutdown, ready).await else {
        terminate_child_gracefully(&mut engine_child).await;
        return Ok(None);
    };
    ready?;
    Ok(Some(engine_child))
}

/// Has no deadline: after an unclean stop the engine may repair its database for minutes before binding.
async fn wait_for_socket(
    sock: &Path,
    engine_child: &mut Child,
    logs: &LogRing,
) -> Result<(), SupervisorError> {
    let mut last_report = Instant::now();
    while !sock.exists() {
        if let Some(status) = engine_child.try_wait()? {
            return Err(SupervisorError::Config(format!(
                "engine exited before binding bridge socket: {status}"
            )));
        }
        if last_report.elapsed() >= SOCKET_WAIT_REPORT_INTERVAL {
            logs.push("engine is running but not ready; its database may be under repair");
            last_report = Instant::now();
        }
        sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

// The host inherits the supervisor HOME when home_dir is unset.
fn host_home(cfg: &CymothoaConfig) -> Option<PathBuf> {
    cfg.host
        .home_dir
        .clone()
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
}

fn apply_host_version_lock(cfg: &CymothoaConfig, logs: &LogRing) {
    let Some(home) = host_home(cfg) else {
        return;
    };
    match clear_ready_version(&host_versions_config(&home)) {
        Ok(true) => logs.push("cleared readyVersion in host version config"),
        Ok(false) => {}
        Err(err) => logs.push(format!("warning: could not lock host version: {err}")),
    }
}

fn report_host_version(cfg: &CymothoaConfig, logs: &LogRing) {
    let line = match check_host_version(&cfg.host.bin, host_home(cfg).as_deref()) {
        HostVersionCheck::Verified(version) => format!("host version {version} is verified"),
        HostVersionCheck::Unverified(version) => format!(
            "warning: host version {version} is unverified; verified: {}",
            VERIFIED_HOST_VERSIONS.join(", ")
        ),
        HostVersionCheck::Unknown(reason) => format!("warning: host version unknown: {reason}"),
    };
    logs.push(line);
}

pub(crate) fn spawn_engine(
    rt: &SupervisorRuntime,
    slot: &RuntimeSlot,
) -> Result<Child, SupervisorError> {
    let mut child = engine_command(rt, &slot.ipc_sock).spawn()?;
    pipe_child_logs(&mut child, "engine", &rt.logs);
    Ok(child)
}

/// Passes the bridge socket through the environment, which other users cannot read the way they read argv.
fn engine_command(rt: &SupervisorRuntime, bridge_sock: &Path) -> Command {
    let mut cmd = Command::new(&rt.self_bin);
    cmd.arg("engine")
        .arg("--db")
        .arg(rt.config.data_dir.join("engine.redb"))
        .arg("--control-sock")
        .arg(&rt.control_sock)
        .env(BRIDGE_SOCK_ENV, bridge_sock)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cfg_path) = &rt.config_path {
        cmd.arg("--config").arg(cfg_path);
    }
    cmd
}

fn spawn_host(
    cfg: &CymothoaConfig,
    slot: &RuntimeSlot,
    logs: &LogRing,
) -> Result<Child, SupervisorError> {
    let mut cmd = Command::new(&cfg.host.bin);
    cmd.env("DISPLAY", &cfg.host.display)
        .env("LD_AUDIT", &slot.so_path)
        .env("APP_IPC_SOCK", &slot.ipc_sock)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(home) = &cfg.host.home_dir {
        cmd.env("HOME", home);
    }
    let mut child = cmd.spawn()?;
    pipe_child_logs(&mut child, "host", logs);
    Ok(child)
}

fn pipe_child_logs(child: &mut Child, tag: &'static str, logs: &LogRing) {
    if let Some(out) = child.stdout.take() {
        spawn_log_reader(out, tag, logs.clone());
    }
    if let Some(err) = child.stderr.take() {
        spawn_log_reader(err, tag, logs.clone());
    }
}

fn spawn_log_reader<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    reader: R,
    tag: &'static str,
    logs: LogRing,
) {
    tokio::spawn(async move {
        drain_log_lines(reader, |line| logs.push(format!("[{tag}] {line}"))).await;
    });
}

/// Reads to EOF so the child never blocks on a full pipe, truncating long lines and replacing invalid UTF-8.
async fn drain_log_lines<R: AsyncRead + Unpin>(reader: R, mut emit: impl FnMut(String)) {
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let flush = |line: &mut Vec<u8>, emit: &mut dyn FnMut(String)| {
        let text = line.strip_suffix(b"\r").unwrap_or(line);
        emit(String::from_utf8_lossy(text).into_owned());
        line.clear();
    };
    while let Ok(chunk) = reader.fill_buf().await {
        if chunk.is_empty() {
            break;
        }
        let newline = chunk.iter().position(|&b| b == b'\n');
        let take = newline.unwrap_or(chunk.len());
        let room = MAX_LOG_LINE_BYTES.saturating_sub(line.len());
        line.extend_from_slice(&chunk[..take.min(room)]);
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            flush(&mut line, &mut emit);
        }
    }
    if !line.is_empty() {
        flush(&mut line, &mut emit);
    }
}

async fn terminate_host(host: &mut HostProcess) {
    match host {
        HostProcess::Child(child) => terminate_child_gracefully(child).await,
        HostProcess::Adopted(pid) => terminate_pid_gracefully(*pid).await,
    }
}

async fn terminate_pid_gracefully(pid: u32) {
    send_signal("-TERM", pid).await;
    let deadline = Instant::now() + GRACEFUL_STOP_TIMEOUT;
    while Instant::now() < deadline && is_pid_alive(pid) {
        sleep(Duration::from_millis(100)).await;
    }
    if is_pid_alive(pid) {
        send_signal("-KILL", pid).await;
    }
}

async fn send_signal(sig: &str, pid: u32) {
    let sent = Command::new("kill")
        .arg(sig)
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    if let Err(err) = sent {
        eprintln!("could not run kill {sig} {pid}: {err}");
    }
}

/// Sends SIGTERM first so child processes flush state, escalating to SIGKILL on timeout.
pub(crate) async fn terminate_child_gracefully(child: &mut Child) {
    if let Some(pid) = child.id() {
        send_signal("-TERM", pid).await;
    }
    if timeout(GRACEFUL_STOP_TIMEOUT, child.wait()).await.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_command_keeps_bridge_socket_out_of_argv() {
        let rt = SupervisorRuntime {
            config: CymothoaConfig::default(),
            config_path: Some(PathBuf::from("/etc/app.toml")),
            self_bin: PathBuf::from("/usr/bin/app"),
            control_sock: PathBuf::from("/run/app/control.sock"),
            logs: LogRing::new(4),
        };
        let sock = Path::new("/srv/share/rt_a/ipc_b.sock");
        let cmd = engine_command(&rt, sock);
        let std = cmd.as_std();
        assert!(std.get_args().all(|arg| arg != sock.as_os_str()));
        assert!(std.get_args().all(|arg| arg != "--bridge-sock"));
        let env = std.get_envs().find(|(key, _)| *key == BRIDGE_SOCK_ENV);
        assert_eq!(
            env,
            Some((BRIDGE_SOCK_ENV.as_ref(), Some(sock.as_os_str())))
        );
    }

    #[tokio::test]
    async fn log_reader_survives_invalid_utf8_and_caps_line_length() {
        let long = "x".repeat(MAX_LOG_LINE_BYTES + 100);
        let input = [
            b"ok\r\n\xff\xfebad\n".as_slice(),
            long.as_bytes(),
            b"\nlast",
        ]
        .concat();
        let mut lines = Vec::new();
        drain_log_lines(input.as_slice(), |line| lines.push(line)).await;
        let capped = "x".repeat(MAX_LOG_LINE_BYTES);
        assert_eq!(
            lines,
            ["ok", "\u{fffd}\u{fffd}bad", capped.as_str(), "last"]
        );
    }

    #[test]
    fn distinguishes_main_host_from_subprocesses() {
        let bin = Path::new("/opt/host/app");
        assert!(cmdline_is_main_host(b"/opt/host/app\0", bin));
        assert!(cmdline_is_main_host(
            b"/opt/host/app\0--ozone-platform=x11\0",
            bin
        ));
        assert!(!cmdline_is_main_host(
            b"/opt/host/app\0--type=zygote\0",
            bin
        ));
        assert!(!cmdline_is_main_host(
            b"/opt/host/app\0--type=renderer\0",
            bin
        ));
        assert!(!cmdline_is_main_host(b"/usr/bin/other\0", bin));
    }

    #[test]
    fn unreaped_process_counts_as_dead() {
        assert!(stat_is_live("812 (app) S 1 812 812 0 -1"));
        assert!(!stat_is_live("812 (app) Z 1 812 812 0 -1"));
        assert!(stat_is_live("812 (a (b) Z) R 1 812 812 0 -1"));
        assert!(!stat_is_live("812 (a) S b) Z 1 812 812 0 -1"));
    }

    #[tokio::test]
    async fn socket_wait_ends_with_the_socket_or_the_engine() {
        let logs = LogRing::new(4);
        let sock = std::env::temp_dir().join(format!("cym_wait_{}.sock", std::process::id()));
        let _ = fs::remove_file(&sock);
        let limit = Duration::from_secs(5);

        let mut dead = Command::new("true").spawn().expect("spawn");
        let exited = timeout(limit, wait_for_socket(&sock, &mut dead, &logs)).await;
        assert!(exited.expect("exit is noticed").is_err());

        let mut alive = Command::new("sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .expect("spawn");
        let (ready, ()) = tokio::join!(
            timeout(limit, wait_for_socket(&sock, &mut alive, &logs)),
            async {
                sleep(Duration::from_millis(200)).await;
                fs::write(&sock, b"").expect("bind");
            }
        );
        assert!(ready.expect("socket is noticed").is_ok());
        let _ = fs::remove_file(&sock);
    }

    #[test]
    fn parses_effective_uid_from_proc_status() {
        let sample = "Name:\tapp\nUid:\t1000\t1001\t1001\t1001\nGid:\t1000\t1000\n";
        assert_eq!(parse_uid_from_proc_status(sample), Some(1001));
    }
}
