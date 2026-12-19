use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use control::{ControlClient, ControlCommand, ControlData, WatchConfig};
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, timeout};

use crate::error::SupervisorError;
use crate::logs::LogRing;
use crate::slot::{
    RuntimeSlot, SlotAccess, assemble_runtime_slot, contains_forbidden_keyword,
    slot_socket_path_len,
};
use crate::watchdog::{
    SlotGuard, SupervisorRuntime, spawn_engine, terminate_child_gracefully, wait_for_socket,
};

/// File name of the bridge dex inside `watch.artifact_dir`.
pub const WATCH_BRIDGE_DEX: &str = "bridge.dex";

/// Watch client versions whose bridge surface has been verified end to end.
pub const VERIFIED_WATCH_VERSIONS: &[&str] = &["9.0.7"];

const AGENT_SLOT: &str = "jvmti_attach";
const PACKAGE: &str = "com.tencent.qqlite";
const LAUNCH_COMPONENT: &str = "com.tencent.qqlite/com.tencent.qqnt.watch.app.JumpActivity";
const ADB_TIMEOUT: Duration = Duration::from_secs(30);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
const BOOT_TIMEOUT: Duration = Duration::from_secs(300);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(2);
const BRIDGE_GRACE: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const RESTART_BACKOFF: Duration = Duration::from_secs(2);
// sun_path holds 108 bytes including the trailing NUL on Linux and Android.
const MAX_SOCKET_PATH_BYTES: usize = 107;

/// ISA of the device's 32-bit zygote; the arm-only client may run translated on top of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentAbi {
    X86,
    ArmeabiV7a,
}

impl AgentAbi {
    pub const fn dir_name(self) -> &'static str {
        match self {
            Self::X86 => "x86",
            Self::ArmeabiV7a => "armeabi-v7a",
        }
    }
}

/// Host process observation from one device poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostProbe {
    Running(u32),
    Absent,
    Unreachable,
}

/// Device-side `am attach-agent` argument naming the agent and its bridge socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachSpec(String);

/// Host process the agent was last attached to, and when its bridge was last vouched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Attachment {
    pid: u32,
    vouched_at: Instant,
}

/// Bridge connectivity as reported by the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BridgeLink {
    Up,
    Down,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostPlan {
    Keep,
    Refresh,
    Reconnect,
    Attach,
    Reattach,
}

/// Supervises the official watch client inside an adb-reachable Android device.
pub async fn run_watch_supervisor(
    rt: SupervisorRuntime,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), SupervisorError> {
    let cfg = rt.config.watch.clone();
    ensure_socket_room(&cfg)?;
    let Some(prepared) = unless_shutdown(&mut shutdown, prepare_device(&cfg, &rt.logs)).await
    else {
        return Ok(());
    };
    let (slot, spec) = prepared?;
    let mut engine_child = spawn_engine(&rt, &slot.0)?;
    wait_for_socket(&slot.0.ipc_sock, &mut engine_child).await?;
    let control = ControlClient::new(&rt.control_sock).with_timeout(CONTROL_TIMEOUT);
    let mut attached = None;
    let mut ticker = interval(POLL_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    rt.logs.push("supervisor started engine for watch host");

    let outcome = loop {
        tokio::select! {
            () = shutdown_requested(&mut shutdown) => break Ok(()),
            status = engine_child.wait() => {
                rt.logs.push(format!("engine exited: {status:?}; restarting"));
                sleep(RESTART_BACKOFF).await;
                match spawn_engine(&rt, &slot.0) {
                    Ok(child) => engine_child = child,
                    Err(err) => break Err(err),
                }
            }
            _ = ticker.tick() => {
                let step = reconcile_host(&cfg.adb_serial, &spec, &control, attached, &rt.logs);
                match unless_shutdown(&mut shutdown, step).await {
                    Some(next) => attached = next,
                    None => break Ok(()),
                }
            }
        }
    };

    tokio::join!(
        stop_host(&cfg.adb_serial),
        terminate_child_gracefully(&mut engine_child)
    );
    outcome
}

async fn shutdown_requested(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stop| *stop).await;
}

async fn unless_shutdown<T>(
    shutdown: &mut watch::Receiver<bool>,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        out = work => Some(out),
        () = shutdown_requested(shutdown) => None,
    }
}

fn ensure_socket_room(cfg: &WatchConfig) -> Result<(), SupervisorError> {
    for dir in [&cfg.shared_dir, &cfg.device_dir] {
        if slot_socket_path_len(dir) > MAX_SOCKET_PATH_BYTES {
            return Err(SupervisorError::Config(format!(
                "{} is too long: bridge socket paths under it exceed {MAX_SOCKET_PATH_BYTES} bytes",
                dir.display()
            )));
        }
    }
    Ok(())
}

async fn prepare_device(
    cfg: &WatchConfig,
    logs: &LogRing,
) -> Result<(SlotGuard, AttachSpec), SupervisorError> {
    connect_device(&cfg.adb_serial, logs).await?;
    let abi = probe_agent_abi(&cfg.adb_serial).await?;
    ensure_package(cfg, logs).await?;
    let slot = SlotGuard(assemble_runtime_slot(
        &cfg.artifact_dir.join(abi.dir_name()),
        AGENT_SLOT,
        &cfg.shared_dir,
        SlotAccess::DeviceReadable,
    )?);
    let spec = attach_spec(&slot.0, cfg)?;
    Ok((slot, spec))
}

async fn reconcile_host(
    serial: &str,
    spec: &AttachSpec,
    control: &ControlClient,
    current: Option<Attachment>,
    logs: &LogRing,
) -> Option<Attachment> {
    let probe = probe_host(serial).await;
    let link = bridge_link(control).await;
    let now = Instant::now();
    match plan_host(probe, current, link, now) {
        HostPlan::Keep => current,
        HostPlan::Refresh => current.map(|a| Attachment {
            vouched_at: now,
            ..a
        }),
        HostPlan::Reconnect => {
            let _ = connect_once(serial).await;
            current
        }
        HostPlan::Reattach => {
            logs.push(format!(
                "watch bridge did not connect within {}s; re-attaching",
                BRIDGE_GRACE.as_secs()
            ));
            attach_or_log(serial, spec, logs).await
        }
        HostPlan::Attach => attach_or_log(serial, spec, logs).await,
    }
}

// `am attach-agent` is a oneway binder call, so only a bridge hello proves the agent loaded.
fn plan_host(
    probe: HostProbe,
    current: Option<Attachment>,
    link: BridgeLink,
    now: Instant,
) -> HostPlan {
    let pid = match probe {
        HostProbe::Unreachable => return HostPlan::Reconnect,
        HostProbe::Absent => return HostPlan::Attach,
        HostProbe::Running(pid) => pid,
    };
    match (current.filter(|a| a.pid == pid), link) {
        (None, _) => HostPlan::Attach,
        (Some(_), BridgeLink::Up | BridgeLink::Unknown) => HostPlan::Refresh,
        (Some(a), BridgeLink::Down) if now.duration_since(a.vouched_at) < BRIDGE_GRACE => {
            HostPlan::Keep
        }
        (Some(_), BridgeLink::Down) => HostPlan::Reattach,
    }
}

async fn bridge_link(control: &ControlClient) -> BridgeLink {
    match control.request(ControlCommand::GetStatus).await {
        Ok(ControlData::Status(status)) if status.bridge_connected => BridgeLink::Up,
        Ok(ControlData::Status(_)) => BridgeLink::Down,
        _ => BridgeLink::Unknown,
    }
}

async fn attach_or_log(serial: &str, spec: &AttachSpec, logs: &LogRing) -> Option<Attachment> {
    match launch_and_attach(serial, spec).await {
        Ok(pid) => {
            logs.push(format!(
                "requested bridge agent attach for watch host pid={pid}"
            ));
            Some(Attachment {
                pid,
                vouched_at: Instant::now(),
            })
        }
        Err(err) => {
            logs.push(format!("watch host attach failed: {err}"));
            None
        }
    }
}

async fn launch_and_attach(serial: &str, spec: &AttachSpec) -> Result<u32, SupervisorError> {
    adb_shell(serial, &["am", "start", "-W", "-n", LAUNCH_COMPONENT]).await?;
    let HostProbe::Running(pid) = probe_host(serial).await else {
        return Err(SupervisorError::Device(
            "watch host process absent after launch".into(),
        ));
    };
    let pid_arg = pid.to_string();
    let out = adb_shell(serial, &["am", "attach-agent", &pid_arg, &spec.0]).await?;
    if am_reported_failure(&out) {
        return Err(SupervisorError::Device(format!(
            "attach-agent: {}",
            out.trim()
        )));
    }
    Ok(pid)
}

async fn probe_host(serial: &str) -> HostProbe {
    match run_adb(serial, &["shell", "pidof", PACKAGE], ADB_TIMEOUT).await {
        Ok(out) => classify_pidof(&out),
        Err(_) => HostProbe::Unreachable,
    }
}

// pidof exits 1 silently when nothing matches; adb transport errors always print a reason.
fn classify_pidof(out: &AdbOutput) -> HostProbe {
    match (out.success, parse_pid(&out.stdout)) {
        (true, Some(pid)) => HostProbe::Running(pid),
        (false, None) if out.stdout.trim().is_empty() => HostProbe::Absent,
        _ => HostProbe::Unreachable,
    }
}

async fn stop_host(serial: &str) {
    let _ = run_adb(
        serial,
        &["shell", "am", "force-stop", PACKAGE],
        STOP_TIMEOUT,
    )
    .await;
}

async fn connect_device(serial: &str, logs: &LogRing) -> Result<(), SupervisorError> {
    let deadline = Instant::now() + BOOT_TIMEOUT;
    while Instant::now() < deadline {
        if connect_once(serial).await && boot_completed(serial).await {
            logs.push(format!("watch device {serial} is ready"));
            return Ok(());
        }
        sleep(POLL_INTERVAL).await;
    }
    Err(SupervisorError::Device(format!(
        "device {serial} did not finish booting within {}s",
        BOOT_TIMEOUT.as_secs()
    )))
}

async fn connect_once(serial: &str) -> bool {
    if !serial.contains(':') {
        return true;
    }
    let out = adb_global(&["connect", serial], ADB_TIMEOUT).await;
    out.is_ok_and(|o| o.success && adb_connect_succeeded(&o.stdout))
}

async fn boot_completed(serial: &str) -> bool {
    let out = adb_shell(serial, &["getprop", "sys.boot_completed"]).await;
    out.is_ok_and(|s| s.trim() == "1")
}

async fn probe_agent_abi(serial: &str) -> Result<AgentAbi, SupervisorError> {
    let list = adb_shell(serial, &["getprop", "ro.product.cpu.abilist32"]).await?;
    agent_abi(&list).ok_or_else(|| {
        SupervisorError::Device(format!("unsupported 32-bit ABI list '{}'", list.trim()))
    })
}

async fn ensure_package(cfg: &WatchConfig, logs: &LogRing) -> Result<(), SupervisorError> {
    let installed = run_adb(
        &cfg.adb_serial,
        &["shell", "pm", "path", PACKAGE],
        ADB_TIMEOUT,
    )
    .await
    .is_ok_and(|o| o.success && o.stdout.contains("package:"));
    if !installed {
        install_package(cfg, logs).await?;
    }
    report_package_version(&cfg.adb_serial, logs).await;
    Ok(())
}

async fn install_package(cfg: &WatchConfig, logs: &LogRing) -> Result<(), SupervisorError> {
    let Some(apk) = cfg.apk_path.clone() else {
        return Err(SupervisorError::Device(format!(
            "{PACKAGE} is not installed and watch.apk_path is unset"
        )));
    };
    let expected = cfg.apk_sha256.to_ascii_lowercase();
    let actual = tokio::task::spawn_blocking({
        let apk = apk.clone();
        move || file_sha256(&apk)
    })
    .await
    .map_err(|e| SupervisorError::Device(format!("digest task: {e}")))??;
    if actual != expected {
        return Err(SupervisorError::PackageDigest { expected, actual });
    }
    let apk_arg = apk.to_string_lossy();
    let out = run_adb(
        &cfg.adb_serial,
        &["install", "-r", &apk_arg],
        INSTALL_TIMEOUT,
    )
    .await?;
    if !out.success {
        return Err(SupervisorError::Device(format!(
            "install failed: {}",
            out.stdout.trim()
        )));
    }
    logs.push(format!("installed {PACKAGE} from {}", apk.display()));
    Ok(())
}

async fn report_package_version(serial: &str, logs: &LogRing) {
    let dump = adb_shell(serial, &["dumpsys", "package", PACKAGE])
        .await
        .unwrap_or_default();
    let line = match parse_version_name(&dump) {
        Some(v) if VERIFIED_WATCH_VERSIONS.contains(&v) => {
            format!("watch host version {v} is verified")
        }
        Some(v) => format!(
            "warning: watch host version {v} is unverified; verified: {}",
            VERIFIED_WATCH_VERSIONS.join(", ")
        ),
        None => "warning: watch host version unknown".to_string(),
    };
    logs.push(line);
}

fn file_sha256(path: &Path) -> Result<String, SupervisorError> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

fn attach_spec(slot: &RuntimeSlot, cfg: &WatchConfig) -> Result<AttachSpec, SupervisorError> {
    let map = |p: &Path| device_path(p, &cfg.shared_dir, &cfg.device_dir);
    let (Some(so), Some(sock)) = (map(&slot.so_path), map(&slot.ipc_sock)) else {
        return Err(SupervisorError::UnsafeRuntimePath(
            slot.runtime_dir.display().to_string(),
        ));
    };
    for path in [&so, &sock] {
        if contains_forbidden_keyword(path) {
            return Err(SupervisorError::UnsafeRuntimePath(
                path.display().to_string(),
            ));
        }
    }
    Ok(AttachSpec(format!("{}={}", so.display(), sock.display())))
}

/// Picks the agent ABI from `ro.product.cpu.abilist32`, whose first entry is the native ISA.
pub fn agent_abi(abilist32: &str) -> Option<AgentAbi> {
    match abilist32.trim().split(',').next()? {
        "x86" => Some(AgentAbi::X86),
        "armeabi-v7a" => Some(AgentAbi::ArmeabiV7a),
        _ => None,
    }
}

/// Parses `pidof` output, which lists matching pids separated by whitespace.
pub fn parse_pid(stdout: &str) -> Option<u32> {
    stdout.split_whitespace().next()?.parse().ok()
}

/// Maps a supervisor-side path under `shared_dir` onto the device mount at `device_dir`.
pub fn device_path(host_path: &Path, shared_dir: &Path, device_dir: &Path) -> Option<PathBuf> {
    let rel = host_path.strip_prefix(shared_dir).ok()?;
    Some(device_dir.join(rel))
}

/// Reads `versionName=` from `dumpsys package` output.
pub fn parse_version_name(dump: &str) -> Option<&str> {
    let start = dump.find("versionName=")? + "versionName=".len();
    dump[start..].split_whitespace().next()
}

/// Detects `am` failures, which may still exit zero on older shells.
pub fn am_reported_failure(output: &str) -> bool {
    output.contains("Exception") || output.lines().any(|l| l.starts_with("Error"))
}

/// Detects a successful `adb connect`, whose exit status is zero even on refusal.
pub fn adb_connect_succeeded(stdout: &str) -> bool {
    stdout.contains("connected to")
}

struct AdbOutput {
    success: bool,
    stdout: String,
}

async fn adb_shell(serial: &str, args: &[&str]) -> Result<String, SupervisorError> {
    let mut full = vec!["shell"];
    full.extend_from_slice(args);
    let out = run_adb(serial, &full, ADB_TIMEOUT).await?;
    if !out.success {
        return Err(SupervisorError::Device(format!(
            "adb shell {} exited non-zero: {}",
            args.join(" "),
            out.stdout.trim()
        )));
    }
    Ok(out.stdout)
}

async fn run_adb(
    serial: &str,
    args: &[&str],
    limit: Duration,
) -> Result<AdbOutput, SupervisorError> {
    let mut full = vec!["-s", serial];
    full.extend_from_slice(args);
    adb_global(&full, limit).await
}

async fn adb_global(args: &[&str], limit: Duration) -> Result<AdbOutput, SupervisorError> {
    let mut cmd = Command::new("adb");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let out = timeout(limit, cmd.output())
        .await
        .map_err(|_| SupervisorError::Device(format!("adb {} timed out", args.join(" "))))??;
    let mut stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    stdout.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok(AdbOutput {
        success: out.status.success(),
        stdout,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_abi_follows_native_zygote_isa() {
        assert_eq!(agent_abi("x86,armeabi-v7a,armeabi\n"), Some(AgentAbi::X86));
        assert_eq!(agent_abi("armeabi-v7a,armeabi"), Some(AgentAbi::ArmeabiV7a));
        assert_eq!(agent_abi(""), None);
        assert_eq!(agent_abi("mips"), None);
    }

    #[test]
    fn parses_first_pid_and_rejects_noise() {
        assert_eq!(parse_pid("4321\n"), Some(4321));
        assert_eq!(parse_pid("4321 4400"), Some(4321));
        assert_eq!(parse_pid(""), None);
        assert_eq!(parse_pid("pidof: not found"), None);
    }

    #[test]
    fn pidof_distinguishes_absent_host_from_transport_errors() {
        let out = |success, stdout: &str| AdbOutput {
            success,
            stdout: stdout.into(),
        };
        assert_eq!(classify_pidof(&out(true, "812\n")), HostProbe::Running(812));
        assert_eq!(classify_pidof(&out(false, "")), HostProbe::Absent);
        assert_eq!(
            classify_pidof(&out(false, "error: device offline\n")),
            HostProbe::Unreachable
        );
        assert_eq!(classify_pidof(&out(true, "")), HostProbe::Unreachable);
    }

    #[test]
    fn maps_shared_paths_onto_device_mount_only_inside_share() {
        let shared = Path::new("/srv/share");
        let device = Path::new("/data/local/tmp/share");
        assert_eq!(
            device_path(Path::new("/srv/share/rt_ab/libm_ab.so"), shared, device),
            Some(PathBuf::from("/data/local/tmp/share/rt_ab/libm_ab.so"))
        );
        assert_eq!(device_path(Path::new("/srv/other/x"), shared, device), None);
    }

    #[test]
    fn attach_spec_joins_device_agent_and_socket() {
        let cfg = WatchConfig {
            shared_dir: PathBuf::from("/srv/x"),
            device_dir: PathBuf::from("/dev/y"),
            ..WatchConfig::default()
        };
        let slot = RuntimeSlot {
            runtime_dir: PathBuf::from("/srv/x/rt_ab"),
            so_path: PathBuf::from("/srv/x/rt_ab/libm_ab.so"),
            ipc_sock: PathBuf::from("/srv/x/rt_ab/ipc_ab.sock"),
        };
        let spec = attach_spec(&slot, &cfg).expect("spec");
        assert_eq!(spec.0, "/dev/y/rt_ab/libm_ab.so=/dev/y/rt_ab/ipc_ab.sock");

        let tainted = WatchConfig {
            device_dir: PathBuf::from("/dev/onebot"),
            ..cfg
        };
        assert!(attach_spec(&slot, &tainted).is_err());
    }

    #[test]
    fn reattaches_only_after_bridge_stays_down_past_grace() {
        let t0 = Instant::now();
        let att = Some(Attachment {
            pid: 7,
            vouched_at: t0,
        });
        let (soon, late) = (t0 + Duration::from_secs(1), t0 + Duration::from_secs(60));
        let plan = |probe, current, link, now| plan_host(probe, current, link, now);
        let running = HostProbe::Running(7);

        assert_eq!(plan(running, att, BridgeLink::Up, late), HostPlan::Refresh);
        assert_eq!(
            plan(running, att, BridgeLink::Unknown, late),
            HostPlan::Refresh
        );
        assert_eq!(plan(running, att, BridgeLink::Down, soon), HostPlan::Keep);
        assert_eq!(
            plan(running, att, BridgeLink::Down, late),
            HostPlan::Reattach
        );
        assert_eq!(plan(running, None, BridgeLink::Up, soon), HostPlan::Attach);
        let restarted = HostProbe::Running(8);
        assert_eq!(plan(restarted, att, BridgeLink::Up, soon), HostPlan::Attach);
        let absent = HostProbe::Absent;
        assert_eq!(plan(absent, att, BridgeLink::Up, soon), HostPlan::Attach);
        let offline = HostProbe::Unreachable;
        assert_eq!(
            plan(offline, att, BridgeLink::Down, late),
            HostPlan::Reconnect
        );
    }

    #[test]
    fn rejects_share_dirs_too_long_for_socket_paths() {
        assert!(ensure_socket_room(&WatchConfig::default()).is_ok());
        let long = PathBuf::from(format!("/data/local/tmp/{}", "d".repeat(40)));
        let long_device = WatchConfig {
            device_dir: long.clone(),
            ..WatchConfig::default()
        };
        let long_shared = WatchConfig {
            shared_dir: long,
            ..WatchConfig::default()
        };
        assert!(ensure_socket_room(&long_device).is_err());
        assert!(ensure_socket_room(&long_shared).is_err());
    }

    #[test]
    fn reads_version_name_from_dumpsys() {
        let dump = "    versionCode=2564 minSdk=19 targetSdk=28\n    versionName=9.0.7\n";
        assert_eq!(parse_version_name(dump), Some("9.0.7"));
        assert_eq!(parse_version_name("Unable to find package"), None);
    }

    #[test]
    fn recognizes_am_and_connect_failures() {
        assert!(am_reported_failure(
            "Exception occurred while executing 'attach-agent':"
        ));
        assert!(am_reported_failure("Error: Unable to resolve activity"));
        assert!(!am_reported_failure("Status: ok\nLaunchState: COLD\n"));
        assert!(adb_connect_succeeded("connected to redroid:5555\n"));
        assert!(adb_connect_succeeded("already connected to redroid:5555\n"));
        assert!(!adb_connect_succeeded(
            "failed to connect to redroid:5555\n"
        ));
    }

    #[test]
    fn package_digest_is_hex_sha256_of_file_contents() {
        let path = std::env::temp_dir().join(format!("pkg_digest_{}", std::process::id()));
        std::fs::write(&path, b"abc").expect("write");
        assert_eq!(
            file_sha256(&path).expect("digest"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_file(&path);
    }
}
