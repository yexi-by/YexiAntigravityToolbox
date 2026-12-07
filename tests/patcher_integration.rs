use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use serde_json::json;
use zip::write::SimpleFileOptions;

use antigravity_chinese::asar::AsarArchive;
use antigravity_chinese::dict::Dictionary;
use antigravity_chinese::integrity::inspect_executable;
use antigravity_chinese::locate::Installation;
use antigravity_chinese::ls_hook::HOOK_MODULE_PATH;
use antigravity_chinese::patcher::{self, InstallState};
use antigravity_chinese::util::sha256_bytes;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "agzh-it-{tag}-{}-{}",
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

fn build_fake_server_exe(main_js: &str) -> Vec<u8> {
    let mut bin = b"FAKE_GO_BINARY_WITH_--web_bundle_path_FLAG_".to_vec();
    let mut zip_buf = Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut zip_buf);
        w.start_file("index.html", SimpleFileOptions::default())
            .unwrap();
        w.write_all(b"<!doctype html><html lang=\"en\"><body><script src=\"/main.js\"></script></body></html>")
            .unwrap();
        w.start_file("main.js", SimpleFileOptions::default())
            .unwrap();
        w.write_all(main_js.as_bytes()).unwrap();
        w.start_file("asset.txt", SimpleFileOptions::default())
            .unwrap();
        w.write_all(b"keep-me").unwrap();
        w.finish().unwrap();
    }
    bin.extend_from_slice(&zip_buf.into_inner());
    bin.extend_from_slice(b"_TAIL");
    bin
}

fn build_fake_antigravity_exe(header_hash: &str, fuse_enforced: bool) -> Vec<u8> {
    let mut exe = b"MZ_FAKE_ELECTRON_".to_vec();
    exe.extend_from_slice(b"dL7pKGdnNz796PbbjQWNKmHXBZaB9tsX");
    exe.push(1);
    exe.push(9);
    exe.extend_from_slice(if fuse_enforced { b"101110011" } else { b"101100011" });
    exe.extend_from_slice(br#"___[{"file":"resources\\app.asar","alg":"SHA256","value":""#);
    exe.extend_from_slice(header_hash.as_bytes());
    exe.extend_from_slice(br#""}]___"#);
    exe
}

fn create_fixture(root: &Path, fuse_enforced: bool) -> (Vec<u8>, Vec<u8>) {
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

    let (asar_bytes, header_hash) = build_asar_bytes(&[
        ("package.json", pkg_json),
        ("dist/menu.js", menu_js.as_bytes()),
        ("dist/languageServer.js", ls_js.as_bytes()),
    ]);
    let exe_bytes = build_fake_antigravity_exe(&header_hash, fuse_enforced);
    let srv_bytes = build_fake_server_exe(&main_js);

    fs::create_dir_all(root.join("resources").join("bin")).unwrap();
    fs::write(root.join("version"), "44.9.1").unwrap();
    fs::write(root.join("Antigravity.exe"), &exe_bytes).unwrap();
    fs::write(root.join("resources").join("app.asar"), &asar_bytes).unwrap();
    File::create(root.join("resources").join("bin").join("language_server.exe"))
        .unwrap()
        .write_all(&srv_bytes)
        .unwrap();

    (asar_bytes, exe_bytes)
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
fn apply_reapply_and_restore_preserves_exe_when_fuse_disabled() {
    let tmp = TempDir::new("fuse-off");
    let app_dir = tmp.path().join("app");
    let data_dir = tmp.path().join("data");
    let (orig_asar, orig_exe) = create_fixture(&app_dir, false);

    let install = Installation::from_root(&app_dir).unwrap();
    assert_eq!(install.version, "2.38.0"); // must prefer package.json over Electron version file

    let st0 = patcher::status(&install, Some(&data_dir)).unwrap();
    assert_eq!(st0.state, InstallState::Stock);
    assert!(!st0.fuse_enforced);

    // Apply v1
    let sum1 = patcher::apply(&install, &sample_dict("关闭"), Some(&data_dir), false, false).unwrap();
    assert!(!sum1.exe_patched);
    assert_eq!(sum1.desktop_translated, 2);
    assert_eq!(sum1.web_translated, 6);
    assert_eq!(fs::read(&install.executable).unwrap(), orig_exe);

    let patched_asar = AsarArchive::open(&install.asar).unwrap();
    assert!(patched_asar.contains_packed(HOOK_MODULE_PATH));
    let patched_menu = patched_asar.read_text("dist/menu.js").unwrap();
    assert!(patched_menu.contains(r#"label: "文件""#));

    let patched_main = fs::read_to_string(install.override_web_dir().join("main.js")).unwrap();
    assert!(patched_main.contains("`在 ${name} 中找到 ${n} 项`"));
    assert!(patched_main.contains(r#""aria-label": "主面板""#));
    assert!(patched_main.contains(r#"placeholder = "搜索项目...""#));
    assert!(patched_main.contains(r#""material-symbols-outlined" }, "settings""#));
    assert!(patched_main.contains(r#"state === "Close""#));

    let patched_html = fs::read_to_string(install.override_web_dir().join("index.html")).unwrap();
    assert!(patched_html.contains(r#"lang="zh-CN""#));
    assert!(patched_html.contains("/main.js?v="));

    // Re-apply idempotently with updated translation (rebuilds from app.asar.orig)
    let sum2 = patcher::apply(&install, &sample_dict("关掉"), Some(&data_dir), false, false).unwrap();
    assert_eq!(sum2.web_translated, 6);
    let main2 = fs::read_to_string(install.override_web_dir().join("main.js")).unwrap();
    assert!(main2.contains(r#""关掉""#));

    let st1 = patcher::status(&install, Some(&data_dir)).unwrap();
    assert_eq!(st1.state, InstallState::Patched);
    assert!(st1.can_restore);

    // Restore -> byte-identical to original
    patcher::restore(&install, Some(&data_dir)).unwrap();
    assert_eq!(fs::read(&install.asar).unwrap(), orig_asar);
    assert_eq!(fs::read(&install.executable).unwrap(), orig_exe);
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
    let (orig_asar, orig_exe) = create_fixture(&app_dir, true);

    let install = Installation::from_root(&app_dir).unwrap();
    let sum = patcher::apply(&install, &sample_dict("关闭"), Some(&data_dir), false, false).unwrap();
    assert!(sum.exe_patched);

    let new_asar = AsarArchive::open(&install.asar).unwrap();
    let exe_info = inspect_executable(&install.executable).unwrap();
    assert_eq!(exe_info.embedded_hash.as_deref(), Some(new_asar.header_hash()));
    assert_eq!(fs::read(&install.executable).unwrap().len(), orig_exe.len());

    patcher::restore(&install, Some(&data_dir)).unwrap();
    assert_eq!(fs::read(&install.asar).unwrap(), orig_asar);
    assert_eq!(fs::read(&install.executable).unwrap(), orig_exe);
}

#[test]
fn refuses_to_restore_over_official_update() {
    let tmp = TempDir::new("official-update");
    let app_dir = tmp.path().join("app");
    let data_dir = tmp.path().join("data");
    create_fixture(&app_dir, false);

    let install = Installation::from_root(&app_dir).unwrap();
    patcher::apply(&install, &sample_dict("关闭"), Some(&data_dir), false, false).unwrap();

    // Simulate official update overwriting app.asar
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
    // Newer official app.asar MUST remain untouched; leftover override dir cleaned up.
    assert_eq!(fs::read(&install.asar).unwrap(), newer_asar);
    assert!(!install.override_root().exists());
}
