use std::collections::BTreeSet;
use std::path::Path;

use thiserror::Error;

const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const ELF_CLASS_64: u8 = 2;
const ELF_DATA_LE: u8 = 1;
const SHT_DYNSYM: u32 = 11;
const SHT_GNU_VERNEED: u32 = 0x6fff_fffe;
const STB_GLOBAL: u8 = 1;
const STB_WEAK: u8 = 2;
const SYM_ENTRY_SIZE: usize = 24;

#[derive(Debug, Error)]
pub enum ElfError {
    #[error("failed to read {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("invalid ELF64 little-endian binary: {0}")]
    Malformed(&'static str),
    #[error("unexpected exported symbols in {slot}: got {actual:?}, expected {expected:?}")]
    ExportMismatch {
        slot: String,
        actual: Vec<String>,
        expected: Vec<String>,
    },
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
    pub exports: Vec<String>,
    pub glibc_versions: Vec<String>,
}

struct SectionHeader {
    sh_type: u32,
    offset: usize,
    size: usize,
    link: usize,
    entsize: usize,
}

/// Verifies a compiled loader `.so` exports only expected ABI symbols and stays within max glibc.
pub fn verify_loader_elf(
    path: &Path,
    slot: &str,
    expected_exports: &[&str],
    max_glibc: (u32, u32),
) -> Result<ElfAudit, ElfError> {
    let bytes = std::fs::read(path).map_err(|source| ElfError::Read {
        path: path.display().to_string(),
        source,
    })?;
    let audit = inspect_elf64(&bytes)?;
    verify_audit(&audit, slot, expected_exports, max_glibc)?;
    Ok(audit)
}

pub fn verify_audit(
    audit: &ElfAudit,
    slot: &str,
    expected_exports: &[&str],
    max_glibc: (u32, u32),
) -> Result<(), ElfError> {
    let actual_set: BTreeSet<&str> = audit.exports.iter().map(String::as_str).collect();
    let expected_set: BTreeSet<&str> = expected_exports.iter().copied().collect();
    if actual_set != expected_set {
        return Err(ElfError::ExportMismatch {
            slot: slot.into(),
            actual: actual_set.into_iter().map(String::from).collect(),
            expected: expected_set.into_iter().map(String::from).collect(),
        });
    }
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

pub fn inspect_elf64(bytes: &[u8]) -> Result<ElfAudit, ElfError> {
    let sections = parse_section_headers(bytes)?;
    let mut exports = Vec::new();
    let mut glibc_versions = Vec::new();
    for sec in &sections {
        if sec.sh_type == SHT_DYNSYM {
            exports = parse_dynsym_exports(bytes, sec, &sections)?;
        } else if sec.sh_type == SHT_GNU_VERNEED {
            glibc_versions = parse_verneed_glibc(bytes, sec, &sections)?;
        }
    }
    exports.sort();
    glibc_versions.sort();
    glibc_versions.dedup();
    Ok(ElfAudit {
        exports,
        glibc_versions,
    })
}

fn parse_section_headers(bytes: &[u8]) -> Result<Vec<SectionHeader>, ElfError> {
    if bytes.len() < 64 || bytes[0..4] != ELF_MAGIC {
        return Err(ElfError::Malformed("missing ELF header"));
    }
    if bytes[4] != ELF_CLASS_64 || bytes[5] != ELF_DATA_LE {
        return Err(ElfError::Malformed("expected 64-bit little-endian ELF"));
    }
    let shoff = usize::try_from(read_u64(bytes, 40)?).map_err(|_| ElfError::Malformed("shoff"))?;
    let shentsize = usize::from(read_u16(bytes, 58)?);
    let shnum = usize::from(read_u16(bytes, 60)?);
    if shentsize < 64 {
        return Err(ElfError::Malformed("section header entry too small"));
    }
    let mut sections = Vec::with_capacity(shnum);
    for idx in 0..shnum {
        let base = shoff
            .checked_add(idx * shentsize)
            .ok_or(ElfError::Malformed("section offset overflow"))?;
        let sh_type = read_u32(bytes, base + 4)?;
        let offset = usize::try_from(read_u64(bytes, base + 24)?)
            .map_err(|_| ElfError::Malformed("section file offset"))?;
        let size = usize::try_from(read_u64(bytes, base + 32)?)
            .map_err(|_| ElfError::Malformed("section size"))?;
        let link = usize::try_from(read_u32(bytes, base + 40)?)
            .map_err(|_| ElfError::Malformed("section link"))?;
        let entsize = usize::try_from(read_u64(bytes, base + 56)?)
            .map_err(|_| ElfError::Malformed("section entsize"))?;
        sections.push(SectionHeader {
            sh_type,
            offset,
            size,
            link,
            entsize,
        });
    }
    Ok(sections)
}

fn parse_dynsym_exports(
    bytes: &[u8],
    sec: &SectionHeader,
    sections: &[SectionHeader],
) -> Result<Vec<String>, ElfError> {
    let strtab = section_slice(bytes, sections, sec.link)?;
    let symtab = slice_range(bytes, sec.offset, sec.size)?;
    let step = sec.entsize.max(SYM_ENTRY_SIZE);
    let mut exports = Vec::new();
    let mut pos = 0;
    while pos + SYM_ENTRY_SIZE <= symtab.len() {
        let st_name = usize::try_from(read_u32(symtab, pos)?).unwrap_or(usize::MAX);
        let bind = symtab[pos + 4] >> 4;
        let shndx = read_u16(symtab, pos + 6)?;
        if shndx != 0 && (bind == STB_GLOBAL || bind == STB_WEAK) {
            let name = read_cstr(strtab, st_name)?;
            if !name.is_empty() {
                exports.push(name);
            }
        }
        pos += step;
    }
    Ok(exports)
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
    while off + 16 <= table.len() {
        let cnt = usize::from(read_u16(table, off + 2)?);
        let aux = usize::try_from(read_u32(table, off + 8)?).unwrap_or(0);
        let next = usize::try_from(read_u32(table, off + 12)?).unwrap_or(0);
        collect_vernaux(table, strtab, off + aux, cnt, &mut versions)?;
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
        if aux_off + 16 > table.len() {
            return Err(ElfError::Malformed("truncated vernaux"));
        }
        let name_off = usize::try_from(read_u32(table, aux_off + 8)?).unwrap_or(usize::MAX);
        let next = usize::try_from(read_u32(table, aux_off + 12)?).unwrap_or(0);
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
    let end = offset
        .checked_add(size)
        .ok_or(ElfError::Malformed("range overflow"))?;
    bytes
        .get(offset..end)
        .ok_or(ElfError::Malformed("section out of bounds"))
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
    let slice = bytes
        .get(off..off + 2)
        .ok_or(ElfError::Malformed("truncated u16"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], off: usize) -> Result<u32, ElfError> {
    let slice = bytes
        .get(off..off + 4)
        .ok_or(ElfError::Malformed("truncated u32"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64(bytes: &[u8], off: usize) -> Result<u64, ElfError> {
    let slice = bytes
        .get(off..off + 8)
        .ok_or(ElfError::Malformed("truncated u64"))?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_minimal_elf(exports: &[&str], glibc_tags: &[&str]) -> Vec<u8> {
        let mut dynstr = vec![0u8];
        let sym_offsets = push_cstrs(&mut dynstr, exports);
        let ver_offsets = push_cstrs(&mut dynstr, glibc_tags);
        let dynsym = encode_dynsym(&sym_offsets);
        let verneed = encode_verneed(&ver_offsets);

        let mut buf = vec![0u8; 64];
        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[4] = ELF_CLASS_64;
        buf[5] = ELF_DATA_LE;

        let dynstr_off = buf.len();
        buf.extend_from_slice(&dynstr);
        let dynsym_off = buf.len();
        buf.extend_from_slice(&dynsym);
        let verneed_off = buf.len();
        buf.extend_from_slice(&verneed);

        let shoff = buf.len() as u64;
        buf[40..48].copy_from_slice(&shoff.to_le_bytes());
        buf[58..60].copy_from_slice(&64u16.to_le_bytes());
        buf[60..62].copy_from_slice(&4u16.to_le_bytes());

        append_shdr(&mut buf, 0, 0, 0, 0, 0);
        append_shdr(&mut buf, 3, dynstr_off, dynstr.len(), 0, 0);
        append_shdr(
            &mut buf,
            SHT_DYNSYM,
            dynsym_off,
            dynsym.len(),
            1,
            SYM_ENTRY_SIZE,
        );
        append_shdr(&mut buf, SHT_GNU_VERNEED, verneed_off, verneed.len(), 1, 0);
        buf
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

    fn encode_dynsym(sym_offsets: &[u32]) -> Vec<u8> {
        let mut dynsym = vec![0u8; SYM_ENTRY_SIZE];
        for name_off in sym_offsets {
            let mut ent = [0u8; SYM_ENTRY_SIZE];
            ent[0..4].copy_from_slice(&name_off.to_le_bytes());
            ent[4] = STB_GLOBAL << 4;
            ent[6..8].copy_from_slice(&1u16.to_le_bytes());
            dynsym.extend_from_slice(&ent);
        }
        dynsym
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
        sh_type: u32,
        off: usize,
        size: usize,
        link: u32,
        ent: usize,
    ) {
        let mut sh = [0u8; 64];
        sh[4..8].copy_from_slice(&sh_type.to_le_bytes());
        sh[24..32].copy_from_slice(&(off as u64).to_le_bytes());
        sh[32..40].copy_from_slice(&(size as u64).to_le_bytes());
        sh[40..44].copy_from_slice(&link.to_le_bytes());
        sh[56..64].copy_from_slice(&(ent as u64).to_le_bytes());
        buf.extend_from_slice(&sh);
    }

    #[test]
    fn accepts_exact_abi_exports_within_glibc_ceiling() {
        let elf = build_minimal_elf(
            &["la_version", "la_objopen", "la_symbind64"],
            &["GLIBC_2.2.5", "GLIBC_2.36"],
        );
        let audit = inspect_elf64(&elf).expect("parse elf");
        verify_audit(
            &audit,
            "audit_register",
            &["la_version", "la_objopen", "la_symbind64"],
            (2, 36),
        )
        .expect("audit ok");
    }

    #[test]
    fn rejects_leaked_export_and_excessive_glibc_version() {
        let leaked = build_minimal_elf(
            &["la_version", "la_objopen", "la_symbind64", "helper_leak"],
            &["GLIBC_2.14"],
        );
        let leaked_audit = inspect_elf64(&leaked).expect("parse leaked elf");
        assert!(matches!(
            verify_audit(
                &leaked_audit,
                "audit_register",
                &["la_version", "la_objopen", "la_symbind64"],
                (2, 36),
            ),
            Err(ElfError::ExportMismatch { .. })
        ));

        let too_new = build_minimal_elf(
            &["la_version", "la_objopen", "la_symbind64"],
            &["GLIBC_2.38"],
        );
        let too_new_audit = inspect_elf64(&too_new).expect("parse too-new elf");
        assert!(matches!(
            verify_audit(
                &too_new_audit,
                "audit_register",
                &["la_version", "la_objopen", "la_symbind64"],
                (2, 36),
            ),
            Err(ElfError::GlibcTooNew { .. })
        ));
    }
}
