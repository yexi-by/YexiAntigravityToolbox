use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};

const FUSE_SENTINEL: &[u8] = b"dL7pKGdnNz796PbbjQWNKmHXBZaB9tsX";
/// Index of `EnableEmbeddedAsarIntegrityValidation` in Electron FuseV1Options.
const FUSE_ASAR_INTEGRITY_INDEX: usize = 4;
const ASAR_RECORD_PREFIX: &[u8] = br#"{"file":"resources\\app.asar","alg":"SHA256","value":""#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrityInfo {
    pub fuse_enforced: bool,
    pub embedded_hash: Option<String>,
    pub hash_offset: Option<usize>,
}

pub fn inspect_executable(exe_path: &Path) -> Result<IntegrityInfo> {
    let bytes =
        fs::read(exe_path).with_context(|| format!("无法读取可执行文件：{}", exe_path.display()))?;
    Ok(inspect_bytes(&bytes))
}

pub fn inspect_bytes(bytes: &[u8]) -> IntegrityInfo {
    let fuse_enforced = read_asar_integrity_fuse(bytes).unwrap_or(false);
    let found = find_embedded_asar_hash(bytes);
    match found {
        Some((offset, hash)) => IntegrityInfo {
            fuse_enforced,
            embedded_hash: Some(hash),
            hash_offset: Some(offset),
        },
        None => IntegrityInfo {
            fuse_enforced,
            embedded_hash: None,
            hash_offset: None,
        },
    }
}

/// Write a patched copy of `src_exe` to `dst_exe` with the embedded `resources\app.asar`
/// SHA-256 header hash replaced in-place (64 lowercase ASCII hex bytes).
pub fn patch_executable_hash(
    src_exe: &Path,
    dst_exe: &Path,
    expected_old_hash: &str,
    new_hash: &str,
) -> Result<()> {
    validate_sha256_hex(expected_old_hash)?;
    validate_sha256_hex(new_hash)?;

    let mut bytes =
        fs::read(src_exe).with_context(|| format!("无法读取可执行文件：{}", src_exe.display()))?;
    let Some((offset, current)) = find_embedded_asar_hash(&bytes) else {
        bail!("未在 Antigravity.exe 中找到 resources\\app.asar 的完整性校验记录");
    };
    if !current.eq_ignore_ascii_case(expected_old_hash) {
        bail!(
            "Antigravity.exe 中的 ASAR 哈希与原版 app.asar 不一致（期望 {expected_old_hash}，实际 {current}）"
        );
    }
    bytes[offset..offset + 64].copy_from_slice(new_hash.as_bytes());
    fs::write(dst_exe, &bytes)
        .with_context(|| format!("无法写入更新后的可执行文件：{}", dst_exe.display()))?;
    Ok(())
}

fn read_asar_integrity_fuse(bytes: &[u8]) -> Option<bool> {
    let pos = find_subslice(bytes, FUSE_SENTINEL)?;
    let ver_pos = pos + FUSE_SENTINEL.len();
    let version = *bytes.get(ver_pos)?;
    let len = *bytes.get(ver_pos + 1)? as usize;
    if version != 1 || len <= FUSE_ASAR_INTEGRITY_INDEX {
        return None;
    }
    let fuse_byte = *bytes.get(ver_pos + 2 + FUSE_ASAR_INTEGRITY_INDEX)?;
    Some(fuse_byte == b'1')
}

fn find_embedded_asar_hash(bytes: &[u8]) -> Option<(usize, String)> {
    let mut start = 0;
    let mut match_pos = None;
    while let Some(rel) = find_subslice(&bytes[start..], ASAR_RECORD_PREFIX) {
        let hash_start = start + rel + ASAR_RECORD_PREFIX.len();
        let hash_end = hash_start + 64;
        if hash_end < bytes.len()
            && bytes[hash_end] == b'"'
            && bytes[hash_start..hash_end]
                .iter()
                .all(|b| b.is_ascii_hexdigit())
        {
            if match_pos.is_some() {
                // Multiple ambiguous records: refuse silent patching.
                return None;
            }
            match_pos = Some(hash_start);
        }
        start += rel + ASAR_RECORD_PREFIX.len();
    }
    let off = match_pos?;
    let hash = std::str::from_utf8(&bytes[off..off + 64])
        .ok()?
        .to_ascii_lowercase();
    Some((off, hash))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0];
    let mut i = 0;
    let last = haystack.len() - needle.len();
    while i <= last {
        if let Some(rel) = haystack[i..=last].iter().position(|&b| b == first) {
            let idx = i + rel;
            if &haystack[idx..idx + needle.len()] == needle {
                return Some(idx);
            }
            i = idx + 1;
        } else {
            break;
        }
    }
    None
}

fn validate_sha256_hex(s: &str) -> Result<()> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("无效的 SHA-256 哈希：{s}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_fuse_and_embedded_hash() {
        let old_hash = "a".repeat(64);
        let mut fake = Vec::new();
        fake.extend_from_slice(b"junk");
        fake.extend_from_slice(FUSE_SENTINEL);
        fake.push(1); // version
        fake.push(9); // len
        fake.extend_from_slice(b"101100011"); // index 4 = '0'
        fake.extend_from_slice(b"mid");
        fake.extend_from_slice(ASAR_RECORD_PREFIX);
        fake.extend_from_slice(old_hash.as_bytes());
        fake.extend_from_slice(br#""}]"#);

        let info = inspect_bytes(&fake);
        assert!(!info.fuse_enforced);
        assert_eq!(info.embedded_hash.as_deref(), Some(old_hash.as_str()));

        // Flip fuse index 4 to '1'
        let fuse_idx = 4 + FUSE_SENTINEL.len() + 2 + 4;
        fake[fuse_idx] = b'1';
        assert!(inspect_bytes(&fake).fuse_enforced);
    }
}
