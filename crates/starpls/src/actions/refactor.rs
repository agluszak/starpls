use lsp_types::CodeActionOrCommand;

use super::*;
use crate::workspace::Summary;
use crate::workspace::Workspace;

fn action(
    title: String,
    kind: CodeActionKind,
    changes: HashMap<Uri, Vec<TextEdit>>,
) -> CodeActionOrCommand {
    CodeAction {
        title,
        kind: Some(kind),
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        }),
        ..Default::default()
    }
    .into()
}

fn closest<'a>(name: &str, options: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    fn near(a: &str, b: &str) -> bool {
        if a.len().abs_diff(b.len()) > 1 || !a.is_ascii() || !b.is_ascii() {
            return false;
        }
        let (a, b) = if a.len() < b.len() { (b, a) } else { (a, b) };
        let i = a.bytes().zip(b.bytes()).take_while(|(l, r)| l == r).count();
        if i == b.len() {
            return true;
        }
        if a.len() != b.len() {
            return a[i + 1..] == b[i..];
        }
        a[i + 1..] == b[i + 1..]
            || (i + 1 < a.len()
                && a.as_bytes()[i] == b.as_bytes()[i + 1]
                && a.as_bytes()[i + 1] == b.as_bytes()[i]
                && a[i + 2..] == b[i + 2..])
    }
    let mut matches = options.filter(|o| near(name, o));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn extractable(expr: &ast::Expression) -> bool {
    if expr
        .syntax()
        .ancestors()
        .filter_map(ast::KeywordArgument::cast)
        .any(|arg| arg.name().is_some_and(|n| n.syntax().text() == "name"))
    {
        return false;
    }
    expr.syntax()
        .descendants()
        .filter_map(ast::Expression::cast)
        .all(|e| {
            matches!(
                e,
                ast::Expression::Literal(_)
                    | ast::Expression::List(_)
                    | ast::Expression::Dict(_)
                    | ast::Expression::Tuple(_)
            )
        })
}

pub(super) fn actions(
    snapshot: &ServerSnapshot,
    params: &CodeActionParams,
    root: &SyntaxNode,
    text: &str,
    lines: &LineIndex,
    info: &Summary,
) -> anyhow::Result<CodeActionResponse> {
    let ws = &snapshot.workspace;
    let uri = &params.text_document.uri;

    let start = TextSize::try_from(utils::text_offset(lines, params.range.start)?)?;
    let end = TextSize::try_from(utils::text_offset(lines, params.range.end)?)?;
    if end < start || usize::from(end) > text.len() {
        return Ok(vec![]);
    }
    let span = TextRange::new(start, end);
    let mut result = vec![];
    let mut local = |title: String, kind, edits| {
        result.push(action(title, kind, HashMap::from([(uri.clone(), edits)])))
    };
    let node = root.covering_element(span);
    if let Some(load) = node.ancestors().find_map(ast::LoadStmt::cast)
        && let Some(label) = module(&load, info.package())
        && let Some(fix) = crate::modules::dependency(snapshot, &label)
    {
        return Ok(vec![fix]);
    }
    if !span.is_empty()
        && let Some(expr) = node.ancestors().find_map(ast::Expression::cast)
        && expr.syntax().text_range() == span
        && extractable(&expr)
        && let Some(stmt) = expr
            .syntax()
            .ancestors()
            .find(|n| n.parent().as_ref() == Some(root))
        && (ast::CallExpr::can_cast(stmt.kind()) || ast::AssignStmt::can_cast(stmt.kind()))
        && stmt != *expr.syntax()
    {
        let name = (1..)
            .map(|i| {
                if i == 1 {
                    "extracted".into()
                } else {
                    format!("extracted_{i}")
                }
            })
            .find(|name| !text.contains(name))
            .unwrap();
        let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let assignment = format!("{name} = {}{nl}", expr.syntax().text());
        let insert = edit(
            lines,
            TextRange::empty(stmt.text_range().start()),
            assignment,
        )?;
        local(
            format!("Extract variable {name}"),
            CodeActionKind::REFACTOR_EXTRACT,
            vec![insert, edit(lines, span, name)?],
        );
    }
    if let Some(arg) = node.ancestors().find_map(ast::KeywordArgument::cast)
        && let Some(key) = arg.name().and_then(|n| n.name())
        && let Some(call) = arg.syntax().ancestors().find_map(ast::CallExpr::cast)
        && let Some(callee) = call.callee()
    {
        let name = callee.syntax().text().to_string();
        if !info.imports.contains_key(&name)
            && let Some(rule) = ws.rules.get(name.trim_start_matches("native."))
            && !rule.contains_key(key.text())
            && let Some(new) = closest(key.text(), rule.keys().map(String::as_str))
            && starpls_ide::keyword(&call, new).is_none()
        {
            local(
                format!("Change attribute to {new}"),
                CodeActionKind::QUICKFIX,
                vec![edit(lines, key.text_range(), new.into())?],
            );
        }
        if let Some(lit) = node.ancestors().find_map(ast::LiteralExpr::cast)
            && let ast::LiteralKind::String(s) = lit.kind()
            && let Some((value, range)) = literal(s)
            && let Some(label) = absolute(&value, info.package())
            && let Some(label) = ws.local(&label)
            && (starpls_ide::is_select_key(&lit)
                || (key.text() != "name"
                    && matches!(
                        target_symbol(ws, info, &call, key.text(), label.into()),
                        Some(Symbol::Target(_))
                    )))
            && let Some((package, target)) = label.split_once(':')
        {
            if value.starts_with(':') || !value.contains("//") {
                local(
                    format!("Use absolute label {label}"),
                    CodeActionKind::REFACTOR_REWRITE,
                    vec![edit(lines, range, label.into())?],
                );
            } else if info.package() == package && !value.starts_with('@') {
                local(
                    format!("Use relative label :{target}"),
                    CodeActionKind::REFACTOR_REWRITE,
                    vec![edit(lines, range, format!(":{target}"))?],
                );
            }
            if snapshot.analysis_snapshot.target(label).is_none()
                && !target.is_empty()
                && !target.contains('/')
                && let Some((build, file)) = ws
                    .files
                    .iter()
                    .find(|(p, f)| is_build(p) && f.package() == package)
                && !build.parent().unwrap().join(target).exists()
            {
                if let Some(new) = closest(
                    target,
                    file.targets
                        .iter()
                        .filter_map(|t| t.label.split_once(':').map(|(_, n)| n)),
                ) {
                    let new = if let Some((prefix, _)) = value.split_once(':') {
                        format!("{prefix}:{new}")
                    } else {
                        format!("{package}:{new}")
                    };
                    local(
                        format!("Change label to {new}"),
                        CodeActionKind::QUICKFIX,
                        vec![edit(lines, range, new)?],
                    );
                }
                if target
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                    && let Ok(contents) = source(snapshot, build)
                {
                    let end = TextRange::empty(TextSize::of(&contents));
                    let insert = edit(
                        &LineIndex::new(&contents),
                        end,
                        format!("\nfilegroup(name = \"{target}\")\n"),
                    )?;
                    result.push(action(
                        format!("Create filegroup {label}"),
                        CodeActionKind::QUICKFIX,
                        HashMap::from([(convert::uri_from_path(build)?, vec![insert])]),
                    ));
                }
            }
        }
    }
    Ok(result)
}

fn file_label(ws: &Workspace, path: &Path) -> Option<String> {
    let dir = crate::workspace::package(&ws.root, path)?;
    Some(format!(
        "//{}:{}",
        dir.strip_prefix(&ws.root).ok()?.to_str()?,
        path.strip_prefix(&dir).ok()?.to_str()?
    ))
}
pub(crate) fn will_rename(
    s: &ServerSnapshot,
    p: lsp_types::RenameFilesParams,
) -> anyhow::Result<Option<WorkspaceEdit>> {
    let ws = &s.workspace;
    let mut moves = HashMap::new();
    let mut destinations = HashSet::new();
    for file in p.files {
        let old = convert::path_buf_from_url(&file.old_uri.parse()?)?;
        let new = convert::path_buf_from_url(&file.new_uri.parse()?)?;
        if old.extension().is_none_or(|e| e != "bzl") || new.extension().is_none_or(|e| e != "bzl")
        {
            continue;
        }
        let (Some(a), Some(b)) = (file_label(ws, &old), file_label(ws, &new)) else {
            continue;
        };
        anyhow::ensure!(
            !b.contains(['"', '\'', '\\', '\n', '\r']) && absolute(&b, "//").is_some(),
            "Invalid load path"
        );
        if new.exists() || !destinations.insert(b.clone()) || moves.insert(a, b).is_some() {
            anyhow::bail!("Conflicting Starlark file moves");
        }
    }
    let mut changes = HashMap::new();
    for (path, info) in &ws.files {
        let moved = moves.get(&info.label);
        if moved.is_none()
            && !info
                .loads
                .iter()
                .any(|l| ws.local(l).is_some_and(|v| moves.contains_key(v)))
        {
            continue;
        }
        let text = source(s, path)?;
        let lines = LineIndex::new(&text);
        let root = parse_module(&text, &mut |_| {}).syntax();
        let mut edits = vec![];
        for load in root.children().filter_map(ast::LoadStmt::cast) {
            let Some(label) = module(&load, info.package()) else {
                continue;
            };
            let Some(old) = ws.local(&label) else {
                continue;
            };
            let Some((original, range)) = load
                .module()
                .and_then(|m| ast::String::cast(m.name()?))
                .and_then(literal)
            else {
                continue;
            };
            let updated = moves.get(old).map_or(old, String::as_str);
            let caller = moved.map_or(info.package(), |l| package(l));
            if updated == old && (!original.starts_with(':') || caller == info.package()) {
                continue;
            }
            let replacement = if original.starts_with(':') && package(updated) == caller {
                format!(":{}", updated.split_once(':').unwrap().1)
            } else {
                format!("{}{}", label.strip_suffix(old).unwrap_or_default(), updated)
            };
            edits.push(edit(&lines, range, replacement)?);
        }
        if !edits.is_empty() {
            changes.insert(convert::uri_from_path(path)?, edits);
        }
    }
    Ok((!changes.is_empty()).then_some(WorkspaceEdit {
        changes: Some(changes),
        ..Default::default()
    }))
}

// The previous package had implicit access. Preserve it even if the
// destination has a different default visibility.
fn moved_call(root: &SyntaxNode, call: &ast::CallExpr, pkg: &str) -> anyhow::Result<String> {
    let original = call.syntax().text().to_string();
    let explicit = starpls_ide::keyword(call, "visibility");
    let visibility = explicit.clone().or_else(|| {
        root.children()
            .filter_map(ast::CallExpr::cast)
            .find_map(|c| {
                if c.callee()?.syntax().text() == "package" {
                    starpls_ide::keyword(&c, "default_visibility")
                } else {
                    None
                }
            })
    });
    let mut labels = Vec::new();
    if let Some(expr) = visibility {
        let ast::Expression::List(list) = expr else {
            bail!("Cannot move a target with computed visibility")
        };
        for item in list.elements() {
            let ast::Expression::Literal(l) = item else {
                bail!("Computed visibility")
            };
            let ast::LiteralKind::String(t) = l.kind() else {
                bail!("Expected visibility label")
            };
            let (label, _) = literal(t).context("Escaped visibility")?;
            anyhow::ensure!(
                label.starts_with("//") || label.starts_with('@'),
                "Make visibility labels absolute before moving"
            );
            if label != "//visibility:private" {
                labels.push(label)
            }
        }
    }
    let package_label = format!("{pkg}:__pkg__");
    if !labels
        .iter()
        .any(|l| l == "//visibility:public" || l == &package_label)
    {
        labels.push(package_label)
    }
    let value = serde_json::to_string(&labels)?;
    let start = call.syntax().text_range().start();
    let mut result = original;
    if let Some(expr) = explicit {
        let span = expr.syntax().text_range();
        result.replace_range(
            usize::from(span.start() - start)..usize::from(span.end() - start),
            &value,
        );
    } else {
        let name = starpls_ide::target_name(call).context("Missing target name")?;
        let offset = usize::from(name.syntax().text_range().end() - start);
        result.insert_str(offset, &format!(", visibility = {value}"));
    }
    Ok(result)
}

fn shadows_rule(root: &SyntaxNode, rule: &str) -> bool {
    root.children()
        .filter_map(ast::AssignStmt::cast)
        .filter_map(|a| a.lhs())
        .any(|lhs| lhs.syntax().descendants().any(|node| node.text() == rule))
}

// An absolute rename moves a self-contained native call. Reject expressions
// whose meaning could depend on bindings or files in the original package.
pub(super) fn move_target(
    s: &ServerSnapshot,
    old: &str,
    new: &str,
) -> anyhow::Result<Option<WorkspaceEdit>> {
    let ws = &s.workspace;
    let (destination, name) = new.split_once(':').context("Use //package:target")?;
    anyhow::ensure!(
        old.split_once(':')
            .is_some_and(|(pkg, n)| n == name && pkg != destination)
            && absolute(new, "//").as_deref() == Some(new)
            && new
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/:._-+".contains(&b)),
        "Move the target without changing its name"
    );
    let mut builds = ws
        .files
        .iter()
        .filter(|(p, f)| is_build(p) && f.package() == destination);
    let (dest, info) = builds
        .next()
        .context("Destination package is not indexed")?;
    anyhow::ensure!(
        builds.next().is_none()
            && s.analysis_snapshot.target(new).is_none()
            && !dest.parent().unwrap().join(name).exists(),
        "Ambiguous or occupied destination"
    );
    let mut changes = HashMap::<Uri, Vec<TextEdit>>::new();
    let mut moved = None;
    for (path, file) in ws.candidates(old) {
        let text = source(s, path)?;
        let mut valid = true;
        let root = parse_module(&text, &mut |_| valid = false).syntax();
        anyhow::ensure!(valid, "Fix syntax errors before moving targets");
        let index = LineIndex::new(&text);
        for (symbol, range, _) in symbols(ws, &root, file, is_build(path)) {
            match symbol {
                Symbol::Ambiguous(label) if label == old => {
                    bail!("Ambiguous reference to {old} in {}", path.display())
                }
                Symbol::Target(label) if label == old => {}
                _ => continue,
            }
            let lit = root
                .covering_element(range)
                .ancestors()
                .find_map(ast::LiteralExpr::cast)
                .context("Expected literal label")?;
            let ast::LiteralKind::String(token) = lit.kind() else {
                bail!("Expected label")
            };
            let (value, full) = literal(token).context("Escaped label")?;
            let call = lit.syntax().ancestors().find_map(ast::CallExpr::cast);
            let change = if let Some(call) = call
                && call.syntax().parent().as_ref() == Some(&root)
                && starpls_ide::target_name(&call)
                    .and_then(literal)
                    .is_some_and(|(_, r)| r == full)
            {
                let rule = call
                    .callee()
                    .context("Missing rule")?
                    .syntax()
                    .text()
                    .to_string();
                anyhow::ensure!(
                    moved.is_none()
                        && !file.imports.contains_key(&rule)
                        && !info.imports.contains_key(&rule)
                        && !shadows_rule(&root, &rule)
                        && matches!(rule.as_str(), "filegroup" | "alias"),
                    "Only unique native filegroup and alias calls can be moved"
                );
                for arg in call.arguments().unwrap().arguments() {
                    let ast::Argument::Keyword(arg) = arg else {
                        bail!("Dynamic argument")
                    };
                    let key = arg.name().and_then(|n| n.name()).context("Missing key")?;
                    if key.text() == "name" {
                        continue;
                    }
                    anyhow::ensure!(
                        matches!(key.text(), "srcs" | "data" | "actual" | "visibility"),
                        "Unsupported attribute"
                    );
                    let expr = arg.expr().context("Missing value")?;
                    let values = match expr {
                        ast::Expression::List(list) => list.elements().collect(),
                        v => vec![v],
                    };
                    for v in values {
                        let ast::Expression::Literal(l) = v else {
                            bail!("Dynamic attribute")
                        };
                        let ast::LiteralKind::String(t) = l.kind() else {
                            bail!("Expected label")
                        };
                        let (label, _) = literal(t).context("Escaped label")?;
                        anyhow::ensure!(
                            ws.local(&label) != Some(old),
                            "Self reference in moved target"
                        );
                        anyhow::ensure!(
                            label.starts_with("//") || label.starts_with('@'),
                            "Make package-relative inputs absolute before moving"
                        );
                    }
                }
                moved = Some((rule, moved_call(&root, &call, package(old))?));
                edit(&index, call.syntax().text_range(), String::new())?
            } else {
                let prefix = value.split_once("//").map_or("", |(repo, _)| repo);
                edit(&index, full, format!("{prefix}{new}"))?
            };
            changes
                .entry(convert::uri_from_path(path)?)
                .or_default()
                .push(change);
        }
    }
    let (rule, call) = moved.context("No literal definition")?;
    for edits in changes.values_mut() {
        edits.sort_by_key(|e| e.range.start);
        anyhow::ensure!(
            !edits.windows(2).any(|p| p[0].range.end > p[1].range.start),
            "Overlapping target edits"
        );
    }
    let text = source(s, dest)?;
    let mut valid = true;
    let root = parse_module(&text, &mut |_| valid = false).syntax();
    anyhow::ensure!(
        valid
            && !shadows_rule(&root, &rule)
            && !root
                .children()
                .filter_map(ast::CallExpr::cast)
                .any(|c| starpls_ide::target_name(&c)
                    .and_then(literal)
                    .is_some_and(|(n, _)| n == name)),
        "Check destination for conflicts"
    );
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let insert = edit(
        &LineIndex::new(&text),
        TextRange::empty(TextSize::of(&text)),
        format!("{nl}{call}{nl}"),
    )?;
    changes
        .entry(convert::uri_from_path(dest)?)
        .or_default()
        .push(insert);
    Ok(Some(WorkspaceEdit {
        changes: Some(changes),
        ..Default::default()
    }))
}
