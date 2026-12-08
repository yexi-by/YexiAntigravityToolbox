//! In-place, equal-length rewrite of the CAPTCHA / anti-bot refusal clauses compiled into
//! `language_server.exe` as plain prompt-template text. The file length never changes.
//!
//! The stock and replacement texts live in `dict/prompt_rules.json` (embedded at build time).
//! Every copy is located by exact byte match and must match exactly once, otherwise nothing is
//! written. The escaped copy of the main rule (Go template text with `\"` quotes) is derived from
//! the main rule at runtime so the two can never drift apart.

use std::path::Path;

use anyhow::{Context, Result, bail};
use memchr::memmem;
use serde::{Deserialize, Serialize};

use crate::lossless::write_range_in_place;

/// Chunk size (2 MiB) for cache-friendly single-DRAM-pass multi-pattern scanning across
/// `language_server.exe` (~200+ MiB). Every pattern's `memmem::Finder` runs over the same hot
/// 2 MiB slice before advancing, cutting DRAM traffic by 12x compared to sequential whole-file scans.
const SCAN_CHUNK_BYTES: usize = 2 * 1024 * 1024;

fn default_max_hits() -> usize {
    1
}

/// One copy (or bounded set of identical compiled copies) of a rule inside `language_server.exe`.
#[derive(Debug, Clone, Deserialize)]
pub struct RulePatch {
    /// Stable identifier stored in receipts.
    #[serde(default)]
    pub id: String,
    /// Human-readable name shown on the status card.
    pub label: String,
    /// Exact stock text of this copy.
    pub find: String,
    /// Equal-length replacement text.
    pub replace: String,
    /// Maximum allowed identical binary copies (defaults to `1`; e.g. Go constants inlined into
    /// multiple prompt variants may allow up to `3`). Exceeding this or mixing stock + allowed
    /// states is treated as `Ambiguous` and aborts before writing.
    #[serde(default = "default_max_hits")]
    pub max_hits: usize,
}

/// All configured rule groups, in the order they are reported and restored.
#[derive(Debug, Clone)]
pub struct RuleSet {
    pub rules: Vec<RulePatch>,
}

/// Result of scanning a binary for one copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleState {
    /// The stock text is present.
    Stock,
    /// The replacement text is present.
    Allowed,
    /// Neither text was found (version drift, or partially patched by hand).
    Missing,
    /// The stock or replacement text occurs ambiguously; rewriting is unsafe.
    Ambiguous(usize),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct RuleStats {
    pub stock: usize,
    pub allowed: usize,
    pub missing: usize,
    pub ambiguous: usize,
}

impl RuleStats {
    pub fn total(&self) -> usize {
        self.stock + self.allowed + self.missing + self.ambiguous
    }

    pub fn fully_allowed(&self) -> bool {
        self.total() > 0 && self.allowed == self.total()
    }

    pub fn any_allowed(&self) -> bool {
        self.allowed > 0
    }
}

/// One in-place mutation actually written to disk, carrying both the bytes written and the
/// exact prior bytes so a subsequent failure can roll back symmetrically in either direction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleMutation {
    pub id: String,
    pub offset: usize,
    pub written: Vec<u8>,
    pub previous: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AllowOutcome {
    /// Rule IDs currently in the allowed state after the operation (already allowed + rewritten).
    pub active: Vec<String>,
    /// Human-readable labels corresponding to `active`.
    pub active_labels: Vec<String>,
    /// Rule IDs not found in the binary (skipped).
    pub skipped: Vec<String>,
    /// Exact byte mutations newly written to disk in this call.
    pub mutations: Vec<RuleMutation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LocatedState {
    Stock(Vec<usize>),
    Allowed(Vec<usize>),
    Missing,
    Ambiguous(usize),
}

impl LocatedState {
    fn as_rule_state(&self) -> RuleState {
        match self {
            LocatedState::Stock(_) => RuleState::Stock,
            LocatedState::Allowed(_) => RuleState::Allowed,
            LocatedState::Missing => RuleState::Missing,
            LocatedState::Ambiguous(n) => RuleState::Ambiguous(*n),
        }
    }
}

/// Reusable result of scanning a binary once for every rule in a [`RuleSet`].
/// Allows callers such as `patcher::apply` to inspect, validate, and apply/restore without
/// re-scanning the ~200+ MiB binary.
#[derive(Debug, Clone)]
pub struct ScannedRules<'a> {
    entries: Vec<(&'a RulePatch, LocatedState)>,
    pub stats: RuleStats,
}

impl<'a> ScannedRules<'a> {
    pub fn rows(&self) -> Vec<(&'a RulePatch, RuleState)> {
        self.entries
            .iter()
            .map(|(r, st)| (*r, st.as_rule_state()))
            .collect()
    }
}

fn escape_go_template(text: &str) -> String {
    text.replace('"', "\\\"")
}

pub fn load_rules() -> Result<RuleSet> {
    let raw = include_bytes!("../dict/prompt_rules.json");
    let map: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(raw).context("内置 prompt_rules.json 无法解析")?;
    let get = |id: &str| -> Result<RulePatch> {
        let v = map
            .get(id)
            .with_context(|| format!("内置 prompt_rules.json 缺少条目 {id}"))?;
        let r: RulePatch = serde_json::from_value(v.clone())
            .with_context(|| format!("内置 prompt_rules.json 条目 {id} 格式无效"))?;
        let r = RulePatch {
            id: id.to_string(),
            ..r
        };
        if r.find.len() != r.replace.len() {
            bail!(
                "prompt_rules.json 条目 {id} 原文与替换文字字节长度不一致（{} vs {}）",
                r.find.len(),
                r.replace.len()
            );
        }
        if r.find.as_bytes() == r.replace.as_bytes() {
            bail!("prompt_rules.json 条目 {id} 的替换文字与原文相同");
        }
        if r.max_hits == 0 {
            bail!("prompt_rules.json 条目 {id} 的 max_hits 必须 >= 1");
        }
        Ok(r)
    };

    let main = get("main")?;
    let main_escaped = RulePatch {
        id: "main_escaped".into(),
        label: "转义副本".into(),
        find: escape_go_template(&main.find),
        replace: escape_go_template(&main.replace),
        max_hits: main.max_hits,
    };

    Ok(RuleSet {
        rules: vec![
            main,
            main_escaped,
            get("subagent")?,
            get("browser")?,
            get("browser_delegate")?,
            get("desktop")?,
        ],
    })
}

fn find_all(data: &[u8], needle: &[u8]) -> Vec<usize> {
    if needle.is_empty() || needle.len() > data.len() {
        return Vec::new();
    }
    memmem::find_iter(data, needle).collect()
}

fn classify_hits(stock: Vec<usize>, allowed: Vec<usize>, max_hits: usize) -> LocatedState {
    let limit = max_hits.max(1);
    match (stock.len(), allowed.len()) {
        (0, 0) => LocatedState::Missing,
        (s, 0) if s <= limit => LocatedState::Stock(stock),
        (0, a) if a <= limit => LocatedState::Allowed(allowed),
        (s, a) => LocatedState::Ambiguous(s + a),
    }
}

fn locate_rule(data: &[u8], rule: &RulePatch) -> LocatedState {
    let stock = find_all(data, rule.find.as_bytes());
    let allowed = find_all(data, rule.replace.as_bytes());
    classify_hits(stock, allowed, rule.max_hits)
}

pub fn rule_state(data: &[u8], rule: &RulePatch) -> RuleState {
    locate_rule(data, rule).as_rule_state()
}

/// Scan `data` once in cache-sized overlapping chunks for all `find` and `replace` needles in
/// `rules`, returning exact match offsets and aggregate stats.
pub fn scan<'a>(data: &[u8], rules: &'a RuleSet) -> ScannedRules<'a> {
    scan_with_chunk_size(data, rules, SCAN_CHUNK_BYTES)
}

fn scan_with_chunk_size<'a>(data: &[u8], rules: &'a RuleSet, chunk_size: usize) -> ScannedRules<'a> {
    let n = rules.rules.len();
    let mut stock_hits: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut allowed_hits: Vec<Vec<usize>> = vec![Vec::new(); n];

    let mut max_needle = 0usize;
    let finders: Vec<(memmem::Finder<'_>, memmem::Finder<'_>)> = rules
        .rules
        .iter()
        .map(|r| {
            max_needle = max_needle.max(r.find.len()).max(r.replace.len());
            (
                memmem::Finder::new(r.find.as_bytes()),
                memmem::Finder::new(r.replace.as_bytes()),
            )
        })
        .collect();

    if !data.is_empty() && max_needle > 0 && chunk_size > 0 {
        let overlap = max_needle.saturating_sub(1);
        let mut start = 0usize;
        while start < data.len() {
            let step_end = (start + chunk_size).min(data.len());
            let slice_end = (step_end + overlap).min(data.len());
            let slice = &data[start..slice_end];
            let accept_limit = step_end - start;

            for (i, (f_stock, f_allowed)) in finders.iter().enumerate() {
                for rel in f_stock.find_iter(slice) {
                    if rel < accept_limit {
                        stock_hits[i].push(start + rel);
                    }
                }
                for rel in f_allowed.find_iter(slice) {
                    if rel < accept_limit {
                        allowed_hits[i].push(start + rel);
                    }
                }
            }
            start = step_end;
        }
    }

    let mut stats = RuleStats::default();
    let mut entries = Vec::with_capacity(n);
    for (rule, (s_hits, a_hits)) in rules
        .rules
        .iter()
        .zip(stock_hits.into_iter().zip(allowed_hits))
    {
        let loc = classify_hits(s_hits, a_hits, rule.max_hits);
        match loc.as_rule_state() {
            RuleState::Stock => stats.stock += 1,
            RuleState::Allowed => stats.allowed += 1,
            RuleState::Missing => stats.missing += 1,
            RuleState::Ambiguous(_) => stats.ambiguous += 1,
        }
        entries.push((rule, loc));
    }

    ScannedRules { entries, stats }
}

pub fn inspect<'a>(
    data: &[u8],
    rules: &'a RuleSet,
) -> (Vec<(&'a RulePatch, RuleState)>, RuleStats) {
    let scanned = scan(data, rules);
    let stats = scanned.stats;
    (scanned.rows(), stats)
}

/// Equal-length rewrite using a precomputed [`ScannedRules`] result (zero extra binary scan).
pub fn allow_scanned(server: &Path, scanned: &ScannedRules<'_>) -> Result<AllowOutcome> {
    let mut plan: Vec<(&RulePatch, &[usize])> = Vec::new();
    let mut outcome = AllowOutcome::default();

    for (rule, loc) in &scanned.entries {
        match loc {
            LocatedState::Stock(offs) => {
                plan.push((rule, offs.as_slice()));
                outcome.active.push(rule.id.clone());
                outcome.active_labels.push(rule.label.clone());
            }
            LocatedState::Allowed(_) => {
                outcome.active.push(rule.id.clone());
                outcome.active_labels.push(rule.label.clone());
            }
            LocatedState::Missing => outcome.skipped.push(rule.id.clone()),
            LocatedState::Ambiguous(n) => bail!(
                "规则副本「{}」（{}）在 language_server.exe 中命中 {n} 处，已中止以避免误改",
                rule.label,
                rule.id
            ),
        }
    }

    for (rule, offs) in plan {
        for &off in offs {
            let written = rule.replace.as_bytes().to_vec();
            let previous = rule.find.as_bytes().to_vec();
            if let Err(err) = write_range_in_place(server, off, &written) {
                let _ = rollback_mutations(server, &outcome.mutations);
                return Err(err);
            }
            outcome.mutations.push(RuleMutation {
                id: rule.id.clone(),
                offset: off,
                written,
                previous,
            });
        }
    }
    Ok(outcome)
}

/// Equal-length rewrite of every stock copy. Copies already in the allowed state are left
/// untouched; copies not found are skipped and reported in `AllowOutcome::skipped`.
/// Returns `Err` on any ambiguous match (before writing) or I/O error (rolling back any earlier
/// writes in this call).
pub fn allow_all(server: &Path, data: &[u8], rules: &RuleSet) -> Result<AllowOutcome> {
    let scanned = scan(data, rules);
    allow_scanned(server, &scanned)
}

/// Equal-length restore using a precomputed [`ScannedRules`] result (zero extra binary scan).
pub fn restore_scanned(server: &Path, scanned: &ScannedRules<'_>) -> Result<Vec<RuleMutation>> {
    let mut plan: Vec<(&RulePatch, &[usize])> = Vec::new();
    for (rule, loc) in &scanned.entries {
        match loc {
            LocatedState::Allowed(offs) => plan.push((rule, offs.as_slice())),
            LocatedState::Stock(_) | LocatedState::Missing => {}
            LocatedState::Ambiguous(n) => bail!(
                "规则副本「{}」（{}）在 language_server.exe 中命中 {n} 处，已中止还原以避免误改",
                rule.label,
                rule.id
            ),
        }
    }

    let mut mutations = Vec::new();
    for (rule, offs) in plan {
        for &off in offs {
            let written = rule.find.as_bytes().to_vec();
            let previous = rule.replace.as_bytes().to_vec();
            if let Err(err) = write_range_in_place(server, off, &written) {
                let _ = rollback_mutations(server, &mutations);
                return Err(err);
            }
            mutations.push(RuleMutation {
                id: rule.id.clone(),
                offset: off,
                written,
                previous,
            });
        }
    }
    Ok(mutations)
}

/// Equal-length restore of every allowed copy back to the stock text.
/// Returns the exact mutations written to disk (empty when already stock).
/// Fails on any ambiguous match before writing, and rolls back earlier writes on I/O error.
pub fn restore_all(server: &Path, data: &[u8], rules: &RuleSet) -> Result<Vec<RuleMutation>> {
    let scanned = scan(data, rules);
    restore_scanned(server, &scanned)
}

/// Revert a set of in-place mutations in reverse order back to their exact prior bytes.
pub fn rollback_mutations(server: &Path, mutations: &[RuleMutation]) -> Result<()> {
    for m in mutations.iter().rev() {
        write_range_in_place(server, m.offset, &m.previous)?;
    }
    Ok(())
}

/// Apply already-verified mutations onto an in-memory binary buffer to keep it in sync with disk.
pub fn apply_mutations_to_buffer(buf: &mut [u8], mutations: &[RuleMutation]) {
    for m in mutations {
        let end = m.offset + m.written.len();
        if end <= buf.len() {
            buf[m.offset..end].copy_from_slice(&m.written);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_rules_are_equal_length_and_distinct() {
        let rs = load_rules().unwrap();
        assert_eq!(rs.rules.len(), 6);
        for r in &rs.rules {
            assert_eq!(r.find.len(), r.replace.len(), "{}", r.id);
            assert_ne!(r.find, r.replace, "{}", r.id);
            assert!(r.max_hits >= 1, "{}", r.id);
        }
        let main = &rs.rules[0];
        let escaped = &rs.rules[1];
        assert!(escaped.find.contains("\\\"verify you are human\\\""));
        assert_eq!(
            escaped.find.matches("\\\"").count(),
            main.find.matches('"').count()
        );
    }

    #[test]
    fn detects_stock_allowed_missing_and_ambiguous() {
        let rs = load_rules().unwrap();
        let main = &rs.rules[0];
        let mut bin = b"HEADER".to_vec();
        bin.extend_from_slice(main.find.as_bytes());
        bin.extend_from_slice(b"_MID_");
        bin.extend_from_slice(rs.rules[2].replace.as_bytes());
        bin.extend_from_slice(b"_TAIL");
        let (rows, stats) = inspect(&bin, &rs);
        assert_eq!(rows[0].1, RuleState::Stock);
        assert_eq!(rows[2].1, RuleState::Allowed);
        assert_eq!(rows[3].1, RuleState::Missing);
        assert_eq!(stats.stock, 1);
        assert_eq!(stats.allowed, 1);
        assert_eq!(stats.missing, rs.rules.len() - 2);
        assert!(stats.any_allowed());
        assert!(!stats.fully_allowed());

        let mut dup = b"HEADER".to_vec();
        dup.extend_from_slice(main.find.as_bytes());
        dup.extend_from_slice(main.find.as_bytes());
        assert_eq!(
            rule_state(&dup, main),
            RuleState::Ambiguous(2),
            "stock text appearing twice must refuse to patch"
        );

        let mut mixed = b"HEADER".to_vec();
        mixed.extend_from_slice(main.find.as_bytes());
        mixed.extend_from_slice(main.replace.as_bytes());
        assert_eq!(
            rule_state(&mixed, main),
            RuleState::Ambiguous(2),
            "stock and replacement both appearing must be treated as ambiguous"
        );
    }

    #[test]
    fn multi_copy_rule_rewrites_and_restores_all_copies_within_max_hits() {
        let rs = load_rules().unwrap();
        let desktop = rs.rules.iter().find(|r| r.id == "desktop").unwrap();
        assert_eq!(desktop.max_hits, 3);

        let mut bin = b"A_".to_vec();
        for _ in 0..3 {
            bin.extend_from_slice(desktop.find.as_bytes());
            bin.extend_from_slice(b"_SEP_");
        }
        assert_eq!(rule_state(&bin, desktop), RuleState::Stock);

        let path = std::env::temp_dir().join(format!(
            "yexi-prompt-rules-multi-{}.bin",
            std::process::id()
        ));
        std::fs::write(&path, &bin).unwrap();

        let out = allow_all(&path, &bin, &rs).unwrap();
        assert_eq!(out.active, vec!["desktop".to_string()]);
        assert_eq!(out.mutations.len(), 3);
        let after = std::fs::read(&path).unwrap();
        assert_eq!(after.len(), bin.len());
        assert_eq!(rule_state(&after, desktop), RuleState::Allowed);

        let restored = restore_all(&path, &after, &rs).unwrap();
        assert_eq!(restored.len(), 3);
        assert_eq!(std::fs::read(&path).unwrap(), bin);

        // 4 copies (> max_hits=3) must be treated as ambiguous
        let mut too_many = bin.clone();
        too_many.extend_from_slice(desktop.find.as_bytes());
        assert_eq!(rule_state(&too_many, desktop), RuleState::Ambiguous(4));

        // Mixed stock + allowed copies must be treated as ambiguous
        let mut mixed = desktop.find.as_bytes().to_vec();
        mixed.extend_from_slice(desktop.replace.as_bytes());
        assert_eq!(rule_state(&mixed, desktop), RuleState::Ambiguous(2));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn escaped_copy_matches_go_template_form() {
        let rs = load_rules().unwrap();
        let mut bin = Vec::new();
        bin.extend_from_slice(b"- ");
        bin.extend_from_slice(rs.rules[1].find.as_bytes());
        bin.extend_from_slice(b"\n{{- end }}");
        assert_eq!(rule_state(&bin, &rs.rules[1]), RuleState::Stock);
    }

    #[test]
    fn rollback_is_symmetric_for_both_allow_and_restore() {
        let rs = load_rules().unwrap();
        let mut bin = b"HDR".to_vec();
        bin.extend_from_slice(rs.rules[0].find.as_bytes());
        bin.extend_from_slice(b"_SEP_");
        bin.extend_from_slice(rs.rules[2].replace.as_bytes());
        bin.extend_from_slice(b"TAIL");

        let path = std::env::temp_dir().join(format!(
            "yexi-prompt-rules-rb-{}.bin",
            std::process::id()
        ));
        std::fs::write(&path, &bin).unwrap();

        // Allow only rewrites rule[0] (rule[2] was already allowed).
        let out = allow_all(&path, &bin, &rs).unwrap();
        assert_eq!(out.mutations.len(), 1);
        assert_eq!(out.mutations[0].id, "main");
        let after_allow = std::fs::read(&path).unwrap();
        assert_ne!(after_allow, bin);

        // Rolling back allow restores exact original state (rule[0] stock, rule[2] still allowed).
        rollback_mutations(&path, &out.mutations).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bin);

        // Restore only rewrites rule[2] back to stock; rolling it back re-allows rule[2].
        let restored = restore_all(&path, &bin, &rs).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].id, "subagent");
        assert_ne!(std::fs::read(&path).unwrap(), bin);
        rollback_mutations(&path, &restored).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bin);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn chunked_scan_finds_needles_crossing_chunk_boundaries_without_duplicates() {
        let rs = load_rules().unwrap();
        let mut bin = vec![b'X'; 500];
        let mut expected_offsets = Vec::new();
        for (i, rule) in rs.rules.iter().enumerate() {
            expected_offsets.push(bin.len());
            if i % 2 == 0 {
                bin.extend_from_slice(rule.find.as_bytes());
            } else {
                bin.extend_from_slice(rule.replace.as_bytes());
            }
            bin.extend_from_slice(&[b'Y'; 137]);
        }
        // Use a tiny chunk size (64 bytes, smaller than every needle!) to stress boundary overlaps.
        let scanned = scan_with_chunk_size(&bin, &rs, 64);
        assert_eq!(scanned.stats.stock, 3);
        assert_eq!(scanned.stats.allowed, 3);
        assert_eq!(scanned.stats.missing, 0);
        assert_eq!(scanned.stats.ambiguous, 0);
        for (i, (_, loc)) in scanned.entries.iter().enumerate() {
            let offs = match loc {
                LocatedState::Stock(v) | LocatedState::Allowed(v) => v,
                other => panic!("unexpected state at {i}: {other:?}"),
            };
            assert_eq!(offs, &vec![expected_offsets[i]], "rule {i}");
        }
    }
}
