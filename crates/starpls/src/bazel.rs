use std::path::Path;
use std::path::PathBuf;

use anyhow::anyhow;
use log::debug;
use log::info;
use starpls_bazel::client::BazelClient;
use starpls_bazel::client::BazelInfo;
use starpls_bazel::client::Saved;
use starpls_bazel::Builtins;

use crate::server::load_bazel_build_language;

/// Contains information about the current Bazel configuration as fetched from
/// various `bazel info` commands.
#[derive(Default)]
pub(crate) struct BazelContext {
    pub(crate) info: BazelInfo,
    pub(crate) rules: Builtins,
}

impl BazelContext {
    pub(crate) fn new(client: &dyn BazelClient) -> anyhow::Result<BazelContext> {
        let info = client
            .info()
            .map_err(|err| anyhow!("failed to run `bazel info`: {}", err))?;

        info!("workspace root: {:?}", info.workspace);
        debug!("fetching builtin rules via `bazel info build-language`");
        let rules = load_bazel_build_language(client)
            .map_err(|err| anyhow!("failed to run `bazel info build-language`: {}", err))?;

        Ok(BazelContext { info, rules })
    }
}

/// Finds the workspace without Bazel, which can't answer during a build.
pub(crate) fn workspace_root(cwd: &Path) -> Option<PathBuf> {
    // Zed can create a separate worktree for a generated file. Bazel rejects
    // commands in the output tree.
    if let Some(external) = cwd
        .ancestors()
        .find(|p| p.ends_with("execroot") || p.ends_with("external"))
        && let Some(root) = marked_root(external.parent()?)
    {
        // Verify the marker against the execroot symlink before using it.
        let module = external.parent()?.join("execroot/_main/MODULE.bazel");
        return (std::fs::read_link(module).ok()? == root.join("MODULE.bazel")).then_some(root);
    }
    let boundaries = ["MODULE.bazel", "REPO.bazel", "WORKSPACE.bazel", "WORKSPACE"];
    cwd.ancestors()
        .find(|dir| boundaries.iter().any(|name| dir.join(name).is_file()))
        .map(Path::to_owned)
}

fn marked_root(output_base: &Path) -> Option<PathBuf> {
    let root = std::fs::read_to_string(output_base.join("DO_NOT_BUILD_HERE")).ok()?;
    let root = PathBuf::from(root.trim_end());
    root.is_absolute().then_some(root)
}

/// Loads what Bazel said in the last session. The output base must still
/// belong to this workspace.
pub(crate) fn saved(root: &Path) -> Saved {
    let mut saved = crate::modules::cached(root, CACHE, None)
        .and_then(|value| serde_json::from_value::<Saved>(value).ok())
        .unwrap_or_default();
    // bazel-out points to <output base>/execroot/_main/bazel-out.
    let linked = std::fs::read_link(root.join("bazel-out"))
        .ok()
        .and_then(|out| Some(out.ancestors().nth(3)?.to_owned()));
    saved.output_base = [saved.output_base]
        .into_iter()
        .chain(linked)
        .find(|base| marked_root(base).as_deref() == Some(root))
        .unwrap_or_default();
    if saved.output_base.as_os_str().is_empty() {
        saved.mappings.clear();
    }
    saved
}

pub(crate) fn save(root: &Path, saved: &Saved) {
    if let Ok(value) = serde_json::to_value(saved) {
        crate::modules::cached(root, CACHE, Some(value));
    }
}

const CACHE: &str = "bazel";
