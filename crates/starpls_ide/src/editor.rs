use starpls_common::Db as _;
use starpls_common::FileId;
use starpls_hir::DisplayWithDb;
use starpls_hir::Semantics;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::{self};
use starpls_syntax::TextRange;

use crate::AnalysisSnapshot;
use crate::Cancellable;

pub struct Hint {
    pub range: TextRange,
    pub parameter: bool,
    pub label: String,
}

impl AnalysisSnapshot {
    pub fn hints(&self, id: FileId, visible: TextRange) -> Cancellable<Vec<Hint>> {
        self.query(|db| {
            let mut hints = vec![];
            let Some(file) = db.get_file(id) else {
                return hints;
            };
            let sema = Semantics::new(db);
            let root = sema.parse(file).syntax(db);
            for node in root
                .descendants()
                .filter(|n| n.text_range().intersect(visible).is_some())
            {
                if let Some(assign) = ast::AssignStmt::cast(node.clone())
                    && let Some(ast::Expression::Name(name)) =
                        node.children().find_map(ast::Expression::cast)
                    && let Some(rhs) = assign.rhs()
                    && let Some(ty) = sema.type_of_expr(file, &rhs)
                    && !ty.is_unknown()
                    && !ty.is_callable()
                {
                    let label = format!(": {}", ty.display(db));
                    if label.len() < 80 && !label.contains('\n') {
                        hints.push(Hint {
                            range: name.syntax().text_range(),
                            parameter: false,
                            label,
                        });
                    }
                }
                if let Some(call) = ast::CallExpr::cast(node)
                    && let Some(args) = call.arguments()
                    && let Some(func) = sema.resolve_call_expr(file, &call)
                {
                    for (arg, (param, _)) in args.arguments().zip(func.params(db)) {
                        let ast::Argument::Simple(arg) = arg else {
                            break;
                        };
                        if param.is_args_list(db) || param.is_kwargs_dict(db) {
                            break;
                        }
                        let Some(name) = param.name(db) else { continue };
                        if name.is_missing()
                            || name.as_str().is_empty()
                            || arg.syntax().text() == name.as_str()
                        {
                            continue;
                        }
                        hints.push(Hint {
                            range: arg.syntax().text_range(),
                            parameter: true,
                            label: format!("{}:", name.as_str()),
                        });
                    }
                }
            }
            hints
        })
    }

    pub fn highlights(&self, id: FileId) -> Cancellable<Vec<(TextRange, &'static str)>> {
        self.query(|db| {
            let Some(file) = db.get_file(id) else {
                return vec![];
            };
            let sema = Semantics::new(db);
            sema.parse(file)
                .syntax(db)
                .descendants()
                .filter_map(|node| {
                    let parent = node.parent()?;
                    let kind = if let Some(name) = ast::NameRef::cast(node.clone()) {
                        let ty = sema.type_of_expr(file, &ast::Expression::Name(name))?;
                        if ty.is_callable() {
                            "function"
                        } else if ty.is_unknown() {
                            return None;
                        } else {
                            "variable"
                        }
                    } else if ast::Name::can_cast(node.kind()) {
                        if ast::DefStmt::can_cast(parent.kind()) {
                            "function"
                        } else if ast::DotExpr::can_cast(parent.kind()) {
                            "property"
                        } else if ast::KeywordArgument::can_cast(parent.kind())
                            || ast::Parameter::can_cast(parent.kind())
                        {
                            "parameter"
                        } else {
                            return None;
                        }
                    } else {
                        return None;
                    };
                    Some((node.text_range(), kind))
                })
                .collect()
        })
    }
}
