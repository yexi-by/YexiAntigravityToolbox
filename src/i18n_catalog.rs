//! Support for Antigravity 2.41+ built-in `i18n/*.json` catalogs (`chrome.i18n.getMessage`).
//!
//! Two responsibilities:
//! 1. AST-anchored locale activation in `main.js`: rewrites the single i18n bootstrap options
//!    object `{ enabled: ..., appConfigLocale: ... }` to `{ enabled: !0, appConfigLocale: "zh-CN" }`
//!    so official `zh-CN` (and Chinese `Intl.*` formatting via `getUILanguage()`) activates
//!    immediately regardless of the Mendel `enable-i18n` experiment rollout or OS locale.
//! 2. Catalog gap completion on `i18n/zh-CN.json`: keeps all Google-translated entries intact and
//!    fills entries that are missing or left identical to `i18n/en.json` using our curated
//!    dictionary, validating `$PLACEHOLDER$` and `{ICU}` variable parity before writing.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use oxc_ast::ast::{ObjectExpression, ObjectPropertyKind, Program, PropertyKey};
use oxc_ast_visit::{Visit, walk};
use oxc_span::GetSpan;
use serde_json::{Map, Value};

use crate::dict::Dictionary;
use crate::js_ui::TextEdit;

pub const EN_CATALOG_PATH: &str = "i18n/en.json";
pub const ZH_CATALOG_PATH: &str = "i18n/zh-CN.json";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct I18nCatalogStats {
    pub present: bool,
    pub total_keys: usize,
    pub official_translated: usize,
    pub patched_gaps: usize,
    pub skipped_known: usize,
    pub untranslated: usize,
    pub locale_hook_sites: usize,
}

impl I18nCatalogStats {
    pub fn total_translated(self) -> usize {
        self.official_translated + self.patched_gaps
    }
}

/// 在 `main.js` 中定位 i18n 启动配置对象 `{ enabled: <expr>, appConfigLocale: <expr>[, autoSwitchMode: <expr>] }`，
/// 发出 AST 区间替换，将其固定为 `enabled: !0`、`appConfigLocale: "zh-CN"`（若含 2.43+ `autoSwitchMode` 则置为 `"immediate"`）；
/// 同时针对 2.43+ 的响应式 i18n 控制器对象（含 `supportedLocales`/`setLocale`/`setEnabled`/`getLocaleSnapshot`），
/// 锁定 `setEnabled` 与 `setAutoSwitchReady` 为空操作 Promise，防止 Mendel `enable-i18n` 实验回调或登录态守卫在运行期回退为英文。
pub fn collect_locale_activation_edits(program: &Program<'_>) -> (Vec<TextEdit>, usize) {
    struct Finder {
        edits: Vec<TextEdit>,
        sites: usize,
    }

    impl<'a> Visit<'a> for Finder {
        fn visit_object_expression(&mut self, obj: &ObjectExpression<'a>) {
            let mut enabled_span: Option<(usize, usize)> = None;
            let mut locale_span: Option<(usize, usize)> = None;
            let mut auto_switch_span: Option<(usize, usize)> = None;

            let mut has_supported_locales = false;
            let mut has_set_locale = false;
            let mut has_get_locale_snapshot = false;
            let mut set_enabled_span: Option<(usize, usize)> = None;
            let mut set_auto_switch_ready_span: Option<(usize, usize)> = None;

            for pk in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(p) = pk else {
                    continue;
                };
                let Some(key) = prop_key_name(&p.key) else {
                    continue;
                };
                match key {
                    "supportedLocales" => has_supported_locales = true,
                    "setLocale" => has_set_locale = true,
                    "getLocaleSnapshot" => has_get_locale_snapshot = true,
                    _ => {}
                }
                if p.shorthand {
                    continue;
                }
                let sp = p.value.span();
                match key {
                    "enabled" => enabled_span = Some((sp.start as usize, sp.end as usize)),
                    "appConfigLocale" => locale_span = Some((sp.start as usize, sp.end as usize)),
                    "autoSwitchMode" => {
                        auto_switch_span = Some((sp.start as usize, sp.end as usize))
                    }
                    "setEnabled" => set_enabled_span = Some((sp.start as usize, sp.end as usize)),
                    "setAutoSwitchReady" => {
                        set_auto_switch_ready_span = Some((sp.start as usize, sp.end as usize))
                    }
                    _ => {}
                }
            }
            if let (Some((es, ee)), Some((ls, le))) = (enabled_span, locale_span) {
                self.edits.push((es, ee, "!0".to_string()));
                self.edits.push((ls, le, "\"zh-CN\"".to_string()));
                if let Some((as_, ae)) = auto_switch_span {
                    self.edits.push((as_, ae, "\"immediate\"".to_string()));
                }
                self.sites += 1;
                return;
            }
            if has_supported_locales
                && has_set_locale
                && has_get_locale_snapshot
                && let Some((ss, se)) = set_enabled_span
            {
                self.edits
                    .push((ss, se, "()=>Promise.resolve(!1)".to_string()));
                if let Some((rs, re)) = set_auto_switch_ready_span {
                    self.edits
                        .push((rs, re, "()=>Promise.resolve(!1)".to_string()));
                }
                return;
            }
            walk::walk_object_expression(self, obj);
        }
    }

    let mut finder = Finder {
        edits: Vec::new(),
        sites: 0,
    };
    finder.visit_program(program);
    (finder.edits, finder.sites)
}

fn prop_key_name<'a>(key: &'a PropertyKey<'a>) -> Option<&'a str> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str()),
        PropertyKey::StaticStringLiteral(s) => s.value.as_str(),
        _ => None,
    }
}

/// Patch untranslated gaps in official `i18n/zh-CN.json` (where an entry is missing or identical to
/// `i18n/en.json`) using `dict`, keeping all official Chinese entries untouched.
pub fn patch_zh_catalog(
    en_json: &str,
    zh_json: &str,
    dict: &Dictionary,
    mut used_exact: Option<&mut BTreeSet<String>>,
) -> Result<(String, I18nCatalogStats)> {
    let en_map: Map<String, Value> =
        serde_json::from_str(en_json).context("解析内置 i18n/en.json 失败")?;
    let mut zh_map: Map<String, Value> =
        serde_json::from_str(zh_json).context("解析内置 i18n/zh-CN.json 失败")?;

    let mut stats = I18nCatalogStats {
        present: true,
        total_keys: en_map.len(),
        ..Default::default()
    };

    for (key, en_val) in &en_map {
        let Some(en_msg) = en_val.get("message").and_then(Value::as_str) else {
            continue;
        };
        let zh_msg_same_or_missing = !matches!(
            zh_map
                .get(key)
                .and_then(|v| v.get("message"))
                .and_then(Value::as_str),
            Some(zm) if zm != en_msg
        );
        if !zh_msg_same_or_missing {
            stats.official_translated += 1;
            continue;
        }

        if let Some(ref mut used) = used_exact
            && dict.exact.contains_key(en_msg)
        {
            used.insert(en_msg.to_string());
        }

        if let Some(tr) = dict.lookup_exact(en_msg, "web", "web:i18n") {
            if tr != en_msg {
                validate_i18n_translation(en_msg, tr)
                    .with_context(|| format!("i18n 条目 {key} 译文占位符校验失败"))?;
                let entry = zh_map
                    .entry(key.clone())
                    .or_insert_with(|| en_val.clone());
                if let Some(obj) = entry.as_object_mut() {
                    obj.insert("message".to_string(), Value::String(tr.to_string()));
                }
                stats.patched_gaps += 1;
            } else {
                stats.skipped_known += 1;
            }
        } else if dict.skip.contains(en_msg) {
            stats.skipped_known += 1;
        } else {
            stats.untranslated += 1;
        }
    }

    let serialized =
        serde_json::to_string(&zh_map).context("序列化补齐后的 i18n/zh-CN.json 失败")?;
    // Mandatory JSON re-parse check before writing.
    let _: Map<String, Value> =
        serde_json::from_str(&serialized).context("补齐后的 i18n/zh-CN.json 复验解析失败")?;

    Ok((serialized, stats))
}

/// Extract untranslated messages (where `i18n/zh-CN.json` equals `i18n/en.json` or is missing)
/// along with occurrence counts, optionally filtering out messages already covered by `dict`.
pub fn extract_gap_messages(
    en_json: &str,
    zh_json: &str,
    dict: Option<&Dictionary>,
    missing_only: bool,
) -> Result<BTreeMap<String, usize>> {
    let en_map: Map<String, Value> =
        serde_json::from_str(en_json).context("解析内置 i18n/en.json 失败")?;
    let zh_map: Map<String, Value> =
        serde_json::from_str(zh_json).context("解析内置 i18n/zh-CN.json 失败")?;

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for (key, en_val) in &en_map {
        let Some(en_msg) = en_val.get("message").and_then(Value::as_str) else {
            continue;
        };
        let is_gap = !matches!(
            zh_map
                .get(key)
                .and_then(|v| v.get("message"))
                .and_then(Value::as_str),
            Some(zm) if zm != en_msg
        );
        if !is_gap {
            continue;
        }
        if missing_only
            && let Some(d) = dict
            && (d.skip.contains(en_msg) || d.lookup_exact(en_msg, "web", "web:i18n").is_some())
        {
            continue;
        }
        *counts.entry(en_msg.to_string()).or_insert(0) += 1;
    }
    Ok(counts)
}

/// Validate that an i18n translation preserves `$PLACEHOLDER$` tokens, ICU `{var}` tokens,
/// and balanced curly braces relative to the stock English message.
pub fn validate_i18n_translation(en_msg: &str, tr_msg: &str) -> Result<()> {
    let en_dollars = collect_dollar_tokens(en_msg);
    let tr_dollars = collect_dollar_tokens(tr_msg);
    if en_dollars != tr_dollars {
        bail!(
            "$ 占位符不匹配：原文 {en_dollars:?} vs 译文 {tr_dollars:?}（原文：{en_msg:?}）"
        );
    }

    check_balanced_braces(tr_msg)?;

    let en_icu_vars = collect_icu_vars(en_msg);
    let tr_icu_vars = collect_icu_vars(tr_msg);
    if en_icu_vars != tr_icu_vars {
        bail!(
            "ICU 变量不匹配：原文 {en_icu_vars:?} vs 译文 {tr_icu_vars:?}（原文：{en_msg:?}）"
        );
    }

    if en_msg.contains(", plural,") && !tr_msg.contains(", plural,") {
        bail!("ICU plural 结构丢失（原文：{en_msg:?}）");
    }

    Ok(())
}

fn collect_dollar_tokens(s: &str) -> BTreeMap<String, usize> {
    let mut map = BTreeMap::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let mut j = i + 1;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b'$' {
                *map.entry(s[i..=j].to_string()).or_insert(0) += 1;
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    map
}

fn check_balanced_braces(s: &str) -> Result<()> {
    let mut depth = 0i32;
    for ch in s.chars() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth < 0 {
                    bail!("花括号不匹配（出现多余的 '}}'）：{s:?}");
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        bail!("花括号未闭合（剩余深度 {depth}）：{s:?}");
    }
    Ok(())
}

fn collect_icu_vars(s: &str) -> BTreeSet<String> {
    let mut vars = BTreeSet::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j > start && j < bytes.len() {
                if bytes[j] == b'}' {
                    vars.insert(s[start..j].to_string());
                } else if bytes[j] == b',' {
                    let rest = s[j + 1..].trim_start();
                    let kw = rest
                        .split(|c: char| !c.is_ascii_alphabetic())
                        .next()
                        .unwrap_or("");
                    if matches!(
                        kw,
                        "plural" | "select" | "selectordinal" | "number" | "date" | "time"
                    ) {
                        vars.insert(s[start..j].to_string());
                    }
                }
            }
        }
        i += 1;
    }
    vars
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    #[test]
    fn activates_i18n_bootstrap_options_object() {
        let src = r#"const x = dRe({enabled:MQe(T,()=>s),appConfigLocale:window.__APP_CONFIG__?.locale||void 0});"#;
        let alloc = Allocator::default();
        let parsed = Parser::new(&alloc, src, SourceType::cjs()).parse();
        assert!(!parsed.fatal_error && parsed.diagnostics.is_empty());

        let (mut edits, sites) = collect_locale_activation_edits(&parsed.program);
        assert_eq!(sites, 1);
        assert_eq!(edits.len(), 2);
        edits.sort_by_key(|e| e.0);

        let mut out = String::new();
        let mut cursor = 0;
        for (s, e, r) in edits {
            out.push_str(&src[cursor..s]);
            out.push_str(&r);
            cursor = e;
        }
        out.push_str(&src[cursor..]);
        assert_eq!(
            out,
            r#"const x = dRe({enabled:!0,appConfigLocale:"zh-CN"});"#
        );

        // 2.43+ 包含 storageService 与 autoSwitchMode:"post_tos" 时同步改写为 "immediate"
        let src_243 = r#"let ua=q7e({enabled:fa,storageService:aa(),appConfigLocale:window.__APP_CONFIG__?.locale||void 0,autoSwitchMode:"post_tos"});"#;
        let alloc2 = Allocator::default();
        let parsed2 = Parser::new(&alloc2, src_243, SourceType::cjs()).parse();
        assert!(!parsed2.fatal_error && parsed2.diagnostics.is_empty());
        let (mut edits2, sites2) = collect_locale_activation_edits(&parsed2.program);
        assert_eq!(sites2, 1);
        assert_eq!(edits2.len(), 3);
        edits2.sort_by_key(|e| e.0);
        let mut out2 = String::new();
        let mut cursor2 = 0;
        for (s, e, r) in edits2 {
            out2.push_str(&src_243[cursor2..s]);
            out2.push_str(&r);
            cursor2 = e;
        }
        out2.push_str(&src_243[cursor2..]);
        assert_eq!(
            out2,
            r#"let ua=q7e({enabled:!0,storageService:aa(),appConfigLocale:"zh-CN",autoSwitchMode:"immediate"});"#
        );

        // 2.43.1+ 响应式控制器对象锁定 setEnabled / setAutoSwitchReady，防止 Mendel 回退英文
        let src_ctrl = r#"function p6e(){return{get locale(){return F.locale},supportedLocales:d,ready:P,setLocale:F.setLocale,setEnabled:async(Q,R)=>F.setEnabled(Q,R??O),setAutoSwitchReady:F.setAutoSwitchReady,subscribe:F.subscribe,getLocaleSnapshot:F.getSnapshot,dispose:F.dispose};}"#;
        let alloc3 = Allocator::default();
        let parsed3 = Parser::new(&alloc3, src_ctrl, SourceType::cjs()).parse();
        assert!(!parsed3.fatal_error && parsed3.diagnostics.is_empty());
        let (mut edits3, sites3) = collect_locale_activation_edits(&parsed3.program);
        assert_eq!(sites3, 0);
        assert_eq!(edits3.len(), 2);
        edits3.sort_by_key(|e| e.0);
        let mut out3 = String::new();
        let mut cursor3 = 0;
        for (s, e, r) in edits3 {
            out3.push_str(&src_ctrl[cursor3..s]);
            out3.push_str(&r);
            cursor3 = e;
        }
        out3.push_str(&src_ctrl[cursor3..]);
        assert_eq!(
            out3,
            r#"function p6e(){return{get locale(){return F.locale},supportedLocales:d,ready:P,setLocale:F.setLocale,setEnabled:()=>Promise.resolve(!1),setAutoSwitchReady:()=>Promise.resolve(!1),subscribe:F.subscribe,getLocaleSnapshot:F.getSnapshot,dispose:F.dispose};}"#
        );
    }

    #[test]
    fn patches_only_untranslated_gaps_and_validates_placeholders() {
        let en = r#"{
  "1": {"message": "Already translated"},
  "2": {"message": "Expand table"},
  "3": {"message": "Moved to $POSITION$ of $TOTAL$", "placeholders": {"POSITION": {"content": "$1"}, "TOTAL": {"content": "$2"}}},
  "4": {"message": "{COUNT, plural, =1 {# item selected} other {# items selected}}"},
  "5": {"message": "MCP"}
}"#;
        let zh = r#"{
  "1": {"message": "官方已译"},
  "2": {"message": "Expand table"},
  "3": {"message": "Moved to $POSITION$ of $TOTAL$", "placeholders": {"POSITION": {"content": "$1"}, "TOTAL": {"content": "$2"}}},
  "4": {"message": "{COUNT, plural, =1 {# item selected} other {# items selected}}"},
  "5": {"message": "MCP"}
}"#;
        let mut dict = Dictionary::default();
        dict.exact.insert("Already translated".into(), "不应覆盖官方".into());
        dict.exact.insert("Expand table".into(), "展开表格".into());
        dict.exact.insert(
            "Moved to $POSITION$ of $TOTAL$".into(),
            "已移至第 $POSITION$ / $TOTAL$ 位".into(),
        );
        dict.exact.insert(
            "{COUNT, plural, =1 {# item selected} other {# items selected}}".into(),
            "{COUNT, plural, =1 {已选择 # 项} other {已选择 # 项}}".into(),
        );
        dict.skip.insert("MCP".into());

        let (patched, stats) = patch_zh_catalog(en, zh, &dict, None).unwrap();
        assert_eq!(stats.total_keys, 5);
        assert_eq!(stats.official_translated, 1);
        assert_eq!(stats.patched_gaps, 3);
        assert_eq!(stats.skipped_known, 1);
        assert_eq!(stats.untranslated, 0);

        let parsed: Map<String, Value> = serde_json::from_str(&patched).unwrap();
        assert_eq!(parsed["1"]["message"], "官方已译");
        assert_eq!(parsed["2"]["message"], "展开表格");
        assert_eq!(parsed["3"]["message"], "已移至第 $POSITION$ / $TOTAL$ 位");
        assert_eq!(
            parsed["4"]["message"],
            "{COUNT, plural, =1 {已选择 # 项} other {已选择 # 项}}"
        );
        assert_eq!(parsed["5"]["message"], "MCP");
    }

    #[test]
    fn rejects_broken_placeholders_and_unbalanced_icu_braces() {
        assert!(validate_i18n_translation("Hello $NAME$", "你好 $USER$").is_err());
        assert!(
            validate_i18n_translation(
                "{COUNT, plural, =1 {# item} other {# items}}",
                "{COUNT, plural, =1 {# 项} other {# 项}"
            )
            .is_err()
        );
        assert!(
            validate_i18n_translation(
                "{COUNT, plural, =1 {Show {batchCount} more} other {Show {batchCount} more}}",
                "{COUNT, plural, =1 {显示更多} other {显示更多}}"
            )
            .is_err()
        );
        // Comma prose inside a plural branch body (`=1 {Plan, ...}`) must not be misread as an ICU var.
        validate_i18n_translation(
            "{COUNT, plural, =1 {Plan, {doneCount} of {totalCount} steps done} other {Plan, {doneCount} of {totalCount} steps done}}",
            "{COUNT, plural, =1 {计划，已完成 {doneCount} / {totalCount} 步} other {计划，已完成 {doneCount} / {totalCount} 步}}",
        )
        .unwrap();
    }
}
