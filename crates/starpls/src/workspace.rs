use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::{self};
use starpls_syntax::parse_module;
use starpls_syntax::SyntaxNode;
use walkdir::WalkDir;

pub(crate) type Entries = BTreeMap<PathBuf, Arc<Summary>>;

#[derive(Clone)]
pub(crate) struct Workspace {
    pub root: PathBuf,
    pub files: Entries,
    pub ready: bool,
    pub exports: BTreeMap<String, std::collections::BTreeSet<String>>,
}

impl Workspace {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            files: Default::default(),
            ready: false,
            exports: Default::default(),
        }
    }
    pub fn remove(&mut self, path: &Path, analysis: &mut starpls_ide::Analysis) {
        if let Some(entry) = self.files.remove(path) {
            self.remove_exports(&entry);
            analysis.update_targets(&entry.targets, &[]);
        }
    }

    pub fn update(
        &mut self,
        path: PathBuf,
        entry: Arc<Summary>,
        analysis: &mut starpls_ide::Analysis,
    ) {
        let old = self.files.insert(path, entry.clone());
        if let Some(old) = &old {
            self.remove_exports(old);
        }
        for name in &entry.exports {
            self.exports
                .entry(name.clone())
                .or_default()
                .insert(entry.label.clone());
        }
        let previous = old.as_ref().map_or(&[][..], |s| s.targets.as_slice());
        if previous != entry.targets {
            analysis.update_targets(previous, &entry.targets);
        }
    }
    fn remove_exports(&mut self, old: &Summary) {
        for name in &old.exports {
            if let Some(labels) = self.exports.get_mut(name) {
                labels.remove(&old.label);
                if labels.is_empty() {
                    self.exports.remove(name);
                }
            }
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Summary {
    pub targets: Vec<String>,
    pub exports: Vec<String>,
    pub label: String,
}

pub(crate) fn scan(root: &Path) -> Entries {
    let ignored = std::fs::read_to_string(root.join(".bazelignore")).unwrap_or_default();
    let mut files = Entries::new();
    for entry in WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 || !e.file_type().is_dir() {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            !name.starts_with('.')
                && !matches!(&*name, "node_modules" | "target")
                && !e.path().join("MODULE.bazel").exists()
                && !ignored.lines().any(|line| {
                    !line.is_empty() && !line.starts_with('#') && root.join(line.trim()) == e.path()
                })
        })
        .flatten()
    {
        let path = entry.path();
        if !entry.file_type().is_file() || !is_source(path) {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Some(summary) = summarize(root, path, &text) {
                files.insert(path.to_owned(), summary);
            }
        }
    }
    files
}

pub(crate) fn is_build(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("BUILD" | "BUILD.bazel")
    )
}

pub(crate) fn is_source(path: &Path) -> bool {
    is_build(path) || path.extension().is_some_and(|ext| ext == "bzl")
}

pub(crate) fn package(root: &Path, path: &Path) -> Option<PathBuf> {
    path.parent()?
        .ancestors()
        .take_while(|dir| dir.starts_with(root))
        .find(|dir| {
            *dir == root || dir.join("BUILD.bazel").is_file() || dir.join("BUILD").is_file()
        })
        .map(Path::to_owned)
}

pub(crate) fn target(node: SyntaxNode) -> Option<ast::String> {
    let call = ast::CallExpr::cast(node)?;
    call.arguments()?.arguments().find_map(|arg| {
        let ast::Argument::Keyword(arg) = arg else {
            return None;
        };
        if arg.name()?.name()?.text() != "name" {
            return None;
        }
        let ast::Expression::Literal(lit) = arg.expr()? else {
            return None;
        };
        let ast::LiteralKind::String(s) = lit.kind() else {
            return None;
        };
        Some(s)
    })
}

pub(crate) fn binding(node: SyntaxNode) -> Option<SyntaxNode> {
    if let Some(def) = ast::DefStmt::cast(node.clone()) {
        return Some(def.name()?.syntax().clone());
    }
    let ast::Expression::Name(name) = ast::AssignStmt::cast(node)?.lhs()? else {
        return None;
    };
    Some(name.syntax().clone())
}

pub(crate) fn summarize(root: &Path, path: &Path, text: &str) -> Option<Arc<Summary>> {
    if root.as_os_str().is_empty() || !is_source(path) || !path.starts_with(root) {
        return None;
    }
    let build = is_build(path);
    let dir = if build {
        path.parent()?.to_owned()
    } else {
        package(root, path)?
    };
    let pkg = dir.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
    let file = path.strip_prefix(&dir).ok()?.to_str()?.replace('\\', "/");
    let mut info = Summary {
        label: format!("//{pkg}:{file}"),
        ..Default::default()
    };
    for node in parse_module(text, &mut |_| {}).syntax().children() {
        if build {
            if let Some(name) = target(node).and_then(|s| s.value()) {
                info.targets.push(format!("//{pkg}:{name}"));
            }
        } else if let Some(name) = binding(node) {
            let name = name.text().to_string();
            if !name.starts_with('_') {
                info.exports.push(name);
            }
        }
    }
    Some(Arc::new(info))
}
