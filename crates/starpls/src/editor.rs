use lsp_types::*;
use starpls_ide::FilePosition;
use starpls_ide::LocationLink as Link;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};
use starpls_syntax::parse_module;
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;

use crate::convert;
use crate::server::ServerSnapshot;
use crate::utils;

pub const TYPES: [&str; 4] = ["function", "variable", "property", "parameter"];

fn document(
    s: &ServerSnapshot,
    doc: &TextDocumentIdentifier,
) -> anyhow::Result<(starpls_common::FileId, String)> {
    let path = convert::path_buf_from_url(&doc.uri)?;
    let docs = s.document_manager.read();
    let id = docs
        .lookup_by_path_buf(&path)
        .ok_or_else(|| anyhow::anyhow!("unknown document"))?;
    Ok((
        id,
        docs.get(id)
            .ok_or_else(|| anyhow::anyhow!("document closed"))?
            .contents
            .clone(),
    ))
}
pub fn hints(s: &ServerSnapshot, p: InlayHintParams) -> anyhow::Result<Option<Vec<InlayHint>>> {
    let (id, text) = document(s, &p.text_document)?;
    let index = line_index::LineIndex::new(&text);
    let offsets = utils::text_range(&index, p.range)?;
    if offsets.start > offsets.end {
        return Ok(None);
    }
    let span = TextRange::new(
        TextSize::try_from(offsets.start)?,
        TextSize::try_from(offsets.end)?,
    );
    let mut hints = s
        .analysis_snapshot
        .hints(id, span)?
        .into_iter()
        .filter_map(|h| {
            let range = convert::lsp_range_from_text_range(h.range, &index)?;
            let position = if h.parameter { range.start } else { range.end };
            if position < p.range.start || position > p.range.end {
                return None;
            }
            Some(InlayHint {
                position,
                label: InlayHintLabel::String(h.label),
                kind: Some(if h.parameter {
                    InlayHintKind::PARAMETER
                } else {
                    InlayHintKind::TYPE
                }),
                padding_right: Some(h.parameter),
                padding_left: None,
                text_edits: None,
                tooltip: None,
                data: None,
            })
        })
        .collect::<Vec<_>>();
    hints.sort_by_key(|h| h.position);
    Ok(Some(hints))
}
pub fn tokens(
    s: &ServerSnapshot,
    p: SemanticTokensParams,
) -> anyhow::Result<Option<SemanticTokensResult>> {
    let (id, text) = document(s, &p.text_document)?;
    let index = line_index::LineIndex::new(&text);
    let mut prev = Position::default();
    let mut data = vec![];
    for (range, kind) in s.analysis_snapshot.highlights(id)? {
        let Some(r) = convert::lsp_range_from_text_range(range, &index) else {
            continue;
        };
        if r.start < prev || r.start.line != r.end.line || r.start == r.end {
            continue;
        }
        let delta_line = r.start.line - prev.line;
        data.push(SemanticToken {
            delta_line,
            delta_start: if delta_line == 0 {
                r.start.character - prev.character
            } else {
                r.start.character
            },
            length: r.end.character - r.start.character,
            token_type: TYPES.iter().position(|k| *k == kind).unwrap() as u32,
            token_modifiers_bitset: 0,
        });
        prev = r.start;
    }
    Ok(Some(SemanticTokensResult::Tokens(SemanticTokens {
        result_id: None,
        data,
    })))
}
pub fn links(
    s: &ServerSnapshot,
    p: DocumentLinkParams,
) -> anyhow::Result<Option<Vec<DocumentLink>>> {
    let (id, text) = document(s, &p.text_document)?;
    let index = line_index::LineIndex::new(&text);
    let root = parse_module(&text, &mut |_| {}).syntax();
    let mut links = vec![];
    for token in root
        .descendants_with_tokens()
        .filter_map(|el| el.into_token())
        .filter_map(ast::String::cast)
    {
        if s.cancelled() {
            return Ok(None);
        }
        let Some(value) = token.value() else { continue };
        if !value.starts_with(['@', ':', '/'])
            && !token
                .syntax()
                .parent_ancestors()
                .any(|n| ast::LoadStmt::can_cast(n.kind()))
            && !p.text_document.uri.as_str().contains("MODULE.bazel")
        {
            continue;
        }
        let span = token.syntax().text_range();
        let Some(range) = convert::lsp_range_from_text_range(span, &index) else {
            continue;
        };
        let Some(link) = s
            .analysis_snapshot
            .goto_definition(FilePosition {
                file_id: id,
                pos: span.start() + TextSize::from(1),
            })?
            .and_then(|v| v.into_iter().next())
        else {
            continue;
        };
        let path = match link {
            Link::Local { target_file_id, .. } => {
                s.document_manager.read().lookup_by_file_id(target_file_id)
            }
            Link::External { target_path, .. } => target_path,
        };
        links.push(DocumentLink {
            range,
            target: Some(convert::uri_from_path(path)?),
            tooltip: None,
            data: None,
        });
    }
    Ok(Some(links))
}

pub fn formatting(
    s: &ServerSnapshot,
    p: DocumentFormattingParams,
) -> anyhow::Result<Option<Vec<TextEdit>>> {
    use std::io::Write;
    use std::process::Command;
    use std::process::Stdio;
    let Some(executable) = &s.config.args.buildifier_path else {
        return Ok(None);
    };
    let path = convert::path_buf_from_url(&p.text_document.uri)?;
    if crate::bazelrc::is_rc(&path) {
        return Ok(None);
    }
    let (_, text) = document(s, &p.text_document)?;
    let mut child = Command::new(executable)
        .arg("-mode=fix")
        .arg(format!("-path={}", path.display()))
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let output = std::thread::scope(|scope| -> std::io::Result<_> {
        let bytes = text.as_bytes();
        let writer = scope.spawn(move || input.write_all(bytes));
        let out = child.wait_with_output()?;
        writer.join().unwrap()?;
        Ok(out)
    })?;
    anyhow::ensure!(
        output.status.success(),
        "Buildifier failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut replacement = String::from_utf8(output.stdout)?;
    if text.contains("\r\n") {
        replacement = replacement.replace("\r\n", "\n").replace('\n', "\r\n")
    }
    if text == replacement {
        return Ok(Some(vec![]));
    }
    let span = TextRange::new(0.into(), TextSize::try_from(text.len())?);
    Ok(
        convert::lsp_range_from_text_range(span, &line_index::LineIndex::new(&text))
            .map(|r| vec![TextEdit::new(r, replacement)]),
    )
}
