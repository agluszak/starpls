//! Bazel navigation shared by Starlark labels and Rust imports. Resolve each
//! hop in the repository containing the referring BUILD, including aliases.
use std::path::Path;
use std::path::PathBuf;

use line_index::LineIndex;
use lsp_types::GotoDefinitionParams;
use lsp_types::GotoDefinitionResponse;
use lsp_types::Hover;
use lsp_types::HoverContents;
use lsp_types::Location;
use lsp_types::MarkupContent;
use lsp_types::MarkupKind;
use lsp_types::Position;
use lsp_types::Range;
use starpls_bazel::client::Target;
use starpls_bazel::Label;
use starpls_syntax::ast::AstNode;
use starpls_syntax::ast::AstToken;
use starpls_syntax::ast::{self};
use starpls_syntax::parse_module;

use crate::actions::source;
use crate::convert;
use crate::modules::kw;
use crate::modules::string;
use crate::server::ServerSnapshot;
use crate::utils;
use crate::workspace;

mod rust;

pub(crate) fn is_rust(path: &Path) -> bool {
    path.extension().is_some_and(|s| s == "rs")
}

struct Rule {
    build: PathBuf,
    call: ast::CallExpr,
    name: Range,
    target: Target,
}

fn file(path: &Path) -> Option<Location> {
    if !path.is_file() {
        return None;
    }
    Some(Location::new(
        convert::uri_from_path(path).ok()?,
        Range::default(),
    ))
}

fn link(title: &str, loc: &Location) -> String {
    format!(
        "[{title}]({}#L{})",
        loc.uri.as_str(),
        loc.range.start.line + 1
    )
}

fn build_file(s: &ServerSnapshot, dir: &Path) -> Option<PathBuf> {
    ["BUILD.bazel", "BUILD"]
        .into_iter()
        .map(|n| dir.join(n))
        .find(|p| s.workspace.files.contains_key(p) || p.is_file())
}

fn rules(s: &ServerSnapshot, build: &Path) -> Option<Vec<Rule>> {
    let text = source(s, build).ok()?;
    let lines = LineIndex::new(&text);
    let syntax = parse_module(&text, &mut |_| {}).syntax();
    let repo = s.loader.repo_for_path(build)?;
    let root = s.loader.repo_root(repo);
    let pkg = build
        .parent()?
        .strip_prefix(&root)
        .ok()?
        .to_str()?
        .replace('\\', "/");
    let prefix = if repo.is_empty() {
        String::new()
    } else {
        format!("@@{repo}")
    };
    let mut visibility = None;
    Some(
        syntax
            .children()
            .filter_map(ast::CallExpr::cast)
            .filter_map(|call| {
                let (token, mut target) = starpls_ide::literal_target(&call, &mut visibility)?;
                target.label = format!("{prefix}//{pkg}:{}", target.label);
                let name = convert::lsp_range_from_text_range(token.syntax().text_range(), &lines)?;
                target.location = format!(
                    "{}:{}",
                    build.strip_prefix(&root).ok()?.display(),
                    name.start.line + 1
                );
                if let Some(known) = s.analysis_snapshot.target(&target.label) {
                    target.documentation = known.documentation.clone();
                    target.generator = known.generator.clone();
                }
                Some(Rule {
                    build: build.to_owned(),
                    call,
                    name,
                    target,
                })
            })
            .collect(),
    )
}

fn resolve(s: &ServerSnapshot, from: &Path, text: &str) -> Option<PathBuf> {
    let label = Label::parse(text).ok()?;
    match s.loader.resolve_from(&label, from) {
        Ok(resolved) => resolved.map(|r| r.resolved_path),
        Err(_) => {
            if let Some(repo) = s.loader.repo_for_path(from)
                && s.loader.mapping_pending(repo)
            {
                let _ = s.pending_mapping.set(repo.to_owned());
            }
            None
        }
    }
}

fn lookup(s: &ServerSnapshot, from: &Path, text: &str) -> Option<Rule> {
    let label = Label::parse(text).ok()?;
    let path = resolve(s, from, text)?;
    let mut dir = path.as_path();
    for _ in Path::new(label.target()).components() {
        dir = dir.parent()?;
    }
    let build = build_file(s, dir)?;
    rules(s, &build)?
        .into_iter()
        .find(|r| r.name() == label.target())
}

fn literals(call: &ast::CallExpr, key: &str) -> Vec<String> {
    let Some(value) = starpls_ide::keyword(call, key) else {
        return vec![];
    };
    value
        .syntax()
        .descendants()
        .filter_map(ast::LiteralExpr::cast)
        .filter(|lit| !starpls_ide::is_select_key(lit))
        .filter_map(|lit| string(ast::Expression::Literal(lit)))
        .collect()
}

impl Rule {
    fn name(&self) -> &str {
        self.target.label.rsplit_once(':').unwrap().1
    }
    fn location(&self) -> Option<Location> {
        Some(Location::new(
            convert::uri_from_path(&self.build).ok()?,
            self.name,
        ))
    }
    fn deps(&self) -> Vec<String> {
        ["deps", "proc_macro_deps"]
            .into_iter()
            .flat_map(|key| literals(&self.call, key))
            .collect()
    }
    fn follow(mut self, s: &ServerSnapshot) -> Self {
        let mut seen = std::collections::BTreeSet::new();
        while matches!(
            self.target.kind.as_str(),
            "alias" | "native.alias" | "rust_test"
        ) && seen.len() < 12
            && seen.insert(self.target.label.clone())
        {
            let key = if self.target.kind == "rust_test" {
                "crate"
            } else {
                "actual"
            };
            let Some(other) = kw(&self.call, key).and_then(|l| lookup(s, &self.build, &l)) else {
                break;
            };
            self = other;
        }
        self
    }
    fn crate_name(&self) -> String {
        kw(&self.call, "crate_name").unwrap_or_else(|| self.name().replace('-', "_"))
    }
    fn root(&self, s: &ServerSnapshot) -> Option<PathBuf> {
        if !self.target.kind.starts_with("rust_") && self.target.kind != "cargo_build_script" {
            return None;
        }
        if let Some(label) = kw(&self.call, "crate_root") {
            return resolve(s, &self.build, &label).filter(|p| p.is_file());
        }
        let srcs = literals(&self.call, "srcs");
        let binary = self.target.kind == "rust_binary";
        let names = if binary {
            ["src/main.rs", "main.rs"]
        } else {
            ["src/lib.rs", "lib.rs"]
        };
        let mut candidates = srcs
            .iter()
            .map(String::as_str)
            .filter(|p| is_rust(Path::new(p)) && !p.contains('*'));
        let first = candidates.next();
        let unique = first.filter(|_| candidates.next().is_none());
        unique.into_iter().chain(names).find_map(|p| {
            let path = resolve(s, &self.build, p)?;
            (path.is_file() && self.has_source(s, &path)).then_some(path)
        })
    }

    fn details(&self, s: &ServerSnapshot) -> String {
        let mut text = starpls_ide::target_documentation(&self.target);
        if let Some(version) = kw(&self.call, "version") {
            text.push_str(&format!("\n\nVersion `{version}`"));
        }
        if let Some(loc) = self.location() {
            text.push_str(&format!("\n\n{}", link("BUILD", &loc)));
        }
        if let Some(root) = self.root(s)
            && let Some(loc) = file(&root)
        {
            let path = root
                .strip_prefix(self.build.parent().unwrap())
                .unwrap_or(&root);
            text.push_str(&format!(
                " · crate `{}` · {}",
                self.crate_name(),
                link(&path.display().to_string(), &loc)
            ));
            if let Some(edition) = kw(&self.call, "edition") {
                text.push_str(&format!(" · edition {edition}"));
            }
        }
        let deps = self.deps();
        if !deps.is_empty() {
            text.push_str("\n\n**Direct dependencies**");
            for dep in deps.iter().take(24) {
                text.push_str(&format!("\n- `{dep}`"));
            }
            if deps.len() > 24 {
                text.push_str(&format!("\n- … and {} more", deps.len() - 24));
            }
        }
        text
    }
}

fn label_at(s: &ServerSnapshot, path: &Path, pos: Position) -> Option<(String, Range)> {
    if !workspace::is_source(path) && !crate::modules::is_module(path) {
        return None;
    }
    let text = source(s, path).ok()?;
    let lines = LineIndex::new(&text);
    let offset = utils::text_offset(&lines, pos).ok()?.try_into().ok()?;
    let syntax = parse_module(&text, &mut |_| {}).syntax();
    let token = ast::String::cast(syntax.token_at_offset(offset).right_biased()?)?;
    let value = token.value()?.into_string();
    if !value.starts_with(['@', ':', '/']) {
        let arg = token
            .syntax()
            .parent_ancestors()
            .find_map(ast::KeywordArgument::cast)?;
        if !workspace::is_build(path)
            || !matches!(
                arg.name()?.name()?.text(),
                "name" | "deps" | "srcs" | "tools" | "actual" | "crate" | "proc_macro_deps"
            )
        {
            return None;
        }
    }
    Some((
        value,
        convert::lsp_range_from_text_range(token.syntax().text_range(), &lines)?,
    ))
}

fn markdown(value: String, range: Option<Range>) -> Hover {
    Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        }),
        range,
    }
}

pub(crate) fn hover(s: &ServerSnapshot, path: &Path, pos: Position) -> Option<Hover> {
    if is_rust(path) {
        return rust::hover(s, path, pos);
    }
    let (label, range) = label_at(s, path, pos)?;
    let rule = lookup(s, path, &label)?;
    let mut value = rule.details(s);
    if label.starts_with('@') && !label.starts_with("@@") {
        value = format!("`{label}`\n\n{value}");
    }
    if rule.target.kind == "alias" {
        let resolved = rule.follow(s);
        if resolved.target.kind != "alias" {
            value.push_str(&format!("\n\n**Alias of** {}", resolved.details(s)));
        }
    }
    Some(markdown(value, Some(range)))
}

pub(crate) fn declaration(
    s: &ServerSnapshot,
    params: GotoDefinitionParams,
) -> anyhow::Result<Option<GotoDefinitionResponse>> {
    let doc = &params.text_document_position_params;
    let path = convert::path_buf_from_url(&doc.text_document.uri)?;
    if is_rust(&path) {
        let locations = rust::declarations(s, &path, doc.position);
        return Ok((!locations.is_empty()).then_some(GotoDefinitionResponse::Array(locations)));
    }
    if let Some((label, _)) = label_at(s, &path, doc.position)
        && let Some(rule) = lookup(s, &path, &label)
    {
        let actual = rule.follow(s);
        if let Some(loc) = actual
            .root(s)
            .and_then(|p| file(&p))
            .or_else(|| actual.location())
        {
            return Ok(Some(GotoDefinitionResponse::Array(vec![loc])));
        }
    }
    crate::handlers::requests::goto_definition(s, params)
}
