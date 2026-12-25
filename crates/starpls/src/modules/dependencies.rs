//! Literal dependencies in a root MODULE.bazel and its includes. Extension
//! bindings are file-local, while overrides apply to the entire module.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use line_index::LineIndex;
use lsp_types::Diagnostic;
use lsp_types::DiagnosticSeverity;
use lsp_types::Position;
use lsp_types::Range;
use lsp_types::TextEdit;
use starpls_common::FileId;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};
use starpls_syntax::parse_module;
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;

use super::compare;
use super::is_module;
use super::kw;
use super::string;
use super::valid;
use super::Registry;
use crate::convert;
use crate::document::DocumentSource;
use crate::server::ServerSnapshot;
use crate::workspace;

#[derive(Clone, Debug)]
pub(super) enum Package {
    Bazel(String),
    Crate(String),
}

impl Package {
    pub(super) fn name(&self) -> &str {
        match self {
            Self::Bazel(n) | Self::Crate(n) => n,
        }
    }
}

#[derive(Debug)]
struct Pin {
    package: Package,
    version: String,
    range: Range,
    single_override: bool,
    mismatch: Option<String>,
}

impl Pin {
    fn newer<'a>(&self, registry: &'a Registry) -> Option<&'a str> {
        let latest = match &self.package {
            Package::Bazel(name) => registry.modules.get(name)?.latest()?,
            Package::Crate(name) => registry.crates.get(&name.to_ascii_lowercase())?,
        };
        compare(latest, &self.version).is_gt().then_some(latest)
    }
}

#[derive(Default, Debug)]
pub(crate) struct Dependencies {
    files: BTreeMap<FileId, (i32, Vec<Pin>)>,
}

impl Dependencies {
    pub(crate) fn collect(s: &ServerSnapshot) -> Self {
        let docs = s.document_manager.read();
        let mut open = BTreeMap::new();
        for id in docs.open_files() {
            let path = docs.lookup_by_file_id(id);
            if is_module(&path)
                && let Some(doc) = docs.get(id)
                && let DocumentSource::Editor(version) = doc.source
            {
                open.insert(path, (id, version, doc.contents.clone()));
            }
        }
        drop(docs);
        let mut result = Self::default();
        if open.is_empty() {
            return result;
        }
        let root = &s.workspace.root;
        let mut pending = vec![root.join("MODULE.bazel")];
        let mut visited = BTreeSet::new();
        let mut files = Vec::new();
        while let Some(path) = pending.pop() {
            if !visited.insert(path.clone()) || visited.len() > 256 {
                continue;
            }
            let (editor, text) = if let Some((id, version, text)) = open.remove(&path) {
                (Some((id, version)), text)
            } else if let Some(text) = read_module(root, &path) {
                (None, text)
            } else {
                continue;
            };
            let mut parsed = parse(&text);
            pending.extend(parsed.includes.drain(..).map(|p| root.join(p)));
            files.push((editor, parsed));
        }
        result.resolve(files);
        // Keep unreferenced fragments and nested roots independent.
        for (id, version, text) in open.into_values() {
            result.resolve(vec![(Some((id, version)), parse(&text))]);
        }
        result
    }

    fn resolve(&mut self, files: Vec<(Option<(FileId, i32)>, Parsed)>) {
        let mut locals = BTreeSet::new();
        let mut declared = BTreeMap::new();
        let mut closed_overrides = BTreeMap::new();
        for (editor, file) in &files {
            locals.extend(file.locals.iter().cloned());
            for pin in &file.pins {
                let Package::Bazel(name) = &pin.package else {
                    continue;
                };
                if !pin.single_override {
                    declared.insert(name.clone(), pin.version.clone());
                } else if editor.is_none() {
                    closed_overrides.insert(name.clone(), pin.version.clone());
                }
            }
        }
        for (editor, file) in files {
            let Some((id, version)) = editor else {
                continue;
            };
            let mut pins = file.pins;
            pins.retain(|p| !matches!(&p.package, Package::Bazel(n) if locals.contains(n)));
            // Report each mismatch once, preferring the override if it is open.
            for pin in &mut pins {
                let Package::Bazel(name) = &pin.package else {
                    continue;
                };
                let (requested, pinned) = if pin.single_override {
                    (declared.get(name), Some(&pin.version))
                } else {
                    (Some(&pin.version), closed_overrides.get(name))
                };
                if let (Some(a), Some(b)) = (requested, pinned)
                    && !compare(a, b).is_eq()
                {
                    pin.mismatch = Some(format!(
                        "single_version_override pins {name} to {b}, but bazel_dep requests {a}"
                    ));
                }
            }
            self.files.insert(id, (version, pins));
        }
    }

    pub(super) fn packages(&self) -> impl Iterator<Item = &Package> {
        self.files
            .values()
            .flat_map(|(_, pins)| pins.iter().map(|p| &p.package))
    }

    pub(super) fn files(&self) -> impl Iterator<Item = FileId> + '_ {
        self.files.keys().copied()
    }

    pub(crate) fn diagnostics(
        &self,
        id: FileId,
        version: i32,
        registry: &Registry,
        out: &mut Vec<Diagnostic>,
    ) {
        let Some((v, pins)) = self.files.get(&id) else {
            return;
        };
        if version != *v {
            return;
        }
        for pin in pins {
            let mut warn = |message| {
                out.push(Diagnostic {
                    range: pin.range,
                    severity: Some(DiagnosticSeverity::WARNING),
                    source: Some("starpls".into()),
                    message,
                    ..Default::default()
                })
            };
            let name = pin.package.name();
            if let Some(message) = &pin.mismatch {
                warn(message.clone());
            }
            if let Some(latest) = pin.newer(registry) {
                warn(format!(
                    "{name} {} has a newer version available: {latest}",
                    pin.version
                ));
            }
        }
    }
}

pub(crate) fn upgrade(
    s: &ServerSnapshot,
    path: &PathBuf,
    pos: Position,
) -> Option<(String, TextEdit)> {
    let id = s.document_manager.read().lookup_by_path_buf(path)?;
    let deps = Dependencies::collect(s);
    let pin = deps
        .files
        .get(&id)?
        .1
        .iter()
        .find(|p| p.range.start <= pos && pos <= p.range.end)?;
    let latest = pin.newer(&s.workspace.registry)?;
    let prefix = if matches!(pin.package, Package::Crate(_)) {
        "="
    } else {
        ""
    };
    Some((
        format!("Upgrade {} to {latest}", pin.package.name()),
        TextEdit::new(pin.range, format!("{prefix}{latest}")),
    ))
}

#[derive(Default)]
struct Parsed {
    includes: Vec<PathBuf>,
    locals: BTreeSet<String>,
    pins: Vec<Pin>,
    specs: Vec<Spec>,
}

/// Any `crate.spec`, whether or not its version can be compared.
struct Spec {
    package: String,
    version: Option<String>,
    range: Range,
}

fn read_module(root: &Path, path: &Path) -> Option<String> {
    if root.as_os_str().is_empty() || !path.canonicalize().ok()?.starts_with(root) {
        return None;
    }
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > 8 * 1024 * 1024 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn argument(call: &ast::CallExpr, index: usize) -> Option<String> {
    let ast::Argument::Simple(arg) = call.arguments()?.arguments().nth(index)? else {
        return None;
    };
    string(arg.expr()?)
}

fn include(call: &ast::CallExpr) -> Option<PathBuf> {
    let label = workspace::absolute(&argument(call, 0)?, "//")?;
    let (pkg, file) = label.strip_prefix("//")?.split_once(':')?;
    let path = Path::new(pkg).join(file);
    (file.ends_with(".MODULE.bazel")
        && path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_))))
    .then_some(path)
}

fn crate_extension(assign: &ast::AssignStmt) -> Option<String> {
    let ast::Expression::Name(name) = assign.lhs()? else {
        return None;
    };
    let ast::Expression::Call(call) = assign.rhs()? else {
        return None;
    };
    (call.callee()?.syntax().text() == "use_extension"
        && argument(&call, 0)? == "@rules_rust//crate_universe:extensions.bzl"
        && argument(&call, 1)? == "crate")
        .then(|| format!("{}.spec", name.syntax().text()))
}

fn parse(text: &str) -> Parsed {
    let syntax = parse_module(text, &mut |_| {}).syntax();
    let index = LineIndex::new(text);
    let mut result = Parsed::default();
    let mut specs = BTreeSet::new();
    for node in syntax.children() {
        if let Some(assign) = ast::AssignStmt::cast(node.clone()) {
            if let Some(spec) = crate_extension(&assign) {
                specs.insert(spec);
            }
            continue;
        }
        let Some(call) = ast::CallExpr::cast(node) else {
            continue;
        };
        let Some(callee) = call.callee() else {
            continue;
        };
        let callee = callee.syntax().text().to_string();
        if specs.contains(&callee)
            && let Some(package) = kw(&call, "package")
            && let Some(range) = starpls_ide::keyword(&call, "package")
                .and_then(|e| convert::lsp_range_from_text_range(e.syntax().text_range(), &index))
        {
            result.specs.push(Spec {
                package,
                version: kw(&call, "version"),
                range,
            });
        }
        match callee.as_str() {
            "include" => result.includes.extend(include(&call)),
            "local_path_override" => result.locals.extend(kw(&call, "module_name")),
            _ => result
                .pins
                .extend(pin(&call, &callee, specs.contains(&callee), text, &index)),
        }
    }
    result
}

fn pin(
    call: &ast::CallExpr,
    callee: &str,
    spec: bool,
    text: &str,
    index: &LineIndex,
) -> Option<Pin> {
    let package = match callee {
        "bazel_dep" => Package::Bazel(kw(call, "name")?),
        "single_version_override" => Package::Bazel(kw(call, "module_name")?),
        _ if spec => {
            if ["git", "path", "registry", "registry_index"]
                .iter()
                .any(|k| starpls_ide::keyword(call, k).is_some())
            {
                return None;
            }
            let name = kw(call, "package")?;
            if !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
            {
                return None;
            }
            Package::Crate(name)
        }
        _ => return None,
    };
    let ast::Expression::Literal(lit) = starpls_ide::keyword(call, "version")? else {
        return None;
    };
    let ast::LiteralKind::String(token) = lit.kind() else {
        return None;
    };
    let (raw, offset) = token.value_and_offset()?;
    let start = token.syntax().text_range().start() + TextSize::from(offset);
    let span = TextRange::at(start, TextSize::of(&*raw));
    if !valid(package.name()) || text.get(std::ops::Range::<usize>::from(span))? != raw.as_ref() {
        return None;
    }
    let version = match package {
        Package::Bazel(_) => raw.as_ref(),
        Package::Crate(_) => {
            let v = raw.strip_prefix('=')?;
            let release = v.split(['-', '+']).next()?;
            if release.split('.').count() != 3
                || !release.split('.').all(|n| n.parse::<u64>().is_ok())
            {
                return None;
            }
            v
        }
    };
    valid(version).then_some(Pin {
        package,
        version: version.into(),
        range: convert::lsp_range_from_text_range(span, index)?,
        single_override: callee == "single_version_override",
        mismatch: None,
    })
}

/// Find the matching crate_universe declaration, including literal includes.
/// An exact pin must agree with the resolved version. Ranges and Git sources
/// only match when no other declaration names the same package.
pub(crate) fn crate_spec(
    s: &ServerSnapshot,
    package: &str,
    version: Option<&str>,
) -> Option<(lsp_types::Location, Option<String>)> {
    let root = &s.workspace.root;
    let mut pending = vec![root.join("MODULE.bazel")];
    let mut visited = BTreeSet::new();
    let mut found = Vec::new();
    while let Some(path) = pending.pop() {
        if !visited.insert(path.clone()) || visited.len() > 256 {
            continue;
        }
        let text = {
            let docs = s.document_manager.read();
            docs.lookup_by_path_buf(&path)
                .and_then(|id| docs.get(id))
                .filter(|doc| matches!(doc.source, DocumentSource::Editor(_)))
                .map(|doc| doc.contents.clone())
        }
        .or_else(|| read_module(root, &path));
        let Some(text) = text else { continue };
        let parsed = parse(&text);
        pending.extend(parsed.includes.into_iter().map(|p| root.join(p)));
        for spec in parsed.specs {
            if spec.package == package {
                let uri = convert::uri_from_path(&path).ok()?;
                found.push((lsp_types::Location::new(uri, spec.range), spec.version));
            }
        }
    }
    select_spec(found, version)
}

fn select_spec<T>(
    mut found: Vec<(T, Option<String>)>,
    version: Option<&str>,
) -> Option<(T, Option<String>)> {
    let pin = |v: &Option<String>| v.as_deref()?.strip_prefix('=').map(str::to_owned);
    if let Some(version) = version {
        found.retain(|(_, v)| pin(v).is_none_or(|v| v == version));
        if found.iter().filter(|(_, v)| pin(v).is_some()).count() == 1 {
            found.retain(|(_, v)| pin(v).is_some());
        }
    }
    (found.len() == 1).then(|| found.remove(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_specs_that_have_no_upgradeable_pin() {
        let parsed = parse(
            r#"
crate = use_extension("@rules_rust//crate_universe:extensions.bzl", "crate")
crate.spec(package = "exact", version = "=1.2.3")
crate.spec(package = "range", version = "1.2")
crate.spec(package = "git", git = "https://example.org/git")
other.spec(package = "unrelated", version = "=1.0.0")
"#,
        );
        let specs: Vec<_> = parsed
            .specs
            .iter()
            .map(|s| (s.package.as_str(), s.version.as_deref()))
            .collect();
        assert_eq!(
            specs,
            [
                ("exact", Some("=1.2.3")),
                ("range", Some("1.2")),
                ("git", None)
            ]
        );
        assert_eq!(parsed.pins.len(), 1);
    }

    #[test]
    fn selects_the_spec_of_the_resolved_version() {
        let specs = |vs: &[&str]| -> Vec<_> {
            vs.iter()
                .enumerate()
                .map(|(i, v)| (i, Some(v.to_string())))
                .collect()
        };
        let pick = |vs: &[&str], v| select_spec(specs(vs), v).map(|(i, _)| i);
        assert_eq!(pick(&["=1.0.0", "=2.0.0"], Some("2.0.0")), Some(1));
        assert_eq!(pick(&["=1.0.0"], Some("2.0.0")), None);
        assert_eq!(pick(&["=1.0.0", "2"], Some("2.1.0")), Some(1));
        assert_eq!(pick(&["1", "2"], Some("2.1.0")), None);
        assert_eq!(pick(&["=1.0.0", "=2.0.0"], None), None);
        assert_eq!(pick(&["1"], None), Some(0));
    }
}
