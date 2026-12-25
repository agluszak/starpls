use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;

use anyhow::bail;
use anyhow::Context;
use line_index::LineIndex;
use lsp_types::CodeAction;
use lsp_types::CodeActionKind;
use lsp_types::CodeActionParams;
use lsp_types::CodeActionResponse;
use lsp_types::CompletionItem;
use lsp_types::RenameParams;
use lsp_types::TextEdit;
use lsp_types::Uri;
use lsp_types::WorkspaceEdit;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};
use starpls_syntax::parse_module;
use starpls_syntax::SyntaxNode;
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;

use crate::convert;
use crate::document::DocumentSource;
use crate::server::ServerSnapshot;
use crate::utils;
use crate::workspace::absolute;
use crate::workspace::binding;
use crate::workspace::is_build;
use crate::workspace::module;

mod loads;
pub(crate) mod refactor;

pub(crate) fn source(snapshot: &ServerSnapshot, path: &Path) -> anyhow::Result<String> {
    let docs = snapshot.document_manager.read();
    if let Some(doc) = docs
        .lookup_by_path_buf(&path.to_owned())
        .and_then(|id| docs.get(id))
    {
        if matches!(doc.source, DocumentSource::Editor(_)) {
            return Ok(doc.contents.clone());
        }
    }
    drop(docs);
    Ok(std::fs::read_to_string(path)?)
}

fn edit(lines: &LineIndex, range: TextRange, text: String) -> anyhow::Result<TextEdit> {
    Ok(TextEdit::new(
        convert::lsp_range_from_text_range(range, lines).context("invalid edit range")?,
        text,
    ))
}

fn load_edit(
    root: &SyntaxNode,
    lines: &LineIndex,
    package: &str,
    label: &str,
    name: &str,
) -> anyhow::Result<TextEdit> {
    let mut at = TextSize::default();
    for node in root.children() {
        if let Some(load) = ast::LoadStmt::cast(node.clone()) {
            if module(&load, package).as_deref() == Some(label) {
                let end = load
                    .module()
                    .context("missing module")?
                    .syntax()
                    .text_range()
                    .end();
                return edit(lines, TextRange::empty(end), format!(", \"{name}\""));
            }
        } else if !ast::LiteralExpr::can_cast(node.kind()) {
            at = node.text_range().start();
            break;
        }
        at = node.text_range().end();
    }
    let label = serde_json::to_string(label)?;
    edit(
        lines,
        TextRange::empty(at),
        format!("load({label}, \"{name}\")\n"),
    )
}

fn package(label: &str) -> &str {
    label.split_once(':').unwrap().0
}

pub(crate) fn auto_imports(
    snapshot: &ServerSnapshot,
    path: &Path,
    pos: TextSize,
    items: &mut Vec<CompletionItem>,
) -> anyhow::Result<()> {
    let Some(current) = snapshot.workspace.files.get(path) else {
        return Ok(());
    };
    let text = source(snapshot, path)?;
    let Some(before) = text.get(..usize::from(pos)) else {
        return Ok(());
    };
    let prefix = before
        .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
        .next()
        .unwrap_or_default();
    if prefix.is_empty() || before[..before.len() - prefix.len()].ends_with('.') {
        return Ok(());
    }
    let root = parse_module(&text, &mut |_| {}).syntax();
    if pos > root.text_range().end() {
        return Ok(());
    }
    let Some(token) = root.token_at_offset(pos).left_biased() else {
        return Ok(());
    };
    if !token
        .parent()
        .is_some_and(|node| ast::NameRef::can_cast(node.kind()))
    {
        return Ok(());
    }
    let existing: HashSet<_> = items.iter().map(|item| item.label.clone()).collect();
    let lines = LineIndex::new(&text);
    for (name, labels) in snapshot.workspace.exports.range(prefix.to_owned()..) {
        if !name.starts_with(prefix) {
            break;
        }
        if existing.contains(name) {
            continue;
        }
        for label in labels.iter().filter(|label| *label != &current.label) {
            items.push(CompletionItem {
                label: name.clone(),
                detail: Some(format!("load from {label}")),
                additional_text_edits: Some(vec![load_edit(
                    &root,
                    &lines,
                    package(&current.label),
                    label,
                    name,
                )?]),
                ..Default::default()
            });
        }
    }
    Ok(())
}

pub(crate) fn quick_fixes(
    snapshot: &ServerSnapshot,
    params: CodeActionParams,
) -> anyhow::Result<Option<CodeActionResponse>> {
    let uri = params.text_document.uri.clone();
    let path = convert::path_buf_from_url(&uri)?;
    if crate::modules::is_module(&path) {
        let mut fixes = vec![];
        if params
            .context
            .only
            .as_ref()
            .is_none_or(|only| only.iter().any(|k| matches!(k.as_str(), "" | "quickfix")))
            && let Some((title, edit)) =
                crate::modules::upgrade(snapshot, &path, params.range.start)
        {
            fixes.push(
                CodeAction {
                    title,
                    kind: Some(CodeActionKind::QUICKFIX),
                    edit: Some(WorkspaceEdit {
                        changes: Some(HashMap::from([(uri, vec![edit])])),
                        ..Default::default()
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }
        return Ok(Some(fixes));
    }
    let Some(current) = snapshot.workspace.files.get(&path) else {
        return Ok(None);
    };
    let text = source(snapshot, &path)?;
    let lines = LineIndex::new(&text);
    let mut valid = true;
    let root = parse_module(&text, &mut |_| valid = false).syntax();
    let mut fixes = vec![];
    let requested = |kind: &str| {
        params.context.only.as_ref().is_none_or(|only| {
            only.iter().any(|filter| {
                let prefix = filter.as_str();
                prefix.is_empty()
                    || kind == prefix
                    || kind
                        .strip_prefix(prefix)
                        .is_some_and(|s| s.starts_with('.'))
            })
        })
    };
    let action = |title: String, kind, diagnostics, edits| {
        CodeAction {
            title,
            kind: Some(kind),
            diagnostics,
            edit: Some(WorkspaceEdit {
                changes: Some(HashMap::from([(uri.clone(), edits)])),
                ..Default::default()
            }),
            ..Default::default()
        }
        .into()
    };
    if valid
        && (requested("quickfix") || requested("refactor.extract") || requested("refactor.rewrite"))
    {
        for fix in refactor::actions(snapshot, &params, &root, &text, &lines, current)? {
            if let lsp_types::CodeActionOrCommand::CodeAction(c) = &fix
                && c.kind.as_ref().is_some_and(|k| requested(k.as_str()))
            {
                fixes.push(fix);
            }
        }
    }
    if valid && params.context.only.is_some() && requested("source.organizeImports") {
        let edits = loads::organize(&root, &text, &lines)?;
        if !edits.is_empty() {
            fixes.push(action(
                "Organize loads".into(),
                CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
                None,
                edits,
            ));
        }
    }
    if !requested("quickfix") {
        return Ok(Some(fixes));
    }
    let mut fresh = None;
    for diagnostic in params.context.diagnostics {
        let unused = diagnostic
            .message
            .strip_prefix("Unused load of \"")
            .and_then(|s| s.strip_suffix('"'));
        if valid
            && (unused.is_some()
                || diagnostic.message.starts_with("Deprecated: ")
                || diagnostic.message.contains("\" is deprecated. "))
        {
            if fresh.is_none() {
                let Some(id) = snapshot.document_manager.read().lookup_by_path_buf(&path) else {
                    continue;
                };
                fresh = Some(snapshot.analysis_snapshot.diagnostics_for_text(id, &text)?);
            }
            let Some(current) = fresh.as_ref().unwrap().iter().find(|d| {
                d.message == diagnostic.message
                    && convert::lsp_range_from_text_range(d.range.range, &lines)
                        == Some(diagnostic.range)
            }) else {
                continue;
            };
            let (title, edits) = if let Some(name) = unused {
                (
                    format!("Remove unused load of {name}"),
                    loads::remove_item(&root, &text, &lines, current.range.range)?,
                )
            } else if let Some((name, import)) =
                snapshot.analysis_snapshot.documented_replacement(current)?
            {
                let mut edits = vec![edit(&lines, current.range.range, name.clone())?];
                if let Some(label) = import {
                    let pkg = snapshot.workspace.files[&path].package();
                    let Some(label) = absolute(&label, pkg) else {
                        continue;
                    };
                    edits.push(load_edit(&root, &lines, pkg, &label, &name)?);
                }
                (format!("Replace with {name}"), edits)
            } else {
                continue;
            };
            if !edits.is_empty() {
                fixes.push(action(
                    title,
                    CodeActionKind::QUICKFIX,
                    Some(vec![diagnostic]),
                    edits,
                ));
            }
            continue;
        }
        let Some(name) = diagnostic
            .message
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix("\" is not defined"))
        else {
            continue;
        };
        if text.get(utils::text_range(&lines, diagnostic.range)?) != Some(name) {
            continue;
        }
        for label in snapshot
            .workspace
            .exports
            .get(name)
            .into_iter()
            .flatten()
            .filter(|label| *label != &current.label)
        {
            let change = load_edit(&root, &lines, package(&current.label), label, name)?;
            fixes.push(action(
                format!("Load {name} from {label}"),
                CodeActionKind::QUICKFIX,
                Some(vec![diagnostic.clone()]),
                vec![change],
            ));
        }
    }
    Ok(Some(fixes))
}

#[derive(PartialEq, Eq)]
enum Symbol {
    Target(String),
    Ambiguous(String),
    Export(String, String),
}

fn literal(s: ast::String) -> Option<(String, TextRange)> {
    let (value, offset) = s.value_and_offset()?;
    let start = s.syntax().text_range().start() + TextSize::from(offset);
    let range = TextRange::at(start, TextSize::of(&*value));
    (s.text().get(offset as usize..offset as usize + value.len()) == Some(&*value))
        .then(|| (value.into(), range))
}

// Only edit strings whose enclosing rule declares a label parameter.
// A macro may derive multiple target names from one name argument.
fn target_symbol(
    workspace: &crate::workspace::Workspace,
    info: &crate::workspace::Summary,
    call: &ast::CallExpr,
    attr: &str,
    label: String,
) -> Option<Symbol> {
    let name = call.callee()?.syntax().text().to_string();
    if info.imports.contains_key(&name) {
        return Some(Symbol::Ambiguous(label));
    }
    let name = name.strip_prefix("native.").unwrap_or(&name);
    let Some(params) = workspace.rules.get(name) else {
        return Some(Symbol::Ambiguous(label));
    };
    if attr == "name" {
        return Some(Symbol::Target(label));
    }
    match params.get(attr).map(String::as_str) {
        Some("Label" | "List of Labels") => Some(Symbol::Target(label)),
        Some("Unknown" | "Dict of Labels") | None => Some(Symbol::Ambiguous(label)),
        _ => None,
    }
}

fn symbols(
    workspace: &crate::workspace::Workspace,
    root: &SyntaxNode,
    info: &crate::workspace::Summary,
    build: bool,
) -> Vec<(Symbol, TextRange, bool)> {
    let file = info.label.as_str();
    let pkg = package(file);
    let mut out = vec![];
    for node in root.children() {
        if build {
            if let Some(call) = ast::CallExpr::cast(node.clone())
                && let Some((name, range)) = starpls_ide::target_name(&call).and_then(literal)
                && let Some(symbol) =
                    target_symbol(workspace, info, &call, "name", format!("{pkg}:{name}"))
            {
                out.push((symbol, range, false));
            }
        } else if let Some(name) = binding(node.clone()) {
            out.push((
                Symbol::Export(file.into(), name.text().to_string()),
                name.text_range(),
                true,
            ));
        }
        let Some(load) = ast::LoadStmt::cast(node) else {
            continue;
        };
        let Some(module) =
            module(&load, pkg).and_then(|label| workspace.local(&label).map(str::to_owned))
        else {
            continue;
        };
        for item in load.items() {
            let (token, direct) = match item {
                ast::LoadItem::Direct(item) => (item.name(), true),
                ast::LoadItem::Aliased(item) => (item.name(), false),
            };
            if let Some((name, range)) = token.and_then(ast::String::cast).and_then(literal) {
                out.push((Symbol::Export(module.clone(), name), range, direct));
            }
        }
    }
    for lit in root.descendants().filter_map(ast::LiteralExpr::cast) {
        let ast::LiteralKind::String(s) = lit.kind() else {
            continue;
        };
        let Some((value, range)) = literal(s) else {
            continue;
        };
        if !(value.starts_with([':', '@']) || value.starts_with("//") || build) {
            continue;
        }
        let Some(label) = absolute(&value, pkg) else {
            continue;
        };
        let Some(label) = workspace.local(&label) else {
            continue;
        };
        let candidate = if starpls_ide::is_select_key(&lit) {
            if info.imports.contains_key("select") {
                Some(Symbol::Ambiguous(label.into()))
            } else {
                Some(Symbol::Target(label.into()))
            }
        } else {
            let Some(arg) = lit
                .syntax()
                .ancestors()
                .find_map(ast::KeywordArgument::cast)
            else {
                continue;
            };
            let Some(key) = arg.name().and_then(|n| n.name()) else {
                continue;
            };
            if key.text() == "name" {
                continue;
            }
            let Some(call) = arg.syntax().ancestors().find_map(ast::CallExpr::cast) else {
                continue;
            };
            let nested = lit
                .syntax()
                .ancestors()
                .take_while(|n| n != arg.syntax())
                .filter_map(ast::CallExpr::cast)
                .any(|inner| {
                    !inner
                        .callee()
                        .is_some_and(|c| c.syntax().text() == "select")
                        || info.imports.contains_key("select")
                });
            if nested {
                Some(Symbol::Ambiguous(label.into()))
            } else {
                target_symbol(workspace, info, &call, key.text(), label.into())
            }
        };
        if let Some(symbol) = candidate {
            let start = value.find(':').map_or_else(
                || if value.contains("//") { value.len() } else { 0 },
                |i| i + 1,
            );
            out.push((
                symbol,
                TextRange::new(range.start() + TextSize::from(start as u32), range.end()),
                false,
            ));
        }
    }
    out
}

// The shorthand //pkg refers to //pkg:pkg. Highlight the last component,
// but insert :new at the end so renaming keeps the package unchanged.
fn reference_range(symbol: &Symbol, range: TextRange) -> TextRange {
    if range.is_empty()
        && let Symbol::Target(label) | Symbol::Ambiguous(label) = symbol
        && let Some((_, name)) = label.split_once(':')
    {
        return TextRange::new(range.end() - TextSize::of(name), range.end());
    }
    range
}

pub(crate) fn label_references(
    snapshot: &ServerSnapshot,
    path: &Path,
    pos: TextSize,
    include: bool,
) -> anyhow::Result<Option<Vec<lsp_types::Location>>> {
    let ws = &snapshot.workspace;
    let Some(info) = ws.files.get(path) else {
        return Ok(None);
    };
    let root = parse_module(&source(snapshot, path)?, &mut |_| {}).syntax();
    let Some((Symbol::Target(label) | Symbol::Ambiguous(label), _, _)) =
        symbols(ws, &root, info, is_build(path))
            .into_iter()
            .find(|(symbol, range, _)| reference_range(symbol, *range).contains_inclusive(pos))
    else {
        return Ok(None);
    };
    let mut locations = vec![];
    for (path, info) in ws.candidates(&label) {
        if snapshot.cancelled() {
            return Ok(None);
        }
        let text = source(snapshot, path)?;
        let syntax = parse_module(&text, &mut |_| {}).syntax();
        let lines = LineIndex::new(&text);
        for (symbol, range, _) in symbols(ws, &syntax, info, is_build(path)) {
            if !matches!(symbol,Symbol::Target(ref other) | Symbol::Ambiguous(ref other) if other==&label)
            {
                continue;
            }
            let range = reference_range(&symbol, range);
            if !include
                && info.symbols.iter().any(|s| {
                    s.name == label
                        && convert::lsp_range_from_text_range(range, &lines)
                            .is_some_and(|r| s.range.start <= r.start && r.end <= s.range.end)
                })
            {
                continue;
            }
            if let Some(range) = convert::lsp_range_from_text_range(range, &lines) {
                locations.push(lsp_types::Location::new(
                    convert::uri_from_path(path)?,
                    range,
                ));
            }
        }
    }
    Ok(Some(locations))
}

pub(crate) fn rename(
    snapshot: &ServerSnapshot,
    params: RenameParams,
) -> anyhow::Result<Option<WorkspaceEdit>> {
    let workspace = &snapshot.workspace;
    if !workspace.ready {
        bail!("Workspace indexing is still in progress");
    }
    let path = convert::path_buf_from_url(&params.text_document_position.text_document.uri)?;
    let Some(info) = workspace.files.get(&path) else {
        return Ok(None);
    };
    let text = source(snapshot, &path)?;
    let pos = TextSize::try_from(utils::text_offset(
        &LineIndex::new(&text),
        params.text_document_position.position,
    )?)?;
    let root = parse_module(&text, &mut |_| {}).syntax();
    let token_text = root
        .token_at_offset(pos)
        .find(|token| token.kind() == starpls_syntax::T![ident])
        .map(|t| t.text().to_owned());
    let found = symbols(workspace, &root, info, is_build(&path))
        .into_iter()
        .find(|(symbol, range, direct)| {
            if reference_range(symbol, *range).contains_inclusive(pos) {
                return true;
            }
            if let Symbol::Export(_, name) = symbol {
                return *direct
                    && token_text.as_ref() == Some(name)
                    && snapshot
                        .analysis_snapshot
                        .module_uses(&text, name)
                        .iter()
                        .any(|r| r.contains_inclusive(pos));
            }
            false
        });
    let Some((symbol, _, _)) = found else {
        return Ok(None);
    };
    let new = params.new_name;
    let old = match &symbol {
        Symbol::Ambiguous(label) => {
            bail!("Cannot safely rename {label}: macro or unknown rule attribute")
        }
        Symbol::Target(label) => {
            if new.starts_with("//") {
                return refactor::move_target(snapshot, label, &new);
            }
            if new.is_empty()
                || new
                    .chars()
                    .any(|c| !c.is_ascii_alphanumeric() && !"._-+".contains(c))
                || matches!(new.as_str(), "." | "..")
            {
                bail!("Invalid Bazel target name");
            }
            let new_label = format!("{}:{new}", package(label));
            if workspace
                .candidates(label)
                .flat_map(|(_, f)| &f.targets)
                .filter(|t| t.label == *label)
                .count()
                != 1
            {
                bail!("Cannot rename a generated, duplicate or unknown target");
            }
            if snapshot.analysis_snapshot.target(&new_label).is_some() {
                bail!("Target already exists");
            }
            label.split_once(':').unwrap().1
        }
        Symbol::Export(file, name) => {
            if !workspace.files.values().any(|f| &f.label == file) {
                bail!("Definition is outside the workspace");
            }
            if new.starts_with('_') && !name.starts_with('_') {
                bail!("Loaded symbols must stay public");
            }
            if !new.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                || !new.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                || !parse_module(&format!("{new} = 1\n"), &mut |_| {})
                    .syntax()
                    .children()
                    .any(|n| binding(n).is_some())
            {
                bail!("Invalid Starlark identifier");
            }
            name.as_str()
        }
    };
    let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
    let files: Box<dyn Iterator<Item = _> + '_> = match &symbol {
        Symbol::Target(label) => Box::new(workspace.candidates(label)),
        _ => Box::new(workspace.files.iter()),
    };
    for (path, info) in files {
        if snapshot.cancelled() {
            return Ok(None);
        }
        // Only a direct load can refer to this export. A re-export creates
        // a separate binding whose users keep their current spelling.
        if let Symbol::Export(file, _) = &symbol
            && file != &info.label
            && !info
                .loads
                .iter()
                .any(|key| workspace.local(key) == Some(file.as_str()))
        {
            continue;
        }
        let text = source(snapshot, path)?;
        if !text.contains(old) {
            continue;
        }
        let root = parse_module(&text, &mut |_| {}).syntax();
        let lines = LineIndex::new(&text);
        let mut ranges = HashSet::new();
        for (candidate, range, direct) in symbols(workspace, &root, info, is_build(path)) {
            if let (Symbol::Target(label), Symbol::Ambiguous(other)) = (&symbol, &candidate)
                && label == other
            {
                bail!(
                    "Ambiguous macro or attribute for {label} in {}",
                    path.display()
                );
            }
            if candidate != symbol {
                continue;
            }
            ranges.insert(range);
            if direct {
                if root.descendants().any(|n| {
                    (ast::Name::can_cast(n.kind()) || ast::NameRef::can_cast(n.kind()))
                        && n.text() == new.as_str()
                }) {
                    bail!("Rename could shadow {new} in {}", path.display());
                }
                ranges.extend(snapshot.analysis_snapshot.module_uses(&text, old));
            }
        }
        if !ranges.is_empty() {
            let mut ranges: Vec<_> = ranges.into_iter().collect();
            ranges.sort_by_key(|r| r.start());
            let edits = ranges
                .into_iter()
                .map(|range| {
                    edit(
                        &lines,
                        range,
                        if range.is_empty() {
                            format!(":{new}")
                        } else {
                            new.clone()
                        },
                    )
                })
                .collect::<anyhow::Result<_>>()?;
            changes.insert(convert::uri_from_path(path)?, edits);
        }
    }
    Ok(Some(WorkspaceEdit {
        changes: Some(changes),
        ..Default::default()
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use starpls_bazel::client::BazelCLI;
    use starpls_ide::Analysis;

    use super::*;
    use crate::document::DefaultFileLoader;
    use crate::document::DocumentManager;
    use crate::document::PathInterner;
    use crate::workspace::summarize;
    use crate::workspace::Workspace;

    fn fixture() -> ServerSnapshot {
        let root = std::env::current_dir().unwrap();
        let interner = Arc::new(PathInterner::default());
        let mut docs = DocumentManager::new(interner.clone(), root.clone());
        let loader = DefaultFileLoader::new(
            Arc::new(BazelCLI::default()),
            interner,
            root.clone(),
            Arc::new(parking_lot::RwLock::new(root.clone())),
            crossbeam_channel::unbounded().0,
        );
        let loader = Arc::new(loader);
        let mut analysis = Analysis::new(loader.clone(), Default::default());
        let mut workspace = Workspace::new(root.clone());
        Arc::make_mut(&mut workspace.rules).insert(
            "filegroup".into(),
            [
                ("srcs".into(), "List of Labels".into()),
                ("tags".into(), "List of strings".into()),
            ]
            .into(),
        );
        for (file, text) in [
            ("defs.bzl", "def answer():\n    return 42\n"),
            (
                "alias.bzl",
                "load(\":defs.bzl\", a = \"answer\")\nx = a()\n",
            ),
            (
                "import.bzl",
                "load(\"//:defs.bzl\", \"answer\")\nx = answer()\ndef f(answer):\n    return answer\n",
            ),
            (
                "BUILD.bazel",
                "filegroup(name=\"alpha\")\nfilegroup(name=\"beta\", srcs=[\":alpha\"], tags=[\":alpha\"])\ncustom(name=\"macro\")\n",
            ),
            (
                "sub/BUILD",
                "filegroup(name=\"dep\", srcs=[\"//:alpha\"])\nx = select({\"//:beta\": []})\n",
            ),
            (
                "missing.bzl",
                "load(\":defs.bzl\", \"other\")\nx = answer()\n",
            ),
        ] {
            let path = root.join(file);
            let summary = summarize(&root, &path, text).unwrap();
            workspace.update(path.clone(), summary, &mut analysis);
            docs.open(path, 1, text.to_owned());
        }
        workspace.ready = true;
        ServerSnapshot {
            pending_mapping: Default::default(),
            loader,
            request: None,
            workspace: Arc::new(workspace),
            config: Default::default(),
            analysis_snapshot: analysis.snapshot(),
            document_manager: Arc::new(parking_lot::RwLock::new(docs)),
        }
    }

    #[test]
    fn rename_skips_unrelated_files() {
        let mut snapshot = fixture();
        let root = snapshot.workspace.root.clone();
        let unrelated = root.join("unreadable.bzl");
        let summary = summarize(&root, &unrelated, "def answer():\n    pass\n").unwrap();
        // This unrelated file is indexed but absent from disk and editor.
        Arc::make_mut(&mut snapshot.workspace)
            .files
            .insert(unrelated, summary);
        let edits = rename(
            &snapshot,
            serde_json::from_value(json!({
                "textDocument": {"uri": convert::uri_from_path(root.join("defs.bzl")).unwrap()},
                "position": {"line":0,"character":5}, "newName":"result"
            }))
            .unwrap(),
        )
        .unwrap()
        .unwrap()
        .changes
        .unwrap();
        assert_eq!(edits.len(), 3);
        let edits = rename(
            &snapshot,
            serde_json::from_value(json!({
                "textDocument":{"uri":convert::uri_from_path(root.join("BUILD.bazel")).unwrap()},
                "position":{"line":0,"character":17},"newName":"omega"
            }))
            .unwrap(),
        )
        .unwrap()
        .unwrap()
        .changes
        .unwrap();
        assert_eq!(edits.len(), 2);
    }

    #[test]
    fn rename_preserves_shadowed_names_and_aliases() {
        let snapshot = fixture();
        let uri = |path: &str| convert::uri_from_path(snapshot.workspace.root.join(path)).unwrap();
        let changes = |file: &str, line: u32, col: u32, new: &str| {
            rename(&snapshot,serde_json::from_value(json!({
            "textDocument":{"uri":uri(file)}, "position":{"line":line,"character":col}, "newName":new
        })).unwrap()).map(|r|r.unwrap().changes.unwrap())
        };
        let edits = changes("import.bzl", 1, 5, "result").unwrap();
        assert_eq!(edits[&uri("defs.bzl")].len(), 1);
        assert_eq!(edits[&uri("alias.bzl")].len(), 1);
        assert_eq!(edits[&uri("import.bzl")].len(), 2);
        assert!(!edits.contains_key(&uri("missing.bzl")));
        let edits = changes("BUILD.bazel", 0, 17, "omega").unwrap();
        assert_eq!(edits[&uri("BUILD.bazel")].len(), 2);
        assert_eq!(edits[&uri("sub/BUILD")].len(), 1);
        let edits = changes("sub/BUILD", 1, 17, "select_condition").unwrap();
        assert_eq!(edits[&uri("BUILD.bazel")].len(), 1);
        assert_eq!(edits[&uri("sub/BUILD")].len(), 1);
        assert!(changes("BUILD.bazel", 0, 17, "beta").is_err());
        assert!(changes("BUILD.bazel", 2, 14, "renamed")
            .unwrap_err()
            .to_string()
            .contains("macro"));
    }

    #[test]
    fn auto_import_extends_an_existing_relative_load() {
        let snapshot = fixture();
        let mut items = Vec::new();
        let path = snapshot.workspace.root.join("missing.bzl");
        let text = source(&snapshot, &path).unwrap();
        auto_imports(
            &snapshot,
            &path,
            TextSize::from(text.find("answer").unwrap() as u32 + 3),
            &mut items,
        )
        .unwrap();
        let edit = &items[0].additional_text_edits.as_ref().unwrap()[0];
        assert_eq!(edit.new_text, ", \"answer\"");
        assert_eq!(edit.range.start, lsp_types::Position::new(0, 16));
    }
}
