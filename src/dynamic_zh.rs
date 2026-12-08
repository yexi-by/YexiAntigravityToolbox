use std::collections::BTreeMap;

use anyhow::{Result, bail};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Expression, FunctionBody, ObjectExpression, ObjectProperty, ObjectPropertyKind, Program,
    PropertyKey,
};
use oxc_ast_visit::Visit;
use oxc_ast_visit::walk;
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};

pub const DYNAMIC_MARKER: &str = "__YEXI_ZH_DYN__";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DynamicZhStats {
    pub rpc_sites: usize,
    pub p4k_sites: usize,
    pub entries: usize,
    pub already_patched: bool,
}

impl DynamicZhStats {
    pub fn total_sites(self) -> usize {
        self.rpc_sites + self.p4k_sites
    }
}

/// Zero-width insertion emitted by [`collect_edits_from_program`] so wrapper prefixes/suffixes
/// compose cleanly with inner `js_ui` string replacements on a single AST parse.
#[derive(Debug, Clone)]
pub struct DynamicInsertion {
    pub offset: usize,
    /// Ordering priority at identical offsets: `0` = prelude, `1` = wrapper close, `2` = wrapper open.
    pub order: u8,
    pub text: String,
}

/// Collect runtime prelude and wrapper prefix/suffix insertions from an already-parsed `Program`.
pub fn collect_edits_from_program(
    program: &Program<'_>,
    source: &str,
    dynamic_map: &BTreeMap<String, String>,
) -> Result<(Vec<DynamicInsertion>, DynamicZhStats)> {
    if source.contains(DYNAMIC_MARKER) {
        return Ok((
            Vec::new(),
            DynamicZhStats {
                entries: dynamic_map.len(),
                already_patched: true,
                ..Default::default()
            },
        ));
    }

    let mut finder = HookFinder {
        sites: Vec::new(),
        in_p4k_fn: false,
    };
    finder.visit_program(program);

    if finder.sites.is_empty() {
        return Ok((
            Vec::new(),
            DynamicZhStats {
                entries: dynamic_map.len(),
                ..Default::default()
            },
        ));
    }

    finder.sites.sort_by_key(|s| (s.start, s.end));
    let mut insertions = Vec::with_capacity(1 + finder.sites.len() * 2);
    let mut stats = DynamicZhStats {
        entries: dynamic_map.len(),
        ..Default::default()
    };

    let prelude = build_runtime_prelude(dynamic_map)?;
    insertions.push(DynamicInsertion {
        offset: directive_prologue_end(source),
        order: 0,
        text: prelude,
    });

    let mut prev_end = 0usize;
    let mut has_prev = false;
    for site in &finder.sites {
        if has_prev && site.start < prev_end {
            continue;
        }
        let (open, close) = match site.mode {
            HookMode::AsyncRpc(kind) => {
                stats.rpc_sites += 1;
                (
                    "globalThis.__YEXI_ZH_WRAP__((".to_string(),
                    format!("),\"{kind}\")"),
                )
            }
            HookMode::SyncValue(kind) => {
                stats.p4k_sites += 1;
                (
                    format!("globalThis.{DYNAMIC_MARKER}(("),
                    format!("),\"{kind}\")"),
                )
            }
        };
        insertions.push(DynamicInsertion {
            offset: site.start,
            order: 2,
            text: open,
        });
        insertions.push(DynamicInsertion {
            offset: site.end,
            order: 1,
            text: close,
        });
        prev_end = site.end;
        has_prev = true;
    }

    Ok((insertions, stats))
}

/// Attach AST-anchored runtime display localizers onto known RPC client adapters
/// (marketplace catalog/shelves, installed plugins, onboarding personas, user plan text,
/// quota summary) and the `project-4k-mode-copy` Mendel experiment object inside `main.js`.
///
/// Only translates exact whitelisted UI display fields — never touches IDs, queries,
/// user conversations, AI outputs, or arbitrary DOM nodes. Immediately re-parses with
/// `oxc_parser` to guarantee zero syntax errors.
pub fn patch_main_js(
    source: &str,
    dynamic_map: &BTreeMap<String, String>,
) -> Result<(String, DynamicZhStats)> {
    if source.contains(DYNAMIC_MARKER) {
        return Ok((
            source.to_string(),
            DynamicZhStats {
                entries: dynamic_map.len(),
                already_patched: true,
                ..Default::default()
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
        bail!("解析 main.js 失败（dynamic_zh）：{first}");
    }

    let (mut insertions, stats) = collect_edits_from_program(&parsed.program, source, dynamic_map)?;
    if insertions.is_empty() {
        return Ok((source.to_string(), stats));
    }

    insertions.sort_by_key(|ins| (ins.offset, ins.order));
    let extra: usize = insertions.iter().map(|i| i.text.len()).sum();
    let mut out = String::with_capacity(source.len() + extra);
    let mut cursor = 0usize;
    for ins in insertions {
        out.push_str(&source[cursor..ins.offset]);
        out.push_str(&ins.text);
        cursor = ins.offset;
    }
    out.push_str(&source[cursor..]);

    let verify_alloc = Allocator::default();
    let check = Parser::new(&verify_alloc, &out, SourceType::cjs()).parse();
    if check.fatal_error || !check.diagnostics.is_empty() {
        let first = check
            .diagnostics
            .first()
            .map(ToString::to_string)
            .unwrap_or_else(|| "fatal parser error".into());
        bail!("动态 RPC 汉化改写后 main.js 语法校验失败：{first}");
    }

    Ok((out, stats))
}

fn directive_prologue_end(source: &str) -> usize {
    let trimmed = source.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    let lead = source.len() - trimmed.len();
    for dir in ["'use strict';", "\"use strict\";"] {
        if trimmed.starts_with(dir) {
            return lead + dir.len();
        }
    }
    0
}

fn build_runtime_prelude(dynamic_map: &BTreeMap<String, String>) -> Result<String> {
    let mut json = serde_json::to_string(dynamic_map)?;
    if json.contains('\u{2028}') {
        json = json.replace('\u{2028}', "\\u2028");
    }
    if json.contains('\u{2029}') {
        json = json.replace('\u{2029}', "\\u2029");
    }
    Ok(format!(
        ";(function(){{\
var M={json},has=Object.prototype.hasOwnProperty;\
function tr(s){{if(typeof s!==\"string\")return s;var k=s.trim();if(!k)return s;if(has.call(M,s))return M[s];if(has.call(M,k))return M[k];return s;}}\
function set(o,k,v){{if(!o||typeof o!==\"object\"||o[k]===v)return o;var d=Object.getOwnPropertyDescriptor(o,k);if(!Object.isFrozen(o)&&(!d||(d.writable&&!d.get))){{o[k]=v;return o;}}var c=Object.assign(Object.create(Object.getPrototypeOf(o)),o);c[k]=v;return c;}}\
function tf(o,ks){{if(!o||typeof o!==\"object\")return o;var r=o;for(var i=0;i<ks.length;i++){{var k=ks[i];if(typeof r[k]===\"string\")r=set(r,k,tr(r[k]));}}return r;}}\
function mapArr(a,fn){{if(!Array.isArray(a))return a;var ch=!1,out=a.slice();for(var i=0;i<a.length;i++){{var nv=fn(a[i]);if(nv!==a[i]){{out[i]=nv;ch=!0;}}}}if(!ch)return a;if(!Object.isFrozen(a)){{for(var j=0;j<out.length;j++)a[j]=out[j];return a;}}return out;}}\
function fmtPeriod(p){{var l=String(p||\"\").trim().toLowerCase();if(l===\"weekly\")return\"每周\";if(l===\"daily\")return\"每日\";if(l===\"hourly\")return\"每小时\";if(l===\"monthly\")return\"每月\";if(l===\"5-hour\"||l===\"five-hour\"||l===\"five hour\")return\" 5 小时\";var mh=/^(\\d+)[\\s-]+hours?$/.exec(l);if(mh)return\" \"+mh[1]+\" 小时\";var md=/^(\\d+)[\\s-]+days?$/.exec(l);if(md)return\" \"+md[1]+\" 天\";return\" \"+p.trim()+\" \";}}\
function fmtDur(d){{var s=String(d||\"\").trim();if(!s)return s;if(/^(?:less than a minute|<\\s*1\\s*m(?:in(?:ute)?)?)$/i.test(s))return\"不到 1 分钟\";s=s.replace(/(\\d+)\\s*days?/gi,\"$1 天\").replace(/(\\d+)\\s*hours?/gi,\"$1 小时\").replace(/(\\d+)\\s*(?:minutes?|mins?)/gi,\"$1 分钟\").replace(/(\\d+)\\s*(?:seconds?|secs?)/gi,\"$1 秒\").replace(/\\b(\\d+)d\\b/gi,\"$1 天\").replace(/\\b(\\d+)h\\b/gi,\"$1 小时\").replace(/\\b(\\d+)m\\b/gi,\"$1 分钟\").replace(/\\s*,\\s*|\\s+and\\s+/gi,\" \").replace(/\\s{{2,}}/g,\" \").trim();return s;}}\
function trQuota(s){{if(typeof s!==\"string\")return s;var e=tr(s);if(e!==s)return e;var t=s.trim(),m;\
if((m=/^You have used some of your (.+?) limit,\\s*it will (?:fully )?refresh in (.+?)\\.?$/i.exec(t)))return\"已使用部分\"+fmtPeriod(m[1])+\"限额，将在 \"+fmtDur(m[2])+\"后完全刷新。\";\
if((m=/^You have used (?:all|100%) of your (.+?) limit,\\s*it will (?:fully )?refresh in (.+?)\\.?$/i.exec(t)))return\"已用完\"+fmtPeriod(m[1])+\"限额，将在 \"+fmtDur(m[2])+\"后完全刷新。\";\
if((m=/^You(?:'ve| have) used (\\d+%) of your (.+?) limit,\\s*it will (?:fully )?refresh in (.+?)\\.?$/i.exec(t)))return\"已使用 \"+m[1]+\" 的\"+fmtPeriod(m[2])+\"限额，将在 \"+fmtDur(m[3])+\"后完全刷新。\";\
if((m=/^You have reached your (.+?) limit(?:,|\\.)\\s*(?:it|your limit) will (?:fully )?refresh in (.+?)\\.?$/i.exec(t)))return\"已达到\"+fmtPeriod(m[1])+\"限额，将在 \"+fmtDur(m[2])+\"后刷新。\";\
if((m=/^You have reached your (.+?) limit\\.?$/i.exec(t)))return\"已达到\"+fmtPeriod(m[1])+\"限额。\";\
if((m=/^You have not used any of your (.+?) limit\\.?$/i.exec(t)))return\"尚未消耗\"+fmtPeriod(m[1])+\"限额。\";\
if((m=/^Your (.+?) limit will (?:fully )?refresh in (.+?)\\.?$/i.exec(t)))return fmtPeriod(m[1]).trim()+\"限额将在 \"+fmtDur(m[2])+\"后完全刷新。\";\
if((m=/^(?:Resets|Refreshes) in (.+?)\\.?$/i.exec(t)))return fmtDur(m[1])+\"后刷新\";\
if((m=/^(.+?) Limit Remaining$/i.exec(t)))return fmtPeriod(m[1]).trim()+\"剩余限额\";\
return s;}}\
function trPlugin(p){{if(!p||typeof p!==\"object\")return p;var r=tf(p,[\"description\",\"shortDescription\",\"tagline\",\"summary\"]);if(r.manifest&&typeof r.manifest===\"object\")r=set(r,\"manifest\",tf(r.manifest,[\"description\",\"shortDescription\"]));return r;}}\
function trGroup(g){{return tf(g,[\"displayName\",\"description\",\"title\"]);}}\
function trQuotaObj(q){{if(!q||typeof q!==\"object\")return q;var r=q;if(typeof r.description===\"string\")r=set(r,\"description\",trQuota(r.description));if(Array.isArray(r.groups))r=set(r,\"groups\",mapArr(r.groups,function(g){{if(!g||typeof g!==\"object\")return g;var ng=g;if(typeof ng.displayName===\"string\")ng=set(ng,\"displayName\",trQuota(ng.displayName));if(typeof ng.description===\"string\")ng=set(ng,\"description\",trQuota(ng.description));if(Array.isArray(ng.buckets))ng=set(ng,\"buckets\",mapArr(ng.buckets,function(b){{if(!b||typeof b!==\"object\")return b;var nb=b;if(typeof nb.displayName===\"string\")nb=set(nb,\"displayName\",trQuota(nb.displayName));if(typeof nb.description===\"string\")nb=set(nb,\"description\",trQuota(nb.description));return nb;}}));return ng;}}));return r;}}\
function trTier(t){{return tf(t,[\"upgradeSubscriptionText\",\"upgradeButtonText\"]);}}\
function trPersona(p){{if(!p||typeof p!==\"object\")return p;var r=tf(p,[\"displayName\",\"description\"]);if(Array.isArray(r.suggestions))r=set(r,\"suggestions\",mapArr(r.suggestions,function(sg){{return tf(sg,[\"label\"]);}}));return r;}}\
globalThis.{DYNAMIC_MARKER}=function(v,kind){{try{{if(!v||typeof v!==\"object\")return v;var r=v;\
if(kind===\"marketplace\"){{if(Array.isArray(r.groups))r=set(r,\"groups\",mapArr(r.groups,trGroup));if(Array.isArray(r.customizations))r=set(r,\"customizations\",mapArr(r.customizations,trPlugin));if(r.customization)r=set(r,\"customization\",trPlugin(r.customization));if(Array.isArray(r.featured))r=set(r,\"featured\",mapArr(r.featured,function(f){{return tf(f,[\"eyebrow\",\"title\",\"description\"]);}}));if(Array.isArray(r.bundles))r=set(r,\"bundles\",mapArr(r.bundles,trGroup));if(Array.isArray(r.plugins))r=set(r,\"plugins\",mapArr(r.plugins,trPlugin));if(r.plugin)r=set(r,\"plugin\",trPlugin(r.plugin));return r;}}\
if(kind===\"quota\"){{r=trQuotaObj(r);if(r.quotaSummary)r=set(r,\"quotaSummary\",trQuotaObj(r.quotaSummary));if(r.response){{var nr=trQuotaObj(r.response);if(nr.quotaSummary)nr=set(nr,\"quotaSummary\",trQuotaObj(nr.quotaSummary));r=set(r,\"response\",nr);}}return r;}}\
if(kind===\"user\"){{if(r.userTier)r=set(r,\"userTier\",trTier(r.userTier));if(r.userStatus&&r.userStatus.userTier)r=set(r,\"userStatus\",set(r.userStatus,\"userTier\",trTier(r.userStatus.userTier)));if(r.currentTier)r=set(r,\"currentTier\",trTier(r.currentTier));if(r.paidTier)r=set(r,\"paidTier\",trTier(r.paidTier));if(Array.isArray(r.allowedTiers))r=set(r,\"allowedTiers\",mapArr(r.allowedTiers,trTier));return r;}}\
if(kind===\"personas\"){{if(Array.isArray(r.personas))r=set(r,\"personas\",mapArr(r.personas,trPersona));if(r.customPersona)r=set(r,\"customPersona\",trPersona(r.customPersona));if(Array.isArray(r.customizations))r=set(r,\"customizations\",mapArr(r.customizations,trPlugin));return r;}}\
if(kind===\"p4k\"){{if(r.project4k)r=set(r,\"project4k\",tf(r.project4k,[\"title\",\"description\"]));if(r[\"default\"])r=set(r,\"default\",tf(r[\"default\"],[\"title\",\"description\"]));return r;}}\
return r;}}catch(_){{return v;}}}};\
globalThis.__YEXI_ZH_WRAP__=function(fn,kind){{if(typeof fn!==\"function\")return fn;return function(){{var res;try{{res=fn.apply(this,arguments);}}catch(err){{return Promise.reject(err);}}return Promise.resolve(res).then(function(val){{return globalThis.{DYNAMIC_MARKER}(val,kind);}});}};}};\
}})();\n"
    ))
}

#[derive(Debug, Clone, Copy)]
enum HookMode {
    AsyncRpc(&'static str),
    SyncValue(&'static str),
}

#[derive(Debug, Clone, Copy)]
struct HookSite {
    start: usize,
    end: usize,
    mode: HookMode,
}

struct HookFinder {
    sites: Vec<HookSite>,
    in_p4k_fn: bool,
}

impl<'a> Visit<'a> for HookFinder {
    fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
        let prev = self.in_p4k_fn;
        if !prev && body.span.size() < 4096 && body_contains_string(body, "project-4k-mode-copy") {
            self.in_p4k_fn = true;
        }
        walk::walk_function_body(self, body);
        self.in_p4k_fn = prev;
    }

    fn visit_object_property(&mut self, prop: &ObjectProperty<'a>) {
        if !prop.shorthand
            && prop.value.span().start > prop.key.span().end
            && let Some(key) = prop_key_name(&prop.key)
            && let Some(kind) = rpc_method_kind(key)
            && is_async_fn_expr(&prop.value)
        {
            let sp = prop.value.span();
            self.sites.push(HookSite {
                start: sp.start as usize,
                end: sp.end as usize,
                mode: HookMode::AsyncRpc(kind),
            });
            return;
        }
        walk::walk_object_property(self, prop);
    }

    fn visit_object_expression(&mut self, obj: &ObjectExpression<'a>) {
        if self.in_p4k_fn && obj_has_keys(obj, &["project4k", "default"]) {
            let sp = obj.span;
            self.sites.push(HookSite {
                start: sp.start as usize,
                end: sp.end as usize,
                mode: HookMode::SyncValue("p4k"),
            });
            return;
        }
        walk::walk_object_expression(self, obj);
    }
}

fn rpc_method_kind(name: &str) -> Option<&'static str> {
    match name {
        "searchMarketplace"
        | "getMarketplaceFeatured"
        | "getMarketplaceCustomization"
        | "getMarketplaceBundles"
        | "getAllPlugins"
        | "getPlugin"
        | "getBuildWithGooglePlugins"
        | "getAvailableCascadePlugins"
        | "listRemotePlugins" => Some("marketplace"),
        "getOnboardingPersonas" => Some("personas"),
        "getUserStatus" | "loadCodeAssist" => Some("user"),
        "retrieveUserQuotaSummary" | "claimBankedQuotaReset" => Some("quota"),
        _ => None,
    }
}

fn is_async_fn_expr(expr: &Expression<'_>) -> bool {
    match expr.without_parentheses() {
        Expression::ArrowFunctionExpression(a) => a.r#async,
        Expression::FunctionExpression(f) => f.r#async,
        _ => false,
    }
}

fn prop_key_name<'a>(key: &'a PropertyKey<'a>) -> Option<&'a str> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str()),
        PropertyKey::StaticStringLiteral(s) => s.value.as_str(),
        _ => None,
    }
}

fn obj_has_keys(obj: &ObjectExpression<'_>, required: &[&str]) -> bool {
    required.iter().all(|want| {
        obj.properties.iter().any(|pk| {
            matches!(pk, ObjectPropertyKind::ObjectProperty(p) if prop_key_name(&p.key) == Some(*want))
        })
    })
}

fn body_contains_string(body: &FunctionBody<'_>, target: &str) -> bool {
    struct StrFinder<'s> {
        target: &'s str,
        found: bool,
    }
    impl Visit<'_> for StrFinder<'_> {
        fn visit_string_literal(&mut self, it: &oxc_ast::ast::StringLiteral<'_>) {
            if it.value.as_str() == Some(self.target) {
                self.found = true;
            }
        }
    }
    let mut f = StrFinder {
        target,
        found: false,
    };
    f.visit_function_body(body);
    f.found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_rpc_adapters_and_p4k_object_after_use_strict() {
        let src = r#"'use strict';
const svc = {
  searchMarketplace: async w => ({ groups: [{ displayName: "Build with Google" }] }),
  retrieveUserQuotaSummary: async () => ({ response: { groups: [] } }),
  getUserStatus: async () => ({ userStatus: { userTier: { description: "Google AI Ultra", upgradeSubscriptionText: "You are subscribed to the best Google AI plan." } } }),
  unrelatedMethod: async () => 42,
};
const cpc = () => {
  const raw = bk("project-4k-mode-copy");
  const d = JSON.parse(raw);
  return { project4k: xpa(d.project4k), default: xpa(d["default"]) };
};
"#;
        let mut map = BTreeMap::new();
        map.insert("Build with Google".into(), "基于 Google 构建".into());
        let (patched, stats) = patch_main_js(src, &map).unwrap();
        assert!(patched.starts_with("'use strict';;(function(){"));
        assert_eq!(stats.rpc_sites, 3);
        assert_eq!(stats.p4k_sites, 1);
        assert!(patched.contains(r#"__YEXI_ZH_WRAP__((async w =>"#));
        assert!(patched.contains(r#""marketplace")"#));
        assert!(patched.contains(r#""quota")"#));
        assert!(patched.contains(r#""user")"#));
        assert!(patched.contains(r#"__YEXI_ZH_DYN__(({ project4k:"#));
        assert!(patched.contains(r#"unrelatedMethod: async () => 42"#));

        // Idempotent
        let (patched2, stats2) = patch_main_js(&patched, &map).unwrap();
        assert!(stats2.already_patched);
        assert_eq!(patched2, patched);
    }
}
