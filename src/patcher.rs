use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::asar::AsarArchive;
use crate::bundle::{EmbeddedWebBundle, patch_index_html, server_supports_web_bundle_flag};
use crate::dict::Dictionary;
use crate::integrity::{inspect_executable, patch_executable_hash};
use crate::js_ui::{self, CandidateShape, Scope};
use crate::locate::{Installation, default_data_root, file_mtime_ms};
use crate::ls_hook::{HOOK_MODULE_PATH, attach_to_language_server_js, hook_module_source};
use crate::util::{replace_file, sha256_bytes, sha256_file, unix_timestamp_secs};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchReceipt {
    pub tool_version: String,
    pub root: String,
    pub app_version: String,
    pub dict_version: String,
    pub applied_at: u64,
    pub restored: bool,
    pub asar_original_sha256: String,
    pub asar_patched_sha256: String,
    pub asar_original_header_sha256: String,
    pub asar_patched_header_sha256: String,
    pub exe_patched: bool,
    pub exe_original_sha256: Option<String>,
    pub exe_patched_sha256: Option<String>,
    pub server_sha256: String,
    pub web_main_sha256: Option<String>,
    pub desktop_translated: usize,
    pub web_translated: usize,
    pub web_untranslated: usize,
    pub desktop_untranslated: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct WebBundleMeta {
    pub tool_version: String,
    pub app_version: String,
    pub dict_version: String,
    pub server_sha256: String,
    pub server_size: u64,
    pub server_mtime_ms: f64,
    pub main_js_sha256: String,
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
    pub active_receipt: Option<PatchReceipt>,
    pub backup_dir: String,
}

#[derive(Debug, Clone)]
pub struct ApplySummary {
    pub app_version: String,
    pub desktop_files_changed: usize,
    pub desktop_translated: usize,
    pub desktop_untranslated: usize,
    pub web_translated: usize,
    pub web_untranslated: usize,
    pub exe_patched: bool,
    pub backup_dir: PathBuf,
    pub dry_run: bool,
    pub notices: Vec<String>,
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
    pub unused_exact: usize,
    pub unused_templates: usize,
}

pub fn backups_root(data_root: Option<&Path>) -> Result<PathBuf> {
    let base = match data_root {
        Some(p) => p.to_path_buf(),
        None => default_data_root()?,
    };
    Ok(base.join("backups"))
}

fn find_matching_receipt(
    install: &Installation,
    data_root: Option<&Path>,
) -> Result<Option<(PathBuf, PatchReceipt)>> {
    let root = backups_root(data_root)?;
    if !root.is_dir() {
        return Ok(None);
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
    receipts.sort_by_key(|a| std::cmp::Reverse(a.1.applied_at));

    for (dir, rec) in receipts {
        if !rec.restored && rec.asar_patched_sha256 == current_asar {
            return Ok(Some((dir, rec)));
        }
    }
    Ok(None)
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

pub fn status(install: &Installation, data_root: Option<&Path>) -> Result<StatusReport> {
    let active = find_matching_receipt(install, data_root)?;
    let integrity = inspect_executable(&install.executable)?;
    let running_pids = install.running_pids();
    let (state, can_restore, active_receipt) = match active {
        Some((dir, rec)) => {
            let asar_bak = dir.join("app.asar.orig");
            let exe_ok = !rec.exe_patched || dir.join("Antigravity.exe.orig").is_file();
            (InstallState::Patched, asar_bak.is_file() && exe_ok, Some(rec))
        }
        None => {
            let had_old = has_prior_active_receipt(install, data_root)?;
            let st = if had_old || install.override_root().exists() {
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
        fuse_enforced: integrity.fuse_enforced,
        can_restore,
        active_receipt,
        backup_dir: backups_root(data_root)?.to_string_lossy().to_string(),
    })
}

pub fn is_desktop_ui_script(rel: &str) -> bool {
    rel.starts_with("dist/")
        && rel.ends_with(".js")
        && !rel.ends_with(".test.js")
        && !rel.contains("/__mocks__/")
        && !rel.starts_with("dist/test/")
        && rel != HOOK_MODULE_PATH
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

    // 1. Desktop scripts inside app.asar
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

    // 2. Web bundle main.js inside language_server.exe
    let bundle = EmbeddedWebBundle::open_from_server(&install.server)?;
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
        let cands = js_ui::extract(&code, Scope::Desktop, false)?;
        for c in &cands {
            match c.shape {
                CandidateShape::String if dict.exact.contains_key(&c.text) => {
                    used_exact.insert(c.text.clone());
                }
                CandidateShape::Template if dict.templates.contains_key(&c.text) => {
                    used_templates.insert(c.text.clone());
                }
                _ => {}
            }
        }
        let (_, st) = js_ui::patch(&code, Scope::Desktop, false, dict)
            .with_context(|| format!("桌面脚本复验失败：{rel}"))?;
        desktop_candidates += st.candidates;
        desktop_translated += st.translated;
        desktop_skipped += st.skipped_known;
        desktop_untranslated += st.untranslated;
    }

    let bundle = EmbeddedWebBundle::open_from_server(&install.server)?;
    let main_js = bundle.read_text("main.js")?;
    for c in js_ui::extract(&main_js, Scope::Web, false)? {
        match c.shape {
            CandidateShape::String if dict.exact.contains_key(&c.text) => {
                used_exact.insert(c.text);
            }
            CandidateShape::Template if dict.templates.contains_key(&c.text) => {
                used_templates.insert(c.text);
            }
            _ => {}
        }
    }
    let (_, web_st) = js_ui::patch(&main_js, Scope::Web, false, dict)
        .context("前端 main.js 复验失败")?;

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
        unused_exact: dict.exact.len().saturating_sub(used_exact.len()),
        unused_templates: dict.templates.len().saturating_sub(used_templates.len()),
    })
}

pub fn apply(
    install: &Installation,
    dict: &Dictionary,
    data_root: Option<&Path>,
    dry_run: bool,
    force_exe_hash: bool,
) -> Result<ApplySummary> {
    dict.validate()?;
    if !dry_run {
        let pids = install.running_pids();
        if !pids.is_empty() {
            bail!(
                "检测到 Antigravity 正在运行（{} 个进程），请先完全退出（含系统托盘）后再汉化",
                pids.len()
            );
        }
    }

    let active = find_matching_receipt(install, data_root)?;
    let orig_asar_path = match &active {
        Some((dir, _)) => {
            let p = dir.join("app.asar.orig");
            if !p.is_file() {
                bail!("已汉化记录缺少原版 app.asar.orig 备份：{}", p.display());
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
                    "已汉化记录缺少原版 Antigravity.exe.orig 备份：{}",
                    p.display()
                );
            }
            p
        }
        _ => install.executable.clone(),
    };

    let asar_orig_sha = sha256_file(&orig_asar_path)?;
    let server_sha = sha256_file(&install.server)?;
    let (server_size, server_mtime_ms) = file_mtime_ms(&install.server)?;
    let backup_id = &sha256_bytes(format!("{}:{}", install.root.display(), asar_orig_sha).as_bytes())[..16];
    let backup_dir = match &active {
        Some((dir, _)) => dir.clone(),
        None => backups_root(data_root)?.join(backup_id),
    };

    let asar = AsarArchive::open(&orig_asar_path)?;
    let mut replacements: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut desktop_files_changed = 0usize;
    let mut desktop_translated = 0usize;
    let mut desktop_untranslated = 0usize;
    let mut notices = Vec::new();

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

    // Frontend web bundle patching
    let mut web_translated = 0usize;
    let mut web_untranslated = 0usize;
    let mut web_overrides: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut web_bundle_opt: Option<EmbeddedWebBundle> = None;
    let mut web_main_sha: Option<String> = None;

    if server_supports_web_bundle_flag(&install.server)?
        && asar.contains_packed("dist/languageServer.js")
    {
        let bundle = EmbeddedWebBundle::open_from_server(&install.server)?;
        let main_js = bundle.read_text("main.js")?;
        let (patched_main, st) = js_ui::patch(&main_js, Scope::Web, false, dict)
            .context("前端 main.js 汉化或语法校验失败")?;
        web_translated = st.translated;
        web_untranslated = st.untranslated;

        if patched_main != main_js {
            let main_bytes = patched_main.into_bytes();
            let main_hash = sha256_bytes(&main_bytes);
            let index_html = bundle.read_text("index.html")?;
            let patched_html = patch_index_html(&index_html, &main_hash);

            let ls_base = match replacements.get("dist/languageServer.js") {
                Some(b) => String::from_utf8(b.clone())?,
                None => asar.read_text("dist/languageServer.js")?,
            };
            let hooked_ls = attach_to_language_server_js(&ls_base)?;
            replacements.insert("dist/languageServer.js".into(), hooked_ls.into_bytes());
            replacements.insert(HOOK_MODULE_PATH.into(), hook_module_source().into_bytes());

            web_overrides.insert("main.js".into(), main_bytes);
            web_overrides.insert("index.html".into(), patched_html.into_bytes());
            web_main_sha = Some(main_hash);
            web_bundle_opt = Some(bundle);
        }
    } else {
        notices.push("当前版本未识别到 --web_bundle_path 原生覆写入口，前端保持原版".into());
    }

    if desktop_translated == 0 && web_translated == 0 {
        bail!("当前词库未命中任何可应用的译文，未对安装目录做任何修改");
    }

    let integrity = inspect_executable(&orig_exe_path)?;
    let need_exe_patch = integrity.fuse_enforced || force_exe_hash;

    if dry_run {
        return Ok(ApplySummary {
            app_version: install.version.clone(),
            desktop_files_changed,
            desktop_translated,
            desktop_untranslated,
            web_translated,
            web_untranslated,
            exe_patched: need_exe_patch,
            backup_dir,
            dry_run: true,
            notices,
        });
    }

    // Create backup before touching installation files.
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

    // Stage patched files inside target directory's parent so renames are atomic on the same volume.
    let pid = std::process::id();
    let stage_asar = install.asar.with_extension(format!("asar.stage-{pid}"));
    let stage_exe = install.executable.with_extension(format!("exe.stage-{pid}"));
    let stage_web = install
        .root
        .join("resources")
        .join(format!(".antigravity-zh-stage-{pid}"));

    let cleanup_stages = || {
        let _ = fs::remove_file(&stage_asar);
        let _ = fs::remove_file(&stage_exe);
        let _ = fs::remove_dir_all(&stage_web);
    };

    let apply_res: Result<(String, String, Option<String>)> = (|| {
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
            patch_executable_hash(&orig_exe_path, &stage_exe, asar.header_hash(), &new_header_hash)?;
            Some(sha256_file(&stage_exe)?)
        } else {
            None
        };

        if let Some(bundle) = &web_bundle_opt {
            let web_sub = stage_web.join("web");
            bundle.write_expanded_dir(&web_sub, &web_overrides)?;
            let meta = WebBundleMeta {
                tool_version: env!("CARGO_PKG_VERSION").into(),
                app_version: install.version.clone(),
                dict_version: dict.target_version.clone(),
                server_sha256: server_sha.clone(),
                server_size,
                server_mtime_ms,
                main_js_sha256: web_main_sha.clone().unwrap_or_default(),
            };
            fs::write(
                stage_web.join("meta.json"),
                serde_json::to_string_pretty(&meta)?,
            )?;
        }

        // Swap into place with rollback on failure.
        let override_root = install.override_root();
        let old_override = install
            .root
            .join("resources")
            .join(format!(".antigravity-zh-old-{pid}"));
        let had_override = override_root.exists();
        if had_override {
            let _ = fs::remove_dir_all(&old_override);
            fs::rename(&override_root, &old_override)?;
        }

        let commit_res: Result<()> = (|| {
            if web_bundle_opt.is_some() {
                fs::rename(&stage_web, &override_root)?;
            }
            replace_file(&stage_asar, &install.asar)?;
            if need_exe_patch {
                replace_file(&stage_exe, &install.executable)?;
            }
            if sha256_file(&install.asar)? != asar_patched_sha {
                bail!("写入后 app.asar 校验失败");
            }
            if let Some(ref exp_exe) = exe_patched_sha
                && sha256_file(&install.executable)? != *exp_exe
            {
                bail!("写入后 Antigravity.exe 校验失败");
            }
            Ok(())
        })();

        if let Err(err) = commit_res {
            let _ = fs::copy(&bak_asar, &install.asar);
            if need_exe_patch && bak_exe.is_file() {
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
        Ok((new_header_hash, asar_patched_sha, exe_patched_sha))
    })();

    let (new_header_hash, asar_patched_sha, exe_patched_sha) = match apply_res {
        Ok(v) => v,
        Err(e) => {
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
        asar_original_sha256: asar_orig_sha,
        asar_patched_sha256: asar_patched_sha,
        asar_original_header_sha256: asar.header_hash().to_string(),
        asar_patched_header_sha256: new_header_hash,
        exe_patched: need_exe_patch,
        exe_original_sha256: exe_orig_sha,
        exe_patched_sha256: exe_patched_sha,
        server_sha256: server_sha,
        web_main_sha256: web_main_sha,
        desktop_translated,
        web_translated,
        web_untranslated,
        desktop_untranslated,
    };
    fs::write(
        backup_dir.join("receipt.json"),
        serde_json::to_string_pretty(&receipt)?,
    )?;

    Ok(ApplySummary {
        app_version: install.version.clone(),
        desktop_files_changed,
        desktop_translated,
        desktop_untranslated,
        web_translated,
        web_untranslated,
        exe_patched: need_exe_patch,
        backup_dir,
        dry_run: false,
        notices,
    })
}

pub fn restore(install: &Installation, data_root: Option<&Path>) -> Result<PatchReceipt> {
    let pids = install.running_pids();
    if !pids.is_empty() {
        bail!(
            "检测到 Antigravity 正在运行（{} 个进程），请先完全退出（含系统托盘）后再恢复",
            pids.len()
        );
    }

    let Some((dir, mut rec)) = find_matching_receipt(install, data_root)? else {
        if install.override_root().exists() {
            fs::remove_dir_all(install.override_root())?;
            bail!("当前安装文件已是新版原版，已仅清理残留的中文前端目录，未覆盖新版本文件");
        }
        bail!("未找到与当前安装文件匹配的汉化备份，已停止恢复以保护原版文件");
    };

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
    }

    let stage_asar = install
        .asar
        .with_extension(format!("asar.restore-{}", std::process::id()));
    fs::copy(&bak_asar, &stage_asar)?;
    replace_file(&stage_asar, &install.asar)?;
    if sha256_file(&install.asar)? != rec.asar_original_sha256 {
        bail!("恢复 app.asar 后校验失败");
    }

    if install.override_root().exists() {
        fs::remove_dir_all(install.override_root())?;
    }

    rec.restored = true;
    fs::write(dir.join("receipt.json"), serde_json::to_string_pretty(&rec)?)?;
    Ok(rec)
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
