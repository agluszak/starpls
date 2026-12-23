use anyhow::anyhow;
use log::debug;
use log::info;
use starpls_bazel::client::BazelClient;
use starpls_bazel::client::BazelInfo;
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
