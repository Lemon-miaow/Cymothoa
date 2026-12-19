mod arch;
mod elf;
mod loaders;
mod watch;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use thiserror::Error;

use crate::arch::Arch;
use crate::loaders::{BuildTarget, LoaderError, LoaderOptions};
use crate::watch::WatchError;

#[derive(Debug, Error)]
enum TaskError {
    #[error("{0}")]
    Usage(String),
    #[error(transparent)]
    Loader(#[from] LoaderError),
    #[error(transparent)]
    Watch(#[from] WatchError),
    #[error("failed to spawn '{program}': {source}")]
    Spawn {
        program: String,
        source: std::io::Error,
    },
    #[error("command '{label}' failed with status {code}")]
    CommandFailed { label: String, code: i32 },
}

enum Action {
    Loaders(LoaderOptions),
    Watch,
    Check,
    Dist(LoaderOptions),
    Clean,
    Help,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), TaskError> {
    let action = parse_args(args)?;
    let root = workspace_root();
    match action {
        Action::Help => {
            print_help();
            Ok(())
        }
        Action::Loaders(opts) => {
            loaders::build_loaders(&root, &opts)?;
            Ok(())
        }
        Action::Watch => Ok(watch::build_watch(&root)?),
        Action::Clean => {
            loaders::clean_loaders(&root)?;
            println!("cleaned loaders/build and loaders/compile_commands.json");
            Ok(())
        }
        Action::Check => run_check(&root),
        Action::Dist(opts) => run_dist(&root, &opts),
    }
}

fn parse_args(args: &[String]) -> Result<Action, TaskError> {
    let Some((cmd, rest)) = args.split_first() else {
        return Ok(Action::Help);
    };
    match cmd.as_str() {
        "loaders" => Ok(Action::Loaders(parse_loader_flags(rest)?)),
        "dist" => Ok(Action::Dist(parse_loader_flags(rest)?)),
        "watch" => reject_extra_args("watch", rest, Action::Watch),
        "check" => reject_extra_args("check", rest, Action::Check),
        "clean" => reject_extra_args("clean", rest, Action::Clean),
        "-h" | "--help" | "help" => Ok(Action::Help),
        other => Err(TaskError::Usage(format!(
            "unknown subcommand '{other}'; run `cargo xtask --help`"
        ))),
    }
}

fn reject_extra_args(name: &str, rest: &[String], action: Action) -> Result<Action, TaskError> {
    if rest.is_empty() {
        return Ok(action);
    }
    Err(TaskError::Usage(format!(
        "subcommand '{name}' does not accept extra arguments: {}",
        rest.join(" ")
    )))
}

fn parse_loader_flags(args: &[String]) -> Result<LoaderOptions, TaskError> {
    let mut opts = LoaderOptions::default();
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--slot" => {
                opts.slot_filter = Some(next_value(args, &mut idx, "--slot")?);
            }
            "--cc" => {
                opts.cc_override = Some(next_value(args, &mut idx, "--cc")?);
            }
            "--arch" => {
                let raw = next_value(args, &mut idx, "--arch")?;
                opts.arch = Arch::parse(&raw).ok_or_else(|| {
                    TaskError::Usage(format!("unknown arch '{raw}'; use x86_64 or aarch64"))
                })?;
            }
            "--target" => {
                let raw = next_value(args, &mut idx, "--target")?;
                opts.target_override = Some(if raw == "native" {
                    BuildTarget::Native
                } else {
                    BuildTarget::CrossZig(raw)
                });
            }
            "--clean" => opts.clean = true,
            flag => {
                return Err(TaskError::Usage(format!("unknown option '{flag}'")));
            }
        }
        idx += 1;
    }
    Ok(opts)
}

fn next_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, TaskError> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| TaskError::Usage(format!("missing value for {flag}")))
}

fn run_check(root: &Path) -> Result<(), TaskError> {
    run_cargo(root, &["fmt", "--check"], "cargo fmt --check")?;
    run_cargo(
        root,
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
        "cargo clippy",
    )?;
    run_cargo(root, &["test", "--workspace"], "cargo test --workspace")?;
    for arch in Arch::ALL {
        let opts = LoaderOptions {
            arch,
            ..LoaderOptions::default()
        };
        loaders::build_loaders(root, &opts)?;
    }
    watch::build_watch(root)?;
    Ok(())
}

fn run_dist(root: &Path, opts: &LoaderOptions) -> Result<(), TaskError> {
    loaders::build_loaders(root, opts)?;
    watch::build_watch(root)?;
    let musl_target = opts.arch.musl_target();
    run_cargo(
        root,
        &["build", "--release", "--target", musl_target],
        "cargo build --release musl",
    )?;
    println!(
        "dist ready: target/{musl_target}/release/cymothoa, loaders/build/{}/ and loaders/build/watch/",
        opts.arch.name()
    );
    Ok(())
}

fn run_cargo(root: &Path, args: &[&str], label: &str) -> Result<(), TaskError> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let status = Command::new(&cargo)
        .current_dir(root)
        .args(args)
        .status()
        .map_err(|source| TaskError::Spawn {
            program: cargo,
            source,
        })?;
    if !status.success() {
        return Err(TaskError::CommandFailed {
            label: label.into(),
            code: status.code().unwrap_or(-1),
        });
    }
    Ok(())
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask crate sits directly under workspace root")
        .to_path_buf()
}

fn print_help() {
    println!(
        "Usage: cargo xtask <command> [options]\n\
         \n\
         Commands:\n\
           loaders [--arch <x86_64|aarch64>] [--slot <name>] [--cc <cmd>]\n\
                   [--target <triple|native>] [--clean]\n\
                   Build C entry loaders, verify ELF ABI/glibc, update compile_commands.json\n\
           watch   Build watch-host JVMTI agents and bridge.dex, run the Java core tests\n\
                   (needs zig, a JDK, and an Android SDK via ANDROID_HOME or D8/ANDROID_JAR)\n\
           dist    [loader options]\n\
                   Build C loaders, watch artifacts and the release <arch>-unknown-linux-musl binary\n\
           check   Run fmt, clippy, workspace tests, loader and watch artifact builds\n\
           clean   Remove loaders/build and loaders/compile_commands.json"
    );
}
