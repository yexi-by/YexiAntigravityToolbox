use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;
use serde::{Deserialize, Serialize};

use crate::asar::AsarArchive;
use crate::bundle::{EmbeddedWebBundle, binary_supports_web_bundle_flag, patch_index_html};
use crate::dict::Dictionary;
use crate::dynamic_zh::{self, DynamicZhStats};
use crate::i18n_catalog::{self, EN_CATALOG_PATH, I18nCatalogStats, ZH_CATALOG_PATH};
use crate::integrity::{is_fuse_enforced, patch_executable_hash};
use crate::js_ui::{self, CandidateShape, PatchStats, Scope};
use crate::locate::{Installation, default_data_root, file_mtime_ms};
use crate::lossless::{
    self, BackendStatus, CompressConfig, LosslessUiStats, inspect_backend_bytes,
    write_backend_config, write_range_in_place,
};
use crate::prompt_rules::{self, RuleState, RuleStats};
use crate::ls_hook::{
    HOOK_MODULE_PATH, LEGACY_HOOK_MODULE_PATH, attach_to_language_server_js, hook_module_source,
};
use crate::util::{replace_file, sha256_bytes, sha256_file, unix_timestamp_secs};

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy)]
pub struct ApplyOptions {
    pub enable_zh: bool,
    pub enable_lossless: bool,
    pub lossless_config: CompressConfig,
    pub enable_prompt_rules: bool,
    pub dry_run: bool,
    pub force_exe_hash: bool,
}

impl Default for ApplyOptions {
    fn default() -> Self {
        Self {
            enable_zh: true,
            enable_lossless: true,
            lossless_config: CompressConfig::DEFAULT_LOSSLESS,
            enable_prompt_rules: true,
            dry_run: false,
            force_exe_hash: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchReceipt {
    pub tool_version: String,
    pub root: String,
    pub app_version: String,
    pub dict_version: String,
    pub applied_at: u64,
    pub restored: bool,
    #[serde(default = "default_true")]
    pub zh_enabled: bool,
    #[serde(default)]
    pub lossless_enabled: bool,
    #[serde(default)]
    pub lossless_config: Option<CompressConfig>,
    #[serde(default)]
    pub lossless_file_sites: usize,
    #[serde(default)]
    pub lossless_data_url_sites: usize,
    /// Whether the CAPTCHA/anti-bot prompt-rule allowance rewrite is active on this install.
    #[serde(default)]
    pub prompt_rules_enabled: bool,
    /// Rule copies that were rewritten (stable ids from `prompt_rules.rs`).
    #[serde(default)]
    pub prompt_rules_applied: Vec<String>,
    #[serde(default)]
    pub server_cfg_offset: Option<usize>,
    #[serde(default)]
    pub server_original_sha256: Option<String>,
    pub asar_original_sha256: String,
    pub asar_patched_sha256: String,
    pub asar_original_header_sha256: String,
    pub asar_patched_header_sha256: String,
    pub exe_patched: bool,
    pub exe_original_sha256: Option<String>,
    pub exe_patched_sha256: Option<String>,
    /// Post-patch `language_server.exe` SHA-256 (matching `meta.json`).
    pub server_sha256: String,
    pub web_main_sha256: Option<String>,
    #[serde(default)]
    pub desktop_translated: usize,
    #[serde(default)]
    pub web_translated: usize,
    #[serde(default)]
    pub web_untranslated: usize,
    #[serde(default)]
    pub desktop_untranslated: usize,
    #[serde(default)]
    pub i18n_patched: usize,
}

/// Optional migrated backup record from legacy Python `antigravity-lossless-paste`,
/// allowing exact byte-for-byte restoration of `language_server.exe`'s original embedded ZIP.
#[derive(Debug, Clone, Deserialize)]
struct LegacyLosslessRecord {
    cfg_offset: usize,
    zip_start: usize,
    zip_end: usize,
    orig_sha256: String,
    patched_sha256: String,
    orig_zip_backup: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebBundleMeta {
    pub tool_version: String,
    pub app_version: String,
    pub dict_version: String,
    pub zh_enabled: bool,
    pub lossless_enabled: bool,
    pub server_sha256: String,
    pub server_size: u64,
    pub server_mtime_ms: f64,
    pub main_js_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_zip_sha256: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallState {
    Stock,
    Patched,
    UpdatedAfterPatch,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusReport {
    pub root: String,
    pub app_version: String,
    pub state: InstallState,
    pub running_pids: Vec<u32>,
    pub fuse_enforced: bool,
    pub can_restore: bool,
    pub backend_state: String,
    pub backend_config: Option<CompressConfig>,
    pub legacy_lossless_detected: bool,
    pub server_hash_mismatch: bool,
    pub prompt_rule_stats: RuleStats,
    pub active_receipt: Option<PatchReceipt>,
    pub backup_dir: String,
}

#[derive(Debug, Clone)]
pub struct ApplySummary {
    pub app_version: String,
    pub zh_enabled: bool,
    pub lossless_enabled: bool,
    pub desktop_files_changed: usize,
    pub desktop_translated: usize,
    pub desktop_untranslated: usize,
    pub web_translated: usize,
    pub web_untranslated: usize,
    pub i18n_catalog: I18nCatalogStats,
    pub dynamic_zh: DynamicZhStats,
    pub lossless_ui: LosslessUiStats,
    pub lossless_backend_offset: Option<usize>,
    pub lossless_config: Option<CompressConfig>,
    pub prompt_rules_enabled: bool,
    pub prompt_rule_stats: RuleStats,
    pub prompt_rule_labels: Vec<String>,
    pub legacy_server_restored: bool,
    pub exe_patched: bool,
    pub backup_dir: PathBuf,
    pub dry_run: bool,
    pub notices: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreSummary {
    pub app_version: String,
    pub asar_restored: bool,
    pub exe_restored: bool,
    pub server_restored: bool,
    pub server_cfg_restored: bool,
    pub server_rules_restored: usize,
    pub legacy_server_restored: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExtractedItem {
    pub text: String,
    pub shape: &'static str,
    pub scope: &'static str,
    pub kinds: Vec<String>,
    pub files: Vec<String>,
    pub count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExtractReport {
    pub app_version: String,
    pub total_unique: usize,
    pub exact_count: usize,
    pub template_count: usize,
    pub missing_only: bool,
    pub items: Vec<ExtractedItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuleCheck {
    pub id: String,
    pub label: String,
    pub state: RuleState,
}

#[derive(Debug, Clone)]
pub struct VerifyReport {
    pub app_version: String,
    pub dict_version: String,
    pub dict_entries: usize,
    pub desktop_candidates: usize,
    pub desktop_translated: usize,
    pub desktop_skipped: usize,
    pub desktop_untranslated: usize,
    pub web_candidates: usize,
    pub web_translated: usize,
    pub web_skipped: usize,
    pub web_untranslated: usize,
    pub i18n_catalog: I18nCatalogStats,
    pub unused_exact: usize,
    pub unused_templates: usize,
    pub dynamic_zh: DynamicZhStats,
    pub lossless_ui: LosslessUiStats,
    pub backend_state: String,
    pub prompt_rule_stats: RuleStats,
    pub prompt_rules: Vec<RuleCheck>,
    pub combined_syntax_ok: bool,
}

pub fn resolved_data_root(data_root: Option<&Path>) -> Result<PathBuf> {
    match data_root {
        Some(p) => Ok(p.to_path_buf()),
        None => default_data_root(),
    }
}

pub fn backups_root(data_root: Option<&Path>) -> Result<PathBuf> {
    Ok(resolved_data_root(data_root)?.join("backups"))
}

fn legacy_lossless_dir(data_root: Option<&Path>) -> Result<PathBuf> {
    Ok(resolved_data_root(data_root)?.join("legacy-lossless"))
}

fn find_matching_legacy_lossless(
    install: &Installation,
    current_server_sha: &str,
    data_root: Option<&Path>,
) -> Result<Option<(PathBuf, LegacyLosslessRecord)>> {
    let dir = legacy_lossless_dir(data_root)?;
    let state_path = dir.join("patch-state.json");
    if !state_path.is_file() {
        return Ok(None);
    }
    let Ok(raw) = fs::read_to_string(&state_path) else {
        return Ok(None);
    };
    let Ok(map) = serde_json::from_str::<BTreeMap<String, LegacyLosslessRecord>>(&raw) else {
        return Ok(None);
    };
    let srv_str = install.server.to_string_lossy();
    for (k, rec) in map {
        if rec.patched_sha256.eq_ignore_ascii_case(current_server_sha)
            && (k.eq_ignore_ascii_case(&srv_str) || dir.join(&rec.orig_zip_backup).is_file())
        {
            return Ok(Some((dir, rec)));
        }
    }
    Ok(None)
}

fn restore_legacy_lossless_server(
    install: &Installation,
    dir: &Path,
    rec: &LegacyLosslessRecord,
) -> Result<()> {
    let zip_path = dir.join(&rec.orig_zip_backup);
    if !zip_path.is_file() {
        bail!(
            "缺少旧版无损补丁的原版内嵌 ZIP 备份：{}",
            zip_path.display()
        );
    }
    let orig_zip = fs::read(&zip_path)?;
    let expected_len = rec
        .zip_end
        .checked_sub(rec.zip_start)
        .context("旧版无损补丁 ZIP 偏移范围无效")?;
    if orig_zip.len() != expected_len {
        bail!(
            "旧版原版 ZIP 备份长度不符（期望 {} B，实际 {} B）",
            expected_len,
            orig_zip.len()
        );
    }
    write_backend_config(&install.server, rec.cfg_offset, CompressConfig::ORIGINAL)?;
    write_range_in_place(&install.server, rec.zip_start, &orig_zip)?;
    let restored_sha = sha256_file(&install.server)?;
    if !restored_sha.eq_ignore_ascii_case(&rec.orig_sha256) {
        bail!(
            "还原旧版无损补丁后 language_server.exe 哈希不匹配（期望 {}，实际 {}）",
            rec.orig_sha256,
            restored_sha
        );
    }
    Ok(())
}

struct ReceiptMatch {
    active: Option<(PathBuf, PatchReceipt)>,
    current_asar_sha: Option<String>,
}

fn find_matching_receipt_with_asar_sha(
    install: &Installation,
    data_root: Option<&Path>,
) -> Result<ReceiptMatch> {
    let root = backups_root(data_root)?;
    if !root.is_dir() {
        return Ok(ReceiptMatch {
            active: None,
            current_asar_sha: None,
        });
    }
    let current_asar = sha256_file(&install.asar)?;
    let mut receipts: Vec<(PathBuf, PatchReceipt)> = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let dir = entry.path();
        let receipt_path = dir.join("receipt.json");
        if !receipt_path.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&receipt_path) else {
            continue;
        };
        let Ok(rec) = serde_json::from_str::<PatchReceipt>(&raw) else {
            continue;
        };
        if rec.root.eq_ignore_ascii_case(&install.root.to_string_lossy()) {
            receipts.push((dir, rec));
        }
    }
    receipts.sort_by_key(|a| Reverse(a.1.applied_at));

    for (dir, rec) in receipts {
        if !rec.restored && rec.asar_patched_sha256 == current_asar {
            return Ok(ReceiptMatch {
                active: Some((dir, rec)),
                current_asar_sha: Some(current_asar),
            });
        }
    }
    Ok(ReceiptMatch {
        active: None,
        current_asar_sha: Some(current_asar),
    })
}

fn find_matching_receipt(
    install: &Installation,
    data_root: Option<&Path>,
) -> Result<Option<(PathBuf, PatchReceipt)>> {
    Ok(find_matching_receipt_with_asar_sha(install, data_root)?.active)
}

fn has_prior_active_receipt(install: &Installation, data_root: Option<&Path>) -> Result<bool> {
    let root = backups_root(data_root)?;
    if !root.is_dir() {
        return Ok(false);
    }
    for entry in fs::read_dir(&root)? {
        let dir = entry?.path();
        let rp = dir.join("receipt.json");
        if let Ok(raw) = fs::read_to_string(rp)
            && let Ok(rec) = serde_json::from_str::<PatchReceipt>(&raw)
            && !rec.restored
            && rec.root.eq_ignore_ascii_case(&install.root.to_string_lossy())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn format_backend_status(st: BackendStatus) -> (String, Option<CompressConfig>) {
    match st {
        BackendStatus::Original { offset } => (
            format!("官方默认 @ 0x{offset:x}"),
            Some(CompressConfig::ORIGINAL),
        ),
        BackendStatus::Patched { offset, config } => (
            format!("已无损补丁 @ 0x{offset:x}（{}）", config.format_summary()),
            Some(config),
        ),
        BackendStatus::Ambiguous { count } => (format!("特征码命中多处（{count}）"), None),
        BackendStatus::Unknown => ("未识别（无原始特征码且无匹配记录）".into(), None),
    }
}

pub fn status(install: &Installation, data_root: Option<&Path>) -> Result<StatusReport> {
    let active = find_matching_receipt(install, data_root)?;
    let fuse_enforced = is_fuse_enforced(&install.executable)?;
    let running_pids = install.running_pids();

    let server_bytes = fs::read(&install.server)
        .with_context(|| format!("无法读取服务程序：{}", install.server.display()))?;
    let has_legacy_state = legacy_lossless_dir(data_root)?
        .join("patch-state.json")
        .is_file();
    let current_server_sha = if active.is_some() || has_legacy_state {
        Some(sha256_bytes(&server_bytes))
    } else {
        None
    };
    let legacy_srv = match current_server_sha.as_deref() {
        Some(sha) if has_legacy_state => find_matching_legacy_lossless(install, sha, data_root)?,
        _ => None,
    };

    let known_offset = if let Some((_, ref rec)) = active
        && rec.lossless_enabled
        && current_server_sha.as_deref() == Some(rec.server_sha256.as_str())
    {
        rec.server_cfg_offset
    } else if let Some((_, ref lrec)) = legacy_srv {
        Some(lrec.cfg_offset)
    } else {
        None
    };

    let b_status = inspect_backend_bytes(&server_bytes, known_offset);
    let (mut backend_state, backend_config) = format_backend_status(b_status);
    if legacy_srv.is_some() {
        backend_state.push_str(" [旧版无损补丁，可自动迁移还原]");
    }
    let prompt_rule_stats = prompt_rules::scan(&server_bytes, &prompt_rules::load_rules()?).stats;

    let server_hash_mismatch = active.as_ref().is_some_and(|(_, rec)| {
        current_server_sha.as_deref() != Some(rec.server_sha256.as_str())
    });

    let (state, can_restore, active_receipt) = match active {
        Some((dir, rec)) => {
            let asar_bak = dir.join("app.asar.orig");
            let exe_ok = !rec.exe_patched || dir.join("Antigravity.exe.orig").is_file();
            (InstallState::Patched, asar_bak.is_file() && exe_ok, Some(rec))
        }
        None if legacy_srv.is_some() => (InstallState::Patched, true, None),
        None => {
            let had_old = has_prior_active_receipt(install, data_root)?;
            let has_override =
                install.override_root().exists() || install.legacy_override_root().exists();
            let st = if had_old || has_override {
                InstallState::UpdatedAfterPatch
            } else {
                InstallState::Stock
            };
            (st, false, None)
        }
    };

    Ok(StatusReport {
        root: install.root.to_string_lossy().to_string(),
        app_version: install.version.clone(),
        state,
        running_pids,
        fuse_enforced,
        can_restore,
        backend_state,
        backend_config,
        legacy_lossless_detected: legacy_srv.is_some(),
        server_hash_mismatch,
        prompt_rule_stats,
        active_receipt,
        backup_dir: backups_root(data_root)?.to_string_lossy().to_string(),
    })
}

struct CombinedWebPatch {
    output: String,
    zh_stats: PatchStats,
    dynamic_zh: DynamicZhStats,
    lossless_ui: LosslessUiStats,
    locale_hook_sites: usize,
}

/// Apply `js_ui` + `i18n_catalog` locale activation + `dynamic_zh` + `lossless` onto `main.js`
/// in a single `oxc_parser` AST parse followed by a single final syntax verification parse.
fn patch_web_main_js_combined(
    source: &str,
    dict: &Dictionary,
    enable_zh: bool,
    enable_lossless: bool,
    activate_i18n_locale: bool,
    used_exact: Option<&mut BTreeSet<String>>,
    used_templates: Option<&mut BTreeSet<String>>,
) -> Result<CombinedWebPatch> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::cjs()).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        let first = parsed
            .diagnostics
            .first()
            .map(ToString::to_string)
            .unwrap_or_else(|| "fatal parser error".into());
        bail!("解析前端 main.js 失败：{first}");
    }

    // Tuple: (start, end, order_tag, replacement)
    // order_tag at equal start offset:
    //   0 = dynamic_zh prelude
    //   1 = dynamic_zh wrapper close `)`
    //   2 = dynamic_zh wrapper open `wrap((`
    //   3 = js_ui / i18n locale / lossless replacement or `,label:` insertion
    //   4 = lossless trailing marker
    let mut combined: Vec<(usize, usize, u8, String)> = Vec::new();
    let mut zh_stats = PatchStats::default();
    let mut dynamic_zh = DynamicZhStats::default();
    let mut lossless_ui = LosslessUiStats::default();
    let mut locale_hook_sites = 0usize;

    if enable_zh {
        let (zh_edits, st) = js_ui::collect_edits_from_program(
            &parsed.program,
            source,
            Scope::Web,
            dict,
            used_exact,
            used_templates,
        )
        .context("前端 main.js 汉化分析失败")?;
        zh_stats = st;
        combined.extend(zh_edits.into_iter().map(|(s, e, r)| (s, e, 3u8, r)));

        if activate_i18n_locale {
            let (loc_edits, loc_sites) =
                i18n_catalog::collect_locale_activation_edits(&parsed.program);
            locale_hook_sites = loc_sites;
            combined.extend(loc_edits.into_iter().map(|(s, e, r)| (s, e, 3u8, r)));
        }

        let (dyn_ins, dyn_st) =
            dynamic_zh::collect_edits_from_program(&parsed.program, source, &dict.dynamic)
                .context("前端 main.js 动态 RPC 汉化分析失败")?;
        dynamic_zh = dyn_st;
        combined.extend(
            dyn_ins
                .into_iter()
                .map(|ins| (ins.offset, ins.offset, ins.order, ins.text)),
        );
    }

    if enable_lossless {
        let plan = lossless::collect_edits_from_program(&parsed.program, source)
            .context("前端 main.js 无损粘贴分析失败")?;
        lossless_ui = plan.stats;
        combined.extend(plan.edits.into_iter().map(|(s, e, r)| (s, e, 3u8, r)));
        if let Some(m) = plan.marker {
            combined.push((source.len(), source.len(), 4u8, m));
        }
    }

    if combined.is_empty() {
        return Ok(CombinedWebPatch {
            output: source.to_string(),
            zh_stats,
            dynamic_zh,
            lossless_ui,
            locale_hook_sites,
        });
    }

    combined.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)).then_with(|| a.1.cmp(&b.1)));

    let extra: usize = combined.iter().map(|(_, _, _, s)| s.len()).sum();
    let mut out = String::with_capacity(source.len() + extra);
    let mut cursor = 0usize;
    for (start, end, _, repl) in combined {
        if start < cursor {
            bail!(
                "前端 main.js 叠加改写区间冲突：({start}..{end}) 与前序结束位置 {cursor} 重叠"
            );
        }
        out.push_str(&source[cursor..start]);
        out.push_str(&repl);
        cursor = end;
    }
    out.push_str(&source[cursor..]);

    // Mandatory syntax verification on the final combined output before writing to disk.
    let verify_alloc = Allocator::default();
    let check = Parser::new(&verify_alloc, &out, SourceType::cjs()).parse();
    if check.fatal_error || !check.diagnostics.is_empty() {
        let first = check
            .diagnostics
            .first()
            .map(ToString::to_string)
            .unwrap_or_else(|| "fatal parser error".into());
        bail!("前端 main.js 叠加改写后语法校验失败：{first}");
    }

    Ok(CombinedWebPatch {
        output: out,
        zh_stats,
        dynamic_zh,
        lossless_ui,
        locale_hook_sites,
    })
}

pub fn is_desktop_ui_script(rel: &str) -> bool {
    rel.starts_with("dist/")
        && rel.ends_with(".js")
        && !rel.ends_with(".test.js")
        && !rel.contains("/__mocks__/")
        && !rel.starts_with("dist/test/")
        && rel != HOOK_MODULE_PATH
        && rel != LEGACY_HOOK_MODULE_PATH
}

pub fn extract_strings(
    install: &Installation,
    data_root: Option<&Path>,
    dict: Option<&Dictionary>,
    missing_only: bool,
) -> Result<ExtractReport> {
    let asar_path = resolve_original_asar_path(install, data_root)?;
    let asar = AsarArchive::open(&asar_path)?;

    struct Acc {
        shape: &'static str,
        scope: &'static str,
        kinds: BTreeSet<String>,
        files: BTreeSet<String>,
        count: usize,
    }
    let mut map: BTreeMap<(String, &'static str, &'static str), Acc> = BTreeMap::new();

    for rel in asar.packed_files() {
        if !is_desktop_ui_script(&rel) {
            continue;
        }
        let Ok(code) = asar.read_text(&rel) else {
            continue;
        };
        let Ok(cands) = js_ui::extract(&code, Scope::Desktop, false) else {
            continue;
        };
        for c in cands {
            if missing_only && is_covered(dict, &c.text, c.shape, "desktop", c.kind) {
                continue;
            }
            let shape_s = shape_str(c.shape);
            let entry = map
                .entry((c.text, shape_s, "desktop"))
                .or_insert_with(|| Acc {
                    shape: shape_s,
                    scope: "desktop",
                    kinds: BTreeSet::new(),
                    files: BTreeSet::new(),
                    count: 0,
                });
            entry.kinds.insert(c.kind.to_string());
            entry.files.insert(rel.clone());
            entry.count += 1;
        }
    }

    let bundle = open_clean_web_bundle(install, data_root)?;
    let main_js = bundle.read_text("main.js")?;
    let web_cands = js_ui::extract(&main_js, Scope::Web, false)?;
    for c in web_cands {
        if missing_only && is_covered(dict, &c.text, c.shape, "web", c.kind) {
            continue;
        }
        let shape_s = shape_str(c.shape);
        let entry = map.entry((c.text, shape_s, "web")).or_insert_with(|| Acc {
            shape: shape_s,
            scope: "web",
            kinds: BTreeSet::new(),
            files: BTreeSet::new(),
            count: 0,
        });
        entry.kinds.insert(c.kind.to_string());
        entry.files.insert("web/main.js".into());
        entry.count += 1;
    }

    if let (Some(en_json), Some(zh_json)) = (
        bundle.read_text_optional(EN_CATALOG_PATH)?,
        bundle.read_text_optional(ZH_CATALOG_PATH)?,
    ) {
        let gaps = i18n_catalog::extract_gap_messages(&en_json, &zh_json, dict, missing_only)?;
        for (text, cnt) in gaps {
            let entry = map.entry((text, "string", "web")).or_insert_with(|| Acc {
                shape: "string",
                scope: "web",
                kinds: BTreeSet::new(),
                files: BTreeSet::new(),
                count: 0,
            });
            entry.kinds.insert("web:i18n".into());
            entry.files.insert(format!("web/{ZH_CATALOG_PATH}"));
            entry.count += cnt;
        }
    }

    let mut exact_count = 0;
    let mut template_count = 0;
    let items: Vec<ExtractedItem> = map
        .into_iter()
        .map(|((text, _, _), acc)| {
            if acc.shape == "template" {
                template_count += 1;
            } else {
                exact_count += 1;
            }
            ExtractedItem {
                text,
                shape: acc.shape,
                scope: acc.scope,
                kinds: acc.kinds.into_iter().collect(),
                files: acc.files.into_iter().collect(),
                count: acc.count,
            }
        })
        .collect();

    Ok(ExtractReport {
        app_version: install.version.clone(),
        total_unique: items.len(),
        exact_count,
        template_count,
        missing_only,
        items,
    })
}

pub fn verify(
    install: &Installation,
    dict: &Dictionary,
    data_root: Option<&Path>,
) -> Result<VerifyReport> {
    dict.validate()?;
    let asar_path = resolve_original_asar_path(install, data_root)?;
    let asar = AsarArchive::open(&asar_path)?;
    let active = find_matching_receipt(install, data_root)?;

    let mut used_exact = BTreeSet::new();
    let mut used_templates = BTreeSet::new();

    let mut desktop_candidates = 0;
    let mut desktop_translated = 0;
    let mut desktop_skipped = 0;
    let mut desktop_untranslated = 0;

    for rel in asar.packed_files() {
        if !is_desktop_ui_script(&rel) {
            continue;
        }
        let code = asar.read_text(&rel)?;
        let (_, st) = js_ui::patch_with_usage(
            &code,
            Scope::Desktop,
            false,
            dict,
            Some(&mut used_exact),
            Some(&mut used_templates),
        )
        .with_context(|| format!("桌面脚本复验失败：{rel}"))?;
        desktop_candidates += st.candidates;
        desktop_translated += st.translated;
        desktop_skipped += st.skipped_known;
        desktop_untranslated += st.untranslated;
    }

    let server_bytes = fs::read(&install.server)?;
    let current_server_sha = sha256_bytes(&server_bytes);
    let legacy_srv = find_matching_legacy_lossless(install, &current_server_sha, data_root)?;
    let known_offset = if let Some((_, ref rec)) = active
        && rec.lossless_enabled
        && rec.server_sha256 == current_server_sha
    {
        rec.server_cfg_offset
    } else if let Some((_, ref lrec)) = legacy_srv {
        Some(lrec.cfg_offset)
    } else {
        None
    };
    let (mut backend_state, _) =
        format_backend_status(inspect_backend_bytes(&server_bytes, known_offset));
    if legacy_srv.is_some() {
        backend_state.push_str(" [旧版无损补丁]");
    }
    let rule_set = prompt_rules::load_rules()?;
    let scanned_rules = prompt_rules::scan(&server_bytes, &rule_set);
    let prompt_rule_stats = scanned_rules.stats;
    let prompt_rules = scanned_rules
        .rows()
        .into_iter()
        .map(|(r, state)| RuleCheck {
            id: r.id.clone(),
            label: r.label.clone(),
            state,
        })
        .collect();

    let bundle = if let Some((ref dir, ref rec)) = legacy_srv {
        let zip_path = dir.join(&rec.orig_zip_backup);
        if zip_path.is_file() {
            EmbeddedWebBundle::from_binary(&fs::read(&zip_path)?)?
        } else {
            EmbeddedWebBundle::from_binary(&server_bytes)?
        }
    } else {
        EmbeddedWebBundle::from_binary(&server_bytes)?
    };
    let main_js = bundle.read_text("main.js")?;
    let mut i18n_catalog = if let (Some(en_json), Some(zh_json)) = (
        bundle.read_text_optional(EN_CATALOG_PATH)?,
        bundle.read_text_optional(ZH_CATALOG_PATH)?,
    ) {
        let (_, st) =
            i18n_catalog::patch_zh_catalog(&en_json, &zh_json, dict, Some(&mut used_exact))?;
        st
    } else {
        I18nCatalogStats::default()
    };

    let combined = patch_web_main_js_combined(
        &main_js,
        dict,
        true,
        true,
        i18n_catalog.present,
        Some(&mut used_exact),
        Some(&mut used_templates),
    )?;
    i18n_catalog.locale_hook_sites = combined.locale_hook_sites;
    let web_st = combined.zh_stats;
    let dynamic_zh = combined.dynamic_zh;
    let lossless_ui = combined.lossless_ui;

    Ok(VerifyReport {
        app_version: install.version.clone(),
        dict_version: dict.target_version.clone(),
        dict_entries: dict.total_entries(),
        desktop_candidates,
        desktop_translated,
        desktop_skipped,
        desktop_untranslated,
        web_candidates: web_st.candidates,
        web_translated: web_st.translated,
        web_skipped: web_st.skipped_known,
        web_untranslated: web_st.untranslated,
        i18n_catalog,
        unused_exact: dict.exact.len().saturating_sub(used_exact.len()),
        unused_templates: dict.templates.len().saturating_sub(used_templates.len()),
        dynamic_zh,
        lossless_ui,
        backend_state,
        prompt_rule_stats,
        prompt_rules,
        combined_syntax_ok: true,
    })
}

pub fn apply(
    install: &Installation,
    dict: &Dictionary,
    data_root: Option<&Path>,
    opts: ApplyOptions,
) -> Result<ApplySummary> {
    if !opts.enable_zh && !opts.enable_lossless && !opts.enable_prompt_rules {
        bail!("至少需启用一项功能（简体中文汉化、无损粘贴或验证码规则放开）；如需撤销全部修改请使用 restore");
    }
    if opts.enable_zh {
        dict.validate()?;
    }
    if opts.enable_lossless {
        opts.lossless_config.validate()?;
    }
    if !opts.dry_run {
        let pids = install.running_pids();
        if !pids.is_empty() {
            bail!(
                "检测到 Antigravity 正在运行（{} 个进程），请先完全退出（含系统托盘）后再操作",
                pids.len()
            );
        }
    }

    let ReceiptMatch {
        active,
        current_asar_sha: current_asar_sha_opt,
    } = find_matching_receipt_with_asar_sha(install, data_root)?;
    let orig_asar_path = match &active {
        Some((dir, _)) => {
            let p = dir.join("app.asar.orig");
            if !p.is_file() {
                bail!("已补丁记录缺少原版 app.asar.orig 备份：{}", p.display());
            }
            p
        }
        None => install.asar.clone(),
    };
    let orig_exe_path = match &active {
        Some((dir, rec)) if rec.exe_patched => {
            let p = dir.join("Antigravity.exe.orig");
            if !p.is_file() {
                bail!(
                    "已补丁记录缺少原版 Antigravity.exe.orig 备份：{}",
                    p.display()
                );
            }
            p
        }
        _ => install.executable.clone(),
    };

    let asar_orig_sha = match (&active, current_asar_sha_opt) {
        (Some((_, rec)), _) => rec.asar_original_sha256.clone(),
        (None, Some(sha)) => sha,
        (None, None) => sha256_file(&orig_asar_path)?,
    };
    let backup_id =
        &sha256_bytes(format!("{}:{}", install.root.display(), asar_orig_sha).as_bytes())[..16];
    let backup_dir = match &active {
        Some((dir, _)) => dir.clone(),
        None => backups_root(data_root)?.join(backup_id),
    };

    let mut notices = Vec::new();
    let mut server_bytes = fs::read(&install.server)
        .with_context(|| format!("无法读取服务程序：{}", install.server.display()))?;
    let mut current_server_sha = sha256_bytes(&server_bytes);
    let legacy_srv = find_matching_legacy_lossless(install, &current_server_sha, data_root)?;
    let mut legacy_server_restored = false;

    if let Some((ref ldir, ref lrec)) = legacy_srv {
        if opts.dry_run {
            notices.push(
                "检测到旧版无损粘贴补丁，正式应用时将自动把 language_server.exe 内嵌 ZIP 还原为官方原版再统一打补丁".into(),
            );
        } else {
            restore_legacy_lossless_server(install, ldir, lrec)?;
            legacy_server_restored = true;
            notices.push("已将旧版无损补丁改写的 language_server.exe 还原为官方原版再统一应用".into());
            server_bytes = fs::read(&install.server)
                .with_context(|| format!("无法读取服务程序：{}", install.server.display()))?;
            current_server_sha = sha256_bytes(&server_bytes);
        }
    }

    let known_cfg_offset = if let Some((_, ref rec)) = active
        && rec.lossless_enabled
        && rec.server_sha256 == current_server_sha
    {
        rec.server_cfg_offset
    } else if opts.dry_run
        && let Some((_, ref lrec)) = legacy_srv
    {
        Some(lrec.cfg_offset)
    } else {
        None
    };

    let backend_status = inspect_backend_bytes(&server_bytes, known_cfg_offset);
    let (prev_backend_cfg, backend_offset) = match backend_status {
        BackendStatus::Original { offset } => (Some(CompressConfig::ORIGINAL), Some(offset)),
        BackendStatus::Patched { offset, config } => (Some(config), Some(offset)),
        BackendStatus::Ambiguous { count } if opts.enable_lossless => {
            bail!("language_server.exe 后端配置特征码命中多处（{count}），已中止以避免误改");
        }
        BackendStatus::Unknown if opts.enable_lossless => {
            bail!(
                "未识别 language_server.exe 的后端压缩配置状态（既无原始 32 字节特征码也不匹配本工具记录）"
            );
        }
        _ => (None, None),
    };

    // Prompt-rule copies live in the same binary as the 32-byte backend config. Scan once in
    // cache-sized SIMD chunks and reuse the exact offsets for validation, dry-run, and patching.
    let rule_set = prompt_rules::load_rules()?;
    let scanned_rules = prompt_rules::scan(&server_bytes, &rule_set);
    let rule_rows = scanned_rules.rows();
    let prompt_rules_before = scanned_rules.stats;
    for (rule, state) in &rule_rows {
        if let RuleState::Ambiguous(n) = state {
            bail!(
                "规则副本「{}」（{}）在 language_server.exe 中命中 {n} 处，已中止以避免误改",
                rule.label,
                rule.id
            );
        }
    }
    if opts.enable_prompt_rules
        && !opts.enable_zh
        && !opts.enable_lossless
        && prompt_rules_before.stock == 0
        && prompt_rules_before.allowed == 0
    {
        bail!("未在 language_server.exe 中找到任何规则副本，当前版本可能已变化，未写入任何内容");
    }

    // The binary is only "stock" when the 32-byte config is stock AND no rule copy is allowed.
    let server_orig_sha = if matches!(backend_status, BackendStatus::Original { .. })
        && prompt_rules_before.allowed == 0
    {
        current_server_sha.clone()
    } else if let Some((_, ref rec)) = active
        && rec.server_sha256 == current_server_sha
        && let Some(ref s) = rec.server_original_sha256
    {
        s.clone()
    } else if let Some((_, ref lrec)) = legacy_srv {
        lrec.orig_sha256.clone()
    } else {
        current_server_sha.clone()
    };

    // 1. Desktop scripts inside app.asar
    let asar = AsarArchive::open(&orig_asar_path)?;
    let mut replacements: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut desktop_files_changed = 0usize;
    let mut desktop_translated = 0usize;
    let mut desktop_untranslated = 0usize;

    if opts.enable_zh {
        for rel in asar.packed_files() {
            if !is_desktop_ui_script(&rel) {
                continue;
            }
            let code = asar.read_text(&rel)?;
            match js_ui::patch(&code, Scope::Desktop, false, dict) {
                Ok((patched, st)) => {
                    desktop_translated += st.translated;
                    desktop_untranslated += st.untranslated;
                    if patched != code {
                        desktop_files_changed += 1;
                        replacements.insert(rel, patched.into_bytes());
                    }
                }
                Err(err) => {
                    notices.push(format!("跳过桌面脚本 {rel}（{err}）"));
                }
            }
        }
    }

    // 2. Frontend web bundle (`main.js` + `index.html` + optional `i18n/zh-CN.json`) served via `--web_bundle_path`.
    // Only required when zh or lossless frontend patching is enabled.
    let mut web_translated = 0usize;
    let mut web_untranslated = 0usize;
    let mut i18n_catalog = I18nCatalogStats::default();
    let mut dynamic_zh = DynamicZhStats::default();
    let mut lossless_ui = LosslessUiStats::default();
    let mut web_overrides: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut web_bundle_opt: Option<EmbeddedWebBundle> = None;
    let mut web_main_sha: Option<String> = None;

    if opts.enable_zh || opts.enable_lossless {
        if !binary_supports_web_bundle_flag(&server_bytes)
            || !asar.contains_packed("dist/languageServer.js")
        {
            bail!("当前版本未识别到 --web_bundle_path 原生前端覆写入口，无法安全应用前端补丁");
        }

        let bundle = if opts.dry_run
            && let Some((ref dir, ref rec)) = legacy_srv
        {
            let zip_path = dir.join(&rec.orig_zip_backup);
            if zip_path.is_file() {
                EmbeddedWebBundle::from_binary(&fs::read(&zip_path)?)?
            } else {
                EmbeddedWebBundle::from_binary(&server_bytes)?
            }
        } else {
            EmbeddedWebBundle::from_binary(&server_bytes)?
        };

        let en_catalog_opt = bundle.read_text_optional(EN_CATALOG_PATH)?;
        let zh_catalog_opt = bundle.read_text_optional(ZH_CATALOG_PATH)?;
        let has_i18n = en_catalog_opt.is_some() && zh_catalog_opt.is_some();

        let orig_main_js = bundle.read_text("main.js")?;
        let combined = patch_web_main_js_combined(
            &orig_main_js,
            dict,
            opts.enable_zh,
            opts.enable_lossless,
            has_i18n,
            None,
            None,
        )?;
        web_translated = combined.zh_stats.translated;
        web_untranslated = combined.zh_stats.untranslated;
        dynamic_zh = combined.dynamic_zh;
        lossless_ui = combined.lossless_ui;
        let working_main = combined.output;

        let i18n_override_bytes: Option<Vec<u8>> = if let (Some(en_json), Some(zh_json)) =
            (en_catalog_opt.as_deref(), zh_catalog_opt.as_deref())
        {
            if opts.enable_zh {
                let (patched_zh, mut st) =
                    i18n_catalog::patch_zh_catalog(en_json, zh_json, dict, None)?;
                st.locale_hook_sites = combined.locale_hook_sites;
                i18n_catalog = st;
                Some(patched_zh.into_bytes())
            } else {
                // Keep/restore stock `i18n/zh-CN.json` when switching from zh -> `--no-zh`
                // on the incremental fast path.
                Some(zh_json.as_bytes().to_vec())
            }
        } else {
            None
        };

        let i18n_changed = opts.enable_zh && i18n_catalog.patched_gaps > 0;
        if working_main != orig_main_js || i18n_changed {
            let main_bytes = working_main.into_bytes();
            let main_hash = sha256_bytes(&main_bytes);
            let cache_tag_hash = match (opts.enable_zh, &i18n_override_bytes) {
                (true, Some(zh_b)) => {
                    let mut buf = Vec::with_capacity(main_bytes.len() + zh_b.len());
                    buf.extend_from_slice(&main_bytes);
                    buf.extend_from_slice(zh_b);
                    sha256_bytes(&buf)
                }
                _ => main_hash.clone(),
            };
            let index_html = bundle.read_text("index.html")?;
            let patched_html = patch_index_html(&index_html, &cache_tag_hash, opts.enable_zh);

            let ls_base = match replacements.get("dist/languageServer.js") {
                Some(b) => String::from_utf8(b.clone())?,
                None => asar.read_text("dist/languageServer.js")?,
            };
            let hooked_ls = attach_to_language_server_js(&ls_base)?;
            replacements.insert("dist/languageServer.js".into(), hooked_ls.into_bytes());
            replacements.insert(HOOK_MODULE_PATH.into(), hook_module_source().into_bytes());

            web_overrides.insert("main.js".into(), main_bytes);
            web_overrides.insert("index.html".into(), patched_html.into_bytes());
            if let Some(zh_b) = i18n_override_bytes {
                web_overrides.insert(ZH_CATALOG_PATH.into(), zh_b);
            }
            web_main_sha = Some(main_hash);
            web_bundle_opt = Some(bundle);
        }
    }

    let has_prompt_work = opts.enable_prompt_rules
        && (prompt_rules_before.stock > 0 || prompt_rules_before.allowed > 0);
    if opts.enable_zh
        && desktop_translated == 0
        && web_translated == 0
        && i18n_catalog.patched_gaps == 0
        && i18n_catalog.locale_hook_sites == 0
        && !opts.enable_lossless
        && !has_prompt_work
    {
        bail!("当前词库未命中任何可应用的译文，未对安装目录做任何修改");
    }

    let need_asar_patch = !replacements.is_empty();
    let prev_exe_patched = active.as_ref().is_some_and(|(_, rec)| rec.exe_patched);
    let need_exe_patch = if need_asar_patch {
        opts.force_exe_hash || is_fuse_enforced(&orig_exe_path)?
    } else {
        false
    };

    if opts.dry_run {
        let (proj_stats, proj_labels) = if opts.enable_prompt_rules {
            let mut labels = Vec::new();
            let mut skipped = Vec::new();
            for (rule, state) in &rule_rows {
                match state {
                    RuleState::Stock | RuleState::Allowed => labels.push(rule.label.clone()),
                    RuleState::Missing => skipped.push(rule.id.clone()),
                    RuleState::Ambiguous(_) => {}
                }
            }
            if !skipped.is_empty() {
                notices.push(format!(
                    "有 {} 处规则副本在当前版本中未找到（官方可能已调整措辞），这些位置将保持原样：{}",
                    skipped.len(),
                    skipped.join("、")
                ));
            }
            let stats = RuleStats {
                stock: 0,
                allowed: prompt_rules_before.stock + prompt_rules_before.allowed,
                missing: prompt_rules_before.missing,
                ambiguous: 0,
            };
            (stats, labels)
        } else {
            let stats = RuleStats {
                stock: prompt_rules_before.stock + prompt_rules_before.allowed,
                allowed: 0,
                missing: prompt_rules_before.missing,
                ambiguous: 0,
            };
            (stats, Vec::new())
        };
        return Ok(ApplySummary {
            app_version: install.version.clone(),
            zh_enabled: opts.enable_zh,
            lossless_enabled: opts.enable_lossless,
            desktop_files_changed,
            desktop_translated,
            desktop_untranslated,
            web_translated,
            web_untranslated,
            i18n_catalog,
            dynamic_zh,
            lossless_ui,
            lossless_backend_offset: opts.enable_lossless.then_some(backend_offset).flatten(),
            lossless_config: opts.enable_lossless.then_some(opts.lossless_config),
            prompt_rules_enabled: opts.enable_prompt_rules,
            prompt_rule_stats: proj_stats,
            prompt_rule_labels: proj_labels,
            legacy_server_restored,
            exe_patched: need_exe_patch,
            backup_dir,
            dry_run: true,
            notices,
        });
    }

    // Create original backups before modifying files.
    fs::create_dir_all(&backup_dir)
        .with_context(|| format!("无法创建备份目录：{}", backup_dir.display()))?;
    let bak_asar = backup_dir.join("app.asar.orig");
    if !bak_asar.is_file() {
        fs::copy(&orig_asar_path, &bak_asar)?;
    }
    if sha256_file(&bak_asar)? != asar_orig_sha {
        bail!("原版 app.asar 备份哈希校验失败，已中止写入");
    }

    let mut exe_orig_sha = None;
    let bak_exe = backup_dir.join("Antigravity.exe.orig");
    if need_exe_patch {
        let sha = sha256_file(&orig_exe_path)?;
        if !bak_exe.is_file() {
            fs::copy(&orig_exe_path, &bak_exe)?;
        }
        if sha256_file(&bak_exe)? != sha {
            bail!("原版 Antigravity.exe 备份哈希校验失败，已中止写入");
        }
        exe_orig_sha = Some(sha);
    }

    // 3. Apply or revert backend 32-byte `DefaultCompressConfig` FIRST so `meta.json` records
    // the exact post-patch `language_server.exe` SHA-256 and mtime.
    let mut backend_changed: Option<(usize, CompressConfig)> = None;
    if opts.enable_lossless {
        let off = backend_offset.context("缺少后端 32 字节配置偏移")?;
        let prev = prev_backend_cfg.unwrap_or(CompressConfig::ORIGINAL);
        if prev != opts.lossless_config {
            write_backend_config(&install.server, off, opts.lossless_config)?;
            server_bytes[off..off + 32].copy_from_slice(&opts.lossless_config.to_le_bytes());
            backend_changed = Some((off, prev));
        }
    } else if let (Some(off), Some(prev)) = (backend_offset, prev_backend_cfg)
        && prev != CompressConfig::ORIGINAL
    {
        // User switched from lossless enabled -> disabled: restore stock 32 bytes cleanly.
        write_backend_config(&install.server, off, CompressConfig::ORIGINAL)?;
        server_bytes[off..off + 32].copy_from_slice(&CompressConfig::ORIGINAL.to_le_bytes());
        backend_changed = Some((off, prev));
        notices.push("已将 language_server.exe 后端压缩配置恢复为官方默认".into());
    }

    let rollback_server = |backend_changed: Option<(usize, CompressConfig)>,
                           mutations: &[prompt_rules::RuleMutation]| {
        if !mutations.is_empty() {
            let _ = prompt_rules::rollback_mutations(&install.server, mutations);
        }
        if let Some((off, prev_cfg)) = backend_changed {
            let _ = write_backend_config(&install.server, off, prev_cfg);
        }
    };

    // 3b. Rewrite (or restore) the CAPTCHA/anti-bot prompt-rule copies in the same binary. Like the
    // backend config this is an equal-length in-place edit, so `meta.json` below records the exact
    // resulting SHA-256. Each written range is verified on disk by `write_range_in_place`, and any
    // failure rolls back both Step 3 and Step 3b cleanly.
    struct Step3bOutcome {
        mutations: Vec<prompt_rules::RuleMutation>,
        applied_ids: Vec<String>,
        labels: Vec<String>,
        stats: RuleStats,
    }

    let step3b_res: Result<Step3bOutcome> = (|| {
        if opts.enable_prompt_rules {
            let outcome = prompt_rules::allow_scanned(&install.server, &scanned_rules)?;
            if !outcome.mutations.is_empty() {
                prompt_rules::apply_mutations_to_buffer(&mut server_bytes, &outcome.mutations);
                for m in &outcome.mutations {
                    if server_bytes.get(m.offset..m.offset + m.written.len())
                        != Some(m.written.as_slice())
                    {
                        let _ =
                            prompt_rules::rollback_mutations(&install.server, &outcome.mutations);
                        bail!("规则改写后内存缓冲复验失败（{} @ 0x{:x}）", m.id, m.offset);
                    }
                }
                let after = RuleStats {
                    stock: 0,
                    allowed: prompt_rules_before.stock + prompt_rules_before.allowed,
                    missing: prompt_rules_before.missing,
                    ambiguous: 0,
                };
                notices.push(format!(
                    "已改写 {} 处 CAPTCHA/反机器人规则副本（等长原地改写，文件长度不变）",
                    outcome.mutations.len()
                ));
                if !outcome.skipped.is_empty() {
                    notices.push(format!(
                        "有 {} 处规则副本在当前版本中未找到（官方可能已调整措辞），这些位置保持原样：{}",
                        outcome.skipped.len(),
                        outcome.skipped.join("、")
                    ));
                }
                Ok(Step3bOutcome {
                    mutations: outcome.mutations,
                    applied_ids: outcome.active,
                    labels: outcome.active_labels,
                    stats: after,
                })
            } else {
                if !outcome.skipped.is_empty() {
                    notices.push(format!(
                        "有 {} 处规则副本在当前版本中未找到（官方可能已调整措辞），这些位置保持原样：{}",
                        outcome.skipped.len(),
                        outcome.skipped.join("、")
                    ));
                }
                Ok(Step3bOutcome {
                    mutations: Vec::new(),
                    applied_ids: outcome.active,
                    labels: outcome.active_labels,
                    stats: prompt_rules_before,
                })
            }
        } else {
            let mutations = prompt_rules::restore_scanned(&install.server, &scanned_rules)?;
            if !mutations.is_empty() {
                prompt_rules::apply_mutations_to_buffer(&mut server_bytes, &mutations);
                for m in &mutations {
                    if server_bytes.get(m.offset..m.offset + m.written.len())
                        != Some(m.written.as_slice())
                    {
                        let _ = prompt_rules::rollback_mutations(&install.server, &mutations);
                        bail!("规则还原后内存缓冲复验失败（{} @ 0x{:x}）", m.id, m.offset);
                    }
                }
                let after = RuleStats {
                    stock: prompt_rules_before.stock + prompt_rules_before.allowed,
                    allowed: 0,
                    missing: prompt_rules_before.missing,
                    ambiguous: 0,
                };
                notices.push(format!(
                    "已将 {} 处 CAPTCHA/反机器人规则副本恢复为官方原文",
                    mutations.len()
                ));
                Ok(Step3bOutcome {
                    mutations,
                    applied_ids: Vec::new(),
                    labels: Vec::new(),
                    stats: after,
                })
            } else {
                Ok(Step3bOutcome {
                    mutations: Vec::new(),
                    applied_ids: Vec::new(),
                    labels: Vec::new(),
                    stats: prompt_rules_before,
                })
            }
        }
    })();

    let Step3bOutcome {
        mutations: prompt_rule_mutations,
        applied_ids: prompt_rules_applied,
        labels: prompt_rule_labels,
        stats: prompt_rule_stats,
    } = match step3b_res {
        Ok(v) => v,
        Err(e) => {
            rollback_server(backend_changed, &[]);
            return Err(e);
        }
    };

    // Every in-place edit to `language_server.exe` was fsync'd, read back, and mirrored into
    // `server_bytes`, so we can compute the post-patch SHA-256 directly in memory (zero re-read).
    let post_server_sha = if backend_changed.is_none() && prompt_rule_mutations.is_empty() {
        current_server_sha.clone()
    } else {
        sha256_bytes(&server_bytes)
    };
    let (server_size, server_mtime_ms) = match file_mtime_ms(&install.server) {
        Ok(v) => v,
        Err(e) => {
            rollback_server(backend_changed, &prompt_rule_mutations);
            return Err(e);
        }
    };

    // 4. Stage patched `app.asar`, optional `Antigravity.exe`, and `resources/yexi-antigravity-toolbox`.
    // When neither zh nor lossless is enabled (`!need_asar_patch`), avoid repacking `app.asar` or
    // touching `Antigravity.exe` on a stock install; if switching away from a prior zh/lossless
    // patch, restore `app.asar` (and `Antigravity.exe` if previously patched) cleanly from backup.
    let pid = std::process::id();
    let stage_asar = install.asar.with_extension(format!("asar.stage-{pid}"));
    let stage_exe = install.executable.with_extension(format!("exe.stage-{pid}"));
    let stage_web = install
        .root
        .join("resources")
        .join(format!(".yexi-toolbox-stage-{pid}"));

    let cleanup_stages = || {
        let _ = fs::remove_file(&stage_asar);
        let _ = fs::remove_file(&stage_exe);
        let _ = fs::remove_dir_all(&stage_web);
    };

    let apply_res: Result<(String, String, Option<String>)> = (|| {
        let (new_header_hash, asar_patched_sha, exe_patched_sha, write_asar, write_exe, restore_exe_sha) =
            if need_asar_patch {
                let new_header_hash = asar.write_patched(&stage_asar, &replacements)?;
                let verify_asar = AsarArchive::open(&stage_asar)?;
                if verify_asar.header_hash() != new_header_hash {
                    bail!("新生成的 app.asar 头部哈希复验不一致");
                }
                for (rel, expected) in &replacements {
                    if verify_asar.read_bytes(rel)? != expected.as_slice() {
                        bail!("新生成的 app.asar 文件内容校验失败：{rel}");
                    }
                }
                let asar_patched_sha = sha256_file(&stage_asar)?;

                let exe_patched_sha = if need_exe_patch {
                    patch_executable_hash(
                        &orig_exe_path,
                        &stage_exe,
                        asar.header_hash(),
                        &new_header_hash,
                    )?;
                    Some(sha256_file(&stage_exe)?)
                } else {
                    None
                };
                (
                    new_header_hash,
                    asar_patched_sha,
                    exe_patched_sha,
                    true,
                    need_exe_patch,
                    None,
                )
            } else {
                let cur_asar_sha = sha256_file(&install.asar)?;
                let need_restore_asar = cur_asar_sha != asar_orig_sha;
                if need_restore_asar {
                    fs::copy(&orig_asar_path, &stage_asar)?;
                }
                let restore_exe_sha = if prev_exe_patched {
                    let orig_sha = sha256_file(&orig_exe_path)?;
                    fs::copy(&orig_exe_path, &stage_exe)?;
                    Some(orig_sha)
                } else {
                    None
                };
                (
                    asar.header_hash().to_string(),
                    asar_orig_sha.clone(),
                    None,
                    need_restore_asar,
                    prev_exe_patched,
                    restore_exe_sha,
                )
            };

        let override_root = install.override_root();
        let override_web_dir = install.override_web_dir();
        let override_meta_path = install.override_meta_path();
        let old_override = install
            .root
            .join("resources")
            .join(format!(".yexi-toolbox-old-{pid}"));
        let had_override = override_root.exists();

        // Incremental fast path: when re-applying/switching modes on the exact same embedded web
        // bundle ZIP, reuse the 546+ unchanged static assets in `override_web_dir` and swap only
        // the overridden files (`main.js`, `index.html`) + `meta.json` atomically.
        let mut incremental_web = false;
        if let Some(bundle) = &web_bundle_opt {
            let zip_sha = bundle.zip_sha256();
            let meta = WebBundleMeta {
                tool_version: env!("CARGO_PKG_VERSION").into(),
                app_version: install.version.clone(),
                dict_version: dict.target_version.clone(),
                zh_enabled: opts.enable_zh,
                lossless_enabled: opts.enable_lossless,
                server_sha256: post_server_sha.clone(),
                server_size,
                server_mtime_ms,
                main_js_sha256: web_main_sha.clone().unwrap_or_default(),
                bundle_zip_sha256: Some(zip_sha.clone()),
            };
            let meta_json = serde_json::to_string_pretty(&meta)?;

            let can_reuse_static = had_override
                && override_meta_path.is_file()
                && fs::read_to_string(&override_meta_path)
                    .ok()
                    .and_then(|s| serde_json::from_str::<WebBundleMeta>(&s).ok())
                    .is_some_and(|m| m.bundle_zip_sha256.as_deref() == Some(zip_sha.as_str()))
                && web_overrides
                    .keys()
                    .all(|k| override_web_dir.join(k).is_file());

            if can_reuse_static {
                incremental_web = true;
                fs::create_dir_all(stage_web.join("web"))?;
                for (rel, bytes) in &web_overrides {
                    let dst = stage_web.join("web").join(rel);
                    if let Some(p) = dst.parent() {
                        fs::create_dir_all(p)?;
                    }
                    fs::write(&dst, bytes)?;
                }
                fs::write(stage_web.join("meta.json"), &meta_json)?;
            } else {
                let web_sub = stage_web.join("web");
                bundle.write_expanded_dir(&web_sub, &web_overrides)?;
                fs::write(stage_web.join("meta.json"), &meta_json)?;
            }
        }

        if incremental_web {
            let _ = fs::remove_dir_all(&old_override);
            fs::create_dir_all(old_override.join("web"))?;
            let mut moved_files: Vec<(PathBuf, PathBuf)> = Vec::new();

            let commit_res: Result<()> = (|| {
                for rel in web_overrides.keys() {
                    let live = override_web_dir.join(rel);
                    let bak = old_override.join("web").join(rel);
                    if let Some(p) = bak.parent() {
                        fs::create_dir_all(p)?;
                    }
                    fs::rename(&live, &bak)?;
                    moved_files.push((live.clone(), bak));
                    fs::rename(stage_web.join("web").join(rel), &live)?;
                }
                let bak_meta = old_override.join("meta.json");
                fs::rename(&override_meta_path, &bak_meta)?;
                moved_files.push((override_meta_path.clone(), bak_meta));
                fs::rename(stage_web.join("meta.json"), &override_meta_path)?;

                if write_asar {
                    replace_file(&stage_asar, &install.asar)?;
                    if sha256_file(&install.asar)? != asar_patched_sha {
                        bail!("写入后 app.asar 校验失败");
                    }
                }
                if write_exe {
                    replace_file(&stage_exe, &install.executable)?;
                    if let Some(exp_exe) = exe_patched_sha.as_ref().or(restore_exe_sha.as_ref())
                        && sha256_file(&install.executable)? != *exp_exe
                    {
                        bail!("写入后 Antigravity.exe 校验失败");
                    }
                }
                Ok(())
            })();

            if let Err(err) = commit_res {
                if write_asar {
                    let _ = fs::copy(&bak_asar, &install.asar);
                }
                if write_exe && bak_exe.is_file() {
                    let _ = fs::copy(&bak_exe, &install.executable);
                }
                for (live, bak) in moved_files.into_iter().rev() {
                    let _ = fs::remove_file(&live);
                    let _ = fs::rename(&bak, &live);
                }
                let _ = fs::remove_dir_all(&old_override);
                return Err(err).context("写入失败，已自动回滚到原版文件");
            }
            let _ = fs::remove_dir_all(&old_override);
        } else {
            if had_override {
                let _ = fs::remove_dir_all(&old_override);
                fs::rename(&override_root, &old_override)?;
            }

            let commit_res: Result<()> = (|| {
                if web_bundle_opt.is_some() {
                    fs::rename(&stage_web, &override_root)?;
                }
                if write_asar {
                    replace_file(&stage_asar, &install.asar)?;
                    if sha256_file(&install.asar)? != asar_patched_sha {
                        bail!("写入后 app.asar 校验失败");
                    }
                }
                if write_exe {
                    replace_file(&stage_exe, &install.executable)?;
                    if let Some(exp_exe) = exe_patched_sha.as_ref().or(restore_exe_sha.as_ref())
                        && sha256_file(&install.executable)? != *exp_exe
                    {
                        bail!("写入后 Antigravity.exe 校验失败");
                    }
                }
                Ok(())
            })();

            if let Err(err) = commit_res {
                if write_asar {
                    let _ = fs::copy(&bak_asar, &install.asar);
                }
                if write_exe && bak_exe.is_file() {
                    let _ = fs::copy(&bak_exe, &install.executable);
                }
                let _ = fs::remove_dir_all(&override_root);
                if had_override && old_override.exists() {
                    let _ = fs::rename(&old_override, &override_root);
                }
                return Err(err).context("写入失败，已自动回滚到原版文件");
            }

            if old_override.exists() {
                let _ = fs::remove_dir_all(&old_override);
            }
        }
        // Remove obsolete `resources/antigravity-zh` directory from older tool versions if present.
        let legacy_override = install.legacy_override_root();
        if legacy_override.exists() {
            let _ = fs::remove_dir_all(&legacy_override);
        }
        Ok((new_header_hash, asar_patched_sha, exe_patched_sha))
    })();

    let (new_header_hash, asar_patched_sha, exe_patched_sha) = match apply_res {
        Ok(v) => v,
        Err(e) => {
            rollback_server(backend_changed, &prompt_rule_mutations);
            cleanup_stages();
            return Err(e);
        }
    };
    cleanup_stages();

    let receipt = PatchReceipt {
        tool_version: env!("CARGO_PKG_VERSION").into(),
        root: install.root.to_string_lossy().to_string(),
        app_version: install.version.clone(),
        dict_version: dict.target_version.clone(),
        applied_at: unix_timestamp_secs(),
        restored: false,
        zh_enabled: opts.enable_zh,
        lossless_enabled: opts.enable_lossless,
        lossless_config: opts.enable_lossless.then_some(opts.lossless_config),
        lossless_file_sites: lossless_ui.file_sites,
        lossless_data_url_sites: lossless_ui.data_url_sites,
        prompt_rules_enabled: opts.enable_prompt_rules && !prompt_rules_applied.is_empty(),
        prompt_rules_applied,
        server_cfg_offset: opts.enable_lossless.then_some(backend_offset).flatten(),
        server_original_sha256: Some(server_orig_sha),
        asar_original_sha256: asar_orig_sha,
        asar_patched_sha256: asar_patched_sha,
        asar_original_header_sha256: asar.header_hash().to_string(),
        asar_patched_header_sha256: new_header_hash,
        exe_patched: need_exe_patch,
        exe_original_sha256: exe_orig_sha,
        exe_patched_sha256: exe_patched_sha,
        server_sha256: post_server_sha,
        web_main_sha256: web_main_sha,
        desktop_translated,
        web_translated,
        web_untranslated,
        desktop_untranslated,
        i18n_patched: i18n_catalog.patched_gaps,
    };
    fs::write(
        backup_dir.join("receipt.json"),
        serde_json::to_string_pretty(&receipt)?,
    )?;

    Ok(ApplySummary {
        app_version: install.version.clone(),
        zh_enabled: opts.enable_zh,
        lossless_enabled: opts.enable_lossless,
        desktop_files_changed,
        desktop_translated,
        desktop_untranslated,
        web_translated,
        web_untranslated,
        i18n_catalog,
        dynamic_zh,
        lossless_ui,
        lossless_backend_offset: opts.enable_lossless.then_some(backend_offset).flatten(),
        lossless_config: opts.enable_lossless.then_some(opts.lossless_config),
        prompt_rules_enabled: opts.enable_prompt_rules,
        prompt_rule_stats,
        prompt_rule_labels,
        legacy_server_restored,
        exe_patched: need_exe_patch,
        backup_dir,
        dry_run: false,
        notices,
    })
}

pub fn restore(install: &Installation, data_root: Option<&Path>) -> Result<RestoreSummary> {
    let pids = install.running_pids();
    if !pids.is_empty() {
        bail!(
            "检测到 Antigravity 正在运行（{} 个进程），请先完全退出（含系统托盘）后再恢复",
            pids.len()
        );
    }

    let current_server_sha = sha256_file(&install.server)?;
    let legacy_srv = find_matching_legacy_lossless(install, &current_server_sha, data_root)?;
    let active = find_matching_receipt(install, data_root)?;

    let mut asar_restored = false;
    let mut exe_restored = false;
    let mut server_restored = false;
    let mut server_cfg_restored = false;
    let mut server_rules_restored = 0usize;
    let mut legacy_server_restored = false;

    if active.is_none() && legacy_srv.is_none() {
        let mut cleaned = false;
        if install.override_root().exists() {
            fs::remove_dir_all(install.override_root())?;
            cleaned = true;
        }
        if install.legacy_override_root().exists() {
            fs::remove_dir_all(install.legacy_override_root())?;
            cleaned = true;
        }
        if cleaned {
            bail!("当前安装文件已是新版原版，已仅清理残留的前端覆写目录，未覆盖新版本文件");
        }
        bail!("未找到与当前安装文件匹配的补丁备份，已停止恢复以保护原版文件");
    }

    if let Some((ref ldir, ref lrec)) = legacy_srv {
        restore_legacy_lossless_server(install, ldir, lrec)?;
        server_restored = true;
        server_cfg_restored = true;
        legacy_server_restored = true;
    }

    if let Some((dir, mut rec)) = active {
        let bak_asar = dir.join("app.asar.orig");
        if !bak_asar.is_file() || sha256_file(&bak_asar)? != rec.asar_original_sha256 {
            bail!("原版 app.asar.orig 备份缺失或哈希不匹配，无法安全恢复");
        }

        if rec.exe_patched {
            let bak_exe = dir.join("Antigravity.exe.orig");
            let Some(ref orig_exe_sha) = rec.exe_original_sha256 else {
                bail!("备份记录缺少原版 Antigravity.exe 哈希");
            };
            if !bak_exe.is_file() || sha256_file(&bak_exe)? != *orig_exe_sha {
                bail!("原版 Antigravity.exe.orig 备份缺失或哈希不匹配，无法安全恢复");
            }
            let stage_exe = install
                .executable
                .with_extension(format!("exe.restore-{}", std::process::id()));
            fs::copy(&bak_exe, &stage_exe)?;
            replace_file(&stage_exe, &install.executable)?;
            if sha256_file(&install.executable)? != *orig_exe_sha {
                bail!("恢复 Antigravity.exe 后校验失败");
            }
            exe_restored = true;
        }

        let server_was_modified = rec
            .server_original_sha256
            .as_deref()
            .is_none_or(|orig| !orig.eq_ignore_ascii_case(&current_server_sha));
        let need_server_check = server_was_modified
            || rec.lossless_enabled
            || rec.prompt_rules_enabled
            || rec.server_cfg_offset.is_some();

        if !server_restored && rec.server_sha256 == current_server_sha && need_server_check {
            // Restore by what the binary actually contains, not by the last apply's intent flags:
            // either feature may have been enabled earlier and switched off later.
            let rule_set = prompt_rules::load_rules()?;
            let fresh = fs::read(&install.server)?;
            let restored_rules = prompt_rules::restore_all(&install.server, &fresh, &rule_set)?;
            server_rules_restored = restored_rules.len();
            if let Some(off) = rec.server_cfg_offset {
                let cur_cfg = inspect_backend_bytes(&fresh, Some(off));
                if !matches!(cur_cfg, BackendStatus::Original { .. }) {
                    write_backend_config(&install.server, off, CompressConfig::ORIGINAL)?;
                    server_cfg_restored = true;
                }
            }
            if server_was_modified || server_cfg_restored || server_rules_restored > 0 {
                if let Some(ref orig_srv_sha) = rec.server_original_sha256 {
                    let actual = sha256_file(&install.server)?;
                    if actual != *orig_srv_sha {
                        bail!(
                            "恢复 language_server.exe 后哈希不一致（期望 {orig_srv_sha}，实际 {actual}）"
                        );
                    }
                }
                server_restored = true;
            }
        }

        if sha256_file(&install.asar)? != rec.asar_original_sha256 {
            let stage_asar = install
                .asar
                .with_extension(format!("asar.restore-{}", std::process::id()));
            fs::copy(&bak_asar, &stage_asar)?;
            replace_file(&stage_asar, &install.asar)?;
            if sha256_file(&install.asar)? != rec.asar_original_sha256 {
                bail!("恢复 app.asar 后校验失败");
            }
            asar_restored = true;
        }

        rec.restored = true;
        fs::write(dir.join("receipt.json"), serde_json::to_string_pretty(&rec)?)?;
    }

    if install.override_root().exists() {
        fs::remove_dir_all(install.override_root())?;
    }
    if install.legacy_override_root().exists() {
        fs::remove_dir_all(install.legacy_override_root())?;
    }

    Ok(RestoreSummary {
        app_version: install.version.clone(),
        asar_restored,
        exe_restored,
        server_restored,
        server_cfg_restored,
        server_rules_restored,
        legacy_server_restored,
    })
}

fn open_clean_web_bundle(
    install: &Installation,
    data_root: Option<&Path>,
) -> Result<EmbeddedWebBundle> {
    let srv_sha = sha256_file(&install.server)?;
    if let Some((dir, rec)) = find_matching_legacy_lossless(install, &srv_sha, data_root)? {
        let zip_path = dir.join(&rec.orig_zip_backup);
        if zip_path.is_file() {
            let bytes = fs::read(&zip_path)?;
            return EmbeddedWebBundle::from_binary(&bytes);
        }
    }
    EmbeddedWebBundle::open_from_server(&install.server)
}

fn resolve_original_asar_path(install: &Installation, data_root: Option<&Path>) -> Result<PathBuf> {
    if let Some((dir, _)) = find_matching_receipt(install, data_root)? {
        let bak = dir.join("app.asar.orig");
        if bak.is_file() {
            return Ok(bak);
        }
    }
    Ok(install.asar.clone())
}

fn is_covered(
    dict: Option<&Dictionary>,
    text: &str,
    shape: CandidateShape,
    scope: &str,
    kind: &str,
) -> bool {
    let Some(d) = dict else {
        return false;
    };
    if d.skip.contains(text) {
        return true;
    }
    match shape {
        CandidateShape::String => d.lookup_exact(text, scope, kind).is_some(),
        CandidateShape::Template => d.lookup_template(text, scope, kind).is_some(),
    }
}

fn shape_str(shape: CandidateShape) -> &'static str {
    match shape {
        CandidateShape::String => "string",
        CandidateShape::Template => "template",
    }
}
