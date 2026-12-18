use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use serde_json::json;
use zip::write::SimpleFileOptions;

use yexi_antigravity_toolbox::asar::AsarArchive;
use yexi_antigravity_toolbox::dict::Dictionary;
use yexi_antigravity_toolbox::integrity::inspect_executable;
use yexi_antigravity_toolbox::locate::Installation;
use yexi_antigravity_toolbox::lossless::{
    BackendStatus, CompressConfig, UI_MARKER, inspect_backend_bytes,
};
use yexi_antigravity_toolbox::ls_hook::HOOK_MODULE_PATH;
use yexi_antigravity_toolbox::patcher::{self, ApplyOptions, InstallState};
use yexi_antigravity_toolbox::util::sha256_bytes;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "yexi-tb-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn build_asar_bytes(entries: &[(&str, &[u8])]) -> (Vec<u8>, String) {
    let mut root = json!({ "files": {} });
    let mut body = Vec::new();
    for (rel, data) in entries {
        let parts: Vec<&str> = rel.split('/').collect();
        let mut cur = &mut root;
        for dir in &parts[..parts.len() - 1] {
            let files = cur["files"].as_object_mut().unwrap();
            cur = files
                .entry((*dir).to_string())
                .or_insert_with(|| json!({ "files": {} }));
        }
        let off = body.len();
        body.extend_from_slice(data);
        let h = sha256_bytes(data);
        cur["files"].as_object_mut().unwrap().insert(
            parts[parts.len() - 1].to_string(),
            json!({
                "size": data.len(),
                "offset": off.to_string(),
                "integrity": {
                    "algorithm": "SHA256",
                    "hash": h,
                    "blockSize": 4194304,
                    "blocks": [h],
                }
            }),
        );
    }
    let header_json = serde_json::to_string(&root).unwrap();
    let hb = header_json.as_bytes();
    let header_hash = sha256_bytes(hb);
    let aligned = (hb.len() + 3) & !3;

    let mut out = Vec::new();
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&((8 + aligned) as u32).to_le_bytes());
    out.extend_from_slice(&((4 + aligned) as u32).to_le_bytes());
    out.extend_from_slice(&(hb.len() as u32).to_le_bytes());
    out.extend_from_slice(hb);
    out.resize(16 + aligned, 0);
    out.extend_from_slice(&body);
    (out, header_hash)
}

fn build_zip_bytes(main_js: &str) -> Vec<u8> {
    let mut zip_buf = Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut zip_buf);
        w.start_file("index.html", SimpleFileOptions::default())
            .unwrap();
        w.write_all(
            b"<!doctype html><html lang=\"en\"><body><script src=\"/main.js\"></script></body></html>",
        )
        .unwrap();
        w.start_file("main.js", SimpleFileOptions::default())
            .unwrap();
        w.write_all(main_js.as_bytes()).unwrap();
        w.start_file("asset.txt", SimpleFileOptions::default())
            .unwrap();
        w.write_all(b"keep-me").unwrap();
        w.finish().unwrap();
    }
    zip_buf.into_inner()
}

fn build_fake_server_exe(main_js: &str) -> (Vec<u8>, usize, usize, usize, Vec<u8>) {
    let mut bin = b"FAKE_GO_BINARY_WITH_--web_bundle_path_FLAG_".to_vec();
    let cfg_offset = bin.len();
    bin.extend_from_slice(&CompressConfig::ORIGINAL.to_le_bytes());
    bin.extend_from_slice(b"_PADDING_");
    // The five stock prompt-rule copies, laid out the way the real binary has them: two template
    // bodies (one raw, one with `\"` escapes), a browser sub-agent fragment, a browser rule and a
    // desktop-policy sentence.
    let rules = yexi_antigravity_toolbox::prompt_rules::load_rules().unwrap();
    for (i, rule) in rules.rules.iter().enumerate() {
        bin.extend_from_slice(format!("_PROMPT_TPL_{i}_").as_bytes());
        bin.extend_from_slice(rule.find.as_bytes());
        bin.extend_from_slice(b"__END__");
    }
    let zip_bytes = build_zip_bytes(main_js);
    let zip_start = bin.len();
    bin.extend_from_slice(&zip_bytes);
    let zip_end = bin.len();
    bin.extend_from_slice(b"_TAIL");
    (bin, cfg_offset, zip_start, zip_end, zip_bytes)
}

fn build_fake_antigravity_exe(header_hash: &str, fuse_enforced: bool) -> Vec<u8> {
    let mut exe = b"MZ_FAKE_ELECTRON_".to_vec();
    exe.extend_from_slice(b"dL7pKGdnNz796PbbjQWNKmHXBZaB9tsX");
    exe.push(1);
    exe.push(9);
    exe.extend_from_slice(if fuse_enforced {
        b"101110011"
    } else {
        b"101100011"
    });
    exe.extend_from_slice(br#"___[{"file":"resources\\app.asar","alg":"SHA256","value":""#);
    exe.extend_from_slice(header_hash.as_bytes());
    exe.extend_from_slice(br#""}]___"#);
    exe
}

struct FixtureMeta {
    orig_asar: Vec<u8>,
    orig_exe: Vec<u8>,
    orig_srv: Vec<u8>,
    cfg_offset: usize,
    zip_start: usize,
    zip_end: usize,
    orig_zip: Vec<u8>,
}

fn create_fixture(root: &Path, fuse_enforced: bool) -> FixtureMeta {
    let mut main_js = String::new();
    for _ in 0..10 {
        main_js.push_str(r#"F.createElement("div",null,"x");"#);
    }
    main_js.push_str(
        r#"
function App({ placeholder = "Search items..." }) {
  const heading = ok ? `Found ${n} items in ${name}` : "No items";
  return F.createElement("section", { "aria-label": "Main panel" },
    F.createElement("h1", null, heading),
    F.createElement("span", { className: "material-symbols-outlined" }, "settings"),
    F.createElement("button", { title: "Close tab" }, "Close"),
    F.createElement("input", { placeholder })
  );
}
async function pasteImg(file, dataUrl) {
  const full = await oEb(file, 1048576, 1024);
  const thumb = await oEb(file, 10240, 320);
  const fullUrl = await iQ(dataUrl, "image/png", 1048576, 1024);
  const thumbUrl = await iQ(dataUrl, "image/png", 10240, 320);
  return { full, thumb, fullUrl, thumbUrl };
}
const check = state === "Close";
"#,
    );

    let menu_js = r#"
"use strict";
const { Menu } = require("electron");
Menu.buildFromTemplate([{ label: "File", submenu: [{ label: "Quit" }] }]);
"#;
    let ls_js = r#"
"use strict";
exports.LS_BINARY = "language_server.exe";
function start({ wsl }) {
  const args = [...(0, d.baseLsArgs)({ ideVersion: "2.38.0" }), "--enable_sidecars"];
  return args;
}
"#;
    let pkg_json = br#"{"name":"antigravity","version":"2.38.0"}"#;

    let (orig_asar, header_hash) = build_asar_bytes(&[
        ("package.json", pkg_json),
        ("dist/menu.js", menu_js.as_bytes()),
        ("dist/languageServer.js", ls_js.as_bytes()),
    ]);
    let orig_exe = build_fake_antigravity_exe(&header_hash, fuse_enforced);
    let (orig_srv, cfg_offset, zip_start, zip_end, orig_zip) = build_fake_server_exe(&main_js);

    fs::create_dir_all(root.join("resources").join("bin")).unwrap();
    fs::write(root.join("version"), "44.9.1").unwrap();
    fs::write(root.join("Antigravity.exe"), &orig_exe).unwrap();
    fs::write(root.join("resources").join("app.asar"), &orig_asar).unwrap();
    File::create(root.join("resources").join("bin").join("language_server.exe"))
        .unwrap()
        .write_all(&orig_srv)
        .unwrap();

    FixtureMeta {
        orig_asar,
        orig_exe,
        orig_srv,
        cfg_offset,
        zip_start,
        zip_end,
        orig_zip,
    }
}

fn sample_dict(close_label: &str) -> Dictionary {
    let mut d = Dictionary {
        target_version: "2.38.0".into(),
        ..Default::default()
    };
    d.exact.insert("File".into(), "文件".into());
    d.exact.insert("Quit".into(), "退出".into());
    d.exact.insert("Close".into(), close_label.into());
    d.exact.insert("Close tab".into(), "关闭标签页".into());
    d.exact.insert("Main panel".into(), "主面板".into());
    d.exact.insert("No items".into(), "暂无项目".into());
    d.exact.insert("Search items...".into(), "搜索项目...".into());
    d.exact.insert("settings".into(), "设置".into());
    d.templates.insert(
        "Found {{0}} items in {{1}}".into(),
        "在 {{1}} 中找到 {{0}} 项".into(),
    );
    d
}

#[test]
fn combined_apply_mode_switching_and_byte_identical_restore() {
    let tmp = TempDir::new("combined");
    let app_dir = tmp.path().join("app");
    let data_dir = tmp.path().join("data");
    let fx = create_fixture(&app_dir, false);

    let install = Installation::from_root(&app_dir).unwrap();
    assert_eq!(install.version, "2.38.0");

    // 1. Apply BOTH zh + lossless (default 20 MiB)
    let sum = patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions::default(),
    )
    .unwrap();
    assert!(!sum.exe_patched);
    assert_eq!(sum.desktop_translated, 2);
    assert_eq!(sum.web_translated, 6);
    assert_eq!(sum.lossless_ui.file_sites, 1);
    assert_eq!(sum.lossless_ui.data_url_sites, 1);
    assert_eq!(fs::read(&install.executable).unwrap(), fx.orig_exe);

    // Server file length must remain strictly identical; embedded ZIP stays untouched; 32B + prompt rules changed.
    let total_rules = yexi_antigravity_toolbox::prompt_rules::load_rules()
        .unwrap()
        .rules
        .len();
    let srv_after = fs::read(&install.server).unwrap();
    assert_eq!(srv_after.len(), fx.orig_srv.len());
    assert_eq!(&srv_after[fx.zip_start..fx.zip_end], fx.orig_zip.as_slice());
    assert_eq!(rule_states(&srv_after), (0, total_rules, 0));
    assert_eq!(
        inspect_backend_bytes(&srv_after, Some(fx.cfg_offset)),
        BackendStatus::Patched {
            offset: fx.cfg_offset,
            config: CompressConfig::DEFAULT_LOSSLESS
        }
    );

    // meta.json MUST match post-patch server SHA-256 (32B + prompt rules, zero conflict!).
    let meta: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(install.override_meta_path()).unwrap()).unwrap();
    assert_eq!(
        meta["server_sha256"].as_str(),
        Some(sha256_bytes(&srv_after).as_str())
    );
    assert_eq!(meta["server_size"].as_u64(), Some(srv_after.len() as u64));

    let patched_asar = AsarArchive::open(&install.asar).unwrap();
    assert!(patched_asar.contains_packed(HOOK_MODULE_PATH));
    assert!(
        patched_asar
            .read_text("dist/menu.js")
            .unwrap()
            .contains(r#"label: "文件""#)
    );

    let patched_main = fs::read_to_string(install.override_web_dir().join("main.js")).unwrap();
    assert!(patched_main.contains("`在 ${name} 中找到 ${n} 项`"));
    assert!(patched_main.contains(r#""aria-label": "主面板""#));
    assert!(patched_main.contains(r#"placeholder = "搜索项目...""#));
    assert!(patched_main.contains(r#""material-symbols-outlined" }, "settings""#));
    assert!(patched_main.contains(r#"state === "Close""#));
    assert!(patched_main.contains(UI_MARKER));
    assert!(patched_main.contains("oEb(file, 10240, 320)"));
    assert!(patched_main.contains(r#"iQ(dataUrl, "image/png", 10240, 320)"#));

    // 2. Tune lossless preset to 50 MiB probe idempotently
    let probe_cfg = CompressConfig::from_mb(50, 100_000, 100, 0).unwrap();
    patcher::apply(
        &install,
        &sample_dict("关掉"),
        Some(&data_dir),
        ApplyOptions {
            enable_zh: true,
            enable_lossless: true,
            lossless_config: probe_cfg,
            ..Default::default()
        },
    )
    .unwrap();
    let srv_probe = fs::read(&install.server).unwrap();
    assert_eq!(
        inspect_backend_bytes(&srv_probe, Some(fx.cfg_offset)),
        BackendStatus::Patched {
            offset: fx.cfg_offset,
            config: probe_cfg
        }
    );
    assert!(
        fs::read_to_string(install.override_web_dir().join("main.js"))
            .unwrap()
            .contains(r#""关掉""#)
    );

    // 3. Switch to zh-only -> MUST restore backend 32 bytes back to stock!
    patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions {
            enable_zh: true,
            enable_lossless: false,
            ..Default::default()
        },
    )
    .unwrap();
    // Backend 32 bytes are back to stock, while the (default-on) prompt-rule copies stay allowed.
    let srv_zh_only = fs::read(&install.server).unwrap();
    assert_eq!(
        inspect_backend_bytes(&srv_zh_only, Some(fx.cfg_offset)),
        BackendStatus::Original {
            offset: fx.cfg_offset
        }
    );
    assert_ne!(srv_zh_only, fx.orig_srv);
    assert!(
        !fs::read_to_string(install.override_web_dir().join("main.js"))
            .unwrap()
            .contains(UI_MARKER)
    );

    // 3b. Switching to zh-only with prompt rules disabled restores language_server.exe byte-for-byte.
    patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions {
            enable_zh: true,
            enable_lossless: false,
            enable_prompt_rules: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(fs::read(&install.server).unwrap(), fx.orig_srv);

    // 4. Switch to lossless + prompt rules (no zh) -> keeps English UI & `lang="en"`
    patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions {
            enable_zh: false,
            enable_lossless: true,
            ..Default::default()
        },
    )
    .unwrap();
    let html_en = fs::read_to_string(install.override_web_dir().join("index.html")).unwrap();
    assert!(html_en.contains(r#"lang="en""#));
    assert!(html_en.contains("/main.js?v="));
    assert!(
        AsarArchive::open(&install.asar)
            .unwrap()
            .read_text("dist/menu.js")
            .unwrap()
            .contains(r#"label: "File""#)
    );
    assert!(
        fs::read_to_string(install.override_web_dir().join("main.js"))
            .unwrap()
            .contains(UI_MARKER)
    );

    // 5. Full restore -> byte-identical asar, server, exe & clean override dir
    let r = patcher::restore(&install, Some(&data_dir)).unwrap();
    assert!(r.asar_restored);
    assert!(r.server_restored);
    assert!(r.server_cfg_restored);
    assert_eq!(r.server_rules_restored, total_rules);
    assert!(!r.exe_restored);
    assert_eq!(fs::read(&install.asar).unwrap(), fx.orig_asar);
    assert_eq!(fs::read(&install.server).unwrap(), fx.orig_srv);
    assert_eq!(fs::read(&install.executable).unwrap(), fx.orig_exe);
    assert!(!install.override_root().exists());
    assert_eq!(
        patcher::status(&install, Some(&data_dir)).unwrap().state,
        InstallState::Stock
    );

    // 6. Pure zh-only apply + restore does NOT claim language_server.exe was restored.
    patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions {
            enable_zh: true,
            enable_lossless: false,
            enable_prompt_rules: false,
            ..Default::default()
        },
    )
    .unwrap();
    let r_zh = patcher::restore(&install, Some(&data_dir)).unwrap();
    assert!(r_zh.asar_restored);
    assert!(!r_zh.server_restored);
    assert!(!r_zh.server_cfg_restored);
    assert_eq!(r_zh.server_rules_restored, 0);
}

#[test]
fn updates_and_restores_exe_hash_when_fuse_enabled() {
    let tmp = TempDir::new("fuse-on");
    let app_dir = tmp.path().join("app");
    let data_dir = tmp.path().join("data");
    let fx = create_fixture(&app_dir, true);

    let install = Installation::from_root(&app_dir).unwrap();
    let sum = patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions::default(),
    )
    .unwrap();
    assert!(sum.exe_patched);

    let new_asar = AsarArchive::open(&install.asar).unwrap();
    let exe_info = inspect_executable(&install.executable).unwrap();
    assert_eq!(
        exe_info.embedded_hash.as_deref(),
        Some(new_asar.header_hash())
    );
    assert_eq!(fs::read(&install.executable).unwrap().len(), fx.orig_exe.len());

    patcher::restore(&install, Some(&data_dir)).unwrap();
    assert_eq!(fs::read(&install.asar).unwrap(), fx.orig_asar);
    assert_eq!(fs::read(&install.server).unwrap(), fx.orig_srv);
    assert_eq!(fs::read(&install.executable).unwrap(), fx.orig_exe);
}

#[test]
fn migrates_and_restores_legacy_lossless_paste_backup() {
    let tmp = TempDir::new("legacy-ll");
    let app_dir = tmp.path().join("app");
    let data_dir = tmp.path().join("data");
    let fx = create_fixture(&app_dir, false);
    let orig_srv_sha = sha256_bytes(&fx.orig_srv);

    // Simulate legacy `antigravity-lossless-paste` modifying 32B + equal-length embedded ZIP bytes.
    let mut legacy_srv = fx.orig_srv.clone();
    legacy_srv[fx.cfg_offset..fx.cfg_offset + 32]
        .copy_from_slice(&CompressConfig::DEFAULT_LOSSLESS.to_le_bytes());
    let last_zip_byte = fx.zip_end - 1;
    legacy_srv[last_zip_byte] ^= 0x01; // altered trailing byte representing modified equal-length ZIP
    fs::write(app_dir.join("resources").join("bin").join("language_server.exe"), &legacy_srv).unwrap();
    let legacy_sha = sha256_bytes(&legacy_srv);

    // Place migrated backup under `<data_dir>/legacy-lossless/`
    let leg_dir = data_dir.join("legacy-lossless");
    fs::create_dir_all(&leg_dir).unwrap();
    fs::write(leg_dir.join("orig_ui_test.zip"), &fx.orig_zip).unwrap();
    let srv_path = fs::canonicalize(app_dir.join("resources").join("bin").join("language_server.exe"))
        .unwrap();
    let srv_key = srv_path
        .to_string_lossy()
        .strip_prefix(r"\\?\")
        .unwrap_or(&srv_path.to_string_lossy())
        .to_string();
    fs::write(
        leg_dir.join("patch-state.json"),
        serde_json::to_string_pretty(&json!({
            srv_key: {
                "cfg_offset": fx.cfg_offset,
                "zip_start": fx.zip_start,
                "zip_end": fx.zip_end,
                "orig_sha256": orig_srv_sha,
                "patched_sha256": legacy_sha,
                "orig_zip_backup": "orig_ui_test.zip"
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let install = Installation::from_root(&app_dir).unwrap();
    let st = patcher::status(&install, Some(&data_dir)).unwrap();
    assert!(st.legacy_lossless_detected);
    assert!(st.can_restore);

    // Apply automatically restores original embedded ZIP first, then patches cleanly.
    let sum = patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions::default(),
    )
    .unwrap();
    assert!(sum.legacy_server_restored);
    let after_apply = fs::read(&install.server).unwrap();
    assert_eq!(&after_apply[fx.zip_start..fx.zip_end], fx.orig_zip.as_slice());

    // Restore returns exact original stock language_server.exe byte-for-byte!
    patcher::restore(&install, Some(&data_dir)).unwrap();
    assert_eq!(fs::read(&install.server).unwrap(), fx.orig_srv);
    assert_eq!(fs::read(&install.asar).unwrap(), fx.orig_asar);
}

#[test]
fn refuses_to_restore_over_official_update() {
    let tmp = TempDir::new("official-update");
    let app_dir = tmp.path().join("app");
    let data_dir = tmp.path().join("data");
    create_fixture(&app_dir, false);

    let install = Installation::from_root(&app_dir).unwrap();
    patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions::default(),
    )
    .unwrap();

    let (newer_asar, _) = build_asar_bytes(&[(
        "package.json",
        br#"{"name":"antigravity","version":"2.39.0"}"#,
    )]);
    fs::write(&install.asar, &newer_asar).unwrap();

    let st = patcher::status(&install, Some(&data_dir)).unwrap();
    assert_eq!(st.state, InstallState::UpdatedAfterPatch);
    assert!(!st.can_restore);

    let err = patcher::restore(&install, Some(&data_dir)).unwrap_err();
    assert!(err.to_string().contains("新版原版"));
    assert_eq!(fs::read(&install.asar).unwrap(), newer_asar);
    assert!(!install.override_root().exists());
}

fn rule_states(data: &[u8]) -> (usize, usize, usize) {
    let rules = yexi_antigravity_toolbox::prompt_rules::load_rules().unwrap();
    let s = yexi_antigravity_toolbox::prompt_rules::inspect(data, &rules).1;
    (s.stock, s.allowed, s.missing)
}

#[test]
fn prompt_rules_toggle_is_equal_length_and_restores_byte_identical() {
    use yexi_antigravity_toolbox::prompt_rules::{self, RuleState, rule_state};

    let tmp = TempDir::new("prompt-rules");
    let app_dir = tmp.path().join("app");
    let data_dir = tmp.path().join("data");
    let fx = create_fixture(&app_dir, true);
    let rules = prompt_rules::load_rules().unwrap();
    let total_rules = rules.rules.len();

    let install = Installation::from_root(&app_dir).unwrap();
    assert_eq!(rule_states(&fx.orig_srv), (total_rules, 0, 0));

    // Dry-run projects all rules allowed without writing anything.
    let dry = patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions {
            enable_zh: false,
            enable_lossless: false,
            enable_prompt_rules: true,
            dry_run: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.prompt_rule_stats.allowed, total_rules);
    assert_eq!(dry.prompt_rule_labels.len(), total_rules);
    assert_eq!(fs::read(&install.server).unwrap(), fx.orig_srv);

    // Enable only the prompt-rule feature (no zh, no lossless), even with fuse enforced:
    // app.asar and Antigravity.exe must stay byte-identical and no override dir is written.
    let sum = patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions {
            enable_zh: false,
            enable_lossless: false,
            enable_prompt_rules: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(sum.prompt_rules_enabled);
    assert!(!sum.exe_patched);
    assert_eq!(sum.prompt_rule_labels.len(), total_rules);
    assert_eq!(fs::read(&install.asar).unwrap(), fx.orig_asar);
    assert_eq!(fs::read(&install.executable).unwrap(), fx.orig_exe);
    assert!(!install.override_meta_path().exists());

    let after = fs::read(&install.server).unwrap();
    assert_eq!(after.len(), fx.orig_srv.len(), "file length must not change");
    assert_eq!(rule_states(&after), (0, total_rules, 0));
    for rule in &rules.rules {
        assert_eq!(rule_state(&after, rule), RuleState::Allowed, "{}", rule.id);
    }
    let mut expected = fx.orig_srv.clone();
    for rule in &rules.rules {
        let off = find_unique(&expected, rule.find.as_bytes());
        expected[off..off + rule.find.len()].copy_from_slice(rule.replace.as_bytes());
    }
    assert_eq!(after, expected, "only the rule copies may differ from stock");

    let st = patcher::status(&install, Some(&data_dir)).unwrap();
    assert!(st.prompt_rule_stats.fully_allowed());
    assert!(!st.server_hash_mismatch);
    assert!(st.active_receipt.as_ref().unwrap().prompt_rules_enabled);
    assert_eq!(
        st.active_receipt.as_ref().unwrap().prompt_rules_applied.len(),
        total_rules
    );

    // Verify reports all rules as allowed.
    let vrep = patcher::verify(&install, &sample_dict("关闭"), Some(&data_dir)).unwrap();
    assert_eq!(vrep.prompt_rule_stats.allowed, total_rules);
    assert_eq!(vrep.prompt_rules.len(), total_rules);
    assert!(vrep.prompt_rules.iter().all(|r| r.state == RuleState::Allowed));

    // Re-applying is idempotent and emits no spurious rewrite notice.
    let idem = patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions {
            enable_zh: false,
            enable_lossless: false,
            enable_prompt_rules: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(fs::read(&install.server).unwrap(), after);
    assert!(!idem.notices.iter().any(|n| n.contains("已改写")));

    // Switch from full patched (fuse on -> exe patched) back to prompt-rules-only:
    // restores app.asar & Antigravity.exe cleanly and removes override dir.
    let full = patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions::default(),
    )
    .unwrap();
    assert!(full.exe_patched);
    assert!(install.override_meta_path().is_file());

    let back = patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions {
            enable_zh: false,
            enable_lossless: false,
            enable_prompt_rules: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!back.exe_patched);
    assert_eq!(fs::read(&install.asar).unwrap(), fx.orig_asar);
    assert_eq!(fs::read(&install.executable).unwrap(), fx.orig_exe);
    assert!(!install.override_root().exists());
    assert_eq!(fs::read(&install.server).unwrap(), after);

    // With every feature switched off, `apply` refuses and tells the user to use `restore`.
    let err = patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions {
            enable_zh: false,
            enable_lossless: false,
            enable_prompt_rules: false,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("至少需启用一项功能"), "{err}");
    assert_eq!(fs::read(&install.server).unwrap(), after, "unchanged");

    // Full restore returns the stock wording byte-for-byte without touching unmodified app.asar.
    let r = patcher::restore(&install, Some(&data_dir)).unwrap();
    assert!(!r.asar_restored);
    assert!(!r.exe_restored);
    assert!(r.server_restored);
    assert!(!r.server_cfg_restored);
    assert_eq!(r.server_rules_restored, total_rules);
    assert_eq!(fs::read(&install.server).unwrap(), fx.orig_srv);
    assert_eq!(rule_states(&fs::read(&install.server).unwrap()), (total_rules, 0, 0));

    let vrep_after = patcher::verify(&install, &sample_dict("关闭"), Some(&data_dir)).unwrap();
    assert_eq!(vrep_after.prompt_rule_stats.stock, total_rules);
    assert_eq!(vrep_after.prompt_rule_stats.allowed, 0);
}

#[test]
fn prompt_rules_refuse_to_write_when_stock_text_is_ambiguous_or_absent() {
    use yexi_antigravity_toolbox::prompt_rules::{
        self, RuleState, allow_all, restore_all, rule_state,
    };

    let rules = prompt_rules::load_rules().unwrap();
    let total_rules = rules.rules.len();
    let main = &rules.rules[0];
    let tmp = TempDir::new("prompt-rules-unsafe");

    // Ambiguous: the stock text appears twice.
    let mut dup = b"HDR".to_vec();
    dup.extend_from_slice(main.find.as_bytes());
    dup.extend_from_slice(b"MID");
    dup.extend_from_slice(main.find.as_bytes());
    assert_eq!(rule_state(&dup, main), RuleState::Ambiguous(2));
    let path = tmp.path().join("dup.bin");
    fs::write(&path, &dup).unwrap();
    let err = allow_all(&path, &dup, &rules).unwrap_err();
    assert!(err.to_string().contains("命中 2 处"), "{err}");
    assert!(restore_all(&path, &dup, &rules).is_err());
    assert_eq!(fs::read(&path).unwrap(), dup, "nothing may be written");

    // Absent: no rule text at all -> 0 mutations, all skipped, nothing written.
    let bare = b"HDR_ONLY_TAIL".to_vec();
    let path = tmp.path().join("bare.bin");
    fs::write(&path, &bare).unwrap();
    let out_bare = allow_all(&path, &bare, &rules).unwrap();
    assert!(out_bare.active.is_empty());
    assert!(out_bare.mutations.is_empty());
    assert_eq!(out_bare.skipped.len(), total_rules);
    assert_eq!(fs::read(&path).unwrap(), bare);

    // Partial: one copy present, others absent -> only the present one is rewritten.
    let mut part = b"HDR".to_vec();
    part.extend_from_slice(main.find.as_bytes());
    let path = tmp.path().join("part.bin");
    fs::write(&path, &part).unwrap();
    let out_part = allow_all(&path, &part, &rules).unwrap();
    assert_eq!(out_part.active, vec!["main".to_string()]);
    assert_eq!(out_part.mutations.len(), 1);
    assert_eq!(out_part.skipped.len(), total_rules - 1);
    let out = fs::read(&path).unwrap();
    assert_eq!(out.len(), part.len());
    assert!(
        out.windows(main.replace.len())
            .any(|w| w == main.replace.as_bytes())
    );

    // Re-running on already-rewritten partial binary writes 0 mutations.
    let out_again = allow_all(&path, &out, &rules).unwrap();
    assert_eq!(out_again.active, vec!["main".to_string()]);
    assert!(out_again.mutations.is_empty());
    assert_eq!(out_again.skipped.len(), total_rules - 1);
}

#[test]
fn prompt_rules_partial_and_all_missing_preserve_other_features_and_receipt() {
    use yexi_antigravity_toolbox::prompt_rules;

    let rules = prompt_rules::load_rules().unwrap();
    let total_rules = rules.rules.len();

    // Case 1: Only 1 rule exists (rest missing).
    let tmp1 = TempDir::new("prompt-rules-partial");
    let app1 = tmp1.path().join("app");
    let data1 = tmp1.path().join("data");
    let fx1 = create_fixture(&app1, false);
    let mut partial_srv = fx1.orig_srv.clone();
    for rule in &rules.rules[1..] {
        let off = find_unique(&partial_srv, rule.find.as_bytes());
        partial_srv[off] ^= 0x20; // drift wording on remaining copies
    }
    fs::write(app1.join("resources").join("bin").join("language_server.exe"), &partial_srv)
        .unwrap();

    let install1 = Installation::from_root(&app1).unwrap();
    let sum1 = patcher::apply(
        &install1,
        &sample_dict("关闭"),
        Some(&data1),
        ApplyOptions::default(),
    )
    .unwrap();
    assert_eq!(sum1.prompt_rule_stats.allowed, 1);
    assert_eq!(sum1.prompt_rule_stats.missing, total_rules - 1);
    assert_eq!(sum1.prompt_rule_labels, vec![rules.rules[0].label.clone()]);

    let st1 = patcher::status(&install1, Some(&data1)).unwrap();
    assert!(st1.prompt_rule_stats.any_allowed());
    assert!(!st1.prompt_rule_stats.fully_allowed());
    let rec1 = st1.active_receipt.as_ref().unwrap();
    assert!(rec1.prompt_rules_enabled);
    assert_eq!(rec1.prompt_rules_applied, vec!["main".to_string()]);

    let r1 = patcher::restore(&install1, Some(&data1)).unwrap();
    assert!(r1.server_restored);
    assert!(r1.server_cfg_restored);
    assert_eq!(r1.server_rules_restored, 1);
    assert_eq!(fs::read(&install1.server).unwrap(), partial_srv);

    // Case 2: All rule copies missing (official wording drift).
    let tmp2 = TempDir::new("prompt-rules-all-missing");
    let app2 = tmp2.path().join("app");
    let data2 = tmp2.path().join("data");
    let fx2 = create_fixture(&app2, false);
    let mut drifted_srv = fx2.orig_srv.clone();
    for rule in &rules.rules {
        let off = find_unique(&drifted_srv, rule.find.as_bytes());
        drifted_srv[off] ^= 0x20;
    }
    fs::write(app2.join("resources").join("bin").join("language_server.exe"), &drifted_srv)
        .unwrap();

    let install2 = Installation::from_root(&app2).unwrap();

    // Prompt-rules-only aborts up front (both dry-run and real apply) without touching disk.
    for dry in [true, false] {
        let err = patcher::apply(
            &install2,
            &sample_dict("关闭"),
            Some(&data2),
            ApplyOptions {
                enable_zh: false,
                enable_lossless: false,
                enable_prompt_rules: true,
                dry_run: dry,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("未在 language_server.exe 中找到任何规则副本"), "{err}");
        assert_eq!(fs::read(&install2.server).unwrap(), drifted_srv);
    }

    // Combined apply skips all missing rules with notice and STILL applies zh + lossless cleanly.
    let sum2 = patcher::apply(
        &install2,
        &sample_dict("关闭"),
        Some(&data2),
        ApplyOptions::default(),
    )
    .unwrap();
    assert_eq!(sum2.prompt_rule_stats.allowed, 0);
    assert_eq!(sum2.prompt_rule_stats.missing, total_rules);
    assert!(sum2.prompt_rule_labels.is_empty());
    assert!(sum2.notices.iter().any(|n| n.contains("未找到")));

    let st2 = patcher::status(&install2, Some(&data2)).unwrap();
    let rec2 = st2.active_receipt.as_ref().unwrap();
    assert!(!rec2.prompt_rules_enabled);
    assert!(rec2.prompt_rules_applied.is_empty());
    assert!(!st2.server_hash_mismatch);
    assert_eq!(
        inspect_backend_bytes(&fs::read(&install2.server).unwrap(), Some(fx2.cfg_offset)),
        BackendStatus::Patched {
            offset: fx2.cfg_offset,
            config: CompressConfig::DEFAULT_LOSSLESS
        }
    );

    let r2 = patcher::restore(&install2, Some(&data2)).unwrap();
    assert!(r2.server_restored);
    assert!(r2.server_cfg_restored);
    assert_eq!(r2.server_rules_restored, 0);
    assert_eq!(fs::read(&install2.server).unwrap(), drifted_srv);
}

#[test]
fn incremental_web_override_reuses_static_assets_and_handles_combined_dynamic_zh() {
    let tmp = TempDir::new("incremental-web");
    let app_dir = tmp.path().join("app");
    let data_dir = tmp.path().join("data");
    create_fixture(&app_dir, false);

    let install = Installation::from_root(&app_dir).unwrap();
    patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions::default(),
    )
    .unwrap();

    // First apply writes `bundle_zip_sha256` into meta.json and unpacks `asset.txt`.
    let meta1: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(install.override_meta_path()).unwrap()).unwrap();
    let zip_sha = meta1["bundle_zip_sha256"]
        .as_str()
        .expect("bundle_zip_sha256 must be recorded")
        .to_string();
    assert_eq!(zip_sha.len(), 64);

    // Put a sentinel inside `asset.txt` so we can verify incremental re-apply does NOT delete/re-extract it.
    let asset_path = install.override_web_dir().join("asset.txt");
    assert_eq!(fs::read_to_string(&asset_path).unwrap(), "keep-me");
    fs::write(&asset_path, "sentinel-untouched").unwrap();

    // Re-apply with updated dictionary on the same embedded ZIP -> incremental fast path!
    patcher::apply(
        &install,
        &sample_dict("关掉"),
        Some(&data_dir),
        ApplyOptions::default(),
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(&asset_path).unwrap(),
        "sentinel-untouched",
        "unchanged static web assets should be reused without re-extracting"
    );
    assert!(
        fs::read_to_string(install.override_web_dir().join("main.js"))
            .unwrap()
            .contains(r#""关掉""#)
    );

    // Simulate an official update replacing the embedded ZIP -> full clean re-extract overwrites sentinel.
    let mut meta_val: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(install.override_meta_path()).unwrap()).unwrap();
    meta_val["bundle_zip_sha256"] = json!("0".repeat(64));
    fs::write(
        install.override_meta_path(),
        serde_json::to_string_pretty(&meta_val).unwrap(),
    )
    .unwrap();

    patcher::apply(
        &install,
        &sample_dict("关闭"),
        Some(&data_dir),
        ApplyOptions::default(),
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(&asset_path).unwrap(),
        "keep-me",
        "ZIP hash change must trigger full re-extract"
    );
}

#[test]
fn i18n_catalog_activates_zh_fills_gaps_and_restores_on_no_zh_switch() {
    let tmp = TempDir::new("i18n-catalog");
    let app_dir = tmp.path().join("app");
    let data_dir = tmp.path().join("data");
    create_fixture(&app_dir, false);

    // Replace server binary with one whose embedded web ZIP carries 2.41+ `i18n/*.json` catalogs
    // and the `{ enabled, appConfigLocale }` i18n bootstrap call inside `main.js`.
    let main_js = format!(
        "{}\nconst bootI18n = dRe({{enabled:MQe(),appConfigLocale:window.__APP_CONFIG__?.locale||void 0}});\nasync function paste(f,u){{return[await oEb(f,1048576,1024),await iQ(u,\"image/png\",1048576,1024)];}}\n",
        (0..10)
            .map(|_| r#"F.createElement("button",null,"Close");"#)
            .collect::<String>()
    );
    let en_json = r#"{"1":{"message":"Official OK"},"2":{"message":"Expand table"},"3":{"message":"MCP"}}"#;
    let zh_json = r#"{"1":{"message":"官方已译"},"2":{"message":"Expand table"},"3":{"message":"MCP"}}"#;

    let mut zip_buf = Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut zip_buf);
        w.start_file("index.html", SimpleFileOptions::default()).unwrap();
        w.write_all(b"<!doctype html><html lang=\"en\"><body><script src=\"/main.js?v=6fc52447\"></script></body></html>").unwrap();
        w.start_file("main.js", SimpleFileOptions::default()).unwrap();
        w.write_all(main_js.as_bytes()).unwrap();
        w.start_file("i18n/en.json", SimpleFileOptions::default()).unwrap();
        w.write_all(en_json.as_bytes()).unwrap();
        w.start_file("i18n/zh-CN.json", SimpleFileOptions::default()).unwrap();
        w.write_all(zh_json.as_bytes()).unwrap();
        w.finish().unwrap();
    }
    let mut srv = b"FAKE_GO_BINARY_WITH_--web_bundle_path_FLAG_".to_vec();
    srv.extend_from_slice(&CompressConfig::ORIGINAL.to_le_bytes());
    srv.extend_from_slice(b"_PAD_");
    srv.extend_from_slice(&zip_buf.into_inner());
    let server_path = app_dir.join("resources").join("bin").join("language_server.exe");
    fs::write(&server_path, &srv).unwrap();

    let mut dict = sample_dict("关闭");
    dict.exact.insert("Official OK".into(), "不应覆盖官方".into());
    dict.exact.insert("Expand table".into(), "展开表格".into());
    dict.skip.insert("MCP".into());

    let install = Installation::from_root(&app_dir).unwrap();

    // 1. Verify reports i18n catalog gap stats + locale activation site.
    let rep = patcher::verify(&install, &dict, Some(&data_dir)).unwrap();
    assert!(rep.i18n_catalog.present);
    assert_eq!(rep.i18n_catalog.total_keys, 3);
    assert_eq!(rep.i18n_catalog.official_translated, 1);
    assert_eq!(rep.i18n_catalog.patched_gaps, 1);
    assert_eq!(rep.i18n_catalog.skipped_known, 1);
    assert_eq!(rep.i18n_catalog.untranslated, 0);
    assert_eq!(rep.i18n_catalog.locale_hook_sites, 1);

    // 2. Apply with zh + lossless enabled.
    let sum = patcher::apply(
        &install,
        &dict,
        Some(&data_dir),
        ApplyOptions {
            enable_zh: true,
            enable_lossless: true,
            enable_prompt_rules: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(sum.i18n_catalog.patched_gaps, 1);
    assert_eq!(sum.i18n_catalog.locale_hook_sites, 1);

    let patched_main = fs::read_to_string(install.override_web_dir().join("main.js")).unwrap();
    assert!(patched_main.contains(r#"enabled:!0,appConfigLocale:"zh-CN""#));
    let patched_html = fs::read_to_string(install.override_web_dir().join("index.html")).unwrap();
    assert!(patched_html.contains("<html lang=\"zh-CN\">"));
    assert!(!patched_html.contains("6fc52447"));
    assert!(patched_html.contains("<script src=\"/main.js?v="));
    let patched_zh: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(install.override_web_dir().join("i18n").join("zh-CN.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(patched_zh["1"]["message"], "官方已译");
    assert_eq!(patched_zh["2"]["message"], "展开表格");
    assert_eq!(patched_zh["3"]["message"], "MCP");

    // 3. Switch to `--no-zh` (lossless-only) via incremental fast path -> restores stock `i18n/zh-CN.json` and `main.js` locale.
    patcher::apply(
        &install,
        &dict,
        Some(&data_dir),
        ApplyOptions {
            enable_zh: false,
            enable_lossless: true,
            enable_prompt_rules: false,
            ..Default::default()
        },
    )
    .unwrap();
    let en_main = fs::read_to_string(install.override_web_dir().join("main.js")).unwrap();
    assert!(!en_main.contains(r#"appConfigLocale:"zh-CN""#));
    let en_html = fs::read_to_string(install.override_web_dir().join("index.html")).unwrap();
    assert!(en_html.contains("<html lang=\"en\">"));
    assert!(!en_html.contains("6fc52447"));
    assert!(en_html.contains("<script src=\"/main.js?v="));
    assert_ne!(en_html, patched_html);
    let restored_zh =
        fs::read_to_string(install.override_web_dir().join("i18n").join("zh-CN.json")).unwrap();
    assert_eq!(restored_zh, zh_json);

    // 4. Full restore returns exact original server binary.
    patcher::restore(&install, Some(&data_dir)).unwrap();
    assert_eq!(fs::read(&server_path).unwrap(), srv);
}

fn find_unique(hay: &[u8], needle: &[u8]) -> usize {
    let hits: Vec<usize> = hay
        .windows(needle.len())
        .enumerate()
        .filter(|(_, w)| *w == needle)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(hits.len(), 1);
    hits[0]
}
