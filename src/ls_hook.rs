use anyhow::{Result, bail};
use oxc_allocator::Allocator;
use oxc_ast::ast::{ArrayExpressionElement, Expression, Statement};
use oxc_ast_visit::Visit;
use oxc_ast_visit::walk;
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};

pub const HOOK_MODULE_PATH: &str = "dist/yexi-antigravity-toolbox.js";
pub const LEGACY_HOOK_MODULE_PATH: &str = "dist/antigravity-zh.js";
pub const HOOK_MARKER: &str = "/*yexi-antigravity-toolbox*/";
pub const LEGACY_HOOK_MARKER: &str = "/*antigravity-zh*/";

/// Pure CommonJS helper injected into `app.asar` as `dist/yexi-antigravity-toolbox.js`.
/// Appends `--web_bundle_path=<resources>/yexi-antigravity-toolbox/web` only when the bundle
/// exists and matches the current `language_server.exe` (fast stat check + SHA-256 fallback).
pub fn hook_module_source() -> String {
    r#""use strict";
const fs = require("node:fs");
const path = require("node:path");
const crypto = require("node:crypto");

function hasWebBundleFlag(args) {
  return args.some(
    (a) =>
      typeof a === "string" &&
      (a === "--web_bundle_path" ||
        a === "-web_bundle_path" ||
        a.startsWith("--web_bundle_path=") ||
        a.startsWith("-web_bundle_path="))
  );
}

function serverMatches(serverBinary, meta) {
  if (typeof serverBinary !== "string" || !serverBinary) return true;
  if (!fs.existsSync(serverBinary)) return false;
  const stat = fs.statSync(serverBinary);
  if (typeof meta.server_size === "number" && stat.size !== meta.server_size) {
    return false;
  }
  if (
    typeof meta.server_mtime_ms === "number" &&
    Math.abs(stat.mtimeMs - meta.server_mtime_ms) <= 2000
  ) {
    return true;
  }
  if (typeof meta.server_sha256 === "string" && meta.server_sha256.length === 64) {
    const hash = crypto
      .createHash("sha256")
      .update(fs.readFileSync(serverBinary))
      .digest("hex");
    return hash === meta.server_sha256;
  }
  return false;
}

function attachWebBundle(args, serverBinary) {
  try {
    if (!Array.isArray(args) || hasWebBundleFlag(args)) return;
    const rootDir = path.join(process.resourcesPath, "yexi-antigravity-toolbox");
    const metaPath = path.join(rootDir, "meta.json");
    const webDir = path.join(rootDir, "web");
    if (!fs.existsSync(metaPath) || !fs.existsSync(path.join(webDir, "index.html"))) {
      return;
    }
    const meta = JSON.parse(fs.readFileSync(metaPath, "utf8"));
    if (!serverMatches(serverBinary, meta)) return;
    args.push(`--web_bundle_path=${webDir}`);
  } catch {
    // Fall back to the embedded web bundle on any mismatch or I/O failure.
  }
}

module.exports = { attachWebBundle };
"#
    .to_string()
}

/// Locate the language server startup `args = [ ...baseLsArgs(...), ... ]` declaration
/// in `dist/languageServer.js` via AST and insert the single guarded hook call after it.
pub fn attach_to_language_server_js(source: &str) -> Result<String> {
    if source.contains(HOOK_MARKER) || source.contains(LEGACY_HOOK_MARKER) {
        bail!("dist/languageServer.js 已包含前端覆写钩子，请先基于原版备份恢复");
    }

    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::cjs()).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() {
        bail!("无法解析 dist/languageServer.js");
    }

    let mut finder = ArgsFinder { hits: Vec::new() };
    finder.visit_program(&parsed.program);

    if finder.hits.is_empty() {
        bail!("未在 dist/languageServer.js 中找到 language_server 启动参数构造位置");
    }
    if finder.hits.len() > 1 {
        bail!(
            "在 dist/languageServer.js 中匹配到 {} 处疑似启动参数构造，已停止以避免误改",
            finder.hits.len()
        );
    }

    let hit = &finder.hits[0];
    let guard = if hit.has_wsl_guard {
        "typeof wsl===\"undefined\"||!wsl"
    } else {
        "true"
    };
    let snippet = format!(
        "\n{HOOK_MARKER}if({guard}){{require(\"./yexi-antigravity-toolbox.js\").attachWebBundle({},exports.LS_BINARY);}}",
        hit.var_name
    );

    let mut out = String::with_capacity(source.len() + snippet.len());
    out.push_str(&source[..hit.insert_offset]);
    out.push_str(&snippet);
    out.push_str(&source[hit.insert_offset..]);

    let verify_alloc = Allocator::default();
    let check = Parser::new(&verify_alloc, &out, SourceType::cjs()).parse();
    if check.fatal_error || !check.diagnostics.is_empty() {
        bail!("注入 dist/languageServer.js 钩子后语法校验失败");
    }

    Ok(out)
}

struct ArgsHit {
    var_name: String,
    insert_offset: usize,
    has_wsl_guard: bool,
}

struct ArgsFinder {
    hits: Vec<ArgsHit>,
}

impl<'a> Visit<'a> for ArgsFinder {
    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        if let Statement::VariableDeclaration(decl) = stmt {
            for declarator in &decl.declarations {
                if let Some(ident) = declarator.id.get_binding_identifier()
                    && let Some(Expression::ArrayExpression(arr)) = &declarator.init
                    && is_ls_args_array(arr)
                {
                    self.hits.push(ArgsHit {
                        var_name: ident.name.to_string(),
                        insert_offset: stmt.span().end as usize,
                        has_wsl_guard: true,
                    });
                }
            }
        }
        walk::walk_statement(self, stmt);
    }
}

fn is_ls_args_array(arr: &oxc_ast::ast::ArrayExpression<'_>) -> bool {
    let mut has_base_ls_args = false;
    let mut has_standalone_or_sidecars = false;
    for elem in &arr.elements {
        match elem {
            ArrayExpressionElement::SpreadElement(spread) => {
                if expr_calls_named(&spread.argument, "baseLsArgs") {
                    has_base_ls_args = true;
                }
            }
            ArrayExpressionElement::StringLiteral(s)
                if s.value == "--enable_sidecars" || s.value == "--standalone" =>
            {
                has_standalone_or_sidecars = true;
            }
            _ => {}
        }
    }
    has_base_ls_args || has_standalone_or_sidecars
}

fn expr_calls_named(expr: &Expression<'_>, name: &str) -> bool {
    let Expression::CallExpression(call) = expr.without_parentheses() else {
        return false;
    };
    let callee = call.callee.without_parentheses();
    match callee {
        Expression::Identifier(id) => id.name == name,
        Expression::StaticMemberExpression(m) => m.property.name == name,
        Expression::SequenceExpression(seq) => seq.expressions.last().is_some_and(|e| match e {
            Expression::StaticMemberExpression(m) => m.property.name == name,
            Expression::Identifier(id) => id.name == name,
            _ => false,
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attaches_hook_after_base_ls_args_array() {
        let sample = r#"
"use strict";
function start({ wsl }) {
    const args = [
        ...(0, lsDefaults_1.baseLsArgs)({ ideVersion: "2.38.0" }),
        '--enable_sidecars',
    ];
    if (wsl) { args.push('--exit_on_stdin_close'); }
    return args;
}
"#;
        let patched = attach_to_language_server_js(sample).unwrap();
        assert!(patched.contains(HOOK_MARKER));
        assert!(patched.contains("yexi-antigravity-toolbox.js"));
        assert!(patched.contains("attachWebBundle(args,exports.LS_BINARY)"));
        assert!(patched.find("attachWebBundle").unwrap() < patched.find("if (wsl)").unwrap());
        assert!(attach_to_language_server_js(&patched).is_err());
    }
}
