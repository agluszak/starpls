//! Registry and module graph snapshots. Only the background worker reads metadata.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::path::Path;

use line_index::LineIndex;
use lsp_types::*;
use serde_json::Value;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};
use starpls_syntax::parse_module;
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;

use crate::convert;
use crate::server::ServerSnapshot;
use crate::utils;
use crate::workspace;

#[derive(Debug, Default)]
pub struct Registry {
    pub(crate) graph_loaded: bool,
    modules: BTreeMap<String, Module>,
    extensions: BTreeMap<String, BTreeSet<String>>,
}
#[derive(Debug, Default)]
struct Module {
    versions: BTreeSet<String>,
    docs: String,
    yanked: BTreeMap<String, String>,
    resolved: BTreeSet<String>,
    dependencies: BTreeSet<String>,
}
fn valid(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
}
fn compare(a: &str, b: &str) -> std::cmp::Ordering {
    fn split(s: &str) -> (&str, Option<&str>) {
        let s = s.split_once('+').map_or(s, |(release, _)| release);
        s.split_once('-')
            .map_or((s, None), |(v, pre)| (v, Some(pre)))
    }
    let (a, ap) = split(a);
    let (b, bp) = split(b);
    fn parts(a: &str, b: &str) -> std::cmp::Ordering {
        let mut left = a.split('.');
        let mut right = b.split('.');
        loop {
            let l = left.next();
            let r = right.next();
            let (Some(x), Some(y)) = (l, r) else {
                return l.cmp(&r);
            };
            let order = match (x.parse::<u64>(), y.parse::<u64>()) {
                (Ok(i), Ok(j)) => i.cmp(&j),
                (Ok(_), Err(_)) => std::cmp::Ordering::Less,
                (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
                _ => x.cmp(y),
            };
            if !order.is_eq() {
                return order;
            }
        }
    }
    parts(a, b).then_with(|| match (ap, bp) {
        (Some(x), Some(y)) => parts(x, y),
        _ => bp.cmp(&ap),
    })
}
impl Module {
    fn latest(&self) -> Option<&String> {
        self.versions
            .iter()
            .filter(|v| !self.yanked.contains_key(*v) && !v.contains('-'))
            .max_by(|a, b| compare(a, b))
    }
    fn describe(&self, version: &str) -> String {
        let mut lines = vec![self.docs.clone()];
        if !version.is_empty() {
            lines.push(format!("Requested {version}"))
        }
        if let Some(reason) = self.yanked.get(version) {
            lines.push(format!("Yanked: {reason}"))
        }
        if !self.resolved.is_empty() {
            lines.push(format!(
                "Resolved {}",
                self.resolved.iter().cloned().collect::<Vec<_>>().join(", ")
            ))
        }
        if !self.dependencies.is_empty() {
            lines.push(format!(
                "Dependencies: {}",
                self.dependencies
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
        lines.join("\n")
    }
}
fn read(path: &Path) -> Option<Value> {
    if !path.is_file() || path.metadata().ok()?.len() > 32 * 1024 * 1024 {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}
fn cache(root: &Path, key: &str) -> Option<std::path::PathBuf> {
    let mut h = DefaultHasher::new();
    root.hash(&mut h);
    key.hash(&mut h);
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| Some(std::path::PathBuf::from(std::env::var_os("HOME")?).join(".cache")))?;
    let dir = base.join("starpls");
    fs::create_dir_all(&dir).ok()?;
    Some(dir.join(format!("{:x}.json", h.finish())))
}
fn cached(root: &Path, key: &str, value: Option<Value>) -> Option<Value> {
    let Some(path) = cache(root, key) else {
        return value;
    };
    if let Some(data) = value {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let temp = path.with_extension(format!(
            "{}.{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        if let Ok(bytes) = serde_json::to_vec(&data)
            && fs::write(&temp, bytes).is_ok()
        {
            let _ = fs::rename(temp, path);
        }
        Some(data)
    } else {
        read(&path)
    }
}
impl Registry {
    pub fn load(root: &Path) -> Self {
        let mut r = Self::default();
        if let Some(lock) = read(&root.join("MODULE.bazel.lock")) {
            for (url, hash) in lock["registryFileHashes"].as_object().into_iter().flatten() {
                if hash == "not found" {
                    continue;
                }
                if let Some((_, tail)) = url.rsplit_once("/modules/")
                    && let Some((name, v)) = tail
                        .strip_suffix("/MODULE.bazel")
                        .and_then(|s| s.split_once('/'))
                    && valid(name)
                    && valid(v)
                {
                    r.modules
                        .entry(name.into())
                        .or_default()
                        .versions
                        .insert(v.into());
                }
            }
            for (key, reason) in lock["selectedYankedVersions"]
                .as_object()
                .into_iter()
                .flatten()
            {
                if let Some((name, v)) = key.split_once('@') {
                    r.modules
                        .entry(name.into())
                        .or_default()
                        .yanked
                        .insert(v.into(), reason.as_str().unwrap_or_default().into());
                }
            }
            for (key, entries) in lock["moduleExtensions"].as_object().into_iter().flatten() {
                for (_, data) in entries.as_object().into_iter().flatten() {
                    r.extensions.entry(key.clone()).or_default().extend(
                        data["generatedRepoSpecs"]
                            .as_object()
                            .into_iter()
                            .flatten()
                            .map(|(name, _)| name.clone()),
                    );
                }
            }
        }
        let mut files = vec![root.join(".bazelrc")];
        let mut visited = BTreeSet::new();
        while let Some(file) = files.pop() {
            if !file.is_file()
                || !file.canonicalize().is_ok_and(|p| p.starts_with(root))
                || !visited.insert(file.clone())
                || visited.len() > 64
            {
                continue;
            }
            let Ok(text) = fs::read_to_string(file) else {
                continue;
            };
            for line in crate::bazelrc::syntax::parse(&text) {
                if let Some(w) = line.import() {
                    files.push(crate::bazelrc::configs::import_path(root, &w.value));
                }
                if line.config().is_some()
                    || !matches!(line.command(), "common" | "always" | "mod" | "build")
                {
                    continue;
                }
                for pair in line.words.windows(2) {
                    let word = &pair[1].value;
                    let Some(url) = word
                        .strip_prefix("--registry=")
                        .or_else(|| (pair[0].value == "--registry").then_some(word))
                    else {
                        continue;
                    };
                    let Some(reg) = url.strip_prefix("file://") else {
                        continue;
                    };
                    let dir = root
                        .join(reg.replace("%workspace%", &root.to_string_lossy()))
                        .join("modules");
                    let data = fs::read_dir(dir).ok().map(|dirs| {
                        Value::Object(
                            dirs.flatten()
                                .filter_map(|d| {
                                    let name = d.file_name().to_str()?.to_owned();
                                    if !valid(&name) {
                                        return None;
                                    }
                                    Some((name, read(&d.path().join("metadata.json"))?))
                                })
                                .collect(),
                        )
                    });
                    if let Some(data) = cached(root, url, data) {
                        for (name, meta) in data.as_object().into_iter().flatten() {
                            r.metadata(name, meta);
                        }
                    }
                }
            }
        }
        r
    }
    fn metadata(&mut self, name: &str, meta: &Value) {
        if !valid(name) {
            return;
        }
        let m = self.modules.entry(name.into()).or_default();
        m.docs = meta["homepage"].as_str().unwrap_or_default().to_owned();
        m.versions.extend(
            meta["versions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|v| valid(v))
                .map(str::to_owned),
        );
        for (v, reason) in meta["yanked_versions"].as_object().into_iter().flatten() {
            m.yanked
                .insert(v.clone(), reason.as_str().unwrap_or_default().into());
        }
    }

    // Only contact an explicitly trusted registry. A checked-in rc file cannot
    // redirect the editor to another host or send it private dependency names.
    pub fn remote(&mut self, root: &Path, base: &str, token: &std::sync::Weak<()>) {
        let Ok(url) = url::Url::parse(base) else {
            return;
        };
        if url.scheme() != "https"
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return;
        }
        let Ok(text) = fs::read_to_string(root.join("MODULE.bazel")) else {
            return;
        };
        let module = parse_module(&text, &mut |_| {}).syntax();
        let start = std::time::Instant::now();
        for call in module.children().filter_map(ast::CallExpr::cast) {
            if token.strong_count() == 0 {
                return;
            }
            if !call
                .callee()
                .is_some_and(|c| c.syntax().text() == "bazel_dep")
            {
                continue;
            }
            let Some(name) = kw(&call, "name").filter(|n| valid(n)) else {
                continue;
            };
            let key = format!(
                "{}/modules/{name}/metadata.json",
                base.trim_end_matches('/')
            );
            let fresh = cache(root, &key)
                .and_then(|path| path.metadata().ok()?.modified().ok()?.elapsed().ok())
                .is_some_and(|age| age.as_secs() < 3600);
            let data = if fresh || start.elapsed().as_secs() >= 10 {
                None
            } else {
                std::process::Command::new("curl")
                    .args([
                        "-q",
                        "--fail",
                        "--silent",
                        "--proto",
                        "=https",
                        "--max-time",
                        "3",
                        "--max-filesize",
                        "1048576",
                        "--",
                        &key,
                    ])
                    .stdin(std::process::Stdio::null())
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .and_then(|out| serde_json::from_slice::<Value>(&out.stdout).ok())
                    .filter(|v| v["versions"].is_array())
            };
            if let Some(meta) = cached(root, &key, data) {
                self.metadata(&name, &meta)
            }
        }
    }

    pub fn graph(&mut self, node: &Value) {
        let name = node["name"].as_str().unwrap_or_default();
        let children = node["dependencies"].as_array().into_iter().flatten().chain(
            node["indirectDependencies"]
                .as_array()
                .into_iter()
                .flatten(),
        );
        if let Some(v) = node["version"].as_str().filter(|v| valid(v))
            && valid(name)
        {
            let m = self.modules.entry(name.into()).or_default();
            m.resolved.insert(v.into());
            m.versions.insert(v.into());
            m.dependencies.extend(
                children
                    .clone()
                    .filter_map(|d| d["key"].as_str().map(str::to_owned)),
            );
        }
        for ext in node["extensionUsages"].as_array().into_iter().flatten() {
            if let Some(key) = ext["key"].as_str() {
                for field in ["used_repos", "unused_repos"] {
                    self.extensions.entry(key.into()).or_default().extend(
                        ext[field]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .map(str::to_owned),
                    );
                }
            }
        }
        for child in children {
            self.graph(child)
        }
    }
}
pub fn is_module(p: &Path) -> bool {
    p.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s == "MODULE.bazel" || s.ends_with(".MODULE.bazel"))
}
fn string(e: ast::Expression) -> Option<String> {
    let ast::Expression::Literal(l) = e else {
        return None;
    };
    let ast::LiteralKind::String(s) = l.kind() else {
        return None;
    };
    Some(s.value()?.into())
}
fn kw(c: &ast::CallExpr, key: &str) -> Option<String> {
    string(starpls_ide::keyword(c, key)?)
}
fn same_extension(canonical: &str, label: &str) -> bool {
    let Some((repo, file)) = canonical.split_once("//") else {
        return false;
    };
    let Some((other, path)) = label.split_once("//") else {
        return false;
    };
    file == path
        && (repo == other
            || repo.trim_start_matches('@').trim_end_matches('+') == other.trim_start_matches('@'))
}
pub struct Suggestions {
    pub items: Vec<CompletionItem>,
    pub hover: Option<Hover>,
    pub upgrade: Option<(String, TextEdit)>,
}
pub fn suggestions(
    s: &ServerSnapshot,
    path: &std::path::PathBuf,
    position: Position,
) -> Option<Suggestions> {
    if !is_module(path) {
        return None;
    }
    let docs = s.document_manager.read();
    let contents = docs.get(docs.lookup_by_path_buf(path)?)?.contents.clone();
    drop(docs);
    let text = &contents;
    let index = LineIndex::new(text);
    let pos = TextSize::try_from(utils::text_offset(&index, position).ok()?).ok()?;
    let root = parse_module(text, &mut |_| {}).syntax();
    let token = root.token_at_offset(pos).find_map(ast::String::cast)?;
    let (value, offset) = token.value_and_offset()?;
    let start = token.syntax().text_range().start() + TextSize::from(offset);
    let span = TextRange::at(start, TextSize::of(&*value));
    if text.get(std::ops::Range::<usize>::from(span))? != value.as_ref() {
        return None;
    }
    let range = convert::lsp_range_from_text_range(span, &index)?;
    let arg = token
        .syntax()
        .parent_ancestors()
        .find_map(ast::Argument::cast)?;
    let call = arg.syntax().ancestors().find_map(ast::CallExpr::cast)?;
    let registry = &s.workspace.registry;
    let mut result = Suggestions {
        items: vec![],
        hover: None,
        upgrade: None,
    };
    let mut offered = BTreeSet::new();
    let mut add = |name: &str, details: String, yanked: bool| {
        if !offered.insert(name.to_owned()) {
            return;
        }
        result.items.push(CompletionItem {
            label: name.into(),
            kind: Some(CompletionItemKind::MODULE),
            documentation: Some(Documentation::String(details)),
            tags: yanked.then(|| vec![CompletionItemTag::DEPRECATED]),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(range, name.into()))),
            ..Default::default()
        });
    };
    match call.callee()?.syntax().text().to_string().as_str() {
        "bazel_dep"
        | "single_version_override"
        | "multiple_version_override"
        | "archive_override"
        | "git_override"
        | "local_path_override" => {
            let ast::Argument::Keyword(a) = arg else {
                return None;
            };
            let key = a.name()?.name()?;
            let name = kw(&call, "name").or_else(|| kw(&call, "module_name"))?;
            let v = kw(&call, "version").unwrap_or_default();
            let m = registry.modules.get(&name);
            match key.text() {
                "name" | "module_name" => {
                    for (n, info) in &registry.modules {
                        add(n, info.describe(""), false)
                    }
                }
                "version" | "versions" => {
                    let m = m?;
                    let mut versions: Vec<_> = m.versions.iter().collect();
                    versions.sort_by(|a, b| compare(b, a));
                    for version in versions {
                        add(version, m.describe(version), m.yanked.contains_key(version))
                    }
                    if key.text() == "version"
                        && let Some(latest) = m.latest()
                        && compare(latest, &v).is_gt()
                    {
                        result.upgrade = Some((
                            format!("Upgrade {name} to {latest}"),
                            TextEdit::new(range, latest.clone()),
                        ));
                    }
                }
                _ => return None,
            }
            if let Some(m) = m {
                result.hover = Some(Hover {
                    contents: HoverContents::Markup(MarkupContent {
                        kind: MarkupKind::PlainText,
                        value: format!("{name}\n{}", m.describe(&v)),
                    }),
                    range: Some(range),
                })
            }
        }
        function @ ("use_extension" | "use_repo_rule") => {
            if call.arguments()?.arguments().nth(1)?.syntax() != arg.syntax() {
                return None;
            }
            let ast::Argument::Simple(first) = call.arguments()?.arguments().next()? else {
                return None;
            };
            let label = workspace::absolute(&string(first.expr()?)?, "//")?;
            if let Some(file) = s
                .workspace
                .files
                .values()
                .find(|f| Some(f.label.as_str()) == s.workspace.local(&label))
            {
                for sym in &file.symbols {
                    if (function == "use_extension" && sym.kind == SymbolKind::MODULE)
                        || (function == "use_repo_rule"
                            && file.repository_rules.contains(&sym.name))
                    {
                        add(&sym.name, label.clone(), false)
                    }
                }
            }
            if function == "use_repo_rule" {
                return Some(result);
            }
            for key in registry.extensions.keys() {
                if let Some((file, name)) = key.split_once('%')
                    && same_extension(file, &label)
                {
                    add(name, file.into(), false)
                }
            }
        }
        "use_repo" => {
            let ast::Argument::Simple(proxy) = call.arguments()?.arguments().next()? else {
                return None;
            };
            let handle = proxy.expr()?.syntax().text().to_string();
            let assign = root
                .children()
                .filter_map(ast::AssignStmt::cast)
                .find(|a| {
                    a.lhs()
                        .is_some_and(|n| n.syntax().text() == handle.as_str())
                })?;
            let ast::Expression::Call(ext) = assign.rhs()? else {
                return None;
            };
            if ext.callee()?.syntax().text() != "use_extension" {
                return None;
            }
            let ast::Argument::Simple(second) = ext.arguments()?.arguments().nth(1)? else {
                return None;
            };
            let name = string(second.expr()?)?;
            let ast::Argument::Simple(first) = ext.arguments()?.arguments().next()? else {
                return None;
            };
            let label = workspace::absolute(&string(first.expr()?)?, "//")?;
            let mut resolved = false;
            for (key, repos) in &registry.extensions {
                if let Some((file, ext_name)) = key.rsplit_once('%')
                    && ext_name == name
                    && same_extension(file, &label)
                {
                    resolved = true;
                    for repo in repos {
                        add(repo, key.clone(), false)
                    }
                }
            }
            // The graph can be cold or unavailable offline. Include literal
            // calls to locally declared repository rules in unsaved buffers.
            if !resolved
                && let Some(local) = s.workspace.local(&label)
                && let Some(file) = s.workspace.files.values().find(|f| f.label == local)
                && let Some(repos) = file.extensions.get(&name)
            {
                for repo in repos {
                    add(repo, format!("{label}%{name}"), false)
                }
            }
        }
        _ => return None,
    }
    Some(result)
}

pub fn dependency(s: &ServerSnapshot, label: &str) -> Option<CodeActionOrCommand> {
    let repo = label.strip_prefix('@')?.split_once("//")?.0;
    if !valid(repo) || s.workspace.local(label).is_some() {
        return None;
    }
    let m = s.workspace.registry.modules.get(repo)?;
    let version = m.latest()?;
    let path = s.workspace.root.join("MODULE.bazel");
    let text = crate::actions::source(s, &path).ok()?;
    let mut valid = true;
    let root = parse_module(&text, &mut |_| valid = false).syntax();
    if !valid {
        return None;
    }
    for call in root.descendants().filter_map(ast::CallExpr::cast) {
        match call.callee()?.syntax().text().to_string().as_str() {
            "module" | "bazel_dep"
                if ["name", "repo_name"]
                    .iter()
                    .any(|key| kw(&call, key).as_deref() == Some(repo)) =>
            {
                return None
            }
            "use_repo" | "include" => return None,
            _ => {}
        }
    }
    let range = convert::lsp_range_from_text_range(
        TextRange::empty(TextSize::of(&text)),
        &LineIndex::new(&text),
    )?;
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let edit = TextEdit::new(
        range,
        format!("{nl}bazel_dep(name = \"{repo}\", version = \"{version}\"){nl}"),
    );
    Some(
        CodeAction {
            title: format!("Add bazel_dep for {repo} {version}"),
            kind: Some(CodeActionKind::QUICKFIX),
            edit: Some(WorkspaceEdit {
                changes: Some(std::collections::HashMap::from([(
                    convert::uri_from_path(path).ok()?,
                    vec![edit],
                )])),
                ..Default::default()
            }),
            ..Default::default()
        }
        .into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn graph_and_offline_registry() {
        let root = std::env::temp_dir().join(format!("starpls-modules-{}", std::process::id()));
        let registry = root.join("registry");
        let dir = registry.join("modules/demo");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            root.join(".bazelrc"),
            format!("common --registry=file://{}\n", registry.display()),
        )
        .unwrap();
        fs::write(
            dir.join("metadata.json"),
            r#"{"versions":["1.2","1.10","2.0","3.0-pre"],"yanked_versions":{"2.0":"broken"}}"#,
        )
        .unwrap();
        let db = Registry::load(&root);
        assert_eq!(db.modules["demo"].latest().unwrap(), "1.10");
        fs::remove_dir_all(&registry).unwrap();
        let mut offline = Registry::load(&root);
        offline.graph(&serde_json::json!({"dependencies":[{"name":"demo","version":"1.10","dependencies":[{"key":"dep@2.0"}]}]}));
        let description = offline.modules["demo"].describe("2.0");
        for expected in ["Yanked: broken", "Resolved 1.10", "dep@2.0"] {
            assert!(description.contains(expected), "{description}")
        }
        fs::remove_dir_all(root).unwrap();
    }
}
