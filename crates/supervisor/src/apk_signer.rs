use std::io::{Read, Seek, SeekFrom};

use sha2::{Digest, Sha256};

use crate::SupervisorError;

const EOCD_MAGIC: u32 = 0x0605_4b50;
const EOCD_LEN: usize = 22;
const MAX_COMMENT_LEN: usize = 0xffff;
const ZIP64_LOCATOR_MAGIC: u32 = 0x0706_4b50;
const ZIP64_LOCATOR_LEN: usize = 20;
const SIG_BLOCK_MAGIC: &[u8; 16] = b"APK Sig Block 42";
const SIG_BLOCK_FOOTER_LEN: usize = 24;
const MAX_SIG_BLOCK_LEN: u64 = 16 << 20;
const V2_BLOCK_ID: u32 = 0x7109_871a;
const V3_BLOCK_ID: u32 = 0xf053_68c0;
const V31_BLOCK_ID: u32 = 0x1b93_ad61;
const SIGNER_BLOCK_IDS: [u32; 3] = [V2_BLOCK_ID, V3_BLOCK_ID, V31_BLOCK_ID];
/// Schemes the API 30 installer verifies; lacking both, it trusts a v1 signature this module never inspects.
const BASELINE_BLOCK_IDS: [u32; 2] = [V2_BLOCK_ID, V3_BLOCK_ID];

/// Fails unless the package has a v2 or v3 signer and every v2/v3/v3.1 signer certificate hashes to `expected`.
pub fn ensure_signed_by<R: Read + Seek>(
    apk: &mut R,
    expected: &str,
) -> Result<(), SupervisorError> {
    let pairs = read_signing_block(apk)?.unwrap_or_default();
    let mut baseline_signed = false;
    for (id, value) in id_value_pairs(&pairs)? {
        if !SIGNER_BLOCK_IDS.contains(&id) {
            continue;
        }
        let mut signers = Fields(Fields(value).prefixed()?);
        while !signers.0.is_empty() {
            let digest = first_cert_digest(signers.prefixed()?)?;
            if !digest.eq_ignore_ascii_case(expected) {
                return Err(signer_mismatch(expected, digest));
            }
            baseline_signed |= BASELINE_BLOCK_IDS.contains(&id);
        }
    }
    if !baseline_signed {
        return Err(signer_mismatch(expected, "no v2/v3 signature".to_owned()));
    }
    Ok(())
}

fn signer_mismatch(expected: &str, found: String) -> SupervisorError {
    SupervisorError::PackageSigner {
        expected: expected.to_owned(),
        found,
    }
}

fn read_signing_block<R: Read + Seek>(apk: &mut R) -> Result<Option<Vec<u8>>, SupervisorError> {
    let file_len = apk.seek(SeekFrom::End(0))?;
    let tail_window = EOCD_LEN + MAX_COMMENT_LEN + ZIP64_LOCATOR_LEN;
    let tail_start = file_len.saturating_sub(tail_window as u64);
    let tail = read_at(apk, tail_start, (file_len - tail_start) as usize)?;
    let eocd = find_eocd(&tail).ok_or(malformed("no end of central directory"))?;
    let zip64 = eocd
        .checked_sub(ZIP64_LOCATOR_LEN)
        .is_some_and(|pos| u32_le(&tail[pos..]) == ZIP64_LOCATOR_MAGIC);
    if zip64 {
        return Err(malformed("zip64 packages are unsupported"));
    }
    let cd_size = u64::from(u32_le(&tail[eocd + 12..]));
    let cd_offset = u64::from(u32_le(&tail[eocd + 16..]));
    if cd_offset + cd_size != tail_start + eocd as u64 {
        return Err(malformed(
            "central directory does not end at its end record",
        ));
    }
    let Some(footer_offset) = cd_offset.checked_sub(SIG_BLOCK_FOOTER_LEN as u64) else {
        return Ok(None);
    };
    let footer = read_at(apk, footer_offset, SIG_BLOCK_FOOTER_LEN)?;
    if footer[8..] != SIG_BLOCK_MAGIC[..] {
        return Ok(None);
    }
    let size = u64_le(&footer);
    if !(SIG_BLOCK_FOOTER_LEN as u64..=MAX_SIG_BLOCK_LEN).contains(&size) || size + 8 > cd_offset {
        return Err(malformed("signing block size out of range"));
    }
    let block = read_at(apk, cd_offset - size - 8, size as usize + 8)?;
    if u64_le(&block) != size {
        return Err(malformed("signing block sizes disagree"));
    }
    Ok(Some(block[8..block.len() - SIG_BLOCK_FOOTER_LEN].to_vec()))
}

/// Matches Android's scan order: the record nearest EOF whose comment length reaches EOF wins.
fn find_eocd(tail: &[u8]) -> Option<usize> {
    let last = tail.len().checked_sub(EOCD_LEN)?;
    (0..=last.min(MAX_COMMENT_LEN)).find_map(|comment_len| {
        let pos = last - comment_len;
        let declared = u16::from_le_bytes([tail[pos + 20], tail[pos + 21]]);
        (u32_le(&tail[pos..]) == EOCD_MAGIC && usize::from(declared) == comment_len).then_some(pos)
    })
}

fn id_value_pairs(mut rest: &[u8]) -> Result<Vec<(u32, &[u8])>, SupervisorError> {
    let mut pairs = Vec::new();
    while let Some((len, tail)) = rest.split_first_chunk::<8>() {
        let len = usize::try_from(u64::from_le_bytes(*len))
            .ok()
            .filter(|len| (4..=tail.len()).contains(len))
            .ok_or(malformed("signing block entry length out of range"))?;
        let (entry, next) = tail.split_at(len);
        pairs.push((u32_le(entry), &entry[4..]));
        rest = next;
    }
    if !rest.is_empty() {
        return Err(malformed("truncated signing block entry"));
    }
    Ok(pairs)
}

fn first_cert_digest(signer: &[u8]) -> Result<String, SupervisorError> {
    let mut signed_data = Fields(Fields(signer).prefixed()?);
    signed_data.prefixed()?;
    let cert = Fields(signed_data.prefixed()?).prefixed()?;
    if cert.is_empty() {
        return Err(malformed("empty signer certificate"));
    }
    Ok(hex::encode(Sha256::digest(cert)))
}

/// Cursor over a sequence of u32-length-prefixed fields.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn prefixed(&mut self) -> Result<&'a [u8], SupervisorError> {
        let (len, rest) = self
            .0
            .split_first_chunk::<4>()
            .ok_or(malformed("truncated length prefix"))?;
        let len = u32::from_le_bytes(*len) as usize;
        if len > rest.len() {
            return Err(malformed("length prefix exceeds its container"));
        }
        let (item, rest) = rest.split_at(len);
        self.0 = rest;
        Ok(item)
    }
}

fn read_at<R: Read + Seek>(
    apk: &mut R,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, SupervisorError> {
    let mut buf = vec![0; len];
    apk.seek(SeekFrom::Start(offset))?;
    apk.read_exact(&mut buf)?;
    Ok(buf)
}

fn malformed(reason: &'static str) -> SupervisorError {
    SupervisorError::MalformedPackage(reason)
}

fn u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn u64_le(bytes: &[u8]) -> u64 {
    let mut buf = [0; 8];
    buf.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(buf)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    const PADDING: u32 = 0x4272_6577;
    const VENDOR: &[u8] = b"vendor";
    const OTHER: &[u8] = b"someone";

    fn prefixed(bytes: &[u8]) -> Vec<u8> {
        [&(bytes.len() as u32).to_le_bytes()[..], bytes].concat()
    }

    fn signer(cert: &[u8]) -> Vec<u8> {
        let signed_data = [prefixed(&[]), prefixed(&prefixed(cert)), prefixed(&[])].concat();
        [prefixed(&signed_data), prefixed(&[]), prefixed(&[])].concat()
    }

    fn scheme(certs: &[&[u8]]) -> Vec<u8> {
        let signers: Vec<u8> = certs.iter().flat_map(|c| prefixed(&signer(c))).collect();
        prefixed(&signers)
    }

    fn pairs(entries: &[(u32, Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (id, value) in entries {
            body.extend(((value.len() + 4) as u64).to_le_bytes());
            body.extend(id.to_le_bytes());
            body.extend(value);
        }
        body
    }

    fn wrap(body: &[u8]) -> Vec<u8> {
        let size = ((body.len() + SIG_BLOCK_FOOTER_LEN) as u64).to_le_bytes();
        [&size[..], body, &size[..], &SIG_BLOCK_MAGIC[..]].concat()
    }

    fn signing_block(entries: &[(u32, Vec<u8>)]) -> Vec<u8> {
        wrap(&pairs(entries))
    }

    /// Lays out entries, signing block, central directory (ending in `cd_tail`) and end record.
    fn apk_with(block: &[u8], cd_tail: &[u8], comment: &[u8]) -> Vec<u8> {
        let entries = b"PK\x03\x04 local file entries".to_vec();
        let cd = [&b"PK\x01\x02 central directory"[..], cd_tail].concat();
        let cd_offset = (entries.len() + block.len()) as u32;
        let mut out = [entries, block.to_vec(), cd.clone()].concat();
        out.extend(EOCD_MAGIC.to_le_bytes());
        out.extend([0; 8]);
        out.extend((cd.len() as u32).to_le_bytes());
        out.extend(cd_offset.to_le_bytes());
        out.extend((comment.len() as u16).to_le_bytes());
        out.extend(comment);
        out
    }

    fn apk(block: &[u8]) -> Vec<u8> {
        apk_with(block, b"", b"")
    }

    fn check(bytes: Vec<u8>) -> Result<(), SupervisorError> {
        ensure_signed_by(&mut Cursor::new(bytes), &sha(VENDOR))
    }

    fn sha(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn found(result: Result<(), SupervisorError>) -> Option<String> {
        match result {
            Err(SupervisorError::PackageSigner { found, .. }) => Some(found),
            _ => None,
        }
    }

    fn is_malformed(result: Result<(), SupervisorError>) -> bool {
        matches!(result, Err(SupervisorError::MalformedPackage(_)))
    }

    #[test]
    fn accepts_vendor_signers_under_each_baseline_scheme() {
        check(apk(&signing_block(&[(V2_BLOCK_ID, scheme(&[VENDOR]))]))).expect("v2");
        check(apk(&signing_block(&[(V3_BLOCK_ID, scheme(&[VENDOR]))]))).expect("v3");
        let all = signing_block(&[
            (V2_BLOCK_ID, scheme(&[VENDOR])),
            (PADDING, vec![0; 12]),
            (V3_BLOCK_ID, scheme(&[VENDOR, VENDOR])),
            (V31_BLOCK_ID, scheme(&[VENDOR])),
        ]);
        check(apk(&all)).expect("every scheme");
        let upper = sha(VENDOR).to_ascii_uppercase();
        ensure_signed_by(&mut Cursor::new(apk(&all)), &upper).expect("case-insensitive pin");
    }

    #[test]
    fn rejects_any_foreign_signer() {
        let other = signing_block(&[(V2_BLOCK_ID, scheme(&[OTHER]))]);
        assert_eq!(found(check(apk(&other))), Some(sha(OTHER)));

        let mixed = signing_block(&[
            (V2_BLOCK_ID, scheme(&[VENDOR])),
            (V3_BLOCK_ID, scheme(&[VENDOR, OTHER])),
        ]);
        assert_eq!(found(check(apk(&mixed))), Some(sha(OTHER)));

        let rotated = signing_block(&[
            (V2_BLOCK_ID, scheme(&[VENDOR])),
            (V31_BLOCK_ID, scheme(&[OTHER])),
        ]);
        assert_eq!(found(check(apk(&rotated))), Some(sha(OTHER)));
    }

    #[test]
    fn requires_a_signer_the_api_30_installer_verifies() {
        let unsigned = Some("no v2/v3 signature".to_owned());
        let v31_only = signing_block(&[(V31_BLOCK_ID, scheme(&[VENDOR]))]);
        assert_eq!(found(check(apk(&v31_only))), unsigned);
        let empty_v3 = signing_block(&[(V3_BLOCK_ID, scheme(&[]))]);
        assert_eq!(found(check(apk(&empty_v3))), unsigned);
        let padding_only = signing_block(&[(PADDING, vec![0; 8])]);
        assert_eq!(found(check(apk(&padding_only))), unsigned);
        assert_eq!(found(check(apk(b""))), unsigned);
    }

    #[test]
    fn picks_the_end_record_android_picks() {
        let block = signing_block(&[(V2_BLOCK_ID, scheme(&[VENDOR]))]);
        let mut inconsistent = EOCD_MAGIC.to_le_bytes().to_vec();
        inconsistent.extend([0; 30]);
        check(apk_with(&block, b"", &inconsistent)).expect("skips a magic whose length is wrong");

        let mut nearer = EOCD_MAGIC.to_le_bytes().to_vec();
        nearer.extend([0; EOCD_LEN - 4]);
        assert!(is_malformed(check(apk_with(&block, b"", &nearer))));
    }

    #[test]
    fn rejects_a_zip64_locator_even_behind_a_maximal_comment() {
        let block = signing_block(&[(V2_BLOCK_ID, scheme(&[VENDOR]))]);
        let mut locator = ZIP64_LOCATOR_MAGIC.to_le_bytes().to_vec();
        locator.extend([0; ZIP64_LOCATOR_LEN - 4]);
        for comment in [vec![], vec![0; MAX_COMMENT_LEN]] {
            assert!(is_malformed(check(apk_with(&block, &locator, &comment))));
        }
    }

    #[test]
    fn hostile_lengths_are_malformed() {
        let valid = signing_block(&[(V2_BLOCK_ID, scheme(&[VENDOR]))]);

        for len in [u64::MAX, 2] {
            let mut bad_entry = valid.clone();
            bad_entry[8..16].copy_from_slice(&len.to_le_bytes());
            assert!(is_malformed(check(apk(&bad_entry))));
        }

        let trailing = wrap(&[pairs(&[(V2_BLOCK_ID, scheme(&[VENDOR]))]), vec![0; 3]].concat());
        assert!(is_malformed(check(apk(&trailing))));

        let mut overlong_prefix = scheme(&[VENDOR]);
        overlong_prefix[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(is_malformed(check(apk(&signing_block(&[(
            V2_BLOCK_ID,
            overlong_prefix
        )])))));

        let mut sizes_disagree = valid.clone();
        sizes_disagree[0] ^= 1;
        assert!(is_malformed(check(apk(&sizes_disagree))));

        let footer = valid.len() - SIG_BLOCK_FOOTER_LEN;
        for size in [16, u64::MAX, MAX_SIG_BLOCK_LEN] {
            let mut bad_size = valid.clone();
            bad_size[footer..footer + 8].copy_from_slice(&size.to_le_bytes());
            assert!(is_malformed(check(apk(&bad_size))));
        }

        let mut cd_past_end = apk(&valid);
        let cd_field = cd_past_end.len() - 6;
        cd_past_end[cd_field..cd_field + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(is_malformed(check(cd_past_end)));

        let mut truncated = apk(&valid);
        truncated.truncate(truncated.len() - 3);
        assert!(is_malformed(check(truncated)));
    }
}
