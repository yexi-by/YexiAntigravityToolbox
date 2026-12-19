use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use oxc_allocator::Allocator;
use oxc_ast::ast::{Argument, CallExpression, Expression, Program};
use oxc_ast_visit::Visit;
use oxc_ast_visit::walk;
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use serde::{Deserialize, Serialize};

pub const UI_MARKER: &str = "__YEXI_LOSSLESS_PASTE__";
const LEGACY_UI_MARKER: &str = "__AGY_LOSSLESS_PASTE__";

/// 已知的全图压缩前端调用参数 `(maxBytes, maxSide)`：
/// - `(1_048_576, 1_024)`：2.38～2.41 全量通道与 2.42+ 截图 `dataUrl` 通道
/// - `(3_932_160, 2_000)`：2.42+ 文件粘贴/上传通道（对应 5 MiB Base64 / 2000 px）
const FRONTEND_FULL_IMAGE_PROFILES: [(f64, f64); 2] = [
    (1_048_576.0, 1_024.0),
    (3_932_160.0, 2_000.0),
];

pub const DEFAULT_MAX_BYTES_MB: u64 = 20;
pub const PROBE_MAX_BYTES_MB: u64 = 50;
pub const DEFAULT_MAX_SIDE: i64 = 100_000;
pub const DEFAULT_JPEG_QUALITY: i64 = 100;
pub const DEFAULT_TRANSCODE_MIN_BYTES: i64 = 0;

/// Four little-endian `i64` fields matching Go `DefaultCompressConfig` inside `language_server.exe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompressConfig {
    pub max_bytes: i64,
    pub max_side: i64,
    pub jpeg_quality: i64,
    pub transcode_min_bytes: i64,
}

impl CompressConfig {
    /// Stock Antigravity default: 5 MiB Base64, 2000px max side, JPEG quality 85, 128 KiB PNG->JPEG threshold.
    pub const ORIGINAL: Self = Self {
        max_bytes: 5 * 1024 * 1024,
        max_side: 2_000,
        jpeg_quality: 85,
        transcode_min_bytes: 128 * 1024,
    };

    /// Default lossless preset: 20 MiB Base64 (Gemini inline budget), no downscaling, quality 100, no PNG->JPEG.
    pub const DEFAULT_LOSSLESS: Self = Self {
        max_bytes: (DEFAULT_MAX_BYTES_MB as i64) * 1024 * 1024,
        max_side: DEFAULT_MAX_SIDE,
        jpeg_quality: DEFAULT_JPEG_QUALITY,
        transcode_min_bytes: DEFAULT_TRANSCODE_MIN_BYTES,
    };

    pub fn from_mb(
        max_bytes_mb: u64,
        max_side: i64,
        jpeg_quality: i64,
        transcode_min_bytes: i64,
    ) -> Result<Self> {
        if !(1..=512).contains(&max_bytes_mb) {
            bail!("--max-bytes-mb 需在 1~512 之间（当前：{max_bytes_mb}）");
        }
        let cfg = Self {
            max_bytes: (max_bytes_mb as i64) * 1024 * 1024,
            max_side,
            jpeg_quality,
            transcode_min_bytes,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if !(1_048_576..=512 * 1_048_576).contains(&self.max_bytes) {
            bail!("max_bytes 超出允许范围（1~512 MiB）：{}", self.max_bytes);
        }
        if self.max_side < 1024 {
            bail!("--max-side 不能小于 1024（当前：{}）", self.max_side);
        }
        if !(1..=100).contains(&self.jpeg_quality) {
            bail!("--jpeg-quality 需在 1~100 之间（当前：{}）", self.jpeg_quality);
        }
        if self.transcode_min_bytes < 0 {
            bail!(
                "--transcode-min-bytes 不能为负数（当前：{}）",
                self.transcode_min_bytes
            );
        }
        Ok(())
    }

    pub fn to_le_bytes(self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out[0..8].copy_from_slice(&self.max_bytes.to_le_bytes());
        out[8..16].copy_from_slice(&self.max_side.to_le_bytes());
        out[16..24].copy_from_slice(&self.jpeg_quality.to_le_bytes());
        out[24..32].copy_from_slice(&self.transcode_min_bytes.to_le_bytes());
        out
    }

    pub fn from_le_bytes(raw: &[u8; 32]) -> Self {
        Self {
            max_bytes: i64::from_le_bytes(raw[0..8].try_into().unwrap()),
            max_side: i64::from_le_bytes(raw[8..16].try_into().unwrap()),
            jpeg_quality: i64::from_le_bytes(raw[16..24].try_into().unwrap()),
            transcode_min_bytes: i64::from_le_bytes(raw[24..32].try_into().unwrap()),
        }
    }

    pub fn format_summary(self) -> String {
        let mb = self.max_bytes as f64 / (1024.0 * 1024.0);
        let transcode = if self.transcode_min_bytes <= 0 {
            "0（禁用 PNG 转 JPEG）".to_string()
        } else {
            format!("{} KiB", self.transcode_min_bytes / 1024)
        };
        format!(
            "MaxBytes={mb:.2} MiB Base64, MaxSide={}px, JPEGQuality={}, TranscodeMinBytes={transcode}",
            self.max_side, self.jpeg_quality
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendStatus {
    Original {
        offset: usize,
    },
    Patched {
        offset: usize,
        config: CompressConfig,
    },
    Ambiguous {
        count: usize,
    },
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LosslessUiStats {
    pub file_sites: usize,
    pub data_url_sites: usize,
    pub already_patched: bool,
}

impl LosslessUiStats {
    pub fn total_sites(self) -> usize {
        self.file_sites + self.data_url_sites
    }
}

pub fn inspect_backend_bytes(data: &[u8], known_offset: Option<usize>) -> BackendStatus {
    let orig_sig = CompressConfig::ORIGINAL.to_le_bytes();
    let hits = find_all_occurrences(data, &orig_sig);
    match hits.len() {
        1 => BackendStatus::Original { offset: hits[0] },
        n if n > 1 => BackendStatus::Ambiguous { count: n },
        _ => {
            if let Some(off) = known_offset
                && let Some(slice) = data.get(off..off + 32)
            {
                let arr: [u8; 32] = slice.try_into().unwrap();
                let cfg = CompressConfig::from_le_bytes(&arr);
                if cfg == CompressConfig::ORIGINAL {
                    return BackendStatus::Original { offset: off };
                }
                if cfg.validate().is_ok() {
                    return BackendStatus::Patched {
                        offset: off,
                        config: cfg,
                    };
                }
            }
            BackendStatus::Unknown
        }
    }
}

/// Overwrite the 32-byte `DefaultCompressConfig` struct inside `language_server.exe` in-place
/// (file size remains strictly unchanged) and read back to verify.
pub fn write_backend_config(server_exe: &Path, offset: usize, config: CompressConfig) -> Result<()> {
    let payload = config.to_le_bytes();
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(server_exe)
        .with_context(|| {
            format!(
                "无法写入 {}（请确认 Antigravity 已完全退出）",
                server_exe.display()
            )
        })?;
    let file_len = file.metadata()?.len();
    let end = (offset as u64)
        .checked_add(32)
        .context("后端配置偏移溢出")?;
    if end > file_len {
        bail!(
            "后端配置偏移 0x{offset:x} 超出文件长度 ({file_len} B)"
        );
    }
    file.seek(SeekFrom::Start(offset as u64))?;
    file.write_all(&payload)?;
    file.sync_all()?;

    let mut verify = [0u8; 32];
    file.seek(SeekFrom::Start(offset as u64))?;
    file.read_exact(&mut verify)?;
    if verify != payload {
        bail!("后端 32 字节配置写入后读回校验失败");
    }
    Ok(())
}

/// Overwrite an arbitrary equal-length byte range inside a binary file, fsync, and read back
/// to verify exact bytes on disk (used by legacy ZIP restoration and equal-length prompt-rule edits).
pub fn write_range_in_place(target: &Path, offset: usize, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(target)
        .with_context(|| format!("无法写入 {}", target.display()))?;
    let file_len = file.metadata()?.len();
    let end = (offset as u64)
        .checked_add(bytes.len() as u64)
        .context("写入范围偏移溢出")?;
    if end > file_len {
        bail!("写入范围 0x{offset:x}..0x{end:x} 超出文件长度 ({file_len} B)");
    }
    file.seek(SeekFrom::Start(offset as u64))?;
    file.write_all(bytes)?;
    file.sync_all()?;

    let mut verify = vec![0u8; bytes.len()];
    file.seek(SeekFrom::Start(offset as u64))?;
    file.read_exact(&mut verify)?;
    if verify != bytes {
        bail!("范围 0x{offset:x}..0x{end:x} 写入后读回校验失败");
    }
    Ok(())
}

/// Inspect `main.js` via `oxc_parser` AST and count frontend raster-compression call sites.
pub fn inspect_main_js(source: &str) -> Result<LosslessUiStats> {
    if source.contains(UI_MARKER) || source.contains(LEGACY_UI_MARKER) {
        return Ok(LosslessUiStats {
            file_sites: 0,
            data_url_sites: 0,
            already_patched: true,
        });
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::cjs()).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        let first = parsed
            .diagnostics
            .first()
            .map(ToString::to_string)
            .unwrap_or_else(|| "fatal parser error".into());
        bail!("解析 main.js 失败：{first}");
    }
    let mut finder = SiteFinder { sites: Vec::new() };
    finder.visit_program(&parsed.program);

    let mut stats = LosslessUiStats::default();
    for s in finder.sites {
        match s.kind {
            SiteKind::File => stats.file_sites += 1,
            SiteKind::DataUrl => stats.data_url_sites += 1,
        }
    }
    Ok(stats)
}

pub struct LosslessEditPlan {
    pub edits: Vec<(usize, usize, String)>,
    pub marker: Option<String>,
    pub stats: LosslessUiStats,
}

/// Collect non-overlapping lossless-paste replacements and trailing marker from an already-parsed
/// `Program` so `patcher` can merge `js_ui` + `dynamic_zh` + `lossless` in a single AST parse.
pub fn collect_edits_from_program(
    program: &Program<'_>,
    source: &str,
) -> Result<LosslessEditPlan> {
    if source.contains(UI_MARKER) || source.contains(LEGACY_UI_MARKER) {
        return Ok(LosslessEditPlan {
            edits: Vec::new(),
            marker: None,
            stats: LosslessUiStats {
                file_sites: 0,
                data_url_sites: 0,
                already_patched: true,
            },
        });
    }

    let mut finder = SiteFinder { sites: Vec::new() };
    finder.visit_program(program);
    if finder.sites.is_empty() {
        bail!("未在 main.js 中匹配到全图压缩调用点（1048576/1024 或 3932160/2000），可能官方版本逻辑已变化");
    }

    finder.sites.sort_by_key(|s| (s.call_start, s.call_end));
    let mut edits: Vec<(usize, usize, String)> = Vec::with_capacity(finder.sites.len());
    let mut stats = LosslessUiStats::default();

    for site in &finder.sites {
        let callee = &source[site.callee_start..site.callee_end];
        let arg0 = &source[site.arg0_start..site.arg0_end];
        let orig_max_bytes = &source[site.max_bytes_span.0..site.max_bytes_span.1];
        let orig_max_side = &source[site.max_side_span.0..site.max_side_span.1];
        let replacement = match site.kind {
            SiteKind::File => {
                stats.file_sites += 1;
                format!(
                    "((_f)=>{{if(_f&&typeof _f.arrayBuffer===\"function\"&&String(_f.type||\"\").toLowerCase()!==\"image/svg+xml\"){{return _f.arrayBuffer().then(_b=>({{inlineData:new Uint8Array(_b),mimeType:_f.type||\"image/png\"}}));}}return {callee}(_f,{orig_max_bytes},{orig_max_side});}})({arg0})"
                )
            }
            SiteKind::DataUrl => {
                stats.data_url_sites += 1;
                let (a1s, a1e) = site.arg1_span.context("无损粘贴 dataUrl 位点缺少 MIME 参数")?;
                let arg1 = &source[a1s..a1e];
                format!(
                    "((_u,_m)=>{{var _r=typeof _u===\"string\"&&/^data:([^;,]+);base64,(.+)$/.exec(_u);if(_r&&_r[1].toLowerCase()!==\"image/svg+xml\"){{var _s=atob(_r[2]),_a=new Uint8Array(_s.length);for(var _i=0;_i<_s.length;_i++)_a[_i]=_s.charCodeAt(_i);return Promise.resolve({{inlineData:_a,mimeType:_r[1]||_m||\"image/png\"}});}}return {callee}(_u,_m,{orig_max_bytes},{orig_max_side});}})({arg0},{arg1})"
                )
            }
        };
        if let Some(prev) = edits.last()
            && site.call_start < prev.1
        {
            bail!("无损粘贴调用点区间重叠，已中止改写");
        }
        edits.push((site.call_start, site.call_end, replacement));
    }

    let marker = format!(
        "\n;(globalThis.{UI_MARKER}={{version:\"{}\",mode:\"web-bundle-override\",fileSites:{},dataUrlSites:{}}});\n",
        env!("CARGO_PKG_VERSION"),
        stats.file_sites,
        stats.data_url_sites
    );

    Ok(LosslessEditPlan {
        edits,
        marker: Some(marker),
        stats,
    })
}

/// 通过 `oxc_parser` AST 改写 `main.js` 中的全图前端压缩调用点（`1048576 / 1024` 与 2.42+ `3932160 / 2000`），
/// 使 PNG/JPEG/WebP/GIF 原字节直通，同时保留 SVG 转 PNG 与 320px 缩略图。回写前强制重新解析校验零语法错误。
pub fn patch_main_js(source: &str) -> Result<(String, LosslessUiStats)> {
    if source.contains(UI_MARKER) || source.contains(LEGACY_UI_MARKER) {
        return Ok((
            source.to_string(),
            LosslessUiStats {
                file_sites: 0,
                data_url_sites: 0,
                already_patched: true,
            },
        ));
    }

    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::cjs()).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        let first = parsed
            .diagnostics
            .first()
            .map(ToString::to_string)
            .unwrap_or_else(|| "fatal parser error".into());
        bail!("解析 main.js 失败：{first}");
    }

    let LosslessEditPlan {
        edits,
        marker,
        stats,
    } = collect_edits_from_program(&parsed.program, source)?;

    let mut out = String::with_capacity(source.len() + edits.len() * 360 + 160);
    let mut cursor = 0usize;
    for (start, end, repl) in edits {
        out.push_str(&source[cursor..start]);
        out.push_str(&repl);
        cursor = end;
    }
    out.push_str(&source[cursor..]);
    if let Some(m) = marker {
        out.push_str(&m);
    }

    let verify_alloc = Allocator::default();
    let check = Parser::new(&verify_alloc, &out, SourceType::cjs()).parse();
    if check.fatal_error || !check.diagnostics.is_empty() {
        let first = check
            .diagnostics
            .first()
            .map(ToString::to_string)
            .unwrap_or_else(|| "fatal parser error".into());
        bail!("无损粘贴改写后 main.js 语法校验失败：{first}");
    }

    Ok((out, stats))
}

#[derive(Debug, Clone, Copy)]
enum SiteKind {
    File,
    DataUrl,
}

#[derive(Debug, Clone, Copy)]
struct CompressSite {
    kind: SiteKind,
    call_start: usize,
    call_end: usize,
    callee_start: usize,
    callee_end: usize,
    arg0_start: usize,
    arg0_end: usize,
    arg1_span: Option<(usize, usize)>,
    max_bytes_span: (usize, usize),
    max_side_span: (usize, usize),
}

struct SiteFinder {
    sites: Vec<CompressSite>,
}

impl<'a> Visit<'a> for SiteFinder {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Some(kind) = classify_compress_call(call) {
            let arg0_span = call.arguments[0].as_expression().unwrap().span();
            let (arg1_span, bytes_arg_idx, side_arg_idx) = match kind {
                SiteKind::File => (None, 1, 2),
                SiteKind::DataUrl => {
                    let sp = call.arguments[1].as_expression().unwrap().span();
                    (Some((sp.start as usize, sp.end as usize)), 2, 3)
                }
            };
            let bytes_sp = call.arguments[bytes_arg_idx].as_expression().unwrap().span();
            let side_sp = call.arguments[side_arg_idx].as_expression().unwrap().span();
            let callee_span = call.callee.span();
            self.sites.push(CompressSite {
                kind,
                call_start: call.span.start as usize,
                call_end: call.span.end as usize,
                callee_start: callee_span.start as usize,
                callee_end: callee_span.end as usize,
                arg0_start: arg0_span.start as usize,
                arg0_end: arg0_span.end as usize,
                arg1_span,
                max_bytes_span: (bytes_sp.start as usize, bytes_sp.end as usize),
                max_side_span: (side_sp.start as usize, side_sp.end as usize),
            });
            return;
        }
        walk::walk_call_expression(self, call);
    }
}

fn classify_compress_call(call: &CallExpression<'_>) -> Option<SiteKind> {
    if call.optional {
        return None;
    }
    let is_callable_target = matches!(
        call.callee.without_parentheses(),
        Expression::Identifier(_) | Expression::StaticMemberExpression(_)
    );
    if !is_callable_target {
        return None;
    }
    match call.arguments.as_slice() {
        [a0, a1, a2]
            if a0.as_expression().is_some() && is_full_image_profile(a1, a2) =>
        {
            Some(SiteKind::File)
        }
        [a0, a1, a2, a3]
            if a0.as_expression().is_some()
                && a1.as_expression().is_some()
                && is_full_image_profile(a2, a3) =>
        {
            Some(SiteKind::DataUrl)
        }
        _ => None,
    }
}

fn is_full_image_profile(bytes_arg: &Argument<'_>, side_arg: &Argument<'_>) -> bool {
    FRONTEND_FULL_IMAGE_PROFILES
        .iter()
        .any(|&(max_bytes, max_side)| {
            is_numeric_arg(bytes_arg, max_bytes) && is_numeric_arg(side_arg, max_side)
        })
}

fn is_numeric_arg(arg: &Argument<'_>, expected: f64) -> bool {
    matches!(
        arg.as_expression().map(Expression::without_parentheses),
        Some(Expression::NumericLiteral(n)) if n.value.to_bits() == expected.to_bits()
    )
}

fn find_all_occurrences(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return Vec::new();
    }
    memchr::memmem::find_iter(haystack, needle).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_backend_config_and_detects_state() {
        let mut bin = vec![0xAA; 128];
        bin.extend_from_slice(&CompressConfig::ORIGINAL.to_le_bytes());
        bin.extend_from_slice(&[0xBB; 128]);

        assert_eq!(
            inspect_backend_bytes(&bin, None),
            BackendStatus::Original { offset: 128 }
        );

        let custom = CompressConfig::from_mb(50, 100_000, 100, 0).unwrap();
        bin[128..160].copy_from_slice(&custom.to_le_bytes());
        assert_eq!(inspect_backend_bytes(&bin, None), BackendStatus::Unknown);
        assert_eq!(
            inspect_backend_bytes(&bin, Some(128)),
            BackendStatus::Patched {
                offset: 128,
                config: custom
            }
        );

        // Duplicate signature -> Ambiguous
        let mut dup = CompressConfig::ORIGINAL.to_le_bytes().to_vec();
        dup.extend_from_slice(&CompressConfig::ORIGINAL.to_le_bytes());
        assert_eq!(
            inspect_backend_bytes(&dup, None),
            BackendStatus::Ambiguous { count: 2 }
        );
    }

    #[test]
    fn patches_only_full_image_compression_sites_and_keeps_thumbnails() {
        let src = r#"
async function run(file, url, mime) {
  const main = await oEb(file, 1048576, 1024);
  const main242 = await l2b(file, 3932160, 2E3);
  const thumb = await oEb(file, 10240, 320);
  const thumb242 = await l2b(file, 10240, 320);
  const data = await iQ(url, "image/png", 1048576, 1024);
  const dataDyn = await aN(url, mime, 1048576, 1024);
  const data242 = await rO(url, mime, 3932160, 2E3);
  const dataThumb = await iQ(url, "image/png", 10240, 320);
  const dataDynThumb = await aN(url, mime, 10240, 320);
  return { main, main242, thumb, thumb242, data, dataDyn, data242, dataThumb, dataDynThumb };
}
"#;
        let (patched, stats) = patch_main_js(src).unwrap();
        assert_eq!(stats.file_sites, 2);
        assert_eq!(stats.data_url_sites, 3);
        assert!(!stats.already_patched);
        assert!(patched.contains(UI_MARKER));
        assert!(patched.contains("oEb(file, 10240, 320)"));
        assert!(patched.contains("l2b(file, 10240, 320)"));
        assert!(patched.contains(r#"iQ(url, "image/png", 10240, 320)"#));
        assert!(patched.contains("aN(url, mime, 10240, 320)"));
        assert!(patched.contains("l2b(_f,3932160,2E3)"));
        assert!(patched.contains("rO(_u,_m,3932160,2E3)"));
        assert!(patched.contains("(url,mime)"));
        assert!(patched.contains("image/svg+xml"));

        // 二次调用保持幂等
        let (patched2, stats2) = patch_main_js(&patched).unwrap();
        assert!(stats2.already_patched);
        assert_eq!(patched2, patched);
    }
}
