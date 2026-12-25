use std::collections::BTreeSet;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::str;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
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
    /// Whether this mapping should arrive shortly, so that requests can wait.
    fn mapping_pending(&self, repo: &str) -> bool;
    /// Whether this mapping is on its way. It can take as long as a build.
    fn mapping_refreshing(&self, repo: &str) -> bool;
    fn saved(&self) -> Saved;
    /// Stops commands that wait for Bazel, so they don't outlive the editor.
    fn close(&self);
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

pub type RepoMapping = HashMap<String, String>;

/// The mapping was requested. `ready` is called once it arrives.
#[derive(Debug)]
pub struct MappingPending;

impl std::fmt::Display for MappingPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Bazel repository mapping is loading")
    }
}

impl std::error::Error for MappingPending {}

/// News from the thread that waits for Bazel's lock.
#[derive(Debug)]
pub enum Update {
    /// A mapping arrived, or Bazel is slow and requests should stop waiting.
    Mappings,
    Failed(String),
}

/// What Bazel said last time. It lets the editor start while a build holds the
/// lock. Bazel then confirms or replaces it.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Saved {
    pub output_base: PathBuf,
    pub mappings: HashMap<String, RepoMapping>,
}

enum State {
    Stale,
    Pending,
    Ready,
    Failed(Instant, String),
}

struct Mapping {
    /// Remains usable while a newer version is being read.
    map: Option<Arc<RepoMapping>>,
    state: State,
}

#[derive(Default)]
struct Mappings {
    generation: u64,
    /// Bazel hasn't answered within `PATIENCE`, or hasn't been asked since
    /// startup.
    slow: bool,
    entries: HashMap<String, Mapping>,
}

/// How long to hold requests before answering with what is known.
/// Bazel can need a second to evaluate an edited module file.
const PATIENCE: Duration = Duration::from_secs(2);

#[derive(Clone, Default)]
pub struct BazelCLI {
    workspace: Option<PathBuf>,
    executable: Option<PathBuf>,
    private_base: Option<PathBuf>,
    repo_mappings: Arc<RwLock<Mappings>>,
    requests: Option<mpsc::Sender<(u64, String)>>,
    output_base: Arc<RwLock<PathBuf>>,
    closing: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
}

struct Active<'a>(&'a AtomicUsize);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl BazelCLI {
    pub fn new(executable: impl AsRef<Path>) -> Self {
        Self {
            executable: Some(executable.as_ref().to_owned()),
            ..Default::default()
        }
    }

    /// Runs a command that depends only on the Bazel version. A separate server
    /// answers while a build holds the workspace's lock. It also keeps the
    /// workspace's server alive: Bazel restarts a server when a command, such
    /// as one that ignores rc files, changes its startup options.
    fn version_command<const N: usize>(&self, args: [&str; N]) -> anyhow::Result<Vec<u8>> {
        let Some(base) = &self.private_base else {
            return self.run_command(args);
        };
        let base = format!("--output_base={}", base.display());
        let startup = ["--ignore_all_rc_files", &base, "--max_idle_secs=15"];
        self.command(&[&startup, &args[..]].concat(), None)
    }

    fn run_command<const N: usize>(&self, args: [&str; N]) -> anyhow::Result<Vec<u8>> {
        self.command(&args, None)
    }

    /// Waits for as long as another command holds Bazel's lock.
    fn command(&self, args: &[&str], token: Option<Weak<()>>) -> anyhow::Result<Vec<u8>> {
        self.active.fetch_add(1, Ordering::SeqCst);
        let _active = Active(&self.active);
        if self.closing.load(Ordering::SeqCst) {
            bail!("Starpls is exiting");
        }
        let executable = self
            .executable
            .as_deref()
            .unwrap_or_else(|| Path::new("bazel"));
        let launch = |exe: &Path| {
            let mut command = Command::new(exe);
            if let Some(root) = &self.workspace {
                command.current_dir(root);
            }
            // Ctrl-C must still reach Bazel when the batch checker runs it.
            #[cfg(unix)]
            if self.private_base.is_some() {
                std::os::unix::process::CommandExt::process_group(&mut command, 0);
            }
            command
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
            if self.closing.load(Ordering::SeqCst)
                || token.as_ref().is_some_and(|t| t.strong_count() == 0)
            {
                kill_tree(&mut child);
                let _ = child.wait();
                bail!("Bazel {} cancelled", args[0]);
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
        let mut mappings = self.dump_mappings(&[repo])?;
        Ok(mappings.remove(0).1)
    }

    fn dump_mappings(&self, repos: &[&str]) -> anyhow::Result<Vec<(String, Arc<RepoMapping>)>> {
        let output = self.command(&[&["mod", "dump_repo_mapping"], repos].concat(), None)?;
        let mappings = serde_json::Deserializer::from_slice(&output)
            .into_iter::<RepoMapping>()
            .collect::<Result<Vec<_>, _>>()?;
        if mappings.len() != repos.len() {
            bail!("expected {} mappings, got {}", repos.len(), mappings.len());
        }
        Ok(repos
            .iter()
            .map(|repo| (*repo).to_owned())
            .zip(mappings.into_iter().map(Arc::new))
            .collect())
    }

    /// Reads the mapping of `repo` and of every fetched module. Each command
    /// waits for Bazel's lock, so one lookup per dependency can take minutes
    /// during a build.
    fn read_mappings(&self, repo: &str) -> anyhow::Result<Vec<(String, Arc<RepoMapping>)>> {
        let modules = module_repos(&self.output_base.read().join("external"));
        let mut repos = vec![repo];
        repos.extend(modules.iter().map(String::as_str).filter(|m| *m != repo));
        match self.dump_mappings(&repos) {
            // One directory left by a removed dependency fails the command.
            Err(err) if repos.len() > 1 => {
                let message = err.to_string();
                let missing: Vec<_> = message
                    .rsplit_once("not found: ")
                    .map_or("", |(_, names)| names)
                    .split([' ', ','])
                    .map(|word| word.trim_end_matches('.'))
                    .collect();
                let known = repos.len();
                repos.retain(|name| *name == repo || !missing.contains(name));
                if repos.len() < known
                    && let Ok(mappings) = self.dump_mappings(&repos)
                {
                    return Ok(mappings);
                }
                self.dump_mappings(&[repo])
            }
            result => result,
        }
    }

    pub fn output_base(&self) -> Arc<RwLock<PathBuf>> {
        self.output_base.clone()
    }

    /// The batch checker needs synchronous resolution. The editor uses a
    /// single worker so concurrent misses never compete for Bazel's server.
    pub fn background(
        mut self,
        workspace: Option<PathBuf>,
        private_base: PathBuf,
        saved: Saved,
        update: impl Fn(Update) + Send + Sync + 'static,
    ) -> Self {
        self.workspace = workspace;
        self.private_base = Some(private_base);
        *self.output_base.write() = saved.output_base;
        self.repo_mappings.write().slow = !saved.mappings.is_empty();
        self.repo_mappings.write().entries = saved
            .mappings
            .into_iter()
            .map(|(repo, map)| {
                let state = State::Stale;
                (
                    repo,
                    Mapping {
                        map: Some(Arc::new(map)),
                        state,
                    },
                )
            })
            .collect();
        let worker = self.clone();
        let update = Arc::new(update);
        let failed = update.clone();
        let mut known = false;
        self.with_mapping_worker(
            move |repo| {
                if !known {
                    worker.info().inspect_err(|err| {
                        if !worker.closing.load(Ordering::SeqCst) {
                            failed(Update::Failed(format!("failed to run `bazel info`: {err}")));
                        }
                    })?;
                    known = true;
                }
                worker.read_mappings(repo)
            },
            move || update(Update::Mappings),
        )
    }

    fn with_mapping_worker(
        mut self,
        mut read: impl FnMut(&str) -> anyhow::Result<Vec<(String, Arc<RepoMapping>)>> + Send + 'static,
        ready: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<(u64, String)>();
        let cache = self.repo_mappings.clone();
        let ready = Arc::new(ready);
        std::thread::spawn(move || {
            for (generation, repo) in rx {
                {
                    let state = cache.read();
                    // An earlier batch can have answered this request.
                    if state.generation != generation
                        || !matches!(
                            state.entries.get(&repo),
                            Some(Mapping {
                                state: State::Pending,
                                ..
                            })
                        )
                    {
                        continue;
                    }
                }
                let (done, waiting) = mpsc::channel::<()>();
                let timer = std::thread::spawn({
                    let cache = cache.clone();
                    let ready = ready.clone();
                    move || {
                        if waiting.recv_timeout(PATIENCE) == Err(mpsc::RecvTimeoutError::Timeout) {
                            cache.write().slow = true;
                            ready();
                        }
                    }
                });
                let result = read(&repo);
                drop(done);
                let _ = timer.join();
                let mut state = cache.write();
                state.slow = false;
                if state.generation != generation {
                    continue;
                }
                match result {
                    Ok(mappings) => {
                        state
                            .entries
                            .extend(mappings.into_iter().map(|(repo, map)| {
                                let state = State::Ready;
                                (
                                    repo,
                                    Mapping {
                                        map: Some(map),
                                        state,
                                    },
                                )
                            }))
                    }
                    Err(err) => {
                        if let Some(entry) = state.entries.get_mut(&repo) {
                            entry.state = State::Failed(Instant::now(), err.to_string());
                        }
                    }
                }
                drop(state);
                ready();
            }
        });
        self.requests = Some(tx);
        self
    }

    /// Returns the best known mapping, and an error unless it is current.
    fn repo_mapping(&self, repo: &str) -> (Option<Arc<RepoMapping>>, anyhow::Result<()>) {
        let mut mappings = self.repo_mappings.write();
        let generation = mappings.generation;
        let entry = mappings.entries.entry(repo.to_owned()).or_insert(Mapping {
            map: None,
            state: State::Stale,
        });
        let status = match &entry.state {
            State::Ready => Ok(()),
            State::Pending => Err(MappingPending.into()),
            State::Failed(at, message) if at.elapsed() < Duration::from_secs(5) => {
                Err(anyhow!("{message}"))
            }
            _ => match &self.requests {
                Some(tx) => {
                    entry.state = State::Pending;
                    let _ = tx.send((generation, repo.to_owned()));
                    Err(MappingPending.into())
                }
                None => self.read_mapping(repo).map(|map| {
                    entry.map = Some(map);
                    entry.state = State::Ready;
                }),
            },
        };
        (entry.map.clone(), status)
    }
}

impl BazelClient for BazelCLI {
    fn flags(&self) -> anyhow::Result<(String, FlagCollection)> {
        // Editing an invalid rc file must not disable its own completions.
        let version = String::from_utf8(self.run_command(["--version"])?)?;
        let encoded = self.version_command(["help", "flags-as-proto"])?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(encoded.trim_ascii())?;
        Ok((
            version.trim().to_owned(),
            FlagCollection::decode(bytes.as_slice())?,
        ))
    }

    fn build_language(&self) -> anyhow::Result<Vec<u8>> {
        self.version_command(["info", "build-language"])
    }

    fn info(&self) -> anyhow::Result<BazelInfo> {
        let output = self.run_command(["info", "output_base", "release", "workspace"])?;
        let info = BazelInfo::parse(str::from_utf8(&output)?)?;
        *self.output_base.write() = info.output_base.clone();
        Ok(info)
    }

    fn resolve_repo_from_mapping(
        &self,
        apparent_repo: &str,
        from_repo: &str,
    ) -> anyhow::Result<Option<String>> {
        let (map, status) = self.repo_mapping(from_repo);
        if let Some(repo) = map.and_then(|map| map.get(apparent_repo).cloned()) {
            return Ok(Some(repo));
        }
        // An old mapping can lack a new dependency.
        status.map(|()| None)
    }

    fn mapping_pending(&self, repo: &str) -> bool {
        !self.repo_mappings.read().slow && self.mapping_refreshing(repo)
    }

    fn mapping_refreshing(&self, repo: &str) -> bool {
        self.repo_mappings
            .read()
            .entries
            .get(repo)
            .is_some_and(|entry| matches!(entry.state, State::Pending))
    }

    fn clear_repo_mappings(&self) {
        let mut mappings = self.repo_mappings.write();
        mappings.generation += 1;
        mappings.entries.retain(|_, entry| {
            entry.state = State::Stale;
            entry.map.is_some()
        });
    }

    fn repo_mapping_keys(&self, from_repo: &str) -> anyhow::Result<Vec<String>> {
        let (map, status) = self.repo_mapping(from_repo);
        let Some(map) = map else {
            return status.map(|()| vec![]);
        };
        Ok(map
            .keys()
            .filter(|name| !name.is_empty())
            .cloned()
            .collect())
    }

    fn saved(&self) -> Saved {
        Saved {
            output_base: self.output_base.read().clone(),
            mappings: self
                .repo_mappings
                .read()
                .entries
                .iter()
                .filter_map(|(repo, entry)| Some((repo.clone(), entry.map.as_deref()?.clone())))
                .collect(),
        }
    }

    fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        let start = Instant::now();
        while self.active.load(Ordering::SeqCst) != 0 && start.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(5));
        }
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
        let output = self.command(&[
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
            &[
                "mod",
                "graph",
                "--output=json",
                "--extension_info=all",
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

/// Bazelisk can run Bazel as a child. Killing only the launcher would leave the
/// client waiting for the lock.
fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    // SAFETY: The child hasn't been waited for, so its ID is still in use. It
    // leads its own group, unless it belongs to the batch checker. In that case
    // no such group exists, and the call fails.
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    #[cfg(windows)]
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &child.id().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
}

/// Fetched modules, such as `rules_rust+` or `rules_rust+0.70.0`. Extensions
/// create repositories with more plus signs. There can be thousands, so their
/// mappings are read on demand.
fn module_repos(external: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(external) else {
        return vec![];
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| !name.starts_with(['+', '@']) && name.matches('+').count() == 1)
        .collect()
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
    let (started, calls) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (done, ready) = mpsc::channel();
    let sequence = AtomicUsize::new(0);
    let client = Arc::new(BazelCLI::default().with_mapping_worker(
        move |repo| {
            let call = sequence.fetch_add(1, Ordering::Relaxed);
            started.send(call).unwrap();
            gate.recv().unwrap();
            let mapping = HashMap::from([("dep".to_owned(), format!("repo{call}"))]);
            Ok(vec![(repo.to_owned(), Arc::new(mapping))])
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

#[test]
fn old_mappings_stay_usable_while_bazel_is_busy() {
    let (release, gate) = mpsc::channel::<Arc<RepoMapping>>();
    let (done, ready) = mpsc::channel();
    let map = |entries: &[(&str, &str)]| {
        let owned = entries.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        Arc::new(owned.collect::<RepoMapping>())
    };
    let client = BazelCLI::default().with_mapping_worker(
        move |repo| Ok(vec![(repo.to_owned(), gate.recv().unwrap())]),
        move || done.send(()).unwrap(),
    );
    let resolve = |name| client.resolve_repo_from_mapping(name, "");
    let timeout = Duration::from_secs(5);
    assert!(resolve("a").unwrap_err().is::<MappingPending>());
    assert!(client.mapping_pending(""));
    ready.recv_timeout(timeout).unwrap();
    assert!(!client.mapping_pending("") && client.mapping_refreshing(""));
    release.send(map(&[("a", "a+1")])).unwrap();
    ready.recv_timeout(timeout).unwrap();
    assert_eq!(resolve("a").unwrap().as_deref(), Some("a+1"));
    assert!(resolve("b").unwrap().is_none());

    // Hold requests briefly after an edit, then use the old mapping. It can't
    // tell whether an unknown name is wrong.
    client.clear_repo_mappings();
    assert!(resolve("b").unwrap_err().is::<MappingPending>());
    assert!(client.mapping_pending(""));
    ready.recv_timeout(timeout).unwrap();
    assert!(!client.mapping_pending("") && client.mapping_refreshing(""));
    assert_eq!(resolve("a").unwrap().as_deref(), Some("a+1"));
    assert!(resolve("b").unwrap_err().is::<MappingPending>());
    release.send(map(&[("a", "a+2"), ("b", "b+")])).unwrap();
    ready.recv_timeout(timeout).unwrap();
    assert!(!client.mapping_refreshing(""));
    assert_eq!(resolve("a").unwrap().as_deref(), Some("a+2"));
    assert_eq!(resolve("b").unwrap().as_deref(), Some("b+"));
}
