use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use control::{CymothoaConfig, HostKind};
use tokio::io::{AsyncBufReadExt, BufReader};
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
const SOCKET_READY_TIMEOUT: Duration = Duration::from_secs(5);
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(5);
const RELAUNCH_ADOPT_WINDOW: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(500);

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

    let mut engine_child = spawn_engine(&rt, &slot.0)?;
    wait_for_socket(&slot.0.ipc_sock, &mut engine_child).await?;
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
                host = recover_or_relaunch_host(&rt.config, &slot.0, &rt.logs).await?;
            }
        }
    }

    terminate_host(&mut host).await;
    terminate_child_gracefully(&mut engine_child).await;
    Ok(())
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
    Path::new(&format!("/proc/{pid}")).exists()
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

pub(crate) async fn wait_for_socket(
    sock: &Path,
    engine_child: &mut Child,
) -> Result<(), SupervisorError> {
    let deadline = Instant::now() + SOCKET_READY_TIMEOUT;
    while Instant::now() < deadline {
        if sock.exists() {
            return Ok(());
        }
        if let Some(status) = engine_child.try_wait()? {
            return Err(SupervisorError::Config(format!(
                "engine exited before binding bridge socket: {status}"
            )));
        }
        sleep(Duration::from_millis(50)).await;
    }
    Err(SupervisorError::Config(format!(
        "timed out waiting for bridge socket {}",
        sock.display()
    )))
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
    if let Ok(true) = clear_ready_version(&host_versions_config(&home)) {
        logs.push("cleared readyVersion in host version config");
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
    let db_path = rt.config.data_dir.join("engine.redb");
    let mut cmd = Command::new(&rt.self_bin);
    cmd.arg("engine")
        .arg("--db")
        .arg(db_path)
        .arg("--bridge-sock")
        .arg(&slot.ipc_sock)
        .arg("--control-sock")
        .arg(&rt.control_sock)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cfg_path) = &rt.config_path {
        cmd.arg("--config").arg(cfg_path);
    }
    let mut child = cmd.spawn()?;
    pipe_child_logs(&mut child, "engine", &rt.logs);
    Ok(child)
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
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            logs.push(format!("[{tag}] {line}"));
        }
    });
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
    let _ = Command::new("kill")
        .arg(sig)
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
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
    fn parses_effective_uid_from_proc_status() {
        let sample = "Name:\tapp\nUid:\t1000\t1001\t1001\t1001\nGid:\t1000\t1000\n";
        assert_eq!(parse_uid_from_proc_status(sample), Some(1001));
    }
}
