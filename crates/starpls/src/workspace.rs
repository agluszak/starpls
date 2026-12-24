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
    pub registry: Arc<crate::modules::Registry>,
    pub root: PathBuf,
    pub files: Entries,
    pub ready: bool,
    pub docs: Arc<BTreeMap<String, Arc<str>>>,
    pub aliases: Arc<BTreeSet<String>>,
    pub disk_loads: BTreeMap<PathBuf, Vec<String>>,
    pub exclusions: Arc<Exclusions>,
    pub rules: Arc<BTreeMap<String, BTreeMap<String, String>>>,
    pub exports: BTreeMap<String, std::collections::BTreeSet<String>>,
}

impl Workspace {
    pub fn new(root: PathBuf) -> Self {
        Self {
            registry: Default::default(),
            root,
            files: Default::default(),
            ready: false,
            docs: Default::default(),
            aliases: Default::default(),
            disk_loads: Default::default(),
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
                for label in self.disk_loads.get(path).unwrap_or(&file.loads) {
                    let label = self.local(label).unwrap_or(label);
                    loaders.entry(label).or_default().push((path, file));
                }
            }
            let mut seen = HashSet::new();
            while let Some(label) = pending.pop() {
                if !seen.insert(label) {
                    continue;
                }
                if label == "//tools/build_rules:prelude_bazel" || label.ends_with("/prelude_bazel")
                {
                    return None;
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

    pub fn candidates<'a>(
        &'a self,
        label: &'a str,
    ) -> impl Iterator<Item = (&'a PathBuf, &'a Arc<Summary>)> {
        let alias_start = "@".to_owned();
        self.files.iter().filter(move |(path, info)| {
            (is_build(path)
                && label
                    .split_once(':')
                    .is_some_and(|(pkg, _)| pkg == info.package()))
                || info.labels.contains(label)
                || info
                    .labels
                    .range::<String, _>(&alias_start..)
                    .take_while(|key| key.starts_with('@'))
                    .any(|key| self.local(key) == Some(label))
        })
    }

    pub fn local<'a>(&self, label: &'a str) -> Option<&'a str> {
        if label.starts_with("//") {
            return Some(label);
        }
        let i = label.find("//")?;
        (self.aliases.contains(&label[..i]) || matches!(&label[..i], "@" | "@@"))
            .then_some(&label[i..])
    }

    pub fn set_rules_docs(&mut self, rules: &starpls_bazel::Builtins) {
        for rule in &rules.global {
            if !rule.doc.is_empty() {
                Arc::make_mut(&mut self.docs)
                    .entry(rule.name.clone())
                    .or_insert_with(|| {
                        Arc::from(starpls_bazel::normalize_doc(&rule.doc, false).trim())
                    });
            }
        }
    }

    pub fn enrich(&self, info: &Summary, analysis: &mut starpls_ide::Analysis) {
        if info.targets.is_empty() {
            return;
        }
        let targets = info
            .targets
            .iter()
            .map(|t| {
                let mut t = t.clone();
                if let Some((source, remote)) = info.imports.get(&t.kind) {
                    if let Some(label) = self.local(source)
                        && let Some((pkg, file)) = label.split_once(':')
                        && let Some(def) = self
                            .files
                            .get(&self.root.join(pkg.trim_start_matches("//")).join(file))
                        && let Some(doc) = def.definitions.get(remote)
                    {
                        Arc::make_mut(&mut t).documentation = Some(doc.clone());
                    }
                } else if let Some(doc) = self.docs.get(&t.kind) {
                    Arc::make_mut(&mut t).documentation = Some(doc.clone());
                }
                t
            })
            .collect::<Vec<_>>();
        analysis.update_targets(&[], &targets);
    }

    pub fn set_rules(&mut self, rules: &starpls_bazel::Builtins) {
        self.set_rules_docs(rules);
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
        self.disk_loads.remove(path);
        if let Some(entry) = self.files.remove(path) {
            self.remove_exports(&entry);
            if is_build(path) {
                analysis.replace_targets(
                    Some(&BTreeSet::from([entry.package().to_owned()])),
                    Vec::new(),
                );
            } else {
                analysis.update_targets(&entry.targets, &[]);
            }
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
        if previous != entry.targets || old.as_ref().is_some_and(|s| s.imports != entry.imports) {
            analysis.update_targets(previous, &[]);
            self.enrich(&entry, analysis);
        }
        if old
            .as_ref()
            .is_some_and(|s| s.definitions != entry.definitions)
        {
            for caller in self.files.values().filter(|s| {
                s.loads
                    .iter()
                    .any(|label| self.local(label) == Some(entry.label.as_str()))
            }) {
                self.enrich(caller, analysis);
            }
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
    pub configs: Vec<crate::bazelrc::configs::Config>,
    pub extensions: BTreeMap<String, BTreeSet<String>>,
    pub repository_rules: BTreeSet<String>,
    pub targets: Vec<Arc<Target>>,
    pub symbols: Vec<Symbol>,
    pub loads: Vec<String>,
    pub labels: BTreeSet<String>,
    pub definitions: BTreeMap<String, Arc<str>>,
    pub imports: BTreeMap<String, (String, String)>,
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
            .filter(|s| self.label.ends_with(".bzl") && !s.name.starts_with('_'))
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

#[cfg(test)]
pub(crate) fn scan(root: &Path, ignored: &Exclusions, cancelled: impl Fn() -> bool) -> Entries {
    scan_cached(root, ignored, cancelled, &Default::default()).0
}

// Closed files have no Salsa input. Reuse summaries without retaining their
// parse trees, and include the package boundary in the cache key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    modified: std::time::SystemTime,
    length: u64,
    #[cfg(unix)]
    identity: (u64, i64, i64),
}
impl Stamp {
    fn new(m: std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            modified: m.modified().ok()?,
            length: m.len(),
            #[cfg(unix)]
            identity: (m.ino(), m.ctime(), m.ctime_nsec()),
        })
    }
}
pub(crate) type DiskCache = BTreeMap<PathBuf, (Stamp, PathBuf, Arc<Summary>)>;
pub(crate) fn scan_cached(
    root: &Path,
    ignored: &Exclusions,
    cancelled: impl Fn() -> bool,
    previous: &DiskCache,
) -> (Entries, DiskCache) {
    let mut cache = DiskCache::new();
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
        if !entry.file_type().is_file() || !(is_source(path) || crate::bazelrc::is_rc(path)) {
            continue;
        }
        let stamp = std::fs::metadata(path).ok().and_then(Stamp::new);
        let pkg = if is_build(path) || crate::bazelrc::is_rc(path) {
            path.parent().unwrap().to_owned()
        } else {
            package(root, path).unwrap_or_default()
        };
        let summary = previous
            .get(path)
            .filter(|(last, dir, _)| stamp == Some(*last) && *dir == pkg)
            .map(|(_, _, info)| info.clone())
            .or_else(|| summarize(root, path, &std::fs::read_to_string(path).ok()?));
        if let Some(summary) = summary {
            if let Some(stamp) = stamp {
                cache.insert(path.to_owned(), (stamp, pkg, summary.clone()));
            }
            files.insert(path.to_owned(), summary);
        }
    }
    (files, cache)
}

pub(crate) fn is_build(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("BUILD" | "BUILD.bazel")
    )
}

pub(crate) fn is_source(path: &Path) -> bool {
    is_build(path)
        || path.ends_with("tools/build_rules/prelude_bazel")
        || path.extension().is_some_and(|ext| ext == "bzl")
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
        return Some(format!(
            "{}//{}:{}",
            &label[..label.find("//")?],
            parsed.package(),
            parsed.target()
        ));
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
    if root.as_os_str().is_empty() || !path.starts_with(root) {
        return None;
    }
    if crate::bazelrc::is_rc(path) {
        let lines = LineIndex::new(text);
        let mut info = Summary {
            label: format!("//:{}", path.strip_prefix(root).ok()?.display()),
            ..Default::default()
        };
        let commands = crate::bazelrc::syntax::parse(text);
        info.configs = crate::bazelrc::configs::configs(&commands, &lines, text);
        for command in commands {
            if command.config().is_some_and(|name| !name.is_empty()) {
                let word = &command.words[0];
                info.symbols.push(Symbol {
                    name: word.value.clone(),
                    kind: SymbolKind::KEY,
                    range: word.range(&lines)?,
                });
            }
        }
        return Some(Arc::new(info));
    }
    if !is_source(path) {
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
    let mut default_visibility = None;
    // Record candidates only. Resolve the enclosing rule and attribute again
    // against current text before returning references or changes.
    for lit in syntax.descendants().filter_map(ast::LiteralExpr::cast) {
        if let ast::LiteralKind::String(s) = lit.kind()
            && let Some(value) = s.value()
            && (value.starts_with([':', '@'])
                || value.starts_with("//")
                || (build && !value.contains([':', ' ', '\n'])))
            && (starpls_ide::is_select_key(&lit)
                || lit
                    .syntax()
                    .ancestors()
                    .find_map(ast::KeywordArgument::cast)
                    .is_some_and(|arg| !arg.name().is_some_and(|n| n.syntax().text() == "name")))
            && let Some(key) = absolute(&value, info.package())
        {
            info.labels.insert(key);
        }
    }
    let mut implementations = BTreeMap::<String, Vec<String>>::new();
    for node in syntax.children() {
        if let Some(load) = ast::LoadStmt::cast(node.clone()) {
            if let Some(label) = module(&load, info.package()) {
                for item in load.items() {
                    let (local, remote) = match item {
                        ast::LoadItem::Direct(d) => (None, d.name()),
                        ast::LoadItem::Aliased(a) => {
                            (a.alias().map(|n| n.syntax().text().to_string()), a.name())
                        }
                    };
                    if let Some(remote) = remote.and_then(ast::String::cast).and_then(|s| s.value())
                    {
                        info.imports.insert(
                            local.unwrap_or_else(|| remote.to_string()),
                            (label.clone(), remote.into()),
                        );
                    }
                }
                info.loads.push(label);
            }
            continue;
        }
        let (name, kind, span) = if build {
            let Some(call) = ast::CallExpr::cast(node) else {
                continue;
            };
            let Some((token, mut declaration)) =
                starpls_ide::literal_target(&call, &mut default_visibility)
            else {
                continue;
            };
            let label = format!("//{pkg}:{}", declaration.label);
            declaration.label = label.clone();
            let line = lines.line_col(call.syntax().text_range().start()).line + 1;
            declaration.location = format!("{}:{line}", path.strip_prefix(root).ok()?.display());
            info.targets.push(Arc::new(declaration));
            (label, SymbolKind::OBJECT, token.syntax().text_range())
        } else {
            let Some(name) = binding(node.clone()) else {
                continue;
            };
            let (kind, doc) = if let Some(def) = ast::DefStmt::cast(node.clone()) {
                (SymbolKind::FUNCTION, def.doc().and_then(|s| s.value()))
            } else if let Some(ast::Expression::Call(call)) =
                ast::AssignStmt::cast(node.clone()).and_then(|a| a.rhs())
            {
                let kind = match call.callee()?.syntax().text().to_string().as_str() {
                    "rule" => SymbolKind::CLASS,
                    "repository_rule" => {
                        info.repository_rules.insert(name.text().to_string());
                        SymbolKind::CLASS
                    }
                    "macro" => SymbolKind::METHOD,
                    "provider" => SymbolKind::STRUCT,
                    "module_extension" => {
                        if let Some(implementation) = starpls_ide::keyword(&call, "implementation")
                        {
                            implementations
                                .entry(implementation.syntax().text().to_string())
                                .or_default()
                                .push(name.text().to_string());
                        }
                        SymbolKind::MODULE
                    }
                    _ => SymbolKind::VARIABLE,
                };
                let doc = starpls_ide::keyword(&call, "doc").and_then(|e| {
                    if let ast::Expression::Literal(l) = e
                        && let ast::LiteralKind::String(s) = l.kind()
                    {
                        s.value()
                    } else {
                        None
                    }
                });
                (kind, doc)
            } else {
                (SymbolKind::VARIABLE, None)
            };
            if let Some(doc) = doc {
                info.definitions
                    .insert(name.text().to_string(), Arc::from(doc));
            }
            (name.text().to_string(), kind, name.text_range())
        };
        if let Some(range) = crate::convert::lsp_range_from_text_range(span, lines) {
            info.symbols.push(Symbol { name, kind, range });
        }
    }
    // A repository rule can be declared after the extension using it.
    if !implementations.is_empty() {
        for def in syntax.children().filter_map(ast::DefStmt::cast) {
            let Some(names) = def
                .name()
                .and_then(|n| implementations.remove(&n.syntax().text().to_string()))
            else {
                continue;
            };
            let repos: BTreeSet<_> = def
                .syntax()
                .descendants()
                .filter_map(ast::CallExpr::cast)
                .filter_map(|call| {
                    let rule = call.callee()?.syntax().text().to_string();
                    if !info.repository_rules.contains(&rule) {
                        return None;
                    }
                    Some(starpls_ide::target_name(&call)?.value()?.into_string())
                })
                .collect();
            for name in names {
                info.extensions.insert(name, repos.clone());
            }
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
    let (index, cache) = scan_cached(&root, &exclusions, || false, &Default::default());
    assert_eq!(index.len(), 5000);
    eprintln!("full {:?}", start.elapsed());
    let start = Instant::now();
    let (warm, _) = scan_cached(&root, &exclusions, || false, &cache);
    eprintln!("cached {:?}", start.elapsed());
    assert_eq!(warm.len(), index.len());
    assert!(warm
        .iter()
        .all(|(path, file)| Arc::ptr_eq(file, &index[path])));
    for query in ["target_8", "pkg4194:t9", "missing"] {
        let start = Instant::now();
        let hits = search(&index, query, || false);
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
    cancelled: impl Fn() -> bool,
) -> Vec<(&'a Path, &'a Summary, &'a Symbol)> {
    const LIMIT: usize = 256;
    let mut buckets = [const { Vec::new() }; 3];
    'files: for (path, file) in files {
        if cancelled() {
            return vec![];
        }
        for symbol in &file.symbols {
            let name = &symbol.name;
            let Some(rank) = symbol_rank(name, query) else {
                continue;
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

pub fn symbol_rank(name: &str, query: &str) -> Option<usize> {
    let short = name.rsplit(':').next().unwrap();
    Some(
        if query.is_empty() || short.eq_ignore_ascii_case(query) || name.eq_ignore_ascii_case(query)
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
                return None;
            }
            2
        },
    )
}
