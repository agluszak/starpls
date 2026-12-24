use std::collections::BTreeMap;

use line_index::LineIndex;
use lsp_types::TextEdit;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};
use starpls_syntax::SyntaxNode;
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;
use starpls_syntax::T;

use super::edit;

fn removal(lines: &LineIndex, start: usize, end: usize) -> anyhow::Result<TextEdit> {
    edit(
        lines,
        TextRange::new(TextSize::try_from(start)?, TextSize::try_from(end)?),
        String::new(),
    )
}

pub(super) fn remove_item(
    root: &SyntaxNode,
    text: &str,
    lines: &LineIndex,
    range: TextRange,
) -> anyhow::Result<Vec<TextEdit>> {
    let Some(load) = root
        .children()
        .filter_map(ast::LoadStmt::cast)
        .find(|load| load.items().any(|item| item.syntax().text_range() == range))
    else {
        return Ok(vec![]);
    };
    if load.items().count() == 1 {
        let span = load.syntax().text_range();
        let start = usize::from(span.start());
        let end = usize::from(span.end());
        // Never discard comments inside a load, or leave a dangling semicolon.
        if text[start..end].contains('#')
            || !text[..start].rsplit('\n').next().unwrap().trim().is_empty()
        {
            return Ok(vec![]);
        }
        let tail = &text[end..];
        let line = tail.split_inclusive('\n').next().unwrap_or_default();
        if line.trim().is_empty() {
            return Ok(vec![removal(lines, start, end + line.len())?]);
        }
        if line.trim_start().starts_with('#') {
            return Ok(vec![removal(lines, start, end)?]);
        }
        return Ok(vec![]);
    }

    let start = usize::from(range.start());
    let end = usize::from(range.end());
    if text[start..end].contains('#') {
        return Ok(vec![]);
    }
    let commas = load
        .syntax()
        .children_with_tokens()
        .filter(|t| t.kind() == T![,])
        .map(|t| t.text_range());
    let next = commas.clone().find(|comma| comma.start() >= range.end());
    let previous = commas
        .take_while(|comma| comma.end() <= range.start())
        .last();
    if let Some(comma) = next {
        let after = usize::from(comma.end());
        if text[end..after - 1].trim().is_empty() {
            let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
            let line_tail = text[after..]
                .split_inclusive('\n')
                .next()
                .unwrap_or_default();
            if text[line_start..start].trim().is_empty() && line_tail.trim().is_empty() {
                return Ok(vec![removal(lines, line_start, after + line_tail.len())?]);
            }
            let rest = text[after..].trim_start_matches([' ', '\t']);
            return Ok(vec![removal(lines, start, text.len() - rest.len())?]);
        }
    }
    if let Some(comma) = previous {
        let before = usize::from(comma.start());
        if text[before + 1..start].trim().is_empty() {
            return Ok(vec![removal(lines, before, end)?]);
        }
    }
    Ok(vec![])
}

#[derive(Default)]
struct Imports {
    multiline: bool,
    items: BTreeMap<(bool, String), String>,
}

impl Imports {
    fn render(self, module: &str, newline: &str) -> String {
        let items = self.items.into_values().collect::<Vec<_>>();
        if !self.multiline {
            return format!("load({module}, {})", items.join(" ").trim_end_matches(','));
        }
        let mut result = format!("load({newline}    {module},{newline}");
        for item in items {
            for line in item.lines() {
                result.push_str("    ");
                result.push_str(line);
                result.push_str(newline);
            }
        }
        result.push(')');
        result
    }
}

// Split the trivia between bindings. Inline comments belong to the preceding
// binding, standalone comment lines to the next one. Reject ambiguous layouts.
fn gap(raw: &str) -> Option<(&str, Vec<&str>)> {
    let mut lines = raw.split('\n');
    let first = lines.next()?.trim();
    let rest = first.strip_prefix(',').unwrap_or(first).trim_start();
    if !rest.is_empty() && !rest.starts_with('#') {
        return None;
    }
    let mut leading = Vec::new();
    let mut lines = lines.peekable();
    while let Some(line) = lines.next() {
        let line = line.trim();
        if line.starts_with('#') {
            leading.push(line);
        } else if !line.is_empty() || lines.peek().is_some() {
            return None;
        }
    }
    Some((rest, leading))
}

fn organize_group(group: Vec<ast::LoadStmt>, text: &str, newline: &str) -> Option<String> {
    let mut modules = BTreeMap::<String, Imports>::new();
    let mut bindings = BTreeMap::new();
    for load in group {
        let span = load.syntax().text_range();
        let module = load.module()?;
        let label = module.syntax().text_range();
        let prefix = &text[usize::from(span.start())..usize::from(label.end())];
        let body = &text[std::ops::Range::<usize>::from(span)];
        if prefix.contains('#')
            || body.contains("# keep")
            || body.contains("buildifier:")
            || body.contains("# type:")
        {
            return None;
        }
        let module = module.syntax().text().to_string();
        let entries = modules.entry(module.clone()).or_default();
        entries.multiline |= body.contains('\n');
        let mut items = load.items().peekable();
        let first = items.peek()?.syntax().text_range().start();
        let (module_comment, mut leading) =
            gap(&text[usize::from(label.end())..usize::from(first)])?;
        if !module_comment.is_empty() {
            return None;
        }
        while let Some(item) = items.next() {
            let name = match &item {
                ast::LoadItem::Direct(d) => ast::String::cast(d.name()?)?.value()?.to_string(),
                ast::LoadItem::Aliased(a) => a.alias()?.syntax().text().to_string(),
            };
            let range = item.syntax().text_range();
            let raw = &text[std::ops::Range::<usize>::from(range)];
            if raw.contains(['#', '\n']) {
                return None;
            }
            let end = usize::from(range.end());
            let next = items.peek().map_or(usize::from(span.end()) - 1, |node| {
                usize::from(node.syntax().text_range().start())
            });
            let (inline, following) = gap(&text[end..next])?;
            let mut value = String::new();
            for comment in leading {
                value.push_str(comment);
                value.push('\n');
            }
            leading = following;
            value.push_str(raw);
            value.push(',');
            if !inline.is_empty() {
                value.push_str("  ");
                value.push_str(inline);
            }
            if let Some((old_module, old_value)) =
                bindings.insert(name.clone(), (module.clone(), value.clone()))
            {
                if old_module != module || old_value != value || value.contains('#') {
                    return None;
                }
            }
            entries
                .items
                .insert((matches!(item, ast::LoadItem::Aliased(_)), name), value);
        }
        if !leading.is_empty() {
            return None;
        }
    }
    Some(
        modules
            .into_iter()
            .map(|(module, imports)| imports.render(&module, newline))
            .collect::<Vec<_>>()
            .join(newline),
    )
}

pub(super) fn organize(
    root: &SyntaxNode,
    text: &str,
    lines: &LineIndex,
) -> anyhow::Result<Vec<TextEdit>> {
    let mut groups: Vec<Vec<ast::LoadStmt>> = Vec::new();
    for load in root.children().filter_map(ast::LoadStmt::cast) {
        let span = load.syntax().text_range();
        let start = usize::from(span.start());
        let end = usize::from(span.end());
        if !text[..start].rsplit('\n').next().unwrap().is_empty()
            || !text[end..].split('\n').next().unwrap().trim().is_empty()
        {
            continue;
        }
        if let Some(group) = groups.last_mut()
            && let Some(prev) = group.last()
            && matches!(
                &text[usize::from(prev.syntax().text_range().end())..start],
                "\n" | "\r\n"
            )
        {
            group.push(load);
        } else {
            groups.push(vec![load]);
        }
    }
    let mut edits = Vec::new();
    for group in groups {
        let range = group[0]
            .syntax()
            .text_range()
            .cover(group.last().unwrap().syntax().text_range());
        // Preserve the association of a preceding comment or directive.
        if text[..usize::from(range.start())]
            .lines()
            .next_back()
            .is_some_and(|line| line.trim_start().starts_with('#'))
        {
            continue;
        }
        let old = &text[std::ops::Range::<usize>::from(range)];
        let newline = if old.contains("\r\n") { "\r\n" } else { "\n" };
        let Some(new) = organize_group(group, text, newline) else {
            continue;
        };
        if new != old {
            edits.push(edit(lines, range, new)?);
        }
    }
    Ok(edits)
}

#[cfg(test)]
mod tests {
    use starpls_syntax::parse_module;

    use super::*;
    use crate::utils;

    #[test]
    fn remove_loads_preserves_comments_and_separators() {
        for (text, expected) in [
            ("load(':m.bzl', 'a')\r\nx = 1", "x = 1"),
            ("load(':m.bzl', 'a')  # note\n", "  # note\n"),
            ("load(':m.bzl', 'a', 'b')", "load(':m.bzl', 'b')"),
            (
                "load(':m.bzl', 'a', # note\n    'b',\n)",
                "load(':m.bzl', # note\n    'b',\n)",
            ),
            (
                "load(\n    ':m.bzl',\n    'a',\n    'b',\n)",
                "load(\n    ':m.bzl',\n    'b',\n)",
            ),
        ] {
            let root = parse_module(text, &mut |_| panic!("invalid fixture")).syntax();
            let load = root.children().find_map(ast::LoadStmt::cast).unwrap();
            let range = load.items().next().unwrap().syntax().text_range();
            let lines = LineIndex::new(text);
            let mut output = text.to_owned();
            for edit in remove_item(&root, text, &lines, range).unwrap() {
                output.replace_range(
                    utils::text_range(&lines, edit.range).unwrap(),
                    &edit.new_text,
                );
            }
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn merge_preserves_binding_comments_and_line_endings() {
        let input = "load(':m', 'z')\r\nload(\r\n    ':m',\r\n    # alias\r\n    a = 'x',  # why\r\n    'b',\r\n)";
        let expected =
            "load(\r\n    ':m',\r\n    'b',\r\n    'z',\r\n    # alias\r\n    a = 'x',  # why\r\n)";
        let organize_text = |text: &str| {
            let root = parse_module(text, &mut |_| panic!("invalid fixture")).syntax();
            organize(&root, text, &LineIndex::new(text)).unwrap()
        };
        let edits = organize_text(input);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].new_text, expected);
        assert!(organize_text(expected).is_empty());
    }

    #[test]
    fn organize_respects_comments_conflicts_and_code_boundaries() {
        for text in [
            "load(':m', 'z')\n# keep\nload(':m', 'a')",
            "# keep\nload(':m', 'z')\nload(':m', 'a')",
            "load(':m', 'z')\nx = z\nload(':m', 'a')",
            "load(':z', 'x')\nload(':a', 'x')",
            "load(':m', 'z')  # keep\nload(':m', 'a')",
            "load(':m',\n    'z',  # keep\n    'a',\n)",
            "load(':m',\n    'z',\n    'a',\n    # orphan\n)",
            "load(':m',  # module note\n    'z',\n    'a',\n)",
            "load(':m',\n    'z',\n\n    'a',\n)",
        ] {
            let root = parse_module(text, &mut |_| panic!("invalid fixture")).syntax();
            assert!(
                organize(&root, text, &LineIndex::new(text))
                    .unwrap()
                    .is_empty(),
                "{text}"
            );
        }
    }
}
