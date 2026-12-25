use std::collections::BTreeSet;
use std::path::Path;

use thiserror::Error;

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELF_CLASS_32: u8 = 1;
const ELF_CLASS_64: u8 = 2;
const ELF_DATA_LE: u8 = 1;
const SHT_DYNAMIC: u32 = 6;
const SHT_DYNSYM: u32 = 11;
const SHT_GNU_VERNEED: u32 = 0x6fff_fffe;
const STB_GLOBAL: u8 = 1;
const STB_WEAK: u8 = 2;
const DT_NULL: u64 = 0;
const DT_NEEDED: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfClass {
    Elf32,
    Elf64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElfTarget {
    pub class: ElfClass,
    pub machine: u16,
}

struct Layout {
    word: usize,
    shoff: usize,
    shentsize: usize,
    shnum: usize,
    sh_min: usize,
    sh_offset: usize,
    sh_size: usize,
    sh_link: usize,
    sh_entsize: usize,
    sym_size: usize,
    sym_info: usize,
    sym_shndx: usize,
}

const LAYOUT_32: Layout = Layout {
    word: 4,
    shoff: 32,
    shentsize: 46,
    shnum: 48,
    sh_min: 40,
    sh_offset: 16,
    sh_size: 20,
    sh_link: 24,
    sh_entsize: 36,
    sym_size: 16,
    sym_info: 12,
    sym_shndx: 14,
};

const LAYOUT_64: Layout = Layout {
    word: 8,
    shoff: 40,
    shentsize: 58,
    shnum: 60,
    sh_min: 64,
    sh_offset: 24,
    sh_size: 32,
    sh_link: 40,
    sh_entsize: 56,
    sym_size: 24,
    sym_info: 4,
    sym_shndx: 6,
};

#[derive(Debug, Error)]
pub enum ElfError {
    #[error("failed to read {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("invalid little-endian ELF binary: {0}")]
    Malformed(&'static str),
    #[error("{slot} targets {actual:?}, expected {expected:?}")]
    TargetMismatch {
        slot: String,
        actual: ElfTarget,
        expected: ElfTarget,
    },
    #[error("unexpected exported symbols in {slot}: got {actual:?}, expected {expected:?}")]
    ExportMismatch {
        slot: String,
        actual: Vec<String>,
        expected: Vec<String>,
    },
    #[error("{slot} must be self-contained but links {needed:?}")]
    UnexpectedNeeded { slot: String, needed: Vec<String> },
    #[error("glibc version {found} in {slot} exceeds maximum {max_major}.{max_minor}")]
    GlibcTooNew {
        slot: String,
        found: String,
        max_major: u32,
        max_minor: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElfAudit {
    pub target: ElfTarget,
    pub exports: Vec<String>,
    pub needed: Vec<String>,
    pub glibc_versions: Vec<String>,
}

struct SectionHeader {
    sh_type: u32,
    offset: usize,
    size: usize,
    link: usize,
    entsize: usize,
}

/// Verifies a loader `.so` matches its target, exports only the expected ABI, and stays within max glibc.
pub fn verify_loader_elf(
    path: &Path,
    slot: &str,
    target: ElfTarget,
    expected_exports: &[&str],
    max_glibc: (u32, u32),
) -> Result<ElfAudit, ElfError> {
    let audit = inspect_elf(&read_elf(path)?)?;
    verify_audit(&audit, slot, target, expected_exports, max_glibc)?;
    Ok(audit)
}

/// Verifies a freestanding agent `.so` matches its target and links nothing.
pub fn verify_agent_elf(
    path: &Path,
    slot: &str,
    target: ElfTarget,
    expected_exports: &[&str],
) -> Result<ElfAudit, ElfError> {
    let audit = inspect_elf(&read_elf(path)?)?;
    verify_agent_audit(&audit, slot, target, expected_exports)?;
    Ok(audit)
}

fn read_elf(path: &Path) -> Result<Vec<u8>, ElfError> {
    std::fs::read(path).map_err(|source| ElfError::Read {
        path: path.display().to_string(),
        source,
    })
}

pub fn verify_agent_audit(
    audit: &ElfAudit,
    slot: &str,
    target: ElfTarget,
    expected_exports: &[&str],
) -> Result<(), ElfError> {
    verify_target(audit, slot, target)?;
    verify_exports(audit, slot, expected_exports)?;
    if !audit.needed.is_empty() || !audit.glibc_versions.is_empty() {
        return Err(ElfError::UnexpectedNeeded {
            slot: slot.into(),
            needed: audit.needed.clone(),
        });
    }
    Ok(())
}

fn verify_target(audit: &ElfAudit, slot: &str, target: ElfTarget) -> Result<(), ElfError> {
    if audit.target != target {
        return Err(ElfError::TargetMismatch {
            slot: slot.into(),
            actual: audit.target,
            expected: target,
        });
    }
    Ok(())
}

fn verify_exports(audit: &ElfAudit, slot: &str, expected_exports: &[&str]) -> Result<(), ElfError> {
    let actual_set: BTreeSet<&str> = audit.exports.iter().map(String::as_str).collect();
    let expected_set: BTreeSet<&str> = expected_exports.iter().copied().collect();
    if actual_set != expected_set {
        return Err(ElfError::ExportMismatch {
            slot: slot.into(),
            actual: actual_set.into_iter().map(String::from).collect(),
            expected: expected_set.into_iter().map(String::from).collect(),
        });
    }
    Ok(())
}

pub fn verify_audit(
    audit: &ElfAudit,
    slot: &str,
    target: ElfTarget,
    expected_exports: &[&str],
    max_glibc: (u32, u32),
) -> Result<(), ElfError> {
    verify_target(audit, slot, target)?;
    verify_exports(audit, slot, expected_exports)?;
    for ver in &audit.glibc_versions {
        if let Some(parsed) = parse_glibc_version(ver)
            && parsed > max_glibc
        {
            return Err(ElfError::GlibcTooNew {
                slot: slot.into(),
                found: ver.clone(),
                max_major: max_glibc.0,
                max_minor: max_glibc.1,
            });
        }
    }
    Ok(())
}

pub fn inspect_elf(bytes: &[u8]) -> Result<ElfAudit, ElfError> {
    let (target, layout) = parse_header(bytes)?;
    let sections = parse_section_headers(bytes, layout)?;
    let mut exports = Vec::new();
    let mut needed = Vec::new();
    let mut glibc_versions = Vec::new();
    for sec in &sections {
        match sec.sh_type {
            SHT_DYNSYM => exports = parse_dynsym_exports(bytes, sec, &sections, layout)?,
            SHT_DYNAMIC => needed = parse_needed(bytes, sec, &sections, layout)?,
            SHT_GNU_VERNEED => glibc_versions = parse_verneed_glibc(bytes, sec, &sections)?,
            _ => {}
        }
    }
    exports.sort();
    glibc_versions.sort();
    glibc_versions.dedup();
    Ok(ElfAudit {
        target,
        exports,
        needed,
        glibc_versions,
    })
}

fn parse_header(bytes: &[u8]) -> Result<(ElfTarget, &'static Layout), ElfError> {
    if bytes.len() < 52 || bytes[0..4] != ELF_MAGIC {
        return Err(ElfError::Malformed("missing ELF header"));
    }
    if bytes[5] != ELF_DATA_LE {
        return Err(ElfError::Malformed("expected little-endian ELF"));
    }
    let (class, layout) = match bytes[4] {
        ELF_CLASS_32 => (ElfClass::Elf32, &LAYOUT_32),
        ELF_CLASS_64 => (ElfClass::Elf64, &LAYOUT_64),
        _ => return Err(ElfError::Malformed("unknown ELF class")),
    };
    let machine = read_u16(bytes, 18)?;
    Ok((ElfTarget { class, machine }, layout))
}

fn parse_section_headers(bytes: &[u8], layout: &Layout) -> Result<Vec<SectionHeader>, ElfError> {
    let shoff = read_usize(bytes, layout.shoff, layout.word)?;
    let shentsize = usize::from(read_u16(bytes, layout.shentsize)?);
    let shnum = usize::from(read_u16(bytes, layout.shnum)?);
    if shentsize < layout.sh_min {
        return Err(ElfError::Malformed("section header entry too small"));
    }
    let mut sections = Vec::with_capacity(shnum);
    for idx in 0..shnum {
        let base = idx
            .checked_mul(shentsize)
            .and_then(|rel| shoff.checked_add(rel))
            .ok_or(ElfError::Malformed("section offset overflow"))?;
        let header = window(bytes, base, layout.sh_min)
            .ok_or(ElfError::Malformed("truncated section header"))?;
        sections.push(SectionHeader {
            sh_type: read_u32(header, 4)?,
            offset: read_usize(header, layout.sh_offset, layout.word)?,
            size: read_usize(header, layout.sh_size, layout.word)?,
            link: read_usize(header, layout.sh_link, 4)?,
            entsize: read_usize(header, layout.sh_entsize, layout.word)?,
        });
    }
    Ok(sections)
}

fn parse_dynsym_exports(
    bytes: &[u8],
    sec: &SectionHeader,
    sections: &[SectionHeader],
    layout: &Layout,
) -> Result<Vec<String>, ElfError> {
    let strtab = section_slice(bytes, sections, sec.link)?;
    let symtab = slice_range(bytes, sec.offset, sec.size)?;
    let step = sec.entsize.max(layout.sym_size);
    let mut exports = Vec::new();
    for sym in symtab
        .chunks(step)
        .take_while(|sym| sym.len() >= layout.sym_size)
    {
        let st_name = read_usize(sym, 0, 4)?;
        let bind = sym[layout.sym_info] >> 4;
        let shndx = read_u16(sym, layout.sym_shndx)?;
        if shndx != 0 && (bind == STB_GLOBAL || bind == STB_WEAK) {
            let name = read_cstr(strtab, st_name)?;
            if !name.is_empty() {
                exports.push(name);
            }
        }
    }
    Ok(exports)
}

fn parse_needed(
    bytes: &[u8],
    sec: &SectionHeader,
    sections: &[SectionHeader],
    layout: &Layout,
) -> Result<Vec<String>, ElfError> {
    let strtab = section_slice(bytes, sections, sec.link)?;
    let table = slice_range(bytes, sec.offset, sec.size)?;
    let mut needed = Vec::new();
    for entry in table.chunks_exact(layout.word * 2) {
        let tag = read_word(entry, 0, layout.word)?;
        if tag == DT_NULL {
            break;
        }
        if tag == DT_NEEDED {
            needed.push(read_cstr(
                strtab,
                read_usize(entry, layout.word, layout.word)?,
            )?);
        }
    }
    Ok(needed)
}

fn parse_verneed_glibc(
    bytes: &[u8],
    sec: &SectionHeader,
    sections: &[SectionHeader],
) -> Result<Vec<String>, ElfError> {
    let strtab = section_slice(bytes, sections, sec.link)?;
    let table = slice_range(bytes, sec.offset, sec.size)?;
    let mut versions = Vec::new();
    let mut off = 0usize;
    while let Some(entry) = window(table, off, 16) {
        let cnt = usize::from(read_u16(entry, 2)?);
        let aux = usize::try_from(read_u32(entry, 8)?).unwrap_or(0);
        let next = usize::try_from(read_u32(entry, 12)?).unwrap_or(0);
        let aux_off = off
            .checked_add(aux)
            .ok_or(ElfError::Malformed("vernaux offset overflow"))?;
        collect_vernaux(table, strtab, aux_off, cnt, &mut versions)?;
        if next == 0 {
            break;
        }
        off = off
            .checked_add(next)
            .ok_or(ElfError::Malformed("verneed cycle"))?;
    }
    Ok(versions)
}

fn collect_vernaux(
    table: &[u8],
    strtab: &[u8],
    mut aux_off: usize,
    cnt: usize,
    out: &mut Vec<String>,
) -> Result<(), ElfError> {
    for _ in 0..cnt {
        let aux = window(table, aux_off, 16).ok_or(ElfError::Malformed("truncated vernaux"))?;
        let name_off = usize::try_from(read_u32(aux, 8)?).unwrap_or(usize::MAX);
        let next = usize::try_from(read_u32(aux, 12)?).unwrap_or(0);
        let name = read_cstr(strtab, name_off)?;
        if name.starts_with("GLIBC_") {
            out.push(name);
        }
        if next == 0 {
            break;
        }
        aux_off = aux_off
            .checked_add(next)
            .ok_or(ElfError::Malformed("vernaux cycle"))?;
    }
    Ok(())
}

fn parse_glibc_version(tag: &str) -> Option<(u32, u32)> {
    let rest = tag.strip_prefix("GLIBC_")?;
    let mut parts = rest.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    Some((major, minor))
}

fn section_slice<'a>(
    bytes: &'a [u8],
    sections: &[SectionHeader],
    idx: usize,
) -> Result<&'a [u8], ElfError> {
    let sec = sections
        .get(idx)
        .ok_or(ElfError::Malformed("section link out of range"))?;
    slice_range(bytes, sec.offset, sec.size)
}

fn slice_range(bytes: &[u8], offset: usize, size: usize) -> Result<&[u8], ElfError> {
    window(bytes, offset, size).ok_or(ElfError::Malformed("section out of bounds"))
}

fn window(bytes: &[u8], offset: usize, len: usize) -> Option<&[u8]> {
    bytes.get(offset..)?.get(..len)
}

fn read_cstr(buf: &[u8], offset: usize) -> Result<String, ElfError> {
    let tail = buf
        .get(offset..)
        .ok_or(ElfError::Malformed("string offset out of bounds"))?;
    let nul = tail
        .iter()
        .position(|&b| b == 0)
        .ok_or(ElfError::Malformed("unterminated string"))?;
    String::from_utf8(tail[..nul].to_vec()).map_err(|_| ElfError::Malformed("invalid utf-8 symbol"))
}

fn read_u16(bytes: &[u8], off: usize) -> Result<u16, ElfError> {
    let slice = window(bytes, off, 2).ok_or(ElfError::Malformed("truncated u16"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], off: usize) -> Result<u32, ElfError> {
    let slice = window(bytes, off, 4).ok_or(ElfError::Malformed("truncated u32"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_word(bytes: &[u8], off: usize, word: usize) -> Result<u64, ElfError> {
    let slice = window(bytes, off, word).ok_or(ElfError::Malformed("truncated word"))?;
    let mut buf = [0u8; 8];
    buf[..word].copy_from_slice(slice);
    Ok(u64::from_le_bytes(buf))
}

fn read_usize(bytes: &[u8], off: usize, word: usize) -> Result<usize, ElfError> {
    usize::try_from(read_word(bytes, off, word)?)
        .map_err(|_| ElfError::Malformed("offset overflow"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::Arch;

    const EM_386: u16 = 3;
    const EM_ARM: u16 = 40;
    const EM_X86_64: u16 = 62;
    const EM_AARCH64: u16 = 183;
    const LOADER_ABI: [&str; 3] = ["la_version", "la_objopen", "la_symbind64"];

    // Restated from the ELF spec so a wrong parser table cannot agree with its own fixture.
    const SPEC_32: Layout = Layout {
        word: 4,
        shoff: 32,
        shentsize: 46,
        shnum: 48,
        sh_min: 40,
        sh_offset: 16,
        sh_size: 20,
        sh_link: 24,
        sh_entsize: 36,
        sym_size: 16,
        sym_info: 12,
        sym_shndx: 14,
    };

    const SPEC_64: Layout = Layout {
        word: 8,
        shoff: 40,
        shentsize: 58,
        shnum: 60,
        sh_min: 64,
        sh_offset: 24,
        sh_size: 32,
        sh_link: 40,
        sh_entsize: 56,
        sym_size: 24,
        sym_info: 4,
        sym_shndx: 6,
    };

    struct Fixture<'a> {
        target: ElfTarget,
        exports: &'a [&'a str],
        needed: &'a [&'a str],
        glibc: &'a [&'a str],
    }

    fn elf64(exports: &'static [&'static str], glibc: &'static [&'static str]) -> Fixture<'static> {
        Fixture {
            target: ElfTarget {
                class: ElfClass::Elf64,
                machine: EM_X86_64,
            },
            exports,
            needed: &[],
            glibc,
        }
    }

    fn arm_agent(needed: &'static [&'static str]) -> Fixture<'static> {
        Fixture {
            target: ElfTarget {
                class: ElfClass::Elf32,
                machine: EM_ARM,
            },
            exports: &["Agent_OnAttach"],
            needed,
            glibc: &[],
        }
    }

    fn build_elf(fixture: &Fixture) -> Vec<u8> {
        let layout = match fixture.target.class {
            ElfClass::Elf32 => &SPEC_32,
            ElfClass::Elf64 => &SPEC_64,
        };
        let mut dynstr = vec![0u8];
        let sym_offsets = push_cstrs(&mut dynstr, fixture.exports);
        let needed_offsets = push_cstrs(&mut dynstr, fixture.needed);
        let ver_offsets = push_cstrs(&mut dynstr, fixture.glibc);
        let sections = [
            (3, dynstr, 0),
            (
                SHT_DYNSYM,
                encode_dynsym(layout, &sym_offsets),
                layout.sym_size,
            ),
            (SHT_DYNAMIC, encode_dynamic(layout, &needed_offsets), 0),
            (SHT_GNU_VERNEED, encode_verneed(&ver_offsets), 0),
        ];

        let mut buf = vec![0u8; 64];
        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[4] = match fixture.target.class {
            ElfClass::Elf32 => ELF_CLASS_32,
            ElfClass::Elf64 => ELF_CLASS_64,
        };
        buf[5] = ELF_DATA_LE;
        buf[18..20].copy_from_slice(&fixture.target.machine.to_le_bytes());

        let mut placed = Vec::new();
        for (sh_type, body, ent) in &sections {
            placed.push((*sh_type, buf.len(), body.len(), *ent));
            buf.extend_from_slice(body);
        }
        let shoff = buf.len() as u64;
        write_word(&mut buf, layout.shoff, layout.word, shoff);
        buf[layout.shentsize..layout.shentsize + 2]
            .copy_from_slice(&(layout.sh_min as u16).to_le_bytes());
        buf[layout.shnum..layout.shnum + 2]
            .copy_from_slice(&((placed.len() + 1) as u16).to_le_bytes());

        append_shdr(&mut buf, layout, (0, 0, 0, 0), 0);
        for (idx, entry) in placed.into_iter().enumerate() {
            append_shdr(&mut buf, layout, entry, u32::from(idx != 0));
        }
        buf
    }

    fn write_word(buf: &mut [u8], off: usize, word: usize, value: u64) {
        buf[off..off + word].copy_from_slice(&value.to_le_bytes()[..word]);
    }

    fn push_cstrs(strtab: &mut Vec<u8>, names: &[&str]) -> Vec<u32> {
        let mut offsets = Vec::with_capacity(names.len());
        for name in names {
            offsets.push(strtab.len() as u32);
            strtab.extend_from_slice(name.as_bytes());
            strtab.push(0);
        }
        offsets
    }

    fn encode_dynsym(layout: &Layout, sym_offsets: &[u32]) -> Vec<u8> {
        let mut dynsym = vec![0u8; layout.sym_size];
        for name_off in sym_offsets {
            let mut ent = vec![0u8; layout.sym_size];
            ent[0..4].copy_from_slice(&name_off.to_le_bytes());
            ent[layout.sym_info] = STB_GLOBAL << 4;
            ent[layout.sym_shndx..layout.sym_shndx + 2].copy_from_slice(&1u16.to_le_bytes());
            dynsym.extend_from_slice(&ent);
        }
        dynsym
    }

    fn encode_dynamic(layout: &Layout, needed_offsets: &[u32]) -> Vec<u8> {
        let mut out = vec![0u8; (needed_offsets.len() + 1) * layout.word * 2];
        for (idx, name_off) in needed_offsets.iter().enumerate() {
            let base = idx * layout.word * 2;
            write_word(&mut out, base, layout.word, DT_NEEDED);
            write_word(
                &mut out,
                base + layout.word,
                layout.word,
                u64::from(*name_off),
            );
        }
        out
    }

    fn encode_verneed(ver_offsets: &[u32]) -> Vec<u8> {
        if ver_offsets.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut hdr = [0u8; 16];
        hdr[0..2].copy_from_slice(&1u16.to_le_bytes());
        hdr[2..4].copy_from_slice(&(ver_offsets.len() as u16).to_le_bytes());
        hdr[8..12].copy_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&hdr);
        for (idx, off) in ver_offsets.iter().enumerate() {
            let mut aux = [0u8; 16];
            aux[8..12].copy_from_slice(&off.to_le_bytes());
            let next = if idx + 1 < ver_offsets.len() {
                16u32
            } else {
                0
            };
            aux[12..16].copy_from_slice(&next.to_le_bytes());
            out.extend_from_slice(&aux);
        }
        out
    }

    fn append_shdr(
        buf: &mut Vec<u8>,
        layout: &Layout,
        (sh_type, off, size, ent): (u32, usize, usize, usize),
        link: u32,
    ) {
        let mut sh = vec![0u8; layout.sh_min];
        sh[4..8].copy_from_slice(&sh_type.to_le_bytes());
        write_word(&mut sh, layout.sh_offset, layout.word, off as u64);
        write_word(&mut sh, layout.sh_size, layout.word, size as u64);
        sh[layout.sh_link..layout.sh_link + 4].copy_from_slice(&link.to_le_bytes());
        write_word(&mut sh, layout.sh_entsize, layout.word, ent as u64);
        buf.extend_from_slice(&sh);
    }

    fn audit_of(fixture: &Fixture) -> ElfAudit {
        inspect_elf(&build_elf(fixture)).expect("parse elf")
    }

    fn verify_loader(audit: &ElfAudit, arch: Arch) -> Result<(), ElfError> {
        verify_audit(
            audit,
            "audit_register",
            arch.elf_target(),
            &LOADER_ABI,
            (2, 36),
        )
    }

    #[test]
    fn accepts_exact_abi_exports_within_glibc_ceiling() {
        let audit = audit_of(&elf64(&LOADER_ABI, &["GLIBC_2.2.5", "GLIBC_2.36"]));
        verify_loader(&audit, Arch::X86_64).expect("audit ok");
    }

    #[test]
    fn loader_must_match_the_requested_arch() {
        let arm64 = Fixture {
            target: ElfTarget {
                class: ElfClass::Elf64,
                machine: EM_AARCH64,
            },
            ..elf64(&LOADER_ABI, &["GLIBC_2.36"])
        };
        let audit = audit_of(&arm64);
        verify_loader(&audit, Arch::Aarch64).expect("arm64 loader");
        assert!(matches!(
            verify_loader(&audit, Arch::X86_64),
            Err(ElfError::TargetMismatch { .. })
        ));
    }

    #[test]
    fn rejects_leaked_export_and_excessive_glibc_version() {
        let leaked = audit_of(&elf64(
            &["la_version", "la_objopen", "la_symbind64", "helper_leak"],
            &["GLIBC_2.14"],
        ));
        assert!(matches!(
            verify_loader(&leaked, Arch::X86_64),
            Err(ElfError::ExportMismatch { .. })
        ));

        let too_new = audit_of(&elf64(&LOADER_ABI, &["GLIBC_2.38"]));
        assert!(matches!(
            verify_loader(&too_new, Arch::X86_64),
            Err(ElfError::GlibcTooNew { .. })
        ));
    }

    #[test]
    fn hostile_offsets_fail_cleanly() {
        let elf = build_elf(&elf64(&LOADER_ABI, &[]));
        let shoff = read_usize(&elf, SPEC_64.shoff, SPEC_64.word).expect("shoff");

        let mut far_headers = elf.clone();
        write_word(&mut far_headers, SPEC_64.shoff, SPEC_64.word, u64::MAX - 2);
        assert!(matches!(
            inspect_elf(&far_headers),
            Err(ElfError::Malformed(_))
        ));

        let mut huge_stride = elf;
        let dynsym_entsize = shoff + 2 * SPEC_64.sh_min + SPEC_64.sh_entsize;
        write_word(&mut huge_stride, dynsym_entsize, SPEC_64.word, u64::MAX);
        inspect_elf(&huge_stride).expect("oversized stride reads only the first symbol");
    }

    #[test]
    fn agent_must_match_target_and_link_nothing() {
        let arm = ElfTarget {
            class: ElfClass::Elf32,
            machine: EM_ARM,
        };
        let clean = audit_of(&arm_agent(&[]));
        verify_agent_audit(&clean, "jvmti_attach", arm, &["Agent_OnAttach"]).expect("clean agent");

        let linked = audit_of(&arm_agent(&["libc.so"]));
        assert_eq!(linked.needed, vec!["libc.so"]);
        assert!(matches!(
            verify_agent_audit(&linked, "jvmti_attach", arm, &["Agent_OnAttach"]),
            Err(ElfError::UnexpectedNeeded { .. })
        ));

        let x86 = ElfTarget {
            class: ElfClass::Elf32,
            machine: EM_386,
        };
        assert!(matches!(
            verify_agent_audit(&clean, "jvmti_attach", x86, &["Agent_OnAttach"]),
            Err(ElfError::TargetMismatch { .. })
        ));
    }
}
