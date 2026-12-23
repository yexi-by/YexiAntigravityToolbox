#!/usr/bin/env python3
"""编译 Antigravity 移动端简体中文 RRO APK 并打包为标准 KernelSU 模块。

流程：
1. 校验 dict/zh-CN.json 的占位符一致性（可选对照原版 base.apk 校验资源名与占位符）。
2. 生成标准 Android res/values-zh-rCN/strings.xml。
3. 使用 Android SDK 的 aapt2 编译链接、zipalign 对齐、apksigner 签名（密钥存放于 .local/）。
4. 组装并打包标准 KernelSU 模块 ZIP（system/product/overlay/YexiAntigravityZhOverlay.apk）。
5. 传入 --install 时自动推送至已连接 ADB 设备并通过 ksud 安装。
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import zipfile
from pathlib import Path

ROOT_DIR = Path(__file__).resolve().parents[1]
REPO_ROOT = ROOT_DIR.parent
DICT_PATH = ROOT_DIR / "dict" / "zh-CN.json"
RRO_DIR = ROOT_DIR / "rro"
MODULE_DIR = ROOT_DIR / "module"
DEFAULT_OUT_DIR = REPO_ROOT / ".local" / "android-rro-out"
DEFAULT_KEYSTORE = REPO_ROOT / ".local" / "android-rro-debug.keystore"
OVERLAY_APK_NAME = "YexiAntigravityZhOverlay.apk"
MODULE_ZIP_NAME = "YexiAntigravityZhRRO-ksu.zip"

FMT_RE = re.compile(r"%(?:\d+\$)?[sdfox]|%%")
UNNUMBERED_FMT_RE = re.compile(r"(?<!%)%[sdfox]")


def find_android_sdk() -> Path:
    for cand in [
        os.environ.get("ANDROID_HOME"),
        os.environ.get("ANDROID_SDK_ROOT"),
        str(Path.home() / "AppData" / "Local" / "Android" / "Sdk"),
        "C:/Android/Sdk",
    ]:
        if cand and Path(cand).is_dir():
            return Path(cand)
    raise RuntimeError("未找到 Android SDK，请设置 ANDROID_HOME 或安装 build-tools 与 platforms")


def find_sdk_tools(sdk: Path) -> tuple[Path, Path, Path, Path]:
    bt_dirs = sorted((sdk / "build-tools").iterdir(), reverse=True)
    if not bt_dirs:
        raise RuntimeError(f"Android SDK 中缺少 build-tools：{sdk}")
    bt = bt_dirs[0]
    aapt2 = bt / ("aapt2.exe" if os.name == "nt" else "aapt2")
    zipalign = bt / ("zipalign.exe" if os.name == "nt" else "zipalign")
    apksigner = bt / ("apksigner.bat" if os.name == "nt" else "apksigner")

    plat_dirs = sorted((sdk / "platforms").glob("android-*"), reverse=True)
    if not plat_dirs:
        raise RuntimeError(f"Android SDK 中缺少 platforms：{sdk}")
    android_jar = plat_dirs[0] / "android.jar"

    for tool in (aapt2, zipalign, apksigner, android_jar):
        if not tool.is_file():
            raise RuntimeError(f"缺少必要构建文件：{tool}")
    return aapt2, zipalign, apksigner, android_jar


def escape_android_xml_text(value: str) -> str:
    """按 Android aapt2 strings.xml 语法安全转义字符串内容。"""
    s = value.replace("\\", "\\\\")
    s = s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")
    s = s.replace("'", "\\'").replace('"', '\\"')
    s = s.replace("\r\n", "\n").replace("\n", "\\n").replace("\t", "\\t")
    if s.startswith(("@", "?")):
        s = "\\" + s
    if s != s.strip():
        s = f'"{s}"'
    return s


def needs_formatted_false(value: str) -> bool:
    """存在 2 个及以上未编号 printf 占位符时，Android aapt2 要求声明 formatted=\"false\"。"""
    return len(UNNUMBERED_FMT_RE.findall(value)) >= 2


def validate_against_base(dict_data: dict, base_apk: Path | None) -> None:
    strings = dict_data.get("strings", {})
    plurals = dict_data.get("plurals", {})

    if not strings:
        raise ValueError("词库 strings 为空，已中止构建")
    for k, v in strings.items():
        if not isinstance(v, str) or not v.strip():
            raise ValueError(f"词条 {k} 译文为空")
    for k, items in plurals.items():
        if not isinstance(items, dict) or "other" not in items:
            raise ValueError(f"复数词条 {k} 缺少 other 分支")

    if base_apk is None:
        return

    sys.path.insert(0, str(Path(__file__).resolve().parent))
    from extract import dump_arsc_texts

    base = dump_arsc_texts(base_apk)
    base_strings = {kname: val for _, (t, kname, val) in base.items() if t == "string" and isinstance(val, str)}
    base_plurals = {kname: val for _, (t, kname, val) in base.items() if t == "plurals" and isinstance(val, dict)}

    missing_keys = [k for k in strings if k not in base_strings]
    if missing_keys:
        print(f"[警告] {len(missing_keys)} 个词条不在当前 base.apk 中（兼容保留，例如 {missing_keys[:5]}）")

    mismatches: list[str] = []
    for k, zh_val in strings.items():
        if k in base_strings:
            en_val = base_strings[k]
            if sorted(FMT_RE.findall(en_val)) != sorted(FMT_RE.findall(zh_val)):
                mismatches.append(f"string/{k}: EN={FMT_RE.findall(en_val)} vs ZH={FMT_RE.findall(zh_val)}")
    for k, zh_items in plurals.items():
        if k in base_plurals:
            en_other = base_plurals[k].get("other", "")
            for q, zh_val in zh_items.items():
                if sorted(FMT_RE.findall(en_other)) != sorted(FMT_RE.findall(zh_val)):
                    mismatches.append(f"plurals/{k}[{q}]: EN={FMT_RE.findall(en_other)} vs ZH={FMT_RE.findall(zh_val)}")
    if mismatches:
        raise ValueError("占位符校验失败：\n  " + "\n  ".join(mismatches[:20]))


def generate_strings_xml(dict_data: dict, out_xml: Path) -> tuple[int, int]:
    strings: dict[str, str] = dict_data.get("strings", {})
    plurals: dict[str, dict[str, str]] = dict_data.get("plurals", {})

    lines = [
        '<?xml version="1.0" encoding="utf-8"?>',
        "<!-- 由 android-rro/scripts/build.py 自动生成，请勿直接手改，词条请维护 android-rro/dict/zh-CN.json -->",
        "<resources>",
    ]
    for k in sorted(strings.keys()):
        v = strings[k]
        fmt_attr = ' formatted="false"' if needs_formatted_false(v) else ""
        lines.append(f'    <string name="{k}"{fmt_attr}>{escape_android_xml_text(v)}</string>')
    for k in sorted(plurals.keys()):
        lines.append(f'    <plurals name="{k}">')
        items = plurals[k]
        for q in ("one", "other"):
            if q in items:
                lines.append(f'        <item quantity="{q}">{escape_android_xml_text(items[q])}</item>')
        lines.append("    </plurals>")
    lines.append("</resources>")
    out_xml.parent.mkdir(parents=True, exist_ok=True)
    out_xml.write_bytes(("\n".join(lines) + "\n").encode("utf-8"))
    return len(strings), len(plurals)


def ensure_keystore(keystore: Path) -> None:
    if keystore.is_file():
        return
    keystore.parent.mkdir(parents=True, exist_ok=True)
    cmd = [
        "keytool",
        "-genkeypair",
        "-v",
        "-keystore",
        str(keystore),
        "-storepass",
        "android",
        "-keypass",
        "android",
        "-alias",
        "yexi_rro",
        "-keyalg",
        "RSA",
        "-keysize",
        "2048",
        "-validity",
        "10000",
        "-dname",
        "CN=YexiAntigravityRRO,OU=Toolbox,O=Yexi,L=Local,S=Local,C=CN",
    ]
    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)


def run_cmd(cmd: list[str], desc: str) -> None:
    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        raise RuntimeError(f"{desc}失败 (exit={res.returncode}):\n{res.stdout}\n{res.stderr}")


def build_rro_apk(out_dir: Path, keystore: Path) -> Path:
    sdk = find_android_sdk()
    aapt2, zipalign, apksigner, android_jar = find_sdk_tools(sdk)
    ensure_keystore(keystore)

    work = out_dir / "work"
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)

    res_zip = work / "compiled_res.zip"
    unaligned_apk = work / "unaligned.apk"
    aligned_apk = work / "aligned.apk"
    signed_apk = out_dir / OVERLAY_APK_NAME

    run_cmd([str(aapt2), "compile", "--dir", str(RRO_DIR / "res"), "-o", str(res_zip)], "aapt2 compile")
    run_cmd(
        [
            str(aapt2),
            "link",
            "-o",
            str(unaligned_apk),
            "-I",
            str(android_jar),
            "--manifest",
            str(RRO_DIR / "AndroidManifest.xml"),
            "--no-resource-removal",
            str(res_zip),
        ],
        "aapt2 link",
    )
    run_cmd([str(zipalign), "-f", "-p", "4", str(unaligned_apk), str(aligned_apk)], "zipalign")
    run_cmd(
        [
            str(apksigner),
            "sign",
            "--ks",
            str(keystore),
            "--ks-pass",
            "pass:android",
            "--ks-key-alias",
            "yexi_rro",
            "--key-pass",
            "pass:android",
            "--v1-signing-enabled",
            "true",
            "--v2-signing-enabled",
            "true",
            "--v3-signing-enabled",
            "true",
            "--out",
            str(signed_apk),
            str(aligned_apk),
        ],
        "apksigner sign",
    )
    run_cmd([str(apksigner), "verify", str(signed_apk)], "apksigner verify")
    return signed_apk


def verify_compiled_rro(signed_apk: Path, expected_strings: int, expected_plurals: int) -> None:
    """回读已签名 RRO APK 的 resources.arsc，断言所有字符串与复数资源均已编入。"""
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    from extract import dump_arsc_texts

    compiled = dump_arsc_texts(signed_apk)
    got_str = sum(1 for _, (t, _, _) in compiled.items() if t == "string")
    got_pl = sum(1 for _, (t, _, _) in compiled.items() if t == "plurals")
    if got_str != expected_strings or got_pl != expected_plurals:
        raise RuntimeError(
            f"编译后 RRO APK 资源数量异常：期望 string={expected_strings}, plurals={expected_plurals}，"
            f"实际 string={got_str}, plurals={got_pl}"
        )


def package_ksu_module(signed_apk: Path, out_dir: Path) -> Path:
    zip_path = out_dir / MODULE_ZIP_NAME
    if zip_path.exists():
        zip_path.unlink()
    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for fname in ("module.prop", "customize.sh", "service.sh"):
            src = MODULE_DIR / fname
            # 强制 LF 换行，避免 Android /system/bin/sh 报 CRLF 语法错
            content = src.read_text(encoding="utf-8").replace("\r\n", "\n").encode("utf-8")
            zf.writestr(fname, content)
        # Overlay APK 需存放在 system/product/overlay/ 下，KernelSU + meta-overlayfs 会自动映射至 /product/overlay/
        zf.write(signed_apk, f"system/product/overlay/{OVERLAY_APK_NAME}", compress_type=zipfile.ZIP_STORED)
    return zip_path


def install_to_device(module_zip: Path, serial: str | None) -> None:
    adb = ["adb"] + (["-s", serial] if serial else [])
    remote_tmp = f"/data/local/tmp/{MODULE_ZIP_NAME}"
    run_cmd(adb + ["push", str(module_zip), remote_tmp], "adb push 模块包")
    res = subprocess.run(
        adb + ["shell", f'su -c "/data/adb/ksud module install {remote_tmp} && rm -f {remote_tmp}"'],
        capture_output=True,
        text=True,
    )
    print(res.stdout)
    if res.returncode != 0:
        raise RuntimeError(f"ksud 安装模块失败:\n{res.stderr}")


def main() -> None:
    parser = argparse.ArgumentParser(description="构建 Antigravity 移动端简体中文 KernelSU RRO 模块")
    parser.add_argument("--base-apk", type=Path, help="可选：原版 base.apk，用于强校验资源名与占位符")
    parser.add_argument("--out-dir", type=Path, default=DEFAULT_OUT_DIR, help="输出目录")
    parser.add_argument("--keystore", type=Path, default=DEFAULT_KEYSTORE, help="签名 keystore 路径")
    parser.add_argument("--install", action="store_true", help="构建完成后通过 adb + ksud 安装到已连接设备")
    parser.add_argument("--device", type=str, help="指定 adb 设备序列号")
    args = parser.parse_args()

    dict_data = json.loads(DICT_PATH.read_text(encoding="utf-8"))
    validate_against_base(dict_data, args.base_apk)
    n_str, n_pl = generate_strings_xml(dict_data, RRO_DIR / "res" / "values-zh-rCN" / "strings.xml")
    print(f"[1/3] 已生成 res/values-zh-rCN/strings.xml（string={n_str}, plurals={n_pl}）")

    args.out_dir.mkdir(parents=True, exist_ok=True)
    signed_apk = build_rro_apk(args.out_dir, args.keystore)
    verify_compiled_rro(signed_apk, n_str, n_pl)
    print(f"[2/3] 已编译、签名并复验 RRO APK：{signed_apk} ({signed_apk.stat().st_size} B)")

    module_zip = package_ksu_module(signed_apk, args.out_dir)
    print(f"[3/3] 已打包 KernelSU 模块：{module_zip} ({module_zip.stat().st_size} B)")

    if args.install:
        install_to_device(module_zip, args.device)
        print("[完成] 已安装至设备，重启设备即可激活 RRO 汉化。")


if __name__ == "__main__":
    main()
