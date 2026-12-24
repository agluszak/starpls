use std::collections::BTreeMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use line_index::LineIndex;
use lsp_types::Location;
use lsp_types::Position;
use lsp_types::Range;
use serde_json::json;
use serde_json::Value;

use super::syntax::Line;
use crate::convert;
use crate::workspace::Workspace;

pub(crate) fn import_path(root: &Path, value: &str) -> PathBuf {
    root.join(value.replacen("%workspace%", &root.to_string_lossy(), 1))
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Config {
    pub(super) name: String,
    import: Option<String>,
    range: Range,
    pub(super) definition: bool,
    options: Vec<String>,
    command: String,
}
pub(crate) fn configs(lines: &[Line], index: &LineIndex, text: &str) -> Vec<Config> {
    let mut out = vec![];
    for line in lines {
        if let Some(word) = line.import() {
            if let Some(range) = word.range(index) {
                out.push(Config {
                    name: String::new(),
                    import: Some(word.value.clone()),
                    range,
                    definition: false,
                    options: vec![],
                    command: line.command().into(),
                });
            }
            continue;
        }
        for (i, w) in line.words.iter().enumerate() {
            let name = if i == 0 {
                line.config()
            } else if line.words[i - 1].value == "--config" {
                Some(w.value.as_str())
            } else {
                w.value.strip_prefix("--config=")
            };
            let Some(name) = name.filter(|n| !n.is_empty()) else {
                continue;
            };
            let Some(mut range) = w.range(index) else {
                continue;
            };
            let raw = &text[w.start..w.end];
            let suffix = raw.trim_end_matches(['\'', '"']);
            if range.start.line != range.end.line || !suffix.ends_with(name) {
                continue;
            }
            range.end.character -= (raw.len() - suffix.len()) as u32;
            range.start.character = range.end.character - name.encode_utf16().count() as u32;
            out.push(Config {
                name: name.into(),
                import: None,
                range,
                definition: i == 0,
                command: line.command().into(),
                options: if i == 0 {
                    line.words.iter().skip(1).map(|w| w.value.clone()).collect()
                } else {
                    vec![]
                },
            });
        }
    }
    out
}
// Expand imports at their position in the file. A standalone rc has its own scope.
pub(super) fn ordered<'a>(
    ws: &'a Workspace,
    path: &Path,
) -> Result<Vec<(&'a Path, &'a Config)>, String> {
    fn walk<'a>(
        ws: &'a Workspace,
        path: &Path,
        stack: &mut HashSet<PathBuf>,
        out: &mut Vec<(&'a Path, &'a Config)>,
        budget: &mut usize,
    ) -> Result<(), String> {
        let Some((file, info)) = ws.files.get_key_value(path) else {
            return Ok(());
        };
        if stack.len() >= 64 || *budget == 0 {
            return Err("Import expansion limit reached".into());
        }
        *budget -= 1;
        if !stack.insert(file.clone()) {
            return Err(format!("Import cycle at {}", file.display()));
        }
        for c in &info.configs {
            if let Some(import) = &c.import {
                walk(ws, &import_path(&ws.root, import), stack, out, budget)?;
            } else {
                out.push((file.as_path(), c));
            }
        }
        stack.remove(file);
        Ok(())
    }
    let mut entries = vec![];
    let root = ws.root.join(".bazelrc");
    let result = walk(ws, &root, &mut HashSet::new(), &mut entries, &mut 4096);
    if path == root || entries.iter().any(|(file, _)| *file == path) {
        result?
    } else {
        entries.clear();
        walk(ws, path, &mut HashSet::new(), &mut entries, &mut 4096)?;
    }
    Ok(entries)
}
pub(super) fn expand(
    entries: &[(&Path, &Config)],
    name: &str,
    command: &str,
) -> Result<Vec<String>, String> {
    fn visit(
        entries: &[(&Path, &Config)],
        name: &str,
        command: &str,
        seen: &mut HashSet<String>,
        out: &mut Vec<String>,
        budget: &mut usize,
    ) -> Result<(), String> {
        if seen.len() >= 64 || *budget == 0 {
            return Err("Configuration expansion limit reached".into());
        }
        *budget -= 1;
        if !seen.insert(name.into()) {
            return Err(format!("Configuration cycle at --config={name}"));
        }
        let commands = ["always", "common", "build", "test", command];
        for (i, scope) in commands.iter().enumerate() {
            if commands[..i].contains(scope) {
                continue;
            }
            if *scope != command
                && !matches!(*scope, "common" | "always")
                && !matches!(
                    (*scope, command),
                    (
                        "build",
                        "test"
                            | "run"
                            | "coverage"
                            | "aquery"
                            | "cquery"
                            | "info"
                            | "fetch"
                            | "clean"
                            | "mobile-install"
                    ) | ("test", "coverage")
                )
            {
                continue;
            }
            for c in entries
                .iter()
                .map(|(_, c)| *c)
                .filter(|c| c.definition && c.name == name && c.command == *scope)
            {
                let mut args = c.options.iter();
                while let Some(arg) = args.next() {
                    if let Some(child) = arg.strip_prefix("--config=").or_else(|| {
                        if arg == "--config" {
                            args.next().map(String::as_str)
                        } else {
                            None
                        }
                    }) {
                        visit(entries, child, command, seen, out, budget)?;
                    } else {
                        out.push(arg.clone());
                    }
                }
            }
        }
        seen.remove(name);
        Ok(())
    }
    let mut out = vec![];
    visit(
        entries,
        name,
        command,
        &mut HashSet::new(),
        &mut out,
        &mut 512,
    )?;
    Ok(out)
}

pub(super) fn request(
    ws: &Workspace,
    path: &Path,
    text: &str,
    method: &str,
    params: &Value,
) -> anyhow::Result<Option<Value>> {
    let lines = super::syntax::parse(text);
    let index = LineIndex::new(text);
    let mut links = vec![];
    for line in &lines {
        if let Some(w) = line.import()
            && let Some(range) = w.range(&index)
        {
            let target = import_path(&ws.root, &w.value);
            if target.is_file() {
                links.push(json!({"range":range,"target":convert::uri_from_path(target)?}));
            }
        }
    }
    if method == "textDocument/documentLink" {
        return Ok(Some(json!(links)));
    }
    let Some(pos) = params.get("position") else {
        return Ok(None);
    };
    let pos: Position = serde_json::from_value(pos.clone())?;
    if method == "textDocument/definition" {
        for link in links {
            let range: Range = serde_json::from_value(link["range"].clone())?;
            if range.start <= pos && pos <= range.end {
                return Ok(Some(
                    json!([{"uri":link["target"],"range":Range::default()}]),
                ));
            }
        }
    }
    if method == "textDocument/completion" {
        return Ok(None);
    }
    let local = configs(&lines, &index, text);
    let Some(c) = local
        .iter()
        .find(|c| c.range.start <= pos && pos <= c.range.end)
    else {
        return Ok(None);
    };
    let entries = ordered(ws, path).map_err(anyhow::Error::msg)?;
    if method == "textDocument/hover" {
        let preview = expand(&entries, &c.name, &c.command)
            .map(|args| args.join(" "))
            .unwrap_or_else(|e| e);
        return Ok(Some(
            json!({"range":c.range,"contents":{"kind":"plaintext","value":format!("{} --config={}\n{}",c.command,c.name,preview)}}),
        ));
    }
    let mut locations = vec![];
    let mut changes = BTreeMap::<String, Vec<Value>>::new();
    let new = params["newName"].as_str().unwrap_or_default();
    if method == "textDocument/rename"
        && (new.is_empty()
            || !new
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || entries.iter().any(|(_, v)| v.name == new))
    {
        anyhow::bail!("Invalid or conflicting configuration name");
    }
    let mut visited = HashSet::new();
    for (file, other) in entries {
        if other.name == c.name && visited.insert((file, other.range.start)) {
            let uri = convert::uri_from_path(file)?;
            if method == "textDocument/rename" {
                changes
                    .entry(uri.as_str().into())
                    .or_default()
                    .push(json!({"range":other.range,"newText":new}));
            } else if (method == "textDocument/definition" && other.definition)
                || (method == "textDocument/references"
                    && (!other.definition || params["context"]["includeDeclaration"] == true))
            {
                locations.push(Location::new(uri, other.range));
            }
        }
    }
    Ok(Some(if method == "textDocument/rename" {
        json!({"changes":changes})
    } else {
        json!(locations)
    }))
}

#[test]
fn import_cycles_and_config_precedence() {
    let root = std::env::temp_dir();
    let mut ws = Workspace::new(root.clone());
    let path = root.join(".bazelrc");
    let other = root.join("other.bazelrc");
    let initial = "test:ci --jobs=3\nimport %workspace%/other.bazelrc\ncommon:ci --jobs=1";
    ws.files.insert(
        path.clone(),
        crate::workspace::summarize(&root, &path, initial).unwrap(),
    );
    ws.files.insert(
        other.clone(),
        crate::workspace::summarize(&root, &other, "build:ci --jobs=2").unwrap(),
    );
    assert_eq!(
        expand(&ordered(&ws, &path).unwrap(), "ci", "test").unwrap(),
        ["--jobs=1", "--jobs=2", "--jobs=3"]
    );
    ws.files.insert(
        other.clone(),
        crate::workspace::summarize(&root, &other, "import %workspace%/.bazelrc").unwrap(),
    );
    assert!(ordered(&ws, &path).unwrap_err().contains("Import cycle"));
}
