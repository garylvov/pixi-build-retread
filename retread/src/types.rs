//! The contract between the steps. Every module depends on this file and on nothing of another module's internals.
use serde::{Deserialize, Serialize};
use std::{collections::{BTreeMap, BTreeSet}, fmt, path::PathBuf};

/// A distribution name in PEP 503 normal form. The only way to make one is `PackageName::new`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PackageName(String);

impl PackageName {
    pub fn new(raw: &str) -> Self {
        let mut out = String::with_capacity(raw.len());
        for c in raw.trim().chars() {
            match c {
                '-' | '_' | '.' if out.ends_with('-') => {}
                '-' | '_' | '.' => out.push('-'),
                c => out.push(c.to_ascii_lowercase()),
            }
        }
        Self(out)
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PackageName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where a fact comes from. `file` is relative to the workspace root, or a URL for a remote source.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Location {
    pub file: String,
    pub line: Option<usize>,
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}:{line}", self.file),
            None => f.write_str(&self.file),
        }
    }
}

/// What kind of warning or error something is. The names are written to `.retread/issues.json` and read by other tools, so
/// an existing one never changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Code {
    /// pixi.retread.toml is not valid, or says something retread does not support.
    ManifestInvalid,
    /// Two entries exclude each other.
    EntriesContradict,
    /// The Python version is not stated, not one minor release, or not known to retread.
    PythonUnclear,
    /// A source does not allow the Python version of the environment.
    PythonExcluded,
    PlatformUnsupported,
    /// A repository, a revision or a path does not exist or cannot be read.
    SourceUnavailable,
    /// A source was read, and its project files are missing or broken.
    SourceInvalid,
    /// An entry asks for a release that the known facts do not cover.
    ReleaseUnknown,
    /// An entry excludes a security minimum of the known facts.
    MinimumExcluded,
    GlibcTooOld,
    NoSolution,
    /// Solving ended at the limit of solves with requirements that could still be met.
    SolveLimitReached,
    NoFileForPlatform,
    /// Two packages overwrite each other's files.
    FilesClash,
    BuildFailed,
    /// uv could not tell what a package asks for.
    RequirementsUnreadable,
    IndexUnreachable,
    /// uv failed in a way that has no code of its own.
    UvFailed,
    PixiRefused,
    /// uv, pixi or git is not there, is too old or does not run.
    ToolMissing,
    LockMissing,
    LockOutOfDate,
    LockInvalid,
    /// A file could not be read or written.
    FileAccess,
    StorageUnusable,
    /// A limit of a transitive dependency was not honoured.
    LimitRelaxed,
    /// No package of the environment provides an imported module.
    ImportMissing,
    /// A package of a dependency file is in no channel of the environment.
    PackageUnavailable,
    /// A package comes from an index that only the development settings of a dependency name.
    DependencyIndexUsed,
    /// An index has no answer to a question. Never shown: whoever asks handles it.
    NothingPublished,
    /// A bug in retread.
    Internal,
}

/// An error the user can act on. All failures that reach the user are one of these.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub code: Code,
    /// One sentence, without the name of the environment: the same failure in several of them is shown once.
    pub what: String,
    pub why: Vec<String>,
    pub at: Option<Location>,
    pub fix: String,
    pub package: Option<PackageName>,
    pub platforms: Vec<String>,
    /// What uv, pixi or git printed, by line.
    pub output: Vec<String>,
}

impl Problem {
    pub fn new(code: Code, what: String, why: Vec<String>, at: Option<Location>, fix: String) -> Box<Self> {
        Box::new(Self { code, what, why, at, fix, package: None, platforms: Vec::new(), output: Vec::new() })
    }
    pub fn about(mut self: Box<Self>, package: &PackageName) -> Box<Self> {
        self.package = Some(package.clone());
        self
    }
    pub fn on(mut self: Box<Self>, platform: &str) -> Box<Self> {
        self.platforms.push(platform.to_string());
        self
    }
    pub fn printed(mut self: Box<Self>, output: Vec<String>) -> Box<Self> {
        self.output = output;
        self
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // serde writes the name of a plain variant to a formatter, so the names are stated once.
        self.serialize(f)
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.what)
    }
}
impl std::error::Error for Problem {}
pub type Result<T> = std::result::Result<T, Box<Problem>>;

/// How detection came to a package.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Found {
    /// An import in the code that was scanned.
    Imported,
    /// A line in a file of a project, such as environment.yml, pyproject.toml or requirements.txt.
    Declared,
    /// Neither: retread knows or has tested that it is needed.
    ByRetread,
}

/// Something the tool decided for the user. Every one is printed and recorded in the lock.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Decision {
    /// A project, script or notebook whose code was read.
    Read { subject: String, what: String, at: Location },
    /// A dependency found by detection and added.
    Detected { package: PackageName, found: Found, reason: String, at: Location },
    /// Something detection saw and did not add.
    Skipped { subject: String, reason: String, at: Location },
    /// Two packages install the same files with different content, so one overwrites the other. `files` are examples.
    Clash { package: PackageName, other: PackageName, count: usize, files: Vec<String> },
    /// A project that is compiled with packages of the environment, because its build imports them.
    Compiled { package: PackageName, needs: Vec<String>, at: Location },
    /// An entry of pixi.retread.toml that is no project or does not build, so only its dependencies are installed.
    NotInstalled { package: PackageName, reason: String, at: Location },
    /// An import of a file in the same source, which is not a package to install.
    Local { module: String, file: String, at: Location },
    /// An import that neither pixi.retread.toml, the known modules nor the resolved packages provide.
    Missing { module: String, reason: String, fix: String, at: Location },
    /// A package that a dependency file asks for and that the conda channels do not have under this name.
    Unavailable { package: String, reason: String, fix: String, at: Location },
    /// A package that pixi.retread.toml does not name and that has no file for some platforms, so it is left out there.
    Dropped { package: PackageName, reason: String, platforms: Vec<String>, asked_by: Vec<String> },
    /// A package from an index that only `tool.uv.sources` of a dependency names, because the normal indexes do not have it.
    DependencyIndex { package: PackageName, version: String, index: String, named_by: Option<Location> },
    /// A limit of a transitive dependency that was not honoured. `because` has the entry of pixi.retread.toml that wins and the other
    /// choices that were tried.
    Relaxed { package: PackageName, asked_by: String, asked: String, using: String, because: Vec<String> },
    /// PyPI has only a source release for this version and conda-forge has it built, so it comes from conda.
    TakenFromConda { package: PackageName, version: String, conda_name: String },
    /// An entry added from the known-facts table, or a limit that only conda-forge states.
    KnownFact { entry: String, reason: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    Registry { index: Option<String> },
    Url { url: String },
    Git { url: String, rev: Option<String>, subdirectory: Option<String> },
    Path { path: PathBuf, editable: bool },
}

/// One PyPI requirement. `specifier` is PEP 440 text, empty for any version. `marker` is PEP 508 text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requirement {
    pub name: PackageName,
    pub extras: Vec<String>,
    pub specifier: String,
    pub marker: Option<String>,
    pub source: Source,
    pub at: Location,
}

/// One conda requirement, spec text as written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CondaRequirement {
    pub name: String,
    pub spec: String,
    pub at: Location,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Platform {
    pub name: String,
    pub subdir: String,
    pub virtual_packages: BTreeMap<String, String>,
}

/// One environment as the top-level pixi.retread.toml states it, features merged. Never modified after `intent::load`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environment {
    pub name: String,
    pub features: Vec<String>,
    pub channels: Vec<String>,
    pub platforms: Vec<Platform>,
    pub conda: Vec<CondaRequirement>,
    pub pypi: Vec<Requirement>,
    pub extra_indexes: Vec<String>,
    /// `[activation.env]` as pixi applies it: the first feature that sets a name wins.
    pub activation: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct Workspace {
    pub root: PathBuf,
    pub manifest: PathBuf,
    pub environments: Vec<Environment>,
}

/// What detection and the known-facts table add to an environment. Separate from `Environment` so that
/// top-level entries always stay recognisable.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Additions {
    pub conda: Vec<CondaRequirement>,
    pub pypi: Vec<Requirement>,
    pub extra_indexes: Vec<String>,
    pub activation: BTreeMap<String, String>,
    /// Projects of pixi.retread.toml that cannot be installed. Their dependencies are installed instead, see `Resolution::stand_in`.
    pub not_installed: Vec<PackageName>,
    /// Entries of pixi.retread.toml that name a folder with code and without a project. What it needs is in `conda` and `pypi`.
    pub code_only: Vec<PackageName>,
    pub compiled: Vec<Compiled>,
    /// The versions in an exported environment.yml. The code worked with them, so uv takes them where they fit. They are no limits.
    #[serde(skip)]
    pub preferred: Vec<LockedPackage>,
    pub decisions: Vec<Decision>,
}

/// A project whose build needs packages of the environment, see `compile`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Compiled {
    pub name: PackageName,
    pub version: String,
    /// A folder of the workspace, or a repository at a commit.
    pub source: Source,
    /// PEP 508 texts.
    pub dependencies: Vec<String>,
    pub extras: BTreeMap<String, Vec<String>>,
    /// The packages that the build imports.
    pub needs: Vec<String>,
    /// It compiles for the GPU.
    pub cuda: bool,
    /// Folders in `include` of the environment that the project looks for in `/usr/include`.
    pub headers: Vec<String>,
    /// nvcc gets C++17 in place of the older standard that the project asks for.
    pub newer_standard: bool,
    /// The modules it provides, when only an import asks for it. If it does not compile, they say so when they are imported, and
    /// the rest is installed. Empty when pixi.retread.toml or a project names it: then the installation fails.
    pub optional: Vec<String>,
    /// Of the files, for a folder of the workspace.
    pub digest: Option<String>,
    pub at: Location,
}

impl Compiled {
    /// All dependencies as the metadata of a wheel states them.
    pub fn requires_dist(&self) -> Vec<String> {
        let mut out = self.dependencies.clone();
        for (extra, list) in &self.extras {
            out.extend(list.iter().map(|text| match text.split_once(" ; ") {
                Some((requirement, marker)) => format!("{requirement} ; ({marker}) and extra == '{extra}'"),
                None => format!("{text} ; extra == '{extra}'"),
            }));
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedPackage {
    pub name: PackageName,
    pub version: String,
    /// None for a git, url or path source.
    pub index: Option<String>,
}

/// The result of resolving one environment. `overrides` are complete requirements: extras and markers are restored,
/// because an override replaces them.
/// `conda_constraints` hold for packages that conda brings along for other conda packages.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolution {
    /// What `Additions::not_installed` depends on directly.
    pub stand_in: Vec<Requirement>,
    pub packages: Vec<LockedPackage>,
    pub overrides: Vec<Requirement>,
    pub conda_constraints: Vec<CondaRequirement>,
    pub conda: Vec<CondaRequirement>,
    pub decisions: Vec<Decision>,
    /// The missing imports that a selected wheel provides after all, for `detect::settle_missing`, which drops their warnings.
    #[serde(skip)]
    pub modules: BTreeSet<String>,
    pub solves: u32,
}

/// The committed lock of one environment, `.retread/lock/<environment>.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentLock {
    pub schema: u32,
    pub environment: String,
    pub input_key: String,
    pub uv_version: String,
    pub additions: Additions,
    pub resolution: Resolution,
}

impl EnvironmentLock {
    /// Every decision once, in a fixed order.
    pub fn decisions(&self) -> Vec<&Decision> {
        let mut all: Vec<&Decision> = self.additions.decisions.iter().chain(&self.resolution.decisions).collect();
        all.sort();
        all.dedup();
        all
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum Outcome {
    Unchanged { lock: EnvironmentLock },
    Resolved { lock: EnvironmentLock },
    /// `report` writes the problem as an `Issue`.
    Failed {
        #[serde(skip)]
        problem: Box<Problem>,
    },
}

#[derive(Clone, Debug, Serialize)]
pub struct EnvironmentReport {
    pub environment: String,
    pub seconds: f64,
    pub outcome: Outcome,
}
