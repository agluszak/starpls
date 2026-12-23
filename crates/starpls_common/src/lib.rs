use std::fmt::Debug;
use std::path::PathBuf;

use starpls_bazel::APIContext;
use starpls_syntax::line_index as syntax_line_index;
use starpls_syntax::parse_module;
use starpls_syntax::LineIndex;
use starpls_syntax::Module;
use starpls_syntax::ParseTree;
use starpls_syntax::SyntaxNode;

pub use crate::diagnostics::Diagnostic;
pub use crate::diagnostics::DiagnosticTag;
pub use crate::diagnostics::Diagnostics;
pub use crate::diagnostics::FileRange;
pub use crate::diagnostics::Severity;

mod diagnostics;
mod util;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dialect {
    Standard,
    Bazel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadItemCandidateKind {
    Directory,
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadItemCandidate {
    pub kind: LoadItemCandidateKind,
    pub path: String,
    pub replace_trailing_slash: bool,
}

/// A Key corresponding to an interned file path. Use these instead of `Path`s to refer to files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileId(pub u32);

pub enum ResolvedPath {
    Source {
        path: PathBuf,
    },
    BuildTarget {
        build_file: FileId,
        target: String,
        contents: Option<String>,
    },
}

/// The base Salsa database. Supports file-related operations, like getting/setting file contents.
#[salsa::db]
pub trait Db: salsa::Database {
    /// Creates a `File` in the database. This will overwrite the currently active
    /// `File` for the given `FileId`, if it exists.
    fn create_file(
        &mut self,
        file_id: FileId,
        dialect: Dialect,
        info: Option<FileInfo>,
        contents: String,
    ) -> File;

    /// Sets the contents the `File` identified by the given `FileId`. Has no affect
    /// if the file doesn't exist.
    fn update_file(&mut self, file_id: FileId, contents: String);

    /// Loads a file from the filesystem.
    fn load_file(&self, path: &str, dialect: Dialect, from: FileId)
        -> anyhow::Result<Option<File>>;

    /// Returns the `File` identified by the given `FileId`.
    fn get_file(&self, file_id: FileId) -> Option<File>;

    fn list_load_candidates(
        &self,
        path: &str,
        from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>>;

    fn resolve_path(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<ResolvedPath>>;

    fn resolve_build_file(&self, file_id: FileId) -> Option<String>;
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum FileInfo {
    Bazel {
        api_context: APIContext,
        is_external: bool,
    },
}

#[salsa::input(debug)]
pub struct File {
    #[returns(clone)]
    pub id: FileId,
    #[returns(clone)]
    pub dialect: Dialect,
    #[returns(clone)]
    pub info: Option<FileInfo>,
    #[returns(ref)]
    pub contents: String,
}

impl File {
    pub fn api_context(&self, db: &dyn Db) -> Option<APIContext> {
        self.info(db).map(|data| match data {
            FileInfo::Bazel { api_context, .. } => api_context,
        })
    }

    pub fn is_external(&self, db: &dyn Db) -> Option<bool> {
        self.info(db).map(|data| match data {
            FileInfo::Bazel { is_external, .. } => is_external,
        })
    }
}

#[salsa::tracked(debug)]
pub struct Parse<'db> {
    #[tracked]
    #[no_eq]
    #[returns(clone)]
    pub file: File,
    #[tracked]
    #[no_eq]
    #[returns(clone)]
    module: ParseTree<Module>,
}

impl Parse<'_> {
    pub fn tree(&self, db: &dyn Db) -> Module {
        self.module(db).tree()
    }

    pub fn syntax(&self, db: &dyn Db) -> SyntaxNode {
        self.module(db).syntax()
    }
}

#[salsa::tracked(returns(copy))]
pub fn parse(db: &dyn Db, file: File) -> Parse<'_> {
    let parse = parse_module(file.contents(db), &mut |err| {
        Diagnostics::push(
            db,
            Diagnostic {
                message: err.message,
                range: FileRange {
                    file_id: file.id(db),
                    range: err.range,
                },
                severity: Severity::Error,
                tags: None,
            },
        )
    });
    Parse::new(db, file, parse)
}

#[salsa::tracked(debug)]
struct LineIndexResult<'db> {
    #[returns(ref)]
    #[tracked]
    #[no_eq]
    pub inner: LineIndex,
}

#[salsa::tracked(returns(copy))]
fn line_index_query(db: &dyn Db, file: File) -> LineIndexResult<'_> {
    let line_index = syntax_line_index(file.contents(db));
    LineIndexResult::new(db, line_index)
}

pub fn line_index(db: &dyn Db, file: File) -> &LineIndex {
    line_index_query(db, file).inner(db)
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InFile<T: Clone + Debug> {
    pub file: File,
    pub value: T,
}

impl<T: Copy + Debug> Copy for InFile<T> {}
