use std::collections::BTreeSet;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::str;
use std::sync::mpsc;
use std::sync::Arc;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;

use anyhow::anyhow;
use anyhow::bail;
use anyhow::Context;
use base64::Engine;
use parking_lot::RwLock;
use prost::Message;

use crate::flags::FlagCollection;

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

/// A rule discovered by Bazel or a literal declaration in an editor buffer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Target {
    pub label: String,
    pub kind: String,
    pub location: String,
    pub visibility: Option<String>,
    pub queried: bool,
    pub generator: Option<String>,
    pub documentation: Option<Arc<str>>,
    pub deprecation: Option<String>,
}

impl Target {
    fn from_rule(rule: crate::build::Rule) -> Self {
        let attr = |name: &str| rule.attribute.iter().find(|a| a.name == name);
        let string = |name: &str| {
            attr(name)?
                .string_value
                .as_deref()
                .filter(|s| !s.is_empty())
        };
        let generator = string("generator_function").map(|func| {
            let name = string("generator_name").unwrap_or_default();
            format!("{func}({name})")
        });
        let visibility = attr("visibility").map(|a| {
            if a.string_list_value.is_empty() {
                "//visibility:private".to_owned()
            } else {
                a.string_list_value.join(", ")
            }
        });
        let deprecation = string("deprecation").map(str::to_owned);
        Self {
            queried: true,
            label: rule.name,
            kind: rule.rule_class,
            location: rule.location.unwrap_or_default(),
            visibility,
            generator,
            deprecation,
            ..Default::default()
        }
    }
}

pub trait BazelClient: Send + Sync + 'static {
    fn flags(&self) -> anyhow::Result<(String, FlagCollection)>;
    fn build_language(&self) -> anyhow::Result<Vec<u8>>;
    fn info(&self) -> anyhow::Result<BazelInfo>;
    fn resolve_repo_from_mapping(
        &self,
        apparent_repo: &str,
        from_repo: &str,
    ) -> anyhow::Result<Option<String>>;
    fn clear_repo_mappings(&self);
    fn mapping_pending(&self, repo: &str) -> bool;
    fn repo_mapping_keys(&self, from_repo: &str) -> anyhow::Result<Vec<String>>;
    fn query_workspace_targets(
        &self,
        packages: Option<&BTreeSet<String>>,
        token: Weak<()>,
    ) -> anyhow::Result<Vec<Target>>;
    fn module_graph(&self, _token: Weak<()>) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("Module graph unavailable")
    }
    fn fetch_repo(&self, repo: &str) -> anyhow::Result<()>;
}

type RepoMapping = HashMap<String, String>;

enum Mapping {
    Pending,
    Ready(Arc<RepoMapping>),
    Failed(Instant, String),
}

#[derive(Default)]
struct Mappings {
    generation: u64,
    entries: HashMap<String, Mapping>,
}

#[derive(Default)]
pub struct BazelCLI {
    executable: Option<PathBuf>,
    repo_mappings: Arc<RwLock<Mappings>>,
    requests: Option<mpsc::SyncSender<(u64, String)>>,
}

impl BazelCLI {
    pub fn new(executable: impl AsRef<Path>) -> Self {
        Self {
            executable: Some(executable.as_ref().to_owned()),
            ..Default::default()
        }
    }

    fn run_command<const N: usize>(&self, args: [&str; N]) -> anyhow::Result<Vec<u8>> {
        self.command(args, None)
    }

    fn command<const N: usize>(
        &self,
        args: [&str; N],
        token: Option<Weak<()>>,
    ) -> anyhow::Result<Vec<u8>> {
        let executable = self
            .executable
            .as_deref()
            .unwrap_or_else(|| Path::new("bazel"));
        let launch = |exe: &Path| {
            Command::new(exe)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        };
        let mut child = match launch(executable) {
            Err(err) if self.executable.is_none() && err.kind() == ErrorKind::NotFound => {
                launch(Path::new("bazelisk"))?
            }
            result => {
                result.with_context(|| format!("could not launch {}", executable.display()))?
            }
        };
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut out = vec![];
            let result = stdout.read_to_end(&mut out).map(|_| out);
            let _ = tx.send(result);
        });
        let (send_errors, errors) = mpsc::channel();
        std::thread::spawn(move || {
            let mut err = vec![];
            let _ = stderr.by_ref().take(65536).read_to_end(&mut err);
            let _ = std::io::copy(&mut stderr, &mut std::io::sink());
            let _ = send_errors.send(err);
        });
        let start = Instant::now();
        let mut output = None;
        loop {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    let err = errors
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap_or_default();
                    bail!(
                        "bazel {} failed ({status}): {}",
                        args.join(" "),
                        String::from_utf8_lossy(&err)
                    )
                }
                return Ok(match output {
                    Some(out) => out,
                    None => rx.recv_timeout(Duration::from_secs(2))??,
                });
            }
            if token.as_ref().is_some_and(|t| t.strong_count() == 0)
                || start.elapsed() >= Duration::from_secs(60)
            {
                let _ = child.kill();
                let _ = child.wait();
                bail!("Bazel {} cancelled or timed out", args[0]);
            }
            if output.is_none() {
                if let Ok(result) = rx.recv_timeout(Duration::from_millis(25)) {
                    output = Some(result?);
                }
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    fn read_mapping(&self, repo: &str) -> anyhow::Result<Arc<RepoMapping>> {
        let output = self.run_command(["mod", "dump_repo_mapping", repo])?;
        Ok(Arc::new(serde_json::from_slice(&output)?))
    }

    /// The batch checker needs synchronous resolution. The editor uses a
    /// single worker so concurrent misses never compete for Bazel's server.
    pub fn background(self, ready: impl Fn() + Send + 'static) -> Self {
        let worker = Self {
            executable: self.executable.clone(),
            ..Default::default()
        };
        self.with_mapping_worker(move |repo| worker.read_mapping(repo), ready)
    }

    fn with_mapping_worker(
        mut self,
        read: impl Fn(&str) -> anyhow::Result<Arc<RepoMapping>> + Send + 'static,
        ready: impl Fn() + Send + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel::<(u64, String)>(32);
        let cache = self.repo_mappings.clone();
        std::thread::spawn(move || {
            for (generation, repo) in rx {
                if cache.read().generation != generation {
                    continue;
                }
                let result = read(&repo);
                let mut state = cache.write();
                if state.generation != generation {
                    continue;
                }
                let mapping = match result {
                    Ok(map) => Mapping::Ready(map),
                    Err(err) => Mapping::Failed(Instant::now(), err.to_string()),
                };
                state.entries.insert(repo, mapping);
                drop(state);
                ready();
            }
        });
        self.requests = Some(tx);
        self
    }

    fn repo_mapping(&self, repo: &str) -> anyhow::Result<Arc<RepoMapping>> {
        let mut state = self.repo_mappings.write();
        match state.entries.get(repo) {
            Some(Mapping::Ready(map)) => return Ok(map.clone()),
            Some(Mapping::Pending) => bail!("Bazel repository mapping is loading"),
            Some(Mapping::Failed(at, message)) if at.elapsed() < Duration::from_secs(5) => {
                bail!("{message}")
            }
            _ => {}
        }
        if let Some(tx) = &self.requests {
            tx.try_send((state.generation, repo.to_owned()))?;
            state.entries.insert(repo.to_owned(), Mapping::Pending);
            bail!("Bazel repository mapping is loading");
        }
        let mapping = self.read_mapping(repo)?;
        state
            .entries
            .insert(repo.to_owned(), Mapping::Ready(mapping.clone()));
        Ok(mapping)
    }
}

impl BazelClient for BazelCLI {
    fn flags(&self) -> anyhow::Result<(String, FlagCollection)> {
        // Editing an invalid rc file must not disable its own completions.
        let version = String::from_utf8(self.run_command(["--version"])?)?;
        let encoded = self.run_command(["--ignore_all_rc_files", "help", "flags-as-proto"])?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(encoded.trim_ascii())?;
        Ok((
            version.trim().to_owned(),
            FlagCollection::decode(bytes.as_slice())?,
        ))
    }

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

    fn mapping_pending(&self, repo: &str) -> bool {
        matches!(
            self.repo_mappings.read().entries.get(repo),
            Some(Mapping::Pending)
        )
    }

    fn clear_repo_mappings(&self) {
        let mut state = self.repo_mappings.write();
        state.generation += 1;
        state.entries.clear();
    }

    fn repo_mapping_keys(&self, from_repo: &str) -> anyhow::Result<Vec<String>> {
        Ok(self
            .repo_mapping(from_repo)?
            .keys()
            .filter(|name| !name.is_empty())
            .cloned()
            .collect())
    }

    fn query_workspace_targets(
        &self,
        packages: Option<&BTreeSet<String>>,
        token: Weak<()>,
    ) -> anyhow::Result<Vec<Target>> {
        let pattern = if let Some(packages) = packages {
            let patterns = packages
                .iter()
                .map(|pkg| format!("'{pkg}:*'"))
                .collect::<Vec<_>>();
            format!("set({})", patterns.join(" "))
        } else {
            "//...".to_owned()
        };
        let output = self.command([
            "query", "--noshow_progress", "--order_output=no", "--output=streamed_proto",
            "--relative_locations", "--proto:output_rule_attrs=visibility,generator_name,generator_function,deprecation",
            &format!("kind('.* rule', {pattern})"),
        ],Some(token.clone()))?;
        let mut data = output.as_slice();
        let mut targets = vec![];
        while !data.is_empty() {
            if token.strong_count() == 0 {
                bail!("Query cancelled");
            }
            if let Some(rule) = crate::build::Target::decode_length_delimited(&mut data)?.rule {
                targets.push(Target::from_rule(rule));
            }
        }
        Ok(targets)
    }

    fn module_graph(&self, token: Weak<()>) -> anyhow::Result<Vec<u8>> {
        self.command(
            [
                "mod",
                "graph",
                "--output=json",
                "--extension_info=all",
                "--lockfile_mode=off",
                "--nofetch",
            ],
            Some(token),
        )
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

#[test]
fn concurrent_misses_share_work_and_module_edits_discard_stale_results() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    let (started, calls) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (done, ready) = mpsc::channel();
    let sequence = AtomicUsize::new(0);
    let client = Arc::new(BazelCLI::default().with_mapping_worker(
        move |_| {
            let call = sequence.fetch_add(1, Ordering::Relaxed);
            started.send(call).unwrap();
            gate.recv().unwrap();
            Ok(Arc::new(HashMap::from([(
                "dep".to_owned(),
                format!("repo{call}"),
            )])))
        },
        move || done.send(()).unwrap(),
    ));
    let timeout = Duration::from_secs(5);
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| assert!(client.repo_mapping_keys("").is_err()));
        }
    });
    assert_eq!(calls.recv_timeout(timeout).unwrap(), 0);
    client.clear_repo_mappings();
    assert!(client.repo_mapping_keys("").is_err());
    release.send(()).unwrap();
    assert_eq!(calls.recv_timeout(timeout).unwrap(), 1);
    assert!(client.mapping_pending(""));
    assert!(ready.try_recv().is_err());
    release.send(()).unwrap();
    ready.recv_timeout(timeout).unwrap();
    assert_eq!(
        client
            .resolve_repo_from_mapping("dep", "")
            .unwrap()
            .as_deref(),
        Some("repo1")
    );
    assert!(calls.try_recv().is_err());
}
