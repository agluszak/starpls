use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Debug;
use std::panic;
use std::path::PathBuf;
use std::sync::Arc;

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use salsa::Setter;
use starpls_bazel::client::Target;
use starpls_bazel::APIContext;
use starpls_bazel::Builtins;
use starpls_common::Db;
use starpls_common::Diagnostic;
use starpls_common::Dialect;
use starpls_common::File;
use starpls_common::FileId;
use starpls_common::FileInfo;
use starpls_common::LoadItemCandidate;
use starpls_common::ResolvedPath;
use starpls_hir::BuiltinDefs;
pub use starpls_hir::Cancelled;
use starpls_hir::Db as _;
#[cfg(test)]
use starpls_hir::Fixture;
use starpls_hir::GlobalContext;
pub use starpls_hir::InferenceOptions;
use starpls_syntax::LineIndex;
use starpls_syntax::TextRange;
use starpls_syntax::TextSize;

pub use crate::completions::is_select_key;
pub use crate::completions::CompletionItem;
pub use crate::completions::CompletionItemKind;
pub use crate::completions::CompletionMode;
pub use crate::completions::Edit;
pub use crate::completions::InsertReplaceEdit;
pub use crate::completions::TextEdit;
pub use crate::document_symbols::keyword;
pub use crate::document_symbols::literal_target;
pub use crate::document_symbols::target_name;
pub use crate::document_symbols::DocumentSymbol;
pub use crate::document_symbols::SymbolKind;
pub use crate::document_symbols::SymbolTag;
pub use crate::hover::target_documentation;
pub use crate::hover::Hover;
pub use crate::hover::Markup;
pub use crate::signature_help::ParameterInfo;
pub use crate::signature_help::SignatureHelp;
pub use crate::signature_help::SignatureInfo;

mod completions;
mod diagnostics;
mod document_symbols;
mod editor;
mod find_references;
mod goto_definition;
pub use editor::Hint;
mod hover;
mod line_index;
mod show_hir;
mod show_syntax_tree;
mod signature_help;
mod util;

pub type Cancellable<T> = Result<T, Cancelled>;

#[derive(Clone)]
#[salsa::db]
pub(crate) struct Database {
    builtin_defs: Arc<DashMap<Dialect, BuiltinDefs>>,
    storage: salsa::Storage<Self>,
    files: Arc<DashMap<FileId, File>>,
    loader: Arc<dyn FileLoader>,
    gcx: Arc<GlobalContext>,
    prelude_file: Option<FileId>,
    targets: Arc<BTreeMap<String, Arc<Target>>>,
}

impl Database {
    fn external_targets(&self, label: &str, from: FileId) -> Option<Vec<Arc<Target>>> {
        let (repo, rest) = label.split_once("//")?;
        let package = rest.split_once(':').map_or(rest, |(pkg, _)| pkg);
        let (id, contents) = self.loader.external_build(repo, package, from)?;
        let file = match self.files.entry(id) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => *entry.insert(File::new(
                self,
                id,
                Dialect::Bazel,
                Some(FileInfo::Bazel {
                    api_context: APIContext::Build,
                    is_external: true,
                }),
                contents.or_else(|| self.loader.read_file(id).ok())?,
            )),
        };
        let targets = document_symbols::package_targets(self, file);
        Some(
            targets
                .iter()
                .map(|target| {
                    let mut t = target.clone();
                    t.label = format!("{repo}//{package}:{}", target.label);
                    t.location = format!("{repo}//{package}:{}", target.location);
                    Arc::new(t)
                })
                .collect(),
        )
    }

    fn apply_file_changes(&mut self, changes: Vec<(FileId, FileChange)>) {
        let gcx = self.gcx.clone();
        let _guard = gcx.cancel();
        for (file_id, change) in changes {
            match change {
                FileChange::Create {
                    dialect,
                    info,
                    contents,
                } => {
                    self.create_file(file_id, dialect, info, contents);
                }
                FileChange::Update { contents } => {
                    self.update_file(file_id, contents);
                }
            }
        }
    }
}

#[salsa::db]
impl salsa::Database for Database {}

#[salsa::db]
impl starpls_common::Db for Database {
    fn create_file(
        &mut self,
        file_id: FileId,
        dialect: Dialect,
        info: Option<FileInfo>,
        contents: String,
    ) -> File {
        let file = File::new(self, file_id, dialect, info, contents);
        self.files.insert(file_id, file);
        file
    }

    fn update_file(&mut self, file_id: FileId, contents: String) {
        if let Some(file) = self.files.get(&file_id).map(|file_id| *file_id) {
            file.set_contents(self).to(contents);
        }
    }

    fn load_file(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<File>> {
        let res = match self.loader.load_file(path, dialect, from)? {
            Some(res) => res,
            None => return Ok(None),
        };
        Ok(Some(match self.files.entry(res.file_id) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => *entry.insert(File::new(
                self,
                res.file_id,
                dialect,
                res.info,
                match res.contents {
                    Some(text) => text,
                    None => self.loader.read_file(res.file_id)?,
                },
            )),
        }))
    }

    fn get_file(&self, file_id: FileId) -> Option<File> {
        self.files.get(&file_id).map(|file| *file)
    }

    fn list_load_candidates(
        &self,
        path: &str,
        from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>> {
        let dialect = match self.get_file(from) {
            Some(file) => file.dialect(self),
            None => return Ok(None),
        };
        self.loader.list_load_candidates(path, dialect, from)
    }

    fn resolve_path(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<ResolvedPath>> {
        let mut resolved_path = match self.loader.resolve_path(path, dialect, from)? {
            Some(resolved_path) => resolved_path,
            None => return Ok(None),
        };

        if let ResolvedPath::BuildTarget {
            build_file,
            ref mut contents,
            ..
        } = resolved_path
        {
            if let Entry::Vacant(entry) = self.files.entry(build_file) {
                entry.insert(File::new(
                    self,
                    build_file,
                    Dialect::Bazel,
                    Some(FileInfo::Bazel {
                        api_context: APIContext::Build,
                        is_external: false,
                    }),
                    match contents.take() {
                        Some(text) => text,
                        None => self.loader.read_file(build_file)?,
                    },
                ));
            }
        }

        Ok(Some(resolved_path))
    }

    fn resolve_build_file(&self, file_id: FileId) -> Option<String> {
        self.loader.resolve_build_file(file_id)
    }
}

#[salsa::db]
impl starpls_hir::Db for Database {
    fn set_builtin_defs(&mut self, dialect: Dialect, builtins: Builtins, rules: Builtins) {
        let defs = match self.builtin_defs.entry(dialect) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                entry.insert(BuiltinDefs::new(self, builtins, rules));
                return;
            }
        };
        defs.set_builtins(self).to(builtins);
        defs.set_rules(self).to(rules);
    }

    fn get_builtin_defs(&self, dialect: &Dialect) -> BuiltinDefs {
        self.builtin_defs
            .get(dialect)
            .map(|defs| *defs)
            .unwrap_or_else(|| BuiltinDefs::new(self, Builtins::default(), Builtins::default()))
    }

    fn set_bazel_prelude_file(&mut self, file_id: FileId) {
        self.prelude_file = Some(file_id)
    }

    fn get_bazel_prelude_file(&self) -> Option<FileId> {
        self.prelude_file
    }

    fn gcx(&self) -> &GlobalContext {
        &self.gcx
    }
}

#[derive(Debug)]
enum FileChange {
    Create {
        dialect: Dialect,
        info: Option<FileInfo>,
        contents: String,
    },
    Update {
        contents: String,
    },
}

/// A batch of changes to be applied to the database. For now, this consists simply of a map of changed file IDs to
/// their updated contents.
#[derive(Debug, Default)]
pub struct Change {
    changed_files: Vec<(FileId, FileChange)>,
}

impl Change {
    pub fn create_file(
        &mut self,
        file_id: FileId,
        dialect: Dialect,
        info: Option<FileInfo>,
        contents: String,
    ) {
        self.changed_files.push((
            file_id,
            FileChange::Create {
                dialect,
                info,
                contents,
            },
        ))
    }

    pub fn update_file(&mut self, file_id: FileId, contents: String) {
        self.changed_files
            .push((file_id, FileChange::Update { contents }))
    }
}

/// Provides the main API for querying facts about the source code. This wraps the main `Database` struct.
pub struct Analysis {
    db: Database,
}

impl Analysis {
    pub fn new(loader: Arc<dyn FileLoader>, options: InferenceOptions) -> Self {
        Self {
            db: Database {
                builtin_defs: Default::default(),
                files: Default::default(),
                gcx: Arc::new(GlobalContext::new(options)),
                storage: Default::default(),
                loader,
                prelude_file: None,
                targets: Arc::default(),
            },
        }
    }

    pub fn apply_change(&mut self, change: Change) {
        self.db.apply_file_changes(change.changed_files);
    }

    pub fn snapshot(&self) -> AnalysisSnapshot {
        AnalysisSnapshot {
            db: self.db.clone(),
        }
    }

    pub fn set_builtin_defs(&mut self, builtins: Builtins, rules: Builtins) {
        self.db.set_builtin_defs(Dialect::Bazel, builtins, rules);
    }

    pub fn set_bazel_prelude_file(&mut self, file_id: FileId) {
        self.db.set_bazel_prelude_file(file_id);
    }

    pub fn forget_files(&mut self, files: Vec<FileId>) {
        if files.is_empty() {
            return;
        }
        salsa::Database::trigger_cancellation(&mut self.db);
        let _guard = self.db.gcx.cancel();
        for file in files {
            self.db.files.remove(&file);
        }
    }

    pub fn update_targets(&mut self, remove: &[Arc<Target>], add: &[Arc<Target>]) {
        let labels = Arc::make_mut(&mut self.db.targets);
        for target in remove {
            labels.remove(&target.label);
        }
        for t in add {
            let mut local = t.clone();
            if let Some(query) = labels.get(&t.label).filter(|q| q.queried) {
                let merged = Arc::make_mut(&mut local);
                merged.generator = query.generator.clone();
                merged.visibility = merged
                    .visibility
                    .clone()
                    .or_else(|| query.visibility.clone());
                if merged.documentation.is_none() {
                    merged.documentation = query.documentation.clone();
                }
            }
            labels.insert(local.label.clone(), local);
        }
    }

    /// Share the editor parse and UTF-16 line map with workspace indexing.
    pub fn parsed_file(&self, id: FileId) -> Option<(starpls_syntax::SyntaxNode, &LineIndex)> {
        let file = self.db.get_file(id)?;
        Some((
            starpls_common::parse(&self.db, file).syntax(&self.db),
            starpls_common::line_index(&self.db, file),
        ))
    }

    pub fn replace_targets(&mut self, packages: Option<&BTreeSet<String>>, targets: Vec<Target>) {
        let entries = targets.into_iter().map(|t| (t.label.clone(), Arc::new(t)));
        let Some(packages) = packages else {
            self.db.targets = Arc::new(entries.collect());
            return;
        };
        let labels = Arc::make_mut(&mut self.db.targets);
        for pkg in packages {
            let prefix = format!("{pkg}:");
            let old: Vec<_> = labels
                .range(prefix.clone()..)
                .take_while(|(label, _)| label.starts_with(&prefix))
                .map(|(label, _)| label.clone())
                .collect();
            for label in old {
                labels.remove(&label);
            }
        }
        labels.extend(entries);
    }

    #[cfg(test)]
    pub(crate) fn new_for_test() -> (Analysis, Arc<SimpleFileLoader>) {
        let loader = Arc::new(SimpleFileLoader::default());
        let analysis = Analysis::new(loader.clone(), Default::default());
        (analysis, loader)
    }

    #[cfg(test)]
    pub(crate) fn from_single_file_fixture(fixture: &str) -> (Analysis, Fixture) {
        let (mut analysis, loader) = Self::new_for_test();
        let (fixture, _) = Fixture::from_single_file(&mut analysis.db, fixture);
        loader.add_files_from_fixture(&analysis.db, &fixture);
        (analysis, fixture)
    }
}

pub struct AnalysisSnapshot {
    db: Database,
}

impl AnalysisSnapshot {
    pub fn completions(
        &self,
        pos: FilePosition,
        trigger_character: Option<String>,
    ) -> Cancellable<Option<Vec<CompletionItem>>> {
        self.query(|db| completions::completions(db, pos, trigger_character))
    }

    pub fn diagnostics(&self, file_id: FileId) -> Cancellable<Vec<Diagnostic>> {
        self.query(|db| diagnostics::diagnostics(db, file_id))
    }

    /// Avoid offering destructive edits against a different editor revision.
    pub fn diagnostics_for_text(&self, id: FileId, text: &str) -> Cancellable<Vec<Diagnostic>> {
        self.query(|db| {
            if db
                .get_file(id)
                .is_some_and(|file| file.contents(db) == text)
            {
                diagnostics::diagnostics(db, id)
            } else {
                Vec::new()
            }
        })
    }

    pub fn documented_replacement(
        &self,
        diagnostic: &Diagnostic,
    ) -> Cancellable<Option<(String, Option<String>)>> {
        self.query(|db| diagnostics::replacement(db, diagnostic))
    }

    pub fn document_symbols(&self, file_id: FileId) -> Cancellable<Option<Vec<DocumentSymbol>>> {
        self.query(|db| document_symbols::document_symbols(db, file_id))
    }

    pub fn find_references(&self, pos: FilePosition) -> Cancellable<Option<Vec<Location>>> {
        self.query(|db| find_references::find_references(db, pos))
    }

    pub fn goto_definition(&self, pos: FilePosition) -> Cancellable<Option<Vec<LocationLink>>> {
        self.query(|db| goto_definition::goto_definition(db, pos))
    }

    pub fn generated_targets(&self) -> impl Iterator<Item = &Target> {
        self.db
            .targets
            .values()
            .filter(|t| t.queried)
            .map(Arc::as_ref)
    }

    pub fn target(&self, label: &str) -> Option<&Target> {
        self.db.targets.get(label).map(Arc::as_ref)
    }

    pub fn hover(&self, pos: FilePosition) -> Cancellable<Option<Hover>> {
        self.query(|db| hover::hover(db, pos))
    }

    pub fn line_index(&self, file_id: FileId) -> Cancellable<Option<&LineIndex>> {
        self.query(move |db| line_index::line_index(db, file_id))
    }

    pub fn show_hir(&self, file_id: FileId) -> Cancellable<Option<String>> {
        self.query(|db| show_hir::show_hir(db, file_id))
    }

    pub fn show_syntax_tree(&self, file_id: FileId) -> Cancellable<Option<String>> {
        self.query(|db| show_syntax_tree::show_syntax_tree(db, file_id))
    }

    pub fn signature_help(&self, pos: FilePosition) -> Cancellable<Option<SignatureHelp>> {
        self.query(|db| signature_help::signature_help(db, pos))
    }

    /// Helper method to handle Salsa cancellations.
    fn query<'a, F, T>(&'a self, f: F) -> Cancellable<T>
    where
        F: FnOnce(&'a Database) -> T + panic::UnwindSafe,
    {
        starpls_hir::Cancelled::catch(|| f(&self.db))
    }
}

impl panic::RefUnwindSafe for AnalysisSnapshot {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub file_id: FileId,
    pub range: TextRange,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocationLink {
    Local {
        origin_selection_range: Option<TextRange>,
        target_range: TextRange,
        target_selection_range: TextRange,
        target_file_id: FileId,
    },
    External {
        origin_selection_range: Option<TextRange>,
        target_path: PathBuf,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilePosition {
    pub file_id: FileId,
    pub pos: TextSize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadFileResult {
    pub file_id: FileId,
    pub dialect: Dialect,
    pub info: Option<FileInfo>,
    pub contents: Option<String>,
}

/// A trait for loading a path and listing its exported symbols.
pub trait FileLoader: Send + Sync + 'static {
    fn external_build(
        &self,
        _repo: &str,
        _package: &str,
        _from: FileId,
    ) -> Option<(FileId, Option<String>)> {
        None
    }

    /// An interned path may outlive its contents after a module change.
    fn read_file(&self, id: FileId) -> anyhow::Result<String> {
        anyhow::bail!("missing file {id:?}")
    }

    fn resolve_path(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<ResolvedPath>>;

    /// Open the Starlark file corresponding to the given `path` and of the given `Dialect`.
    fn load_file(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<LoadFileResult>>;

    /// Returns a list of Starlark modules that can be loaded from the given `path`.
    fn list_load_candidates(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>>;

    /// If the specified file is a BUILD file, returns its package.
    fn resolve_build_file(&self, file_id: FileId) -> Option<String>;
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct SimpleFileLoader(DashMap<String, LoadFileResult>);

#[cfg(test)]
impl SimpleFileLoader {
    pub(crate) fn add_files_from_fixture(&self, db: &dyn Db, fixture: &Fixture) {
        for (path, file_id) in &fixture.path_to_file_id {
            let file = db.get_file(*file_id).unwrap();
            self.0.insert(
                path.to_string_lossy().to_string(),
                LoadFileResult {
                    file_id: *file_id,
                    dialect: file.dialect(db),
                    info: file.info(db),
                    contents: Some(file.contents(db).clone()),
                },
            );
        }
    }
}

#[cfg(test)]
impl FileLoader for SimpleFileLoader {
    fn resolve_path(
        &self,
        _path: &str,
        _dialect: Dialect,
        _from: FileId,
    ) -> anyhow::Result<Option<ResolvedPath>> {
        Ok(None)
    }

    fn load_file(
        &self,
        path: &str,
        _dialect: Dialect,
        _from: FileId,
    ) -> anyhow::Result<Option<LoadFileResult>> {
        Ok(self.0.get(path).map(|res| res.clone()))
    }

    fn list_load_candidates(
        &self,
        _path: &str,
        _dialect: Dialect,
        _from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>> {
        Ok(None)
    }

    fn resolve_build_file(&self, _file_id: FileId) -> Option<String> {
        None
    }
}

#[test]
fn edit_cancels_concurrent_reader_and_refreshes_diagnostics() {
    use salsa::Database as _;
    let (mut analysis, _) = Analysis::new_for_test();
    let file = FileId(0);
    let mut change = Change::default();
    change.create_file(file, Dialect::Standard, None, "x = (".into());
    analysis.apply_change(change);
    let reader = analysis.snapshot();
    assert!(!reader.diagnostics(file).unwrap().is_empty());
    let worker = std::thread::spawn(move || {
        reader
            .query::<_, ()>(|db| loop {
                db.unwind_if_revision_cancelled();
                std::thread::yield_now();
            })
            .is_err()
    });
    let mut edit = Change::default();
    edit.update_file(file, "x = 1\n".into());
    analysis.apply_change(edit);
    assert!(worker.join().unwrap());
    assert!(analysis.snapshot().diagnostics(file).unwrap().is_empty());
}

impl AnalysisSnapshot {
    /// Resolve uses in an unopened file without adding it to the editor's
    /// database. Module bindings exclude shadowing parameters and locals.
    pub fn module_uses(&self, source: &str, name: &str) -> Vec<TextRange> {
        use starpls_hir::Name;
        use starpls_hir::Semantics;
        use starpls_syntax::ast::AstNode;
        use starpls_syntax::ast::{self};
        let mut scratch = Analysis::new(self.db.loader.clone(), Default::default());
        let db = &mut scratch.db;
        let file = db.create_file(FileId(0), Dialect::Standard, None, source.to_owned());
        let sema = Semantics::new(db);
        let scope = sema.scope_for_module(file);
        let Some((_, binding)) = scope.names().find(|(n, _)| n.as_str() == name) else {
            return Vec::new();
        };
        sema.parse(file)
            .syntax(db)
            .descendants()
            .filter_map(ast::NameRef::cast)
            .filter_map(|node| {
                let ident = Name::from_ast_name_ref(node.clone());
                if ident.as_str() != name {
                    return None;
                }
                let local = sema.scope_for_expr(file, &ast::Expression::Name(node.clone()))?;
                local
                    .resolve_name(&ident)
                    .contains(&binding)
                    .then(|| node.syntax().text_range())
            })
            .collect()
    }
}
