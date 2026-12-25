//! One cache entry per registry URL, shared across workspaces. Serialize
//! refreshes across editor processes and keep stale metadata on errors.
use std::fs::File;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use serde_json::json;
use serde_json::Value;

use super::cache;
use super::compare;
use super::dependencies::Package;
use super::read;
use super::stable;
use super::valid;
use super::write_cache;
use super::Registry;

const DAY: Duration = Duration::from_secs(86400);

impl Package {
    pub(super) fn url(&self, registry: &Registry, base: Option<&str>) -> Option<String> {
        match self {
            Self::Bazel(name) => {
                // A workspace rc can disable the default BCR, but must never
                // redirect editor requests to a workspace-controlled host.
                let base =
                    base.or((!registry.custom_registry).then_some("https://bcr.bazel.build"))?;
                let url = url::Url::parse(base).ok()?;
                if url.scheme() != "https"
                    || url.query().is_some()
                    || url.fragment().is_some()
                    || !url.username().is_empty()
                    || url.password().is_some()
                {
                    return None;
                }
                Some(format!(
                    "{}/modules/{name}/metadata.json",
                    base.trim_end_matches('/')
                ))
            }
            Self::Crate(name) => {
                let name = name.to_ascii_lowercase();
                let prefix = match name.len() {
                    1 | 2 => name.len().to_string(),
                    3 => format!("3/{}", &name[..1]),
                    _ => format!("{}/{}", &name[..2], &name[2..4]),
                };
                Some(format!("https://index.crates.io/{prefix}/{name}"))
            }
        }
    }

    fn decode(&self, body: &[u8]) -> Option<Value> {
        match self {
            Self::Bazel(_) => {
                let meta: Value = serde_json::from_slice(body).ok()?;
                meta["versions"].is_array().then_some(meta)
            }
            Self::Crate(name) => {
                // The sparse index has one JSON record per release. Skip
                // dependency lists and store only the best usable version.
                #[derive(serde::Deserialize)]
                struct Release<'a> {
                    name: &'a str,
                    vers: &'a str,
                    yanked: bool,
                }
                let mut latest: Option<&str> = None;
                for line in body.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
                    let r: Release = serde_json::from_slice(line).ok()?;
                    if name.eq_ignore_ascii_case(r.name)
                        && !r.yanked
                        && valid(r.vers)
                        && stable(r.vers)
                        && latest.is_none_or(|v| compare(r.vers, v).is_gt())
                    {
                        latest = Some(r.vers);
                    }
                }
                Some(json!(latest))
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct Lookup {
    pub(super) package: Package,
    pub(super) url: String,
    pub(super) expires: Instant,
    data: Value,
}

impl Lookup {
    pub(super) fn run(package: Package, url: String) -> Self {
        let (data, ttl) = cache(Path::new(""), &url)
            .and_then(|path| refresh(&path, |etag| fetch(&package, &url, etag)))
            .unwrap_or((Value::Null, DAY));
        Self {
            package,
            url,
            expires: Instant::now() + ttl,
            data,
        }
    }

    pub(super) fn apply(&self, registry: &mut Registry) {
        match &self.package {
            Package::Bazel(name) if self.data.is_object() => registry.metadata(name, &self.data),
            Package::Crate(name) => {
                if let Some(v) = self.data.as_str() {
                    registry.crates.insert(name.to_ascii_lowercase(), v.into());
                }
            }
            _ => {}
        }
    }
}

fn refresh(
    path: &Path,
    request: impl FnOnce(Option<&str>) -> Option<Value>,
) -> Option<(Value, Duration)> {
    // The entry itself is replaced atomically, so lock a stable sibling.
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))
        .ok()?;
    lock.lock().ok()?;
    let mut entry = read(path).unwrap_or_default();
    if entry.get("data").is_some()
        && let Ok(age) = path.metadata().ok()?.modified().ok()?.elapsed()
        && age < DAY
    {
        return Some((entry["data"].take(), DAY - age));
    }
    // Reserve the day before contacting the registry. A failed request,
    // interrupted process or HTTP 304 leaves the previous data in place.
    if entry.get("data").is_none() {
        entry = json!({"data":null});
    }
    if write_cache(path, entry.to_string().as_bytes()).is_ok()
        && let Some(new) = request(entry["etag"].as_str())
    {
        entry = new;
        let _ = write_cache(path, entry.to_string().as_bytes());
    }
    Some((entry["data"].take(), DAY))
}

fn fetch(package: &Package, url: &str, etag: Option<&str>) -> Option<Value> {
    let mut curl = Command::new("curl");
    curl.args([
        "-q",
        "--silent",
        "--globoff",
        "--fail",
        "--compressed",
        "--proto",
        "=https",
        "--max-time",
        "8",
        "--max-filesize",
        "8388608",
        "--write-out",
        "\n%header{etag}",
    ]);
    if let Some(etag) = etag.filter(|v| !v.is_empty() && !v.contains(['\n', '\r'])) {
        curl.args(["--header", &format!("If-None-Match: {etag}")]);
    }
    let out = curl.args(["--", url]).stdin(Stdio::null()).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let mut parts = out.stdout.rsplitn(2, |&b| b == b'\n');
    let etag = std::str::from_utf8(parts.next()?).ok()?.trim();
    let body = parts.next()?;
    if body.is_empty() {
        return None;
    }
    Some(json!({"data":package.decode(body)?,"etag":etag}))
}

#[test]
fn shared_daily_cache_preserves_stale_and_negative_results() {
    use std::fs;
    use std::time::SystemTime;

    let dir = std::env::temp_dir().join(format!("starpls-versions-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.json");
    let expire = || {
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - DAY)
            .unwrap()
    };
    let cached = || refresh(&path, |_| panic!("duplicate request")).unwrap().0;
    let data = json!({"versions":["1.10"]});
    refresh(&path, |etag| {
        assert!(etag.is_none());
        Some(json!({"data":data,"etag":"tag"}))
    })
    .unwrap();
    assert_eq!(cached(), data);
    expire();
    assert_eq!(
        refresh(&path, |etag| {
            assert_eq!(etag, Some("tag"));
            None
        })
        .unwrap()
        .0,
        data
    );
    assert_eq!(cached(), data);
    fs::remove_file(&path).unwrap();
    refresh(&path, |_| None).unwrap();
    assert_eq!(cached(), Value::Null);
    fs::remove_dir_all(dir).unwrap();
}
