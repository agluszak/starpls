use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use rayon::prelude::*;

use super::Dependencies;
use super::Lookup;
use super::Registry;
use crate::event_loop::Task;
use crate::server::Server;
use crate::task_pool::TaskPool;

pub(crate) struct Checks {
    worker: TaskPool<Task>,
    token: Arc<()>,
    pub(crate) dependencies: Dependencies,
    base: Arc<Registry>,
    pending: BTreeSet<String>,
    cached: BTreeMap<String, Lookup>,
}

impl Checks {
    pub(crate) fn new(worker: TaskPool<Task>) -> Self {
        Self {
            worker,
            token: Default::default(),
            dependencies: Default::default(),
            base: Default::default(),
            pending: Default::default(),
            cached: Default::default(),
        }
    }
}

impl Server {
    pub(crate) fn scan_dependencies(&mut self) {
        self.checks.token = Arc::new(());
        let token = Arc::downgrade(&self.checks.token);
        let snapshot = self.snapshot();
        self.task_pool_handle
            .spawn(move || Task::Dependencies(token, Dependencies::collect(&snapshot)));
    }

    pub(crate) fn set_registry(&mut self, registry: Arc<Registry>) {
        self.checks.base = registry;
        self.publish_versions();
        self.check_versions();
    }

    pub(crate) fn check_versions(&mut self) {
        let checks = &mut self.checks;
        self.diagnostics_manager
            .changed(checks.dependencies.files());
        if !self.workspace.ready && !checks.base.graph_loaded {
            return;
        }
        let mut requests = Vec::new();
        for package in checks.dependencies.packages() {
            if let Some(url) = package.url(&checks.base, self.config.args.registry_url.as_deref())
                && !checks
                    .cached
                    .get(&url)
                    .is_some_and(|entry| entry.expires > Instant::now())
                && checks.pending.insert(url.clone())
            {
                requests.push((package.clone(), url));
            }
        }
        if !requests.is_empty() {
            checks.worker.spawn(move || {
                Task::Versions(
                    requests
                        .into_par_iter()
                        .map(|(package, url)| Lookup::run(package, url))
                        .collect(),
                )
            });
        }
    }

    pub(crate) fn versions_ready(&mut self, entries: Vec<Lookup>) {
        for entry in entries {
            self.checks.pending.remove(&entry.url);
            self.checks.cached.insert(entry.url.clone(), entry);
        }
        self.publish_versions();
    }

    fn publish_versions(&mut self) {
        let mut registry = self.checks.base.clone();
        let base = self.config.args.registry_url.as_deref();
        for entry in self.checks.cached.values() {
            if entry.package.url(&registry, base).as_ref() == Some(&entry.url) {
                entry.apply(Arc::make_mut(&mut registry));
            }
        }
        Arc::make_mut(&mut self.workspace).registry = registry;
        self.diagnostics_manager
            .changed(self.checks.dependencies.files());
    }
}
