//! Everything the resolver asks the world: uv, package metadata, and the PyPI and conda names of a package.
use super::{files, lock::Wheel};
use crate::{
    progress::{self, Step},
    store::Store,
    tools::{self, Tool},
    types::{Code, PackageName, Problem, Result},
};
use pep440_rs::Version;
use serde::Deserialize;
use serde_bytes::ByteBuf;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    str::FromStr,
    sync::OnceLock,
    time::Duration,
};

/// Published by prefix.dev from conda-forge's packages; endpoints documented at https://github.com/prefix-dev/parselmouth.
const MAPPING: &str = "https://conda-mapping.prefix.dev";
/// The server that pixi downloads from. `repodata_shards.msgpack.zst` in each folder names one small file per package.
const CONDA_FORGE: &str = "https://conda.anaconda.org/conda-forge";
/// The systems that retread supports.
const SUBDIRS: [&str; 3] = ["linux-64", "linux-aarch64", "noarch"];
/// Tries after the first one, for uv and for downloads alike.
pub(super) const RETRIES: u32 = 2;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);
const DOWNLOAD_LIMIT: u64 = 64 << 20;
/// How many major versions of a conda package are searched for a library.
const MAJOR_VERSIONS: usize = 4;
/// Small files downloaded at the same time, per environment.
const DOWNLOADS: usize = 8;

/// One finished `uv lock`. `lock` is the text of uv.lock, None when uv failed.
pub(super) struct Run {
    pub(super) lock: Option<String>,
    pub(super) stderr: String,
}

/// What conda-forge states for a PyPI release.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct CondaRelease {
    /// Conda name and version.
    pub(super) name: String,
    /// False when conda-forge does not have the release yet, and this is the newest one before it.
    pub(super) same: bool,
    pub(super) builds: Vec<CondaBuild>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct CondaBuild {
    pub(super) subdir: String,
    /// conda-forge builds a release again to correct what it asks for.
    pub(super) number: u64,
    /// `depends` and `constrains`, as written.
    pub(super) asks: Vec<String>,
}

#[derive(Deserialize)]
struct ShardIndex {
    info: ShardInfo,
    shards: BTreeMap<String, ByteBuf>,
}

#[derive(Deserialize)]
struct ShardInfo {
    shards_base_url: String,
}

/// All builds of one package in one folder.
#[derive(Deserialize)]
struct Shard {
    packages: BTreeMap<String, Record>,
    #[serde(rename = "packages.conda")]
    conda: BTreeMap<String, Record>,
}

#[derive(Deserialize)]
struct Record {
    version: String,
    build_number: u64,
    #[serde(default)]
    depends: Vec<String>,
    #[serde(default)]
    constrains: Vec<String>,
}

pub(super) trait Outside {
    /// `held` is a uv.lock to start from: uv keeps its versions where the project allows them.
    /// `step` shows what uv does.
    fn lock(&self, pyproject: &str, held: Option<&str>, python: (u64, u64), step: &Step) -> Result<Run>;
    /// The files of a repository at a revision, and `<url>@<commit>`.
    fn checkout(&self, url: &str, rev: Option<&str>) -> Result<(PathBuf, String)>;
    /// The METADATA text of each wheel. None when its index does not publish it separately.
    fn wheel_metadata(&self, wheels: &[&Wheel]) -> Result<Vec<Option<String>>>;
    /// The files with code in each wheel, with their checksums. None when its index does not serve parts of files.
    fn wheel_files(&self, wheels: &[&Wheel]) -> Result<Vec<Option<files::Files>>>;
    /// The conda-forge package that contains exactly this PyPI release.
    fn conda_name(&self, name: &PackageName, version: &str) -> Result<Option<String>>;
    /// The names of the packages that a conda-forge release depends on. None when conda-forge does not list the release.
    fn conda_dependencies(&self, conda_name: &str, version: &str) -> Result<Option<Vec<String>>>;
    /// What conda-forge states for each PyPI release. None where it does not have the package.
    fn conda_releases(&self, releases: &[&(PackageName, String)]) -> Result<Vec<Option<CondaRelease>>>;
    /// The PyPI names a conda-forge package contains. Empty when it contains none.
    fn pypi_names(&self, conda_name: &str) -> Result<Vec<PackageName>>;
    /// The PyPI names in each conda file. None for a file that the mapping does not know.
    fn pypi_names_of_files(&self, sha256: &[&str]) -> Result<Vec<Option<Vec<PackageName>>>>;
    /// For each release: the error when it does not build from source on this machine.
    fn build_errors(&self, releases: &[&(PackageName, String)], python: (u64, u64)) -> Result<Vec<Option<String>>>;
    fn wait(&self, attempt: u32);
}

pub(super) struct World<'a> {
    uv: &'a Tool,
    store: &'a Store,
    agent: ureq::Agent,
    names: OnceLock<Value>,
    /// For each of `SUBDIRS`: where the file of each package is.
    packages: [OnceLock<BTreeMap<String, String>>; SUBDIRS.len()],
}

fn problem(code: Code, what: String, why: String, fix: &str) -> Box<Problem> {
    Problem::new(code, what, vec![why], None, fix.to_string())
}

fn write(path: &Path, text: &str) -> Result<()> {
    fs::write(path, text)
        .map_err(|e| problem(Code::FileAccess, format!("cannot write {}", path.display()), e.to_string(), "check free space and permissions"))
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path)
        .map_err(|e| problem(Code::FileAccess, format!("cannot read {}", path.display()), e.to_string(), "delete that file and run again"))
}

impl<'a> World<'a> {
    pub(super) fn new(uv: &'a Tool, store: &'a Store) -> Self {
        let config = ureq::Agent::config_builder().timeout_global(Some(DOWNLOAD_TIMEOUT)).build();
        Self { uv, store, agent: config.into(), names: OnceLock::new(), packages: Default::default() }
    }

    fn get_once(&self, url: &str) -> std::result::Result<Vec<u8>, ureq::Error> {
        self.agent.get(url).call()?.body_mut().with_config().limit(DOWNLOAD_LIMIT).read_to_vec()
    }

    fn get(&self, url: &str) -> Result<Option<String>> {
        Ok(self.bytes(url)?.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// None when the server says there is no such file. S3 indexes answer 403 for that.
    fn bytes(&self, url: &str) -> Result<Option<Vec<u8>>> {
        let mut attempt = 0;
        loop {
            match self.get_once(url) {
                Ok(bytes) => return Ok(Some(bytes)),
                Err(ureq::Error::StatusCode(403 | 404)) => return Ok(None),
                Err(_) if attempt < RETRIES => {
                    attempt += 1;
                    self.wait(attempt);
                }
                Err(e) => {
                    return Err(problem(Code::IndexUnreachable, format!("cannot download {url}"), e.to_string(), "check the network and run again"));
                }
            }
        }
    }

    /// The last `length` bytes of a file. The storage behind GitHub does not know ranges from the end, so the size comes first.
    fn tail(&self, url: &str, length: u64) -> Result<Option<Vec<u8>>> {
        let mut answer = self.agent.get(url).header("Range", "bytes=0-0").call();
        for attempt in 1..=RETRIES {
            if answer.is_ok() {
                break;
            }
            self.wait(attempt);
            answer = self.agent.get(url).header("Range", "bytes=0-0").call();
        }
        let size = answer.ok().filter(|answer| answer.status() == 206).and_then(|answer| {
            let range = answer.headers().get("content-range")?.to_str().ok()?;
            range.rsplit('/').next()?.parse::<u64>().ok()
        });
        match size {
            Some(size) => self.part(url, &format!("{}-{}", size.saturating_sub(length), size.saturating_sub(1))),
            None => Ok(None),
        }
    }

    /// Part of a file: `range` as in HTTP. None when the server sends something else.
    fn part(&self, url: &str, range: &str) -> Result<Option<Vec<u8>>> {
        let mut attempt = 0;
        loop {
            let answer = self.agent.get(url).header("Range", format!("bytes={range}")).call().and_then(|mut answer| {
                let whole = answer.status() != 206;
                if whole { Ok(None) } else { answer.body_mut().with_config().limit(DOWNLOAD_LIMIT).read_to_vec().map(Some) }
            });
            match answer {
                Ok(bytes) => return Ok(bytes),
                Err(ureq::Error::StatusCode(_)) if attempt == RETRIES => return Ok(None),
                Err(_) if attempt < RETRIES => {
                    attempt += 1;
                    self.wait(attempt);
                }
                Err(e) => {
                    return Err(problem(Code::IndexUnreachable, format!("cannot download {url}"), e.to_string(), "check the network and run again"));
                }
            }
        }
    }

    /// The list of files at the end of a zip archive. None when it cannot be read without the rest.
    fn list_of(&self, url: &str) -> Result<Option<Vec<u8>>> {
        let Some(tail) = self.tail(url, files::TAIL)? else { return Ok(None) };
        let Some((start, size)) = files::place(&tail) else { return Ok(None) };
        // The end record is 22 bytes long and has no comment in a package, so this is where the list starts if it is here.
        let here = usize::try_from(size + 22).ok().and_then(|length| tail.len().checked_sub(length));
        match here.and_then(|start| tail.get(start..)).filter(|list| size == 0 || list.starts_with(b"PK")) {
            Some(list) => Ok(Some(list.to_vec())),
            None => self.part(url, &format!("{start}-{}", (start + size).saturating_sub(1))),
        }
    }

    fn files_of(&self, wheel: &Wheel) -> Result<Option<files::Files>> {
        let url = wheel.url().filter(|url| url.starts_with("http")).map(|url| url.split('#').next().unwrap_or(url));
        let (Some(url), Some(hash)) = (url, wheel.hash.as_deref().and_then(|hash| hash.strip_prefix("sha256:"))) else {
            return Ok(None);
        };
        let answer = self.cached("wheel-files", hash, || {
            let Some(list) = self.list_of(url)? else { return Ok(None) };
            Ok(files::code(&list).map(|files| files.iter().map(|(path, sum)| format!("{sum} {path}\n")).collect()))
        })?;
        Ok(answer.map(|text| {
            text.lines().filter_map(|line| line.split_once(' ')).filter_map(|(sum, path)| Some((path.to_owned(), sum.parse().ok()?))).collect()
        }))
    }

    fn json(&self, url: &str) -> Result<Option<Value>> {
        let Some(text) = self.get(url)? else {
            return Ok(None);
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| problem(Code::IndexUnreachable, format!("{url} is not JSON"), e.to_string(), "run again later"))
    }

    /// Caches an answer, but not the absence of one: a package can be published tomorrow.
    fn cached(&self, kind: &str, key: &str, ask: impl FnOnce() -> Result<Option<String>>) -> Result<Option<String>> {
        // The store repeats a failed build's error to every environment that asks, so the error itself has to say it.
        let answer = self.store.cached(kind, key, |dir| match ask()? {
            Some(text) => write(&dir.join("answer"), &text),
            None => Err(problem(Code::NothingPublished, format!("no answer for {kind} {key}"), String::new(), "none")),
        });
        match answer {
            Ok(dir) => read(&dir.join("answer")).map(Some),
            Err(e) if e.code == Code::NothingPublished => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The PyPI names in a conda-forge package, none when it is no Python package. None when conda-forge does not have it.
    fn known_pypi_names(&self, conda_name: &str) -> Result<Option<Vec<PackageName>>> {
        let answer = self.cached("pypi-names", conda_name, || {
            let all = match self.names.get() {
                Some(all) => all,
                None => {
                    let url = format!("{MAPPING}/compressed-v0/conda-forge/compressed_mapping.json");
                    let all = self.json(&url)?.ok_or_else(|| {
                        problem(Code::IndexUnreachable, format!("{url} does not exist"), "the conda to PyPI name mapping moved".into(), "report it to retread")
                    })?;
                    self.names.get_or_init(|| all)
                }
            };
            Ok(all.get(conda_name).map(pypi_names_in).map(|names| names.join("\n")))
        })?;
        Ok(answer.map(|text| text.lines().map(PackageName::new).collect()))
    }

    fn names_of_file(&self, sha256: &str) -> Result<Option<Vec<PackageName>>> {
        let answer = self.cached("pypi-names-of-file", sha256, || {
            let entry = self.json(&format!("{MAPPING}/hash-v0/{sha256}"))?;
            Ok(entry.map(|entry| pypi_names_in(&entry["pypi_normalized_names"]).join("\n")))
        })?;
        Ok(answer.map(|text| text.lines().map(PackageName::new).collect()))
    }

    fn build_error(&self, (name, version): &(PackageName, String), (major, minor): (u64, u64)) -> Result<Option<String>> {
        let built = self.store.cached("source-builds", &format!("{name}-{version}-{major}.{minor}"), |dir| {
            let scratch = self.store.scratch()?;
            let mut command = Command::new(&self.uv.path);
            command
                .args(["pip", "install", "--no-deps", "--no-progress", "--color", "never", "--index-url", "https://pypi.org/simple"])
                .args(["--no-binary", name.as_str(), "--python", &format!("{major}.{minor}"), "--target"])
                .arg(scratch.path().join("target"))
                .arg(format!("{name}=={version}"))
                .current_dir(scratch.path());
            let (status, printed) = self
                .store
                .run_build(&format!("{name} {version}"), &mut command)
                .map_err(|e| problem(Code::ToolMissing, format!("cannot run {}", self.uv.path.display()), e.to_string(), "reinstall uv"))?;
            if status.success() {
                return write(&dir.join("built"), "");
            }
            let why = tools::first_error(&printed);
            Err(problem(Code::BuildFailed, format!("cannot build {name} {version}"), why, "none"))
        });
        match built {
            Ok(_) => Ok(None),
            Err(problem) if problem.code == Code::BuildFailed => Ok(Some(problem.why.join("\n"))),
            Err(problem) => Err(problem),
        }
    }

    fn conda_release(&self, (name, version): &(PackageName, String)) -> Result<Option<CondaRelease>> {
        // New releases come every day, so the list is asked for once a day. An empty text is a package that conda-forge lacks.
        let list = self.cached("conda-releases", &format!("{name}-{}", today()), || {
            let answer = self.json(&format!("{MAPPING}/pypi-to-conda-v1/conda-forge/{name}.json"))?;
            Ok(Some(answer.map_or_else(String::new, |answer| answer["conda_versions"].to_string())))
        })?;
        let list: Value = serde_json::from_str(&list.unwrap_or_default()).unwrap_or_default();
        let Some((conda_name, found, same)) = newest_until(&list, version) else { return Ok(None) };
        let builds = self.conda_builds(&conda_name, &found)?;
        let builds = builds.into_iter().map(|(mut build, constrains)| {
            build.asks.extend(constrains);
            build
        });
        Ok(Some(CondaRelease { name: format!("{conda_name} {found}"), same, builds: builds.collect() }))
    }

    /// The builds of a release on conda-forge, with what each depends on in `asks`, and what it constrains.
    fn conda_builds(&self, name: &str, version: &str) -> Result<Vec<(CondaBuild, Vec<String>)>> {
        // An environment asks for hundreds of releases, so the answer for each is kept, and not only the large files that it is from.
        let text = self.cached("conda-builds-of-release", &format!("{name}-{version}-{}", today()), || {
            let mut out = String::new();
            for (subdir, packages) in SUBDIRS.iter().zip(&self.packages) {
                let Some(url) = self.packages_in(subdir, packages)?.get(name) else { continue };
                let hash = url.rsplit('/').next().unwrap_or(url);
                let builds = self.cached("conda-builds", hash, || {
                    let Some(bytes) = self.bytes(url)? else { return Ok(None) };
                    Ok(Some(builds_in(&unpack::<Shard>(url, &bytes)?)))
                })?;
                let lines = builds.iter().flat_map(|text| text.lines()).filter(|line| build_in(line, subdir, version).is_some());
                out.extend(lines.map(|line| format!("{subdir}\t{line}\n")));
            }
            Ok(Some(out))
        })?;
        let text = text.unwrap_or_default();
        Ok(text.lines().filter_map(|line| line.split_once('\t')).filter_map(|(subdir, line)| build_in(line, subdir, version)).collect())
    }

    /// Where the file of each package in a folder of conda-forge is.
    fn packages_in<'p>(&self, subdir: &str, known: &'p OnceLock<BTreeMap<String, String>>) -> Result<&'p BTreeMap<String, String>> {
        if let Some(packages) = known.get() {
            return Ok(packages);
        }
        let folder = format!("{CONDA_FORGE}/{subdir}");
        let text = self.cached("conda-packages", &format!("{subdir}-{}", today()), || {
            let url = format!("{folder}/repodata_shards.msgpack.zst");
            let missing = || problem(Code::IndexUnreachable, format!("{url} does not exist"), String::new(), "report it to retread");
            let index: ShardIndex = unpack(&url, &self.bytes(&url)?.ok_or_else(missing)?)?;
            let base = match index.info.shards_base_url.trim_end_matches('/') {
                base if base.contains("://") => base.to_string(),
                "" | "." => folder.clone(),
                base => format!("{folder}/{}", base.trim_start_matches("./")),
            };
            let hex = |hash: &ByteBuf| hash.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
            Ok(Some(index.shards.iter().map(|(name, hash)| format!("{name}\t{base}/{}.msgpack.zst\n", hex(hash))).collect()))
        })?;
        let text = text.unwrap_or_default();
        let packages = text.lines().filter_map(|line| line.split_once('\t')).map(|(name, url)| (name.to_string(), url.to_string()));
        Ok(known.get_or_init(|| packages.collect()))
    }

    /// Where all builds of a package in a folder of conda-forge are listed. None when it is not there.
    fn shard(&self, subdir: &str, name: &str) -> Result<Option<&String>> {
        let Some(at) = SUBDIRS.iter().position(|known| *known == subdir) else { return Ok(None) };
        Ok(self.packages_in(subdir, &self.packages[at])?.get(name))
    }

    /// One path per line of what a conda package installs. It is not downloaded: a `.conda` file is a zip archive, and the list
    /// is in the small part of it that begins with `info-`.
    fn conda_files(&self, subdir: &str, file: &str) -> Result<Option<String>> {
        let url = format!("{CONDA_FORGE}/{subdir}/{file}");
        self.cached("conda-files", &format!("{subdir}-{file}"), || {
            let Some(list) = self.list_of(&url)? else { return Ok(None) };
            let Some((start, size)) = files::member(&list, "info-") else { return Ok(None) };
            let info = self.part(&url, &format!("{start}-{}", start + files::HEADER + size))?;
            Ok(info.as_deref().and_then(|bytes| files::content(bytes, size)).and_then(paths_in))
        })
    }

    /// See `package_with_library`.
    fn with_library(&self, package: &PackageName, version: &str, libraries: &[String], subdirs: &[&str]) -> Result<Option<(String, String, String)>> {
        let Some(first) = subdirs.first() else { return Ok(None) };
        let release = self.conda_release(&(package.clone(), version.to_string()))?;
        let asked = release.iter().flat_map(|release| &release.builds).flat_map(|build| &build.asks);
        let stated = asked.filter_map(|spec| spec.split_whitespace().next()).map(str::to_string);
        let mut seen = BTreeSet::new();
        for name in libraries.iter().flat_map(|library| names_of(library)).chain(stated).filter(|name| seen.insert(name.clone())) {
            let mut everywhere = true;
            for subdir in subdirs {
                everywhere &= self.shard(subdir, &name)?.is_some();
            }
            let Some(url) = self.shard(first, &name)?.filter(|_| everywhere) else { continue };
            let Some(bytes) = self.bytes(url)? else { continue };
            for (place, (major, file)) in newest_builds(&unpack(url, &bytes)?).into_iter().enumerate() {
                let Some(paths) = self.conda_files(first, &file)? else { continue };
                if let Some(library) = libraries.iter().find_map(|library| paths.lines().find_map(|path| same_library(path, library))) {
                    let limit = if place == 0 { "*".to_string() } else { format!("{major}.*") };
                    return Ok(Some((name, limit, library)));
                }
            }
        }
        Ok(None)
    }

    fn one_metadata(&self, wheel: &Wheel) -> Result<Option<String>> {
        let Some(url) = wheel.url().filter(|url| url.starts_with("http")) else {
            return Ok(None);
        };
        // PEP 658: beside the wheel, under its name plus `.metadata`.
        let url = format!("{}.metadata", url.split('#').next().unwrap_or(url));
        match wheel.hash.as_deref().and_then(|hash| hash.strip_prefix("sha256:")) {
            Some(hash) => self.cached("wheel-metadata", hash, || self.get(&url)),
            None => self.get(&url),
        }
    }
}

/// The number of today, for answers that are asked for once a day.
fn today() -> u64 {
    std::time::UNIX_EPOCH.elapsed().map_or(0, |time| time.as_secs() / 86_400)
}

/// The answers for all of `items`, in their order, `DOWNLOADS` at a time.
fn each<I: Copy + Sync, T: Send>(items: &[I], ask: impl Fn(I) -> Result<T> + Sync) -> Result<Vec<T>> {
    let ask = &ask;
    std::thread::scope(|scope| {
        let parts = items.chunks(items.len().div_ceil(DOWNLOADS).max(1));
        let running: Vec<_> = parts.map(|part| scope.spawn(move || part.iter().map(|item| ask(*item)).collect::<Result<Vec<T>>>())).collect();
        let mut all = Vec::with_capacity(items.len());
        for thread in running {
            all.extend(thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))?);
        }
        Ok(all)
    })
}

impl Outside for World<'_> {
    fn lock(&self, pyproject: &str, held: Option<&str>, python: (u64, u64), step: &Step) -> Result<Run> {
        let dir = self.store.scratch()?;
        write(&dir.path().join("pyproject.toml"), pyproject)?;
        if let Some(held) = held {
            write(&dir.path().join("uv.lock"), held)?;
        }
        let temporary = dir.path().join("tmp");
        fs::create_dir(&temporary).map_err(|e| {
            problem(Code::FileAccess, format!("cannot create {}", temporary.display()), e.to_string(), "check free space and permissions")
        })?;
        let mut command = Command::new(&self.uv.path);
        command
            .args(["lock", "--verbose", "--no-progress", "--color", "never", "--python"])
            .arg(format!("{}.{}", python.0, python.1))
            .arg("--project")
            .arg(dir.path())
            .current_dir(dir.path())
            .env_clear()
            .envs(self.store.child_environment())
            .env("UV_CACHE_DIR", self.store.uv_cache())
            .env("TMPDIR", &temporary)
            // Never ask for a password: nobody would see the question.
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
        let (status, printed) = progress::output(&mut command, step, &mut progress::last_line)
            .map_err(|e| problem(Code::ToolMissing, format!("cannot run {}", self.uv.path.display()), e.to_string(), "reinstall uv"))?;
        let lock = match status.success() {
            true => Some(read(&dir.path().join("uv.lock"))?),
            false => None,
        };
        // The name of the scratch directory is new in every run, and this text gets into issues.json.
        let stderr = printed.replace(&dir.path().display().to_string(), "<scratch>");
        Ok(Run { lock, stderr })
    }

    fn checkout(&self, url: &str, rev: Option<&str>) -> Result<(PathBuf, String)> {
        let checkout = self.store.checkout(url, rev)?;
        Ok((checkout.path, format!("{url}@{}", checkout.commit)))
    }

    fn wheel_metadata(&self, wheels: &[&Wheel]) -> Result<Vec<Option<String>>> {
        each(wheels, |wheel| self.one_metadata(wheel))
    }

    fn pypi_names_of_files(&self, sha256: &[&str]) -> Result<Vec<Option<Vec<PackageName>>>> {
        each(sha256, |hash| self.names_of_file(hash))
    }

    fn conda_name(&self, name: &PackageName, version: &str) -> Result<Option<String>> {
        self.cached("conda-name", &format!("{name}-{version}"), || {
            let url = format!("{MAPPING}/pypi-to-conda-v1/conda-forge/{name}.json");
            Ok(self.json(&url)?.and_then(|answer| conda_name_in(&answer, version)))
        })
    }

    fn conda_dependencies(&self, conda_name: &str, version: &str) -> Result<Option<Vec<String>>> {
        let builds = self.conda_builds(conda_name, version)?;
        Ok((!builds.is_empty()).then(|| dependencies_of(&builds).into_iter().collect()))
    }

    fn conda_releases(&self, releases: &[&(PackageName, String)]) -> Result<Vec<Option<CondaRelease>>> {
        each(releases, |release| self.conda_release(release))
    }

    fn pypi_names(&self, conda_name: &str) -> Result<Vec<PackageName>> {
        Ok(self.known_pypi_names(conda_name)?.unwrap_or_default())
    }

    fn wheel_files(&self, wheels: &[&Wheel]) -> Result<Vec<Option<files::Files>>> {
        each(wheels, |wheel| self.files_of(wheel))
    }

    fn build_errors(&self, releases: &[&(PackageName, String)], python: (u64, u64)) -> Result<Vec<Option<String>>> {
        each(releases, |release| self.build_error(release, python))
    }

    fn wait(&self, attempt: u32) {
        std::thread::sleep(Duration::from_secs(2 << attempt));
    }
}

/// For detection, which has no solve yet. See `World::known_pypi_names`.
pub fn conda_names<'a>(uv: &'a Tool, store: &'a Store) -> impl Fn(&str) -> Result<Option<Vec<PackageName>>> + 'a {
    let world = World::new(uv, store);
    move |conda_name| world.known_pypi_names(conda_name)
}

/// The conda-forge package that has one of these libraries, for a package from PyPI: its name, a limit on its version, and the
/// library. It is looked for under names like that of the library, and in what conda-forge's own build of the package depends on.
/// Only the list of files in the package decides.
pub fn package_with_library(
    uv: &Tool,
    store: &Store,
    package: &PackageName,
    version: &str,
    libraries: &[String],
    subdirs: &[&str],
) -> Result<Option<(String, String, String)>> {
    World::new(uv, store).with_library(package, version, libraries, subdirs)
}

/// What a conda package with this library can be called: `libhidapi-hidraw.so.0` is in `libhidapi`, `libusb-1.0.so.0` in `libusb`,
/// and `libX11.so.6` in `xorg-libx11`.
fn names_of(library: &str) -> Vec<String> {
    let mut stem = library.split(".so").next().unwrap_or_default().to_lowercase();
    let mut out = Vec::new();
    while stem.trim_start_matches("lib").len() > 1 {
        out.extend([stem.clone(), stem.trim_start_matches("lib").to_string(), format!("xorg-{stem}")]);
        let without_number = stem.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
        let shorter = if without_number.len() < stem.len() { without_number.trim_end_matches(['-', '_']) } else { stem.rfind(['-', '_']).map_or("", |at| &stem[..at]) };
        stem = shorter.to_string();
    }
    out
}

/// The name of the library at a path of a conda package, when it is the wanted one. `*` stands for any version of it.
fn same_library(path: &str, wanted: &str) -> Option<String> {
    let name = path.strip_prefix("lib/")?;
    let same = match wanted.strip_suffix('*') {
        Some(any) => name.strip_prefix(any).is_some_and(|rest| rest.is_empty() || rest.starts_with('.')),
        None => name == wanted,
    };
    same.then(|| name.to_string())
}

/// The newest build of each of the last major versions, newest first, as major version and file name.
fn newest_builds(shard: &Shard) -> Vec<(u64, String)> {
    let mut newest: BTreeMap<u64, (Version, u64, &String)> = BTreeMap::new();
    for (file, build) in &shard.conda {
        let Ok(version) = Version::from_str(&build.version) else { continue };
        let major = version.release().first().copied().unwrap_or_default();
        let this = (version, build.build_number, file);
        if newest.get(&major).is_none_or(|known| *known < this) {
            newest.insert(major, this);
        }
    }
    newest.into_iter().rev().take(MAJOR_VERSIONS).map(|(major, (_, _, file))| (major, file.clone())).collect()
}

/// The `_path` entries of `info/paths.json`, one per line.
fn paths_in(info: &[u8]) -> Option<String> {
    let mut archive = tar::Archive::new(zstd::Decoder::new(info).ok()?);
    let is_list = |entry: &tar::Entry<'_, _>| entry.path().is_ok_and(|path| path == Path::new("info/paths.json"));
    let entry = archive.entries().ok()?.map_while(std::result::Result::ok).find(is_list)?;
    let list: Value = serde_json::from_reader(entry).ok()?;
    Some(list.get("paths")?.as_array()?.iter().filter_map(|path| path.get("_path")?.as_str()).map(|path| format!("{path}\n")).collect())
}

/// The names of the files on a page of a package index, asked for once a day.
pub fn files_of_index<'a>(uv: &'a Tool, store: &'a Store) -> impl Fn(&str) -> Result<Vec<String>> + 'a {
    let world = World::new(uv, store);
    move |url| {
        let day = today();
        let page = world.cached("index-page", &format!("{}-{day}", url.replace('/', "_")), || world.get(url))?;
        let page = page.ok_or_else(|| problem(Code::IndexUnreachable, format!("{url} does not exist"), String::new(), "report it to retread"))?;
        Ok(page.split("</a>").filter_map(|link| Some(link.rsplit_once('>')?.1.trim().to_owned())).filter(|name| !name.is_empty()).collect())
    }
}

/// `{"conda_versions": {"4.0.1": "flatdict"}}`. A list is accepted when it leaves no choice.
fn conda_name_in(answer: &Value, version: &str) -> Option<String> {
    let wanted = Version::from_str(version).ok()?;
    let (_, name) = answer
        .get("conda_versions")?
        .as_object()?
        .iter()
        .find(|(version, _)| Version::from_str(version).is_ok_and(|v| v == wanted))?;
    match name {
        Value::String(name) => Some(name.clone()),
        Value::Array(names) => match names.as_slice() {
            [only] => only.as_str().map(str::to_string),
            _ => None,
        },
        _ => None,
    }
}

/// The names in all builds of a release, without virtual packages such as `__glibc`.
fn dependencies_of(builds: &[(CondaBuild, Vec<String>)]) -> BTreeSet<String> {
    let names = builds.iter().flat_map(|(build, _)| &build.asks).filter_map(|spec| spec.split_whitespace().next());
    names.filter(|name| !name.starts_with("__")).map(str::to_string).collect()
}

fn unpack<T: serde::de::DeserializeOwned>(url: &str, packed: &[u8]) -> Result<T> {
    let failed = |why: String| problem(Code::IndexUnreachable, format!("{url} cannot be read"), why, "run again later");
    let text = zstd::decode_all(packed).map_err(|e| failed(e.to_string()))?;
    rmp_serde::from_slice(&text).map_err(|e| failed(e.to_string()))
}

/// The conda name and version of a PyPI release in `{"26.0.1": "pyarrow-core"}`, or of the newest one before it, and whether it
/// is the same release. None when several conda packages have it.
fn newest_until(list: &Value, version: &str) -> Option<(String, String, bool)> {
    let wanted = Version::from_str(version).ok()?;
    let known = list.as_object()?.iter().filter_map(|(text, name)| Some((Version::from_str(text).ok()?, text, name)));
    let (found, text, name) = known.filter(|(v, _, _)| *v <= wanted).max_by(|a, b| a.0.cmp(&b.0))?;
    let name = match name.as_array().map(Vec::as_slice) {
        Some([only]) => only.as_str()?,
        Some(_) => return None,
        None => name.as_str()?,
    };
    Some((name.to_string(), text.clone(), found == wanted))
}

/// One line for each build: its version, its number and all it asks for, separated by tabs. What it only constrains starts with `~`.
fn builds_in(shard: &Shard) -> String {
    let lines: BTreeSet<String> = shard
        .packages
        .values()
        .chain(shard.conda.values())
        .map(|build| {
            let constrains = build.constrains.iter().map(|spec| format!("~{spec}"));
            let start = [build.version.clone(), build.build_number.to_string()];
            start.into_iter().chain(build.depends.iter().cloned()).chain(constrains).collect::<Vec<_>>().join("\t")
        })
        .collect();
    lines.into_iter().collect::<Vec<_>>().join("\n")
}

/// A line of `builds_in`, when it is of this version.
fn build_in(line: &str, subdir: &str, version: &str) -> Option<(CondaBuild, Vec<String>)> {
    let mut parts = line.strip_prefix(version)?.strip_prefix('\t')?.split('\t');
    let number = parts.next()?.parse().ok()?;
    let (constrains, asks): (Vec<&str>, Vec<&str>) = parts.partition(|spec| spec.starts_with('~'));
    let asks = asks.into_iter().map(str::to_string).collect();
    let constrains = constrains.into_iter().map(|spec| spec[1..].to_string()).collect();
    Some((CondaBuild { subdir: subdir.into(), number, asks }, constrains))
}

/// `["torch"]`, or null for a package without Python distributions.
fn pypi_names_in(entry: &Value) -> Vec<String> {
    entry.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mapping_is_read_by_version() {
        // Answer of pypi-to-conda-v1/conda-forge/flatdict.json on 2026-12-25.
        let answer: Value = serde_json::from_str(
            r#"{"format_version":"1.0","channel":"conda-forge","pypi_name":"flatdict","conda_versions":{"4.0.1":"flatdict","4.1.0":"flatdict"}}"#,
        )
        .unwrap();
        assert_eq!(conda_name_in(&answer, "4.0.1").as_deref(), Some("flatdict"));
        assert_eq!(conda_name_in(&answer, "4.0.2"), None);
    }

    #[test]
    fn a_release_that_conda_forge_lacks_gets_the_one_before_it() {
        // Shortened from the answers for pyarrow on 2026-12-26.
        let list = serde_json::json!({"25.0.1": "pyarrow-core", "26.0.1": "pyarrow-core", "26.0.0": "pyarrow-core", "9.0.0": ["pyarrow", "arrow"]});
        assert_eq!(newest_until(&list, "26.0.0"), Some(("pyarrow-core".into(), "26.0.0".into(), true)));
        assert_eq!(newest_until(&list, "27.0.0"), Some(("pyarrow-core".into(), "26.0.1".into(), false)));
        assert_eq!(newest_until(&list, "9.0.0"), None);
        assert_eq!(newest_until(&Value::Null, "1"), None);
    }

    #[test]
    fn the_builds_of_a_release_are_read() {
        // Shortened from the file of pyarrow-core and made up for the second build.
        let shard: Shard = serde_json::from_value(serde_json::json!({
            "packages": {"a-26.0.1-0.tar.bz2": {"version": "26.0.1", "build_number": 0, "depends": ["python >=3.10", "__glibc >=2.17"]}},
            "packages.conda": {
                "a-26.0.1-1.conda":
                    {"version": "26.0.1", "build_number": 1, "depends": ["python_abi 3.11.* *_cp311"], "constrains": ["numpy >=2.0,<3"]},
                "a-26.0.10-0.conda": {"version": "26.0.10", "build_number": 0, "depends": ["nltk"]},
            },
        }))
        .unwrap();
        let text = builds_in(&shard);
        let builds: Vec<_> = text.lines().filter_map(|line| build_in(line, "linux-64", "26.0.1")).collect();
        assert_eq!(builds.len(), 2);
        assert_eq!((builds[1].0.number, builds[1].1.as_slice()), (1, &["numpy >=2.0,<3".to_string()][..]));
        assert_eq!(dependencies_of(&builds).into_iter().collect::<Vec<_>>(), ["python", "python_abi"]);
    }

    #[test]
    fn a_library_is_looked_for_under_likely_names_and_recognized_by_its_file() {
        assert!(names_of("libhidapi-hidraw.so.0").contains(&"libhidapi".to_string()));
        assert!(names_of("libusb-1.0.so.0").contains(&"libusb".to_string()));
        assert!(names_of("libX11.so.6").contains(&"xorg-libx11".to_string()));
        assert!(names_of("libsndfile.so*").contains(&"libsndfile".to_string()));
        assert!(names_of("").is_empty());
        assert_eq!(same_library("lib/libsndfile.so.1", "libsndfile.so*").as_deref(), Some("libsndfile.so.1"));
        assert_eq!(same_library("lib/libsndfile.so.1", "libsndfile.so"), None);
        assert_eq!(same_library("lib/libsndfile.solid", "libsndfile.so*"), None);
        assert_eq!(same_library("share/libsndfile.so", "libsndfile.so"), None);
    }

    #[test]
    fn the_newest_build_of_each_major_version_is_searched() {
        let record = |version: &str, number: u64| Record { version: version.into(), build_number: number, depends: Vec::new(), constrains: Vec::new() };
        let conda = [("a", "7.1", 0), ("b", "7.1", 2), ("c", "8.0.1", 0), ("d", "6.9", 5), ("e", "not a version", 0)];
        let shard = Shard { packages: BTreeMap::new(), conda: conda.into_iter().map(|(file, version, number)| (file.to_string(), record(version, number))).collect() };
        assert_eq!(newest_builds(&shard), [(8, "c".to_string()), (7, "b".to_string()), (6, "d".to_string())]);
    }

    #[test]
    fn the_paths_of_a_conda_package_are_read_from_its_info_part() {
        let mut tar = tar::Builder::new(Vec::new());
        for (name, text) in [("info/index.json", "{}"), ("info/paths.json", r#"{"paths": [{"_path": "lib/liba.so.1"}, {"_path": "bin/a"}]}"#)] {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            tar.append_data(&mut header, name, text.as_bytes()).unwrap();
        }
        let packed = zstd::encode_all(tar.into_inner().unwrap().as_slice(), 1).unwrap();
        assert_eq!(paths_in(&packed).as_deref(), Some("lib/liba.so.1\nbin/a\n"));
        assert_eq!(paths_in(b"no archive"), None);
    }

    #[test]
    fn a_conda_package_can_have_no_or_several_pypi_names() {
        assert!(pypi_names_in(&Value::Null).is_empty());
        let entry = serde_json::json!(["opencv-python", "opencv-python-headless"]);
        assert_eq!(pypi_names_in(&entry).len(), 2);
    }
}
