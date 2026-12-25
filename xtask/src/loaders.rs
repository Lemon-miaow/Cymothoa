use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;
use thiserror::Error;

use crate::arch::Arch;
use crate::elf::{ElfError, verify_loader_elf};

const MAX_GLIBC_VERSION: (u32, u32) = (2, 36);
pub(crate) const BASE_CFLAGS: [&str; 7] = [
    "-shared",
    "-fPIC",
    "-O2",
    "-Wall",
    "-Wextra",
    "-Werror",
    "-fvisibility=hidden",
];

#[derive(Debug, Clone, Copy)]
pub struct LoaderSlotSpec {
    pub name: &'static str,
    pub source_rel: &'static str,
    pub expected_exports: &'static [&'static str],
}

pub const SLOTS: &[LoaderSlotSpec] = &[LoaderSlotSpec {
    name: "audit_register",
    source_rel: "audit_register/loader.c",
    expected_exports: &["la_version", "la_objopen", "la_symbind64"],
}];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildTarget {
    CrossZig(String),
    Native,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompilerSpec {
    pub program: String,
    pub prefix_args: Vec<String>,
    pub clangd_target: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct LoaderOptions {
    pub slot_filter: Option<String>,
    pub cc_override: Option<String>,
    pub arch: Arch,
    pub target_override: Option<BuildTarget>,
    pub clean: bool,
}

impl LoaderOptions {
    fn build_target(&self) -> BuildTarget {
        match &self.target_override {
            Some(target) => target.clone(),
            None => BuildTarget::CrossZig(self.arch.loader_zig_target().into()),
        }
    }
}

#[derive(Debug, Error)]
pub enum LoaderError {
    #[error("unknown loader slot '{0}'")]
    UnknownSlot(String),
    #[error("empty compiler specification")]
    EmptyCompiler,
    #[error("I/O error at {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("failed to invoke compiler '{program}': {source}")]
    Spawn {
        program: String,
        source: std::io::Error,
    },
    #[error("compiler failed for slot '{slot}' with status {code}")]
    CompileFailed { slot: String, code: i32 },
    #[error("failed to serialize compile_commands.json: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error(transparent)]
    Elf(#[from] ElfError),
}

#[derive(Debug, Serialize)]
struct CompileCommandEntry {
    directory: String,
    file: String,
    arguments: Vec<String>,
}

pub fn resolve_compiler(
    cc_override: Option<&str>,
    env_cc: Option<&str>,
    target: &BuildTarget,
) -> Result<CompilerSpec, LoaderError> {
    if let Some(raw) = cc_override.or(env_cc) {
        return parse_compiler_command(raw);
    }
    match target {
        BuildTarget::CrossZig(triple) => Ok(CompilerSpec {
            program: "zig".into(),
            prefix_args: vec!["cc".into(), "-target".into(), triple.clone()],
            clangd_target: Some(strip_glibc_suffix(triple)),
        }),
        BuildTarget::Native => Ok(CompilerSpec {
            program: "cc".into(),
            prefix_args: Vec::new(),
            clangd_target: None,
        }),
    }
}

fn parse_compiler_command(raw: &str) -> Result<CompilerSpec, LoaderError> {
    let mut parts = raw.split_whitespace();
    let Some(program) = parts.next() else {
        return Err(LoaderError::EmptyCompiler);
    };
    let prefix_args: Vec<String> = parts.map(String::from).collect();
    let clangd_target = extract_target_arg(&prefix_args).map(strip_glibc_suffix);
    Ok(CompilerSpec {
        program: program.into(),
        prefix_args,
        clangd_target,
    })
}

fn extract_target_arg(args: &[String]) -> Option<&str> {
    args.windows(2).find_map(|pair| {
        if pair[0] == "-target" || pair[0] == "--target" {
            Some(pair[1].as_str())
        } else {
            None
        }
    })
}

fn strip_glibc_suffix(triple: &str) -> String {
    match triple.split_once(".2.") {
        Some((head, _)) => head.to_string(),
        None => triple.to_string(),
    }
}

pub fn select_slots(filter: Option<&str>) -> Result<Vec<LoaderSlotSpec>, LoaderError> {
    let Some(name) = filter else {
        return Ok(SLOTS.to_vec());
    };
    let found = SLOTS
        .iter()
        .copied()
        .find(|slot| slot.name == name)
        .ok_or_else(|| LoaderError::UnknownSlot(name.into()))?;
    Ok(vec![found])
}

pub fn build_loaders(workspace_root: &Path, opts: &LoaderOptions) -> Result<(), LoaderError> {
    let loaders_dir = workspace_root.join("loaders");
    if opts.clean {
        clean_loaders(workspace_root)?;
    }
    let build_dir = loaders_dir.join("build").join(opts.arch.name());
    std::fs::create_dir_all(&build_dir).map_err(|source| LoaderError::Io {
        path: build_dir.display().to_string(),
        source,
    })?;

    let env_cc = std::env::var("LOADER_CC").ok();
    let target = opts.build_target();
    let compiler = resolve_compiler(opts.cc_override.as_deref(), env_cc.as_deref(), &target)?;
    let slots = select_slots(opts.slot_filter.as_deref())?;

    for slot in &slots {
        compile_slot(&loaders_dir, &build_dir, &compiler, opts.arch, *slot)?;
    }
    write_compile_commands(&loaders_dir, &compiler, opts.arch, SLOTS)?;
    Ok(())
}

fn compile_slot(
    loaders_dir: &Path,
    build_dir: &Path,
    compiler: &CompilerSpec,
    arch: Arch,
    slot: LoaderSlotSpec,
) -> Result<(), LoaderError> {
    let src = loaders_dir.join(slot.source_rel);
    let out = build_dir.join(format!("{}.so", slot.name));

    let mut cmd = Command::new(&compiler.program);
    cmd.args(&compiler.prefix_args)
        .args(BASE_CFLAGS)
        .arg("-Wl,-s")
        .arg("-o")
        .arg(&out)
        .arg(&src);

    let status = cmd.status().map_err(|source| LoaderError::Spawn {
        program: compiler.program.clone(),
        source,
    })?;
    if !status.success() {
        return Err(LoaderError::CompileFailed {
            slot: slot.name.into(),
            code: status.code().unwrap_or(-1),
        });
    }

    let audit = verify_loader_elf(
        &out,
        slot.name,
        arch.elf_target(),
        slot.expected_exports,
        MAX_GLIBC_VERSION,
    )?;
    println!(
        "built {} (exports: {:?}, glibc: {:?})",
        out.display(),
        audit.exports,
        audit.glibc_versions
    );
    Ok(())
}

pub fn write_compile_commands(
    loaders_dir: &Path,
    compiler: &CompilerSpec,
    arch: Arch,
    slots: &[LoaderSlotSpec],
) -> Result<PathBuf, LoaderError> {
    let dir_str = loaders_dir.display().to_string();
    let mut entries = Vec::with_capacity(slots.len());
    for slot in slots {
        entries.push(CompileCommandEntry {
            directory: dir_str.clone(),
            file: slot.source_rel.into(),
            arguments: compile_db_arguments(compiler, arch, *slot),
        });
    }
    let db_path = loaders_dir.join("compile_commands.json");
    let json = serde_json::to_string_pretty(&entries)?;
    std::fs::write(&db_path, format!("{json}\n")).map_err(|source| LoaderError::Io {
        path: db_path.display().to_string(),
        source,
    })?;
    Ok(db_path)
}

fn compile_db_arguments(compiler: &CompilerSpec, arch: Arch, slot: LoaderSlotSpec) -> Vec<String> {
    // Emit a clang-compatible driver command so CLion and clangd index zig-built files cleanly.
    let mut args = if compiler.program == "zig" {
        let mut out = vec!["clang".to_string()];
        if let Some(target) = &compiler.clangd_target {
            out.push(format!("--target={target}"));
        }
        out
    } else {
        let mut out = vec![compiler.program.clone()];
        out.extend(compiler.prefix_args.iter().cloned());
        out
    };
    args.extend(BASE_CFLAGS.iter().map(|flag| (*flag).to_string()));
    args.push("-c".into());
    args.push(slot.source_rel.into());
    args.push("-o".into());
    args.push(format!("build/{}/{}.so", arch.name(), slot.name));
    args
}

pub fn clean_loaders(workspace_root: &Path) -> Result<(), LoaderError> {
    let build_dir = workspace_root.join("loaders/build");
    if build_dir.exists() {
        std::fs::remove_dir_all(&build_dir).map_err(|source| LoaderError::Io {
            path: build_dir.display().to_string(),
            source,
        })?;
    }
    let compile_db = workspace_root.join("loaders/compile_commands.json");
    if compile_db.exists() {
        std::fs::remove_file(&compile_db).map_err(|source| LoaderError::Io {
            path: compile_db.display().to_string(),
            source,
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_default_zig_native_and_override_compilers() {
        let zig = resolve_compiler(
            None,
            None,
            &BuildTarget::CrossZig("x86_64-linux-gnu.2.36".into()),
        )
        .expect("zig compiler");
        assert_eq!(zig.program, "zig");
        assert_eq!(
            zig.prefix_args,
            vec!["cc", "-target", "x86_64-linux-gnu.2.36"]
        );
        assert_eq!(zig.clangd_target.as_deref(), Some("x86_64-linux-gnu"));

        let native = resolve_compiler(None, None, &BuildTarget::Native).expect("native compiler");
        assert_eq!(native.program, "cc");
        assert!(native.prefix_args.is_empty());

        let override_cc = resolve_compiler(
            Some("clang -target x86_64-linux-gnu.2.36"),
            Some("ignored"),
            &BuildTarget::Native,
        )
        .expect("override compiler");
        assert_eq!(override_cc.program, "clang");
        assert_eq!(
            override_cc.prefix_args,
            vec!["-target", "x86_64-linux-gnu.2.36"]
        );
    }

    #[test]
    fn rejects_unknown_slot_and_generates_compile_db_arguments() {
        assert!(matches!(
            select_slots(Some("nonexistent")),
            Err(LoaderError::UnknownSlot(_))
        ));
        let opts = LoaderOptions {
            arch: Arch::Aarch64,
            ..LoaderOptions::default()
        };
        let spec = resolve_compiler(None, None, &opts.build_target()).expect("zig");
        let args = compile_db_arguments(&spec, opts.arch, SLOTS[0]);
        assert_eq!(args[0], "clang");
        assert_eq!(args[1], "--target=aarch64-linux-gnu");
        assert!(args.contains(&"-fvisibility=hidden".to_string()));
        assert!(args.contains(&"audit_register/loader.c".to_string()));
        assert!(args.contains(&"build/aarch64/audit_register.so".to_string()));
    }
}
