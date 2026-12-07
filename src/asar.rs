use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::util::sha256_bytes;

const INTEGRITY_BLOCK_SIZE: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct AsarArchive {
    raw: Vec<u8>,
    data_base: usize,
    header_json: String,
    header: Value,
    header_hash: String,
}

impl AsarArchive {
    pub fn open(path: &Path) -> Result<Self> {
        let raw = fs::read(path).with_context(|| format!("无法读取 ASAR 文件：{}", path.display()))?;
        Self::from_bytes(raw)
    }

    pub fn from_bytes(raw: Vec<u8>) -> Result<Self> {
        if raw.len() < 16 {
            bail!("ASAR 文件过小，格式无效");
        }
        let size_pickle_len = u32::from_le_bytes(raw[0..4].try_into()?);
        let header_buf_size = u32::from_le_bytes(raw[4..8].try_into()?) as usize;
        let header_json_len = u32::from_le_bytes(raw[12..16].try_into()?) as usize;
        if size_pickle_len != 4 {
            bail!("不支持的 ASAR pickle 头部长度：{size_pickle_len}");
        }
        let data_base = 8usize
            .checked_add(header_buf_size)
            .context("ASAR 头部偏移溢出")?;
        let header_end = 16usize
            .checked_add(header_json_len)
            .context("ASAR JSON 长度溢出")?;
        if header_end > data_base || data_base > raw.len() {
            bail!("ASAR 头部范围越界");
        }
        let header_bytes = &raw[16..header_end];
        let header_hash = sha256_bytes(header_bytes);
        let header_json =
            String::from_utf8(header_bytes.to_vec()).context("ASAR 头部不是合法 UTF-8")?;
        let header: Value =
            serde_json::from_str(&header_json).context("ASAR 头部不是合法 JSON")?;
        Ok(Self {
            raw,
            data_base,
            header_json,
            header,
            header_hash,
        })
    }

    pub fn header_hash(&self) -> &str {
        &self.header_hash
    }

    pub fn header_json(&self) -> &str {
        &self.header_json
    }

    /// List all packed (non-unpacked, non-symlink) files in POSIX relative path form.
    pub fn packed_files(&self) -> Vec<String> {
        let mut out = Vec::new();
        collect_packed(&self.header, String::new(), &mut out);
        out
    }

    pub fn contains_packed(&self, rel: &str) -> bool {
        self.find_packed_span(rel).is_some()
    }

    pub fn read_bytes(&self, rel: &str) -> Result<&[u8]> {
        let (start, end) = self
            .find_packed_span(rel)
            .with_context(|| format!("ASAR 中不存在打包文件：{rel}"))?;
        Ok(&self.raw[start..end])
    }

    pub fn read_text(&self, rel: &str) -> Result<String> {
        let bytes = self.read_bytes(rel)?;
        String::from_utf8(bytes.to_vec())
            .with_context(|| format!("ASAR 文件不是合法 UTF-8：{rel}"))
    }

    fn find_packed_span(&self, rel: &str) -> Option<(usize, usize)> {
        let mut node = &self.header;
        for part in rel.split('/').filter(|s| !s.is_empty()) {
            node = node.get("files")?.get(part)?;
        }
        let obj = node.as_object()?;
        if obj.contains_key("files")
            || obj.contains_key("link")
            || obj.get("unpacked").and_then(Value::as_bool) == Some(true)
        {
            return None;
        }
        let size = obj.get("size")?.as_u64()? as usize;
        let offset = match obj.get("offset")? {
            Value::String(s) => s.parse::<usize>().ok()?,
            Value::Number(n) => n.as_u64()? as usize,
            _ => return None,
        };
        let start = self.data_base.checked_add(offset)?;
        let end = start.checked_add(size)?;
        (end <= self.raw.len()).then_some((start, end))
    }

    /// Rebuild a new ASAR archive applying byte replacements and additions,
    /// recalculating offsets and 4 MiB SHA-256 integrity hashes for updated entries.
    /// Returns the new archive header SHA-256 hex digest.
    pub fn write_patched(
        &self,
        dest: &Path,
        replacements: &BTreeMap<String, Vec<u8>>,
    ) -> Result<String> {
        let mut new_header = self.header.clone();
        // Ensure newly added paths exist in the JSON tree before rebuilding offsets.
        for path in replacements.keys() {
            ensure_entry(&mut new_header, path)?;
        }

        let mut payload_slices: Vec<PayloadRef<'_>> = Vec::new();
        let mut cursor: u64 = 0;
        rebuild_tree(
            &mut new_header,
            String::new(),
            self,
            replacements,
            &mut payload_slices,
            &mut cursor,
        )?;

        let json_str = serde_json::to_string(&new_header).context("序列化新 ASAR 头部失败")?;
        let json_bytes = json_str.as_bytes();
        let new_header_hash = sha256_bytes(json_bytes);

        let aligned_len = (json_bytes.len() + 3) & !3;
        let pad_len = aligned_len - json_bytes.len();
        let header_inner_size = u32::try_from(4 + aligned_len).context("ASAR 头部过大")?;
        let header_buf_size = u32::try_from(8 + aligned_len).context("ASAR 头部过大")?;
        let json_len_u32 = u32::try_from(json_bytes.len()).context("ASAR JSON 过大")?;

        let file = File::create(dest)
            .with_context(|| format!("无法创建目标 ASAR 文件：{}", dest.display()))?;
        let mut writer = BufWriter::with_capacity(1024 * 1024, file);
        writer.write_all(&4u32.to_le_bytes())?;
        writer.write_all(&header_buf_size.to_le_bytes())?;
        writer.write_all(&header_inner_size.to_le_bytes())?;
        writer.write_all(&json_len_u32.to_le_bytes())?;
        writer.write_all(json_bytes)?;
        if pad_len > 0 {
            writer.write_all(&[0u8; 4][..pad_len])?;
        }
        for slice in payload_slices {
            match slice {
                PayloadRef::Original(s) => writer.write_all(s)?,
                PayloadRef::Replaced(s) => writer.write_all(s)?,
            }
        }
        writer.flush()?;
        Ok(new_header_hash)
    }
}

enum PayloadRef<'a> {
    Original(&'a [u8]),
    Replaced(&'a [u8]),
}

fn collect_packed(node: &Value, prefix: String, out: &mut Vec<String>) {
    let Some(files) = node.get("files").and_then(Value::as_object) else {
        return;
    };
    for (name, child) in files {
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if let Some(obj) = child.as_object() {
            if obj.contains_key("files") {
                collect_packed(child, rel, out);
            } else if !obj.contains_key("link")
                && obj.get("unpacked").and_then(Value::as_bool) != Some(true)
            {
                out.push(rel);
            }
        }
    }
}

fn ensure_entry(root: &mut Value, rel: &str) -> Result<()> {
    let parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        bail!("ASAR 文件路径不能为空");
    }
    let mut cur = root;
    for dir in &parts[..parts.len() - 1] {
        let files = cur
            .as_object_mut()
            .context("ASAR 目录节点无效")?
            .entry("files")
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .context("ASAR files 字段无效")?;
        cur = files
            .entry((*dir).to_string())
            .or_insert_with(|| json!({ "files": {} }));
    }
    let leaf = parts[parts.len() - 1];
    let files = cur
        .as_object_mut()
        .context("ASAR 目录节点无效")?
        .entry("files")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("ASAR files 字段无效")?;
    files
        .entry(leaf.to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    Ok(())
}

fn rebuild_tree<'a>(
    node: &mut Value,
    prefix: String,
    orig: &'a AsarArchive,
    replacements: &'a BTreeMap<String, Vec<u8>>,
    payloads: &mut Vec<PayloadRef<'a>>,
    cursor: &mut u64,
) -> Result<()> {
    let Some(files) = node.get_mut("files").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    for (name, child) in files.iter_mut() {
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let Some(obj) = child.as_object_mut() else {
            continue;
        };
        if obj.contains_key("files") {
            rebuild_tree(child, rel, orig, replacements, payloads, cursor)?;
            continue;
        }
        if obj.contains_key("link") || obj.get("unpacked").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(bytes) = replacements.get(&rel) {
            obj.insert("size".into(), json!(bytes.len() as u64));
            obj.insert("offset".into(), Value::String(cursor.to_string()));
            obj.insert("integrity".into(), compute_integrity(bytes));
            *cursor = cursor
                .checked_add(bytes.len() as u64)
                .context("ASAR 数据偏移溢出")?;
            payloads.push(PayloadRef::Replaced(bytes.as_slice()));
        } else {
            let bytes = orig.read_bytes(&rel)?;
            obj.insert("size".into(), json!(bytes.len() as u64));
            obj.insert("offset".into(), Value::String(cursor.to_string()));
            *cursor = cursor
                .checked_add(bytes.len() as u64)
                .context("ASAR 数据偏移溢出")?;
            payloads.push(PayloadRef::Original(bytes));
        }
    }
    Ok(())
}

fn compute_integrity(data: &[u8]) -> Value {
    let hash = sha256_bytes(data);
    let blocks: Vec<String> = if data.is_empty() {
        vec![hash.clone()]
    } else {
        data.chunks(INTEGRITY_BLOCK_SIZE)
            .map(sha256_bytes)
            .collect()
    };
    json!({
        "algorithm": "SHA256",
        "hash": hash,
        "blockSize": INTEGRITY_BLOCK_SIZE,
        "blocks": blocks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_minimal_asar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut files = Map::new();
        let mut body = Vec::new();
        for (name, data) in entries {
            let off = body.len();
            body.extend_from_slice(data);
            files.insert(
                (*name).to_string(),
                json!({
                    "size": data.len(),
                    "offset": off.to_string(),
                    "integrity": compute_integrity(data),
                }),
            );
        }
        let header_str = serde_json::to_string(&json!({ "files": files })).unwrap();
        let hb = header_str.as_bytes();
        let aligned = (hb.len() + 3) & !3;
        let mut out = Vec::new();
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&((8 + aligned) as u32).to_le_bytes());
        out.extend_from_slice(&((4 + aligned) as u32).to_le_bytes());
        out.extend_from_slice(&(hb.len() as u32).to_le_bytes());
        out.extend_from_slice(hb);
        out.resize(16 + aligned, 0);
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn roundtrip_replace_and_add_file() {
        let raw = build_minimal_asar(&[("a.txt", b"hello"), ("b.txt", b"world!")]);
        let orig = AsarArchive::from_bytes(raw).unwrap();
        assert_eq!(orig.read_text("a.txt").unwrap(), "hello");
        assert_eq!(orig.read_text("b.txt").unwrap(), "world!");

        let mut repl = BTreeMap::new();
        repl.insert("a.txt".into(), b"hello zh-CN!".to_vec());
        repl.insert("sub/c.txt".into(), b"added".to_vec());

        let tmp = std::env::temp_dir().join(format!("agzh-test-{}.asar", std::process::id()));
        let new_hash = orig.write_patched(&tmp, &repl).unwrap();
        let patched = AsarArchive::open(&tmp).unwrap();
        let _ = fs::remove_file(&tmp);

        assert_eq!(patched.header_hash(), new_hash);
        assert_ne!(orig.header_hash(), patched.header_hash());
        assert_eq!(patched.read_text("a.txt").unwrap(), "hello zh-CN!");
        assert_eq!(patched.read_text("b.txt").unwrap(), "world!");
        assert_eq!(patched.read_text("sub/c.txt").unwrap(), "added");
    }
}
