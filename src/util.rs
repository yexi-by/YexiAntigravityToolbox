use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// Format raw bytes as lowercase hex without extra crate dependencies.
pub fn to_hex(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(LUT[(b >> 4) as usize] as char);
        out.push(LUT[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn sha256_bytes(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    to_hex(&digest)
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let file = File::open(path).with_context(|| format!("无法打开文件计算哈希：{}", path.display()))?;
    let mut reader = BufReader::with_capacity(1024 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_hex(&hasher.finalize()))
}

pub fn unix_timestamp_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Atomically replace `target` with `staging` (same parent directory recommended).
pub fn replace_file(staging: &Path, target: &Path) -> Result<()> {
    if !target.exists() {
        std::fs::rename(staging, target).with_context(|| {
            format!("无法移动文件 {} -> {}", staging.display(), target.display())
        })?;
        return Ok(());
    }
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let stamp = format!(
        ".{}.swap-{}-{}",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file"),
        std::process::id(),
        unix_timestamp_secs()
    );
    let backup_tmp = parent.join(stamp);
    if backup_tmp.exists() {
        let _ = std::fs::remove_file(&backup_tmp);
    }
    std::fs::rename(target, &backup_tmp)
        .with_context(|| format!("无法暂存原文件（可能被占用）：{}", target.display()))?;
    if let Err(err) = std::fs::rename(staging, target) {
        let _ = std::fs::rename(&backup_tmp, target);
        return Err(err).with_context(|| format!("无法写入目标文件：{}", target.display()));
    }
    let _ = std::fs::remove_file(&backup_tmp);
    Ok(())
}
