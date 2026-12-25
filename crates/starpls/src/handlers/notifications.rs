use crate::convert;
use crate::server::Server;
use crate::utils::apply_document_content_changes;

pub(crate) fn did_open_text_document(
    server: &mut Server,
    params: lsp_types::DidOpenTextDocumentParams,
) -> anyhow::Result<()> {
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    if crate::modules::is_module(&path) && server.module_token.is_none() {
        server.refresh_modules();
    }
    server.document_manager.write().open(
        path,
        params.text_document.version,
        params.text_document.text,
    );
    Ok(())
}

pub(crate) fn did_close_text_document(
    server: &mut Server,
    params: lsp_types::DidCloseTextDocumentParams,
) -> anyhow::Result<()> {
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    server.document_manager.write().close(&path);
    if crate::modules::is_module(&path) {
        server.scan_dependencies();
    }
    // A discarded new buffer has no on-disk summary to restore.
    if server.workspace.files.contains_key(&path) && matches!(path.try_exists(), Ok(false)) {
        std::sync::Arc::make_mut(&mut server.workspace).remove(&path, &mut server.analysis);
    }
    Ok(())
}

pub(crate) fn did_change_text_document(
    server: &mut Server,
    params: lsp_types::DidChangeTextDocumentParams,
) -> anyhow::Result<()> {
    let mut document_manager = server.document_manager.write();
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    if let Some(text) = document_manager.rust.get_mut(&path) {
        *text = apply_document_content_changes(text.to_string(), params.content_changes).into();
    } else if let Some(file_id) = document_manager.lookup_by_path_buf(&path) {
        let Some(document) = document_manager.get(file_id) else {
            return Ok(());
        };
        let contents = document.contents.clone();
        let contents = apply_document_content_changes(contents, params.content_changes);
        document_manager.modify(file_id, contents, Some(params.text_document.version))
    }
    Ok(())
}

pub(crate) fn did_save_text_document(
    server: &mut Server,
    params: lsp_types::DidSaveTextDocumentParams,
) -> anyhow::Result<()> {
    let path = convert::path_buf_from_url(&params.text_document.uri)?;
    if crate::navigation::is_rust(&path) {
        return Ok(());
    }
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let exclusions = matches!(name, ".bazelignore" | "REPO.bazel");
    let module = name == "MODULE.bazel" || name.ends_with(".MODULE.bazel");
    if let Some(info) = server.workspace.files.get(&path) {
        let loads = info.loads.clone();
        std::sync::Arc::make_mut(&mut server.workspace)
            .disk_loads
            .insert(path.clone(), loads);
    }
    if crate::bazelrc::is_rc(&path) && server.module_token.is_some() {
        server.refresh_modules();
    }
    if exclusions || !supports_watching(server) {
        server.rescan();
    }
    if module {
        invalidate_modules(server);
    }
    if module || exclusions || crate::workspace::is_source(&path) {
        server.refresh_targets(server.workspace.affected_packages(&[path]));
    }
    Ok(())
}

fn invalidate_modules(server: &mut Server) {
    if server.module_token.is_some() {
        server.refresh_modules();
    }
    let external = server.document_manager.read().cached_external_files();
    server.analysis.forget_files(external);
    let ws = std::sync::Arc::make_mut(&mut server.workspace);
    ws.aliases = Default::default();
    server.bazel_client.clear_repo_mappings();
    server.fetched_repos.clear();
    server.pending_repos.clear();
    server.pending_files.clear();
    let _ = server.bazel_client.repo_mapping_keys("");
    server
        .force_analysis_for_files
        .extend(server.document_manager.read().open_files());
}

fn supports_watching(server: &Server) -> bool {
    let watches = server
        .config
        .caps
        .workspace
        .as_ref()
        .and_then(|w| w.did_change_watched_files.as_ref());
    watches.and_then(|w| w.dynamic_registration) == Some(true)
}

pub(crate) fn initialized(server: &mut Server) -> anyhow::Result<()> {
    if supports_watching(server) {
        let pattern = "**/{.bazelignore,REPO.bazel,BUILD,BUILD.bazel,MODULE.bazel,MODULE.bazel.lock,*.MODULE.bazel,*.bzl,*.bazelrc,.bazelrc,bazelrc,prelude_bazel}";
        let options = serde_json::json!({"watchers":[{"globPattern":pattern}]});
        let registration = lsp_types::Registration {
            id: "starpls-bazel-files".into(),
            method: "workspace/didChangeWatchedFiles".into(),
            register_options: Some(options),
        };
        server.send_request::<lsp_types::request::RegisterCapability>(
            lsp_types::RegistrationParams {
                registrations: vec![registration],
            },
        );
    }
    Ok(())
}

pub(crate) fn watched_files(
    server: &mut Server,
    params: lsp_types::DidChangeWatchedFilesParams,
) -> anyhow::Result<()> {
    use crate::document::DocumentSource;
    use crate::workspace;
    let mut rescan = !server.workspace.ready;
    let mut sources = Vec::new();
    let mut modules = false;
    let mut stale = vec![];
    for change in params.changes {
        let path = convert::path_buf_from_url(&change.uri)?;
        let Ok(relative) = path.strip_prefix(&server.workspace.root) else {
            continue;
        };
        if matches!(relative.to_str(), Some(".bazelignore" | "REPO.bazel")) {
            rescan = true;
            continue;
        }
        if server.workspace.root.as_os_str().is_empty()
            || !server
                .workspace
                .exclusions
                .allows(&server.workspace.root, &path)
        {
            continue;
        }
        if workspace::is_build(&path) && change.typ != lsp_types::FileChangeType::CHANGED {
            // Adding or deleting a BUILD changes the package of descendant .bzl files.
            rescan = true;
        }
        let docs = server.document_manager.read();
        if let Some(id) = docs.lookup_by_path_buf(&path) {
            if docs
                .get(id)
                .is_some_and(|d| matches!(d.source, DocumentSource::Editor(_)))
            {
                continue;
            }
            stale.push(id);
        }
        drop(docs);
        if path.ends_with("MODULE.bazel.lock") || crate::bazelrc::is_rc(&path) {
            if server.module_token.is_some() {
                server.refresh_modules()
            } else {
                rescan = true;
            }
        }
        if path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s == "MODULE.bazel" || s.ends_with(".MODULE.bazel"))
        {
            modules = true;
        } else if workspace::is_source(&path) || crate::bazelrc::is_rc(&path) {
            if workspace::is_source(&path) {
                sources.push(path.clone());
            }
            let workspace = std::sync::Arc::make_mut(&mut server.workspace);
            if change.typ == lsp_types::FileChangeType::DELETED {
                workspace.remove(&path, &mut server.analysis);
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                if let Some(entry) = workspace::summarize(&workspace.root, &path, &text) {
                    workspace
                        .disk_loads
                        .insert(path.clone(), entry.loads.clone());
                    workspace.update(path, entry, &mut server.analysis);
                }
            }
        }
    }
    if rescan {
        server.rescan();
    }
    if !stale.is_empty() {
        server.analysis.forget_files(stale);
        server
            .force_analysis_for_files
            .extend(server.document_manager.read().open_files());
    }
    if modules {
        invalidate_modules(server);
    }
    if modules || rescan {
        server.refresh_targets(None);
    } else if !sources.is_empty() {
        server.refresh_targets(server.workspace.affected_packages(&sources));
    }
    Ok(())
}
