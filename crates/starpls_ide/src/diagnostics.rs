use starpls_bazel::APIContext;
use starpls_common::Db;
use starpls_common::Diagnostic;
use starpls_common::File;
use starpls_common::FileId;
use starpls_common::FileRange;
use starpls_common::Severity;
use starpls_hir::diagnostics_for_file;
use starpls_hir::Db as _;
use starpls_hir::Semantics;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};

use crate::Database;

pub(crate) fn diagnostics(db: &Database, file_id: FileId) -> Vec<Diagnostic> {
    let file = match db.get_file(file_id) {
        Some(file) => file,
        None => return Vec::new(),
    };

    let mut diagnostics = db.gcx.with_tcx(db, |tcx| tcx.diagnostics_for_file(file));
    if file.api_context(db) == Some(APIContext::Build) {
        duplicate_targets(db, file, &mut diagnostics);
    }

    // Limit the amount of syntax errors we send, as this many syntax errors probably means something
    // is really wrong with the file being analyzed.
    diagnostics_for_file(db, file)
        .take(128)
        .chain(diagnostics)
        .collect()
}

fn duplicate_targets(db: &Database, file: File, diagnostics: &mut Vec<Diagnostic>) {
    let root = starpls_common::parse(db, file).syntax(db);
    let mut declarations = rustc_hash::FxHashMap::default();
    let sema = Semantics::new(db);
    let native = db.get_builtin_defs(&file.dialect(db)).rules(db);
    let is_rule = |call: &ast::CallExpr| {
        sema.resolve_call_expr(file, call).is_some_and(|callee| {
            let name = callee.name(db);
            callee.is_rule()
                || callee.is_macro()
                || (!callee.is_user_defined()
                    && native.global.iter().any(|rule| rule.name == name.as_str()))
        })
    };
    for call in root.children().filter_map(ast::CallExpr::cast) {
        let Some(token) = crate::target_name(&call) else {
            continue;
        };
        let Some(name) = token.value() else { continue };
        // Resolve only collisions. Legacy macros may consume a name without
        // ever declaring a target, so require known rules or symbolic macros.
        if let Some(first) = declarations.get(&name)
            && is_rule(first)
        {
            if is_rule(&call) {
                diagnostics.push(Diagnostic {
                    message: format!("Duplicate target `:{name}` in this package"),
                    range: FileRange {
                        file_id: file.id(db),
                        range: token.syntax().text_range(),
                    },
                    severity: Severity::Error,
                    tags: None,
                });
            }
            continue;
        }
        declarations.insert(name, call);
    }
}

// Accept a complete, explicit instruction. Free-form migration advice is for
// display only, even when it happens to contain another in-scope name.
fn suggested_name(message: &str) -> Option<&str> {
    let advice = message.strip_prefix("Deprecated: ").or_else(|| {
        message
            .strip_prefix("Argument \"")?
            .split_once("\" is deprecated. ")
            .map(|(_, reason)| reason)
    })?;
    let name = advice.strip_prefix("Use ")?.trim_end_matches('.');
    let name = name.strip_suffix(" instead").unwrap_or(name);
    let name = name
        .strip_prefix('`')
        .and_then(|s| s.strip_suffix('`'))
        .unwrap_or(name);
    let name = name.strip_suffix("()").unwrap_or(name);
    (!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        .then_some(name)
}

pub(crate) fn replacement(db: &Database, diagnostic: &Diagnostic) -> Option<String> {
    use starpls_hir::Name;
    use starpls_hir::ScopeDef;
    if !diagnostic
        .tags
        .as_ref()?
        .contains(&starpls_common::DiagnosticTag::Deprecated)
    {
        return None;
    }
    let suggested = suggested_name(&diagnostic.message)?;
    let file = db.get_file(diagnostic.range.file_id)?;
    let range = diagnostic.range.range;
    let root = starpls_common::parse(db, file).syntax(db);
    let call = root
        .covering_element(range)
        .ancestors()
        .find_map(ast::CallExpr::cast)?;
    let callee = call.callee()?;
    let sema = Semantics::new(db);
    let mut supplied = rustc_hash::FxHashMap::default();
    let mut keyword = false;
    for arg in call.arguments()?.arguments() {
        let ast::Argument::Keyword(arg) = arg else {
            return None;
        };
        let name = arg.name()?;
        let key = if name.syntax().text_range() == range {
            keyword = true;
            suggested.to_owned()
        } else {
            name.name()?.text().to_string()
        };
        if supplied.insert(key, arg.expr()?).is_some() {
            return None;
        }
    }
    let (replacement, ty) = if keyword {
        (suggested.to_owned(), sema.type_of_expr(file, &callee)?)
    } else {
        if callee.syntax().text_range() != range {
            return None;
        }
        let scope = sema.scope_for_expr(file, &callee)?;
        let ast::Expression::Name(old) = callee else {
            return None;
        };
        let defs = scope.resolve_name(&Name::from_ast_name_ref(old));
        let [original] = defs.as_slice() else {
            return None;
        };
        // Match imports by their exported name and resolved module, even when
        // either binding was aliased locally.
        let mut matches = scope
            .names()
            .filter(|(local, candidate)| match (original, candidate) {
                (ScopeDef::LoadItem(a), ScopeDef::LoadItem(b))
                    if b.name(db).as_str() == suggested =>
                {
                    let source = |item: &starpls_hir::LoadItem| {
                        sema.resolve_load_stmt(file, &item.load_stmt(db)?)
                    };
                    source(a).is_some_and(|module| Some(module) == source(b))
                }
                (ScopeDef::Callable(_), ScopeDef::Callable(_)) => {
                    local.as_str() == suggested
                        && original
                            .syntax_node_ptr(db)
                            .is_some_and(|ptr| ptr.file == file)
                        && candidate
                            .syntax_node_ptr(db)
                            .is_some_and(|ptr| ptr.file == file)
                }
                _ => false,
            });
        let (local, candidate) = matches.next()?;
        if matches.next().is_some()
            || scope.resolve_name(&local).as_slice() != std::slice::from_ref(&candidate)
        {
            return None;
        }
        let ty = candidate.ty(db);
        if !ty.is_callable() || ty.doc(db).is_some_and(|doc| doc.contains("Deprecated:")) {
            return None;
        }
        (local.as_str().to_owned(), ty)
    };
    if file
        .contents(db)
        .get(std::ops::Range::<usize>::from(range))?
        == replacement
    {
        return None;
    }
    for (param, expected) in ty.params(db) {
        if param.is_args_list(db) || param.is_kwargs_dict(db) || param.is_positional_only(db) {
            continue;
        }
        let name = param.name(db)?;
        if let Some(value) = supplied.remove(name.as_str()) {
            if !sema
                .type_of_expr(file, &value)?
                .is_assignable_to(db, &expected)
                || (name.as_str() == suggested
                    && param.doc(db).is_some_and(|doc| doc.contains("Deprecated:")))
            {
                return None;
            }
        } else if param.is_required(db) {
            return None;
        }
    }
    supplied.is_empty().then_some(replacement)
}
