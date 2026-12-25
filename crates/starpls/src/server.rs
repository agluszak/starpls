use std::collections::BTreeSet;
use std::fs;
use std::mem;
use std::panic;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use log::debug;
use log::error;
use log::info;
use lsp_server::Connection;
use lsp_server::ReqQueue;
use parking_lot::RwLock;
use rustc_hash::FxHashSet;
use starpls_bazel::build_language::decode_rules;
use starpls_bazel::client::BazelCLI;
use starpls_bazel::client::BazelClient;
use starpls_bazel::client::Update;
use starpls_bazel::decode_builtins;
use starpls_bazel::APIContext;
use starpls_bazel::Builtins;
use starpls_common::Dialect;
use starpls_common::FileId;
use starpls_common::FileInfo;
use starpls_ide::Analysis;
use starpls_ide::AnalysisSnapshot;
use starpls_ide::Change;

use crate::config::ServerConfig;
use crate::debouncer::AnalysisDebouncer;
use crate::diagnostics::DiagnosticsManager;
use crate::document::DefaultFileLoader;
use crate::document::DocumentChangeKind;
use crate::document::DocumentManager;
use crate::document::PathInterner;
use crate::event_loop::FetchExternalReposProgress;
use crate::event_loop::Task;
use crate::task_pool::TaskPool;
use crate::task_pool::TaskPoolHandle;

#[derive(Default)]
pub(crate) struct TargetQuery {
    full: bool,
    packages: BTreeSet<String>,
    invalidated: bool,
    token: Arc<()>,
}

impl TargetQuery {
    fn include(&mut self, packages: Option<BTreeSet<String>>) {
        if let Some(packages) = packages {
            self.packages.extend(packages);
            // Bound the combined query after coalescing saves. Leave room
            // for the query expression and per-pattern quoting on Linux.
            if self.packages.iter().map(|pkg| pkg.len() + 5).sum::<usize>() >= 120_000 {
                self.full = true;
                self.packages.clear();
            }
        } else {
            self.full = true;
        }
    }

    pub fn retry(&mut self, failed: bool) -> bool {
        if self.invalidated {
            return true;
        }
        // A failed full query must not block known packages indefinitely.
        if failed && self.full && !self.packages.is_empty() {
            self.full = false;
            return true;
        }
        false
    }

    pub fn scope(&self) -> Option<&BTreeSet<String>> {
        (!self.full).then_some(&self.packages)
    }
}

pub(crate) struct Server {
    pub(crate) loader: Arc<DefaultFileLoader>,
    pub(crate) requests: std::collections::HashMap<lsp_server::RequestId, Arc<()>>,
    pub(crate) scan_cache: Arc<crate::workspace::DiskCache>,
    pub(crate) checks: crate::modules::Checks,
    pub(crate) module_token: Option<Arc<()>>,
    pub(crate) scan_token: Arc<()>,
    pub(crate) workspace: Arc<crate::workspace::Workspace>,
    pub(crate) deferred_requests: Vec<lsp_server::Request>,
    pub(crate) flag_worker: TaskPool<Task>,
    /// Runs commands that wait for Bazel's lock, one at a time.
    bazel_worker: TaskPool<Task>,
    /// Whether the native rules are known, or can't be.
    pub(crate) rules_ready: bool,
    bazel_failed: bool,
    pub(crate) flags: Arc<crate::bazelrc::Flags>,
    pub(crate) config: Arc<ServerConfig>,
    pub(crate) connection: Connection,
    pub(crate) req_queue: ReqQueue<(), ()>,
    pub(crate) task_pool_handle: TaskPoolHandle<Task>,
    pub(crate) document_manager: Arc<RwLock<DocumentManager>>,
    pub(crate) diagnostics_manager: DiagnosticsManager,
    pub(crate) analysis: Analysis,
    pub(crate) analysis_debouncer: AnalysisDebouncer,
    pub(crate) analysis_requested_for_files: Option<Vec<FileId>>,
    pub(crate) bazel_client: Arc<dyn BazelClient>,
    pub(crate) pending_repos: FxHashSet<String>,
    pub(crate) pending_files: FxHashSet<FileId>,
    pub(crate) force_analysis_for_files: FxHashSet<FileId>,
    pub(crate) fetched_repos: FxHashSet<String>,
    pub(crate) fetching_files: FxHashSet<FileId>,
    pub(crate) target_query: Option<TargetQuery>,
}

pub(crate) struct ServerSnapshot {
    pub(crate) pending_mapping: std::sync::OnceLock<String>,
    pub(crate) loader: Arc<DefaultFileLoader>,
    pub(crate) request: Option<std::sync::Weak<()>>,
    pub(crate) workspace: Arc<crate::workspace::Workspace>,
    pub(crate) config: Arc<ServerConfig>,
    pub(crate) analysis_snapshot: AnalysisSnapshot,
    pub(crate) document_manager: Arc<RwLock<DocumentManager>>,
}

impl Server {
    pub(crate) fn new(connection: Connection, config: ServerConfig) -> anyhow::Result<Self> {
        // Create the task pool for processing incoming requests.
        let (task_pool_sender, task_pool_receiver) = crossbeam_channel::unbounded();
        let task_pool = TaskPool::with_num_threads(task_pool_sender.clone(), 4)?;
        let task_pool_handle = TaskPoolHandle::new(task_pool_receiver, task_pool);

        // A build can hold Bazel's lock for many minutes. Start with what the
        // disk and the last session tell, and let Bazel's answers replace it.
        let root = std::env::current_dir()
            .ok()
            .and_then(|cwd| crate::bazel::workspace_root(&cwd));
        info!("workspace root: {root:?}");
        let updates = task_pool_sender.clone();
        let bazel_client = Arc::new(
            config
                .args
                .bazel_path
                .as_ref()
                .map(BazelCLI::new)
                .unwrap_or_default()
                .background(
                    root.clone(),
                    crate::modules::cache_dir()
                        .unwrap_or_else(|| std::env::temp_dir().join("starpls"))
                        .join("bazel"),
                    root.as_deref().map(crate::bazel::saved).unwrap_or_default(),
                    move |update| {
                        let _ = updates.send(match update {
                            Update::Mappings => Task::MappingReady,
                            Update::Failed(message) => Task::BazelFailed(message),
                        });
                    },
                ),
        );
        if root.is_some() {
            let _ = bazel_client.repo_mapping_keys("");
        }
        let root = root.unwrap_or_default();

        let path_interner = Arc::new(PathInterner::default());
        let loader = DefaultFileLoader::new(
            bazel_client.clone(),
            path_interner.clone(),
            root.clone(),
            bazel_client.output_base(),
            task_pool_sender.clone(),
        );
        let loader = Arc::new(loader);
        let mut analysis = Analysis::new(loader.clone(), Default::default());

        let mut workspace = crate::workspace::Workspace::new(root.clone());
        let builtins = load_bazel_builtins();
        workspace.set_rules_docs(&builtins);
        analysis.set_builtin_defs(builtins, Default::default());

        // Check for a prelude file. We skip verifying that `//tools/build_tools` is actually a package (i.e.
        // that it actually contains a `BUILD.bazel`) file for simplicity.
        if let Ok((prelude, contents)) = load_bazel_prelude(&root) {
            info!("found prelude file at {:?}", prelude);
            let file_id = path_interner.intern_path(prelude);
            let mut change = Change::default();
            change.create_file(
                file_id,
                Dialect::Bazel,
                Some(FileInfo::Bazel {
                    api_context: APIContext::Bzl,
                    is_external: false,
                }),
                contents,
            );
            analysis.apply_change(change);
            analysis.set_bazel_prelude_file(file_id);
        }

        let analysis_debounce_interval = config.args.analysis_debounce_interval;
        let server = Server {
            loader,
            requests: Default::default(),
            scan_cache: Default::default(),
            checks: crate::modules::Checks::new(TaskPool::with_num_threads(
                task_pool_sender.clone(),
                4,
            )?),
            module_token: None,
            scan_token: Default::default(),
            deferred_requests: Vec::new(),
            // A cold flag catalog must not occupy all interactive workers.
            flag_worker: TaskPool::with_num_threads(task_pool_sender.clone(), 1)?,
            bazel_worker: TaskPool::with_num_threads(task_pool_sender.clone(), 1)?,
            rules_ready: false,
            bazel_failed: false,
            flags: Default::default(),
            workspace: Arc::new(workspace),
            config: Arc::new(config),
            connection,
            req_queue: Default::default(),
            task_pool_handle,
            document_manager: Arc::new(RwLock::new(DocumentManager::new(path_interner, root))),
            diagnostics_manager: Default::default(),
            analysis,
            analysis_debouncer: AnalysisDebouncer::new(
                Duration::from_millis(analysis_debounce_interval),
                task_pool_sender,
            ),
            analysis_requested_for_files: None,
            bazel_client,
            pending_repos: Default::default(),
            pending_files: Default::default(),
            force_analysis_for_files: Default::default(),
            fetched_repos: Default::default(),
            fetching_files: Default::default(),
            target_query: None,
        };

        let client = server.bazel_client.clone();
        // A wrong guess is corrected once Bazel answers.
        let version = std::env::var("USE_BAZEL_VERSION")
            .or_else(|_| fs::read_to_string(server.workspace.root.join(".bazelversion")))
            .unwrap_or_default()
            .trim()
            .to_owned();
        server.flag_worker.spawn_with_sender(move |sender| {
            // These change only with the Bazel version. Asking takes a second.
            let path =
                crate::modules::cache(Path::new("rules"), &version).map(|p| p.with_extension("pb"));
            let old = path
                .as_ref()
                .and_then(|path| fs::read(path).ok().or_else(|| newest_rules(path)));
            let saved = old.as_deref().and_then(|old| decode_rules(old).ok());
            let known = saved.is_some();
            if let Some(rules) = saved {
                let _ = sender.send(Task::Rules(Ok(Box::new(rules))));
            }
            let rules = client.build_language().and_then(|new| {
                if known
                    && old.as_ref() == Some(&new)
                    && path.as_ref().is_some_and(|path| path.is_file())
                {
                    return Ok(None);
                }
                let rules = decode_rules(&new)?;
                if let Some(path) = path {
                    let _ = crate::modules::write_cache(&path, &new);
                }
                Ok(Some(rules))
            });
            let _ = match rules {
                Ok(None) => Ok(()),
                Ok(Some(rules)) => sender.send(Task::Rules(Ok(Box::new(rules)))),
                Err(err) if known => {
                    sender.send(Task::BazelFailed(format!("failed to run Bazel: {err}")))
                }
                Err(err) => sender.send(Task::Rules(Err(format!("failed to run Bazel: {err}")))),
            };
        });
        Ok(server)
    }

    pub(crate) fn set_rules(&mut self, rules: Result<Box<Builtins>, String>) {
        match rules {
            Ok(rules) => {
                Arc::make_mut(&mut self.workspace).set_rules(&rules);
                self.analysis
                    .set_builtin_defs(load_bazel_builtins(), *rules);
                self.analysis.apply_change(Default::default());
            }
            Err(err) => self.bazel_failed(&err),
        }
        self.rules_ready = true;
        if self.workspace.root.as_os_str().is_empty() {
            Arc::make_mut(&mut self.workspace).ready = true;
        } else {
            self.rescan();
        }
    }

    pub(crate) fn bazel_failed(&mut self, message: &str) {
        error!("{message}");
        if !mem::replace(&mut self.bazel_failed, true) {
            self.send_error_message(&format!(
                "Bazel support is limited. {}",
                message.lines().next().unwrap_or_default()
            ));
        }
    }

    /// Whether labels in this file need a repository mapping that Bazel hasn't
    /// returned yet. Requests the mapping if necessary.
    pub(crate) fn awaiting_mapping(&self, path: &Path, contents: &str) -> bool {
        contents.contains('@')
            && !crate::navigation::is_rust(path)
            && (self.bazel_client.mapping_pending("")
                || self.loader.repo_for_path(path).is_some_and(|repo| {
                    let _ = self.bazel_client.repo_mapping_keys(repo);
                    self.bazel_client.mapping_pending(repo)
                }))
    }

    pub(crate) fn refresh_modules(&mut self) {
        let module = Arc::new(());
        let token = Arc::downgrade(&module);
        self.module_token = Some(module);
        let root = self.workspace.root.clone();
        let client = self.bazel_client.clone();
        self.bazel_worker.spawn(move || {
            let mut registry = crate::modules::Registry::load(&root);
            if let Ok(bytes) = client.module_graph(token.clone())
                && let Ok(graph) = serde_json::from_slice(&bytes)
            {
                registry.graph(&graph);
            }
            registry.graph_loaded = true;
            Task::Modules(token, Arc::new(registry))
        });
    }

    pub(crate) fn rescan(&mut self) {
        if self.workspace.root.as_os_str().is_empty() {
            return;
        }
        let previous = self.scan_cache.clone();
        let debounce = self.workspace.ready;
        self.scan_token = Arc::new(());
        let token = Arc::downgrade(&self.scan_token);
        let root = self.workspace.root.clone();
        let exclusions = Arc::new(crate::workspace::Exclusions::read(&root));
        Arc::make_mut(&mut self.workspace).exclusions = exclusions.clone();
        self.task_pool_handle.spawn(move || {
            if debounce && token.strong_count() != 0 {
                std::thread::sleep(Duration::from_millis(40));
            }
            let start = std::time::Instant::now();
            let (entries, cache) = crate::workspace::scan_cached(
                &root,
                &exclusions,
                || token.strong_count() == 0,
                &previous,
            );
            if token.strong_count() != 0 {
                debug!("scanned {} files in {:?}", entries.len(), start.elapsed());
            }
            let registry = crate::modules::Registry::load(&root);
            Task::Indexed(token, entries, cache, Arc::new(registry))
        });
    }

    pub(crate) fn snapshot(&self) -> ServerSnapshot {
        ServerSnapshot {
            pending_mapping: Default::default(),
            loader: self.loader.clone(),
            request: None,
            workspace: self.workspace.clone(),
            config: self.config.clone(),
            analysis_snapshot: self.analysis.snapshot(),
            document_manager: Arc::clone(&self.document_manager),
        }
    }

    pub(crate) fn process_changes(&mut self) -> (Vec<FileId>, bool) {
        let mut change = Change::default();
        let mut document_manager = self.document_manager.write();
        let (has_opened_or_closed_documents, changes) = document_manager.take_changes();
        let changed_file_ids = changes.iter().map(|(file_id, _)| *file_id).collect();

        if changes.is_empty() && self.force_analysis_for_files.is_empty() {
            return (changed_file_ids, has_opened_or_closed_documents);
        }

        let mut prelude_file = None;
        let mut sources = Vec::new();

        for (file_id, change_kind) in changes {
            let document = match document_manager.get(file_id) {
                Some(document) => document,
                None => continue,
            };
            let path = document_manager.lookup_by_file_id(file_id);
            if crate::bazelrc::is_rc(&path) {
                if self
                    .workspace
                    .exclusions
                    .allows(&self.workspace.root, &path)
                    && let Some(entry) =
                        crate::workspace::summarize(&self.workspace.root, &path, &document.contents)
                {
                    Arc::make_mut(&mut self.workspace).update(path, entry, &mut self.analysis);
                }
                continue;
            }
            if crate::workspace::is_source(&path)
                && self
                    .workspace
                    .exclusions
                    .allows(&self.workspace.root, &path)
            {
                sources.push((file_id, path));
            }
            match change_kind {
                DocumentChangeKind::Create => {
                    if matches!(
                        document.info,
                        Some(FileInfo::Bazel {
                            api_context: APIContext::Prelude,
                            ..
                        })
                    ) {
                        prelude_file = Some(file_id)
                    }

                    change.create_file(
                        file_id,
                        document.dialect,
                        document.info.clone(),
                        document.contents.clone(),
                    );
                }
                DocumentChangeKind::Update => {
                    change.update_file(file_id, document.contents.clone());
                }
            }
        }

        drop(document_manager);

        // Apply the change to our analyzer. This will cancel any affected active Salsa operations.
        self.analysis.apply_change(change);
        for (id, path) in sources {
            if let Some((syntax, lines)) = self.analysis.parsed_file(id)
                && let Some(summary) =
                    crate::workspace::summarize_parsed(&self.workspace.root, &path, syntax, lines)
                && self.workspace.files.get(&path) != Some(&summary)
            {
                let ws = Arc::make_mut(&mut self.workspace);
                if !ws.disk_loads.contains_key(&path) {
                    let disk = ws
                        .files
                        .get(&path)
                        .map(|f| f.loads.clone())
                        .unwrap_or_default();
                    ws.disk_loads.insert(path.clone(), disk);
                }
                ws.update(path, summary, &mut self.analysis);
            }
        }
        if let Some(prelude_file) = prelude_file {
            self.analysis.set_bazel_prelude_file(prelude_file);
        }

        (changed_file_ids, true)
    }

    pub(crate) fn send_request<R: lsp_types::request::Request>(&mut self, params: R::Params) {
        let req = self
            .req_queue
            .outgoing
            .register(R::METHOD.to_string(), params, ());
        self.send(req.into());
    }

    pub(crate) fn complete_request(&mut self, resp: lsp_server::Response) {
        self.req_queue.outgoing.complete(resp.id);
    }

    pub(crate) fn send_notification<N: lsp_types::notification::Notification>(
        &self,
        params: N::Params,
    ) {
        let not = lsp_server::Notification::new(N::METHOD.to_string(), params);
        self.send(not.into());
    }

    pub(crate) fn send(&self, message: lsp_server::Message) {
        self.connection.sender.send(message).unwrap();
    }

    pub(crate) fn send_error_message(&self, message: &str) {
        self.send_notification::<lsp_types::notification::ShowMessage>(
            lsp_types::ShowMessageParams {
                message: message.to_string(),
                typ: lsp_types::MessageType::ERROR,
            },
        )
    }

    pub(crate) fn fetch_bazel_external_repos(&mut self) {
        let repos = mem::take(&mut self.pending_repos);
        self.fetching_files = mem::take(&mut self.pending_files);
        let bazel_client = self.bazel_client.clone();

        self.fetched_repos.extend(repos.clone());
        self.bazel_worker.spawn_with_sender(move |sender| {
            sender
                .send(Task::FetchExternalRepos(FetchExternalReposProgress::Begin(
                    repos.clone(),
                )))
                .unwrap();

            let mut failed_repos = vec![];

            for repo in &repos {
                debug!("fetching external repository \"@@{}\"", repo);
                if let Err(err) = bazel_client.fetch_repo(repo) {
                    failed_repos.push(repo.clone());
                    error!(
                        "failed to fetch external repository \"@@{}\": {}",
                        repo, err
                    );
                }
            }

            sender
                .send(Task::FetchExternalRepos(FetchExternalReposProgress::End(
                    failed_repos,
                )))
                .unwrap();
        });
    }

    pub(crate) fn refresh_targets(&mut self, packages: Option<BTreeSet<String>>) {
        if self.workspace.root.as_os_str().is_empty() {
            return;
        }
        if let Some(query) = &mut self.target_query {
            // Discard the stale result, but retain each requested package even
            // if a full scan is needed. A broken neighbor can block //....
            query.include(packages);
            query.invalidated = true;
            query.token = Arc::new(());
            return;
        }
        let mut query = TargetQuery::default();
        query.include(packages);
        self.start_target_query(query);
    }

    pub(crate) fn start_target_query(&mut self, mut query: TargetQuery) {
        query.invalidated = false;
        let packages = query.scope().cloned();
        let token = Arc::downgrade(&query.token);
        self.target_query = Some(query);
        let client = self.bazel_client.clone();
        self.bazel_worker.spawn(move || {
            std::thread::sleep(Duration::from_millis(65));
            if token.strong_count() == 0 {
                return Task::WorkspaceTargets(None);
            }
            debug!(
                "refreshing Bazel targets, package count: {:?}",
                packages.as_ref().map(BTreeSet::len)
            );
            let targets = client
                .query_workspace_targets(packages.as_ref(), token.clone())
                .map_err(|err| {
                    if token.strong_count() != 0 {
                        error!("failed to query workspace targets: {err}");
                    }
                })
                .ok();
            Task::WorkspaceTargets(targets)
        });
    }
}

impl ServerSnapshot {
    pub fn cancelled(&self) -> bool {
        self.request
            .as_ref()
            .is_some_and(|token| token.strong_count() == 0)
    }
}
impl panic::RefUnwindSafe for ServerSnapshot {}

/// Rules of another Bazel version are close enough until Bazel answers. It may
/// have to download the new version first.
fn newest_rules(path: &Path) -> Option<Vec<u8>> {
    let files = fs::read_dir(path.parent()?).ok()?;
    let newest = files
        .filter_map(|file| Some(file.ok()?.path()))
        .filter(|file| file.extension().is_some_and(|ext| ext == "pb"))
        .max_by_key(|file| file.metadata().and_then(|m| m.modified()).ok())?;
    fs::read(newest).ok()
}

pub(crate) fn load_bazel_builtins() -> Builtins {
    let data = include_bytes!("builtin/builtin.pb");

    // We want to crash if the bundled protobuf file is ever invalid.
    decode_builtins(&data[..]).expect("bug: invalid builtin.pb")
}

pub(crate) fn load_bazel_build_language(client: &dyn BazelClient) -> anyhow::Result<Builtins> {
    let build_language_output = client.build_language()?;
    decode_rules(&build_language_output)
}

fn load_bazel_prelude(workspace: impl AsRef<Path>) -> anyhow::Result<(PathBuf, String)> {
    let prelude = workspace.as_ref().join("tools/build_rules/prelude_bazel");
    let contents = fs::read_to_string(&prelude)?;
    Ok((prelude, contents))
}
