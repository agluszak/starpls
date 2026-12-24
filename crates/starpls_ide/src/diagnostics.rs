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
