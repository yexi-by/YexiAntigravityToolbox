use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use memchr::memmem;
use zip::ZipArchive;

use crate::util::sha256_bytes;

const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
const CD_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
const MAX_CENTRAL_DIR_BYTES: usize = 64 * 1024 * 1024;

pub struct EmbeddedWebBundle {
    zip_bytes: Vec<u8>,
}

impl EmbeddedWebBundle {
    /// Scan `language_server.exe` backwards for an embedded ZIP archive containing both
    /// `index.html` and `main.js` (ignoring unrelated embedded ZIPs such as Go's `tzdata`).
    pub fn open_from_server(server_exe: &Path) -> Result<Self> {
        let data = fs::read(server_exe)
            .with_context(|| format!("无法读取服务程序：{}", server_exe.display()))?;
        Self::from_binary(&data)
    }

    pub fn from_binary(data: &[u8]) -> Result<Self> {
        if data.len() < 22 {
            bail!("服务程序体积异常，未找到内嵌前端资源包");
        }
        let search_limit = data.len() - 18;
        for pos in memmem::rfind_iter(&data[..search_limit], &EOCD_SIG) {
            if pos + 22 > data.len() {
                continue;
            }
            let total_entries = u16::from_le_bytes(data[pos + 10..pos + 12].try_into()?);
            let cd_size = u32::from_le_bytes(data[pos + 12..pos + 16].try_into()?) as usize;
            let cd_offset = u32::from_le_bytes(data[pos + 16..pos + 20].try_into()?) as usize;
            let comment_len = u16::from_le_bytes(data[pos + 20..pos + 22].try_into()?) as usize;
            let end = pos + 22 + comment_len;
            if total_entries > 0
                && cd_size > 0
                && cd_size <= MAX_CENTRAL_DIR_BYTES
                && end <= data.len()
                && pos >= cd_size
                && data[pos - cd_size..pos - cd_size + 4] == CD_SIG
                && let Some(zip_base) = (pos - cd_size).checked_sub(cd_offset)
            {
                let slice = &data[zip_base..end];
                if is_web_ui_zip(slice) {
                    return Ok(Self {
                        zip_bytes: slice.to_vec(),
                    });
                }
            }
        }
        bail!("未在 language_server.exe 中找到包含 index.html 与 main.js 的内嵌前端资源包")
    }

    pub fn zip_sha256(&self) -> String {
        sha256_bytes(&self.zip_bytes)
    }

    pub fn read_text(&self, name: &str) -> Result<String> {
        let mut archive = ZipArchive::new(Cursor::new(&self.zip_bytes))?;
        let mut file = archive
            .by_name(name)
            .with_context(|| format!("内嵌前端资源包中缺少 {name}"))?;
        let mut content = String::new();
        file.read_to_string(&mut content)
            .with_context(|| format!("读取内嵌前端文件 {name} 失败"))?;
        Ok(content)
    }

    pub fn read_text_optional(&self, name: &str) -> Result<Option<String>> {
        let mut archive = ZipArchive::new(Cursor::new(&self.zip_bytes))?;
        match archive.by_name(name) {
            Ok(mut file) => {
                let mut content = String::new();
                file.read_to_string(&mut content)
                    .with_context(|| format!("读取内嵌前端文件 {name} 失败"))?;
                Ok(Some(content))
            }
            Err(zip::result::ZipError::FileNotFound) => Ok(None),
            Err(err) => Err(err).with_context(|| format!("读取内嵌前端文件 {name} 失败")),
        }
    }

    pub fn read_bytes_optional(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let mut archive = ZipArchive::new(Cursor::new(&self.zip_bytes))?;
        match archive.by_name(name) {
            Ok(mut file) => {
                let mut buf = Vec::new();
                file.read_to_end(&mut buf)
                    .with_context(|| format!("读取内嵌前端文件 {name} 失败"))?;
                Ok(Some(buf))
            }
            Err(zip::result::ZipError::FileNotFound) => Ok(None),
            Err(err) => Err(err).with_context(|| format!("读取内嵌前端文件 {name} 失败")),
        }
    }

    pub fn list_entries(&self) -> Result<Vec<String>> {
        let archive = ZipArchive::new(Cursor::new(&self.zip_bytes))?;
        let mut names = Vec::with_capacity(archive.len());
        for name in archive.file_names() {
            names.push(name?.into_owned());
        }
        Ok(names)
    }

    /// Expand the entire web bundle into `out_dir`, applying `overrides` (e.g. patched `main.js`
    /// and cache-busted `index.html`). Returns the SHA-256 hash of `main.js` (or combined overrides).
    pub fn write_expanded_dir(
        &self,
        out_dir: &Path,
        overrides: &BTreeMap<String, Vec<u8>>,
    ) -> Result<String> {
        if out_dir.exists() {
            fs::remove_dir_all(out_dir)
                .with_context(|| format!("无法清理旧前端目录：{}", out_dir.display()))?;
        }
        fs::create_dir_all(out_dir)
            .with_context(|| format!("无法创建前端目录：{}", out_dir.display()))?;

        let mut archive = ZipArchive::new(Cursor::new(&self.zip_bytes))?;
        let mut buf = Vec::new();
        let mut created_dirs: HashSet<PathBuf> = HashSet::new();
        created_dirs.insert(out_dir.to_path_buf());
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            let Some(enclosed) = entry.enclosed_name() else {
                continue;
            };
            let dest = out_dir.join(&enclosed);
            if entry.is_dir() {
                if created_dirs.insert(dest.clone()) {
                    fs::create_dir_all(&dest)?;
                }
                continue;
            }
            if let Some(parent) = dest.parent()
                && !created_dirs.contains(parent)
            {
                fs::create_dir_all(parent)?;
                created_dirs.insert(parent.to_path_buf());
            }
            let key = entry.name()?.into_owned();
            if let Some(replaced) = overrides.get(&key) {
                fs::write(&dest, replaced)?;
            } else {
                buf.clear();
                entry.read_to_end(&mut buf)?;
                let mut f = File::create(&dest)?;
                f.write_all(&buf)?;
            }
        }
        let main_hash = overrides
            .get("main.js")
            .map(|b| sha256_bytes(b))
            .unwrap_or_default();
        Ok(main_hash)
    }
}

/// 按需将 `<html lang="en">` 改为 `zh-CN`，并把 `/main.js`（兼容无参及 2.41+ 自带 `?v=...` 参数）
/// 的查询串替换为当前补丁摘要，避免 Chromium 复用旧版 `main.js` 或 `i18n/zh-CN.json` 缓存。
pub fn patch_index_html(html: &str, main_js_hash: &str, set_zh_lang: bool) -> String {
    let tag = &main_js_hash[..main_js_hash.len().min(12)];
    let mut out = if set_zh_lang {
        html.replacen("<html lang=\"en\">", "<html lang=\"zh-CN\">", 1)
    } else {
        html.to_string()
    };
    let prefix = "src=\"/main.js";
    let mut search_from = 0;
    while let Some(rel_pos) = out[search_from..].find(prefix) {
        let start = search_from + rel_pos;
        let after_prefix = start + prefix.len();
        let rest = &out[after_prefix..];
        if rest.starts_with('"') {
            out.replace_range(start..after_prefix + 1, &format!("src=\"/main.js?v={tag}\""));
            break;
        }
        if rest.starts_with('?')
            && let Some(quote_rel) = rest.find('"')
            && !rest[..quote_rel].contains(['<', '>'])
        {
            out.replace_range(
                start..after_prefix + quote_rel + 1,
                &format!("src=\"/main.js?v={tag}\""),
            );
            break;
        }
        search_from = after_prefix;
    }
    out
}

pub fn binary_supports_web_bundle_flag(data: &[u8]) -> bool {
    memmem::find(data, b"web_bundle_path").is_some()
}

pub fn server_supports_web_bundle_flag(server_exe: &Path) -> Result<bool> {
    let data = fs::read(server_exe)
        .with_context(|| format!("无法读取服务程序：{}", server_exe.display()))?;
    Ok(binary_supports_web_bundle_flag(&data))
}

fn is_web_ui_zip(slice: &[u8]) -> bool {
    let Ok(mut archive) = ZipArchive::new(Cursor::new(slice)) else {
        return false;
    };
    let has_index = archive.by_name("index.html").is_ok();
    let has_main = archive.by_name("main.js").is_ok();
    has_index && has_main
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    #[test]
    fn locates_web_zip_and_ignores_other_zip() {
        let mut bin = b"PREFIX_BYTES".to_vec();

        // Unrelated zip (like tzdata)
        let mut z1 = Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut z1);
            w.start_file("Asia/Shanghai", SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"tz").unwrap();
            w.finish().unwrap();
        }
        bin.extend_from_slice(&z1.into_inner());
        bin.extend_from_slice(b"MIDDLE_BYTES");

        // Web UI zip
        let mut z2 = Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut z2);
            w.start_file("index.html", SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"<html lang=\"en\"><script src=\"/main.js\"></script></html>")
                .unwrap();
            w.start_file("main.js", SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"console.log('hi');").unwrap();
            w.finish().unwrap();
        }
        bin.extend_from_slice(&z2.into_inner());
        bin.extend_from_slice(b"TRAILING");

        let bundle = EmbeddedWebBundle::from_binary(&bin).unwrap();
        assert_eq!(bundle.read_text("main.js").unwrap(), "console.log('hi');");
        let patched_html = patch_index_html(
            &bundle.read_text("index.html").unwrap(),
            "0123456789abcdef",
            true,
        );
        assert!(patched_html.contains("lang=\"zh-CN\""));
        assert!(patched_html.contains("/main.js?v=0123456789ab"));
        let keep_en = patch_index_html(
            &bundle.read_text("index.html").unwrap(),
            "0123456789abcdef",
            false,
        );
        assert!(keep_en.contains("lang=\"en\""));
        assert!(keep_en.contains("/main.js?v=0123456789ab"));
    }

    #[test]
    fn patch_index_html_replaces_existing_version_query_and_skips_other_prefixes() {
        let html = concat!(
            "<html lang=\"en\">",
            "<script src=\"/main.js.bak\"></script>",
            "<script defer src=\"/prism_bundle.js?v=87de4f69\"></script>",
            "<script src=\"/main.js?v=6fc52447\"></script>",
            "</html>"
        );
        let patched = patch_index_html(html, "abcdef0123456789", true);
        assert!(patched.contains("<html lang=\"zh-CN\">"));
        assert!(patched.contains("src=\"/main.js.bak\""));
        assert!(patched.contains("src=\"/prism_bundle.js?v=87de4f69\""));
        assert!(patched.contains("<script src=\"/main.js?v=abcdef012345\"></script>"));
        assert!(!patched.contains("6fc52447"));
    }
}
