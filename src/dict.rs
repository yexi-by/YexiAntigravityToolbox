use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use flate2::read::DeflateDecoder;
use serde::{Deserialize, Serialize};

const EMBEDDED_DICT_DEFLATE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/zh-CN.json.deflate"));

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Dictionary {
    #[serde(default)]
    pub target_version: String,
    #[serde(default)]
    pub exact: BTreeMap<String, String>,
    #[serde(default)]
    pub templates: BTreeMap<String, String>,
    /// Context-scoped overrides: `context_key -> (source -> translation)`.
    /// Supported context keys include `"desktop"`, `"web"`, or specific kinds like `"desktop:menu"`.
    #[serde(default)]
    pub contextual: BTreeMap<String, BTreeMap<String, String>>,
    /// Source strings explicitly reviewed and intentionally kept in English.
    #[serde(default)]
    pub skip: BTreeSet<String>,
    /// Exact translations applied at runtime to whitelisted RPC/remote-config UI display fields
    /// (marketplace shelves/descriptions, onboarding personas, quota titles, user plan notes, etc.).
    #[serde(default)]
    pub dynamic: BTreeMap<String, String>,
}

impl Dictionary {
    pub fn load_embedded() -> Result<Self> {
        let mut decoder = DeflateDecoder::new(EMBEDDED_DICT_DEFLATE);
        let mut raw = Vec::new();
        decoder
            .read_to_end(&mut raw)
            .context("解压内置词库失败")?;
        let dict: Self = serde_json::from_slice(&raw).context("解析内置词库 JSON 失败")?;
        dict.validate()?;
        Ok(dict)
    }

    pub fn load_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("无法读取词库文件：{}", path.display()))?;
        let dict: Self = serde_json::from_str(&raw)
            .with_context(|| format!("解析词库文件失败：{}", path.display()))?;
        dict.validate()?;
        Ok(dict)
    }

    pub fn lookup_exact(&self, source: &str, scope: &str, kind: &str) -> Option<&str> {
        if let Some(map) = self.contextual.get(kind)
            && let Some(t) = map.get(source)
        {
            return Some(t.as_str());
        }
        if let Some(map) = self.contextual.get(scope)
            && let Some(t) = map.get(source)
        {
            return Some(t.as_str());
        }
        self.exact.get(source).map(String::as_str)
    }

    pub fn lookup_template(&self, pattern: &str, scope: &str, kind: &str) -> Option<&str> {
        if let Some(map) = self.contextual.get(kind)
            && let Some(t) = map.get(pattern)
        {
            return Some(t.as_str());
        }
        if let Some(map) = self.contextual.get(scope)
            && let Some(t) = map.get(pattern)
        {
            return Some(t.as_str());
        }
        self.templates.get(pattern).map(String::as_str)
    }

    pub fn total_entries(&self) -> usize {
        let ctx_count: usize = self.contextual.values().map(BTreeMap::len).sum();
        self.exact.len() + self.templates.len() + ctx_count + self.dynamic.len()
    }

    pub fn validate(&self) -> Result<()> {
        for (src, dst) in &self.templates {
            let src_slots = parse_template_slots(src)
                .with_context(|| format!("模板原文占位符无效：{src:?}"))?;
            let dst_slots = parse_template_slots(dst)
                .with_context(|| format!("模板译文占位符无效：{dst:?}（原文：{src:?}）"))?;
            let mut s_sorted = src_slots.clone();
            let mut d_sorted = dst_slots.clone();
            s_sorted.sort_unstable();
            d_sorted.sort_unstable();
            if s_sorted != d_sorted {
                bail!(
                    "模板占位符不匹配：原文 {src:?} 含 {src_slots:?}，译文 {dst:?} 含 {dst_slots:?}"
                );
            }
            if src_slots.is_empty() {
                bail!("templates 中的条目不含占位符，请移至 exact：{src:?}");
            }
        }
        for (ctx, map) in &self.contextual {
            for (src, dst) in map {
                if src.contains("{{") {
                    let mut s = parse_template_slots(src)
                        .with_context(|| format!("上下文 {ctx} 模板原文无效：{src:?}"))?;
                    let mut d = parse_template_slots(dst)
                        .with_context(|| format!("上下文 {ctx} 模板译文无效：{dst:?}"))?;
                    s.sort_unstable();
                    d.sort_unstable();
                    if s != d {
                        bail!("上下文 {ctx} 模板占位符不匹配：{src:?} -> {dst:?}");
                    }
                }
            }
        }
        Ok(())
    }
}

/// Parse `{{0}}`, `{{1}}`, ... placeholder indices in appearance order.
pub fn parse_template_slots(s: &str) -> Result<Vec<usize>> {
    let mut slots = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'{' && bytes[i + 1] == b'{' {
            let start = i + 2;
            let Some(rel_end) = s[start..].find("}}") else {
                bail!("未闭合的占位符，位置 {i}");
            };
            let inner = &s[start..start + rel_end];
            if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_digit()) {
                bail!("占位符索引必须为非负整数：{{{{{inner}}}}}");
            }
            let idx: usize = inner.parse()?;
            slots.push(idx);
            i = start + rel_end + 2;
        } else {
            i += 1;
        }
    }
    Ok(slots)
}

/// Split a template translation into alternating literal segments and expression indices.
pub fn split_template_parts(s: &str) -> Result<(Vec<String>, Vec<usize>)> {
    let mut literals = Vec::new();
    let mut slots = Vec::new();
    let mut cur_start = 0;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'{' && bytes[i + 1] == b'{' {
            let start = i + 2;
            let Some(rel_end) = s[start..].find("}}") else {
                bail!("未闭合的占位符");
            };
            let inner = &s[start..start + rel_end];
            let idx: usize = inner.parse()?;
            literals.push(s[cur_start..i].to_string());
            slots.push(idx);
            i = start + rel_end + 2;
            cur_start = i;
        } else {
            i += 1;
        }
    }
    literals.push(s[cur_start..].to_string());
    Ok((literals, slots))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_reordered_template_slots() {
        let mut dict = Dictionary::default();
        dict.templates.insert(
            "Found {{0}} files in {{1}}".into(),
            "在 {{1}} 中找到 {{0}} 个文件".into(),
        );
        dict.validate().unwrap();
        let (lits, slots) = split_template_parts("在 {{1}} 中找到 {{0}} 个文件").unwrap();
        assert_eq!(lits, vec!["在 ", " 中找到 ", " 个文件"]);
        assert_eq!(slots, vec![1, 0]);
    }

    #[test]
    fn rejects_mismatched_or_duplicated_slots() {
        let mut dict = Dictionary::default();
        dict.templates
            .insert("{{0}} of {{1}}".into(), "{{0}} / {{0}}".into());
        assert!(dict.validate().is_err());
    }
}
