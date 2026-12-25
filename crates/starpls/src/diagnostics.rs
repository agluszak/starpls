use std::collections::BTreeSet;
use std::collections::HashMap;
use std::mem;

use lsp_types::Diagnostic;
use starpls_common::FileId;

#[derive(Default)]
pub(crate) struct DiagnosticsManager {
    diagnostics: HashMap<FileId, (i32, Vec<Diagnostic>)>,
    changed: BTreeSet<FileId>,
}

impl DiagnosticsManager {
    pub(crate) fn set_diagnostics(
        &mut self,
        file_id: FileId,
        version: i32,
        diagnostics: Vec<Diagnostic>,
    ) {
        self.diagnostics.insert(file_id, (version, diagnostics));
        self.changed.insert(file_id);
    }

    pub(crate) fn changed(&mut self, ids: impl Iterator<Item = FileId>) {
        self.changed.extend(ids);
    }

    pub(crate) fn take_changes(&mut self) -> BTreeSet<FileId> {
        mem::take(&mut self.changed)
    }

    // Registry lookups can finish independently of native analysis. Never
    // attach results for an older buffer to a new publishDiagnostics message.
    pub(crate) fn get_diagnostics(&self, file_id: FileId, version: i32) -> Vec<Diagnostic> {
        self.diagnostics
            .get(&file_id)
            .filter(|(v, _)| *v == version)
            .map(|(_, diagnostics)| diagnostics.clone())
            .unwrap_or_default()
    }
}
