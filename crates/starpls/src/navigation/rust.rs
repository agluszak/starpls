use rustc_lexer::TokenKind;

use super::*;

// Return the path root of the use tree under the cursor. Comments, strings,
// aliases and nested braces must not become dependency names.
fn import(text: &str, pos: Position) -> Option<(String, Range)> {
    let lines = LineIndex::new(text);
    let cursor = utils::text_offset(&lines, pos).ok()?;
    let mut offset = 0;
    let mut in_use = false;
    let mut depth = 0;
    let mut root = None;
    let mut root_depth = 0;
    for token in rustc_lexer::tokenize(text) {
        let start = offset;
        offset += token.len;
        let word = &text[start..offset];
        if matches!(
            token.kind,
            TokenKind::Whitespace | TokenKind::BlockComment { .. } | TokenKind::LineComment
        ) {
            if cursor < offset {
                return None;
            }
            continue;
        }
        if !in_use {
            in_use = word == "use";
        } else {
            match token.kind {
                // `impl Trait + use<'a, T>` captures generics, not a path.
                TokenKind::Lt => in_use = false,
                TokenKind::Semi => {
                    in_use = false;
                    depth = 0;
                    root = None;
                }
                TokenKind::OpenBrace => depth += 1,
                TokenKind::CloseBrace => {
                    if depth == 0 {
                        return None;
                    }
                    depth -= 1;
                }
                TokenKind::Comma if depth == root_depth => root = None,
                TokenKind::Ident | TokenKind::RawIdent => {
                    if root.is_none() {
                        root = Some(word.trim_start_matches("r#"));
                        root_depth = depth;
                    }
                    // Include the end, where the cursor rests after a word motion.
                    if start <= cursor && cursor <= offset {
                        let range = starpls_syntax::TextRange::new(
                            start.try_into().ok()?,
                            offset.try_into().ok()?,
                        );
                        return Some((
                            root?.to_owned(),
                            convert::lsp_range_from_text_range(range, &lines)?,
                        ));
                    }
                }
                _ => {}
            }
        }
        if offset > cursor {
            break;
        }
    }
    None
}

fn alias(rule: &Rule, dep: &str) -> Option<String> {
    let aliases = starpls_ide::keyword(&rule.call, "aliases")?;
    aliases
        .syntax()
        .children()
        .filter_map(ast::DictEntry::cast)
        .find_map(|e| (string(e.key()?)? == dep).then(|| string(e.value()?))?)
}

fn glob_matches(expr: &ast::CallExpr, relative: &Path) -> bool {
    let matches = |list: ast::Expression| {
        list.syntax()
            .descendants()
            .filter_map(ast::LiteralExpr::cast)
            .filter_map(|lit| string(ast::Expression::Literal(lit)))
            .any(|v| {
                glob::Pattern::new(&v).is_ok_and(|p| {
                    p.matches_path_with(
                        relative,
                        glob::MatchOptions {
                            require_literal_separator: true,
                            ..Default::default()
                        },
                    )
                })
            })
    };
    let include = starpls_ide::keyword(expr, "include").or_else(|| {
        let ast::Argument::Simple(arg) = expr.arguments()?.arguments().next()? else {
            return None;
        };
        arg.expr()
    });
    include.is_some_and(matches) && !starpls_ide::keyword(expr, "exclude").is_some_and(matches)
}

impl Rule {
    pub(super) fn has_source(&self, s: &ServerSnapshot, path: &Path) -> bool {
        if kw(&self.call, "crate_root")
            .and_then(|v| resolve(s, &self.build, &v))
            .as_deref()
            == Some(path)
        {
            return true;
        }
        let Some(srcs) = starpls_ide::keyword(&self.call, "srcs") else {
            return false;
        };
        let Ok(relative) = path.strip_prefix(self.build.parent().unwrap()) else {
            return false;
        };
        srcs.syntax()
            .descendants()
            .filter_map(ast::CallExpr::cast)
            .any(|c| {
                c.callee().is_some_and(|e| e.syntax().text() == "glob")
                    && glob_matches(&c, relative)
            })
            || srcs
                .syntax()
                .descendants()
                .filter_map(ast::LiteralExpr::cast)
                .filter(|lit| {
                    !lit.syntax()
                        .ancestors()
                        .filter_map(ast::CallExpr::cast)
                        .any(|c| c.callee().is_some_and(|e| e.syntax().text() == "glob"))
                })
                .filter_map(|lit| string(ast::Expression::Literal(lit)))
                .any(|src| resolve(s, &self.build, &src).as_deref() == Some(path))
    }

    fn generates(&self, s: &ServerSnapshot, path: &Path) -> bool {
        ["outs", "out"]
            .into_iter()
            .flat_map(|key| literals(&self.call, key))
            .any(|out| resolve(s, &self.build, &out).as_deref() == Some(path))
    }
}

// Both the regular Bazel server and rules_rust's isolated analyzer server
// expose outputs under bazel-out/<configuration>/bin/<package>.
fn output(s: &ServerSnapshot, path: &Path) -> Option<PathBuf> {
    let root = &s.workspace.root;
    if let Ok(rel) = path.strip_prefix(root.join("bazel-bin")) {
        return Some(root.join(rel));
    }
    let base = s.loader.output_base()?;
    let rel = path
        .strip_prefix(root)
        .or_else(|_| path.strip_prefix(base))
        .ok()?;
    let mut parts = rel.components();
    parts.find(|c| c.as_os_str() == "bazel-out")?;
    parts.next()?;
    if parts.next()?.as_os_str() != "bin" || parts.as_path().starts_with("external") {
        return None;
    }
    Some(root.join(parts.as_path()))
}

fn owners(s: &ServerSnapshot, path: &Path) -> Option<Vec<Rule>> {
    let root = s.loader.repo_root(s.loader.repo_for_path(path)?);
    let dir = workspace::package(&root, path)?;
    rules(s, &build_file(s, &dir)?)
}

fn dependency(
    s: &ServerSnapshot,
    path: &Path,
    ident: &str,
) -> Option<(Rule, String, Option<Rule>)> {
    if matches!(
        ident,
        "crate" | "std" | "core" | "alloc" | "self" | "super" | "Self"
    ) {
        return None;
    }
    for owner in owners(s, path)?
        .into_iter()
        .filter(|r| r.target.kind.starts_with("rust_") && r.has_source(s, path))
    {
        for dep in owner.deps() {
            let Some(label) = Label::parse(&dep).ok() else {
                continue;
            };
            let renamed = alias(&owner, &dep);
            let default = label.target().replace('-', "_");
            // Avoid resolving unrelated external repositories for each use.
            if dep.starts_with('@') && renamed.as_ref().unwrap_or(&default) != ident {
                continue;
            }
            let actual = lookup(s, &owner.build, &dep).map(|rule| rule.follow(s));
            let name = renamed
                .or_else(|| {
                    actual
                        .as_ref()
                        .filter(|r| r.target.kind.starts_with("rust_"))
                        .map(Rule::crate_name)
                })
                .unwrap_or(default);
            if name == ident {
                return Some((owner, dep, actual));
            }
        }
    }
    None
}

fn generated(s: &ServerSnapshot, path: &Path) -> Option<Rule> {
    let output = output(s, path)?;
    owners(s, &output)?
        .into_iter()
        .find(|r| r.generates(s, &output))
}

fn generator_links(s: &ServerSnapshot, rule: &Rule) -> Vec<(String, Location)> {
    let mut links = vec![];
    for key in ["srcs", "tools", "tool"] {
        for label in literals(&rule.call, key) {
            if let Some(loc) = resolve(s, &rule.build, &label).and_then(|p| file(&p)) {
                links.push((label, loc));
            } else if let Some(target) = lookup(s, &rule.build, &label) {
                let target = target.follow(s);
                if let Some(loc) = target
                    .root(s)
                    .and_then(|p| file(&p))
                    .or_else(|| target.location())
                {
                    links.push((label, loc));
                }
            }
        }
    }
    if let Some((module, symbol)) = s
        .workspace
        .files
        .get(&rule.build)
        .and_then(|i| i.imports.get(&rule.target.kind))
        && let Some(path) = resolve(s, &rule.build, module)
        && let Some(mut loc) = file(&path)
    {
        if let Some(def) = s
            .workspace
            .files
            .get(&path)
            .and_then(|i| i.symbols.iter().find(|d| d.name == *symbol))
        {
            loc.range = def.range;
        }
        links.push((symbol.clone(), loc));
    }
    links
}

fn spec(
    s: &ServerSnapshot,
    dep: &str,
    actual: Option<&Rule>,
) -> Option<(Location, String, Option<String>)> {
    if !dep.starts_with('@') {
        return None;
    }
    let (name, version) = match actual.and_then(resolved) {
        Some((name, version)) => (name, Some(version)),
        None => (Label::parse(dep).ok()?.target().to_owned(), None),
    };
    let (loc, pin) = crate::modules::crate_spec(s, &name, version.as_deref())?;
    Some((loc, name, pin))
}

/// Package name and resolved version recorded by crate_universe. This also
/// covers crates from Cargo manifests, which have no `crate.spec`.
fn resolved(rule: &Rule) -> Option<(String, String)> {
    let name = literals(&rule.call, "tags")
        .into_iter()
        .find_map(|tag| tag.strip_prefix("crate-name=").map(str::to_owned))?;
    Some((name, kw(&rule.call, "version")?))
}

pub(super) fn hover(s: &ServerSnapshot, path: &Path, pos: Position) -> Option<Hover> {
    let text = s.document_manager.read().rust.get(path)?.clone();
    if let Some((ident, range)) = import(&text, pos)
        && let Some((owner, dep, actual)) = dependency(s, path, &ident)
    {
        let mut value = format!(
            "`{dep}` · direct dependency of {}",
            link(&owner.target.label, &owner.location()?)
        );
        if let Some(target) = &actual {
            value.push_str(&format!("\n\n{}", link("BUILD", &target.location()?)));
            if let Some(loc) = target.root(s).and_then(|p| file(&p)) {
                value.push_str(&format!(" · {}", link("Rust source", &loc)));
            }
        }
        let spec = spec(s, &dep, actual.as_ref());
        let version = actual.as_ref().and_then(resolved).or_else(|| {
            let (_, name, pin) = spec.as_ref()?;
            Some((name.clone(), pin.as_deref()?.strip_prefix('=')?.to_owned()))
        });
        if let Some((name, ver)) = version {
            value.push_str(&format!(
                "\n\n`{name} {ver}` · [docs.rs](https://docs.rs/{name}/{ver}/)"
            ));
        }
        if let Some((loc, _, pin)) = spec {
            value.push_str(&format!(" · {}", link("crate.spec", &loc)));
            if let Some(pin) = pin {
                value.push_str(&format!(" `{pin}`"));
            }
        }
        return Some(markdown(value, Some(range)));
    }
    if pos.line == 0
        && let Some(rule) = generated(s, path)
    {
        let mut value = format!(
            "Generated by {}",
            link(&rule.target.label, &rule.location()?)
        );
        for (title, loc) in generator_links(s, &rule) {
            value.push_str(&format!("\n- {}", link(&title, &loc)));
        }
        return Some(markdown(value, None));
    }
    None
}

pub(super) fn declarations(s: &ServerSnapshot, path: &Path, pos: Position) -> Vec<Location> {
    let mut locations = vec![];
    let text = s.document_manager.read().rust.get(path).cloned();
    if let Some(rule) = generated(s, path) {
        locations.extend(rule.location());
        locations.extend(generator_links(s, &rule).into_iter().map(|(_, loc)| loc));
    } else if let Some((ident, _)) = text.and_then(|t| import(&t, pos))
        && let Some((_, dep, actual)) = dependency(s, path, &ident)
    {
        locations.extend(actual.as_ref().and_then(Rule::location));
        locations.extend(spec(s, &dep, actual.as_ref()).map(|(loc, _, _)| loc));
    } else if let Some(rules) = owners(s, path) {
        locations.extend(
            rules
                .iter()
                .filter(|r| r.target.kind.starts_with("rust_") && r.has_source(s, path))
                .filter_map(Rule::location),
        );
    }
    locations
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolve the import at `|`.
    fn at(text: &str) -> Option<String> {
        let offset = text.find('|').unwrap();
        let before = &text[..offset];
        let line = before.matches('\n').count() as u32;
        let column = before.rsplit('\n').next().unwrap().encode_utf16().count() as u32;
        import(&text.replacen('|', "", 1), Position::new(line, column)).map(|(name, _)| name)
    }

    #[test]
    fn finds_the_crate_of_an_import() {
        for (text, name) in [
            ("use an|yhow::Result;", "anyhow"),
            ("use anyhow::Re|sult;", "anyhow"),
            ("pub(crate) use ::pro|st::Message;", "prost"),
            ("use r#a|sync::x;", "async"),
            ("use a::{b::{c, d}, e|};", "a"),
            ("use {a::{b, c}, d::e|};", "d"),
            ("use a::b as c|;", "a"),
            ("use a; // use b;\nuse c|;", "c"),
            ("/* 😀 */ use a::😀; use b|::c;", "b"),
            ("fn f() -> impl X + use<'a, T> { g() }\nuse a|::b;", "a"),
        ] {
            assert_eq!(at(text).as_deref(), Some(name), "{text}");
        }
    }

    #[test]
    fn ignores_everything_but_import_paths() {
        for text in [
            "fn ma|in() {}",
            "// use a|::b;",
            "let s = \"use a|::b;\";",
            "use a::b; b|();",
            "use a::/* c| */b;",
            "fn f() -> impl X + use<'a, T|> { g() }",
            "fn f() -> impl X + use<'a, T> { g|() }",
        ] {
            assert_eq!(at(text), None, "{text}");
        }
    }
}
