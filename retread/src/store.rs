//! The content store: git checkouts and built artifacts keyed by content, plus storage detection.
mod git;
mod storage;

use crate::{
    progress,
    types::{Code, Problem, Result},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    fs,
    hash::Hash,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    sync::{Arc, Condvar, Mutex, OnceLock, PoisonError},
    time::Instant,
};

/// Bump when the layout or the content of a checkout changes.
const CHECKOUT_VERSION: &str = "1";

/// What git, uv and source builds need from the caller. Passed through, never interpreted here.
const PASSED_TO_CHILDREN: &[&str] = &[
    "PATH",
    "HOME",
    "SSH_AUTH_SOCK",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    // Where the user wants caches. Without them pixi takes ~/.cache, which can be full or broken.
    "XDG_CACHE_HOME",
    "PIXI_CACHE_DIR",
    "RATTLER_CACHE_DIR",
];

/// A git configuration can name git-lfs on a machine that lacks it, and then every checkout fails. Locking reads only code
/// and metadata, and uv leaves the files of Git LFS as pointers anyway, so the filter is off.
const GIT_CONFIG: &[(&str, &str)] =
    &[("filter.lfs.process", ""), ("filter.lfs.smudge", ""), ("filter.lfs.required", "false")];

fn child_environment() -> BTreeMap<String, OsString> {
    let mut all: BTreeMap<String, OsString> = PASSED_TO_CHILDREN
        .iter()
        .filter_map(|name| Some((name.to_string(), std::env::var_os(name)?)))
        .collect();
    all.extend(git_environment(0));
    all
}

/// The variables that give git `GIT_CONFIG`, after `given` settings that it gets this way already.
fn git_environment(given: usize) -> BTreeMap<String, OsString> {
    let mut all = BTreeMap::from([("GIT_CONFIG_COUNT".into(), (given + GIT_CONFIG.len()).to_string().into())]);
    for (index, (key, value)) in (given..).zip(GIT_CONFIG) {
        all.insert(format!("GIT_CONFIG_KEY_{index}"), key.into());
        all.insert(format!("GIT_CONFIG_VALUE_{index}"), value.into());
    }
    all
}

/// For an installation, which keeps the user's variables.
pub fn added_git_environment() -> BTreeMap<String, OsString> {
    let given = std::env::var("GIT_CONFIG_COUNT").ok().and_then(|count| count.parse().ok());
    git_environment(given.unwrap_or(0))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkout {
    pub path: PathBuf,
    pub commit: String,
}

/// Runs the work for a key once per process. Other callers of the same key block until it is done
/// and get the same result, failures included.
struct OnceMap<K, V>(Mutex<HashMap<K, Arc<OnceLock<V>>>>);

impl<K: Eq + Hash, V: Clone> OnceMap<K, V> {
    fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    fn get(&self, key: K, make: impl FnOnce() -> V) -> V {
        let slot = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key)
            .or_default()
            .clone();
        slot.get_or_init(make).clone()
    }
}

pub struct Store {
    root: PathBuf,
    storage: storage::Storage,
    builds: OnceMap<PathBuf, Result<PathBuf>>,
    commits: OnceMap<(String, Option<String>), Result<String>>,
    digests: OnceMap<PathBuf, Result<String>>,
    /// How many builds may still start, and what wakes those that wait.
    free_builds: (Mutex<usize>, Condvar),
}

/// Workers per build. A compiler process needs about the memory that a worker has.
const WORKERS_PER_BUILD: usize = 4;

impl Store {
    /// Creates the persistent cache, picks the scratch directory and fails early on lack of space.
    pub fn open(ws_root: &Path) -> Result<Store> {
        let root = storage::cache_root()?;
        let uv = root.join("uv");
        fs::create_dir_all(&uv).map_err(|e| io_problem("create the cache directory", &uv, &e))?;
        let storage = storage::detect(&root, ws_root)?;
        Ok(Self::from_parts(root, storage))
    }

    fn from_parts(root: PathBuf, storage: storage::Storage) -> Store {
        let free_builds = (Mutex::new((storage.workers / WORKERS_PER_BUILD).max(1)), Condvar::new());
        Store {
            root,
            storage,
            builds: OnceMap::new(),
            commits: OnceMap::new(),
            digests: OnceMap::new(),
            free_builds,
        }
    }

    #[cfg(test)]
    pub(crate) fn at(dir: &Path) -> Store {
        let storage = storage::Storage {
            scratch: dir.to_path_buf(),
            cache_is_network: false,
            workers: 1,
            description: Vec::new(),
        };
        Self::from_parts(dir.join("cache"), storage)
    }

    /// Checks out exactly the commit that `rev` (branch, tag, ref or commit; none means HEAD) names.
    pub fn checkout(&self, url: &str, rev: Option<&str>) -> Result<Checkout> {
        let request = (url.to_string(), rev.map(str::to_string));
        let commit = self
            .commits
            .get(request, || {
                let _step = progress::step(format!("asks {url} for its commit"));
                git::resolve(self, url, rev)
            })?;
        let key = sha256_hex(&["git-checkout", CHECKOUT_VERSION, url, &commit]);
        let path = self.cached("git", &key, |dir| {
            let step = progress::step(format!("downloads {url}"));
            git::fetch(url, &commit, dir)?;
            step.done("downloaded");
            Ok(())
        })?;
        Ok(Checkout { path, commit })
    }

    /// The names of all tags of a repository.
    pub fn tags(&self, url: &str) -> Result<Vec<String>> {
        git::tags(url)
    }

    /// Returns the directory for `kind`/`key`, filling it with `build` if nobody has yet.
    /// `key` must be derived from content only. `build` gets an empty directory and must not
    /// write its own location into the result.
    pub fn cached(
        &self,
        kind: &str,
        key: &str,
        build: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<PathBuf> {
        for part in [kind, key] {
            if part.is_empty() || part.starts_with('.') || part.contains(['/', '\\']) {
                return Err(problem(
                    Code::Internal,
                    format!("invalid cache name `{part}`"),
                    Vec::new(),
                    "this is a bug in retread; report it".into(),
                ));
            }
        }
        let target = self.root.join("store").join(kind).join(key);
        self.builds
            .get(target.clone(), || self.publish(&target, build))
    }

    /// Safe across processes without lock files: build beside the target, then rename.
    fn publish(&self, target: &Path, build: impl FnOnce(&Path) -> Result<()>) -> Result<PathBuf> {
        if target.is_dir() {
            return Ok(target.to_path_buf());
        }
        let parent = target.parent().unwrap_or(&self.root);
        fs::create_dir_all(parent).map_err(|e| io_problem("create", parent, &e))?;
        let staging = tempfile::Builder::new()
            .prefix(".build-")
            .tempdir_in(parent)
            .map_err(|e| io_problem("create a build directory in", parent, &e))?;
        if self.storage.cache_is_network {
            let local = self.scratch()?;
            build(local.path())?;
            storage::copy_tree(local.path(), staging.path())?;
        } else {
            build(staging.path())?;
        }
        match fs::rename(staging.path(), target) {
            Ok(()) => {
                // Nothing is left at the old name to delete.
                let _ = staging.keep();
                Ok(target.to_path_buf())
            }
            // Another process published first; its result has the same inputs.
            Err(_) if target.is_dir() => Ok(target.to_path_buf()),
            Err(e) => Err(io_problem("publish", target, &e)),
        }
    }

    /// Computes a content digest of `path` once per process.
    pub(crate) fn digest(
        &self,
        path: &Path,
        compute: impl FnOnce() -> Result<String>,
    ) -> Result<String> {
        self.digests.get(path.to_path_buf(), compute)
    }

    /// A fresh directory on local storage, removed when dropped.
    pub fn scratch(&self) -> Result<tempfile::TempDir> {
        let dir = &self.storage.scratch;
        fs::create_dir_all(dir).map_err(|e| io_problem("create", dir, &e))?;
        tempfile::Builder::new()
            .prefix("retread-")
            .tempdir_in(dir)
            .map_err(|e| io_problem("create a scratch directory in", dir, &e))
    }

    /// The environment to start a child process from, after clearing the inherited one.
    pub fn child_environment(&self) -> BTreeMap<String, OsString> {
        child_environment()
    }

    /// Runs a command of uv that compiles. Returns all that it printed. All builds together start at most as many compilers as there are workers: each would
    /// take one per CPU otherwise, whatever the memory.
    pub fn run_build(&self, what: &str, command: &mut Command) -> std::io::Result<(ExitStatus, String)> {
        let (free, wake) = &self.free_builds;
        let count = free.lock().unwrap_or_else(PoisonError::into_inner);
        let mut count = wake.wait_while(count, |count| *count == 0).unwrap_or_else(PoisonError::into_inner);
        *count -= 1;
        drop(count);
        let jobs = self.storage.workers.min(WORKERS_PER_BUILD).to_string();
        let start = Instant::now();
        let step = progress::step(format!("tries to build {what}"));
        command
            .env_clear()
            .envs(self.child_environment())
            .env("UV_CACHE_DIR", self.uv_cache())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("CMAKE_BUILD_PARALLEL_LEVEL", &jobs)
            .env("CARGO_BUILD_JOBS", &jobs)
            .env("MAKEFLAGS", format!("-j{jobs}"));
        let output = progress::output(command, &step, &mut progress::last_line);
        *free.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        wake.notify_one();
        let result = if output.as_ref().is_ok_and(|(status, _)| status.success()) { "built" } else { "does not build" };
        drop(step);
        progress::say(&format!("test build of {what} {:.1}s: {result}", start.elapsed().as_secs_f64()));
        output
    }

    pub fn uv_cache(&self) -> PathBuf {
        self.root.join("uv")
    }

    /// Lets pixi keep PyPI files and metadata where uv does. Pixi contains uv and uses its format, so what one has downloaded or
    /// built the other does not have to. A folder that the user chose for pixi stays.
    pub fn pixi_cache(&self) -> Option<(&'static str, PathBuf)> {
        const VARIABLE: &str = "PIXI_CACHE_PYPI_WHEELS_DIR";
        std::env::var_os(VARIABLE).is_none().then(|| (VARIABLE, self.uv_cache()))
    }

    pub fn describe(&self) -> Vec<String> {
        self.storage.description.clone()
    }

    pub fn workers(&self) -> usize {
        self.storage.workers
    }
}

fn sha256_hex(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

fn problem(code: Code, what: String, why: Vec<String>, fix: String) -> Box<Problem> {
    Problem::new(
        code,
        what,
        why,
        None,
        fix,
    )
}

fn io_problem(action: &str, path: &Path, error: &std::io::Error) -> Box<Problem> {
    problem(
        Code::FileAccess,
        format!("cannot {action} {}", path.display()),
        vec![error.to_string()],
        "check the permissions and free space of that directory".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn concurrent_cached_builds_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let builds = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let out = store
                        .cached("test", "abc", |into| {
                            builds.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            fs::write(into.join("done"), "yes").unwrap();
                            Ok(())
                        })
                        .unwrap();
                    assert!(out.join("done").is_file());
                });
            }
        });
        assert_eq!(builds.load(Ordering::SeqCst), 1);
    }
}
