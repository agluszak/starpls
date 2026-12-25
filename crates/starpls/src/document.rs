use std::collections::HashMap;
use std::fs;
use std::hash::BuildHasherDefault;
use std::mem;
use std::path::Path;
use std::path::PathBuf;
use std::path::MAIN_SEPARATOR;
use std::sync::Arc;

use anyhow::anyhow;
use anyhow::bail;
use crossbeam_channel::Sender;
use indexmap::IndexSet;
use parking_lot::RwLock;
use rustc_hash::FxHasher;
use starpls_bazel::client::BazelClient;
use starpls_bazel::client::MappingPending;
use starpls_bazel::label::PartialParse;
use starpls_bazel::label::RepoKind;
use starpls_bazel::APIContext;
use starpls_bazel::Label;
use starpls_bazel::ParseError;
use starpls_bazel::{self};
use starpls_common::Dialect;
use starpls_common::FileId;
use starpls_common::FileInfo;
use starpls_common::LoadItemCandidate;
use starpls_common::LoadItemCandidateKind;
use starpls_common::ResolvedPath;
use starpls_ide::FileLoader;
use starpls_ide::LoadFileResult;

use crate::event_loop::FetchExternalRepoRequest;
use crate::event_loop::Task;

macro_rules! try_opt {
    ($expr:expr) => {
        match { $expr } {
            Some(res) => res,
            None => return Ok(None),
        }
    };
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum DocumentSource {
    Editor(i32),
    Disk,
}

impl From<Option<i32>> for DocumentSource {
    fn from(value: Option<i32>) -> Self {
        value.map(Self::Editor).unwrap_or(Self::Disk)
    }
}

/// Represents an active text document. Text documents may either be sourced from disk
/// or from the editor.
pub(crate) struct Document {
    pub(crate) contents: String,
    pub(crate) dialect: Dialect,
    pub(crate) info: Option<FileInfo>,
    pub(crate) source: DocumentSource,
}

impl Document {
    fn new(
        contents: String,
        dialect: Dialect,
        info: Option<FileInfo>,
        version: Option<i32>,
    ) -> Self {
        Self {
            contents,
            dialect,
            info,
            source: version.into(),
        }
    }
}

pub(crate) enum DocumentChangeKind {
    Create,
    Update,
}

/// A collection of documents.
pub(crate) struct DocumentManager {
    // Rust buffers participate only in Bazel navigation, never Starlark analysis.
    pub(crate) rust: HashMap<PathBuf, Arc<str>>,
    documents: HashMap<FileId, Document>,
    has_closed_or_opened_documents: bool,
    changed_file_ids: Vec<(FileId, DocumentChangeKind)>,
    path_interner: Arc<PathInterner>,
    workspace: PathBuf,
}

impl DocumentManager {
    pub(crate) fn new(path_interner: Arc<PathInterner>, workspace: PathBuf) -> Self {
        Self {
            rust: Default::default(),
            documents: Default::default(),
            has_closed_or_opened_documents: false,
            changed_file_ids: Default::default(),
            path_interner,
            workspace,
        }
    }

    pub(crate) fn open(&mut self, path: PathBuf, version: i32, contents: String) {
        if crate::navigation::is_rust(&path) {
            self.rust.insert(path, contents.into());
            return;
        }
        // Create/update the document with the given contents.
        self.has_closed_or_opened_documents = true;
        let (dialect, info) =
            match dialect_and_api_context_for_workspace_path(&self.workspace, &path) {
                Some((dialect, api_context)) => (
                    dialect,
                    api_context.map(|api_context| FileInfo::Bazel {
                        api_context,
                        is_external: !path.starts_with(&self.workspace),
                    }),
                ),
                None => return,
            };
        let file_id = self.path_interner.intern_path(path);
        self.documents.insert(
            file_id,
            Document::new(contents, dialect, info, Some(version)),
        );
        self.changed_file_ids
            .push((file_id, DocumentChangeKind::Create));
    }

    pub(crate) fn close(&mut self, path: &PathBuf) {
        self.rust.remove(path);
        if let Some(file_id) = self.path_interner.lookup_by_path_buf(path) {
            self.has_closed_or_opened_documents = true;
            if let Some(document) = self.documents.get_mut(&file_id) {
                document.source = DocumentSource::Disk;
                if let Ok(contents) = fs::read_to_string(path) {
                    if document.contents != contents {
                        document.contents = contents;
                        self.changed_file_ids
                            .push((file_id, DocumentChangeKind::Update));
                    }
                }
            };
        }
    }

    pub(crate) fn modify(&mut self, file_id: FileId, contents: String, version: Option<i32>) {
        if let Some(document) = self.documents.get_mut(&file_id) {
            document.contents = contents;
            document.source = version.into();
            self.changed_file_ids
                .push((file_id, DocumentChangeKind::Update));
        };
    }

    pub(crate) fn cached_external_files(&self) -> Vec<FileId> {
        self.path_interner
            .map
            .read()
            .iter()
            .enumerate()
            .filter_map(|(i, path)| {
                let id = FileId(i as u32);
                let open = self
                    .get(id)
                    .is_some_and(|doc| matches!(doc.source, DocumentSource::Editor(_)));
                (!open && !path.starts_with(&self.workspace)).then_some(id)
            })
            .collect()
    }

    pub(crate) fn open_files(&self) -> impl Iterator<Item = FileId> + '_ {
        self.documents
            .iter()
            .filter_map(|(&id, doc)| matches!(doc.source, DocumentSource::Editor(_)).then_some(id))
    }

    pub(crate) fn take_changes(&mut self) -> (bool, Vec<(FileId, DocumentChangeKind)>) {
        let changed_documents = mem::take(&mut self.changed_file_ids);
        let has_opened_or_closed_documents = self.has_closed_or_opened_documents;
        self.has_closed_or_opened_documents = false;
        (has_opened_or_closed_documents, changed_documents)
    }

    pub(crate) fn get(&self, file_id: FileId) -> Option<&Document> {
        self.documents.get(&file_id)
    }

    pub(crate) fn lookup_by_file_id(&self, file_id: FileId) -> PathBuf {
        self.path_interner.lookup_by_file_id(file_id)
    }

    pub(crate) fn lookup_by_path_buf(&self, path: &PathBuf) -> Option<FileId> {
        self.path_interner.lookup_by_path_buf(path)
    }
}

#[derive(Default, Debug)]
pub(crate) struct PathInterner {
    map: RwLock<IndexSet<PathBuf, BuildHasherDefault<FxHasher>>>,
}

impl PathInterner {
    pub(crate) fn intern_path(&self, path: PathBuf) -> FileId {
        let index = self.map.write().insert_full(path).0;
        FileId(index as u32)
    }

    pub(crate) fn lookup_by_path_buf(&self, path: &PathBuf) -> Option<FileId> {
        self.map
            .read()
            .get_index_of(path)
            .map(|index| FileId(index as u32))
    }

    pub(crate) fn lookup_by_file_id(&self, file_id: FileId) -> PathBuf {
        self.map
            .read()
            .get_index(file_id.0 as usize)
            .expect("unknown file_id")
            .clone()
    }
}

pub(crate) struct DefaultFileLoader {
    bazel_client: Arc<dyn BazelClient>,
    interner: Arc<PathInterner>,
    workspace: PathBuf,
    output_base: Arc<RwLock<PathBuf>>,
    fetch_repo_sender: Sender<Task>,
}

impl DefaultFileLoader {
    pub(crate) fn new(
        bazel_client: Arc<dyn BazelClient>,
        interner: Arc<PathInterner>,
        workspace: PathBuf,
        output_base: Arc<RwLock<PathBuf>>,
        fetch_repo_sender: Sender<Task>,
    ) -> Self {
        Self {
            bazel_client,
            interner,
            workspace,
            output_base,
            fetch_repo_sender,
        }
    }
}

pub(crate) struct ResolvedLabel {
    pub(crate) resolved_path: PathBuf,
    canonical_repo: Option<String>,
}

impl DefaultFileLoader {
    fn resolve_label(&self, label: &Label, from: FileId) -> anyhow::Result<Option<ResolvedLabel>> {
        let from_path = self.interner.lookup_by_file_id(from);
        self.resolve_from(label, &from_path)
    }

    pub(crate) fn resolve_from(
        &self,
        label: &Label,
        from_path: &Path,
    ) -> anyhow::Result<Option<ResolvedLabel>> {
        if [label.repo(), label.package(), label.target()]
            .iter()
            .any(|part| {
                part.contains('\\')
                    || part.starts_with('/')
                    || part.split('/').any(|p| matches!(p, "." | ".."))
            })
        {
            return Ok(None);
        }
        let mut canonical_repo_res = None;
        let (root, package) = match label.kind() {
            RepoKind::Canonical | RepoKind::Apparent => {
                let name = self.canonical_repo(label, from_path)?;
                let root = self.repo_root(&name);
                canonical_repo_res = (!name.is_empty()).then_some(name);
                (root, PathBuf::new())
            }
            RepoKind::Current => self
                .resolve_workspace(from_path)
                .ok_or_else(|| anyhow!("not in a Bazel repository"))?,
        };

        // Loading targets using a relative label causes them to be resolved from the closest package to the importing file.
        let resolved_path = if label.is_relative() {
            package
        } else {
            root.join(label.package())
        }
        .join(label.target());

        Ok(Some(ResolvedLabel {
            resolved_path,
            canonical_repo: canonical_repo_res,
        }))
    }

    fn resolve_workspace(&self, from: &Path) -> Option<(PathBuf, PathBuf)> {
        // Generated repositories can lack both MODULE.bazel and REPO.bazel.
        let root = self.repo_for_path(from).map(|name| self.repo_root(name));
        let mut package = None;
        for dir in from.parent()?.ancestors() {
            if package.is_none()
                && (dir.join("BUILD.bazel").is_file() || dir.join("BUILD").is_file())
            {
                package = Some(dir);
            }
            if root.as_deref() == Some(dir)
                || dir.join("MODULE.bazel").is_file()
                || dir.join("REPO.bazel").is_file()
            {
                return Some((dir.to_owned(), package.unwrap_or(dir).to_owned()));
            }
        }
        None
    }

    fn canonical_repo(&self, label: &Label, from: &Path) -> anyhow::Result<String> {
        if label.kind() == RepoKind::Canonical {
            return Ok(label.repo().to_owned());
        }
        let from_repo = self
            .repo_for_path(from)
            .ok_or_else(|| anyhow!("{} is outside the Bazel project", from.display()))?;
        let name = self
            .bazel_client
            .resolve_repo_from_mapping(label.repo(), from_repo)?
            .ok_or_else(|| {
                anyhow!(
                    "Could not resolve repository @{} from current repository mapping",
                    label.repo()
                )
            })?;
        if !name.is_empty() && self.output_base().is_none() {
            return Err(MappingPending.into());
        }
        Ok(name)
    }

    /// Bazel reports this directory after startup if no previous session did.
    pub(crate) fn output_base(&self) -> Option<PathBuf> {
        let base = self.output_base.read();
        base.is_absolute().then(|| base.clone())
    }

    fn external(&self) -> PathBuf {
        self.output_base.read().join("external")
    }

    pub(crate) fn mapping_pending(&self, repo: &str) -> bool {
        self.bazel_client.mapping_pending(repo)
    }

    pub(crate) fn repo_root(&self, canonical: &str) -> PathBuf {
        if canonical.is_empty() {
            self.workspace.clone()
        } else {
            self.external().join(canonical)
        }
    }

    fn maybe_intern_file(
        &self,
        path: PathBuf,
        from: FileId,
        fetch_repo_on_err: Option<String>,
    ) -> anyhow::Result<(FileId, Option<String>)> {
        // If we've already interned this file, then simply return the file id.
        let (file_id, contents) = match self.interner.lookup_by_path_buf(&path) {
            Some(file_id) => (file_id, None),
            None => {
                let contents = match fs::read_to_string(&path) {
                    Ok(contents) => contents,
                    Err(err) => {
                        if let Some(canonical_repo) = fetch_repo_on_err {
                            if !self
                                .external()
                                .join(&canonical_repo)
                                .try_exists()
                                .ok()
                                .unwrap_or_default()
                            {
                                let _ = self.fetch_repo_sender.send(
                                    Task::FetchExternalRepoRequest(FetchExternalRepoRequest {
                                        file_id: from,
                                        repo: canonical_repo,
                                    }),
                                );
                            }
                        }
                        return Err(err.into());
                    }
                };

                (self.interner.intern_path(path), Some(contents))
            }
        };

        Ok((file_id, contents))
    }

    pub(crate) fn repo_for_path<'a>(&self, path: &'a Path) -> Option<&'a str> {
        match path.strip_prefix(self.external()) {
            Ok(stripped) => stripped
                .components()
                .next()
                .as_ref()
                .and_then(|component| component.as_os_str().to_str()),
            Err(_) => {
                if path.starts_with(&self.workspace) {
                    Some("")
                } else {
                    None
                }
            }
        }
    }
}

impl FileLoader for DefaultFileLoader {
    fn read_file(&self, id: FileId) -> anyhow::Result<String> {
        Ok(fs::read_to_string(self.interner.lookup_by_file_id(id))?)
    }

    fn external_build(
        &self,
        repo: &str,
        package: &str,
        from: FileId,
    ) -> Option<(FileId, Option<String>)> {
        let spec = format!("{repo}//{package}:BUILD");
        let label = Label::parse(&spec).ok()?;
        if package.split('/').any(|p| matches!(p, ".." | "."))
            || package.starts_with('/')
            || matches!(label.repo(), "." | "..")
        {
            return None;
        }
        let canonical = self
            .canonical_repo(&label, &self.interner.lookup_by_file_id(from))
            .ok()?;
        let root = self.repo_root(&canonical);
        let dir = root.join(package);
        let path = ["BUILD.bazel", "BUILD"]
            .into_iter()
            .map(|name| dir.join(name))
            .find(|path| path.is_file())?;
        self.maybe_intern_file(path, from, None).ok()
    }

    fn resolve_path(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<ResolvedPath>> {
        if dialect != Dialect::Bazel {
            return Ok(None);
        }

        // Parse the load path as a Bazel label.
        let label = match Label::parse(path) {
            Ok(label) => label,
            Err(err) => return Err(anyhow!("error parsing label: {}", err.err)),
        };

        let resolved_label = try_opt!(self.resolve_label(&label, from)?);
        if let Some(repo) = &resolved_label.canonical_repo {
            if !self.repo_root(repo).exists() {
                let _ = self.fetch_repo_sender.send(Task::FetchExternalRepoRequest(
                    FetchExternalRepoRequest {
                        file_id: from,
                        repo: repo.clone(),
                    },
                ));
                return Ok(None);
            }
        }
        let res = if fs::metadata(&resolved_label.resolved_path)
            .ok()
            .map(|metadata| metadata.is_file())
            .unwrap_or_default()
        {
            ResolvedPath::Source {
                path: resolved_label.resolved_path,
            }
        } else {
            if label.target().is_empty() {
                return Ok(None);
            }

            let mut parent = resolved_label.resolved_path.as_path();
            for _ in Path::new(label.target()).components() {
                parent = try_opt!(parent.parent());
            }
            let path = try_opt!(["BUILD.bazel", "BUILD"]
                .into_iter()
                .map(|name| parent.join(name))
                .find(|p| p.is_file()));
            // If we've already interned this file, then simply return the file id.
            let (build_file, contents) =
                self.maybe_intern_file(path, from, resolved_label.canonical_repo)?;

            ResolvedPath::BuildTarget {
                build_file,
                target: label.target().to_string(),
                contents,
            }
        };

        Ok(Some(res))
    }

    fn load_file(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<LoadFileResult>> {
        let (path, info, canonical_repo) = match dialect {
            Dialect::Standard => {
                // Find the importing file's directory.
                let mut from_path = self.interner.lookup_by_file_id(from);
                assert!(from_path.pop());

                // Resolve the given path relative to the importing file's directory.
                (from_path.join(path).canonicalize()?, None, None)
            }
            Dialect::Bazel => {
                // Parse the load path as a Bazel label.
                let label = match Label::parse(path) {
                    Ok(label) => label,
                    Err(err) => return Err(anyhow!("error parsing label: {}", err.err)),
                };

                // Only .bzl files can be loaded.
                if !label.target().ends_with(".bzl") {
                    bail!("cannot load a non-bzl file");
                }

                let ResolvedLabel {
                    resolved_path,
                    canonical_repo,
                } = match self.resolve_label(&label, from) {
                    // The file is analyzed again once the mapping arrives.
                    Err(err) if err.is::<MappingPending>() => return Ok(None),
                    label => try_opt!(label?),
                };

                let is_external = !resolved_path.starts_with(&self.workspace);
                (
                    resolved_path,
                    Some(FileInfo::Bazel {
                        api_context: APIContext::Bzl,
                        is_external,
                    }),
                    canonical_repo,
                )
            }
        };

        let (file_id, contents) = self.maybe_intern_file(path, from, canonical_repo)?;
        Ok(Some(LoadFileResult {
            file_id,
            dialect,
            info,
            contents,
        }))
    }

    fn list_load_candidates(
        &self,
        path: &str,
        dialect: Dialect,
        from: FileId,
    ) -> anyhow::Result<Option<Vec<LoadItemCandidate>>> {
        let from_path = self.interner.lookup_by_file_id(from);
        match dialect {
            Dialect::Standard => {
                let from_dir = from_path.parent().unwrap();
                let has_trailing_slash = path.ends_with(MAIN_SEPARATOR);
                let mut path = from_dir.join(path);
                if !has_trailing_slash && !path.pop() {
                    return Ok(None);
                }

                let path = path.canonicalize()?;
                let mut candidates = vec![];
                let readdir = fs::read_dir(path)?;

                for entry in readdir {
                    let entry = entry?;
                    let file_type = entry.file_type()?;
                    if file_type.is_file() {
                        if let Some(name) = entry.file_name().to_str() {
                            if name.ends_with(".star") || name.ends_with(".sky") {
                                candidates.push(LoadItemCandidate {
                                    kind: LoadItemCandidateKind::File,
                                    path: name.to_string(),
                                    replace_trailing_slash: false,
                                })
                            }
                        }
                    }
                }

                Ok(Some(candidates))
            }
            Dialect::Bazel => {
                // Determine the loading file's workspace root and package.
                let (mut root, package) = try_opt!(self.resolve_workspace(&from_path));
                let (label, err) = match Label::parse(path) {
                    Ok(label) => (label, None),
                    Err(PartialParse { partial, err }) => (partial, Some(err)),
                };

                if !label.has_leading_slashes()
                    && !label.is_relative()
                    && err != Some(ParseError::InvalidRepo)
                {
                    return Ok(match label.kind() {
                        RepoKind::Apparent => Some(
                            self.bazel_client
                                .repo_mapping_keys(try_opt!(self.repo_for_path(&from_path)))?
                                .into_iter()
                                .map(|repo| LoadItemCandidate {
                                    kind: LoadItemCandidateKind::Directory,
                                    path: repo,
                                    replace_trailing_slash: false,
                                })
                                .collect(),
                        ),
                        RepoKind::Canonical => Some(
                            fs::read_dir(self.external())?
                                .filter_map(|entry| {
                                    let entry = entry.ok()?;
                                    entry.path().is_dir().then(|| LoadItemCandidate {
                                        kind: LoadItemCandidateKind::Directory,
                                        path: entry.file_name().to_string_lossy().to_string(),
                                        replace_trailing_slash: false,
                                    })
                                })
                                .collect(),
                        ),
                        _ => None,
                    });
                }

                match label.kind() {
                    RepoKind::Apparent | RepoKind::Canonical => {
                        root = self.repo_root(&self.canonical_repo(&label, &from_path)?);
                    }
                    RepoKind::Current => {}
                }

                match err {
                    Some(ParseError::EmptyPackage) => {
                        // An empty package usually indicates that the user is about to
                        // starting typing the package name.
                        read_dir_packages_and_targets(root, false).map(Some)
                    }

                    Some(ParseError::EmptyTarget) => {
                        // Same logic as above, but for the target.
                        read_dir_targets(if label.is_relative() {
                            package
                        } else {
                            root.join(label.package())
                        })
                        .map(Some)
                    }

                    Some(ParseError::InvalidPackageEndingSlash) | None => {
                        // TODO(withered-magic): Handle targets like in `//foo:bar/baz.bzl`.
                        if label.is_relative() {
                            // If the label is relative, check for target candidates in the current package.
                            read_dir_targets(package).map(Some)
                        } else if !label.target().is_empty() && !label.has_target_shorthand() {
                            // Check for target candidates in the label's package.
                            let package_dir = root.join(label.package());
                            let (target_dir, _) =
                                try_opt!(strip_slashes_or_pop_dir(label.target()));
                            read_dir_targets(package_dir.join(target_dir)).map(Some)
                        } else {
                            // Otherwise, find package candidates.
                            let (package_dir, has_trailing_slash) =
                                try_opt!(strip_slashes_or_pop_dir(label.package()));
                            read_dir_packages_and_targets(
                                root.join(package_dir),
                                has_trailing_slash,
                            )
                            .map(Some)
                        }
                    }

                    _ => {
                        // Don't offer completions for any other parsing errors.
                        Ok(None)
                    }
                }
            }
        }
    }

    fn resolve_build_file(&self, file_id: FileId) -> Option<String> {
        let path = self.interner.lookup_by_file_id(file_id);
        let directory = if crate::workspace::is_build(&path) {
            path.parent()?.to_owned()
        } else {
            crate::workspace::package(&self.workspace, &path)?
        };
        Some(
            directory
                .strip_prefix(&self.workspace)
                .ok()?
                .to_str()?
                .replace('\\', "/"),
        )
    }
}

fn read_dir_packages_and_targets(
    path: impl AsRef<Path>,
    has_trailing_slash: bool,
) -> anyhow::Result<Vec<LoadItemCandidate>> {
    Ok(fs::read_dir(path)?
        .flatten()
        .filter_map(|entry| {
            entry
                .file_type()
                .map(|file_type| (file_type, entry.file_name()))
                .ok()
        })
        .filter_map(|(file_type, file_name)| {
            file_name.to_str().and_then(|file_name| {
                let (kind, path, replace_trailing_slash) = if file_type.is_dir() {
                    (
                        LoadItemCandidateKind::Directory,
                        file_name.to_string(),
                        false,
                    )
                } else if file_name.ends_with(".bzl") {
                    (
                        LoadItemCandidateKind::File,
                        format!(":{}", file_name),
                        has_trailing_slash,
                    )
                } else {
                    return None;
                };
                Some(LoadItemCandidate {
                    kind,
                    path,
                    replace_trailing_slash,
                })
            })
        })
        .collect())
}

fn read_dir_targets(path: impl AsRef<Path>) -> anyhow::Result<Vec<LoadItemCandidate>> {
    Ok(fs::read_dir(path)?
        .flatten()
        .filter_map(|entry| {
            entry
                .file_type()
                .map(|file_type| (file_type, entry.file_name()))
                .ok()
        })
        .filter_map(|(file_type, file_name)| {
            file_name.to_str().and_then(|file_name| {
                Some(LoadItemCandidate {
                    kind: if file_type.is_dir() {
                        LoadItemCandidateKind::Directory
                    } else if file_name.ends_with(".bzl") {
                        LoadItemCandidateKind::File
                    } else {
                        return None;
                    },
                    path: file_name.to_string(),
                    replace_trailing_slash: false,
                })
            })
        })
        .collect())
}

fn strip_slashes_or_pop_dir(input: &str) -> Option<(PathBuf, bool)> {
    Some(if input.ends_with('/') {
        (PathBuf::from(input.trim_end_matches('/')), true)
    } else {
        let mut target_dir = PathBuf::from(input);
        if !target_dir.pop() {
            return None;
        }
        (target_dir, false)
    })
}

pub(crate) fn dialect_and_api_context_for_workspace_path(
    workspace: impl AsRef<Path>,
    path: impl AsRef<Path>,
) -> Option<(Dialect, Option<APIContext>)> {
    let path = path.as_ref();
    let basename = path.file_name().and_then(|name| name.to_str())?;
    Some(match basename {
        "BUILD" | "BUILD.bazel" => (Dialect::Bazel, Some(APIContext::Build)),
        "REPO.bazel" => (Dialect::Bazel, Some(APIContext::Repo)),
        "VENDOR.bazel" => (Dialect::Bazel, Some(APIContext::Vendor)),
        "MODULE.bazel" => (Dialect::Bazel, Some(APIContext::Module)),
        path if path.ends_with(".MODULE.bazel") => (Dialect::Bazel, Some(APIContext::Module)),
        path if path.ends_with(".BUILD.bazel") || path.ends_with(".BUILD") => {
            (Dialect::Bazel, Some(APIContext::Build))
        }
        path if path.ends_with(".cquery") || path.ends_with(".query.bzl") => {
            (Dialect::Bazel, Some(APIContext::Cquery))
        }
        _ => match path.extension().and_then(|ext| ext.to_str()) {
            Some("bzl") => (Dialect::Bazel, Some(APIContext::Bzl)),
            _ => {
                if path == workspace.as_ref().join("tools/build_rules/prelude_bazel") {
                    (Dialect::Bazel, Some(APIContext::Prelude))
                } else {
                    (Dialect::Standard, None)
                }
            }
        },
    })
}
