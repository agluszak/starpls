use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use line_index::LineIndex;
use lsp_types::SymbolKind;
use starpls_bazel::client::Target;
use starpls_bazel::label::RepoKind;
use starpls_bazel::Label;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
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
    pub exclusions: Arc<Exclusions>,
    pub rules: Arc<BTreeMap<String, BTreeMap<String, String>>>,
    pub exports: BTreeMap<String, std::collections::BTreeSet<String>>,
}

impl Workspace {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            files: Default::default(),
            ready: false,
            exclusions: Default::default(),
            rules: Default::default(),
            exports: Default::default(),
        }
    }
    /// Scope the query by following the literal local loads already collected
    /// for rename. If a changed file has no known callers, query the workspace.
    pub fn affected_packages(&self, paths: &[PathBuf]) -> Option<BTreeSet<String>> {
        if !self.ready {
            return None;
        }
        let mut packages = BTreeSet::new();
        let mut pending = Vec::new();
        for path in paths {
            let file = self.files.get(path)?;
            if is_build(path) {
                packages.insert(file.package().to_owned());
            } else if path.extension().is_some_and(|ext| ext == "bzl") {
                pending.push(file.label.as_str());
            } else {
                return None;
            }
        }
        if !pending.is_empty() {
            let mut loaders = HashMap::<&str, Vec<(&Path, &Summary)>>::new();
            for (path, file) in &self.files {
                for label in &file.loads {
                    loaders.entry(label).or_default().push((path, file));
                }
            }
            let mut seen = HashSet::new();
            while let Some(label) = pending.pop() {
                if !seen.insert(label) {
                    continue;
                }
                for &(path, file) in loaders.get(label)? {
                    if is_build(path) {
                        packages.insert(file.package().to_owned());
                    } else {
                        pending.push(&file.label);
                    }
                }
            }
        }
        (!packages.is_empty()
            && packages
                .iter()
                .all(|pkg| !pkg.contains(['\'', '"', '\\']) && !pkg.ends_with("/...")))
        .then_some(packages)
    }

    pub fn set_rules(&mut self, rules: &starpls_bazel::Builtins) {
        self.rules = Arc::new(
            rules
                .global
                .iter()
                .filter_map(|rule| {
                    let params = &rule.callable.as_ref()?.param;
                    Some((
                        rule.name.clone(),
                        params
                            .iter()
                            .map(|p| (p.name.clone(), p.r#type.clone()))
                            .collect(),
                    ))
                })
                .collect(),
        );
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
        for name in entry.exports() {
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
        for name in old.exports() {
            if let Some(labels) = self.exports.get_mut(name) {
                labels.remove(&old.label);
                if labels.is_empty() {
                    self.exports.remove(name);
                }
            }
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    pub targets: Vec<Arc<Target>>,
    pub symbols: Vec<Symbol>,
    pub loads: Vec<String>,
    pub label: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    pub range: lsp_types::Range,
}

impl Summary {
    pub fn package(&self) -> &str {
        self.label.split_once(':').unwrap().0
    }

    fn exports(&self) -> impl Iterator<Item = &String> {
        self.symbols
            .iter()
            .filter(|s| self.targets.is_empty() && !s.name.starts_with('_'))
            .map(|s| &s.name)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Exclusions {
    prefixes: Vec<PathBuf>,
    patterns: Vec<glob::Pattern>,
}

impl Exclusions {
    pub fn read(root: &Path) -> Self {
        // Bazel 9 treats .bazelignore entries as literal path fragments.
        // Wildcards belong in REPO.bazel's ignore_directories().
        let text = std::fs::read_to_string(root.join(".bazelignore")).unwrap_or_default();
        let prefixes = text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'))
            .map(PathBuf::from)
            .collect();
        let repo = std::fs::read_to_string(root.join("REPO.bazel")).unwrap_or_default();
        let mut patterns = Vec::new();
        for call in parse_module(&repo, &mut |_| {})
            .syntax()
            .children()
            .filter_map(ast::CallExpr::cast)
        {
            if !call
                .callee()
                .is_some_and(|c| c.syntax().text() == "ignore_directories")
            {
                continue;
            }
            let Some(args) = call.arguments() else {
                continue;
            };
            for arg in args.arguments() {
                let Some(ast::Expression::List(list)) = (match arg {
                    ast::Argument::Simple(a) => a.expr(),
                    ast::Argument::Keyword(a) => a.expr(),
                    _ => None,
                }) else {
                    continue;
                };
                for item in list.elements() {
                    let ast::Expression::Literal(lit) = item else {
                        continue;
                    };
                    if let ast::LiteralKind::String(s) = lit.kind()
                        && let Some(value) = s.value()
                        && let Ok(pattern) = glob::Pattern::new(&value)
                    {
                        patterns.push(pattern);
                    }
                }
            }
        }
        Self { prefixes, patterns }
    }

    fn excludes(&self, dir: &Path) -> bool {
        matches!(
            dir.file_name().and_then(|n| n.to_str()),
            Some(".git" | ".hg" | "node_modules" | "target")
        ) || self.prefixes.iter().any(|prefix| dir.starts_with(prefix))
            || self.patterns.iter().any(|p| {
                p.matches_path_with(
                    dir,
                    glob::MatchOptions {
                        require_literal_separator: true,
                        ..glob::MatchOptions::new()
                    },
                )
            })
    }

    pub fn allows(&self, root: &Path, path: &Path) -> bool {
        path.strip_prefix(root).is_ok_and(|rel| {
            rel.ancestors().skip(1).all(|dir| {
                dir.as_os_str().is_empty()
                    || (!self.excludes(dir) && !root.join(dir).join("MODULE.bazel").is_file())
            })
        })
    }
}

pub(crate) fn scan(root: &Path, ignored: &Exclusions, cancelled: impl Fn() -> bool) -> Entries {
    let mut files = Entries::new();
    let mut walker = WalkDir::new(root).into_iter();
    while !cancelled() {
        let Some(entry) = walker.next() else { break };
        let Ok(entry) = entry else { continue };
        if entry.depth() > 0 && entry.file_type().is_dir() {
            if ignored.excludes(entry.path().strip_prefix(root).unwrap())
                || entry.path().join("MODULE.bazel").is_file()
            {
                walker.skip_current_dir();
            }
            continue;
        }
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

pub(crate) fn absolute(label: &str, package: &str) -> Option<String> {
    let parsed = Label::parse(label).ok()?;
    if parsed.kind() != RepoKind::Current {
        return None;
    }
    Some(format!(
        "{}:{}",
        if parsed.is_relative() {
            package.to_owned()
        } else {
            format!("//{}", parsed.package())
        },
        parsed.target()
    ))
}

pub(crate) fn module(load: &ast::LoadStmt, package: &str) -> Option<String> {
    absolute(
        &ast::String::cast(load.module()?.name()?)?.value()?,
        package,
    )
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
    summarize_parsed(
        root,
        path,
        parse_module(text, &mut |_| {}).syntax(),
        &LineIndex::new(text),
    )
}

pub(crate) fn summarize_parsed(
    root: &Path,
    path: &Path,
    syntax: SyntaxNode,
    lines: &LineIndex,
) -> Option<Arc<Summary>> {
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
    for node in syntax.children() {
        if let Some(load) = ast::LoadStmt::cast(node.clone()) {
            if let Some(label) = module(&load, info.package()) {
                info.loads.push(label);
            }
            continue;
        }
        let (name, kind, span) = if build {
            let Some(call) = ast::CallExpr::cast(node) else {
                continue;
            };
            let Some(token) = starpls_ide::target_name(&call) else {
                continue;
            };
            let Some(name) = token.value() else { continue };
            let label = format!("//{pkg}:{name}");
            let line = lines.line_col(call.syntax().text_range().start()).line + 1;
            let mut declaration = Target {
                label: label.clone(),
                kind: call.callee().map_or_else(
                    || "target".into(),
                    |callee| callee.syntax().text().to_string(),
                ),
                location: format!("{}:{line}", path.strip_prefix(root).ok()?.display()),
                ..Target::default()
            };
            for arg in call.arguments()?.arguments() {
                let ast::Argument::Keyword(arg) = arg else {
                    continue;
                };
                let Some(key) = arg.name().and_then(|n| n.name()) else {
                    continue;
                };
                match key.text() {
                    "visibility" => {
                        declaration.visibility =
                            arg.expr().map(|expr| expr.syntax().text().to_string())
                    }
                    "deprecation" => {
                        if let Some(ast::Expression::Literal(lit)) = arg.expr()
                            && let ast::LiteralKind::String(value) = lit.kind()
                        {
                            declaration.deprecation =
                                value.value().filter(|s| !s.is_empty()).map(String::from);
                        }
                    }
                    _ => {}
                }
            }
            info.targets.push(Arc::new(declaration));
            (label, SymbolKind::OBJECT, token.syntax().text_range())
        } else {
            let kind = if ast::DefStmt::can_cast(node.kind()) {
                SymbolKind::FUNCTION
            } else {
                SymbolKind::VARIABLE
            };
            let Some(name) = binding(node) else { continue };
            (name.text().to_string(), kind, name.text_range())
        };
        if let Some(range) = crate::convert::lsp_range_from_text_range(span, lines) {
            info.symbols.push(Symbol { name, kind, range });
        }
    }
    Some(Arc::new(info))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_and_bazel_exclusions() {
        let root = std::env::temp_dir().join(format!("scan-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join(".bazelignore"), "vendor\n# comment\n").unwrap();
        std::fs::write(
            root.join("REPO.bazel"),
            "ignore_directories([\"**/out\", \"tmp/*/cache\"])",
        )
        .unwrap();
        for dir in ["vendor", "src/out", "tmp/a/cache", "src", "other"] {
            let path = root.join(dir);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("BUILD"), "filegroup(name='example')").unwrap();
        }
        std::fs::write(root.join("other/MODULE.bazel"), "").unwrap();
        let exclusions = Exclusions::read(&root);
        assert!(scan(&root, &exclusions, || true).is_empty());
        let index = scan(&root, &exclusions, || false);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(index.len(), 1);
        assert_eq!(
            index[&root.join("src/BUILD")].targets[0].label,
            "//src:example"
        );
    }
}

#[test]
#[ignore = "large filesystem benchmark"]
fn benchmark_scan() {
    use std::time::Instant;
    let root = std::env::temp_dir().join(format!("large-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let text = (0..10)
        .map(|id| format!("filegroup(name='target_{id}',srcs=[':other'])\n"))
        .collect::<String>();
    for i in 0..5000 {
        let path = root.join(format!("pkg{i}"));
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("BUILD.bazel"), &text).unwrap();
    }
    let exclusions = Exclusions::read(&root);
    let start = Instant::now();
    let index = scan(&root, &exclusions, || false);
    assert_eq!(index.len(), 5000);
    eprintln!("full {:?}", start.elapsed());
    for query in ["target_8", "pkg4194:t9", "missing"] {
        let start = Instant::now();
        let hits = search(&index, query);
        eprintln!(
            "search {query} {:?} ({} results)",
            start.elapsed(),
            hits.len()
        );
    }
    for _ in 0..5 {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let task = scope.spawn(|| {
                scan(&root, &exclusions, || {
                    cancel.load(std::sync::atomic::Ordering::Relaxed)
                })
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            let start = Instant::now();
            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            let partial = task.join().unwrap();
            eprintln!("cancel {:?} at {}", start.elapsed(), partial.len());
        });
    }
    std::fs::remove_dir_all(&root).unwrap();
}

/// Rank exact and prefix matches before subsequences, including unqualified target names.
pub(crate) fn search<'a>(
    files: &'a Entries,
    query: &str,
) -> Vec<(&'a Path, &'a Summary, &'a Symbol)> {
    const LIMIT: usize = 256;
    let mut buckets = [const { Vec::new() }; 3];
    'files: for (path, file) in files {
        for symbol in &file.symbols {
            let name = &symbol.name;
            let short = name.rsplit(':').next().unwrap();
            let rank = if query.is_empty()
                || short.eq_ignore_ascii_case(query)
                || name.eq_ignore_ascii_case(query)
            {
                0
            } else if [short, name].iter().any(|s| {
                s.get(..query.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(query))
            }) {
                1
            } else {
                let mut chars = name.chars();
                if !query
                    .chars()
                    .all(|q| chars.any(|c| c.eq_ignore_ascii_case(&q)))
                {
                    continue;
                }
                2
            };
            if buckets[rank].len() < LIMIT {
                buckets[rank].push((path.as_path(), file.as_ref(), symbol));
            }
            if buckets[0].len() == LIMIT {
                break 'files;
            }
        }
    }
    buckets.into_iter().flatten().take(LIMIT).collect()
}
