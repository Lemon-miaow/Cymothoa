use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error;

use crate::elf::{ElfClass, ElfError, ElfTarget, verify_agent_elf};
use crate::loaders::BASE_CFLAGS;

const AGENT_SLOT: &str = "jvmti_attach";
const AGENT_SOURCE: &str = "loaders/jvmti_attach/agent.c";
const AGENT_EXPORTS: &[&str] = &["Agent_OnAttach"];
const AGENT_CFLAGS: [&str; 7] = [
    "-ffreestanding",
    "-nostdlib",
    "-fno-unwind-tables",
    "-fno-asynchronous-unwind-tables",
    "-Wl,-s",
    "-Wl,--hash-style=both",
    "-Wl,-z,max-page-size=16384",
];
const BRIDGE_SOURCE: &str = "crates/bridge/watch";
const BRIDGE_DEX: &str = "bridge.dex";
const MAX_DEX_BYTES: u64 = 256 * 1024;
const JAVAC_FLAGS: [&str; 6] = [
    "--release",
    "8",
    "-encoding",
    "UTF-8",
    "-Xlint:all,-options",
    "-Werror",
];
const D8_FLAGS: [&str; 3] = ["--release", "--min-api", "26"];
const CORE_TEST_MAIN: &str = "ipc.wire.core.CoreTest";
const EM_386: u16 = 3;
const EM_ARM: u16 = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentAbi {
    X86,
    ArmeabiV7a,
}

impl AgentAbi {
    pub const ALL: [AgentAbi; 2] = [Self::X86, Self::ArmeabiV7a];

    pub fn dir_name(self) -> &'static str {
        match self {
            Self::X86 => "x86",
            Self::ArmeabiV7a => "armeabi-v7a",
        }
    }

    fn zig_args(self) -> &'static [&'static str] {
        match self {
            Self::X86 => &["-target", "x86-linux-none"],
            Self::ArmeabiV7a => &["-target", "arm-linux-none", "-mcpu=generic+v7a", "-mthumb"],
        }
    }

    fn elf_target(self) -> ElfTarget {
        let machine = match self {
            Self::X86 => EM_386,
            Self::ArmeabiV7a => EM_ARM,
        };
        ElfTarget {
            class: ElfClass::Elf32,
            machine,
        }
    }
}

#[derive(Debug, Error)]
pub enum WatchError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("failed to invoke '{program}': {source}")]
    Spawn {
        program: String,
        source: std::io::Error,
    },
    #[error("{step} failed with status {code}")]
    StepFailed { step: String, code: i32 },
    #[error("{tool} not found; set {hint}")]
    MissingTool {
        tool: &'static str,
        hint: &'static str,
    },
    #[error("{path} is {size} bytes, above the {max} byte bootstrap limit")]
    DexTooLarge { path: String, size: u64, max: u64 },
    #[error(transparent)]
    Elf(#[from] ElfError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaTools {
    javac: PathBuf,
    java: PathBuf,
    d8: PathBuf,
    android_jar: PathBuf,
}

#[derive(Debug, Default)]
pub struct ToolEnv {
    java_home: Option<PathBuf>,
    d8: Option<PathBuf>,
    android_jar: Option<PathBuf>,
    sdk_roots: Vec<PathBuf>,
}

impl ToolEnv {
    pub fn from_process() -> Self {
        let var = |key: &str| std::env::var_os(key).map(PathBuf::from);
        let home = var("HOME");
        let sdk_roots = [var("ANDROID_HOME"), var("ANDROID_SDK_ROOT")]
            .into_iter()
            .flatten()
            .chain(home.iter().map(|h| h.join("Library/Android/sdk")))
            .chain(home.iter().map(|h| h.join("Android/Sdk")))
            .collect();
        Self {
            java_home: var("JAVA_HOME"),
            d8: var("D8"),
            android_jar: var("ANDROID_JAR"),
            sdk_roots,
        }
    }
}

struct JavaDirs {
    stub: PathBuf,
    classes: PathBuf,
    test: PathBuf,
    dex: PathBuf,
}

pub fn build_watch(root: &Path) -> Result<(), WatchError> {
    let out_dir = root.join("loaders/build/watch");
    for abi in AgentAbi::ALL {
        build_agent(root, &out_dir, abi)?;
    }
    let tools = discover_tools(&ToolEnv::from_process())?;
    let dirs = reset_java_dirs(&out_dir.join("java"))?;
    compile_bridge(&root.join(BRIDGE_SOURCE), &tools, &dirs)?;
    run_core_tests(&tools, &dirs)?;
    package_dex(&tools, &dirs, &out_dir.join(BRIDGE_DEX))
}

fn build_agent(root: &Path, out_dir: &Path, abi: AgentAbi) -> Result<(), WatchError> {
    let abi_dir = out_dir.join(abi.dir_name());
    create_dir(&abi_dir)?;
    let out = abi_dir.join(format!("{AGENT_SLOT}.so"));
    let mut cmd = Command::new("zig");
    cmd.arg("cc")
        .args(abi.zig_args())
        .args(BASE_CFLAGS)
        .args(AGENT_CFLAGS)
        .arg("-o")
        .arg(&out)
        .arg(root.join(AGENT_SOURCE));
    run_step(cmd, &format!("{AGENT_SLOT} ({})", abi.dir_name()))?;
    let audit = verify_agent_elf(&out, AGENT_SLOT, abi.elf_target(), AGENT_EXPORTS)?;
    println!("built {} (exports: {:?})", out.display(), audit.exports);
    Ok(())
}

pub fn discover_tools(env: &ToolEnv) -> Result<JavaTools, WatchError> {
    let jdk_bin = |name: &str| match &env.java_home {
        Some(home) => home.join("bin").join(name),
        None => PathBuf::from(name),
    };
    let d8 = match &env.d8 {
        Some(path) => path.clone(),
        None => {
            sdk_tool(&env.sdk_roots, "build-tools", "", "d8").ok_or(WatchError::MissingTool {
                tool: "d8",
                hint: "D8 or ANDROID_HOME",
            })?
        }
    };
    let android_jar = match &env.android_jar {
        Some(path) => path.clone(),
        None => sdk_tool(&env.sdk_roots, "platforms", "android-", "android.jar").ok_or(
            WatchError::MissingTool {
                tool: "android.jar",
                hint: "ANDROID_JAR or ANDROID_HOME",
            },
        )?,
    };
    Ok(JavaTools {
        javac: jdk_bin("javac"),
        java: jdk_bin("java"),
        d8,
        android_jar,
    })
}

fn sdk_tool(roots: &[PathBuf], group: &str, prefix: &str, file: &str) -> Option<PathBuf> {
    roots.iter().find_map(|root| {
        let dir = root.join(group);
        let names = std::fs::read_dir(&dir)
            .ok()?
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok());
        let latest = latest_versioned(names, prefix)?;
        Some(dir.join(latest).join(file)).filter(|path| path.is_file())
    })
}

fn latest_versioned(names: impl Iterator<Item = String>, prefix: &str) -> Option<String> {
    names
        .filter_map(|name| {
            let parts: Option<Vec<u32>> = name
                .strip_prefix(prefix)?
                .split('.')
                .map(|part| part.parse().ok())
                .collect();
            Some((parts?, name))
        })
        .max()
        .map(|(_, name)| name)
}

fn reset_java_dirs(base: &Path) -> Result<JavaDirs, WatchError> {
    if base.exists() {
        std::fs::remove_dir_all(base).map_err(|source| io_error(base, source))?;
    }
    let dirs = JavaDirs {
        stub: base.join("stub"),
        classes: base.join("classes"),
        test: base.join("test"),
        dex: base.join("dex"),
    };
    for dir in [&dirs.stub, &dirs.classes, &dirs.test, &dirs.dex] {
        create_dir(dir)?;
    }
    Ok(dirs)
}

fn compile_bridge(src_root: &Path, tools: &JavaTools, dirs: &JavaDirs) -> Result<(), WatchError> {
    let android = tools.android_jar.as_path();
    javac(tools, &[android], &dirs.stub, &src_root.join("stub"))?;
    javac(
        tools,
        &[android, &dirs.stub],
        &dirs.classes,
        &src_root.join("src"),
    )?;
    javac(tools, &[&dirs.classes], &dirs.test, &src_root.join("test"))
}

fn javac(
    tools: &JavaTools,
    classpath: &[&Path],
    out: &Path,
    src_dir: &Path,
) -> Result<(), WatchError> {
    let mut cmd = Command::new(&tools.javac);
    cmd.args(JAVAC_FLAGS)
        .arg("-classpath")
        .arg(join_classpath(classpath))
        .arg("-d")
        .arg(out)
        .args(files_with_extension(src_dir, "java")?);
    run_step(cmd, &format!("javac {}", src_dir.display()))
}

fn run_core_tests(tools: &JavaTools, dirs: &JavaDirs) -> Result<(), WatchError> {
    let mut cmd = Command::new(&tools.java);
    cmd.arg("-classpath")
        .arg(join_classpath(&[&dirs.classes, &dirs.test]))
        .arg(CORE_TEST_MAIN);
    run_step(cmd, CORE_TEST_MAIN)
}

fn package_dex(tools: &JavaTools, dirs: &JavaDirs, dest: &Path) -> Result<(), WatchError> {
    let mut cmd = Command::new(&tools.d8);
    cmd.args(D8_FLAGS)
        .arg("--lib")
        .arg(&tools.android_jar)
        .arg("--classpath")
        .arg(&dirs.stub)
        .arg("--output")
        .arg(&dirs.dex)
        .args(files_with_extension(&dirs.classes, "class")?);
    run_step(cmd, "d8")?;
    let produced = dirs.dex.join("classes.dex");
    let size = std::fs::metadata(&produced)
        .map_err(|source| io_error(&produced, source))?
        .len();
    if size > MAX_DEX_BYTES {
        return Err(WatchError::DexTooLarge {
            path: produced.display().to_string(),
            size,
            max: MAX_DEX_BYTES,
        });
    }
    std::fs::copy(&produced, dest).map_err(|source| io_error(dest, source))?;
    println!("built {} ({size} bytes)", dest.display());
    Ok(())
}

fn files_with_extension(dir: &Path, ext: &str) -> Result<Vec<PathBuf>, WatchError> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let entries = std::fs::read_dir(&current).map_err(|source| io_error(&current, source))?;
        for entry in entries {
            let path = entry.map_err(|source| io_error(&current, source))?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e == ext) {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

fn join_classpath(parts: &[&Path]) -> OsString {
    std::env::join_paths(parts).unwrap_or_default()
}

fn run_step(mut cmd: Command, step: &str) -> Result<(), WatchError> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let status = cmd
        .status()
        .map_err(|source| WatchError::Spawn { program, source })?;
    if status.success() {
        return Ok(());
    }
    Err(WatchError::StepFailed {
        step: step.into(),
        code: status.code().unwrap_or(-1),
    })
}

fn create_dir(dir: &Path) -> Result<(), WatchError> {
    std::fs::create_dir_all(dir).map_err(|source| io_error(dir, source))
}

fn io_error(path: &Path, source: std::io::Error) -> WatchError {
    WatchError::Io {
        path: path.display().to_string(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(raw: &[&str]) -> impl Iterator<Item = String> {
        raw.iter()
            .map(|name| (*name).to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn picks_highest_numeric_sdk_version() {
        let build_tools = names(&["34.0.0", "36.1.0", "35.0.0-rc1", "9.0.0"]);
        assert_eq!(latest_versioned(build_tools, "").as_deref(), Some("36.1.0"));
        let platforms = names(&["android-9", "android-33", "android-UpsideDownCake"]);
        assert_eq!(
            latest_versioned(platforms, "android-").as_deref(),
            Some("android-33")
        );
        assert_eq!(latest_versioned(names(&["preview"]), ""), None);
    }

    #[test]
    fn explicit_tool_paths_win_and_missing_sdk_is_reported() {
        let pinned = ToolEnv {
            java_home: Some(PathBuf::from("/jdk")),
            d8: Some(PathBuf::from("/opt/d8")),
            android_jar: Some(PathBuf::from("/opt/android.jar")),
            sdk_roots: Vec::new(),
        };
        let tools = discover_tools(&pinned).expect("pinned tools");
        assert_eq!(tools.javac, PathBuf::from("/jdk/bin/javac"));
        assert_eq!(tools.d8, PathBuf::from("/opt/d8"));

        let bare = ToolEnv::default();
        assert!(matches!(
            discover_tools(&bare),
            Err(WatchError::MissingTool { tool: "d8", .. })
        ));
    }

    #[test]
    fn agent_abis_map_to_device_dirs_and_elf_machines() {
        assert_eq!(AgentAbi::X86.dir_name(), "x86");
        assert_eq!(AgentAbi::ArmeabiV7a.dir_name(), "armeabi-v7a");
        assert_eq!(AgentAbi::X86.elf_target().machine, 3);
        assert_eq!(AgentAbi::ArmeabiV7a.elf_target().machine, 40);
        assert!(AgentAbi::ArmeabiV7a.zig_args().contains(&"-mthumb"));
    }
}
