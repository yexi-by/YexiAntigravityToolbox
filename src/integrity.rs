use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use memchr::memmem;

const FUSE_SENTINEL: &[u8] = b"dL7pKGdnNz796PbbjQWNKmHXBZaB9tsX";
/// Index of `EnableEmbeddedAsarIntegrityValidation` in Electron FuseV1Options.
const FUSE_ASAR_INTEGRITY_INDEX: usize = 4;
const ASAR_RECORD_PREFIX: &[u8] = br#"{"file":"resources\\app.asar","alg":"SHA256","value":""#;
const FUSE_STREAM_CHUNK: usize = 2 * 1024 * 1024;
const FUSE_TAIL_OVERLAP: usize = FUSE_SENTINEL.len() + 2 + FUSE_ASAR_INTEGRITY_INDEX + 1;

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

/// Fast streaming check for Electron's `EnableEmbeddedAsarIntegrityValidation` fuse.
/// Streams `exe_path` in 2 MiB chunks with SIMD `memmem` and returns immediately on first match,
/// avoiding allocating the entire ~235 MiB executable or scanning a second time for ASAR hashes.
pub fn is_fuse_enforced(exe_path: &Path) -> Result<bool> {
    is_fuse_enforced_with_chunk(exe_path, FUSE_STREAM_CHUNK)
}

fn is_fuse_enforced_with_chunk(exe_path: &Path, chunk_size: usize) -> Result<bool> {
    let mut file = File::open(exe_path)
        .with_context(|| format!("无法读取可执行文件：{}", exe_path.display()))?;
    let finder = memmem::Finder::new(FUSE_SENTINEL);
    let step = chunk_size.max(FUSE_TAIL_OVERLAP * 2);
    let mut buf = vec![0u8; step + FUSE_TAIL_OVERLAP];
    let mut carry = 0usize;

    loop {
        let mut filled = carry;
        while filled < buf.len() {
            let n = file.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == carry {
            return Ok(false);
        }
        let window = &buf[..filled];
        if let Some(pos) = finder.find(window) {
            let ver_pos = pos + FUSE_SENTINEL.len();
            if ver_pos + 2 + FUSE_ASAR_INTEGRITY_INDEX < window.len() {
                let version = window[ver_pos];
                let len = window[ver_pos + 1] as usize;
                if version == 1 && len > FUSE_ASAR_INTEGRITY_INDEX {
                    return Ok(window[ver_pos + 2 + FUSE_ASAR_INTEGRITY_INDEX] == b'1');
                }
                return Ok(false);
            }
        }
        if filled < buf.len() {
            return Ok(false);
        }
        let keep = FUSE_TAIL_OVERLAP.min(filled);
        buf.copy_within(filled - keep..filled, 0);
        carry = keep;
    }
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
    memmem::find(haystack, needle)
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

        // Verify streaming fuse check across chunk boundaries
        let tmp = std::env::temp_dir().join(format!("yexi-fuse-stream-{}.bin", std::process::id()));
        let mut padded = vec![0u8; 90];
        padded.extend_from_slice(&fake);
        fs::write(&tmp, &padded).unwrap();
        assert!(is_fuse_enforced_with_chunk(&tmp, 96).unwrap());
        padded[90 + fuse_idx] = b'0';
        fs::write(&tmp, &padded).unwrap();
        assert!(!is_fuse_enforced_with_chunk(&tmp, 96).unwrap());
        let _ = fs::remove_file(&tmp);
    }
}
