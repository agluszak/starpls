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
    let ident = name.rsplit_once('%').map_or(name, |(_, n)| n);
    (!ident.is_empty()
        && !ident.starts_with(|c: char| c.is_ascii_digit())
        && ident
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    .then_some(name)
}

pub(crate) fn replacement(
    db: &Database,
    diagnostic: &Diagnostic,
) -> Option<(String, Option<String>)> {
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
    let (module, suggested) = match suggested.rsplit_once('%') {
        Some((label, name))
            if label.starts_with("//")
                && label.ends_with(".bzl")
                && label.contains(':')
                && !label.contains("..") =>
        {
            (Some(label), name)
        }
        Some(_) => return None,
        None => (None, suggested),
    };
    let mut import = None;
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
    let mut positional = Vec::new();
    for arg in call.arguments()?.arguments() {
        match arg {
            ast::Argument::Simple(a) => positional.push(a.expr()?),
            ast::Argument::UnpackedList(a) => match a.expr()? {
                ast::Expression::List(list) => positional.extend(list.elements()),
                ast::Expression::Tuple(t) => positional.extend(t.elements()),
                _ => return None,
            },
            ast::Argument::UnpackedDict(a) => {
                let ast::Expression::Dict(d) = a.expr()? else {
                    return None;
                };
                for entry in d.entries() {
                    let ast::Expression::Literal(l) = entry.key()? else {
                        return None;
                    };
                    let ast::LiteralKind::String(key) = l.kind() else {
                        return None;
                    };
                    if supplied
                        .insert(key.value()?.to_string(), entry.value()?)
                        .is_some()
                    {
                        return None;
                    }
                }
            }
            ast::Argument::Keyword(a) => {
                let n = a.name()?;
                let key = if n.syntax().text_range() == range {
                    keyword = true;
                    suggested.to_owned()
                } else {
                    n.name()?.text().to_string()
                };
                if supplied.insert(key, a.expr()?).is_some() {
                    return None;
                }
            }
        }
    }
    let old_ty = sema.type_of_expr(file, &callee)?;
    let (replacement, ty) = if keyword {
        if module.is_some() {
            return None;
        }
        (suggested.to_owned(), old_ty.clone())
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
        let origin = if let Some(label) = module {
            Some((
                db.load_file(label, file.dialect(db), file.id(db)).ok()??,
                label.to_owned(),
            ))
        } else if let ScopeDef::LoadItem(item) = original {
            let load = item.load_stmt(db)?;
            Some((
                sema.resolve_load_stmt(file, &load)?,
                ast::String::cast(load.module()?.name()?)?
                    .value()?
                    .into_string(),
            ))
        } else {
            None
        };
        let mut matches = scope.names().filter(|(local, candidate)| match candidate {
            ScopeDef::LoadItem(item) if item.name(db).as_str() == suggested => {
                origin.as_ref().is_some_and(|(source, _)| {
                    item.load_stmt(db)
                        .and_then(|load| sema.resolve_load_stmt(file, &load))
                        == Some(*source)
                })
            }
            ScopeDef::Callable(_)
                if origin.is_none() && matches!(original, ScopeDef::Callable(_)) =>
            {
                local.as_str() == suggested
                    && candidate
                        .syntax_node_ptr(db)
                        .is_some_and(|p| p.file == file)
            }
            _ => false,
        });
        let (local, ty) = if let Some((local, candidate)) = matches.next() {
            if matches.next().is_some()
                || scope.resolve_name(&local).as_slice() != std::slice::from_ref(&candidate)
            {
                return None;
            }
            (local.as_str().to_owned(), candidate.ty(db))
        } else {
            let (source, label) = origin?;
            if source == file
                || suggested.starts_with('_')
                || scope.names().any(|(n, _)| n.as_str() == suggested)
                || root
                    .descendants()
                    .any(|n| ast::Name::can_cast(n.kind()) && n.text() == suggested)
            {
                return None;
            }
            let exports = sema.scope_for_module(source);
            let (_, candidate) = exports
                .exports()
                .find(|(name, _)| name.as_str() == suggested)?;
            import = Some(label);
            (suggested.to_owned(), candidate.ty(db))
        };
        if !ty.is_callable() || ty.doc(db).is_some_and(|doc| doc.contains("Deprecated:")) {
            return None;
        }
        (local, ty)
    };
    if file
        .contents(db)
        .get(std::ops::Range::<usize>::from(range))?
        == replacement
        && import.is_none()
    {
        return None;
    }
    if !positional.is_empty()
        && !(old_ty.is_user_defined_function() && ty.is_user_defined_function())
    {
        return None;
    }
    let mut positional = positional.into_iter().peekable();
    let mut old = old_ty.params(db).into_iter();
    for (param, expected) in ty.params(db) {
        if positional.peek().is_some() {
            if param.is_args_list(db)
                || param.is_kwargs_dict(db)
                || param.name(db)? != old.next()?.0.name(db)?
                || !sema
                    .type_of_expr(file, &positional.next()?)?
                    .is_assignable_to(db, &expected)
            {
                return None;
            }
            continue;
        }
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
    (positional.next().is_none() && supplied.is_empty()).then_some((replacement, import))
}
