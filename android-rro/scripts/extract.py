#!/usr/bin/env python3
"""从 Antigravity Android APK（base.apk / split_config.zh.apk）解析资源并导出词条。

用于官方移动端更新后提取新增未译的 string / plurals 业务词条，便于维护 android-rro/dict/zh-CN.json。
"""

from __future__ import annotations

import argparse
import json
import re
import struct
import zipfile
from pathlib import Path

PLURAL_ATTRS = {
    0x01000004: "other",
    0x01000005: "zero",
    0x01000006: "one",
    0x01000007: "two",
    0x01000008: "few",
    0x01000009: "many",
}

NON_UI_PREFIXES = (
    "abc_",
    "androidx_",
    "appbar_",
    "bottom_sheet_",
    "bottomsheet_",
    "character_counter_",
    "clear_text_",
    "com_google_",
    "common_google_",
    "default_web_client_id",
    "error_a11y_",
    "error_icon_",
    "exposed_dropdown_",
    "fab_",
    "fcm_",
    "firebase_",
    "gcm_",
    "google_",
    "hide_bottom_view_",
    "icon_content_description",
    "item_view_role_",
    "m3_",
    "m3c_",
    "material_",
    "mtrl_",
    "og_",
    "password_toggle_",
    "path_password_",
    "project_id",
    "search_menu_",
    "searchbar_",
    "searchview_",
    "side_sheet_",
    "status_bar_",
    "surveys_",
    "v7_",
    "gm_",
    "gm3_",
    "libraries_",
    "play_",
    "wallet_",
)


def parse_str_pool(buf: bytes, pos: int) -> tuple[list[str], int]:
    ctype, chdr, csize = struct.unpack_from("<HHI", buf, pos)
    if ctype != 0x0001:
        raise ValueError(f"非预期的字符串池块类型: 0x{ctype:x}")
    str_count, _, flags, str_start, _ = struct.unpack_from("<IIIII", buf, pos + 8)
    is_utf8 = bool(flags & (1 << 8))
    offsets = struct.unpack_from(f"<{str_count}I", buf, pos + chdr)
    data_base = pos + str_start
    out: list[str] = []
    for off in offsets:
        p = data_base + off
        if is_utf8:
            b0 = buf[p]
            p += 1
            if b0 & 0x80:
                p += 1
            b1 = buf[p]
            p += 1
            if b1 & 0x80:
                ln = ((b1 & 0x7F) << 8) | buf[p]
                p += 1
            else:
                ln = b1
            out.append(buf[p : p + ln].decode("utf-8", errors="replace"))
        else:
            u0 = struct.unpack_from("<H", buf, p)[0]
            p += 2
            if u0 & 0x8000:
                u1 = struct.unpack_from("<H", buf, p)[0]
                p += 2
                ln = ((u0 & 0x7FFF) << 16) | u1
            else:
                ln = u0
            out.append(buf[p : p + ln * 2].decode("utf-16le", errors="replace"))
    return out, csize


def dump_arsc_texts(apk_path: Path) -> dict[int, tuple[str, str, str | dict[str, str]]]:
    """解析 APK 内 resources.arsc，返回 res_id -> (type_name, entry_name, value)。"""
    with zipfile.ZipFile(apk_path) as zf:
        arsc = zf.read("resources.arsc")
    gstrs, gsz = parse_str_pool(arsc, 12)
    pos = 12 + gsz
    out: dict[int, tuple[str, str, str | dict[str, str]]] = {}

    while pos + 8 <= len(arsc):
        ctype, chdr, csize = struct.unpack_from("<HHI", arsc, pos)
        if ctype == 0x0200:  # RES_TABLE_PACKAGE_TYPE
            pkg_id = struct.unpack_from("<I", arsc, pos + 8)[0]
            type_strs_off, _, key_strs_off, _ = struct.unpack_from("<IIII", arsc, pos + 268)
            type_strs, _ = parse_str_pool(arsc, pos + type_strs_off)
            key_strs, _ = parse_str_pool(arsc, pos + key_strs_off)
            cpos = pos + chdr
            pend = pos + csize
            while cpos + 8 <= pend:
                st, shdr, ssz = struct.unpack_from("<HHI", arsc, cpos)
                if st == 0x0201:  # RES_TABLE_TYPE_TYPE
                    tid = arsc[cpos + 8]
                    tflags = arsc[cpos + 9]
                    entry_count, entries_start = struct.unpack_from("<II", arsc, cpos + 12)
                    tname = type_strs[tid - 1] if 1 <= tid <= len(type_strs) else f"t{tid}"
                    if tname in ("string", "plurals"):
                        is_sparse = bool(tflags & 0x01)
                        is_offset16 = bool(tflags & 0x02)
                        off_base = cpos + shdr
                        data_base = cpos + entries_start
                        entries_iter: list[tuple[int, int]] = []
                        if is_sparse:
                            for i in range(entry_count):
                                idx, off16 = struct.unpack_from("<HH", arsc, off_base + i * 4)
                                entries_iter.append((idx, off16 * 4))
                        elif is_offset16:
                            for i in range(entry_count):
                                off16 = struct.unpack_from("<H", arsc, off_base + i * 2)[0]
                                if off16 != 0xFFFF:
                                    entries_iter.append((i, off16 * 4))
                        else:
                            for i in range(entry_count):
                                off32 = struct.unpack_from("<I", arsc, off_base + i * 4)[0]
                                if off32 != 0xFFFFFFFF:
                                    entries_iter.append((i, off32))
                        for idx, rel_off in entries_iter:
                            ep = data_base + rel_off
                            _, eflags, key_idx = struct.unpack_from("<HHI", arsc, ep)
                            kname = key_strs[key_idx]
                            res_id = (pkg_id << 24) | (tid << 16) | idx
                            if eflags & 0x0001:  # FLAG_COMPLEX
                                _, count = struct.unpack_from("<II", arsc, ep + 8)
                                vp = ep + 16
                                items: dict[str, str] = {}
                                for _ in range(count):
                                    iname, _, _, vtype, vdata = struct.unpack_from("<IHBBI", arsc, vp)
                                    q = PLURAL_ATTRS.get(iname, hex(iname))
                                    if vtype == 0x03 and vdata < len(gstrs):
                                        items[q] = gstrs[vdata]
                                    vp += 12
                                if items and res_id not in out:
                                    out[res_id] = ("plurals", kname, items)
                            else:
                                _, _, vtype, vdata = struct.unpack_from("<HBBI", arsc, ep + 8)
                                if vtype == 0x03 and vdata < len(gstrs) and res_id not in out:
                                    out[res_id] = ("string", kname, gstrs[vdata])
                cpos += ssz
        pos += csize
    return out


def is_technical_value(v: str) -> bool:
    s = v.strip()
    if not s:
        return True
    if s.startswith(("http://", "https://", "com.", "org.", "android.", "androidx.", "java.")) and " " not in s:
        return True
    if re.fullmatch(r"[0-9.,:%/+\-xX\s]+", s):
        return True
    if re.fullmatch(r"[a-z0-9_.\-/]+", s) and ("." in s or "_" in s or "/" in s):
        return True
    return False


def main() -> None:
    parser = argparse.ArgumentParser(description="提取 Antigravity Android APK 未译业务字符串资源")
    parser.add_argument("--base-apk", required=True, type=Path, help="base.apk 路径")
    parser.add_argument("--zh-apk", type=Path, help="可选 split_config.zh.apk 路径（用于排除官方已译公共库资源）")
    parser.add_argument("--dict", type=Path, default=Path(__file__).resolve().parents[1] / "dict" / "zh-CN.json", help="现有词库路径")
    parser.add_argument("--missing-only", action="store_true", help="仅导出词库尚未覆盖的新增条目")
    parser.add_argument("--out", required=True, type=Path, help="输出 JSON 文件路径")
    args = parser.parse_args()

    base = dump_arsc_texts(args.base_apk)
    zh_ids = set(dump_arsc_texts(args.zh_apk).keys()) if args.zh_apk and args.zh_apk.is_file() else set()

    existing_strings: set[str] = set()
    existing_plurals: set[str] = set()
    existing_skip: set[str] = set()
    if args.missing_only and args.dict.is_file():
        d = json.loads(args.dict.read_text(encoding="utf-8"))
        existing_strings = set(d.get("strings", {}).keys())
        existing_plurals = set(d.get("plurals", {}).keys())
        existing_skip = set(d.get("skip", []))

    strings_out: dict[str, str] = {}
    plurals_out: dict[str, dict[str, str]] = {}
    for rid, (tname, kname, val) in sorted(base.items(), key=lambda x: (x[1][0], x[1][1])):
        if rid in zh_ids or kname.startswith(NON_UI_PREFIXES) or kname in existing_skip:
            continue
        if tname == "string" and isinstance(val, str):
            if is_technical_value(val):
                continue
            if args.missing_only and kname in existing_strings:
                continue
            strings_out[kname] = val
        elif tname == "plurals" and isinstance(val, dict):
            if args.missing_only and kname in existing_plurals:
                continue
            plurals_out[kname] = val

    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(
        json.dumps({"strings": strings_out, "plurals": plurals_out}, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    print(f"已导出 strings={len(strings_out)}, plurals={len(plurals_out)} -> {args.out}")


if __name__ == "__main__":
    main()
