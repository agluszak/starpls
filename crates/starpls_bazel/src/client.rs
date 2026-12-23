use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::str;
use std::sync::Arc;

use anyhow::anyhow;
use anyhow::bail;
use anyhow::Context;
use parking_lot::RwLock;

#[derive(Default)]
pub struct BazelInfo {
    pub output_base: PathBuf,
    pub workspace: PathBuf,
}

impl BazelInfo {
    fn parse(output: &str) -> anyhow::Result<Self> {
        let fields: HashMap<_, _> = output
            .lines()
            .filter_map(|line| line.split_once(": "))
            .collect();
        let field = |key| {
            fields
                .get(key)
                .copied()
                .ok_or_else(|| anyhow!("missing {key} in bazel info"))
        };
        let release = field("release")?;
        if !release.starts_with("development")
            && !release
                .strip_prefix("release ")
                .and_then(|version| version.split('.').next())
                .and_then(|major| major.parse::<u32>().ok())
                .is_some_and(|major| major >= 9)
        {
            bail!("Starpls requires Bazel 9 or newer, found {release}");
        }
        Ok(Self {
            output_base: field("output_base")?.into(),
            workspace: field("workspace")?.into(),
        })
    }
}

pub trait BazelClient: Send + Sync + 'static {
    fn build_language(&self) -> anyhow::Result<Vec<u8>>;
    fn info(&self) -> anyhow::Result<BazelInfo>;
    fn resolve_repo_from_mapping(
        &self,
        apparent_repo: &str,
        from_repo: &str,
    ) -> anyhow::Result<Option<String>>;
    fn clear_repo_mappings(&self);
    fn repo_mapping_keys(&self, from_repo: &str) -> anyhow::Result<Vec<String>>;
    fn query_all_workspace_targets(&self) -> anyhow::Result<Vec<String>>;
    fn fetch_repo(&self, repo: &str) -> anyhow::Result<()>;
}

type RepoMapping = HashMap<String, String>;

#[derive(Default)]
pub struct BazelCLI {
    executable: Option<PathBuf>,
    repo_mappings: RwLock<HashMap<String, Arc<RepoMapping>>>,
}

impl BazelCLI {
    pub fn new(executable: impl AsRef<Path>) -> Self {
        Self {
            executable: Some(executable.as_ref().to_owned()),
            ..Default::default()
        }
    }

    fn run_command<const N: usize>(&self, args: [&str; N]) -> anyhow::Result<Vec<u8>> {
        let executable = self
            .executable
            .as_deref()
            .unwrap_or_else(|| Path::new("bazel"));
        let output = match Command::new(executable).args(args).output() {
            Err(err) if self.executable.is_none() && err.kind() == ErrorKind::NotFound => {
                Command::new("bazelisk")
                    .args(args)
                    .output()
                    .context("could not launch bazel or bazelisk")?
            }
            result => {
                result.with_context(|| format!("could not launch {}", executable.display()))?
            }
        };
        if !output.status.success() {
            bail!(
                "bazel {} failed ({}): {}",
                args.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(output.stdout)
    }

    fn repo_mapping(&self, repo: &str) -> anyhow::Result<Arc<RepoMapping>> {
        if let Some(mapping) = self.repo_mappings.read().get(repo) {
            return Ok(mapping.clone());
        }
        // Keep the lock free while Bazel runs. A failed fetch must be retryable.
        let output = self.run_command(["mod", "dump_repo_mapping", repo])?;
        let mapping = Arc::new(serde_json::from_slice::<RepoMapping>(&output)?);
        self.repo_mappings
            .write()
            .insert(repo.to_owned(), mapping.clone());
        Ok(mapping)
    }
}

impl BazelClient for BazelCLI {
    fn build_language(&self) -> anyhow::Result<Vec<u8>> {
        self.run_command(["info", "build-language"])
    }

    fn info(&self) -> anyhow::Result<BazelInfo> {
        let output = self.run_command(["info", "output_base", "release", "workspace"])?;
        BazelInfo::parse(str::from_utf8(&output)?)
    }

    fn resolve_repo_from_mapping(
        &self,
        apparent_repo: &str,
        from_repo: &str,
    ) -> anyhow::Result<Option<String>> {
        Ok(self.repo_mapping(from_repo)?.get(apparent_repo).cloned())
    }

    fn clear_repo_mappings(&self) {
        self.repo_mappings.write().clear();
    }

    fn repo_mapping_keys(&self, from_repo: &str) -> anyhow::Result<Vec<String>> {
        Ok(self
            .repo_mapping(from_repo)?
            .keys()
            .filter(|name| !name.is_empty())
            .cloned()
            .collect())
    }

    fn query_all_workspace_targets(&self) -> anyhow::Result<Vec<String>> {
        let output = self.run_command(["query", "kind('.* rule', ...)"])?;
        Ok(str::from_utf8(&output)?
            .lines()
            .map(str::to_owned)
            .collect())
    }

    fn fetch_repo(&self, repo: &str) -> anyhow::Result<()> {
        self.run_command(["fetch", "--repo", &format!("@@{repo}")])?;
        Ok(())
    }
}

#[test]
fn bazel_version_floor() {
    let parse = |release| {
        BazelInfo::parse(&format!(
            "workspace: /src\noutput_base: /tmp/out\nrelease: {release}\n"
        ))
    };
    assert!(parse("release 8.5.0").is_err());
    assert!(parse("release 9.4.0").is_ok());
    assert!(parse("release 10.0.0rc4").is_ok());
    assert!(parse("development version").is_ok());
}
