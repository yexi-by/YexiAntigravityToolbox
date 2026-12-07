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

    // Server file length must remain strictly identical; embedded ZIP stays untouched; only 32B changed.
    let srv_after = fs::read(&install.server).unwrap();
    assert_eq!(srv_after.len(), fx.orig_srv.len());
    assert_eq!(&srv_after[fx.zip_start..fx.zip_end], fx.orig_zip.as_slice());
    assert_eq!(
        inspect_backend_bytes(&srv_after, Some(fx.cfg_offset)),
        BackendStatus::Patched {
            offset: fx.cfg_offset,
            config: CompressConfig::DEFAULT_LOSSLESS
        }
    );

    // meta.json MUST match post-patch server SHA-256 (zero conflict!).
    let meta: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(install.override_meta_path()).unwrap()).unwrap();
    assert_eq!(
        meta["server_sha256"].as_str(),
        Some(sha256_bytes(&srv_after).as_str())
    );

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
    assert_eq!(fs::read(&install.server).unwrap(), fx.orig_srv);
    assert!(
        !fs::read_to_string(install.override_web_dir().join("main.js"))
            .unwrap()
            .contains(UI_MARKER)
    );

    // 4. Switch to lossless-only -> keeps English UI & `lang="en"`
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
    assert!(!r.exe_restored);
    assert_eq!(fs::read(&install.asar).unwrap(), fx.orig_asar);
    assert_eq!(fs::read(&install.server).unwrap(), fx.orig_srv);
    assert_eq!(fs::read(&install.executable).unwrap(), fx.orig_exe);
    assert!(!install.override_root().exists());
    assert_eq!(
        patcher::status(&install, Some(&data_dir)).unwrap().state,
        InstallState::Stock
    );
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
