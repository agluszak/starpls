pub(crate) mod configs;
pub(crate) mod syntax;
use std::path::Path;
use std::sync::Arc;

use line_index::LineIndex;
use lsp_types::CompletionItem;
use lsp_types::CompletionItemKind;
use lsp_types::CompletionTextEdit;
use lsp_types::Documentation;
use lsp_types::Hover;
use lsp_types::HoverContents;
use lsp_types::MarkupContent;
use lsp_types::MarkupKind;
use lsp_types::TextDocumentPositionParams;
use lsp_types::TextEdit;
use parking_lot::Mutex;
use starpls_bazel::client::BazelClient;
use starpls_bazel::flags::FlagCollection;
use starpls_bazel::flags::FlagInfo;

use crate::convert;
use crate::event_loop::Task;
use crate::server::Server;
use crate::utils;

pub(crate) fn is_rc(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s == "bazelrc" || s.ends_with(".bazelrc"))
}

struct Catalog {
    pin: Option<String>,
    version: String,
    flags: FlagCollection,
}

#[derive(Default)]
pub(crate) struct Flags(Mutex<Option<Arc<Catalog>>>);

impl Flags {
    fn load(&self, client: &dyn BazelClient) -> anyhow::Result<Arc<Catalog>> {
        let pin = std::env::current_dir()?
            .ancestors()
            .find_map(|dir| std::fs::read_to_string(dir.join(".bazelversion")).ok());
        let mut cache = self.0.lock();
        if let Some(catalog) = cache.as_ref().filter(|c| c.pin == pin) {
            return Ok(catalog.clone());
        }
        let (version, flags) = client.flags()?;
        let catalog = Arc::new(Catalog {
            pin,
            version,
            flags,
        });
        *cache = Some(catalog.clone());
        Ok(catalog)
    }
}

fn documentation(flag: &FlagInfo, version: &str) -> MarkupContent {
    let mut value = format!(
        "**--{}** · {version}\n\n{}",
        flag.name,
        flag.documentation()
    );
    if let Some(default) = &flag.default_value {
        value.push_str(&format!("\n\nDefault `{default}`"));
    }
    if !flag.enum_values.is_empty() {
        value.push_str(&format!("\n\nValues: {}", flag.enum_values.join(", ")));
    }
    if let Some(warning) = &flag.deprecation_warning {
        value.push_str(&format!("\n\n{warning}"));
    }
    MarkupContent {
        kind: MarkupKind::Markdown,
        value,
    }
}

impl Catalog {
    fn respond(
        &self,
        text: &str,
        position: lsp_types::Position,
        hover: bool,
        lazy: bool,
        workspace: Option<(&crate::workspace::Workspace, &std::path::Path)>,
    ) -> anyhow::Result<serde_json::Value> {
        let lines = LineIndex::new(text);
        let cursor = utils::text_offset(&lines, position)?;
        let parsed = syntax::parse(text);
        let Some(line) = parsed
            .iter()
            .find(|line| line.words[0].start <= cursor && cursor <= line.end)
        else {
            return Ok(serde_json::Value::Null);
        };
        let command = line.command();
        let word = line
            .words
            .iter()
            .skip(1)
            .find(|w| w.start <= cursor && cursor <= w.end);
        let mut start = word.map_or(cursor, |w| w.start);
        if matches!(text.as_bytes().get(start), Some(b'"' | b'\'')) {
            start += 1;
        }
        let Some(prefix) = text.get(start..cursor) else {
            return Ok(serde_json::Value::Null);
        };
        if !hover && let Some((flag, value)) = prefix.split_once('=') {
            let value = value.strip_prefix(['\'', '"']).unwrap_or(value);
            let value_start = cursor - value.len();
            let value_end = word.map_or(cursor, |w| w.end);
            let raw = &text[value_start..value_end];
            let end = value_start + raw.trim_end_matches(['\'', '"']).len();
            let values = self
                .flags
                .flag_infos
                .iter()
                .find(|f| Some(f.name.as_str()) == flag.strip_prefix("--"))
                .map(|f| f.enum_values.as_slice())
                .unwrap_or_default();
            let mut labels = std::collections::BTreeSet::new();
            labels.extend(values.iter().map(String::as_str));
            if let Some((ws, path)) = workspace
                && flag == "--config"
            {
                labels.extend(
                    configs::ordered(ws, path)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|(_, c)| c.definition)
                        .map(|(_, c)| c.name.as_str()),
                );
            }
            let range = convert::lsp_range_from_text_range(
                starpls_syntax::TextRange::new((value_start as u32).into(), (end as u32).into()),
                &lines,
            );
            return Ok(serde_json::json!(labels
                .into_iter()
                .filter(|v| v.starts_with(value))
                .map(|v| serde_json::json!({"label":v,"textEdit":{"range":range,"newText":v}}))
                .collect::<Vec<_>>()));
        }
        if !prefix.is_empty() && !prefix.starts_with('-') {
            return Ok(serde_json::Value::Null);
        }
        let end = start
            + text[start..]
                .find(|c: char| c.is_whitespace() || matches!(c, '=' | '"' | '\'' | '#'))
                .unwrap_or(text.len() - start);
        let range = convert::lsp_range_from_text_range(
            starpls_syntax::TextRange::new((start as u32).into(), (end as u32).into()),
            &lines,
        );
        let mut items = Vec::new();
        if !hover
            && prefix.starts_with("--//")
            && let Some((ws, _)) = workspace
        {
            for target in ws
                .files
                .values()
                .flat_map(|f| &f.targets)
                .filter(|t| t.kind.ends_with("_flag") || t.kind.ends_with("_setting"))
            {
                let name = format!("--{}", target.label);
                if name.starts_with(prefix) {
                    items.push(CompletionItem {
                        label: name.clone(),
                        text_edit: range.map(|r| {
                            CompletionTextEdit::Edit(TextEdit::new(
                                r,
                                if text[end..].starts_with('=') {
                                    name.clone()
                                } else {
                                    format!("{name}=")
                                },
                            ))
                        }),
                        ..Default::default()
                    });
                }
            }
        }
        for flag in &self.flags.flag_infos {
            if !flag
                .commands
                .iter()
                .any(|c| c == command || (matches!(command, "common" | "always") && c != "startup"))
            {
                continue;
            }
            for negative in [false, true] {
                if negative && !flag.has_negative_flag() {
                    continue;
                }
                let name = format!("--{}{}", if negative { "no" } else { "" }, flag.name);
                if hover {
                    if text[start..end].split('=').next() == Some(&name) {
                        return Ok(serde_json::to_value(Hover {
                            contents: HoverContents::Markup(documentation(flag, &self.version)),
                            range,
                        })?);
                    }
                } else if name.starts_with(prefix) {
                    let mut replacement = name.clone();
                    if flag.requires_value() && !text[end..].starts_with('=') {
                        replacement.push('=');
                    }
                    items.push(CompletionItem {
                        label: name,
                        kind: Some(CompletionItemKind::PROPERTY),
                        data: lazy
                            .then(|| serde_json::json!({"flag":flag.name,"version":self.version})),
                        documentation: (!lazy).then(|| {
                            Documentation::MarkupContent(documentation(flag, &self.version))
                        }),
                        text_edit: range.map(|range| {
                            CompletionTextEdit::Edit(TextEdit::new(range, replacement))
                        }),
                        ..Default::default()
                    });
                }
            }
        }
        if hover {
            Ok(serde_json::Value::Null)
        } else {
            Ok(serde_json::to_value(items)?)
        }
    }
}

impl Server {
    // Keep rc requests independent of Salsa. Waiting for Bazel with a live
    // analysis snapshot would block subsequent Starlark edits.
    pub(crate) fn handle_bazelrc(&self, req: &lsp_server::Request) -> bool {
        let resolve =
            req.method == "completionItem/resolve" && req.params.pointer("/data/flag").is_some();
        if !resolve
            && !req
                .params
                .pointer("/textDocument/uri")
                .and_then(|u| u.as_str())
                .is_some_and(|uri| is_rc(Path::new(uri)))
        {
            return false;
        }
        let lazy = self.config.lazy_docs();
        let method = req.method.clone();
        let workspace = self.workspace.clone();
        let id = req.id.clone();
        let hover = req.method == "textDocument/hover";
        let flags = self.flags.clone();
        let client = self.bazel_client.clone();
        let docs = self.document_manager.clone();
        let params = req.params.clone();
        let completion = req.method == "textDocument/completion";
        let token = Arc::downgrade(&self.requests[&id]);
        self.flag_worker.spawn(move || {
            if token.strong_count() == 0 {
                return Task::ResponseReady(lsp_server::Response::new_ok(id, ()));
            }
            let result = (|| -> anyhow::Result<_> {
                if resolve {
                    let mut item: CompletionItem = serde_json::from_value(params)?;
                    let catalog = flags.load(&*client)?;
                    if let Some(data) = &item.data
                        && data["version"] == catalog.version
                        && let Some(flag) = catalog
                            .flags
                            .flag_infos
                            .iter()
                            .find(|f| data["flag"] == f.name)
                    {
                        item.documentation = Some(Documentation::MarkupContent(documentation(
                            flag,
                            &catalog.version,
                        )));
                    }
                    return Ok(serde_json::to_value(item)?);
                }
                let uri: lsp_types::Uri =
                    serde_json::from_value(params["textDocument"]["uri"].clone())?;
                let path = convert::path_buf_from_url(&uri)?;
                let text = {
                    let docs = docs.read();
                    let Some(doc) = docs.lookup_by_path_buf(&path).and_then(|id| docs.get(id))
                    else {
                        return Ok(serde_json::Value::Null);
                    };
                    doc.contents.clone()
                };
                if let Some(value) = configs::request(&workspace, &path, &text, &method, &params)? {
                    return Ok(value);
                }
                if !hover && !completion {
                    return Ok(serde_json::Value::Null);
                }
                let params: TextDocumentPositionParams = serde_json::from_value(params)?;
                flags.load(&*client)?.respond(
                    &text,
                    params.position,
                    hover,
                    lazy,
                    Some((&workspace, &path)),
                )
            })();
            Task::ResponseReady(match result {
                Ok(value) => lsp_server::Response::new_ok(id, value),
                Err(err) => lsp_server::Response::new_err(
                    id,
                    lsp_server::ErrorCode::RequestFailed as i32,
                    err.to_string(),
                ),
            })
        });
        true
    }
}

#[test]
fn command_scoped_flag_edits_and_hover() {
    use lsp_types::Position;
    let catalog = Catalog {
        pin: None,
        version: "bazel 9.4.0".into(),
        flags: FlagCollection {
            flag_infos: vec![
                FlagInfo {
                    name: "jobs".into(),
                    requires_value: Some(true),
                    documentation: Some("Concurrent jobs".into()),
                    commands: vec!["build".into()],
                    ..Default::default()
                },
                FlagInfo {
                    name: "keep_going".into(),
                    commands: vec!["build".into()],
                    has_negative_flag: Some(true),
                    ..Default::default()
                },
            ],
        },
    };
    let text = "build:linux --jo\nstartup --jo\ncommon --nokeep\nbuild --jobs=42\n# build --jo";
    let at = |line, col| {
        catalog
            .respond(text, Position::new(line, col), false, false, None)
            .unwrap()
    };
    let result = at(0, 16);
    assert_eq!(result[0]["textEdit"]["newText"], "--jobs=");
    assert_eq!(result[0]["textEdit"]["range"]["start"]["character"], 12);
    assert!(at(1, 12).as_array().unwrap().is_empty());
    assert_eq!(at(2, 15)[0]["label"], "--nokeep_going");
    assert_eq!(at(3, 10)[0]["textEdit"]["newText"], "--jobs");
    assert!(at(4, 12).is_null());
    let hover = catalog
        .respond(text, Position::new(3, 8), true, false, None)
        .unwrap();
    let doc = hover["contents"]["value"].as_str().unwrap();
    assert!(doc.contains("bazel 9.4.0") && doc.contains("Concurrent jobs"));
}
impl Server {
    pub(crate) fn rc_diagnostics(&self, id: starpls_common::FileId, version: i32, text: String) {
        let flags = self.flags.clone();
        let client = self.bazel_client.clone();
        let workspace = self.workspace.clone();
        let docs = self.document_manager.clone();
        self.flag_worker.spawn(move || {
            let source = docs.read().get(id).map(|d| d.source);
            if !matches!(source,Some(crate::document::DocumentSource::Editor(v)) if v==version) {
                return Task::DiagnosticsReady(vec![]);
            }
            let catalog = flags.load(&*client).ok();
            let path = docs.read().lookup_by_file_id(id);
            let diagnostics = validate(&workspace, &path, &text, catalog.as_deref());
            Task::DiagnosticsReady(vec![(id, version, diagnostics)])
        });
    }
}

fn validate(
    workspace: &crate::workspace::Workspace,
    path: &Path,
    text: &str,
    catalog: Option<&Catalog>,
) -> Vec<lsp_types::Diagnostic> {
    let index = LineIndex::new(text);
    let mut diagnostics = vec![];
    let mut warn = |w: &syntax::Word, message: String, deprecated: bool| {
        if let Some(range) = w.range(&index) {
            diagnostics.push(lsp_types::Diagnostic {
                range,
                source: Some("starpls".into()),
                severity: Some(lsp_types::DiagnosticSeverity::WARNING),
                message,
                tags: deprecated.then(|| vec![lsp_types::DiagnosticTag::DEPRECATED]),
                ..Default::default()
            });
        }
    };

    let entries = configs::ordered(workspace, path);
    for line in syntax::parse(text) {
        let first = &line.words[0];
        if line.unterminated {
            warn(
                line.words.last().unwrap(),
                "Unterminated quote".into(),
                false,
            );
        }
        if let Some(import) = line.import() {
            if let Err(reason) = &entries {
                warn(import, reason.clone(), false);
            }
            if line.command() == "import"
                && !configs::import_path(&workspace.root, &import.value).is_file()
            {
                warn(import, "Imported file does not exist".into(), false);
            }
            continue;
        }
        if let Some(name) = line.config()
            && let Ok(entries) = &entries
            && let Err(reason) = configs::expand(entries, name, line.command())
        {
            warn(first, reason, false);
        }
        let Some(catalog) = catalog else { continue };
        let command = line.command();
        if !matches!(command, "common" | "always")
            && !catalog
                .flags
                .flag_infos
                .iter()
                .any(|f| f.commands.iter().any(|c| c == command))
        {
            warn(
                first,
                format!("Unknown command {command} in {}", catalog.version),
                false,
            );
            continue;
        }
        for w in line.words.iter().skip(1) {
            let Some(name) = w.value.split('=').next().and_then(|v| v.strip_prefix("--")) else {
                continue;
            };
            if name.is_empty() || name.contains(['/', '@', ':']) {
                continue;
            }
            let Some(flag) = catalog.flags.flag_infos.iter().find(|f| {
                f.name == name
                    || (f.has_negative_flag() && name.strip_prefix("no") == Some(&f.name))
            }) else {
                warn(
                    w,
                    format!("Unknown flag --{name} in {}", catalog.version),
                    false,
                );
                continue;
            };
            if !matches!(command, "common" | "always")
                && !flag.commands.iter().any(|c| c == command)
            {
                warn(
                    w,
                    format!(
                        "--{name} is unavailable for {command} in {}",
                        catalog.version
                    ),
                    false,
                );
            }
            if let Some(msg) = flag.deprecation_warning.as_ref().filter(|s| !s.is_empty()) {
                warn(w, msg.clone(), true);
            }
        }
    }

    diagnostics
}
