use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{Result, bail};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrayExpression, ArrayExpressionElement, ArrowFunctionBody, AssignmentExpression,
    AssignmentOperator, AssignmentTarget, BinaryExpression, BinaryOperator, BindingPattern,
    BindingProperty, CallExpression, Expression, FormalParameters, Function, FunctionBody,
    MemberExpression, NewExpression, ObjectExpression, ObjectMethodKind, ObjectPropertyKind,
    Program, PropertyKey, Statement, StringLiteral, SwitchStatement, TemplateLiteral,
    VariableDeclarator,
};
use oxc_ast_visit::Visit;
use oxc_ast_visit::walk;
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};

use crate::dict::{Dictionary, split_template_dst_parts};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Web,
    Desktop,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Desktop => "desktop",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateShape {
    String,
    Template,
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub start: usize,
    pub end: usize,
    pub text: String,
    pub shape: CandidateShape,
    pub kind: &'static str,
    pub priority: u8,
    /// Expression byte spans for `Template` candidates (in original source).
    pub expr_spans: Vec<(usize, usize)>,
    /// When `true`, inserts `,label:<encoded>` at `(start, end)` before `}` instead of replacing a string literal.
    /// Used for `{ screen: "Appearance" }` route-table entries where `screen` must remain untouched.
    pub insert_label_prop: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PatchStats {
    pub candidates: usize,
    pub translated: usize,
    pub skipped_known: usize,
    pub untranslated: usize,
}

/// Extract AST-verified UI display candidates from an already-parsed `Program`.
pub fn extract_from_program(program: &Program<'_>, scope: Scope) -> Vec<Candidate> {
    let react_ident = match scope {
        Scope::Web => detect_react_ident(program),
        Scope::Desktop => None,
    };

    let mut collector = Collector {
        scope,
        react_ident,
        by_span: HashMap::new(),
    };
    collector.visit_program(program);

    let mut list: Vec<Candidate> = collector.by_span.into_values().collect();
    list.sort_by_key(|c| (c.start, c.end));
    list
}

/// Extract AST-verified UI display candidates from a JS source file.
pub fn extract(source: &str, scope: Scope, is_module: bool) -> Result<Vec<Candidate>> {
    let allocator = Allocator::default();
    let source_type = if is_module {
        SourceType::mjs()
    } else {
        SourceType::cjs()
    };
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        let first = parsed
            .diagnostics
            .first()
            .map(ToString::to_string)
            .unwrap_or_else(|| "fatal parser error".into());
        bail!("JS 解析失败：{first}");
    }

    Ok(extract_from_program(&parsed.program, scope))
}

/// Span replacement `(start, end, replacement_text)` in original source bytes.
pub type TextEdit = (usize, usize, String);

/// Collect deduplicated, non-overlapping UI translation edits from an already-parsed `Program`,
/// optionally recording matched `exact` and `templates` keys for coverage verification.
pub fn collect_edits_from_program(
    program: &Program<'_>,
    source: &str,
    scope: Scope,
    dict: &Dictionary,
    mut used_exact: Option<&mut BTreeSet<String>>,
    mut used_templates: Option<&mut BTreeSet<String>>,
) -> Result<(Vec<TextEdit>, PatchStats)> {
    let candidates = extract_from_program(program, scope);
    let mut stats = PatchStats {
        candidates: candidates.len(),
        ..Default::default()
    };

    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let scope_str = scope.as_str();

    for cand in &candidates {
        match cand.shape {
            CandidateShape::String => {
                if let Some(ref mut used) = used_exact
                    && dict.exact.contains_key(&cand.text)
                {
                    used.insert(cand.text.clone());
                }
                if let Some(tr) = dict.lookup_exact(&cand.text, scope_str, cand.kind) {
                    if tr != cand.text {
                        let repl = if cand.insert_label_prop {
                            let prefix = if source[..cand.start].trim_end().ends_with(',') {
                                "label:"
                            } else {
                                ",label:"
                            };
                            format!("{prefix}{}", encode_js_string(tr))
                        } else {
                            encode_js_string(tr)
                        };
                        edits.push((cand.start, cand.end, repl));
                        stats.translated += 1;
                    } else {
                        stats.skipped_known += 1;
                    }
                } else if dict.skip.contains(&cand.text) {
                    stats.skipped_known += 1;
                } else {
                    stats.untranslated += 1;
                }
            }
            CandidateShape::Template => {
                if let Some(ref mut used) = used_templates
                    && dict.templates.contains_key(&cand.text)
                {
                    used.insert(cand.text.clone());
                }
                if let Some(tr) = dict.lookup_template(&cand.text, scope_str, cand.kind) {
                    if tr != cand.text {
                        let rendered = render_js_template(source, tr, &cand.expr_spans)?;
                        edits.push((cand.start, cand.end, rendered));
                        stats.translated += 1;
                    } else {
                        stats.skipped_known += 1;
                    }
                } else if dict.skip.contains(&cand.text) {
                    stats.skipped_known += 1;
                } else {
                    stats.untranslated += 1;
                }
            }
        }
    }

    let top = filter_non_overlapping_edits(&mut edits)?;
    Ok((top, stats))
}

/// Patch JS source using verified dictionary entries and immediately re-parse
/// the output with `oxc_parser` to guarantee zero syntax errors.
pub fn patch(
    source: &str,
    scope: Scope,
    is_module: bool,
    dict: &Dictionary,
) -> Result<(String, PatchStats)> {
    patch_with_usage(source, scope, is_module, dict, None, None)
}

/// Like [`patch`], additionally recording matched `exact` and `templates` keys in a single parse.
pub fn patch_with_usage(
    source: &str,
    scope: Scope,
    is_module: bool,
    dict: &Dictionary,
    used_exact: Option<&mut BTreeSet<String>>,
    used_templates: Option<&mut BTreeSet<String>>,
) -> Result<(String, PatchStats)> {
    let allocator = Allocator::default();
    let source_type = if is_module {
        SourceType::mjs()
    } else {
        SourceType::cjs()
    };
    let parsed = Parser::new(&allocator, source, source_type).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        let first = parsed
            .diagnostics
            .first()
            .map(ToString::to_string)
            .unwrap_or_else(|| "fatal parser error".into());
        bail!("JS 解析失败：{first}");
    }

    let (edits, stats) = collect_edits_from_program(
        &parsed.program,
        source,
        scope,
        dict,
        used_exact,
        used_templates,
    )?;

    if edits.is_empty() {
        return Ok((source.to_string(), stats));
    }

    let patched = apply_sorted_edits(source, &edits);

    // Mandatory syntax verification on the patched file.
    let verify_alloc = Allocator::default();
    let check = Parser::new(&verify_alloc, &patched, source_type).parse();
    if check.fatal_error || !check.diagnostics.is_empty() {
        let first = check
            .diagnostics
            .first()
            .map(ToString::to_string)
            .unwrap_or_else(|| "fatal parser error".into());
        bail!("回写后 JS 语法校验失败：{first}");
    }

    Ok((patched, stats))
}

fn filter_non_overlapping_edits(
    edits: &mut Vec<(usize, usize, String)>,
) -> Result<Vec<(usize, usize, String)>> {
    // Filter out any edit strictly contained inside an already-translated outer span (e.g. a translated
    // template literal whose `${cond ? "a" : "b"}` expression also matched). Partial overlaps are an error.
    edits.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    let mut top: Vec<(usize, usize, String)> = Vec::with_capacity(edits.len());
    for e in edits.drain(..) {
        if let Some(prev) = top.last() {
            if e.1 <= prev.1 && !(e.0 == e.1 && e.0 == prev.1) {
                continue;
            }
            if e.0 < prev.1 {
                bail!(
                    "检测到部分重叠的回写区间：({}..{}) 与 ({}..{})",
                    prev.0,
                    prev.1,
                    e.0,
                    e.1
                );
            }
        }
        top.push(e);
    }
    Ok(top)
}

fn apply_sorted_edits(source: &str, top: &[(usize, usize, String)]) -> String {
    let mut out = String::with_capacity(source.len() + top.len() * 8);
    let mut cursor = 0usize;
    for (start, end, replacement) in top {
        out.push_str(&source[cursor..*start]);
        out.push_str(replacement);
        cursor = *end;
    }
    out.push_str(&source[cursor..]);
    out
}

pub fn encode_js_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn escape_template_quasi(s: &str, out: &mut String) {
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '`' => out.push_str("\\`"),
            '$' if chars.peek() == Some(&'{') => out.push_str("\\$"),
            '\r' => out.push_str("\\r"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
}

fn render_js_template(
    source: &str,
    translation: &str,
    expr_spans: &[(usize, usize)],
) -> Result<String> {
    let (literals, slots) = split_template_dst_parts(translation)?;
    if slots.len() != expr_spans.len() {
        bail!(
            "模板表达式数量不匹配：代码有 {} 个，译文 {:?} 有 {} 个",
            expr_spans.len(),
            translation,
            slots.len()
        );
    }
    let mut out = String::with_capacity(translation.len() + 16);
    out.push('`');
    for (i, slot) in slots.iter().enumerate() {
        escape_template_quasi(&literals[i], &mut out);
        let Some(&(es, ee)) = expr_spans.get(slot.index) else {
            bail!("模板占位符索引越界：{{{{{}}}}}", slot.index);
        };
        if !slot.suppressed {
            out.push_str("${");
            out.push_str(&source[es..ee]);
            out.push('}');
        }
    }
    escape_template_quasi(&literals[slots.len()], &mut out);
    out.push('`');
    Ok(out)
}

/// Detect the dominant React runtime identifier calling `<ident>.createElement(...)`,
/// ignoring DOM document objects.
fn detect_react_ident(program: &oxc_ast::ast::Program<'_>) -> Option<String> {
    struct ReactFinder {
        counts: BTreeMap<String, usize>,
    }
    impl<'a> Visit<'a> for ReactFinder {
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if let Expression::StaticMemberExpression(mem) = call.callee.without_parentheses()
                && mem.property.name == "createElement"
                && let Expression::Identifier(id) = mem.object.without_parentheses()
            {
                let name = id.name.as_str();
                if !matches!(
                    name,
                    "document" | "_document" | "doc" | "mainDocument" | "ownerDocument" | "treeAdapter"
                ) {
                    *self.counts.entry(name.to_string()).or_insert(0) += 1;
                }
            }
            walk::walk_call_expression(self, call);
        }
    }
    let mut finder = ReactFinder {
        counts: BTreeMap::new(),
    };
    finder.visit_program(program);
    finder
        .counts
        .into_iter()
        .filter(|(_, count)| *count >= 10)
        .max_by_key(|(_, count)| *count)
        .map(|(name, _)| name)
}

struct Collector {
    scope: Scope,
    react_ident: Option<String>,
    by_span: HashMap<(usize, usize), Candidate>,
}

impl Collector {
    fn record(&mut self, cand: Candidate) {
        if !is_human_ui_text(&cand.text, cand.shape == CandidateShape::Template) {
            return;
        }
        let key = (cand.start, cand.end);
        match self.by_span.get(&key) {
            Some(existing) if existing.priority >= cand.priority => {}
            _ => {
                self.by_span.insert(key, cand);
            }
        }
    }

    fn record_string(&mut self, lit: &StringLiteral<'_>, kind: &'static str, priority: u8) {
        let Some(text) = lit.value.as_str() else {
            return;
        };
        let span = lit.span;
        self.record(Candidate {
            start: span.start as usize,
            end: span.end as usize,
            text: text.to_string(),
            shape: CandidateShape::String,
            kind,
            priority,
            expr_spans: Vec::new(),
            insert_label_prop: false,
        });
    }

    fn record_template(&mut self, tpl: &TemplateLiteral<'_>, kind: &'static str, priority: u8) {
        if tpl.expressions.is_empty() {
            if let Some(q) = tpl.quasis.first()
                && let Some(cooked) = &q.value.cooked
                && let Some(text) = cooked.as_str()
            {
                let span = tpl.span;
                self.record(Candidate {
                    start: span.start as usize,
                    end: span.end as usize,
                    text: text.to_string(),
                    shape: CandidateShape::String,
                    kind,
                    priority,
                    expr_spans: Vec::new(),
                    insert_label_prop: false,
                });
            }
            return;
        }
        let mut pattern = String::new();
        let mut expr_spans = Vec::with_capacity(tpl.expressions.len());
        for (i, quasi) in tpl.quasis.iter().enumerate() {
            let Some(cooked) = quasi.value.cooked.as_ref().and_then(|c| c.as_str()) else {
                return;
            };
            // Skip templates containing literal `{{` so placeholder parsing is unambiguous.
            if cooked.contains("{{") || cooked.contains("}}") {
                return;
            }
            pattern.push_str(cooked);
            if let Some(expr) = tpl.expressions.get(i) {
                use std::fmt::Write as _;
                let _ = write!(pattern, "{{{{{i}}}}}");
                let sp = expr.span();
                expr_spans.push((sp.start as usize, sp.end as usize));
            }
        }
        if !is_human_ui_text(&pattern, true) {
            // Outer quasis contain no translatable prose (e.g. `${D?"Unpin":"Pin"}${K?" This Conversation":""}`).
            // Recurse into interpolated expressions so display string branches are still extracted.
            for expr in &tpl.expressions {
                self.collect_display_expr(expr, kind, priority);
            }
            return;
        }
        let span = tpl.span;
        self.record(Candidate {
            start: span.start as usize,
            end: span.end as usize,
            text: pattern,
            shape: CandidateShape::Template,
            kind,
            priority,
            expr_spans,
            insert_label_prop: false,
        });
    }

    fn record_binary_concat(&mut self, bin: &BinaryExpression<'_>, kind: &'static str, priority: u8) {
        if bin.operator != BinaryOperator::Addition {
            return;
        }
        let Some(parts) = flatten_string_concat(bin) else {
            return;
        };
        match build_concat_candidate(bin.span.start as usize, bin.span.end as usize, &parts, kind, priority) {
            ConcatBuild::Candidate(cand) => self.record(cand),
            ConcatBuild::RecurseExprs(exprs) => {
                for expr in exprs {
                    self.collect_display_expr(expr, kind, priority);
                }
            }
            ConcatBuild::Skip => {}
        }
    }

    /// Recursively extract string/template literals from pure display-value expressions
    /// (strings, templates, `+` string concatenations, ternary branches, `&&` rhs, `||`/`??` rhs, arrays).
    fn collect_display_expr(&mut self, expr: &Expression<'_>, kind: &'static str, priority: u8) {
        match expr.without_parentheses() {
            Expression::StringLiteral(lit) => self.record_string(lit, kind, priority),
            Expression::TemplateLiteral(tpl) => self.record_template(tpl, kind, priority),
            Expression::BinaryExpression(bin) if bin.operator == BinaryOperator::Addition => {
                self.record_binary_concat(bin, kind, priority);
            }
            Expression::ConditionalExpression(cond) => {
                self.collect_display_expr(&cond.consequent, kind, priority);
                self.collect_display_expr(&cond.alternate, kind, priority);
            }
            Expression::LogicalExpression(log) => {
                use oxc_ast::ast::LogicalOperator;
                match log.operator {
                    LogicalOperator::And => {
                        self.collect_display_expr(&log.right, kind, priority);
                    }
                    LogicalOperator::Or | LogicalOperator::Coalesce => {
                        if matches!(
                            log.left.without_parentheses(),
                            Expression::StringLiteral(_)
                                | Expression::TemplateLiteral(_)
                                | Expression::ConditionalExpression(_)
                        ) {
                            self.collect_display_expr(&log.left, kind, priority);
                        }
                        self.collect_display_expr(&log.right, kind, priority);
                    }
                }
            }
            Expression::ArrayExpression(arr) => {
                for elem in &arr.elements {
                    if let Some(e) = elem.as_expression() {
                        self.collect_display_expr(e, kind, priority);
                    }
                }
            }
            Expression::SequenceExpression(seq) => {
                if let Some(last) = seq.expressions.last() {
                    self.collect_display_expr(last, kind, priority);
                }
            }
            _ => {}
        }
    }

    fn handle_react_create_element(&mut self, call: &CallExpression<'_>) {
        if call.arguments.is_empty() {
            return;
        }
        let tag_str = match call.arguments[0].as_expression().map(Expression::without_parentheses) {
            Some(Expression::StringLiteral(s)) => s.value.as_str(),
            _ => None,
        };
        let is_dom_tag = tag_str.is_some();
        let skip_tag_children = tag_str.is_some_and(is_non_text_html_tag);

        let mut is_icon_element = false;
        if let Some(Expression::ObjectExpression(props)) = call
            .arguments
            .get(1)
            .and_then(Argument::as_expression)
            .map(Expression::without_parentheses)
        {
            is_icon_element = props_look_like_icon(props);
            for prop_kind in &props.properties {
                let ObjectPropertyKind::ObjectProperty(prop) = prop_kind else {
                    continue;
                };
                let Some(key_name) = prop_key_name(&prop.key) else {
                    continue;
                };
                if key_name == "children" {
                    if !skip_tag_children && !is_icon_element {
                        self.collect_display_expr(&prop.value, "web:jsx", 90);
                    }
                } else if is_html_display_attr(key_name) {
                    self.collect_display_expr(&prop.value, "web:attr", 88);
                } else if !is_dom_tag && is_component_display_prop(key_name) {
                    self.collect_display_expr(&prop.value, "web:prop", 85);
                }
            }
        }

        if !skip_tag_children && !is_icon_element {
            let kind = match tag_str {
                Some("button") => "web:button",
                Some("option") => "web:option",
                Some("a") => "web:link",
                Some("h1" | "h2" | "h3" | "h4" | "h5" | "h6") => "web:heading",
                Some("label") => "web:label",
                _ => "web:jsx",
            };
            for arg in call.arguments.iter().skip(2) {
                if let Some(expr) = arg.as_expression() {
                    self.collect_display_expr(expr, kind, 92);
                }
            }
        }
    }

    fn handle_web_object(&mut self, obj: &ObjectExpression<'_>) {
        if looks_like_schema_or_grammar_object(obj) {
            return;
        }
        let is_notification = obj_has_any_key(obj, &["title"]) && obj_has_any_key(obj, &["body"]);
        let is_titled_message =
            obj_has_any_key(obj, &["title"]) && obj_has_any_key(obj, &["message"]);
        let is_file_filter = obj_has_any_key(obj, &["name"]) && obj_has_any_key(obj, &["extensions"]);
        let is_ui_style_props = obj_has_any_key(obj, &["variant", "size"]);
        let is_noun_inflection = obj_has_all_keys(obj, &["lowercase", "lowercasePlural", "capitalized"]);
        let is_remote_surface_copy = obj_has_all_keys(
            obj,
            &["surface", "surfaceLower", "agents", "agentsLower", "conversations", "permissions"],
        );
        let is_subagent_status_map = obj.properties.len() == 4
            && obj_has_all_keys(obj, &["needsAttention", "running", "done", "killed"]);

        for prop_kind in &obj.properties {
            if let ObjectPropertyKind::MethodProperty(method) = prop_kind {
                if method.kind == ObjectMethodKind::Set {
                    continue;
                }
                let Some(key_name) = prop_key_name(&method.key) else {
                    continue;
                };
                if let Some(body) = &method.value.body {
                    if is_display_formatter_prop(key_name) {
                        self.collect_block_returns(&body.statements, "web:option", 68);
                    } else if let Some(kind) = web_config_object_key_kind(key_name) {
                        self.collect_block_returns(&body.statements, kind, 60);
                    } else if (is_notification && key_name == "body")
                        || (is_titled_message && key_name == "message")
                    {
                        self.collect_block_returns(&body.statements, "web:notification", 65);
                    }
                }
                continue;
            }
            let ObjectPropertyKind::ObjectProperty(prop) = prop_kind else {
                continue;
            };
            let Some(key_name) = prop_key_name(&prop.key) else {
                continue;
            };
            if (is_notification && key_name == "body")
                || (is_titled_message && key_name == "message")
            {
                self.collect_display_expr(&prop.value, "web:notification", 65);
                continue;
            }
            if is_file_filter && key_name == "name" {
                self.collect_display_expr(&prop.value, "web:label", 65);
                continue;
            }
            if is_ui_style_props && key_name == "children" {
                self.collect_display_expr(&prop.value, "web:button", 75);
                continue;
            }
            if is_noun_inflection
                && matches!(key_name, "lowercase" | "lowercasePlural" | "capitalized")
            {
                self.collect_display_expr(&prop.value, "web:noun", 70);
                continue;
            }
            if is_remote_surface_copy
                && matches!(
                    key_name,
                    "surface"
                        | "surfaceLower"
                        | "agents"
                        | "agentsLower"
                        | "conversations"
                        | "permissions"
                        | "only"
                        | "project"
                )
            {
                self.collect_display_expr(&prop.value, "web:noun", 70);
                continue;
            }
            if is_subagent_status_map {
                self.collect_display_expr(&prop.value, "web:label", 70);
                continue;
            }
            if is_display_formatter_prop(key_name) {
                self.collect_display_fn_returns(&prop.value, "web:option", 68);
                continue;
            }
            let Some(kind) = web_config_object_key_kind(key_name) else {
                continue;
            };
            if matches!(
                prop.value.without_parentheses(),
                Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
            ) {
                self.collect_display_fn_returns(&prop.value, kind, 60);
            } else {
                self.collect_display_expr(&prop.value, kind, 60);
            }
        }
    }

    fn collect_display_fn_returns(&mut self, expr: &Expression<'_>, kind: &'static str, priority: u8) {
        match expr.without_parentheses() {
            Expression::ArrowFunctionExpression(arrow) => match &arrow.body {
                ArrowFunctionBody::FunctionBody(body) => {
                    self.collect_block_returns(&body.statements, kind, priority);
                }
                other => {
                    if let Some(expr) = other.as_expression() {
                        self.collect_display_expr(expr, kind, priority);
                    }
                }
            },
            Expression::FunctionExpression(func) => {
                if let Some(body) = &func.body {
                    self.collect_block_returns(&body.statements, kind, priority);
                }
            }
            _ => {}
        }
    }

    fn collect_block_returns(&mut self, stmts: &[Statement<'_>], kind: &'static str, priority: u8) {
        for stmt in stmts {
            match stmt {
                Statement::ReturnStatement(ret) => {
                    if let Some(arg) = &ret.argument {
                        self.collect_display_expr(arg, kind, priority);
                    }
                }
                Statement::SwitchStatement(sw) => {
                    for case in &sw.cases {
                        self.collect_block_returns(&case.consequent, kind, priority);
                    }
                }
                Statement::IfStatement(ifs) => {
                    self.collect_stmt_returns(&ifs.consequent, kind, priority);
                    if let Some(alt) = &ifs.alternate {
                        self.collect_stmt_returns(alt, kind, priority);
                    }
                }
                Statement::BlockStatement(b) => {
                    self.collect_block_returns(&b.body, kind, priority);
                }
                _ => {}
            }
        }
    }

    fn collect_stmt_returns(&mut self, stmt: &Statement<'_>, kind: &'static str, priority: u8) {
        match stmt {
            Statement::BlockStatement(b) => self.collect_block_returns(&b.body, kind, priority),
            Statement::ReturnStatement(ret) => {
                if let Some(arg) = &ret.argument {
                    self.collect_display_expr(arg, kind, priority);
                }
            }
            _ => {}
        }
    }

    /// Capture `{ screen: "Appearance" }` entries inside settings screen-registry arrays
    /// (identified by having >= 2 sibling `{ screen: "...", label: "..." }` entries) and
    /// insert `,label:"<zh>"` without touching the internal `screen` route key.
    fn handle_web_screen_registry_array(&mut self, arr: &ArrayExpression<'_>) {
        let mut labeled_screens = 0usize;
        let mut unlabeled: Vec<(usize, String)> = Vec::new();
        for el in &arr.elements {
            let Some(Expression::ObjectExpression(obj)) =
                el.as_expression().map(Expression::without_parentheses)
            else {
                return;
            };
            let mut screen_val: Option<&str> = None;
            let mut has_label = false;
            for pk in &obj.properties {
                let ObjectPropertyKind::ObjectProperty(p) = pk else {
                    return;
                };
                match prop_key_name(&p.key) {
                    Some("screen") => {
                        if let Expression::StringLiteral(s) = p.value.without_parentheses() {
                            screen_val = s.value.as_str();
                        }
                    }
                    Some("label") => has_label = true,
                    _ => {}
                }
            }
            let Some(sv) = screen_val else {
                return;
            };
            if has_label {
                labeled_screens += 1;
            } else if obj.span.end > obj.span.start {
                unlabeled.push((obj.span.end as usize - 1, sv.to_string()));
            }
        }
        if labeled_screens < 2 || unlabeled.is_empty() {
            return;
        }
        for (insert_pos, text) in unlabeled {
            self.record(Candidate {
                start: insert_pos,
                end: insert_pos,
                text,
                shape: CandidateShape::String,
                kind: "web:screen_label",
                priority: 76,
                expr_spans: Vec::new(),
                insert_label_prop: true,
            });
        }
    }

    /// Capture display override tuples such as `["Provide Feedback", "Give Feedback"]`
    /// inside `new Map([...screens.filter(a=>a.label!==void 0).map(...), ["key", "Display Label"]])`.
    fn handle_web_screen_label_map(&mut self, expr: &NewExpression<'_>) {
        if !matches!(expr.callee.without_parentheses(), Expression::Identifier(id) if id.name == "Map")
        {
            return;
        }
        let Some(Expression::ArrayExpression(arr)) = expr
            .arguments
            .first()
            .and_then(Argument::as_expression)
            .map(Expression::without_parentheses)
        else {
            return;
        };
        let has_screen_spread = arr.elements.iter().any(|el| {
            matches!(el, ArrayExpressionElement::SpreadElement(sp) if expr_mentions_prop(&sp.argument, "screen") && expr_mentions_prop(&sp.argument, "label"))
        });
        if !has_screen_spread {
            return;
        }
        for el in &arr.elements {
            if let Some(Expression::ArrayExpression(pair)) =
                el.as_expression().map(Expression::without_parentheses)
                && pair.elements.len() == 2
                && let Some(val_expr) = pair.elements[1].as_expression()
            {
                self.collect_display_expr(val_expr, "web:screen_label", 76);
            }
        }
    }

    fn handle_web_local_display_vars(&mut self, body: &FunctionBody<'_>) {
        // Avoid quadratic rescanning on giant outer bundle wrapper closures.
        if body.span.size() > 120_000 {
            return;
        }
        let Some(react_name) = self.react_ident.clone() else {
            return;
        };

        struct FlowScan<'b> {
            react_name: &'b str,
            def_cands: HashMap<String, Vec<Candidate>>,
            def_refs: HashMap<String, Vec<String>>,
            direct_sinks: HashSet<String>,
            unsafe_ids: HashSet<String>,
            shadow_scopes: Vec<HashSet<String>>,
            depth: u8,
        }

        impl<'b> FlowScan<'b> {
            fn is_shadowed(&self, name: &str) -> bool {
                self.shadow_scopes.iter().any(|s| s.contains(name))
            }

            fn record_def(&mut self, name: &str, expr: &Expression<'_>) {
                let mut cands = Vec::new();
                let mut refs = Vec::new();
                extract_expr_cands_and_refs(expr, "web:local", 72, &mut cands, &mut refs);
                if !cands.is_empty() {
                    self.def_cands.entry(name.to_string()).or_default().extend(cands);
                }
                if !refs.is_empty() {
                    self.def_refs.entry(name.to_string()).or_default().extend(refs);
                }
            }

            fn mark_display_expr_sinks(&mut self, expr: &Expression<'_>) {
                match expr.without_parentheses() {
                    Expression::Identifier(id) => {
                        if !self.is_shadowed(id.name.as_str()) {
                            self.direct_sinks.insert(id.name.to_string());
                        }
                    }
                    Expression::ConditionalExpression(c) => {
                        self.mark_display_expr_sinks(&c.consequent);
                        self.mark_display_expr_sinks(&c.alternate);
                    }
                    Expression::LogicalExpression(l) => {
                        use oxc_ast::ast::LogicalOperator;
                        if matches!(l.operator, LogicalOperator::Or | LogicalOperator::Coalesce) {
                            self.mark_display_expr_sinks(&l.left);
                        }
                        self.mark_display_expr_sinks(&l.right);
                    }
                    Expression::ArrayExpression(arr) => {
                        for el in &arr.elements {
                            if let Some(e) = el.as_expression() {
                                self.mark_display_expr_sinks(e);
                            }
                        }
                    }
                    _ => {}
                }
            }

            fn record_ids_as_unsafe(&mut self, expr: &Expression<'_>) {
                match expr.without_parentheses() {
                    Expression::Identifier(id) => {
                        if !self.is_shadowed(id.name.as_str()) {
                            self.unsafe_ids.insert(id.name.to_string());
                        }
                    }
                    Expression::ConditionalExpression(c) => {
                        self.record_ids_as_unsafe(&c.consequent);
                        self.record_ids_as_unsafe(&c.alternate);
                    }
                    _ => {}
                }
            }
        }

        impl<'a, 'b> Visit<'a> for FlowScan<'b> {
            fn visit_expression(&mut self, expr: &Expression<'a>) {
                if self.depth >= 1 {
                    match expr {
                        Expression::ArrowFunctionExpression(arrow) => {
                            self.shadow_scopes.push(collect_param_names(&arrow.params));
                            walk::walk_arrow_function_expression(self, arrow);
                            self.shadow_scopes.pop();
                            return;
                        }
                        Expression::FunctionExpression(func) => {
                            self.shadow_scopes.push(collect_param_names(&func.params));
                            walk::walk_expression(self, expr);
                            self.shadow_scopes.pop();
                            return;
                        }
                        _ => {}
                    }
                }
                walk::walk_expression(self, expr);
            }

            fn visit_statement(&mut self, stmt: &Statement<'a>) {
                if self.depth >= 1
                    && let Statement::FunctionDeclaration(func) = stmt
                {
                    self.shadow_scopes.push(collect_param_names(&func.params));
                    walk::walk_statement(self, stmt);
                    self.shadow_scopes.pop();
                    return;
                }
                walk::walk_statement(self, stmt);
            }

            fn visit_function_body(&mut self, inner: &FunctionBody<'a>) {
                if self.depth > 2 {
                    return;
                }
                self.depth += 1;
                walk::walk_function_body(self, inner);
                self.depth -= 1;
            }

            fn visit_variable_declarator(&mut self, decl: &VariableDeclarator<'a>) {
                if self.depth == 1
                    && let Some(id) = decl.id.get_binding_identifier()
                    && let Some(init) = &decl.init
                {
                    self.record_def(id.name.as_str(), init);
                }
                walk::walk_variable_declarator(self, decl);
            }

            fn visit_assignment_expression(&mut self, assign: &AssignmentExpression<'a>) {
                if let AssignmentTarget::AssignmentTargetIdentifier(id) = &assign.left {
                    if self.depth == 1 && assign.operator == AssignmentOperator::Assign {
                        self.record_def(id.name.as_str(), &assign.right);
                    } else if !self.is_shadowed(id.name.as_str()) {
                        self.unsafe_ids.insert(id.name.to_string());
                    }
                }
                walk::walk_assignment_expression(self, assign);
            }

            fn visit_object_expression(&mut self, obj: &ObjectExpression<'a>) {
                if !looks_like_schema_or_grammar_object(obj) {
                    let is_notif = obj_has_any_key(obj, &["title"]) && obj_has_any_key(obj, &["body"]);
                    let is_titled_msg =
                        obj_has_any_key(obj, &["title"]) && obj_has_any_key(obj, &["message"]);
                    for pk in &obj.properties {
                        if let ObjectPropertyKind::MethodProperty(method) = pk {
                            if method.kind != ObjectMethodKind::Set
                                && let Some(k) = prop_key_name(&method.key)
                                && (k == "children"
                                    || web_config_object_key_kind(k).is_some()
                                    || is_display_formatter_prop(k)
                                    || (is_notif && k == "body")
                                    || (is_titled_msg && k == "message"))
                                && let Some(body) = &method.value.body
                            {
                                mark_block_return_sinks(&body.statements, &mut self.direct_sinks);
                            }
                            continue;
                        }
                        let ObjectPropertyKind::ObjectProperty(p) = pk else {
                            continue;
                        };
                        let Some(k) = prop_key_name(&p.key) else {
                            continue;
                        };
                        if k == "children"
                            || web_config_object_key_kind(k).is_some()
                            || (is_notif && k == "body")
                            || (is_titled_msg && k == "message")
                        {
                            if matches!(
                                p.value.without_parentheses(),
                                Expression::ArrowFunctionExpression(_)
                                    | Expression::FunctionExpression(_)
                            ) {
                                mark_display_fn_return_sinks(&p.value, &mut self.direct_sinks);
                            } else {
                                self.mark_display_expr_sinks(&p.value);
                            }
                        } else if is_display_formatter_prop(k) {
                            mark_display_fn_return_sinks(&p.value, &mut self.direct_sinks);
                        }
                    }
                }
                walk::walk_object_expression(self, obj);
            }

            fn visit_binary_expression(&mut self, bin: &BinaryExpression<'a>) {
                if matches!(
                    bin.operator,
                    BinaryOperator::StrictEquality | BinaryOperator::StrictInequality
                ) {
                    if !is_non_string_primitive(&bin.right) {
                        self.record_ids_as_unsafe(&bin.left);
                    }
                    if !is_non_string_primitive(&bin.left) {
                        self.record_ids_as_unsafe(&bin.right);
                    }
                } else if matches!(
                    bin.operator,
                    BinaryOperator::Equality | BinaryOperator::Inequality | BinaryOperator::In
                ) {
                    self.record_ids_as_unsafe(&bin.left);
                    self.record_ids_as_unsafe(&bin.right);
                }
                walk::walk_binary_expression(self, bin);
            }

            fn visit_switch_statement(&mut self, sw: &SwitchStatement<'a>) {
                self.record_ids_as_unsafe(&sw.discriminant);
                walk::walk_switch_statement(self, sw);
            }

            fn visit_member_expression(&mut self, mem: &MemberExpression<'a>) {
                if let MemberExpression::ComputedMemberExpression(c) = mem {
                    self.record_ids_as_unsafe(&c.expression);
                }
                walk::walk_member_expression(self, mem);
            }

            fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
                if let Expression::StaticMemberExpression(mem) = call.callee.without_parentheses()
                    && mem.property.name == "createElement"
                    && let Expression::Identifier(id) = mem.object.without_parentheses()
                    && id.name == self.react_name
                {
                    let tag_str = match call
                        .arguments
                        .first()
                        .and_then(Argument::as_expression)
                        .map(Expression::without_parentheses)
                    {
                        Some(Expression::StringLiteral(s)) => s.value.as_str(),
                        _ => None,
                    };
                    let is_dom = tag_str.is_some();
                    let skip_children = tag_str.is_some_and(is_non_text_html_tag);
                    let mut is_icon = false;
                    if let Some(Expression::ObjectExpression(props)) = call
                        .arguments
                        .get(1)
                        .and_then(Argument::as_expression)
                        .map(Expression::without_parentheses)
                    {
                        is_icon = props_look_like_icon(props);
                        for pk in &props.properties {
                            let ObjectPropertyKind::ObjectProperty(p) = pk else {
                                continue;
                            };
                            let Some(k) = prop_key_name(&p.key) else {
                                continue;
                            };
                            if (k == "children" && !skip_children && !is_icon)
                                || is_html_display_attr(k)
                                || (!is_dom && is_component_display_prop(k))
                            {
                                self.mark_display_expr_sinks(&p.value);
                            } else {
                                self.record_ids_as_unsafe(&p.value);
                            }
                        }
                    }
                    if !skip_children && !is_icon {
                        for arg in call.arguments.iter().skip(2) {
                            if let Some(e) = arg.as_expression() {
                                self.mark_display_expr_sinks(e);
                            }
                        }
                    }
                } else if call.arguments.len() == 2
                    && call
                        .arguments
                        .get(1)
                        .and_then(Argument::as_expression)
                        .is_some_and(is_permission_scope_expr)
                {
                    if let Some(arg0) = call.arguments[0].as_expression() {
                        self.mark_display_expr_sinks(arg0);
                    }
                } else {
                    for arg in &call.arguments {
                        if let Some(e) = arg.as_expression() {
                            self.record_ids_as_unsafe(e);
                        }
                    }
                }
                walk::walk_call_expression(self, call);
            }
        }

        let mut scan = FlowScan {
            react_name: react_name.as_str(),
            def_cands: HashMap::new(),
            def_refs: HashMap::new(),
            direct_sinks: HashSet::new(),
            unsafe_ids: HashSet::new(),
            shadow_scopes: Vec::new(),
            depth: 0,
        };
        scan.visit_function_body(body);
        if scan.direct_sinks.is_empty() || scan.def_cands.is_empty() {
            return;
        }

        let mut safe_sinks: HashSet<String> = scan
            .direct_sinks
            .into_iter()
            .filter(|name| {
                !scan.unsafe_ids.contains(name)
                    && (scan.def_cands.contains_key(name) || scan.def_refs.contains_key(name))
            })
            .collect();

        let mut changed = true;
        let mut hops = 0;
        while changed && hops < 4 {
            changed = false;
            hops += 1;
            let snapshot: Vec<String> = safe_sinks.iter().cloned().collect();
            for name in snapshot {
                if let Some(refs) = scan.def_refs.get(&name) {
                    for r in refs {
                        if !scan.unsafe_ids.contains(r)
                            && (scan.def_cands.contains_key(r) || scan.def_refs.contains_key(r))
                            && safe_sinks.insert(r.clone())
                        {
                            changed = true;
                        }
                    }
                }
            }
        }

        for name in safe_sinks {
            if let Some(cands) = scan.def_cands.remove(&name) {
                for cand in cands {
                    self.record(cand);
                }
            }
        }
    }

    fn handle_web_switch_display(&mut self, body: &FunctionBody<'_>) {
        // Only inspect compact single-switch display helpers like:
        // function foo(a) { switch(a) { case X.A: return "Always Proceed"; ... } }
        let [Statement::SwitchStatement(sw)] = body.statements.as_slice() else {
            return;
        };
        if sw.cases.len() < 2 || sw.cases.len() > 64 {
            return;
        }
        let mut literals: Vec<&Expression<'_>> = Vec::new();
        for case in &sw.cases {
            if case.consequent.is_empty() {
                continue;
            }
            let is_default = case.test.is_none();
            let mut has_return = false;
            for stmt in &case.consequent {
                match stmt {
                    Statement::ReturnStatement(ret) => {
                        has_return = true;
                        let Some(arg) = &ret.argument else { return };
                        match arg.without_parentheses() {
                            Expression::StringLiteral(s) => {
                                let Some(sv) = s.value.as_str() else { return };
                                if sv.is_empty() && is_default {
                                    continue;
                                }
                                if !looks_like_display_enum_label(sv) {
                                    return;
                                }
                                literals.push(arg);
                            }
                            Expression::TemplateLiteral(_) | Expression::ConditionalExpression(_) => {
                                literals.push(arg);
                            }
                            Expression::BinaryExpression(bin)
                                if bin.operator == BinaryOperator::Addition
                                    && flatten_string_concat(bin).is_some() =>
                            {
                                literals.push(arg);
                            }
                            Expression::NullLiteral(_) => {}
                            Expression::Identifier(id) if id.name == "undefined" || is_default => {}
                            Expression::UnaryExpression(u)
                                if matches!(u.operator, oxc_ast::ast::UnaryOperator::Void) => {}
                            _ => return,
                        }
                    }
                    Statement::ThrowStatement(_) if is_default => {
                        has_return = true;
                    }
                    Statement::BreakStatement(_) => {}
                    _ => return,
                }
            }
            if !has_return && case.consequent.len() > 1 {
                return;
            }
        }
        if literals.len() < 2 {
            return;
        }
        for expr in literals {
            self.collect_display_expr(expr, "web:switch", 50);
        }
    }

    fn handle_web_zero_arg_msg_fn(&mut self, func: &Function<'_>) {
        if func.r#async
            || func.generator
            || !func.params.items.is_empty()
            || func.params.rest.is_some()
        {
            return;
        }
        let Some(body) = &func.body else { return };
        let [Statement::ReturnStatement(ret)] = body.statements.as_slice() else {
            return;
        };
        let Some(Expression::StringLiteral(lit)) =
            ret.argument.as_ref().map(Expression::without_parentheses)
        else {
            return;
        };
        let Some(text) = lit.value.as_str() else {
            return;
        };
        if is_human_ui_text(text, false)
            && (text.contains(' ') || looks_like_display_enum_label(text))
        {
            self.record_string(lit, "web:msg_fn", 55);
        }
    }

    fn handle_desktop_call(&mut self, call: &CallExpression<'_>) {
        let method = match call.callee.without_parentheses() {
            Expression::StaticMemberExpression(m) => m.property.name.as_str(),
            Expression::Identifier(id) => id.name.as_str(),
            _ => return,
        };
        match method {
            "buildFromTemplate" => {
                if let Some(arg) = call.arguments.first().and_then(Argument::as_expression) {
                    self.collect_desktop_menu_expr(arg);
                }
            }
            "setToolTip" | "setTitle" => {
                if let Some(arg) = call.arguments.first().and_then(Argument::as_expression) {
                    self.collect_display_expr(arg, "desktop:tray", 95);
                }
            }
            "displayBalloon" => {
                if let Some(Expression::ObjectExpression(obj)) = call
                    .arguments
                    .first()
                    .and_then(Argument::as_expression)
                    .map(Expression::without_parentheses)
                {
                    self.collect_object_keys(obj, &["title", "content"], "desktop:notification", 95);
                }
            }
            "showErrorBox" => {
                for arg in call.arguments.iter().take(2) {
                    if let Some(expr) = arg.as_expression() {
                        self.collect_display_expr(expr, "desktop:dialog", 95);
                    }
                }
            }
            "showMessageBox" | "showMessageBoxSync" => {
                for arg in &call.arguments {
                    if let Some(Expression::ObjectExpression(obj)) =
                        arg.as_expression().map(Expression::without_parentheses)
                    {
                        self.collect_object_keys(
                            obj,
                            &["title", "message", "detail", "checkboxLabel", "buttons"],
                            "desktop:dialog",
                            95,
                        );
                    }
                }
            }
            "showOpenDialog" | "showOpenDialogSync" | "showSaveDialog" | "showSaveDialogSync" => {
                for arg in &call.arguments {
                    if let Some(Expression::ObjectExpression(obj)) =
                        arg.as_expression().map(Expression::without_parentheses)
                    {
                        self.collect_object_keys(
                            obj,
                            &["title", "buttonLabel", "message", "nameFieldLabel"],
                            "desktop:dialog",
                            95,
                        );
                        for pk in &obj.properties {
                            if let ObjectPropertyKind::ObjectProperty(p) = pk
                                && prop_key_name(&p.key) == Some("filters")
                                && let Expression::ArrayExpression(arr) =
                                    p.value.without_parentheses()
                            {
                                for el in &arr.elements {
                                    if let Some(Expression::ObjectExpression(fobj)) =
                                        el.as_expression().map(Expression::without_parentheses)
                                    {
                                        self.collect_object_keys(
                                            fobj,
                                            &["name"],
                                            "desktop:dialog",
                                            92,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn collect_desktop_menu_expr(&mut self, expr: &Expression<'_>) {
        match expr.without_parentheses() {
            Expression::ArrayExpression(arr) => {
                for el in &arr.elements {
                    match el {
                        ArrayExpressionElement::SpreadElement(sp) => {
                            self.collect_desktop_menu_expr(&sp.argument);
                        }
                        other => {
                            if let Some(e) = other.as_expression() {
                                self.collect_desktop_menu_expr(e);
                            }
                        }
                    }
                }
            }
            Expression::ConditionalExpression(c) => {
                self.collect_desktop_menu_expr(&c.consequent);
                self.collect_desktop_menu_expr(&c.alternate);
            }
            Expression::ObjectExpression(obj) => {
                self.collect_object_keys(obj, &["label", "sublabel", "toolTip"], "desktop:menu", 96);
                for pk in &obj.properties {
                    if let ObjectPropertyKind::ObjectProperty(p) = pk
                        && prop_key_name(&p.key) == Some("submenu")
                    {
                        self.collect_desktop_menu_expr(&p.value);
                    }
                }
            }
            _ => {}
        }
    }

    fn collect_object_keys(
        &mut self,
        obj: &ObjectExpression<'_>,
        keys: &[&str],
        kind: &'static str,
        priority: u8,
    ) {
        for pk in &obj.properties {
            let ObjectPropertyKind::ObjectProperty(p) = pk else {
                continue;
            };
            if let Some(k) = prop_key_name(&p.key)
                && keys.contains(&k)
            {
                self.collect_display_expr(&p.value, kind, priority);
            }
        }
    }

    fn handle_desktop_object(&mut self, obj: &ObjectExpression<'_>) {
        // Capture Electron MenuItem / dialog option objects built in helper arrays
        // before being passed to `Menu.buildFromTemplate(template)` or `showMessageBox(opts)`.
        let has_menu_shape = obj_has_any_key(obj, &["click", "submenu", "accelerator", "checked", "sublabel", "toolTip"]);
        if has_menu_shape {
            self.collect_object_keys(obj, &["label", "sublabel", "toolTip"], "desktop:menu", 88);
            return;
        }
        let has_dialog_shape = obj_has_any_key(obj, &["buttons", "defaultId", "cancelId", "detail", "checkboxLabel"]);
        if has_dialog_shape {
            self.collect_object_keys(
                obj,
                &["title", "message", "detail", "checkboxLabel", "buttons"],
                "desktop:dialog",
                88,
            );
            return;
        }
        let has_prompt_shape = obj_has_any_key(obj, &["placeholder", "confirmLabel", "cancelLabel", "buttonLabel", "prompt"]);
        if has_prompt_shape {
            self.collect_object_keys(
                obj,
                &[
                    "title",
                    "label",
                    "message",
                    "description",
                    "placeholder",
                    "confirmLabel",
                    "cancelLabel",
                    "buttonLabel",
                ],
                "desktop:prompt",
                80,
            );
        }
    }
}

impl<'a> Visit<'a> for Collector {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        match self.scope {
            Scope::Web => {
                if let Some(react) = &self.react_ident
                    && let Expression::StaticMemberExpression(mem) =
                        call.callee.without_parentheses()
                    && mem.property.name == "createElement"
                    && let Expression::Identifier(id) = mem.object.without_parentheses()
                    && id.name == react.as_str()
                {
                    self.handle_react_create_element(call);
                } else if let Expression::StaticMemberExpression(mem) =
                    call.callee.without_parentheses()
                    && matches!(
                        mem.property.name.as_str(),
                        "success" | "error" | "warning" | "info" | "loading"
                    )
                    && let Expression::Identifier(id) = mem.object.without_parentheses()
                    && id.name.to_ascii_lowercase().contains("toast")
                    && let Some(arg) = call.arguments.first().and_then(Argument::as_expression)
                {
                    self.collect_display_expr(arg, "web:toast", 82);
                } else if call.arguments.len() == 2
                    && let Some(Expression::StringLiteral(lit)) = call
                        .arguments
                        .first()
                        .and_then(Argument::as_expression)
                        .map(Expression::without_parentheses)
                    && let Some(text) = lit.value.as_str()
                    && text.contains(' ')
                    && text.contains("__")
                    && text.contains("_SLOT_")
                {
                    self.record_string(lit, "web:slot", 78);
                } else if call.arguments.len() == 2
                    && call
                        .arguments
                        .get(1)
                        .and_then(Argument::as_expression)
                        .is_some_and(is_permission_scope_expr)
                    && let Some(arg0) = call.arguments[0].as_expression()
                {
                    self.collect_display_expr(arg0, "web:option", 78);
                }
            }
            Scope::Desktop => {
                self.handle_desktop_call(call);
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_new_expression(&mut self, expr: &NewExpression<'a>) {
        match self.scope {
            Scope::Web => self.handle_web_screen_label_map(expr),
            Scope::Desktop => {
                let is_notif = match expr.callee.without_parentheses() {
                    Expression::Identifier(id) => id.name == "Notification",
                    Expression::StaticMemberExpression(m) => m.property.name == "Notification",
                    _ => false,
                };
                if is_notif
                    && let Some(Expression::ObjectExpression(obj)) = expr
                        .arguments
                        .first()
                        .and_then(Argument::as_expression)
                        .map(Expression::without_parentheses)
                {
                    self.collect_object_keys(
                        obj,
                        &["title", "subtitle", "body"],
                        "desktop:notification",
                        95,
                    );
                }
            }
        }
        walk::walk_new_expression(self, expr);
    }

    fn visit_array_expression(&mut self, arr: &ArrayExpression<'a>) {
        if self.scope == Scope::Web {
            if arr.elements.len() >= 3 {
                self.handle_web_screen_registry_array(arr);
            } else if arr.elements.len() == 2
                && arr.elements[0]
                    .as_expression()
                    .is_some_and(is_permission_scope_expr)
                && let Some(val_expr) = arr.elements[1].as_expression()
            {
                self.collect_display_expr(val_expr, "web:option", 78);
            }
        }
        walk::walk_array_expression(self, arr);
    }

    fn visit_object_expression(&mut self, obj: &ObjectExpression<'a>) {
        match self.scope {
            Scope::Web => self.handle_web_object(obj),
            Scope::Desktop => self.handle_desktop_object(obj),
        }
        walk::walk_object_expression(self, obj);
    }

    fn visit_binding_property(&mut self, prop: &BindingProperty<'a>) {
        if self.scope == Scope::Web
            && let Some(key_name) = prop_key_name(&prop.key)
            && (is_html_display_attr(key_name) || is_component_display_prop(key_name))
            && let BindingPattern::AssignmentPattern(assign) = &prop.value
        {
            self.collect_display_expr(&assign.right, "web:default", 78);
        }
        walk::walk_binding_property(self, prop);
    }

    fn visit_assignment_expression(&mut self, assign: &AssignmentExpression<'a>) {
        if self.scope == Scope::Desktop
            && assign.operator == AssignmentOperator::Assign
            && let AssignmentTarget::StaticMemberExpression(mem) = &assign.left
            && matches!(mem.property.name.as_str(), "label" | "toolTip" | "title")
        {
            self.collect_display_expr(&assign.right, "desktop:menu", 82);
        }
        walk::walk_assignment_expression(self, assign);
    }

    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        if self.scope == Scope::Web
            && let Statement::FunctionDeclaration(func) = stmt
        {
            self.handle_web_zero_arg_msg_fn(func);
        }
        walk::walk_statement(self, stmt);
    }

    fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
        if self.scope == Scope::Web {
            self.handle_web_switch_display(body);
            self.handle_web_local_display_vars(body);
        }
        walk::walk_function_body(self, body);
    }

    fn visit_tagged_template_expression(&mut self, _expr: &oxc_ast::ast::TaggedTemplateExpression<'a>) {
        // Never touch tagged template literals (CSS-in-JS, GraphQL, regex builders, etc.).
    }
}

fn build_template_candidate(
    tpl: &TemplateLiteral<'_>,
    kind: &'static str,
    priority: u8,
) -> Option<Candidate> {
    if tpl.expressions.is_empty() {
        let cooked = tpl.quasis.first()?.value.cooked.as_ref()?.as_str()?;
        return Some(Candidate {
            start: tpl.span.start as usize,
            end: tpl.span.end as usize,
            text: cooked.to_string(),
            shape: CandidateShape::String,
            kind,
            priority,
            expr_spans: Vec::new(),
            insert_label_prop: false,
        });
    }
    let mut pattern = String::new();
    let mut expr_spans = Vec::with_capacity(tpl.expressions.len());
    for (i, quasi) in tpl.quasis.iter().enumerate() {
        let cooked = quasi.value.cooked.as_ref()?.as_str()?;
        if cooked.contains("{{") || cooked.contains("}}") {
            return None;
        }
        pattern.push_str(cooked);
        if let Some(expr) = tpl.expressions.get(i) {
            use std::fmt::Write as _;
            let _ = write!(pattern, "{{{{{i}}}}}");
            let sp = expr.span();
            expr_spans.push((sp.start as usize, sp.end as usize));
        }
    }
    Some(Candidate {
        start: tpl.span.start as usize,
        end: tpl.span.end as usize,
        text: pattern,
        shape: CandidateShape::Template,
        kind,
        priority,
        expr_spans,
        insert_label_prop: false,
    })
}

fn extract_expr_cands_and_refs(
    expr: &Expression<'_>,
    kind: &'static str,
    priority: u8,
    cands: &mut Vec<Candidate>,
    refs: &mut Vec<String>,
) {
    match expr.without_parentheses() {
        Expression::StringLiteral(lit) => {
            if let Some(text) = lit.value.as_str() {
                cands.push(Candidate {
                    start: lit.span.start as usize,
                    end: lit.span.end as usize,
                    text: text.to_string(),
                    shape: CandidateShape::String,
                    kind,
                    priority,
                    expr_spans: Vec::new(),
                    insert_label_prop: false,
                });
            }
        }
        Expression::TemplateLiteral(tpl) => {
            if let Some(c) = build_template_candidate(tpl, kind, priority) {
                cands.push(c);
            }
        }
        Expression::BinaryExpression(bin) if bin.operator == BinaryOperator::Addition => {
            if let Some(parts) = flatten_string_concat(bin) {
                match build_concat_candidate(
                    bin.span.start as usize,
                    bin.span.end as usize,
                    &parts,
                    kind,
                    priority,
                ) {
                    ConcatBuild::Candidate(c) => cands.push(c),
                    ConcatBuild::RecurseExprs(exprs) => {
                        for e in exprs {
                            extract_expr_cands_and_refs(e, kind, priority, cands, refs);
                        }
                    }
                    ConcatBuild::Skip => {}
                }
            }
        }
        Expression::Identifier(id) => {
            refs.push(id.name.to_string());
        }
        Expression::ConditionalExpression(c) => {
            extract_expr_cands_and_refs(&c.consequent, kind, priority, cands, refs);
            extract_expr_cands_and_refs(&c.alternate, kind, priority, cands, refs);
        }
        Expression::LogicalExpression(l) => {
            use oxc_ast::ast::LogicalOperator;
            match l.operator {
                LogicalOperator::And => {
                    extract_expr_cands_and_refs(&l.right, kind, priority, cands, refs);
                }
                LogicalOperator::Or | LogicalOperator::Coalesce => {
                    if matches!(
                        l.left.without_parentheses(),
                        Expression::StringLiteral(_)
                            | Expression::TemplateLiteral(_)
                            | Expression::ConditionalExpression(_)
                            | Expression::Identifier(_)
                    ) {
                        extract_expr_cands_and_refs(&l.left, kind, priority, cands, refs);
                    }
                    extract_expr_cands_and_refs(&l.right, kind, priority, cands, refs);
                }
            }
        }
        Expression::SequenceExpression(seq) => {
            if let Some(last) = seq.expressions.last() {
                extract_expr_cands_and_refs(last, kind, priority, cands, refs);
            }
        }
        _ => {}
    }
}

fn prop_key_name<'a>(key: &'a PropertyKey<'a>) -> Option<&'a str> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str()),
        PropertyKey::StaticStringLiteral(s) => s.value.as_str(),
        _ => None,
    }
}

fn obj_has_any_key(obj: &ObjectExpression<'_>, names: &[&str]) -> bool {
    obj.properties.iter().any(|pk| {
        matches!(pk, ObjectPropertyKind::ObjectProperty(p) if prop_key_name(&p.key).is_some_and(|k| names.contains(&k)))
    })
}

fn obj_has_all_keys(obj: &ObjectExpression<'_>, names: &[&str]) -> bool {
    names.iter().all(|name| obj_has_any_key(obj, &[name]))
}

fn is_display_formatter_prop(key: &str) -> bool {
    matches!(
        key,
        "resolveOptionToString"
            | "displayResolver"
            | "getOptionLabel"
            | "getOptionTooltip"
            | "getLabel"
            | "getDescription"
            | "getSubtitle"
            | "getTooltip"
    )
}

enum ConcatPart<'a> {
    Lit(&'a str),
    Expr(&'a Expression<'a>),
}

enum ConcatBuild<'a> {
    Candidate(Candidate),
    RecurseExprs(Vec<&'a Expression<'a>>),
    Skip,
}

fn static_string_value<'a>(expr: &'a Expression<'a>) -> Option<&'a str> {
    match expr.without_parentheses() {
        Expression::StringLiteral(s) => s.value.as_str(),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
            t.quasis.first()?.value.cooked.as_ref()?.as_str()
        }
        _ => None,
    }
}

fn is_string_producing_expr(expr: &Expression<'_>) -> bool {
    match expr.without_parentheses() {
        Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => true,
        Expression::ConditionalExpression(c) => {
            is_string_producing_expr(&c.consequent) || is_string_producing_expr(&c.alternate)
        }
        _ => false,
    }
}

fn add_chain_has_string_literal(expr: &Expression<'_>) -> bool {
    if static_string_value(expr).is_some()
        || matches!(expr.without_parentheses(), Expression::TemplateLiteral(_))
    {
        return true;
    }
    if let Expression::BinaryExpression(bin) = expr.without_parentheses()
        && bin.operator == BinaryOperator::Addition
    {
        return add_chain_has_string_literal(&bin.left)
            || static_string_value(&bin.right).is_some()
            || matches!(bin.right.without_parentheses(), Expression::TemplateLiteral(_));
    }
    false
}

/// Flatten a left-associative `+` string concatenation chain into alternating static string
/// literals and dynamic expressions, expanding inline `TemplateLiteral` operands while preserving
/// arithmetic precedence for any leading numeric addition before the first string literal
/// (e.g. `(a + b) + " items"` keeps `a + b` as one slot).
fn flatten_string_concat<'a>(bin: &'a BinaryExpression<'a>) -> Option<Vec<ConcatPart<'a>>> {
    if bin.operator != BinaryOperator::Addition {
        return None;
    }
    fn push_expr<'a>(expr: &'a Expression<'a>, out: &mut Vec<ConcatPart<'a>>) -> bool {
        match expr.without_parentheses() {
            Expression::StringLiteral(s) => {
                let Some(v) = s.value.as_str() else { return false };
                out.push(ConcatPart::Lit(v));
                true
            }
            Expression::TemplateLiteral(tpl) => {
                for (i, quasi) in tpl.quasis.iter().enumerate() {
                    let Some(cooked) = quasi.value.cooked.as_ref().and_then(|c| c.as_str()) else {
                        return false;
                    };
                    if !cooked.is_empty() {
                        out.push(ConcatPart::Lit(cooked));
                    }
                    if let Some(e) = tpl.expressions.get(i) {
                        out.push(ConcatPart::Expr(e));
                    }
                }
                true
            }
            _ => {
                out.push(ConcatPart::Expr(expr));
                true
            }
        }
    }
    fn walk_left<'a>(bin: &'a BinaryExpression<'a>, out: &mut Vec<ConcatPart<'a>>) -> bool {
        if let Expression::BinaryExpression(left_bin) = bin.left.without_parentheses()
            && left_bin.operator == BinaryOperator::Addition
            && add_chain_has_string_literal(&bin.left)
        {
            if !walk_left(left_bin, out) {
                return false;
            }
            return push_expr(&bin.right, out);
        }
        let left_anchor = static_string_value(&bin.left).is_some()
            || matches!(bin.left.without_parentheses(), Expression::TemplateLiteral(_));
        let right_anchor = static_string_value(&bin.right).is_some()
            || matches!(bin.right.without_parentheses(), Expression::TemplateLiteral(_));
        if left_anchor
            || right_anchor
            || (is_string_producing_expr(&bin.left) && is_string_producing_expr(&bin.right))
        {
            return push_expr(&bin.left, out) && push_expr(&bin.right, out);
        }
        false
    }
    let mut parts = Vec::new();
    if !walk_left(bin, &mut parts) {
        return None;
    }
    Some(parts)
}

fn build_concat_candidate<'a>(
    start: usize,
    end: usize,
    parts: &[ConcatPart<'a>],
    kind: &'static str,
    priority: u8,
) -> ConcatBuild<'a> {
    let mut pattern = String::new();
    let mut expr_spans = Vec::new();
    let mut dyn_exprs = Vec::new();
    for part in parts {
        match part {
            ConcatPart::Lit(s) => {
                if s.contains("{{") || s.contains("}}") {
                    return ConcatBuild::Skip;
                }
                pattern.push_str(s);
            }
            ConcatPart::Expr(e) => {
                let idx = expr_spans.len();
                use std::fmt::Write as _;
                let _ = write!(pattern, "{{{{{idx}}}}}");
                let sp = e.span();
                expr_spans.push((sp.start as usize, sp.end as usize));
                dyn_exprs.push(*e);
            }
        }
    }
    if expr_spans.is_empty() {
        return ConcatBuild::Candidate(Candidate {
            start,
            end,
            text: pattern,
            shape: CandidateShape::String,
            kind,
            priority,
            expr_spans,
            insert_label_prop: false,
        });
    }
    if !is_human_ui_text(&pattern, true) {
        return ConcatBuild::RecurseExprs(dyn_exprs);
    }
    ConcatBuild::Candidate(Candidate {
        start,
        end,
        text: pattern,
        shape: CandidateShape::Template,
        kind,
        priority,
        expr_spans,
        insert_label_prop: false,
    })
}

fn mark_block_return_sinks(stmts: &[Statement<'_>], sinks: &mut HashSet<String>) {
    fn collect_ident(e: &Expression<'_>, sinks: &mut HashSet<String>) {
        match e.without_parentheses() {
            Expression::Identifier(id) => {
                sinks.insert(id.name.to_string());
            }
            Expression::ConditionalExpression(c) => {
                collect_ident(&c.consequent, sinks);
                collect_ident(&c.alternate, sinks);
            }
            Expression::LogicalExpression(l) => {
                use oxc_ast::ast::LogicalOperator;
                if matches!(l.operator, LogicalOperator::Or | LogicalOperator::Coalesce) {
                    collect_ident(&l.left, sinks);
                }
                collect_ident(&l.right, sinks);
            }
            _ => {}
        }
    }
    fn walk_stmt(stmt: &Statement<'_>, sinks: &mut HashSet<String>) {
        match stmt {
            Statement::BlockStatement(b) => mark_block_return_sinks(&b.body, sinks),
            Statement::ReturnStatement(ret) => {
                if let Some(arg) = &ret.argument {
                    collect_ident(arg, sinks);
                }
            }
            _ => {}
        }
    }
    for stmt in stmts {
        match stmt {
            Statement::ReturnStatement(ret) => {
                if let Some(arg) = &ret.argument {
                    collect_ident(arg, sinks);
                }
            }
            Statement::SwitchStatement(sw) => {
                for c in &sw.cases {
                    mark_block_return_sinks(&c.consequent, sinks);
                }
            }
            Statement::IfStatement(ifs) => {
                walk_stmt(&ifs.consequent, sinks);
                if let Some(alt) = &ifs.alternate {
                    walk_stmt(alt, sinks);
                }
            }
            Statement::BlockStatement(b) => mark_block_return_sinks(&b.body, sinks),
            _ => {}
        }
    }
}

fn mark_display_fn_return_sinks(expr: &Expression<'_>, sinks: &mut HashSet<String>) {
    fn collect_ident(e: &Expression<'_>, sinks: &mut HashSet<String>) {
        match e.without_parentheses() {
            Expression::Identifier(id) => {
                sinks.insert(id.name.to_string());
            }
            Expression::ConditionalExpression(c) => {
                collect_ident(&c.consequent, sinks);
                collect_ident(&c.alternate, sinks);
            }
            Expression::LogicalExpression(l) => {
                use oxc_ast::ast::LogicalOperator;
                if matches!(l.operator, LogicalOperator::Or | LogicalOperator::Coalesce) {
                    collect_ident(&l.left, sinks);
                }
                collect_ident(&l.right, sinks);
            }
            _ => {}
        }
    }
    match expr.without_parentheses() {
        Expression::ArrowFunctionExpression(arrow) => match &arrow.body {
            ArrowFunctionBody::FunctionBody(body) => mark_block_return_sinks(&body.statements, sinks),
            other => {
                if let Some(expr) = other.as_expression() {
                    collect_ident(expr, sinks);
                }
            }
        },
        Expression::FunctionExpression(func) => {
            if let Some(body) = &func.body {
                mark_block_return_sinks(&body.statements, sinks);
            }
        }
        _ => {}
    }
}

fn expr_mentions_prop(expr: &Expression<'_>, prop: &str) -> bool {
    struct PropSearch<'a> {
        prop: &'a str,
        found: bool,
    }
    impl<'a> Visit<'_> for PropSearch<'a> {
        fn visit_static_member_expression(&mut self, it: &oxc_ast::ast::StaticMemberExpression<'_>) {
            if it.property.name == self.prop {
                self.found = true;
                return;
            }
            walk::walk_static_member_expression(self, it);
        }
    }
    let mut s = PropSearch { prop, found: false };
    s.visit_expression(expr);
    s.found
}

fn props_look_like_icon(props: &ObjectExpression<'_>) -> bool {
    for pk in &props.properties {
        let ObjectPropertyKind::ObjectProperty(p) = pk else {
            continue;
        };
        if matches!(prop_key_name(&p.key), Some("className" | "class"))
            && expr_contains_icon_class(&p.value)
        {
            return true;
        }
    }
    false
}

fn expr_contains_icon_class(expr: &Expression<'_>) -> bool {
    match expr.without_parentheses() {
        Expression::StringLiteral(s) => {
            s.value.contains("material-symbols") || s.value.contains("material-icons")
        }
        Expression::TemplateLiteral(t) => t.quasis.iter().any(|q| {
            q.value
                .raw
                .contains("material-symbols")
                || q.value.raw.contains("material-icons")
        }),
        Expression::CallExpression(call) => call.arguments.iter().any(|a| {
            a.as_expression()
                .is_some_and(expr_contains_icon_class)
        }),
        Expression::ConditionalExpression(c) => {
            expr_contains_icon_class(&c.consequent) || expr_contains_icon_class(&c.alternate)
        }
        _ => false,
    }
}

fn is_json_schema_type_value(expr: &Expression<'_>) -> bool {
    fn is_schema_prim(s: &str) -> bool {
        matches!(
            s,
            "object" | "array" | "string" | "number" | "integer" | "boolean" | "null"
        )
    }
    match expr.without_parentheses() {
        Expression::StringLiteral(s) => s.value.as_str().is_some_and(is_schema_prim),
        Expression::ArrayExpression(arr) => {
            !arr.elements.is_empty()
                && arr.elements.iter().all(|el| {
                    matches!(
                        el.as_expression().map(Expression::without_parentheses),
                        Some(Expression::StringLiteral(s)) if s.value.as_str().is_some_and(is_schema_prim)
                    )
                })
        }
        _ => false,
    }
}

fn looks_like_schema_or_grammar_object(obj: &ObjectExpression<'_>) -> bool {
    let mut has_schema_type = false;
    let mut has_schema_kw = false;
    for pk in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(p) = pk else {
            continue;
        };
        let Some(k) = prop_key_name(&p.key) else {
            continue;
        };
        match k {
            "$schema" | "$ref" | "additionalProperties" | "inputSchema" | "outputSchema"
            | "jsonSchema" | "patternProperties" | "scopeName" | "repository" | "beginCaptures"
            | "endCaptures" => return true,
            "type" if is_json_schema_type_value(&p.value) => has_schema_type = true,
            "properties" | "required" | "items" | "enum" | "oneOf" | "anyOf" | "allOf"
            | "minLength" | "maxLength" | "minimum" | "maximum" => has_schema_kw = true,
            _ => {}
        }
    }
    has_schema_type && has_schema_kw
}

fn is_non_text_html_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script"
            | "style"
            | "noscript"
            | "svg"
            | "path"
            | "circle"
            | "ellipse"
            | "rect"
            | "line"
            | "polygon"
            | "polyline"
            | "g"
            | "defs"
            | "linearGradient"
            | "radialGradient"
            | "stop"
            | "clipPath"
            | "mask"
            | "use"
            | "filter"
            | "pattern"
            | "symbol"
            | "marker"
            | "iframe"
            | "canvas"
            | "video"
            | "audio"
            | "source"
            | "img"
            | "br"
            | "hr"
            | "input"
            | "textarea"
            | "meta"
            | "link"
    ) || tag.starts_with("fe")
        || tag.starts_with("animate")
}

fn is_html_display_attr(key: &str) -> bool {
    matches!(
        key,
        "title"
            | "placeholder"
            | "aria-label"
            | "aria-description"
            | "aria-placeholder"
            | "aria-valuetext"
            | "alt"
            | "data-tooltip"
            | "data-tooltip-content"
    )
}

fn is_component_display_prop(key: &str) -> bool {
    matches!(
        key,
        "label"
            | "subLabel"
            | "subtitle"
            | "description"
            | "shortDescription"
            | "helperText"
            | "tooltip"
            | "tooltipText"
            | "tooltipTitle"
            | "tooltipContent"
            | "tooltipDescription"
            | "emptyText"
            | "emptyMessage"
            | "emptyTitle"
            | "emptyDescription"
            | "heading"
            | "subheading"
            | "headerText"
            | "footerText"
            | "buttonLabel"
            | "buttonText"
            | "confirmLabel"
            | "confirmText"
            | "cancelLabel"
            | "cancelText"
            | "submitLabel"
            | "submitText"
            | "actionLabel"
            | "actionText"
            | "ctaLabel"
            | "ctaText"
            | "primaryLabel"
            | "secondaryLabel"
            | "accessibilityLabel"
            | "errorMessage"
            | "warningMessage"
            | "infoMessage"
            | "statusText"
            | "badgeText"
            | "badgeLabel"
            | "message"
            | "summary"
            | "caption"
            | "hint"
            | "note"
            | "text"
            | "sectionTitle"
            | "modalTitle"
            | "dialogTitle"
            | "deleteTitle"
            | "tabLabel"
            | "bannerText"
            | "bannerTitle"
            | "calloutBody"
    ) || key.ends_with("AriaLabel")
        || key.ends_with("Label")
        || (key.ends_with("Title") && key != "xLinkTitle")
        || (key.ends_with("Heading")
            && !matches!(key, "atxHeading" | "setextHeading" | "revealHeading"))
        || key.ends_with("Description")
        || key.ends_with("Text")
        || key.ends_with("Message")
        || key.ends_with("Placeholder")
        || key.ends_with("Tooltip")
        || key == "eyebrow"
}

fn web_config_object_key_kind(key: &str) -> Option<&'static str> {
    match key {
        "label" | "displayName" | "eyebrow" => Some("web:label"),
        "title" | "subtitle" | "heading" | "subheading" => Some("web:title"),
        "description" | "hint" | "caption" | "summary" | "calloutBody" => Some("web:desc"),
        "placeholder" => Some("web:placeholder"),
        "tooltip" | "tooltipContent" => Some("web:tooltip"),
        "emptyMessageSingular" | "emptyMessagePlural" | "projectNoun" => Some("web:noun"),
        "aria-label" | "ariaLabel" | "aria-description" | "ariaDescription" => Some("web:attr"),
        "xLinkTitle" | "xlinkTitle" | "rawText" | "mimeTypeLabel" | "ariaLabelledBy"
        | "onMessage" | "insertText" | "getTitle" | "mentionText" | "rawSelectionText"
        | "atxHeading" | "setextHeading" | "revealHeading" => None,
        _ if key.ends_with("AriaLabel") => Some("web:attr"),
        _ if key.ends_with("Placeholder") => Some("web:placeholder"),
        _ if key.ends_with("Tooltip") => Some("web:tooltip"),
        _ if key.ends_with("Label") => Some("web:label"),
        _ if key.ends_with("Title") || key.ends_with("Heading") => Some("web:title"),
        _ if key.ends_with("Description") => Some("web:desc"),
        _ if key.ends_with("Text") || key.ends_with("Message") => Some("web:text"),
        _ => None,
    }
}

fn collect_param_names(params: &FormalParameters<'_>) -> HashSet<String> {
    fn walk_pat(pat: &BindingPattern<'_>, out: &mut HashSet<String>) {
        match pat {
            BindingPattern::BindingIdentifier(id) => {
                out.insert(id.name.to_string());
            }
            BindingPattern::AssignmentPattern(a) => walk_pat(&a.left, out),
            BindingPattern::ObjectPattern(obj) => {
                for p in &obj.properties {
                    walk_pat(&p.value, out);
                }
                if let Some(rest) = &obj.rest {
                    walk_pat(&rest.argument, out);
                }
            }
            BindingPattern::ArrayPattern(arr) => {
                for elem in arr.elements.iter().flatten() {
                    walk_pat(elem, out);
                }
                if let Some(rest) = &arr.rest {
                    walk_pat(&rest.argument, out);
                }
            }
        }
    }
    let mut out = HashSet::new();
    for item in &params.items {
        walk_pat(&item.pattern, &mut out);
    }
    if let Some(rest) = &params.rest {
        walk_pat(&rest.rest.argument, &mut out);
    }
    out
}

fn is_permission_scope_expr(expr: &Expression<'_>) -> bool {
    let Expression::StaticMemberExpression(outer) = expr.without_parentheses() else {
        return false;
    };
    matches!(
        outer.object.without_parentheses(),
        Expression::StaticMemberExpression(inner) if inner.property.name == "PermissionScope"
    )
}

fn is_non_string_primitive(expr: &Expression<'_>) -> bool {
    match expr.without_parentheses() {
        Expression::NumericLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::BooleanLiteral(_) => true,
        Expression::UnaryExpression(u)
            if matches!(u.operator, oxc_ast::ast::UnaryOperator::Void) =>
        {
            true
        }
        Expression::Identifier(id) if id.name == "undefined" => true,
        _ => false,
    }
}

fn looks_like_display_enum_label(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 2 || t.len() > 120 {
        return false;
    }
    let Some(first) = t.chars().next() else {
        return false;
    };
    let valid_start = first.is_ascii_uppercase()
        || (first.is_ascii_digit() && t.contains(' ') && t.bytes().any(|b| b.is_ascii_alphabetic()));
    if !valid_start {
        return false;
    }
    // Reject ALL_CAPS constants like `ALWAYS_PROCEED` or `EAGER`.
    if t.len() >= 3 && t.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') {
        return false;
    }
    is_human_ui_text(t, false)
}

/// Filter out obvious non-UI strings (identifiers, URLs, CSS, paths, pure punctuation/numbers,
/// already-Chinese strings, icon ligatures) while retaining genuine English UI text.
pub fn is_human_ui_text(raw: &str, is_template: bool) -> bool {
    let s = raw.trim();
    if s.is_empty() || s.len() > 600 {
        return false;
    }
    // Strip `{{n}}` markers when checking alphabetic content.
    let mut ascii_letters = 0usize;
    let mut has_cjk = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_template && i + 1 < bytes.len() && bytes[i] == b'{' && bytes[i + 1] == b'{'
            && let Some(rel) = s[i + 2..].find("}}")
        {
            i += 4 + rel;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        if ch.is_ascii_alphabetic() {
            ascii_letters += 1;
        } else if ('\u{4E00}'..='\u{9FFF}').contains(&ch) {
            has_cjk = true;
        }
        i += ch.len_utf8();
    }
    if ascii_letters < 2 || has_cjk {
        return false;
    }
    // Single-token non-prose patterns: URLs, paths, emails, MIME types, CSS tokens, snake/kebab/camel IDs.
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("ws://")
        || lower.starts_with("wss://")
        || lower.starts_with("mailto:")
        || lower.starts_with("data:")
        || lower.starts_with("file://")
        || lower.starts_with("plugin://")
        || lower.starts_with("chrome://")
        || lower.starts_with("javascript:")
        || lower.starts_with("rgba(")
        || lower.starts_with("rgb(")
        || lower.starts_with("hsl(")
        || lower.starts_with("var(--")
        || lower.starts_with("calc(")
    {
        return false;
    }
    // Reject single tokens without spaces that look like technical identifiers.
    if !s.contains(' ') {
        if s.contains("://")
            || s.starts_with("--")
            || s.starts_with('/')
            || s.starts_with("./")
            || s.starts_with("../")
            || s.starts_with("~/")
            || s.starts_with('.')
            || s.starts_with('#')
            || s.starts_with('@')
        {
            return false;
        }
        // snake_case or icon ligature like `chat_add_on`
        if s.contains('_') && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return false;
        }
        // kebab-case like `flex-col` or `model-selector` (lowercase only)
        if s.contains('-')
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return false;
        }
        // camelCase like `enableTerminalSandbox` (starts lowercase, contains uppercase)
        if s.as_bytes()[0].is_ascii_lowercase()
            && s.bytes().any(|b| b.is_ascii_uppercase())
            && s.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return false;
        }
        // ALL_CAPS token without spaces (except short UI labels handled if needed)
        if s.len() >= 3
            && s.bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            return false;
        }
        // Dotted identifier like `foo.bar.baz` or `main.js`
        if s.contains('.')
            && !s.ends_with('.')
            && !s.ends_with("...")
            && !s.ends_with('…')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
        {
            return false;
        }
        // MIME types like `application/json`
        if s.contains('/')
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'/' | b'-' | b'+' | b'.'))
        {
            return false;
        }
        // Single short lowercase CSS/attribute keyword like `px`, `ms`, `inline`, `auto`, `none`
        if !is_template
            && s.len() <= 2
            && s.bytes().all(|b| b.is_ascii_lowercase())
        {
            return false;
        }
        // File-like hex hashes
        if s.len() >= 16 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
    }
    // Reject obvious multi-token Tailwind/CSS utility strings (e.g. "flex items-center gap-2").
    if looks_like_css_class_list(s) {
        return false;
    }
    // Reject SVG path data like "M12 2L4 5v6..." (including multi-line or templated KaTeX paths).
    if (s.starts_with('M') || s.starts_with('m')) && s.len() > 8 {
        let mut is_svg_path = true;
        let mut j = 0;
        let sb = s.as_bytes();
        while j < sb.len() {
            if is_template && j + 1 < sb.len() && sb[j] == b'{' && sb[j + 1] == b'{'
                && let Some(rel) = s[j + 2..].find("}}")
            {
                j += 4 + rel;
                continue;
            }
            let b = sb[j];
            if !(b.is_ascii_digit()
                || matches!(
                    b,
                    b' ' | b'\n' | b'\r' | b'\t' | b',' | b'.' | b'-' | b'M' | b'm' | b'L' | b'l'
                        | b'H' | b'h' | b'V' | b'v' | b'C' | b'c' | b'S' | b's' | b'Q' | b'q'
                        | b'T' | b't' | b'A' | b'a' | b'Z' | b'z'
                ))
            {
                is_svg_path = false;
                break;
            }
            j += 1;
        }
        if is_svg_path {
            return false;
        }
    }
    true
}

fn looks_like_css_class_list(s: &str) -> bool {
    let tokens: Vec<&str> = s.split_whitespace().collect();
    if tokens.len() < 2 {
        return false;
    }
    let css_hits = tokens
        .iter()
        .filter(|t| {
            t.contains('-')
                && t.bytes().all(|b| {
                    b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || matches!(b, b'-' | b':' | b'/' | b'[' | b']' | b'.' | b'%' | b'!')
                })
        })
        .count();
    css_hits >= 2 && css_hits * 2 >= tokens.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_and_patches_react_create_element_and_templates() {
        // Need >= 10 F.createElement calls to trigger dynamic React identifier detection.
        let mut src = String::new();
        for _ in 0..10 {
            src.push_str(r#"F.createElement("div",null,"Item");"#);
        }
        src.push_str(
            r#"
const a = F.createElement("button", { title: "Close tab", "data-testid": "close-btn" }, "Close");
const b = F.createElement("span", { className: "material-symbols-outlined" }, "settings");
const c = F.createElement("span", null, ok ? `Found ${n} files in ${dir}` : "No files");
const cfg = { id: "open_new", label: "New Conversation", icon: "chat_add_on" };
const cond = status === "Close";
"#,
        );

        let mut dict = Dictionary::default();
        dict.exact.insert("Close".into(), "关闭".into());
        dict.exact.insert("Close tab".into(), "关闭标签页".into());
        dict.exact.insert("No files".into(), "暂无文件".into());
        dict.exact.insert("New Conversation".into(), "新建对话".into());
        dict.exact.insert("settings".into(), "设置".into());
        dict.templates.insert(
            "Found {{0}} files in {{1}}".into(),
            "在 {{1}} 中找到 {{0}} 个文件".into(),
        );

        let (patched, stats) = patch(&src, Scope::Web, false, &dict).unwrap();
        assert_eq!(stats.translated, 5);
        assert!(patched.contains(r#"title: "关闭标签页""#));
        assert!(patched.contains(r#""data-testid": "close-btn""#));
        assert!(patched.contains(r#"}, "关闭")"#));
        // Material Symbols icon text MUST NOT be touched!
        assert!(patched.contains(r#""material-symbols-outlined" }, "settings""#));
        // Reordered template literal preserves exact expressions!
        assert!(patched.contains("`在 ${dir} 中找到 ${n} 个文件`"));
        assert!(patched.contains(r#"label: "新建对话""#));
        // Internal `===` comparison MUST NOT be touched!
        assert!(patched.contains(r#"status === "Close""#));
    }

    #[test]
    fn extracts_desktop_menu_and_dialog() {
        let src = r#"
Menu.buildFromTemplate([
  { label: "File", submenu: [{ label: "Quit", accelerator: "CmdOrCtrl+Q" }] }
]);
dialog.showMessageBox({ title: "Confirm", message: "Exit now?", buttons: ["Cancel", "Exit"] });
tray.setToolTip("Antigravity");
console.log("Quit");
"#;
        let mut dict = Dictionary::default();
        dict.exact.insert("File".into(), "文件".into());
        dict.exact.insert("Quit".into(), "退出".into());
        dict.exact.insert("Confirm".into(), "确认".into());
        dict.exact.insert("Exit now?".into(), "确定现在退出吗？".into());
        dict.exact.insert("Cancel".into(), "取消".into());
        dict.exact.insert("Exit".into(), "退出".into());

        let (patched, stats) = patch(src, Scope::Desktop, false, &dict).unwrap();
        assert_eq!(stats.translated, 6);
        assert!(patched.contains(r#"label: "文件""#));
        assert!(patched.contains(r#"label: "退出""#));
        assert!(patched.contains(r#"buttons: ["取消", "退出"]"#));
        assert!(patched.contains(r#"console.log("Quit")"#));
    }

    #[test]
    fn skips_json_schema_objects() {
        let src = r#"const s = { type: "object", properties: { a: { type: "string", description: "Internal schema doc" } }, required: ["a"] };"#;
        let cands = extract(src, Scope::Web, false).unwrap();
        assert!(cands.iter().all(|c| c.text != "Internal schema doc") || cands.len() == 1);
    }

    #[test]
    fn extracts_submenus_suffix_labels_empty_templates_and_screen_registry() {
        let mut src = String::new();
        for _ in 0..10 {
            src.push_str(r#"F.createElement("div",null,"Item");"#);
        }
        src.push_str(
            r#"
const sub = { id: "copy", type: "submenu", label: "Copy", items: [] };
const nav = { title: "Automations", sidebarLabel: "Automations", emptyMessagePlural: "automations" };
const pin = { id: "pin", label: `${d ? "Unpin" : "Pin"}${k ? " This Conversation" : ""}` };
const btn = UI({ variant: "secondary", size: "sm", children: "Details" });
const screens = [
  { screen: "General" },
  { screen: "Projects", label: "Projects" },
  { screen: "App", label: "Application" },
  { screen: "Appearance" },
];
const screenMap = new Map([...screens.filter(a => a.label !== void 0).map(a => [a.screen, a.label]), ["Provide Feedback", "Give Feedback"]]);
function opts(c) {
  var f = c ? "Side Panel" : "Built-in Browser";
  return {
    resolveOptionToString: h => { switch (h) { case "preview": return f; default: return "External Browser"; } },
    verbose: { resolveOptionToString: h => h ? "Verbose" : "Default" },
  };
}
"#,
        );
        let mut dict = Dictionary::default();
        dict.exact.insert("Copy".into(), "复制".into());
        dict.exact.insert("Automations".into(), "自动化".into());
        dict.exact.insert("automations".into(), "自动化任务".into());
        dict.exact.insert("Pin".into(), "置顶".into());
        dict.exact.insert("Unpin".into(), "取消置顶".into());
        dict.exact.insert(" This Conversation".into(), "此对话".into());
        dict.exact.insert("Details".into(), "详情".into());
        dict.exact.insert("General".into(), "通用".into());
        dict.exact.insert("Projects".into(), "项目".into());
        dict.exact.insert("Application".into(), "应用程序".into());
        dict.exact.insert("Appearance".into(), "外观".into());
        dict.exact.insert("Give Feedback".into(), "提交反馈".into());
        dict.exact.insert("Side Panel".into(), "侧边面板".into());
        dict.exact.insert("Built-in Browser".into(), "内置浏览器".into());
        dict.exact.insert("External Browser".into(), "外部浏览器".into());
        dict.exact.insert("Verbose".into(), "详细".into());
        dict.exact.insert("Default".into(), "默认".into());

        let (patched, _) = patch(&src, Scope::Web, false, &dict).unwrap();
        assert!(patched.contains(r#"type: "submenu", label: "复制""#));
        assert!(patched.contains(r#"sidebarLabel: "自动化", emptyMessagePlural: "自动化任务""#));
        assert!(patched.contains(r#"`${d ? "取消置顶" : "置顶"}${k ? "此对话" : ""}`"#));
        assert!(patched.contains(r#"children: "详情""#));
        // `screen` route key must stay intact while `label` is inserted!
        assert!(patched.contains(r#"{ screen: "General" ,label:"通用"}"#));
        assert!(patched.contains(r#"{ screen: "Appearance" ,label:"外观"}"#));
        assert!(patched.contains(r#"["Provide Feedback", "提交反馈"]"#));
        assert!(patched.contains(r#""侧边面板" : "内置浏览器""#));
        assert!(patched.contains(r#"return "外部浏览器""#));
        assert!(patched.contains(r#"h ? "详细" : "默认""#));
    }

    #[test]
    fn extracts_binary_concat_getters_msg_fns_and_extended_switches() {
        let mut src = String::new();
        for _ in 0..10 {
            src.push_str(r#"F.createElement("div",null,"Item");"#);
        }
        src.push_str(
            r#"
function Onc(){return"Account"}
function fK(){return"Controls the actions the agent can take."}
function P9b(){return"globalThis.__agyPageAgent.getLocationHref()"}
function yte(){return"grid"}
function days(a){switch(a){case 0:return"Never";case 7:return"7 days";case 14:return"14 days";default:return"3 days"}}
function screenName(a){switch(a){case "Provide Feedback":return"Give Feedback";case "Account":return"Account";default:return a}}
function cap(a){switch(a){case "LIMIT":return"Conversation limit reached";case "PLAN":return"Plan upgrade required";default:throw Error("bad")}}
const obj = {
  get label(){return"Accept Step"},
  get description(){return"A shell setup script."},
  overrides: { getLabel: () => "Open File Search" },
  description: a => a ? "Built-in browser" : "External browser",
};
function View({ n, x, y, name }) {
  var btn = "Add (" + String(n) + ")";
  var sum = (x + y) + " items left";
  return F.createElement("div", { "aria-label": "Account: " + name }, btn, sum);
}
"#,
        );
        let mut dict = Dictionary::default();
        dict.exact.insert("Account".into(), "账号".into());
        dict.exact.insert("Controls the actions the agent can take.".into(), "控制智能体可执行的操作。".into());
        dict.exact.insert("Never".into(), "从不".into());
        dict.exact.insert("7 days".into(), "7 天".into());
        dict.exact.insert("14 days".into(), "14 天".into());
        dict.exact.insert("3 days".into(), "3 天".into());
        dict.exact.insert("Give Feedback".into(), "提交反馈".into());
        dict.exact.insert("Conversation limit reached".into(), "已达对话上限".into());
        dict.exact.insert("Plan upgrade required".into(), "需要升级方案".into());
        dict.exact.insert("Accept Step".into(), "接受步骤".into());
        dict.exact.insert("A shell setup script.".into(), "Shell 启动脚本。".into());
        dict.exact.insert("Open File Search".into(), "打开文件搜索".into());
        dict.exact.insert("Built-in browser".into(), "内置浏览器".into());
        dict.exact.insert("External browser".into(), "外部浏览器".into());
        dict.templates.insert("Add ({{0}})".into(), "添加（{{0}}）".into());
        dict.templates.insert("{{0}} items left".into(), "剩余 {{0}} 项".into());
        dict.templates.insert("Account: {{0}}".into(), "账号：{{0}}".into());

        let (patched, _) = patch(&src, Scope::Web, false, &dict).unwrap();
        assert!(patched.contains(r#"function Onc(){return"账号"}"#));
        assert!(patched.contains(r#"function fK(){return"控制智能体可执行的操作。"}"#));
        assert!(patched.contains(r#"globalThis.__agyPageAgent.getLocationHref()"#));
        assert!(patched.contains(r#"function yte(){return"grid"}"#));
        assert!(patched.contains(r#"case 7:return"7 天""#));
        assert!(patched.contains(r#"case "Provide Feedback":return"提交反馈""#));
        assert!(patched.contains(r#"case "LIMIT":return"已达对话上限""#));
        assert!(patched.contains(r#"get label(){return"接受步骤"}"#));
        assert!(patched.contains(r#"getLabel: () => "打开文件搜索""#));
        assert!(patched.contains(r#""内置浏览器" : "外部浏览器""#));
        assert!(patched.contains("var btn = `添加（${String(n)}）`;"));
        assert!(patched.contains("var sum = `剩余 ${(x + y)} 项`;"));
        assert!(patched.contains(r#""aria-label": `账号：${name}`"#));

        // Mixed TemplateLiteral + StringLiteral concatenation (e.g. desktop dialogs)
        let desk = r#"dialog.showMessageBox({ detail: `Page from ${host}. ` + "Allow access?" });"#;
        let mut d2 = Dictionary::default();
        d2.templates
            .insert("Page from {{0}}. Allow access?".into(), "来自 {{0}} 的页面。是否允许访问？".into());
        let (p2, _) = patch(desk, Scope::Desktop, false, &d2).unwrap();
        assert!(p2.contains("detail: `来自 ${host} 的页面。是否允许访问？`"));

        // Multi-line templated SVG path data (KaTeX) must be rejected as non-UI text.
        assert!(!is_human_ui_text(
            "M145 15 v585 v{{0}} v585 c2.667,10,9.667,15,21,15\nc10,0,16.667,-5,20,-15z",
            true
        ));
    }

    #[test]
    fn extracts_240_titled_messages_headings_slots_permissions_and_suppressed_plurals() {
        let mut src = String::new();
        for _ in 0..10 {
            src.push_str(r#"F.createElement("div",null,"Item");"#);
        }
        src.push_str(
            r#"
const card = {
  defaultHeading: "Workspace Browser",
  calloutHeading: "Waiting on you",
  calloutBody: okc("Preview servers (e.g., __BROWSER_SLOT_0__).", { __BROWSER_SLOT_0__: null }),
};
const toast = { tag: "t", title: "Saved", message: "Link copied to clipboard." };
function Invites(g, ok) {
  if (g === 0) return null;
  var u = g === 1 ? "1 invite" : `${g} invites`;
  g = g === 1 ? "1 project invitation" : `${g} project invitations`;
  var files = `${ok} File${ok === 1 ? "" : "s"} With Changes`;
  return F.createElement("div", { "aria-label": g }, u, files);
}
function Perms(n, flag, target) {
  var La = (gb, eb) => ({ gb, eb });
  const pairs = [[L.PermissionScope.GLOBAL, "Yes, always allow"]];
  La("Yes, allow this time", L.PermissionScope.ONCE);
  let eb;
  eb = flag ? i3("Yes, allow __PERMISSION_TARGET_SLOT__ in this conversation", target) : "Yes, save rule in this conversation";
  La(eb, L.PermissionScope.CONVERSATION);
  return pairs;
}
"#,
        );
        let mut dict = Dictionary::default();
        dict.exact.insert("Item".into(), "条目".into());
        dict.exact.insert("Workspace Browser".into(), "工作区浏览器".into());
        dict.exact.insert("Waiting on you".into(), "等待你处理".into());
        dict.exact.insert(
            "Preview servers (e.g., __BROWSER_SLOT_0__).".into(),
            "预览服务器（例如 __BROWSER_SLOT_0__）。".into(),
        );
        dict.exact.insert("Saved".into(), "已保存".into());
        dict.exact
            .insert("Link copied to clipboard.".into(), "链接已复制到剪贴板。".into());
        dict.exact.insert("1 invite".into(), "1 条邀请".into());
        dict.templates.insert("{{0}} invites".into(), "{{0}} 条邀请".into());
        dict.exact
            .insert("1 project invitation".into(), "1 条项目邀请".into());
        dict.templates
            .insert("{{0}} project invitations".into(), "{{0}} 条项目邀请".into());
        dict.templates.insert(
            "{{0}} File{{1}} With Changes".into(),
            "{{0}} 个已更改文件{{!1}}".into(),
        );
        dict.exact
            .insert("Yes, always allow".into(), "是，始终允许".into());
        dict.exact
            .insert("Yes, allow this time".into(), "是，仅本次允许".into());
        dict.exact.insert(
            "Yes, allow __PERMISSION_TARGET_SLOT__ in this conversation".into(),
            "是，在此对话中允许 __PERMISSION_TARGET_SLOT__".into(),
        );
        dict.exact.insert(
            "Yes, save rule in this conversation".into(),
            "是，在此对话中保存规则".into(),
        );

        let (patched, stats) = patch(&src, Scope::Web, false, &dict).unwrap();
        assert_eq!(stats.untranslated, 0);
        assert!(patched.contains(r#"defaultHeading: "工作区浏览器""#));
        assert!(patched.contains(r#"calloutHeading: "等待你处理""#));
        assert!(patched.contains(r#"okc("预览服务器（例如 __BROWSER_SLOT_0__）。""#));
        assert!(patched.contains(r#"message: "链接已复制到剪贴板。""#));
        assert!(patched.contains(r#""1 条项目邀请" : `${g} 条项目邀请`"#));
        assert!(patched.contains("var files = `${ok} 个已更改文件`;"));
        assert!(patched.contains(r#"[L.PermissionScope.GLOBAL, "是，始终允许"]"#));
        assert!(patched.contains(r#"La("是，仅本次允许", L.PermissionScope.ONCE)"#));
        assert!(patched.contains(r#"i3("是，在此对话中允许 __PERMISSION_TARGET_SLOT__""#));
        assert!(patched.contains(r#""是，在此对话中保存规则""#));
    }
}
