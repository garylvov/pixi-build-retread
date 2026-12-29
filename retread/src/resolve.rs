//! Resolves one environment with uv. The single relaxation routine: at most `MAX_SOLVES` solves, top-level entries never change,
//! and every declared limit that the result does not honour becomes a `Relaxed` decision.
mod limits;
mod files;
mod lock;
mod messages;
mod outside;
mod platform;
mod project;
mod sources;

use crate::{
    conda, progress,
    store::Store,
    tools::Tool,
    types::{
        Additions, Code, Compiled, CondaRequirement, Decision, Environment, LockedPackage, Location, PackageName, Problem,
        Requirement, Resolution, Result, Source, Workspace,
    },
};
use limits::Limits;
use lock::{Active, Lock, Package};
use messages::Failure;
pub use limits::python_minor;
pub use lock::PYPI;
pub use outside::{conda_names, files_of_index, package_with_library};
use outside::{CondaBuild, CondaRelease, Outside, RETRIES, World};
use pep440_rs::{Operator, Version, VersionSpecifier, VersionSpecifiers};
use pep508_rs::{ExtraName, MarkerTree, VerbatimUrl, VersionOrUrl};
use platform::{Fit, Target};
use project::{Overrides, Project, Stated};
use sources::{Named, named_indexes, same_index};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    path::Path,
    str::FromStr,
    time::Instant,
};

/// Solves per environment: the first one, one for every set of dropped limits that is tried, and those that restore a limit
/// seen too late. Runs that end in a failed build or for lack of a file are not counted.
const MAX_SOLVES: u32 = 60;
/// Sets of limits that are looked at, without uv, to find the next one to drop.
const MAX_CHOICES: usize = 10_000;
/// Releases taken from conda because uv could not build them. Such a run ends without an answer, so it is not a solve.
const MAX_BUILD_FALLBACKS: usize = 4;
/// Runs that only look for releases with a file for every platform. They relax nothing, so they are no solves.
const MAX_FILE_RUNS: u8 = 8;
/// Solves that only correct what uv read. Each brings new releases, which can need it too.
const MAX_CORRECTIONS: u8 = 8;
/// How often limits from conda-forge are added. uv then often takes the release before, which can need the same one.
const MAX_UNSTATED: u8 = 8;
/// Packages left out because they have no file for a platform. Finding one relaxes nothing, so that run is no solve.
const MAX_DROPPED: usize = 8;
/// A marker that never holds.
const NEVER: &str = "python_version < '0'";
/// The file that `facts` gives as the location of what it adds.
const FACTS: &str = "facts.toml";

/// A PyPI package that a conda package brings, with that conda package.
pub type Given = (PackageName, CondaRequirement);

/// The PyPI packages in `conda`, the conda packages that pixi selects for the environment. pixi installs these and gives none
/// of them up for a package from PyPI.
pub fn given_by_conda(env: &Environment, conda: &[conda::Package], uv: &Tool, store: &Store) -> Result<Vec<Given>> {
    given_with(env, conda, &World::new(uv, store))
}

fn given_with(env: &Environment, conda: &[conda::Package], outside: &dyn Outside) -> Result<Vec<Given>> {
    let packages: Vec<&conda::Package> = conda.iter().filter(|package| package.name != "python").collect();
    let hashes: Vec<&str> = packages.iter().filter_map(|package| package.sha256.as_deref()).collect();
    let mut of_files = outside.pypi_names_of_files(&hashes)?.into_iter();
    let mut given: BTreeMap<PackageName, CondaRequirement> = BTreeMap::new();
    for package in packages {
        // Like pixi: what is known about the file counts, also that it has no Python package. The table by name is only for
        // unknown files, because it can be wrong: one build of nsight-compute has pip inside, so the table calls it pip.
        let of_file = package.sha256.as_ref().and_then(|_| of_files.next().flatten());
        let names = match of_file {
            Some(names) => names,
            None if package.conda_forge => outside.pypi_names(&package.name)?,
            None => continue,
        };
        let stated = env.conda.iter().find(|r| r.name == package.name);
        let at = stated.map_or_else(|| Location { file: "conda, as pixi selects it".into(), line: None }, |r| r.at.clone());
        for name in names {
            let conda = CondaRequirement { name: package.name.clone(), spec: format!("=={}", package.version), at: at.clone() };
            // Of two packages with the same content, the one of that name is the real one.
            if name.as_str() == package.name || !given.contains_key(&name) {
                given.insert(name, conda);
            }
        }
    }
    Ok(given.into_iter().collect())
}

/// What conda has to be told of the PyPI entries of the environment.
pub struct CondaConstraints {
    pub all: Vec<CondaRequirement>,
    /// Whether a package in `given` breaks one, so that pixi has to select again.
    pub broken: bool,
}

/// The limits of the PyPI entries of pixi.retread.toml on packages that conda brings along: pixi does not tell conda about these.
/// Of the versions in `add.preferred`, those that conda-forge has are asked for too.
pub fn conda_constraints(ws: &Workspace, env: &Environment, add: &Additions, given: &[Given], uv: &Tool, store: &Store) -> Result<CondaConstraints> {
    constraints_with(&ws.root, env, add, given, &World::new(uv, store))
}

fn constraints_with(root: &Path, env: &Environment, add: &Additions, given: &[Given], outside: &dyn Outside) -> Result<CondaConstraints> {
    let mut out = CondaConstraints { all: Vec::new(), broken: false };
    if env.pypi.is_empty() && add.pypi.is_empty() {
        return Ok(out);
    }
    let input = Input::new(root, env, add, &[], &[], outside)?;
    for t in input.top.iter().filter(|t| !t.limits.is_empty() && input.on_every_target(&t.marker)) {
        let Some((_, conda)) = given.iter().find(|(name, _)| *name == t.name) else { continue };
        // Two entries of the user that exclude each other are an error, which the solve reports.
        if env.conda.iter().chain(&add.conda).any(|r| r.name == conda.name) {
            continue;
        }
        let version = Version::from_str(conda.spec.trim_start_matches("=="));
        out.broken |= version.is_ok_and(|version| !Limits::from_specifiers(t.limits.iter().cloned().collect()).allow(&version));
        out.all.push(CondaRequirement { name: conda.name.clone(), spec: limits::to_conda(&t.limits), at: t.at.clone() });
    }
    for wanted in &add.preferred {
        let Some((_, conda)) = given.iter().find(|(name, _)| *name == wanted.name) else { continue };
        let Ok(version) = Version::from_str(&wanted.version) else { continue };
        let limited = env.conda.iter().chain(&add.conda).chain(&out.all).any(|r| r.name == conda.name);
        let refused = env.pypi.iter().chain(&add.pypi).filter(|r| r.name == wanted.name);
        if limited || refused.into_iter().any(|r| VersionSpecifiers::from_str(&r.specifier).is_ok_and(|limits| !limits.contains(&version))) {
            continue;
        }
        if Version::from_str(conda.spec.trim_start_matches("==")).is_ok_and(|selected| selected != version) {
            let release = outside.conda_releases(&[&(wanted.name.clone(), wanted.version.clone())])?.pop().flatten();
            let has = |target: &Target| release.as_ref().is_some_and(|r| r.same && r.builds.iter().any(|b| build_fits(b, target.subdir_name(), input.python)));
            if !input.targets.iter().all(has) {
                continue;
            }
            out.broken = true;
        }
        let at = Location { file: "an exported environment.yml".into(), line: None };
        out.all.push(CondaRequirement { name: conda.name.clone(), spec: format!("=={}", wanted.version), at });
    }
    Ok(out)
}

/// `held` are the versions of the last lock. They stay unless the input or a relaxation excludes them. Every run of uv starts
/// from these and never from an earlier run, so the result depends only on what is committed and on the indexes. `given` is
/// what `given_by_conda` found.
pub fn resolve(
    ws: &Workspace,
    env: &Environment,
    add: &Additions,
    held: &[LockedPackage],
    given: &[Given],
    uv: &Tool,
    store: &Store,
) -> Result<Resolution> {
    resolve_with(&ws.root, env, add, held, given, &World::new(uv, store))
}

fn resolve_with(
    root: &Path,
    env: &Environment,
    add: &Additions,
    held: &[LockedPackage],
    given: &[Given],
    outside: &dyn Outside,
) -> Result<Resolution> {
    if env.pypi.is_empty() && add.pypi.is_empty() {
        // Only conda packages: pixi needs nothing from uv.
        return Ok(Resolution::default());
    }
    let input = Input::new(root, env, add, held, given, outside)?;
    input.refuse_contradictions()?;
    Search {
        input: &input,
        outside,
        step: progress::step(format!("{}: prepares the solve", input.env.name)),
        pool: Pool::new(),
        stated_by: BTreeMap::new(),
        forced: input.contested.clone(),
        dropped: BTreeSet::new(),
        conflicts: Vec::new(),
        tried: Vec::new(),
        followed: BTreeSet::new(),
        index_asked: BTreeSet::new(),
        not_built: BTreeMap::new(),
        without_file: BTreeMap::new(),
        with_file: BTreeSet::new(),
        below: BTreeMap::new(),
        file_runs: 0,
        stated: BTreeMap::new(),
        corrections: 0,
        from_conda_forge: Vec::new(),
        untold: Vec::new(),
        unstated_rounds: 0,
        unbuilt: BTreeMap::new(),
        unbuildable: BTreeMap::new(),
        apart: BTreeMap::new(),
        moved: BTreeSet::new(),
        compared: BTreeSet::new(),
        unwanted: BTreeMap::new(),
        inherited: BTreeMap::new(),
        overwritten: BTreeMap::new(),
        solves: 0,
        runs: Cell::new(0),
        read: RefCell::default(),
        told: BTreeSet::new(),
    }
    .run()
}

fn bug(what: impl std::fmt::Display) -> Box<Problem> {
    Problem::new(Code::Internal, format!("{what:#}"), Vec::new(), None, "this is a bug in retread; report it".into())
}

fn any_version(specifier: &str) -> String {
    // pixi writes "any version" as `*`, PEP 508 as nothing.
    if specifier == "*" { String::new() } else { specifier.to_string() }
}

/// Extras have the same normal form as package names.
fn extras(raw: &[String]) -> BTreeSet<String> {
    raw.iter().map(|e| PackageName::new(e).to_string()).collect()
}

fn place(at: &Location) -> String {
    match at.line {
        Some(line) => format!("{} line {line}", at.file),
        None => at.file.clone(),
    }
}

/// A requirement that never loses: an entry of pixi.retread.toml that names a PyPI package, directly or through a conda package, or a
/// known fact.
struct Top {
    name: PackageName,
    /// The entry as written, for messages.
    written: String,
    limits: Vec<VersionSpecifier>,
    extras: BTreeSet<String>,
    marker: MarkerTree,
    source: Source,
    at: Location,
    conda: bool,
}

/// How many files of a clash are named.
const CLASH_EXAMPLES: usize = 3;

/// A release that is not used, because it overwrites files of another package.
struct Apart {
    /// The releases that can be used instead: only newer or only older ones.
    instead: String,
    /// The limits that insist on this release. One of them is dropped.
    limits: BTreeSet<Limit>,
    reason: String,
}

/// Two packages that install the same files with different content.
struct Clash {
    files: Vec<String>,
    /// Whether the first package has all code files that the second one has, and the other way round.
    first_has_all: bool,
    second_has_all: bool,
    /// Whether they provide the same top-level modules.
    same_modules: bool,
}

/// The environment in uv's terms.
struct Input<'a> {
    /// The workspace root, which every path source is relative to.
    root: &'a Path,
    env: &'a Environment,
    python: (u64, u64),
    targets: Vec<Target>,
    uv_environments: BTreeSet<String>,
    indexes: Vec<String>,
    top: Vec<Top>,
    /// The requirements behind the PyPI entries of `top`.
    own: Vec<Requirement>,
    /// Requirements detection added under other names. They can lose against other limits.
    added: Vec<Requirement>,
    /// Conda packages the environment has anyway.
    conda_names: BTreeSet<String>,
    decisions: Vec<Decision>,
    /// Indexes that only the `tool.uv.sources` of a dependency names.
    named: BTreeMap<PackageName, Named>,
    /// Packages for which a dependency names another index than the stated one. uv refuses two, so the stated one is forced.
    contested: BTreeSet<PackageName>,
    held: &'a [LockedPackage],
    not_installed: &'a [PackageName],
    compiled: &'a [Compiled],
    /// Imported modules that detection knows no package for.
    missing: Vec<&'a str>,
}

/// The marker that holds where one of these uv environments does.
fn any_of<'a>(environments: impl Iterator<Item = &'a String>) -> Option<MarkerTree> {
    environments.filter_map(|e| MarkerTree::from_str(e).ok()).reduce(|mut all, marker| {
        all.or(marker);
        all
    })
}

fn parse_marker(text: Option<&str>, at: &Location) -> Result<MarkerTree> {
    text.map_or(Ok(MarkerTree::TRUE), |text| {
        MarkerTree::from_str(text).map_err(|e| {
            let what = format!("`{text}` is not an environment marker");
            Problem::new(Code::ManifestInvalid, what, vec![e.to_string()], Some(at.clone()), "correct it".into())
        })
    })
}

fn parse_specifier(r: &Requirement) -> Result<Vec<VersionSpecifier>> {
    VersionSpecifiers::from_str(&any_version(&r.specifier)).map(|s| s.iter().cloned().collect()).map_err(|e| {
        Problem::new(
            Code::ManifestInvalid,
            format!("`{}` is not a version limit for `{}`", r.specifier, r.name),
            vec![e.to_string()],
            Some(r.at.clone()),
            "write it like `>=1.2,<2`".into(),
        )
        .about(&r.name)
    })
}

/// The Python minor release and the platforms of an environment.
fn targets(env: &Environment) -> Result<((u64, u64), Vec<Target>)> {
    let python = env.conda.iter().find(|r| r.name == "python").ok_or_else(|| {
        Problem::new(
            Code::PythonUnclear,
            "the environment does not state its Python version".into(),
            vec!["there is no `python` entry in its dependencies".into()],
            None,
            "add for example `python = \"3.12.*\"` to [dependencies]".into(),
        )
    })?;
    let minor = limits::python_minor(&python.spec).ok_or_else(|| {
        Problem::new(
            Code::PythonUnclear,
            format!("`python = \"{}\"` allows more than one Python release", python.spec),
            vec!["PyPI packages are selected for one minor release".into()],
            Some(python.at.clone()),
            "write one minor release, for example `python = \"3.12.*\"`".into(),
        )
    })?;
    let targets = env.platforms.iter().map(|p| Target::new(p, minor)).collect::<Result<_>>()?;
    Ok((minor, targets))
}

/// Removes the PyPI additions whose marker holds on no platform of the environment, together with their `Detected`
/// decisions, and the markers that hold on all of them.
pub fn settle_markers(env: &Environment, additions: &mut Additions) -> Result<()> {
    if additions.pypi.is_empty() {
        return Ok(());
    }
    let (_, targets) = targets(env)?;
    let (mut kept, mut removed): (Vec<Requirement>, Vec<Requirement>) = (Vec::new(), Vec::new());
    for mut r in std::mem::take(&mut additions.pypi) {
        let marker = parse_marker(r.marker.as_deref(), &r.at)?;
        let holds = targets.iter().filter(|t| marker.evaluate(&t.markers, &[])).count();
        if holds == targets.len() {
            r.marker = None;
            kept.push(r);
        } else if holds == 0 {
            removed.push(r);
        } else {
            kept.push(r);
        }
    }
    additions.decisions.retain(|d| match d {
        Decision::Detected { package, at, .. } => {
            let here = |list: &[Requirement]| list.iter().any(|r| r.name == *package && r.at == *at);
            let gone = removed.iter().any(|r| r.name == *package) && kept.iter().all(|r| r.name != *package);
            !gone && (here(&kept) || !here(&removed))
        }
        _ => true,
    });
    additions.pypi = kept;
    Ok(())
}

/// The top-level PyPI entries and the additions that may lose. Top level are the entries of pixi.retread.toml, in their order and
/// each with what an addition of the same name supplies, and then the known facts, which hold security minimums. `emit`
/// merges by the same rules.
fn merge(env: &Environment, add: &Additions, decisions: &mut Vec<Decision>) -> (Vec<Requirement>, Vec<Requirement>) {
    let clean = |r: &Requirement| Requirement { specifier: any_version(&r.specifier), ..r.clone() };
    let none = Source::Registry { index: None };
    // A folder without a project has nothing that uv could read. What it needs is in `add`.
    let mut own: Vec<Requirement> = env.pypi.iter().filter(|r| !add.code_only.contains(&r.name)).map(clean).collect();
    let (mut facts, mut added) = (Vec::new(), Vec::new());
    for r in add.pypi.iter().map(clean) {
        let mut same: Vec<&mut Requirement> = own.iter_mut().filter(|o| o.name == r.name).collect();
        if same.is_empty() {
            if r.at.file == FACTS { facts.push(r) } else { added.push(r) }
            continue;
        }
        if let Some(stated) = same.iter().find(|o| o.source != none) {
            if r.source != none && r.source != stated.source {
                decisions.push(Decision::Skipped {
                    subject: format!("added source of {}", r.name),
                    reason: format!("{} states another source", place(&stated.at)),
                    at: r.at.clone(),
                });
            }
            continue;
        }
        let unlimited = same.iter().all(|o| o.specifier.is_empty());
        let no_extras = same.iter().all(|o| o.extras.is_empty());
        for entry in &mut same {
            match r.source {
                // A security minimum stands beside the user's limit.
                Source::Registry { index: None } => {
                    let both = [entry.specifier.as_str(), r.specifier.as_str()];
                    entry.specifier = both.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(",");
                }
                // For "*" the addition may choose the version, a CUDA build for example.
                Source::Registry { .. } if unlimited => entry.specifier = r.specifier.clone(),
                Source::Registry { .. } => {}
                // The user's limit chose this source; the package may number itself differently.
                _ => entry.specifier.clear(),
            }
            entry.source = r.source.clone();
            if no_extras {
                entry.extras = r.extras.clone();
            }
        }
    }
    own.extend(facts);
    (own, added)
}

impl<'a> Input<'a> {
    fn new(
        root: &'a Path,
        env: &'a Environment,
        add: &'a Additions,
        held: &'a [LockedPackage],
        given: &[Given],
        outside: &dyn Outside,
    ) -> Result<Self> {
        let (minor, targets) = targets(env)?;

        let mut decisions = Vec::new();
        let (own, added) = merge(env, add, &mut decisions);
        let mut top = Vec::new();
        for r in &own {
            // Messages show an entry of pixi.retread.toml as the user wrote it.
            let stated = env.pypi.iter().find(|user| user.name == r.name && user.at == r.at).unwrap_or(r);
            top.push(Top {
                name: r.name.clone(),
                written: format!("{} {}", r.name, if stated.specifier.is_empty() { "*" } else { &stated.specifier }),
                limits: parse_specifier(r)?,
                extras: extras(&r.extras),
                marker: parse_marker(r.marker.as_deref(), &r.at)?,
                source: r.source.clone(),
                at: r.at.clone(),
                conda: false,
            });
        }
        for (name, r) in given.iter().cloned() {
            let Some(specifiers) = limits::from_conda(&r.spec) else {
                decisions.push(Decision::Skipped {
                    subject: format!("version limit of the conda package {}", r.name),
                    reason: format!("`{}` cannot be written as a PyPI version limit", r.spec),
                    at: r.at.clone(),
                });
                continue;
            };
            top.push(Top {
                name,
                written: format!("{} {}", r.name, r.spec),
                limits: specifiers.iter().cloned().collect(),
                extras: BTreeSet::new(),
                marker: MarkerTree::TRUE,
                source: Source::Registry { index: None },
                at: r.at.clone(),
                conda: true,
            });
        }

        for r in &added {
            parse_specifier(r)?;
            parse_marker(r.marker.as_deref(), &r.at)?;
        }
        let indexes: Vec<String> = env.extra_indexes.iter().chain(&add.extra_indexes).cloned().collect();
        let mut named = named_indexes(root, own.iter().chain(&added), outside)?;
        let mut contested = BTreeSet::new();
        named.retain(|name, theirs| {
            let entries: Vec<&Requirement> = own.iter().chain(&added).filter(|r| r.name == *name).collect();
            let mut stated = entries.iter().map(|r| &r.source).filter(|s| **s != Source::Registry { index: None }).peekable();
            if stated.peek().is_none() {
                // An index that the environment uses for every package needs no permission.
                return !indexes.iter().map(String::as_str).chain([lock::PYPI]).any(|index| same_index(index, &theirs.index));
            }
            let differs = |s: &Source| matches!(s, Source::Registry { index: Some(index) } if !same_index(index, &theirs.index));
            // Entries that differ by platform cannot become one override.
            if stated.any(differs) && entries.iter().all(|r| r.marker == entries[0].marker) {
                contested.insert(name.clone());
            }
            false
        });
        Ok(Self {
            root,
            env,
            python: minor,
            uv_environments: targets.iter().map(Target::uv_environment).collect(),
            targets,
            indexes,
            top,
            own,
            added,
            conda_names: env.conda.iter().chain(&add.conda).chain(given.iter().map(|(_, r)| r)).map(|r| r.name.clone()).collect(),
            decisions,
            named,
            contested,
            held,
            not_installed: &add.not_installed,
            compiled: &add.compiled,
            missing: add.decisions.iter().filter_map(|d| match d { Decision::Missing { module, .. } => Some(module.as_str()), _ => None }).collect(),
        })
    }

    fn top(&self, name: &PackageName) -> impl Iterator<Item = &Top> {
        self.top.iter().filter(move |t| t.name == *name)
    }

    fn from_conda(&self, name: &PackageName) -> bool {
        self.top(name).any(|t| t.conda)
    }

    fn on_every_target(&self, marker: &MarkerTree) -> bool {
        self.targets.iter().all(|t| marker.evaluate(&t.markers, &[]))
    }

    fn on_some_target(&self, marker: &MarkerTree) -> bool {
        self.targets.iter().any(|t| marker.evaluate(&t.markers, &[]))
    }

    fn refuse_contradictions(&self) -> Result<()> {
        for (i, a) in self.top.iter().enumerate() {
            for b in self.top[i + 1..].iter().filter(|b| b.name == a.name) {
                let mut both = a.marker.clone();
                both.and(b.marker.clone());
                if !self.on_some_target(&both) {
                    continue;
                }
                let plain = |t: &Top| matches!(t.source, Source::Registry { .. });
                let limits: Vec<_> = a.limits.iter().chain(&b.limits).cloned().collect();
                let sources = !a.conda && !b.conda && a.source != b.source;
                if sources || plain(a) && plain(b) && !limits::satisfiable(&limits) {
                    return Err(Problem::new(
                        Code::EntriesContradict,
                        format!("`{}` is required twice, and the two exclude each other", a.name),
                        [a, b].iter().map(|t| format!("{}: {}", place(&t.at), t.written)).collect(),
                        Some(a.at.clone()),
                        format!("change or remove {} or {}", place(&a.at), place(&b.at)),
                    )
                    .about(&a.name));
                }
            }
        }
        Ok(())
    }
}

fn conda_forge(channels: &[String]) -> bool {
    channels.iter().any(|c| c.trim_end_matches('/').rsplit('/').next() == Some("conda-forge"))
}

/// One requirement a package declares on another.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Declared {
    extras: BTreeSet<String>,
    /// None: applies on every platform of the environment.
    marker: Option<MarkerTree>,
    limits: Limits,
}

/// Requirements seen so far on each package: child -> parent -> (parent's version, requirements).
type Pool = BTreeMap<PackageName, BTreeMap<String, (String, Vec<Declared>)>>;

/// A limit that a package or detection sets, by the package it limits and its text. Several may ask for the same one, which
/// then stays or goes for all of them. The limits of pixi.retread.toml are never among these.
type Limit = (PackageName, String);

/// A declared requirement on an overridden package, checked against the version uv selected.
#[derive(Clone, Debug)]
struct Checked {
    child: PackageName,
    parent: String,
    parent_version: String,
    /// `parent` is not a package but the place where detection found the requirement.
    detected: bool,
    declared: Declared,
    using: String,
    honoured: bool,
}

type Reading = (PackageName, String, BTreeSet<String>, BTreeSet<PackageName>);

/// A release that is passed over because it has no file for a platform.
#[derive(Clone, Debug)]
struct Passed {
    version: String,
    reason: String,
    at: Location,
}

/// The releases passed over, the lowest one of each package last. uv has to select an older one.
type Below = BTreeMap<PackageName, Vec<Passed>>;

/// A solve that succeeded.
struct Answer {
    lock: Lock,
    overrides: Vec<Requirement>,
    /// Overrides that only pixi needs. It can neither replace the requirement of a single package nor ignore the index a
    /// dependency names. Its override cancels all limits, so it states the version uv selected.
    for_pixi: Vec<Requirement>,
    checked: Vec<Checked>,
    below: Below,
}

enum Solved {
    Lock(Lock),
    Conflict(Vec<String>),
    /// There are answers, but none with a file for every platform.
    Unfit(Box<Problem>),
}

/// The releases of an answer that have no file for a platform.
struct Unfit {
    problem: Box<Problem>,
    /// What to pass over. Empty when an older release is no way out.
    releases: Vec<(PackageName, Passed)>,
}

/// A limit that a release has and does not state on PyPI, and that the lock does not keep.
#[derive(Clone, Debug)]
struct Unstated {
    release: (PackageName, String),
    child: PackageName,
    limits: Limits,
    /// The platforms it is for, as a marker.
    platform: String,
    /// The conda-forge package that states it.
    stated_by: String,
    using: String,
}

/// The end of one `uv lock`, transport errors already retried.
struct Asked {
    stderr: String,
    lock: std::result::Result<String, (Failure, Vec<String>)>,
}

struct Search<'a> {
    input: &'a Input<'a>,
    outside: &'a dyn Outside,
    step: progress::Step,
    pool: Pool,
    /// Who asked for a limit in any release seen so far, with all that this release asks of the limited package.
    stated_by: BTreeMap<Limit, BTreeMap<String, Vec<Declared>>>,
    /// Packages that need an override although no limit on them is dropped.
    forced: BTreeSet<PackageName>,
    /// The limits that the next solve leaves out.
    dropped: BTreeSet<Limit>,
    /// Every set of limits for which uv found that they cannot all be kept.
    conflicts: Vec<BTreeSet<Limit>>,
    /// What was dropped in the solves without a usable answer, and why it was none.
    tried: Vec<(BTreeSet<Limit>, String)>,
    /// Packages of `Input::named` that the normal indexes do not have, so the index of the dependency is used.
    followed: BTreeSet<PackageName>,
    /// The packages and limits for which the normal indexes were asked.
    index_asked: BTreeSet<(PackageName, Vec<String>)>,
    /// Releases that conda provides: (name, version) -> conda name.
    not_built: BTreeMap<(PackageName, String), String>,
    /// Packages without any file, with those of `uv_environments` where that is so.
    without_file: BTreeMap<PackageName, BTreeSet<String>>,
    /// Packages that uv was asked about and that have a file everywhere.
    with_file: BTreeSet<PackageName>,
    below: Below,
    file_runs: u8,
    /// Releases for which uv read the requirements of a file for another platform, with those of the right file.
    stated: BTreeMap<(PackageName, String), Stated>,
    corrections: u8,
    /// Limits that only conda-forge states, and that uv was told.
    from_conda_forge: Vec<Unstated>,
    /// Those of the last lock that were not told, because it happened `MAX_UNSTATED` times.
    untold: Vec<Unstated>,
    unstated_rounds: u8,
    /// Releases with source only that were test-built, with the error of those that failed.
    unbuilt: BTreeMap<(PackageName, String), Option<String>>,
    /// Releases that do not build and that a limit asks for, with those limits. One of them is dropped, so that another release
    /// can be selected.
    unbuildable: BTreeMap<PackageName, (String, BTreeSet<Limit>)>,
    /// Releases that overwrite files of another selected package, and give way to another release of the same package.
    apart: BTreeMap<PackageName, Apart>,
    /// The packages for which that was tried.
    moved: BTreeSet<PackageName>,
    /// Pairs of packages with the same files that were looked at once.
    compared: BTreeSet<(PackageName, PackageName)>,
    /// Packages that no selected release may need, with the reason.
    unwanted: BTreeMap<PackageName, String>,
    /// Limits stated for a variant that is left out, on the variant that stays. The key is the one that stays, then the other one.
    inherited: BTreeMap<(PackageName, PackageName), Vec<String>>,
    /// Why a package in `without_file` is there, when it would overwrite another one.
    overwritten: BTreeMap<PackageName, String>,
    solves: u32,
    /// Every run of uv, also those that are no solve.
    runs: Cell<u32>,
    /// What `ask_uv` found out, by package, version, extras and the packages it was asked about.
    read: RefCell<BTreeMap<Reading, Vec<(PackageName, Declared)>>>,
    /// What the last run was told, for the progress lines.
    told: BTreeSet<String>,
}

impl Search<'_> {
    /// Drops as few limits as possible. A conflict of uv is a proof: as long as all limits it names stay, there is no solution.
    /// So every further solve drops the smallest set that has a limit of each conflict seen so far, and the first set that
    /// solves is the smallest one. Each conflict rules out many sets at once, so one run at a time is enough.
    fn run(mut self) -> Result<Resolution> {
        // A complete answer, kept while one that drops fewer limits is tried.
        let mut fallback: Option<Answer> = None;
        // The overrides that gave an answer.
        let mut solved: Vec<Overrides> = Vec::new();
        let mut explanation: Vec<String> = Vec::new();
        loop {
            if !self.choose() {
                // Without an empty conflict there is always a next set, and only the search for it was too long.
                let hopeless = self.conflicts.iter().any(BTreeSet::is_empty);
                return Err(if hopeless { self.no_solution(&explanation) } else { self.limit_reached(&explanation) });
            }
            let overrides = self.overrides();
            match self.solve(&overrides)? {
                Solved::Unfit(problem) => {
                    self.tried.push((self.dropped.clone(), problem.what.clone()));
                    return match fallback.take() {
                        Some(answer) => self.finish(answer),
                        None => Err(problem),
                    };
                }
                Solved::Conflict(text) => {
                    if self.follow_named_indexes(&text)? || self.drop_without_file(&text)? || self.leave_unbuildable(&text) {
                        // uv has other releases to choose from now, so the earlier conflicts prove nothing.
                        self.conflicts.clear();
                        self.tried.clear();
                        self.solves -= 1;
                        continue;
                    }
                    self.tried.push((self.dropped.clone(), "no solution".into()));
                    if self.solves >= MAX_SOLVES {
                        return Err(self.limit_reached(&text));
                    }
                    self.conflicts.push(self.conflict(&text));
                    explanation = text;
                }
                Solved::Lock(lock) => {
                    let (misread, silent) = self.misread(&lock)?;
                    let corrected = if misread.is_empty() {
                        self.add_unstated(&lock, &silent)?
                    } else {
                        self.correct(misread)?;
                        true
                    };
                    if corrected {
                        // What was concluded from the wrong requirements proves nothing.
                        self.conflicts.clear();
                        self.tried.clear();
                        solved.clear();
                        fallback = None;
                        self.solves -= 1;
                        continue;
                    }
                    if self.leave_unbuilt(&lock)? || self.settle_clashes(&lock, &overrides)? {
                        self.conflicts.clear();
                        self.tried.clear();
                        solved.clear();
                        fallback = None;
                        self.solves -= 1;
                        continue;
                    }
                    if self.keep_apart(&lock)? {
                        // This only rules out a release more, so the conflicts seen so far still hold.
                        self.tried.clear();
                        solved.clear();
                        fallback = None;
                        self.solves -= 1;
                        continue;
                    }
                    let checked = self.check(&lock)?;
                    self.know(&checked);
                    let for_pixi = self.for_pixi(&lock);
                    // Limits that are known only now can be kept, or need another choice.
                    if !self.choose() {
                        return Err(self.limit_reached(&[]));
                    }
                    let tighter = self.overrides();
                    let avoidable: Vec<Checked> =
                        checked.iter().filter(|c| self.avoidable(c, &overrides)).cloned().collect();
                    let complete = !avoidable.iter().any(|c| lost_extras(c, &overrides));
                    let answer =
                        Answer { lock, overrides: overrides.everywhere.clone(), for_pixi, checked, below: self.below.clone() };
                    solved.push(overrides);
                    if avoidable.is_empty() || solved.contains(&tighter) {
                        return self.finish(answer);
                    }
                    if self.solves >= MAX_SOLVES {
                        return Err(self.still_avoidable(&avoidable));
                    }
                    fallback = complete.then_some(answer);
                }
            }
        }
    }

    // --- releases that have to be built ---

    /// Test-builds the releases that have only source. One that does not build is left out, unless pixi.retread.toml names it or conda
    /// brings a package of its name, which can hold the library that this build lacks. Returns whether one was left out.
    fn leave_unbuilt(&mut self, lock: &Lock) -> Result<bool> {
        let mut releases: BTreeSet<(PackageName, String)> = BTreeSet::new();
        for target in &self.input.targets {
            for index in lock.active(&target.markers).map_err(bug)?.into_keys().filter(|index| !lock.is_root(*index)) {
                let package = &lock.packages[index];
                let from_pypi = package.has_sdist && package.source.registry.as_deref() == Some(lock::PYPI);
                let Some(version) = package.version.clone().filter(|_| from_pypi) else { continue };
                let has_file = target.fit(package.wheels.iter().filter_map(|w| w.filename())) == Fit::Yes;
                let elsewhere = self.provided(package).is_some() || self.input.from_conda(&package.name);
                // This machine cannot build for another platform.
                if has_file || elsewhere || !target.is_this_machine() {
                    continue;
                }
                releases.insert((package.name.clone(), version));
            }
        }
        let new: Vec<&(PackageName, String)> = releases.iter().filter(|release| !self.unbuilt.contains_key(*release)).collect();
        let errors = self.outside.build_errors(&new, self.input.python)?;
        let mut left_out = false;
        for (release, error) in new.into_iter().zip(errors) {
            let failed = error.is_some();
            self.unbuilt.insert(release.clone(), error);
            let name = &release.0;
            let wanted = self.input.top(name).next().is_some() || self.input.conda_names.contains(name.as_str());
            // Conda can have it built.
            if !failed || wanted || self.conda_package(name, &release.1)?.is_some() {
                continue;
            }
            left_out = true;
            let selects = |text: &String| text.contains("==") || text.contains('<');
            let limits: BTreeSet<Limit> = self.known(name).into_iter().map(|(_, d)| d.limits.text).filter(selects).map(|text| (name.clone(), text)).collect();
            // A limit is worth less than the package. Only one try: the release that comes instead has to build.
            if self.unbuildable.remove(name).is_none() && !limits.is_empty() {
                self.unbuildable.insert(name.clone(), (release.1.clone(), limits));
                continue;
            }
            self.without_file.insert(name.clone(), self.input.uv_environments.clone());
        }
        Ok(left_out)
    }

    /// Leaves out the packages of `unbuildable` that a conflict names: there is no release instead of the one that does not build.
    fn leave_unbuildable(&mut self, text: &[String]) -> bool {
        let names = |name: &PackageName| text.iter().any(|line| line.split(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c))).any(|word| word == name.as_str()));
        let named: Vec<PackageName> = self.unbuildable.keys().filter(|name| names(name)).cloned().collect();
        for name in &named {
            self.unbuildable.remove(name);
            self.without_file.insert(name.clone(), self.input.uv_environments.clone());
        }
        !named.is_empty()
    }

    // --- files ---

    /// The wheels that are installed on a target, with the number of their package.
    fn wheels_for<'l>(&self, lock: &'l Lock, target: &Target) -> Result<Vec<(usize, &'l lock::Wheel)>> {
        let mut wheels = Vec::new();
        for index in lock.active(&target.markers).map_err(bug)?.into_keys().filter(|index| !lock.is_root(*index)) {
            let package = &lock.packages[index];
            if self.provided(package).is_some() || self.input.from_conda(&package.name) {
                continue;
            }
            let fits = |wheel: &&lock::Wheel| wheel.filename().is_some_and(|name| target.fit([name]) == Fit::Yes);
            wheels.extend(package.wheels.iter().find(fits).map(|wheel| (index, wheel)));
        }
        Ok(wheels)
    }

    /// The missing modules whose files a selected wheel has on every target. Its name need not say so: orbax-checkpoint has `orbax`.
    fn modules(&self, lock: &Lock) -> Result<BTreeSet<String>> {
        let mut found: BTreeSet<String> = self.input.missing.iter().map(ToString::to_string).collect();
        for target in self.input.targets.iter().filter(|_| !self.input.missing.is_empty()) {
            let wheels: Vec<&lock::Wheel> = self.wheels_for(lock, target)?.into_iter().map(|(_, wheel)| wheel).collect();
            let lists = self.outside.wheel_files(&wheels)?;
            let has = |module: &String| {
                let path = module.replace('.', "/");
                let inside = |file: &str| file.strip_prefix(&path).is_some_and(|rest| rest.starts_with('/') || rest == ".py" || rest.starts_with('.') && rest.ends_with(".so"));
                lists.iter().flatten().flatten().any(|(file, _)| inside(file))
            };
            found.retain(has);
        }
        Ok(found)
    }

    /// The pairs of packages that install the same code file with different content, and what could not be compared. No solver
    /// knows them: their names differ.
    fn clashes(&self, lock: &Lock) -> Result<(BTreeMap<(usize, usize), Clash>, BTreeSet<Decision>)> {
        let (mut clashes, mut unknown) = (BTreeMap::new(), BTreeSet::new());
        for target in &self.input.targets {
            let wheels = self.wheels_for(lock, target)?;
            let lists = self.outside.wheel_files(&wheels.iter().map(|(_, wheel)| *wheel).collect::<Vec<_>>())?;
            let name = |index: &usize| lock.packages[*index].name.as_str();
            let without: Vec<&str> = wheels.iter().zip(&lists).filter(|(_, list)| list.is_none()).map(|((index, _), _)| name(index)).collect();
            if !without.is_empty() {
                unknown.insert(Decision::Skipped {
                    subject: "comparison of installed files".into(),
                    reason: format!("the index does not serve the list of files of {}", without.join(", ")),
                    at: Location { file: target.name.clone(), line: None },
                });
            }
            let mut first: BTreeMap<&str, (usize, u32)> = BTreeMap::new();
            let mut pairs: BTreeMap<(usize, usize), Vec<String>> = BTreeMap::new();
            for ((index, _), list) in wheels.iter().zip(&lists) {
                for (path, sum) in list.iter().flatten() {
                    let (owner, content) = *first.entry(path).or_insert((*index, *sum));
                    if content != *sum && owner != *index {
                        pairs.entry((owner, *index)).or_default().push(path.clone());
                    }
                }
            }
            let code = |index: usize| {
                let list = wheels.iter().zip(&lists).find(|((i, _), _)| *i == index).and_then(|(_, list)| list.as_ref());
                // Bundled libraries have a folder of their own for each package.
                let own = |path: &&str| !path.split('/').next().is_some_and(|top| top.ends_with(".libs"));
                list.into_iter().flatten().map(|(path, _)| path.as_str()).filter(own).collect::<BTreeSet<&str>>()
            };
            for ((a, b), files) in pairs {
                let (of_a, of_b) = (code(a), code(b));
                let modules = |code: &BTreeSet<&str>| code.iter().filter_map(|path| path.split('/').next()).map(str::to_owned).collect::<BTreeSet<String>>();
                let same_modules = modules(&of_a) == modules(&of_b);
                let clash = Clash { files, first_has_all: of_b.is_subset(&of_a), second_has_all: of_a.is_subset(&of_b), same_modules };
                clashes.entry((a, b)).or_insert(clash);
            }
        }
        Ok((clashes, unknown))
    }

    /// Settles packages that overwrite each other, as far as pixi.retread.toml leaves a choice. Two variants of one release: the one
    /// that pixi.retread.toml names stays, else the one that has all code of the other. Different releases: older releases of what asks for one of them are tried,
    /// without giving up any limit. Returns whether something changed; what stays is a warning.
    fn settle_clashes(&mut self, lock: &Lock, overrides: &Overrides) -> Result<bool> {
        let (clashes, _) = self.clashes(lock)?;
        for ((a, b), clash) in clashes {
            let (a, b) = (&lock.packages[a], &lock.packages[b]);
            if !self.compared.insert((a.name.clone(), b.name.clone())) {
                continue;
            }
            let free = |p: &Package| self.input.top(&p.name).next().is_none() && !self.input.conda_names.contains(p.name.as_str());
            let (free_a, free_b) = (free(a), free(b));
            if a.version == b.version {
                let (loser, why) = match (free_a, free_b) {
                    (false, true) => ((b, a), "pixi.retread.toml names it"),
                    (true, false) => ((a, b), "pixi.retread.toml names it"),
                    (true, true) if clash.first_has_all => ((b, a), "it has all code of the other one"),
                    (true, true) if clash.second_has_all => ((a, b), "it has all code of the other one"),
                    _ => continue,
                };
                let reason = format!("it and {} are variants of one release with the same files, and {} stays because {why}", loser.1.name, loser.1.name);
                self.overwritten.insert(loser.0.name.clone(), reason);
                self.without_file.insert(loser.0.name.clone(), self.input.uv_environments.clone());
                return Ok(true);
            }
            for (loser, winner, free) in [(b, a, free_b), (a, b, free_a)] {
                if !free {
                    continue;
                }
                let reason = format!("it overwrites files of {}, so releases that do not need it are used", winner.label());
                self.unwanted.insert(loser.name.clone(), reason);
                let solves = self.solves;
                let fits = match self.answer(overrides)? {
                    Solved::Lock(lock) => self.unfit(&lock)?.is_none(),
                    _ => false,
                };
                self.solves = solves;
                if fits {
                    return Ok(true);
                }
                self.unwanted.remove(&loser.name);
            }
            // The plain name is the complete variant, so that one stays if there is a choice.
            let (short, long) = if a.name.as_str().len() < b.name.as_str().len() { (a, b) } else { (b, a) };
            let variants = clash.same_modules && long.name.as_str().strip_prefix(short.name.as_str()).is_some_and(|rest| rest.starts_with('-'));
            let is_free = |p: &Package| if p.name == a.name { free_a } else { free_b };
            for (loser, winner) in [(long, short), (short, long)] {
                let needed = self.known(&loser.name).iter().any(|(parent, _)| parent.split(' ').next() == Some(winner.name.as_str()));
                if variants && !needed && is_free(loser) && self.replace_variant(&loser.name, &winner.name)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// The last resort for packages of different releases that overwrite each other: one of them does not work then, whatever the
    /// limits say. So a newer release of the older one is taken, else an older one of the newer. The limits that insist on the
    /// present release are a conflict like those that uv finds. Returns whether that solves it.
    fn keep_apart(&mut self, lock: &Lock) -> Result<bool> {
        let (clashes, _) = self.clashes(lock)?;
        for (a, b) in clashes.into_keys() {
            let mut pair = [&lock.packages[a], &lock.packages[b]];
            pair.sort_by_key(|p| p.version.as_deref().and_then(|version| Version::from_str(version).ok()));
            if pair[0].version == pair[1].version {
                continue;
            }
            for (package, other, direction) in [(pair[0], pair[1], ">"), (pair[1], pair[0], "<")] {
                let name = &package.name;
                let free = self.input.top(name).next().is_none() && !self.input.conda_names.contains(name.as_str());
                let Some(version) = package.version.clone().filter(|_| free) else { continue };
                if !self.moved.insert(name.clone()) {
                    continue;
                }
                let selects = |text: &String| text.contains("==") || text.contains('<');
                let limits: BTreeSet<Limit> = self.known(name).into_iter().map(|(_, d)| d.limits.text).filter(selects).map(|text| (name.clone(), text)).collect();
                let before = self.dropped.clone();
                self.dropped.extend(limits.iter().cloned());
                self.apart.insert(name.clone(), Apart { instead: format!("{direction}{version}"), limits, reason: format!("{} overwrites files of {}", package.label(), other.label()) });
                let (overrides, solves) = (self.overrides(), self.solves);
                let fits = match self.answer(&overrides)? {
                    Solved::Lock(lock) => {
                        let both = |p: &Package| p.name == *name || p.name == other.name;
                        self.unfit(&lock)?.is_none() && !self.clashes(&lock)?.0.into_keys().any(|(a, b)| both(&lock.packages[a]) && both(&lock.packages[b]))
                    }
                    _ => false,
                };
                self.solves = solves;
                self.dropped = before;
                if fits {
                    return Ok(true);
                }
                self.apart.remove(name);
            }
        }
        Ok(false)
    }

    /// Whether the selected release of `name` asks for `other`, by its own metadata: the lock does not have what is left out.
    fn needs(&self, lock: &Lock, name: &PackageName, other: &PackageName) -> Result<bool> {
        let wheels: Vec<&lock::Wheel> = lock.packages.iter().filter(|p| p.name == *name).filter_map(|p| p.wheels.first()).collect();
        let texts = self.outside.wheel_metadata(&wheels)?;
        let asked = texts.iter().flatten().filter_map(|text| requires_dist(text, None)).flatten();
        Ok(asked.into_iter().any(|(asked, ..)| asked == *other))
    }

    /// Leaves out a variant of a package, and holds the one that stays to the limits stated for it. Exact versions go when no release
    /// has them, because variants are not always released together. False, and nothing changed, when that has no solution.
    fn replace_variant(&mut self, loser: &PackageName, winner: &PackageName) -> Result<bool> {
        let texts: BTreeSet<String> = self.known(loser).into_iter().map(|(_, d)| d.limits.text).collect();
        let texts: Vec<String> = texts.into_iter().filter(|text| !text.is_empty() && !self.dropped.contains(&(loser.clone(), text.clone()))).collect();
        let exact = |text: &&String| text.starts_with("==") && !text.contains('*');
        let ranges: Vec<String> = texts.iter().filter(|text| !exact(text)).cloned().collect();
        let mut tries = vec![texts.clone()];
        if ranges.len() < texts.len() {
            tries.push(ranges);
        }
        let key = (winner.clone(), loser.clone());
        self.without_file.insert(loser.clone(), self.input.uv_environments.clone());
        for limits in tries {
            self.inherited.insert(key.clone(), limits.clone());
            let (overrides, solves) = (self.overrides(), self.solves);
            let fits = match self.answer(&overrides)? {
                Solved::Lock(lock) => self.unfit(&lock)?.is_none() && !self.needs(&lock, winner, loser)?,
                _ => false,
            };
            self.solves = solves;
            if fits {
                let gone: Vec<&str> = texts.iter().filter(|text| !limits.contains(text)).map(String::as_str).collect();
                let kept = if limits.is_empty() { String::new() } else { format!(", within the limits of both: {}", limits.join(", ")) };
                let lost = if gone.is_empty() { String::new() } else { format!("; {winner} has no release that fits {}", gone.join(" and ")) };
                self.overwritten.insert(loser.clone(), format!("it and {winner} are variants with the same files, so {winner} stands in for it{kept}{lost}"));
                return Ok(true);
            }
        }
        self.inherited.remove(&key);
        self.without_file.remove(loser);
        Ok(false)
    }

    // --- requirements of the right file ---

    /// uv reads the requirements of one file per release, whatever its platform, and takes them for all. This compares them
    /// with the file that is installed: a release is misread when the lock does not hold what that file asks for. A file
    /// whose index does not publish its metadata is not compared; pixi reads it later.
    /// Also returns the releases whose file states no requirements at all, with the numbers of the targets.
    fn misread(&self, lock: &Lock) -> Result<(BTreeMap<(PackageName, String), Stated>, Silent)> {
        let mut files = Vec::new();
        let mut graphs = Vec::new();
        for (number, target) in self.input.targets.iter().enumerate() {
            let active = lock.active(&target.markers).map_err(bug)?;
            for &index in active.keys().filter(|index| !lock.is_root(**index)) {
                let package = &lock.packages[index];
                let Some(version) = package.version.clone().filter(|_| package.source.registry.is_some()) else { continue };
                let key = (package.name.clone(), version);
                let elsewhere = self.provided(package).is_some() || self.input.from_conda(&package.name);
                if elsewhere || self.stated.contains_key(&key) {
                    continue;
                }
                let fits = |wheel: &&lock::Wheel| wheel.filename().is_some_and(|name| target.fit([name]) == Fit::Yes);
                let wheel = package.wheels.iter().find(fits);
                // A file for every platform is the only one.
                if let Some(wheel) = wheel.filter(|w| w.filename().is_some_and(|name| !name.ends_with("-any.whl"))) {
                    files.push((number, index, key, wheel));
                }
            }
            graphs.push(active);
        }
        let wheels: Vec<&lock::Wheel> = files.iter().map(|(_, _, _, wheel)| *wheel).collect();
        let texts = self.outside.wheel_metadata(&wheels)?;
        let read: Vec<_> = files.iter().zip(&texts).filter_map(|(file, text)| Some((file, text.as_deref()?))).collect();
        let mut out = BTreeMap::new();
        let mut silent = Silent::new();
        for ((number, index, key, _), text) in &read {
            if field(text, "Requires-Dist").next().is_none() {
                silent.entry(key.clone()).or_default().push(*number);
                continue;
            }
            let (target, active) = (&self.input.targets[*number], &graphs[*number]);
            let wanted: Vec<ExtraName> = active[index].extras.iter().filter_map(|e| ExtraName::from_str(e).ok()).collect();
            let kept = |(name, _, marker, limits): &Dist| {
                if *name == key.0
                    || !marker.evaluate(&target.markers, &wanted)
                    || self.without_file.contains_key(name)
                    || self.is_replaced(key.0.as_str(), name)
                {
                    return true;
                }
                let selected = active.keys().map(|i| &lock.packages[*i]).find(|p| p.name == *name);
                let allowed = |version: &String| Version::from_str(version).is_ok_and(|version| limits.allow(&version));
                selected.is_some_and(|p| p.version.as_ref().is_none_or(allowed))
            };
            if out.contains_key(key) || requires_dist(text, None).is_none_or(|list| list.iter().all(kept)) {
                continue;
            }
            let same = read.iter().filter(|((_, _, other, _), _)| other == key);
            let texts: Vec<(String, &str)> =
                same.map(|((number, ..), text)| (self.input.targets[*number].uv_environment(), *text)).collect();
            out.insert(key.clone(), stated(&texts));
        }
        Ok((out, silent))
    }

    /// Some releases with compiled code need a version of another package and say so only when they are loaded: pyarrow 26 has
    /// no requirements on PyPI and refuses numpy 1. conda-forge states these limits. This tells them to uv, as requirements of
    /// the release, where the lock does not keep them. It adds no packages. Returns whether uv has to solve again.
    fn add_unstated(&mut self, lock: &Lock, silent: &Silent) -> Result<bool> {
        self.untold.clear();
        if !conda_forge(&self.input.env.channels) {
            return Ok(false);
        }
        let asked: Vec<&(PackageName, String)> = silent.keys().collect();
        let mut found = Vec::new();
        for (release, conda) in asked.iter().zip(self.outside.conda_releases(&asked)?) {
            let Some(conda) = conda else { continue };
            for &number in &silent[*release] {
                let target = &self.input.targets[number];
                let active = lock.active(&target.markers).map_err(bug)?;
                for package in active.keys().map(|i| &lock.packages[*i]).filter(|p| p.name != release.0) {
                    let Some(using) = package.version.as_ref() else { continue };
                    let Some(limits) = conda_limits(&conda, target.subdir_name(), self.input.python, &package.name) else { continue };
                    if Version::from_str(using).is_ok_and(|version| !limits.allow(&version)) {
                        found.push(Unstated {
                            release: (*release).clone(),
                            child: package.name.clone(),
                            limits,
                            platform: target.uv_environment(),
                            stated_by: conda.name.clone(),
                            using: using.clone(),
                        });
                    }
                }
            }
        }
        if found.is_empty() {
            return Ok(false);
        }
        if self.unstated_rounds == MAX_UNSTATED {
            self.untold = found;
            return Ok(false);
        }
        self.unstated_rounds += 1;
        for limit in &found {
            let stated = self.stated.entry(limit.release.clone()).or_insert_with(|| Stated { requires: Vec::new(), extras: BTreeSet::new() });
            stated.requires.push(format!("{}{} ; {}", limit.child, limit.limits.text, limit.platform));
        }
        self.from_conda_forge.extend(found);
        Ok(true)
    }

    fn correct(&mut self, misread: BTreeMap<(PackageName, String), Stated>) -> Result<()> {
        self.corrections += 1;
        if self.corrections > MAX_CORRECTIONS {
            let list: Vec<String> = misread.keys().map(|(name, version)| format!("{name} {version}")).collect();
            return Err(Problem::new(
                Code::RequirementsUnreadable,
                format!("after {MAX_CORRECTIONS} corrections uv still reads requirements of files for other platforms"),
                list,
                None,
                "state versions of these packages in pixi.retread.toml".into(),
            ));
        }
        // The log of uv holds what it read.
        for (name, _) in misread.keys() {
            for parents in self.pool.values_mut() {
                parents.remove(name.as_str());
            }
            for parents in self.stated_by.values_mut() {
                parents.remove(name.as_str());
            }
        }
        self.stated.extend(misread);
        Ok(())
    }

    // --- one solve ---

    /// One solve, and further runs as long as its answer has releases without a file for a platform.
    fn solve(&mut self, overrides: &Overrides) -> Result<Solved> {
        self.solves += 1;
        // The end if no other release is found: an answer that could be better, or why the first one is none.
        let mut otherwise: Option<(std::result::Result<Lock, Box<Problem>>, Below)> = None;
        loop {
            let (releases, printed) = match self.answer(overrides)? {
                Solved::Lock(lock) => match self.unfit(&lock)? {
                    Some(unfit) => {
                        otherwise.get_or_insert_with(|| (Err(unfit.problem), self.below.clone()));
                        (unfit.releases, Vec::new())
                    }
                    None => {
                        let prereleases = self.prereleases_to_build(&lock)?;
                        if prereleases.is_empty() {
                            return Ok(Solved::Lock(lock));
                        }
                        if !matches!(otherwise, Some((Ok(_), _))) {
                            otherwise = Some((Ok(lock), self.below.clone()));
                        }
                        (prereleases, Vec::new())
                    }
                },
                Solved::Conflict(text) if otherwise.is_none() => return Ok(Solved::Conflict(text)),
                Solved::Conflict(text) => (Vec::new(), text),
                unfit @ Solved::Unfit(_) => return Ok(unfit),
            };
            if !releases.is_empty() && self.file_runs < MAX_FILE_RUNS {
                self.file_runs += 1;
                for (name, passed) in releases {
                    self.below.entry(name).or_default().push(passed);
                }
                continue;
            }
            let (answer, below) = otherwise.ok_or_else(|| bug("a conflict after no answer"))?;
            let tried = std::mem::replace(&mut self.below, below);
            return Ok(match answer {
                Ok(lock) => Solved::Lock(lock),
                Err(mut problem) => {
                    if !tried.is_empty() {
                        problem.why.push(format!("older releases were tried: {}", below_texts(&tried).join(", ")));
                    }
                    problem.output = printed;
                    Solved::Unfit(problem)
                }
            });
        }
    }

    /// One run of uv, again after every failed build that conda-forge can replace.
    fn answer(&mut self, overrides: &Overrides) -> Result<Solved> {
        loop {
            let telling = self.telling(overrides);
            let news: Vec<&str> = telling.difference(&self.told).map(String::as_str).collect();
            let news = match (self.runs.get(), news.is_empty()) {
                (0, _) => "nothing relaxed".to_string(),
                (_, true) => "with fewer changes".to_string(),
                (_, false) => news.join("; "),
            };
            let asked = self.ask(&self.project(overrides.clone()), &news)?;
            self.told = telling;
            self.learn(&asked.stderr);
            let (failure, text) = match asked.lock {
                Ok(lock) => return Lock::parse(&lock, project::NAME).map(Solved::Lock).map_err(bug),
                Err(failed) => failed,
            };
            match failure {
                Failure::Conflict => return Ok(Solved::Conflict(text)),
                Failure::Build { name, version } => self.take_from_conda(name, version, text)?,
                Failure::Transport | Failure::Other => {
                    return Err(Problem::new(
                        Code::UvFailed,
                        "uv could not resolve the environment".into(),
                        Vec::new(),
                        None,
                        "correct what uv reports, then run again".into(),
                    )
                    .printed(text));
                }
            }
        }
    }

    /// All that differs from a strict solve, for the progress lines.
    fn telling(&self, overrides: &Overrides) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = below_texts(&self.below).into_iter().collect();
        out.extend(self.not_built.keys().map(|(name, version)| format!("{name} {version} from conda")));
        let told = |release: &(PackageName, String)| self.from_conda_forge.iter().find(|limit| limit.release == *release);
        out.extend(self.stated.keys().map(|release| match told(release) {
            Some(limit) => format!("{} {} needs {}{}, says conda-forge", release.0, release.1, limit.child, limit.limits.text),
            None => format!("{} {} read from the file of this platform", release.0, release.1),
        }));
        out.extend(self.dropped_texts());
        let index = |name: &PackageName| self.input.named.get(name).map_or("", |named| named.index.as_str());
        out.extend(self.followed.iter().map(|name| format!("{name} from {}", index(name))));
        out.extend(self.without_file.keys().map(|name| format!("{name} left out where it has no file")));
        let transitive = overrides
            .everywhere
            .iter()
            .filter(|r| self.input.top(&r.name).next().is_none() && !self.without_file.contains_key(&r.name));
        out.extend(transitive.map(|r| match r.specifier.as_str() {
            "" => format!("any version of {}", r.name),
            limits => format!("{}{limits}", r.name),
        }));
        out
    }

    /// The limits that are left out, with who asks for them.
    fn dropped_texts(&self) -> Vec<String> {
        self.dropped
            .iter()
            .map(|(name, text)| {
                let known = self.known(name).into_iter().filter(|(_, d)| d.limits.text == *text);
                let earlier = self.stated_by.get(&(name.clone(), text.clone())).into_iter().flat_map(|parents| parents.keys());
                let parents: BTreeSet<String> = known.map(|(parent, _)| parent).chain(earlier.cloned()).collect();
                let parents: Vec<_> = parents.into_iter().collect();
                format!("limit dropped: {name}{text} asked by {}", parents.join(", "))
            })
            .collect()
    }

    fn project(&self, overrides: Overrides) -> Project<'_> {
        let added = self.input.added.iter().cloned().map(|mut r| {
            if self.dropped.contains(&(r.name.clone(), self.added(&r).limits.text)) {
                r.specifier.clear();
            }
            r
        });
        Project {
            dependencies: self.input.own.iter().cloned().chain(added).collect(),
            constraints: self.conda_limits().chain(self.own_constraints()).collect(),
            overrides,
            held: self.input.held,
            ..self.empty_project()
        }
    }

    /// The constraints that only this search made up.
    fn own_constraints(&self) -> Vec<Requirement> {
        // The last one is the lowest.
        let below = self.below.iter().filter_map(|(name, list)| Some((name, list.last()?)));
        let below = below.map(|(name, passed)| limit(name, less_than(&passed.version), &passed.at));
        let nowhere = Location { file: String::new(), line: None };
        let unwanted = self.unwanted.keys().map(|name| limit(name, "<0".into(), &nowhere));
        let unbuildable = self.unbuildable.iter().map(|(name, (version, _))| limit(name, format!("!={version}"), &nowhere));
        let inherited = self.inherited.iter().flat_map(|((name, _), texts)| texts.iter().map(|text| limit(name, text.clone(), &nowhere)));
        let apart = self.apart.iter().map(|(name, apart)| limit(name, apart.instead.clone(), &nowhere));
        below.chain(unwanted).chain(unbuildable).chain(inherited).chain(apart).collect()
    }

    /// The limits of the top-level conda packages, which hold for their PyPI names too.
    fn conda_limits(&self) -> impl Iterator<Item = Requirement> {
        let conda = self.input.top.iter().filter(|t| t.conda && !t.limits.is_empty());
        conda.map(|t| limit(&t.name, limits::text_of(&t.limits), &t.at))
    }

    fn empty_project(&self) -> Project<'_> {
        Project {
            root: self.input.root,
            python: self.input.python,
            environments: &self.input.uv_environments,
            indexes: &self.input.indexes,
            dependencies: Vec::new(),
            constraints: Vec::new(),
            overrides: Overrides::default(),
            removed: Vec::new(),
            not_built: self.not_built.keys().cloned().collect(),
            compiled: self.input.compiled,
            stated: self.stated.clone(),
            sources_ignored: self.input.named.keys().filter(|name| self.ignored(name)).cloned().collect(),
            held: &[],
        }
    }

    /// Whether a dependency names an index for this package that is not used.
    fn ignored(&self, name: &PackageName) -> bool {
        self.input.named.contains_key(name) && !self.followed.contains(name)
    }

    /// Runs uv, again after transport errors. `news` says in the progress line what this run is for.
    fn ask(&self, project: &Project, news: &str) -> Result<Asked> {
        let text = project.render().map_err(bug)?;
        let held = project.held_lock().map_err(bug)?;
        let mut attempt = 0;
        loop {
            let start = Instant::now();
            self.step.next(format!("{}: uv run {} ({news})", self.input.env.name, self.runs.get() + 1));
            let run = self.outside.lock(&text, held.as_deref(), self.input.python, &self.step)?;
            self.runs.set(self.runs.get() + 1);
            self.step.next(format!("{}: checks the answer of uv run {}", self.input.env.name, self.runs.get()));
            let line = |result: &str| {
                let seconds = start.elapsed().as_secs_f64();
                format!("{} uv run {} ({news}) {seconds:.1}s: {result}", self.input.env.name, self.runs.get())
            };
            if let Some(lock) = run.lock {
                progress::say(&line("solved"));
                return Ok(Asked { stderr: run.stderr, lock: Ok(lock) });
            }
            let explanation = messages::explanation(&run.stderr);
            let failure = messages::classify(&explanation);
            let mut lines = line(&match &failure {
                Failure::Conflict => "no solution".to_string(),
                Failure::Build { name, version } => format!("could not build {name} {version}"),
                Failure::Transport => "an index or repository did not answer".to_string(),
                Failure::Other => "failed".to_string(),
            });
            for text in &explanation {
                lines.push_str(&format!("\n             {text}"));
            }
            // In one piece, because environments run at the same time.
            progress::say(&lines);
            if failure == Failure::Transport {
                if attempt == RETRIES {
                    return Err(Problem::new(
                        Code::IndexUnreachable,
                        "an index or repository did not answer".into(),
                        Vec::new(),
                        None,
                        "check the network and the index that uv names, then run again".into(),
                    )
                    .printed(explanation));
                }
                attempt += 1;
                self.outside.wait(attempt);
                continue;
            }
            return Ok(Asked { stderr: run.stderr, lock: Err((failure, explanation)) });
        }
    }

    /// uv could not build a source release. If conda-forge has exactly that version, uv need not build it.
    fn take_from_conda(
        &mut self,
        name: PackageName,
        version: String,
        text: Vec<String>,
    ) -> Result<()> {
        let key = (name, version);
        let found = if self.not_built.contains_key(&key)
            || self.not_built.len() >= MAX_BUILD_FALLBACKS
            || !conda_forge(&self.input.env.channels)
        {
            None
        } else {
            self.conda_package(&key.0, &key.1)?
        };
        if let Some(conda_name) = found {
            self.not_built.insert(key, conda_name);
            return Ok(());
        }
        let (name, version) = key;
        // A relaxation or a passed release may have let this version in.
        let mut why = self.dropped_texts();
        why.extend(below_texts(&self.below).into_iter().map(|limit| format!("only an older release fits a platform: {limit}")));
        Err(Problem::new(
            Code::BuildFailed,
            format!("`{name}` {version} has to be built from source, and the build failed"),
            why,
            self.input.top(&name).next().map(|t| t.at.clone()),
            format!(
                "require a version of `{name}` in pixi.retread.toml that has a wheel on PyPI or that conda-forge has; \
                 conda-forge {} {version}",
                if conda_forge(&self.input.env.channels) { "does not provide" } else { "is not among the channels, so it was not asked for" }
            ),
        )
        .about(&name)
        .printed(text))
    }

    /// Remembers what uv logged about requirements that no override replaced.
    fn learn(&mut self, stderr: &str) {
        // uv logs the constraints that it was given as if every package that needs the child had stated them.
        let own: BTreeSet<Limit> = self
            .own_constraints()
            .into_iter()
            .map(|r| (r.name, VersionSpecifiers::from_str(&r.specifier).map_or(r.specifier, |s| Limits::from_specifiers(s).text)))
            .collect();
        let is_own = |child: &PackageName, text: &str| {
            let without_equal = text.strip_prefix(">=").map(|version| format!(">{version}"));
            std::iter::once(text.to_string()).chain(without_equal).any(|text| own.contains(&(child.clone(), text)))
        };
        for line in messages::logged(stderr) {
            if self.is_replaced(line.parent.as_str(), &line.child) || is_own(&line.child, &line.limits.text) {
                continue;
            }
            let declared = self.declared(&line);
            let (version, list) = self.pool.entry(line.child).or_default().entry(line.parent.to_string()).or_default();
            if *version != line.version {
                // uv went on to another version of the parent. Only the last one matters.
                *version = line.version;
                list.clear();
            }
            if !list.contains(&declared) {
                list.push(declared);
            }
        }
        self.remember();
    }

    fn remember(&mut self) {
        for (child, parents) in &self.pool {
            for (parent, (_, list)) in parents {
                for declared in list.iter().filter(|d| !d.limits.text.is_empty()) {
                    let limit = (child.clone(), declared.limits.text.clone());
                    self.stated_by.entry(limit).or_default().insert(parent.clone(), list.clone());
                }
            }
        }
    }

    /// Whether `dropped` cancels a limit that `parent` sets on `child`. An override holds for every release of `parent`, and
    /// releases word their limits differently. So if a release seen earlier stated a dropped limit, those of the present one
    /// are gone too.
    fn gone(&self, dropped: &BTreeSet<Limit>, parent: &str, child: &PackageName, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        let now = self.pool.get(child).and_then(|parents| parents.get(parent));
        let states = |text: &str| now.is_some_and(|(_, list)| list.iter().any(|d| d.limits.text == text));
        let stated = |limit: &Limit| self.stated_by.get(limit).is_some_and(|parents| parents.contains_key(parent));
        dropped.iter().any(|limit| limit.0 == *child && (limit.1 == text || stated(limit) && !states(&limit.1)))
    }

    fn declared(&self, line: &messages::Logged) -> Declared {
        Declared {
            extras: line.extra.iter().cloned().collect(),
            marker: line.marker.as_deref().and_then(|m| MarkerTree::from_str(m).ok()).and_then(|m| self.partial(m)),
            limits: line.limits.clone(),
        }
    }

    /// None for a marker that holds on every platform of the environment.
    fn partial(&self, marker: MarkerTree) -> Option<MarkerTree> {
        (!self.input.on_every_target(&marker)).then_some(marker)
    }

    // --- indexes that a dependency names ---

    /// Uses the index a dependency names for a package of a conflict, if the normal indexes have no release within the known
    /// limits and that index has one. uv's text selects what to ask; the decision is uv's answer for that package alone.
    fn follow_named_indexes(&mut self, text: &[String]) -> Result<bool> {
        let input = self.input;
        let mut found = false;
        let candidates: BTreeSet<PackageName> = messages::named(text).into_iter().collect();
        for name in candidates {
            let Some(named) = input.named.get(&name).filter(|_| !self.followed.contains(&name)) else { continue };
            let mut limits: Vec<String> = self.known(&name).into_iter().map(|(_, d)| d.limits.text).collect();
            limits.extend(input.top(&name).map(|t| limits::text_of(&t.limits)));
            // uv logs some ranges in a form that is no specifier.
            limits.retain(|text| VersionSpecifiers::from_str(text).is_ok());
            if limits.is_empty() {
                limits.push(String::new());
            }
            limits.sort();
            limits.dedup();
            if !self.index_asked.insert((name.clone(), limits.clone())) {
                continue;
            }
            let from = |index: Option<&String>| -> Vec<Requirement> {
                let source = Source::Registry { index: index.cloned() };
                let one = |text: &String| Requirement { source: source.clone(), ..limit(&name, text.clone(), &named.at) };
                limits.iter().map(one).collect()
            };
            let normal = Project { dependencies: from(None), ..self.empty_project() };
            let normal = self.ask(&normal, &format!("do the normal indexes have {name}"))?;
            if !matches!(normal.lock, Err((Failure::Conflict, _))) {
                continue;
            }
            // Here the index is stated by the project itself, so no entry may be ignored.
            let theirs =
                Project { dependencies: from(Some(&named.index)), sources_ignored: Vec::new(), ..self.empty_project() };
            if self.ask(&theirs, &format!("does {} have {name}", named.index))?.lock.is_ok() {
                self.followed.insert(name);
                found = true;
            }
        }
        Ok(found)
    }

    /// The overrides that give pixi the choice uv made, for a package whose named index is ignored and for one on which a
    /// limit of a single package is dropped.
    fn for_pixi(&self, lock: &Lock) -> Vec<Requirement> {
        let selected = |name: &&PackageName| lock.packages.iter().any(|p| p.name == **name);
        let ignored = self.input.named.keys().filter(|name| self.ignored(name) && !self.is_forced(name));
        // A package without a file somewhere has an override already.
        let ignored = ignored.filter(|name| !self.without_file.contains_key(*name));
        let relaxed = self.dropped.iter().map(|(name, _)| name).filter(|name| self.is_scopable(name));
        let names: BTreeSet<&PackageName> = ignored.chain(relaxed).filter(selected).collect();
        let overrides = names.into_iter().map(|name| {
            let versions: BTreeSet<&str> =
                lock.packages.iter().filter(|p| p.name == *name).filter_map(|p| p.version.as_deref()).collect();
            let mut r = self.restored(name);
            // Platforms with different versions share the limits instead.
            if let (1, Some(version)) = (versions.len(), versions.first()) {
                r.specifier = format!("=={version}");
            }
            r
        });
        overrides.collect()
    }

    // --- packages without a file ---

    /// Leaves out the packages of a conflict that no release provides for a platform, there and only there. uv's text
    /// selects what to ask; the decision is uv's answer for that package alone. An entry of pixi.retread.toml is never left out.
    fn drop_without_file(&mut self, text: &[String]) -> Result<bool> {
        let mut found = false;
        for name in messages::without_files(text) {
            if self.input.top(&name).next().is_some()
                || self.without_file.contains_key(&name)
                || self.with_file.contains(&name)
                || self.without_file.len() >= MAX_DROPPED
            {
                continue;
            }
            let mut platforms = BTreeSet::new();
            for environment in &self.input.uv_environments {
                let only = BTreeSet::from([environment.clone()]);
                let nowhere = Location { file: String::new(), line: None };
                let project = Project {
                    environments: &only,
                    dependencies: vec![limit(&name, String::new(), &nowhere)],
                    ..self.empty_project()
                };
                let asked = self.ask(&project, &format!("is there a file of {name} for {environment}"))?;
                if let Err((Failure::Conflict, text)) = &asked.lock
                    && messages::without_files(text).contains(&name)
                {
                    platforms.insert(environment.clone());
                }
            }
            if platforms.is_empty() {
                self.with_file.insert(name);
                continue;
            }
            if platforms.len() < self.input.uv_environments.len() {
                // The override of the platforms that keep it cancels limits, so they are checked like all others.
                self.forced.insert(name.clone());
            }
            self.without_file.insert(name, platforms);
            found = true;
        }
        Ok(found)
    }

    /// Where a package without a file for some platforms can still be installed. The outer None is any other package.
    fn remains(&self, name: &PackageName) -> Option<Option<MarkerTree>> {
        let gone = self.without_file.get(name)?;
        Some(any_of(self.input.uv_environments.iter().filter(|e| !gone.contains(*e))))
    }

    /// What the projects that cannot be installed depend on directly, at the locked versions.
    fn stand_in(&self, lock: &Lock) -> Result<Vec<Requirement>> {
        let mut found: BTreeMap<usize, (BTreeSet<String>, BTreeSet<String>)> = BTreeMap::new();
        for target in &self.input.targets {
            for (index, active) in lock.active(&target.markers).map_err(bug)? {
                if !self.input.not_installed.contains(&lock.packages[index].name) {
                    continue;
                }
                for (child, extras) in lock.direct(index, &active.extras, &target.markers).map_err(bug)? {
                    let entry = found.entry(child).or_default();
                    entry.0.insert(target.uv_environment());
                    entry.1.extend(extras);
                }
            }
        }
        let mut out = Vec::new();
        for (index, (environments, extras)) in found {
            let package = &lock.packages[index];
            if self.input.from_conda(&package.name) || self.input.not_installed.contains(&package.name) {
                continue;
            }
            let everywhere = self.input.uv_environments.iter().all(|environment| environments.contains(environment));
            out.push(Requirement {
                name: package.name.clone(),
                extras: extras.into_iter().collect(),
                // `pypi-constraints` holds the exact version.
                specifier: String::new(),
                marker: if everywhere { None } else { any_of(environments.iter()).and_then(|marker| marker.try_to_string()) },
                source: package.requirement_source().map_err(bug)?,
                at: Location { file: String::new(), line: None },
            });
        }
        Ok(out)
    }

    // --- relaxation ---

    /// The limits of which at least one has to go after a conflict. Empty when no limit can be the cause.
    fn conflict(&self, text: &[String]) -> BTreeSet<Limit> {
        let named: BTreeSet<PackageName> = messages::named(text).into_iter().collect();
        let mut asked_by_named = BTreeSet::new();
        let mut all = BTreeSet::new();
        for name in named.iter().filter(|name| self.disputed(name)) {
            // Entries of one package that differ by platform cannot become one override.
            let mut top = self.input.top(name);
            let first = top.next();
            if top.any(|t| first.is_some_and(|first| t.marker != first.marker)) {
                continue;
            }
            let packages = self.pool.get(name);
            for (parent, declared) in self.known(name) {
                let limit = (name.clone(), declared.limits.text);
                if limit.1.is_empty() || self.gone(&self.dropped, &parent, name, &limit.1) {
                    continue;
                }
                let detected = packages.is_none_or(|packages| !packages.contains_key(&parent));
                // In an override for all packages their limits are one, so uv does not say whose it is.
                let together = self.is_forced(name) && !self.is_scopable(name);
                if together || detected || named.contains(&PackageName::new(&parent)) {
                    asked_by_named.insert(limit.clone());
                }
                all.insert(limit);
            }
        }
        // uv shortens its explanation, so it may leave out who asks.
        if asked_by_named.is_empty() { all } else { asked_by_named }
    }

    /// Selects the limits to drop next. False when nothing is left to try.
    fn choose(&mut self) -> bool {
        let mut conflicts = self.conflicts.clone();
        conflicts.extend(self.unbuildable.values().map(|(_, limits)| limits.clone()));
        conflicts.extend(self.apart.values().map(|apart| apart.limits.clone()).filter(|limits| !limits.is_empty()));
        loop {
            let Some(dropped) = self.smallest(&conflicts) else {
                return false;
            };
            let clash = {
                let names: BTreeSet<&PackageName> =
                    self.forced.iter().chain(dropped.iter().map(|(name, _)| name)).collect();
                names.into_iter().find_map(|name| self.clash(name, &dropped))
            };
            match clash {
                Some(clash) => conflicts.push(clash),
                None => {
                    self.dropped = dropped;
                    return true;
                }
            }
        }
    }

    /// The smallest set with a limit of every conflict: the fewest requirements, then the most exact pins, then the fewest that a
    /// project named in pixi.retread.toml states itself, then the order of names and texts.
    fn smallest(&self, conflicts: &[BTreeSet<Limit>]) -> Option<BTreeSet<Limit>> {
        let cost = |limit: &Limit| {
            let known = self.known(&limit.0);
            let asking: Vec<&String> = known.iter().filter(|(_, d)| d.limits.text == limit.1).map(|(parent, _)| parent).collect();
            let pin = limit.1.starts_with("==") && !limit.1.contains('*');
            let named = asking.iter().any(|parent| self.input.top.iter().any(|t| t.name.as_str() == parent.as_str()));
            (asking.len().max(1), usize::from(!pin), usize::from(named))
        };
        let costs: BTreeMap<&Limit, (usize, usize, usize)> = conflicts.iter().flatten().map(|limit| (limit, cost(limit))).collect();
        let mut queue = BTreeSet::from([((0, 0, 0), BTreeSet::new())]);
        for _ in 0..MAX_CHOICES {
            let ((asking, ranges, named), set) = queue.pop_first()?;
            let Some(conflict) = conflicts.iter().find(|conflict| conflict.is_disjoint(&set)) else {
                return Some(set);
            };
            for limit in conflict {
                let more = costs[limit];
                let mut set = set.clone();
                set.insert(limit.clone());
                queue.insert(((asking + more.0, ranges + more.1, named + more.2), set));
            }
        }
        None
    }

    /// Limits on a package that cannot stand in one override for all packages: one against pixi.retread.toml, or two against each
    /// other. uv need not be asked about these.
    fn clash(&self, name: &PackageName, dropped: &BTreeSet<Limit>) -> Option<BTreeSet<Limit>> {
        if self.is_scopable(name) {
            return None;
        }
        if self.own_source(name).is_some_and(|source| !matches!(source, Source::Registry { .. })) {
            // The source decides the version, and the override states no limits.
            return None;
        }
        let base: Vec<_> = self.input.top(name).flat_map(|t| t.limits.iter().cloned()).collect();
        let limit = |limits: &Limits| (name.clone(), limits.text.clone());
        let kept = self.known(name).into_iter().filter(|(parent, d)| !self.gone(dropped, parent, name, &d.limits.text));
        let kept: Vec<Limits> = kept.map(|(_, d)| d.limits).filter(|l| !l.text.is_empty()).collect();
        let kept: Vec<&Limits> = kept.iter().collect();
        if let Some(loser) = kept.iter().find(|l| l.lose_against(&base)) {
            return Some(BTreeSet::from([limit(loser)]));
        }
        kept.iter().enumerate().find_map(|(i, a)| {
            let b = kept[i + 1..].iter().find(|b| !a.fits(b, &base))?;
            Some(BTreeSet::from([limit(a), limit(b)]))
        })
    }

    /// Whether different parents, or a top-level entry and a package, limit a package differently. A single limit cannot have
    /// lost against another one: uv then names the package only because something else lost.
    fn disputed(&self, name: &PackageName) -> bool {
        let mut limits: Vec<(String, String)> =
            self.known(name).into_iter().map(|(parent, d)| (parent, d.limits.text)).collect();
        limits.extend(self.input.top(name).map(|t| (place(&t.at), limits::text_of(&t.limits))));
        limits.retain(|(_, text)| !text.is_empty());
        limits.iter().any(|a| limits.iter().any(|b| a.0 != b.0 && a.1 != b.1))
    }

    /// Every requirement known on a package and who asks for it, without the top-level ones.
    fn known(&self, name: &PackageName) -> Vec<(String, Declared)> {
        let logged = self.pool.get(name).into_iter().flatten();
        let logged = logged.flat_map(|(parent, (_, list))| list.iter().map(move |d| (parent.clone(), d.clone())));
        let added = self.input.added.iter().filter(|r| r.name == *name).map(|r| (detected_at(r), self.added(r)));
        logged.chain(added).collect()
    }

    fn added(&self, r: &Requirement) -> Declared {
        // `Input::new` has parsed both texts already.
        let marker = r.marker.as_deref().and_then(|m| MarkerTree::from_str(m).ok());
        Declared {
            extras: extras(&r.extras),
            marker: marker.and_then(|m| self.partial(m)),
            limits: VersionSpecifiers::from_str(&r.specifier).map_or(Limits::none(), Limits::from_specifiers),
        }
    }

    /// Whether the next solve has an override that cancels what packages ask of this one.
    fn is_forced(&self, name: &PackageName) -> bool {
        self.forced.contains(name) || self.dropped.iter().any(|(dropped, _)| dropped == name)
    }

    /// Whether a dropped limit on this package is replaced only where it is asked for. uv itself then keeps the limits of all
    /// other packages, and selects older releases of them if need be. Its scoped overrides cannot state a source.
    fn is_scopable(&self, name: &PackageName) -> bool {
        !self.forced.contains(name)
            && !self.without_file.contains_key(name)
            && !self.followed.contains(name)
            && self.own_source(name).is_none_or(|source| source == Source::Registry { index: None })
    }

    /// Whether an override cancels what `parent` asks of `child`.
    fn is_replaced(&self, parent: &str, child: &PackageName) -> bool {
        if !self.is_forced(child) || !self.is_scopable(child) {
            return self.is_forced(child);
        }
        let mut detected = self.input.added.iter().filter(|r| r.name == *child && detected_at(r) == parent);
        self.relaxed_parents(child).contains_key(parent)
            || detected.any(|r| self.gone(&self.dropped, parent, child, &self.added(r).limits.text))
    }

    /// The packages that stated a dropped limit on `child` in any release, with what the last one seen asks of it.
    fn relaxed_parents(&self, child: &PackageName) -> BTreeMap<&str, &Vec<Declared>> {
        let limits = self.dropped.iter().filter(|(name, _)| name == child);
        let stated = limits.filter_map(|limit| self.stated_by.get(limit)).flatten();
        let now = |parent: &String| self.pool.get(child)?.get(parent).map(|(_, list)| list);
        stated.map(|(parent, earlier)| (parent.as_str(), now(parent).unwrap_or(earlier))).collect()
    }

    fn overrides(&self) -> Overrides {
        let dropped: BTreeSet<&PackageName> = self.dropped.iter().map(|(name, _)| name).collect();
        let (scopable, others): (Vec<_>, Vec<_>) = dropped.into_iter().partition(|name| self.is_scopable(name));
        let names: BTreeSet<&PackageName> = self.forced.iter().chain(self.without_file.keys()).chain(others).collect();
        let mut scoped: BTreeMap<PackageName, Vec<Requirement>> = BTreeMap::new();
        for child in scopable {
            for (parent, list) in self.relaxed_parents(child) {
                let gone = |d: &Declared| self.gone(&self.dropped, parent, child, &d.limits.text);
                let replaced = list.iter().map(|d| Requirement {
                    extras: d.extras.iter().cloned().collect(),
                    marker: d.marker.clone().and_then(|m| m.try_to_string()),
                    // uv logs some ranges in a form that is no specifier. `check` tells if such a limit is not met.
                    ..limit(child, if gone(d) || VersionSpecifiers::from_str(&d.limits.text).is_err() { String::new() } else { d.limits.text.clone() }, &Location { file: String::new(), line: None })
                });
                scoped.entry(PackageName::new(parent)).or_default().extend(replaced);
            }
        }
        Overrides { everywhere: names.into_iter().map(|name| self.restored(name)).collect(), scoped }
    }

    /// An override replaces extras, markers, the source and all limits, so this one restores what it can.
    fn restored(&self, name: &PackageName) -> Requirement {
        let top: Vec<&Top> = self.input.top(name).collect();
        let known = self.known(name);
        let base: Vec<_> = top.iter().flat_map(|t| t.limits.iter().cloned()).collect();
        let kept = known.iter().filter(|(parent, d)| !self.gone(&self.dropped, parent, name, &d.limits.text));
        let kept: Vec<&Limits> = kept.map(|(_, d)| &d.limits).collect();
        let limits = limits::combine(&base, &kept);
        let extras: BTreeSet<&String> =
            top.iter().flat_map(|t| &t.extras).chain(known.iter().flat_map(|(_, d)| &d.extras)).collect();
        let markers = top
            .iter()
            .map(|t| self.partial(t.marker.clone()))
            .chain(known.iter().map(|(_, d)| d.marker.clone()))
            .collect::<Option<Vec<_>>>()
            .and_then(|markers| {
                markers.into_iter().reduce(|mut all, marker| {
                    all.or(marker);
                    all
                })
            });
        let mut marker = markers.and_then(|m| self.partial(m)).and_then(|m| m.try_to_string());
        match self.remains(name) {
            None => {}
            Some(None) => marker = Some(NEVER.into()),
            Some(Some(left)) => {
                let left = left.try_to_string().unwrap_or_default();
                marker = Some(marker.map_or(left.clone(), |m| format!("({m}) and ({left})")));
            }
        }
        let plain = Source::Registry { index: None };
        let named = self.input.named.get(name).filter(|_| self.followed.contains(name));
        let named = named.map(|named| Source::Registry { index: Some(named.index.clone()) });
        let source = self.own_source(name).filter(|source| *source != plain).or(named).unwrap_or(plain);
        Requirement {
            name: name.clone(),
            extras: extras.into_iter().cloned().collect(),
            specifier: match source {
                Source::Registry { .. } => limits::text_of(&limits),
                _ => String::new(),
            },
            marker,
            source,
            // `finish` replaces the location of a package that pixi.retread.toml does not name.
            at: top.first().map_or(Location { file: String::new(), line: None }, |t| t.at.clone()),
        }
    }

    /// Where the user, or else detection, says a package comes from.
    fn own_source(&self, name: &PackageName) -> Option<Source> {
        let user = self.input.top(name).filter(|t| !t.conda).map(|t| &t.source);
        let detected = self.input.added.iter().filter(|r| r.name == *name).map(|r| &r.source);
        user.chain(detected).next().cloned()
    }

    /// Whether the requirements on a package have to be known: it has an override, here or in pixi's manifest.
    fn overridden(&self, name: &PackageName) -> bool {
        self.is_forced(name) || self.ignored(name)
    }

    // --- what the result does not honour ---

    /// Checks every declared requirement on an overridden package. Without an override uv has honoured them all.
    fn check(&self, lock: &Lock) -> Result<Vec<Checked>> {
        let mut found: BTreeMap<(String, String, PackageName, String), Vec<Checked>> = BTreeMap::new();
        if self.forced.is_empty() && self.dropped.is_empty() && !self.input.named.keys().any(|name| self.ignored(name)) {
            return Ok(Vec::new());
        }
        for target in &self.input.targets {
            let active = lock.active(&target.markers).map_err(bug)?;
            let locked = |name: &PackageName| {
                active.keys().map(|i| &lock.packages[*i]).find(|p| p.name == *name).and_then(|p| p.version.clone())
            };
            let here = target.uv_environment();
            let left_out = |name: &PackageName| self.without_file.get(name).is_some_and(|gone| gone.contains(&here));
            let mut add = |child: PackageName, parent: String, parent_version: String, detected: bool, declared: Declared| {
                let using = locked(&child);
                let list = found
                    .entry((parent.clone(), parent_version.clone(), child.clone(), using.clone().unwrap_or_default()))
                    .or_default();
                if list.iter().any(|c| c.declared == declared) {
                    return;
                }
                let honoured = match using.as_deref().map(Version::from_str) {
                    // Without an override uv has honoured it.
                    _ if !self.is_replaced(&parent, &child) => true,
                    Some(Ok(version)) => declared.limits.allow(&version),
                    // A local project whose version only its build knows: nothing to compare.
                    _ => declared.limits.text.is_empty(),
                };
                let using = using.unwrap_or_else(|| "a local project without a stated version".into());
                list.push(Checked { child, parent, parent_version, detected, declared, using, honoured });
            };
            for (index, node) in &active {
                let package = &lock.packages[*index];
                if lock.is_root(*index) || self.provided(package).is_some() {
                    continue;
                }
                let names: BTreeSet<PackageName> = node
                    .children
                    .iter()
                    .map(|child| lock.packages[*child].name.clone())
                    .filter(|name| self.overridden(name) && *name != package.name)
                    .collect();
                if names.is_empty() {
                    continue;
                }
                for (child, declared) in self.declared_by(lock, package, node, target, &names)? {
                    let version = package.version.clone().unwrap_or_default();
                    add(child, package.name.to_string(), version, false, declared);
                }
            }
            for r in self.input.added.iter().filter(|r| self.overridden(&r.name) && !left_out(&r.name)) {
                let declared = self.added(r);
                if declared.marker.as_ref().is_none_or(|m| m.evaluate(&target.markers, &[])) {
                    add(r.name.clone(), detected_at(r), String::new(), true, declared);
                }
            }
        }
        Ok(found.into_values().flatten().collect())
    }

    /// What one selected package requires of the packages in `names`, before any override.
    fn declared_by(
        &self,
        lock: &Lock,
        package: &Package,
        node: &Active,
        target: &Target,
        names: &BTreeSet<PackageName>,
    ) -> Result<Vec<(PackageName, Declared)>> {
        let active: Vec<ExtraName> = node.extras.iter().filter_map(|e| ExtraName::from_str(e).ok()).collect();
        // `None` when the marker does not hold here.
        let declare = |requested: BTreeSet<String>, marker: MarkerTree, limits: Limits| {
            marker.evaluate(&target.markers, &active).then(|| Declared {
                extras: requested,
                marker: self.partial(marker.simplify_extras(&active)),
                limits,
            })
        };

        if let Some(list) = &package.declared {
            let mut out = Vec::new();
            for d in list {
                let name = PackageName::new(&d.name);
                if !names.contains(&name) {
                    continue;
                }
                let marker = d.marker.as_deref().map_or(Ok(MarkerTree::TRUE), MarkerTree::from_str).map_err(bug)?;
                let limits = VersionSpecifiers::from_str(d.specifier.as_deref().unwrap_or("")).map_err(bug)?;
                let declared = declare(extras(&d.extras), marker, Limits::from_specifiers(limits));
                out.extend(declared.map(|d| (name, d)));
            }
            return Ok(out);
        }

        // uv's log has the requirements of a package and of each of its extras apart, so it is complete only without extras.
        if node.extras.is_empty() {
            let logged: Option<Vec<_>> = names
                .iter()
                .map(|name| {
                    let (version, list) = self.pool.get(name)?.get(package.name.as_str())?;
                    (Some(version) == package.version.as_ref()).then_some((name, list))
                })
                .collect();
            if let Some(logged) = logged {
                let here = |d: &&Declared| d.marker.as_ref().is_none_or(|m| m.evaluate(&target.markers, &[]));
                return Ok(logged
                    .into_iter()
                    .flat_map(|(name, list)| list.iter().filter(here).map(move |d| (name.clone(), d.clone())))
                    .collect());
            }
        }

        let fitting = package
            .wheels
            .iter()
            .find(|w| w.filename().is_some_and(|f| target.fit([f]) == Fit::Yes))
            .or(package.wheels.first());
        if let Some(wheel) = fitting
            && let Some(text) = self.outside.wheel_metadata(&[wheel])?.pop().flatten()
            && let Some(list) = requires_dist(&text, Some(names))
        {
            return Ok(list
                .into_iter()
                .filter_map(|(name, extras, marker, limits)| Some((name, declare(extras, marker, limits)?)))
                .collect());
        }
        self.ask_uv(lock, package, node, names)
    }

    /// Has uv read the metadata of one package, for sources without published metadata (git, source releases). Each extra is asked
    /// for on its own, because extras can exclude each other.
    fn ask_uv(&self, lock: &Lock, package: &Package, node: &Active, names: &BTreeSet<PackageName>) -> Result<Vec<(PackageName, Declared)>> {
        let key = (package.name.clone(), package.version.clone().unwrap_or_default(), node.extras.clone(), names.clone());
        if let Some(known) = self.read.borrow().get(&key) {
            return Ok(known.clone());
        }
        let mut all = Vec::new();
        let extras: Vec<Option<&String>> = if node.extras.is_empty() { vec![None] } else { node.extras.iter().map(Some).collect() };
        for extra in extras {
            for found in self.ask_uv_about(lock, package, extra, names)? {
                if !all.contains(&found) {
                    all.push(found);
                }
            }
        }
        self.read.borrow_mut().insert(key, all.clone());
        Ok(all)
    }

    /// The project contains nothing but the package with one extra, and `names`, without overrides.
    fn ask_uv_about(
        &self,
        lock: &Lock,
        package: &Package,
        extra: Option<&String>,
        names: &BTreeSet<PackageName>,
    ) -> Result<Vec<(PackageName, Declared)>> {
        let source = match self.own_source(&package.name) {
            // Without an index of its own the package may come from one that its parent names in `tool.uv.sources`.
            Some(source) if source != (Source::Registry { index: None }) => source,
            _ => package.requirement_source().map_err(bug)?,
        };
        let version = package.version.clone().unwrap_or_default();
        let removed: BTreeSet<&PackageName> = lock
            .packages
            .iter()
            .enumerate()
            .filter(|(index, p)| !lock.is_root(*index) && p.name != package.name && !names.contains(&p.name))
            .map(|(_, p)| &p.name)
            .collect();
        // The versions that are selected already. Without them uv tries every release of `names`, and an index of nightly
        // builds has hundreds.
        let selected = |name: &PackageName| {
            let mut versions = lock.packages.iter().filter(|p| p.name == *name && p.source.registry.is_some());
            match (versions.next().and_then(|p| p.version.clone()), versions.next()) {
                (Some(version), None) => Some(format!("=={version}")),
                _ => None,
            }
        };
        let nowhere = Location { file: String::new(), line: None };
        let held = names.iter().filter_map(|name| Some(limit(name, selected(name)?, &nowhere)));
        let mut project = Project {
            constraints: self.conda_limits().chain(held).collect(),
            dependencies: vec![Requirement {
                name: package.name.clone(),
                extras: extra.into_iter().cloned().collect(),
                specifier: format!("=={version}"),
                marker: None,
                source,
                at: Location { file: String::new(), line: None },
            }],
            removed: removed.into_iter().cloned().collect(),
            ..self.empty_project()
        };
        let news = match extra {
            None => format!("reads what {} asks for", package.label()),
            Some(extra) => format!("reads what {} with the extra {extra} asks for", package.label()),
        };
        // uv stops at the first conflict, and has not read all requirements then. So a version that something here excludes is no
        // longer held, until uv gets to the end.
        let asked = loop {
            let asked = self.ask(&project, &news)?;
            let before = project.constraints.len();
            if asked.lock.is_err() {
                let lines = messages::logged(&asked.stderr);
                project.constraints.retain(|held| {
                    let version = VersionSpecifiers::from_str(&held.specifier).map_or(Limits::none(), Limits::from_specifiers);
                    lines.iter().filter(|line| line.child == held.name).all(|line| line.limits.fits(&version, &[]))
                });
            }
            if project.constraints.len() == before {
                break asked;
            }
        };
        let logged: Vec<_> =
            messages::logged(&asked.stderr).into_iter().filter(|l| l.parent == package.name && l.version == version).collect();
        // A solved project contains the package, and a logged requirement comes from its metadata. Either way uv has read
        // them, and then no requirement on `names` is an answer too. Those of an extra come last, so for them it has to be solved.
        if let (Err((_, text)), true) = (&asked.lock, logged.is_empty() || extra.is_some()) {
            let list: Vec<_> = names.iter().map(PackageName::as_str).collect();
            return Err(Problem::new(
                Code::RequirementsUnreadable,
                format!("cannot tell which versions `{}` asks for, so a dropped limit would go unnoticed", package.label()),
                vec![format!("uv did not get to its requirements on {}", list.join(", "))],
                None,
                format!("state a version of `{}` in pixi.retread.toml that uv can read", package.name),
            )
            .about(&package.name)
            .printed(text.clone()));
        }
        Ok(logged.into_iter().filter(|l| names.contains(&l.child)).map(|l| (l.child.clone(), self.declared(&l))).collect())
    }

    /// A limit or an extra that the override lost although nothing speaks against it.
    fn avoidable(&self, c: &Checked, overrides: &Overrides) -> bool {
        lost_extras(c, overrides) || !c.honoured && !self.gone(&self.dropped, &c.parent, &c.child, &c.declared.limits.text)
    }

    /// Replaces what the pool has on overridden packages by the requirements of the packages that were selected.
    fn know(&mut self, checked: &[Checked]) {
        let mut pool = std::mem::take(&mut self.pool);
        pool.retain(|name, _| !self.overridden(name));
        self.pool = pool;
        for c in checked.iter().filter(|c| !c.detected) {
            let (version, list) = self.pool.entry(c.child.clone()).or_default().entry(c.parent.clone()).or_default();
            if list.is_empty() {
                *version = c.parent_version.clone();
            } else if *version != c.parent_version {
                // Platforms differ in the version of the parent, so the list belongs to none of them alone.
                version.clear();
            }
            if !list.contains(&c.declared) {
                list.push(c.declared.clone());
            }
        }
        self.remember();
    }

    // --- the result ---

    /// The conda package that provides this selected release instead of PyPI.
    fn provided(&self, package: &Package) -> Option<&String> {
        self.not_built.get(&(package.name.clone(), package.version.clone()?))
    }

    fn finish(&self, answer: Answer) -> Result<Resolution> {
        let Answer { lock, mut overrides, for_pixi, checked, below } = answer;
        overrides.extend(for_pixi);
        let mut installed: BTreeSet<usize> = BTreeSet::new();
        for target in &self.input.targets {
            let active = lock.active(&target.markers).map_err(bug)?;
            let selected: Vec<&Package> =
                active.keys().filter(|i| !lock.is_root(**i)).map(|i| &lock.packages[*i]).collect();
            self.top_level_unchanged(target, &selected)?;
            installed.extend(active.into_keys().filter(|i| !lock.is_root(*i)));
        }

        let mut decisions: BTreeSet<Decision> = self.input.decisions.iter().cloned().collect();
        let (clashes, unknown) = self.clashes(&lock)?;
        decisions.extend(unknown);
        decisions.extend(clashes.into_iter().map(|((a, b), clash)| Decision::Clash {
            package: lock.packages[a].name.clone(),
            other: lock.packages[b].name.clone(),
            count: clash.files.len(),
            files: clash.files.into_iter().take(CLASH_EXAMPLES).collect(),
        }));
        decisions.extend(self.unwanted.iter().map(|(name, reason)| Decision::Skipped {
            subject: name.to_string(),
            reason: reason.clone(),
            at: Location { file: format!("https://pypi.org/project/{name}/"), line: None },
        }));
        for (name, passed) in below.iter().flat_map(|(name, list)| list.iter().map(move |passed| (name, passed))) {
            decisions.insert(Decision::Skipped {
                subject: format!("{name} {}", passed.version),
                reason: passed.reason.clone(),
                at: passed.at.clone(),
            });
        }
        for (name, gone) in &self.without_file {
            let of = |t: &&Target| gone.contains(&t.uv_environment());
            let platforms: Vec<String> = self.input.targets.iter().filter(of).map(|t| t.name.clone()).collect();
            let asked_by: BTreeSet<String> = self.known(name).into_iter().map(|(parent, _)| parent).collect();
            let built = self.unbuilt.iter().find_map(|((built, version), error)| Some((version, error.as_ref()?)).filter(|_| built == name));
            let reason = match built {
                Some((version, error)) => format!("{version} has only source, and it does not build: {error}"),
                None => self.overwritten.get(name).cloned().unwrap_or_else(|| "it has no file there".into()),
            };
            decisions.insert(Decision::Dropped {
                package: name.clone(),
                reason,
                platforms,
                asked_by: asked_by.into_iter().collect(),
            });
        }
        for ((name, version), error) in self.unbuilt.iter().filter(|((name, _), _)| !self.without_file.contains_key(name) && !self.unbuildable.contains_key(name)) {
            let Some(error) = error else { continue };
            let place = || Location { file: format!("https://pypi.org/project/{name}/{version}/"), line: None };
            decisions.insert(Decision::Skipped {
                subject: format!("the test build of {name} {version}"),
                reason: format!("it failed, and it stays because pixi.retread.toml names it or conda has a package for it: {error}"),
                at: self.input.top(name).next().map_or_else(place, |t| t.at.clone()),
            });
        }
        for c in checked.iter().filter(|c| !c.honoured) {
            let limit = (c.child.clone(), c.declared.limits.text.clone());
            let stated = self.input.top(&c.child).map(|t| format!("{}: {}", place(&t.at), t.written));
            let unbuilt = self.unbuildable.get(&c.child).map(|(version, _)| format!("{} {version} has only source, and it does not build", c.child));
            decisions.insert(Decision::Relaxed {
                package: c.child.clone(),
                asked_by: format!("{} {}", c.parent, c.parent_version).trim_end().to_string(),
                asked: c.declared.limits.text.clone(),
                using: c.using.clone(),
                because: stated.chain(unbuilt).chain(self.apart.get(&c.child).map(|apart| apart.reason.clone())).chain(self.tried_without(Some(&limit))).collect(),
            });
        }

        for limit in &self.from_conda_forge {
            decisions.insert(Decision::KnownFact {
                entry: format!("{} {} needs {}{}", limit.release.0, limit.release.1, limit.child, limit.limits.text),
                reason: format!("PyPI does not say so; conda-forge states it for {}", limit.stated_by),
            });
        }
        for limit in &self.untold {
            decisions.insert(Decision::Relaxed {
                package: limit.child.clone(),
                asked_by: format!("{} {}", limit.release.0, limit.release.1),
                asked: limit.limits.text.clone(),
                using: limit.using.clone(),
                because: vec![format!("only conda-forge states it, for {}, and {MAX_UNSTATED} other releases need it too", limit.stated_by)],
            });
        }

        let told: BTreeSet<_> = self.from_conda_forge.iter().map(|limit| &limit.release).collect();
        for (name, version) in self.stated.keys().filter(|release| !told.contains(release)) {
            let package = lock.packages.iter().find(|p| p.name == *name && p.version.as_ref() == Some(version));
            decisions.extend(package.map(|package| Decision::Skipped {
                subject: format!("requirements of {name} {version} for other platforms"),
                reason: "its files differ in what they ask for; those of the file that is installed here are used".into(),
                at: Self::page(package, version),
            }));
        }

        let from_pypi: BTreeSet<&PackageName> =
            installed.iter().map(|i| &lock.packages[*i].name).filter(|name| !self.input.from_conda(name)).collect();
        let mut packages = BTreeSet::new();
        let mut conda = Vec::new();
        for package in installed.into_iter().map(|i| &lock.packages[i]) {
            if self.input.from_conda(&package.name) {
                continue;
            }
            // uv states no version for a local project whose build computes it.
            let version = package.version.clone().unwrap_or_else(|| "dynamic".into());
            let Some(conda_name) = self.better_from_conda(package, &from_pypi)? else {
                decisions.extend(self.from_unstated_index(package, &version));
                packages.insert((package.name.clone(), version, package.source.registry.clone()));
                continue;
            };
            if self.input.conda_names.contains(&conda_name) {
                continue;
            }
            conda.push(CondaRequirement {
                name: conda_name.clone(),
                spec: format!("=={version}"),
                at: Location { file: format!("https://pypi.org/project/{}/{version}/", package.name), line: None },
            });
            decisions.insert(Decision::TakenFromConda { package: package.name.clone(), version, conda_name });
        }

        for r in overrides.iter_mut().filter(|r| r.at.file.is_empty()) {
            let registry = lock.packages.iter().find(|p| p.name == r.name).and_then(|p| p.source.registry.as_deref());
            let detected = self.input.added.iter().find(|a| a.name == r.name).map(|a| a.at.clone());
            r.at = detected.unwrap_or_else(|| Location {
                file: format!("{}/{}/", registry.unwrap_or(lock::PYPI).trim_end_matches('/'), r.name),
                line: None,
            });
        }
        let packages: Vec<LockedPackage> =
            packages.into_iter().map(|(name, version, index)| LockedPackage { name, version, index }).collect();
        Ok(Resolution {
            packages,
            overrides,
            // The caller knows them: they come before the solve.
            conda_constraints: Vec::new(),
            conda,
            decisions: decisions.into_iter().collect(),
            stand_in: self.stand_in(&lock)?,
            modules: self.modules(&lock)?,
            solves: self.solves,
        })
    }

    /// The decision to record for a package from an index that neither pixi.retread.toml nor detection nor a fact states. Then a
    /// dependency has named it.
    fn from_unstated_index(&self, package: &Package, version: &str) -> Option<Decision> {
        let index = package.source.registry.as_ref()?;
        let all = self.input.indexes.iter().map(String::as_str).chain([lock::PYPI]);
        let own = self.input.own.iter().chain(&self.input.added).filter(|r| r.name == package.name);
        let own = own.filter_map(|r| match &r.source {
            Source::Registry { index } => index.as_deref(),
            _ => None,
        });
        (!all.chain(own).any(|known| same_index(known, index))).then(|| Decision::DependencyIndex {
            package: package.name.clone(),
            version: version.to_string(),
            index: index.clone(),
            named_by: self.input.named.get(&package.name).map(|named| named.at.clone()),
        })
    }

    /// The conda-forge package of exactly this release, if it has a build for this Python on every system of the environment.
    fn conda_package(&self, name: &PackageName, version: &str) -> Result<Option<String>> {
        let Some(conda_name) = self.outside.conda_name(name, version)? else { return Ok(None) };
        let release = self.outside.conda_releases(&[&(name.clone(), version.to_string())])?.pop().flatten();
        let Some(release) = release.filter(|release| release.same) else { return Ok(None) };
        let has = |target: &Target| release.builds.iter().any(|b| build_fits(b, target.subdir_name(), self.input.python));
        Ok(self.input.targets.iter().all(has).then_some(conda_name))
    }

    /// The conda package to use instead of a release that has to be built: always when the build failed, else only when that
    /// brings no second copy of a package in `from_pypi`.
    fn better_from_conda(&self, package: &Package, from_pypi: &BTreeSet<&PackageName>) -> Result<Option<String>> {
        if let Some(name) = self.provided(package) {
            return Ok(Some(name.clone()));
        }
        let only_source = package.wheels.is_empty() && package.has_sdist && package.source.registry.as_deref() == Some(lock::PYPI);
        let Some(version) = package.version.as_ref().filter(|_| only_source && conda_forge(&self.input.env.channels)) else {
            return Ok(None);
        };
        let Some(conda_name) = self.conda_package(&package.name, version)? else {
            return Ok(None);
        };
        let Some(dependencies) = self.outside.conda_dependencies(&conda_name, version)? else {
            return Ok(None);
        };
        for dependency in dependencies {
            if self.outside.pypi_names(&dependency)?.iter().any(|name| from_pypi.contains(name)) {
                return Ok(None);
            }
        }
        Ok(Some(conda_name))
    }

    /// Nothing above may have changed a top-level entry. This looks at the result instead of trusting that.
    fn top_level_unchanged(&self, target: &Target, selected: &[&Package]) -> Result<()> {
        for t in &self.input.top {
            if !matches!(t.source, Source::Registry { .. }) || !t.marker.evaluate(&target.markers, &[]) {
                continue;
            }
            let version = selected.iter().find(|p| p.name == t.name).and_then(|p| p.version.as_deref());
            let Some(version) = version else {
                if t.conda {
                    continue;
                }
                return Err(bug(format!("`{}` ({}) is missing from the result", t.written, place(&t.at))));
            };
            let limits = Limits::from_specifiers(t.limits.iter().cloned().collect());
            if !Version::from_str(version).is_ok_and(|v| limits.allow(&v)) {
                return Err(bug(format!("`{}` ({}) was resolved to {version}", t.written, place(&t.at))));
            }
        }
        Ok(())
    }

    fn page(package: &Package, version: &str) -> Location {
        let registry = package.source.registry.as_deref().unwrap_or(lock::PYPI);
        let file = match registry {
            lock::PYPI => format!("https://pypi.org/project/{}/{version}/", package.name),
            other => format!("{}/{}/", other.trim_end_matches('/'), package.name),
        };
        Location { file, line: None }
    }

    /// Whether an older release of this package may be selected instead: not of an exact version in pixi.retread.toml or a known
    /// fact, and not of a file given by its address.
    fn replaceable(&self, package: &Package) -> bool {
        let exact = |s: &VersionSpecifier| matches!(s.operator(), Operator::Equal | Operator::ExactEqual);
        package.source.registry.is_some() && !self.input.top(&package.name).any(|t| t.limits.iter().any(exact))
    }

    /// Who depends on a selected package on one platform.
    fn asked_by(&self, lock: &Lock, active: &BTreeMap<usize, Active>, index: usize) -> String {
        let name = &lock.packages[index].name;
        let mut out: Vec<String> = Vec::new();
        for (parent, _) in active.iter().filter(|(_, node)| node.children.contains(&index)) {
            if !lock.is_root(*parent) {
                out.push(lock.packages[*parent].label());
                continue;
            }
            out.extend(self.input.top(name).filter(|t| !t.conda).map(|t| place(&t.at)));
            out.extend(self.input.added.iter().filter(|r| r.name == *name).map(detected_at));
        }
        out.join(", ")
    }

    /// Every release needs a wheel for the platform's Python and glibc, or a source release.
    fn unfit(&self, lock: &Lock) -> Result<Option<Unfit>> {
        let mut first: Option<Box<Problem>> = None;
        let mut releases: BTreeMap<PackageName, Passed> = BTreeMap::new();
        let mut hopeless = false;
        for target in &self.input.targets {
            let active = lock.active(&target.markers).map_err(bug)?;
            let (mut old_glibc, mut nothing) = (Vec::new(), Vec::new());
            let mut needed = target.glibc;
            for index in active.keys().copied().filter(|i| !lock.is_root(*i)) {
                let package = &lock.packages[index];
                let skip = !package.is_release() || package.has_sdist || self.provided(package).is_some();
                if skip || self.input.from_conda(&package.name) {
                    continue;
                }
                let (list, reason) = match target.fit(package.wheels.iter().filter_map(|w| w.filename())) {
                    Fit::Yes => continue,
                    Fit::NeedsGlibc(glibc) => {
                        needed = needed.max(glibc);
                        let (major, minor) = target.glibc;
                        let reason = format!("it needs glibc {}.{}, platform `{}` has {major}.{minor}", glibc.0, glibc.1, target.name);
                        (&mut old_glibc, reason)
                    }
                    Fit::No => {
                        let (major, minor) = self.input.python;
                        let reason = format!("it has no wheel for Python {major}.{minor} on platform `{}` and no source release", target.name);
                        (&mut nothing, reason)
                    }
                };
                list.push((package, format!("{}: {reason}; asked for by {}", package.label(), self.asked_by(lock, &active, index))));
                match &package.version {
                    Some(version) if self.replaceable(package) => {
                        let passed = Passed { version: version.clone(), reason, at: Self::page(package, version) };
                        releases.entry(package.name.clone()).or_insert(passed);
                    }
                    _ => hopeless = true,
                }
            }
            if first.is_none() {
                first = self.no_files(target, &nothing, &old_glibc, needed);
            }
        }
        if hopeless {
            releases.clear();
        }
        Ok(first.map(|problem| Unfit { problem, releases: releases.into_iter().collect() }))
    }

    fn no_files(
        &self,
        target: &Target,
        nothing: &[(&Package, String)],
        old_glibc: &[(&Package, String)],
        needed: (u64, u64),
    ) -> Option<Box<Problem>> {
        let place_of = |package: &Package| self.input.top(&package.name).next().map(|t| t.at.clone());
        let why = |list: &[(&Package, String)]| list.iter().map(|(_, why)| why.clone()).collect::<Vec<_>>();
        if let Some((first, _)) = nothing.first() {
            let (major, minor) = self.input.python;
            return Some(Problem::new(
                Code::NoFileForPlatform,
                format!("`{}` has no file for Python {major}.{minor} on platform `{}`", first.label(), target.name),
                why(nothing),
                place_of(first),
                format!("require another version of `{}` in pixi.retread.toml, or remove the platform from the environment", first.name),
            )
            .about(&first.name)
            .on(&target.name));
        }
        let (first, _) = old_glibc.first()?;
        let (major, minor) = needed;
        Some(Problem::new(
            Code::GlibcTooOld,
            format!("platform `{}` has glibc {}.{}, but {major}.{minor} is needed", target.name, target.glibc.0, target.glibc.1),
            why(old_glibc),
            place_of(first),
            format!("set `glibc = \"{major}.{minor}\"` on platform `{}` in the `platforms` list of pixi.retread.toml", target.name),
        )
        .about(&first.name)
        .on(&target.name))
    }

    /// Prereleases that only their source release makes installable. An older release with a wheel saves the build. Stable
    /// releases stay: many packages never publish a wheel.
    fn prereleases_to_build(&self, lock: &Lock) -> Result<Vec<(PackageName, Passed)>> {
        let mut out: BTreeMap<PackageName, Passed> = BTreeMap::new();
        for target in &self.input.targets {
            for index in lock.active(&target.markers).map_err(bug)?.into_keys().filter(|i| !lock.is_root(*i)) {
                let package = &lock.packages[index];
                let Some(version) = &package.version else {
                    continue;
                };
                let prerelease = Version::from_str(version).is_ok_and(|v| v.any_prerelease());
                let elsewhere = self.provided(package).is_some() || self.input.from_conda(&package.name);
                if prerelease
                    && package.has_sdist
                    && !elsewhere
                    && self.replaceable(package)
                    && target.fit(package.wheels.iter().filter_map(|w| w.filename())) != Fit::Yes
                {
                    out.entry(package.name.clone()).or_insert(Passed {
                        version: version.clone(),
                        reason: format!("it is a prerelease without a wheel for platform `{}`", target.name),
                        at: Self::page(package, version),
                    });
                }
            }
        }
        Ok(out.into_iter().collect())
    }

    // --- failures ---

    fn no_solution(&self, text: &[String]) -> Box<Problem> {
        let named = messages::named(text);
        let involved: Vec<&Top> = self.input.top.iter().filter(|t| named.contains(&t.name)).collect();
        let mut why: Vec<_> = involved.iter().map(|t| format!("{}: {}", place(&t.at), t.written)).collect();
        why.extend(self.tried_without(None));
        let list: Vec<_> = involved.iter().map(|t| format!("`{}` ({})", t.written, place(&t.at))).collect();
        Problem::new(
            Code::NoSolution,
            "no set of PyPI packages fits the environment".into(),
            why,
            involved.first().map(|t| t.at.clone()),
            match list.is_empty() {
                true => "uv names no entry of pixi.retread.toml; add an entry with a fitting version for a package it names".into(),
                false => format!("change the version limit of one of these entries: {}", list.join(", ")),
            },
        )
        .printed(text.to_vec())
    }

    /// The sets of dropped limits that gave no answer, without those that drop `limit`.
    fn tried_without(&self, limit: Option<&Limit>) -> Vec<String> {
        let sets = self.tried.iter().filter(|(set, _)| !set.is_empty() && limit.is_none_or(|limit| !set.contains(limit)));
        sets.map(|(set, result)| {
            let list: Vec<_> = set.iter().map(|(name, text)| format!("{name}{text}")).collect();
            format!("tried without {}: {result}", list.join(" and "))
        })
        .collect()
    }

    fn limit_reached(&self, text: &[String]) -> Box<Problem> {
        let mut problem = self.no_solution(text);
        problem.code = Code::SolveLimitReached;
        problem.what = format!("{MAX_SOLVES} solves did not show which limits have to go");
        problem
    }

    fn still_avoidable(&self, left: &[Checked]) -> Box<Problem> {
        let children: BTreeSet<&PackageName> = left.iter().map(|c| &c.child).collect();
        let entries: Vec<_> = children
            .into_iter()
            .map(|name| {
                let r = self.restored(name);
                let version = if r.specifier.is_empty() { "*" } else { r.specifier.as_str() };
                match r.extras.as_slice() {
                    [] => format!("`{} = \"{version}\"`", r.name),
                    extras => format!("`{} = {{ version = \"{version}\", extras = {extras:?} }}`", r.name),
                }
            })
            .collect();
        Problem::new(
            Code::SolveLimitReached,
            format!("{MAX_SOLVES} solves did not settle the environment: requirements that can be met are not"),
            left.iter()
                .map(|c| {
                    let extras: Vec<_> = c.declared.extras.iter().map(String::as_str).collect();
                    let extras = if extras.is_empty() { String::new() } else { format!("[{}]", extras.join(",")) };
                    let parent = format!("{} {}", c.parent, c.parent_version);
                    format!("{} asks for {}{extras}{}, selected is {}", parent.trim_end(), c.child, c.declared.limits.text, c.using)
                })
                .collect(),
            left.iter().find_map(|c| self.input.top(&c.child).next()).map(|t| t.at.clone()),
            format!("state in [pypi-dependencies] of pixi.retread.toml: {}", entries.join(", ")),
        )
    }
}

/// A requirement that only limits the version.
fn limit(name: &PackageName, specifier: String, at: &Location) -> Requirement {
    Requirement {
        name: name.clone(),
        extras: Vec::new(),
        specifier,
        marker: None,
        source: Source::Registry { index: None },
        at: at.clone(),
    }
}

/// `name<version` for every package with a release that was passed over.
fn below_texts(below: &Below) -> Vec<String> {
    below.iter().filter_map(|(name, list)| Some(format!("{name}{}", less_than(&list.last()?.version)))).collect()
}

/// PEP 440 has no `<` for a version with a local part such as `+cu128`.
fn less_than(version: &str) -> String {
    format!("<{}", version.split('+').next().unwrap_or(version))
}

/// Who asks for a requirement that detection added.
fn detected_at(r: &Requirement) -> String {
    format!("detection ({})", place(&r.at))
}

fn lost_extras(c: &Checked, overrides: &Overrides) -> bool {
    let scoped = overrides.scoped.iter().filter(|(parent, _)| parent.as_str() == c.parent).flat_map(|(_, list)| list);
    let mut replaced = overrides.everywhere.iter().chain(scoped).filter(|r| r.name == c.child).peekable();
    let kept: BTreeSet<&String> = match replaced.peek() {
        Some(_) => replaced.flat_map(|r| &r.extras).collect(),
        None => return false,
    };
    c.declared.extras.iter().any(|e| !kept.contains(e))
}

type Dist = (PackageName, BTreeSet<String>, MarkerTree, Limits);

/// Releases without any stated requirement, with the numbers of the targets they are installed on.
type Silent = BTreeMap<(PackageName, String), Vec<usize>>;

/// Whether a conda build can be installed on this system with this Python.
fn build_fits(build: &CondaBuild, subdir: &str, python: (u64, u64)) -> bool {
    // Builds ask for a minor release, so any patch release tells.
    let ours = Version::new([python.0, python.1, 99]);
    let allows = |spec: &str| limits::from_conda(spec).is_none_or(|limits| limits.contains(&ours));
    let mut asked = build.asks.iter().filter_map(|a| a.strip_prefix("python_abi ").or(a.strip_prefix("python ")));
    [subdir, "noarch"].contains(&build.subdir.as_str()) && asked.all(allows)
}

/// The limits on `child` that the newest builds of a conda-forge release for this system and Python state. None when they
/// differ, because the file on PyPI can be like any of them.
fn conda_limits(release: &CondaRelease, subdir: &str, python: (u64, u64), child: &PackageName) -> Option<Limits> {
    let name_of = |ask: &str| ask.split_whitespace().next().map(PackageName::new);
    let fits = |b: &&CondaBuild| build_fits(b, subdir, python);
    let newest = release.builds.iter().filter(fits).map(|b| b.number).max()?;
    let mut specs = release.builds.iter().filter(fits).filter(|b| b.number == newest).map(|b| b.asks.iter().find(|a| name_of(a).as_ref() == Some(child)));
    let first = specs.next()??;
    if specs.any(|other| other != Some(first)) {
        return None;
    }
    let limits = limits::from_conda(first.split_once(' ')?.1)?;
    // An upper limit of an earlier release is often lifted by a later one, a lower limit hardly ever.
    let kept = limits.iter().filter(|s| release.same || matches!(s.operator(), Operator::GreaterThan | Operator::GreaterThanEqual));
    let kept: Vec<VersionSpecifier> = kept.cloned().collect();
    (!kept.is_empty()).then(|| Limits::from_specifiers(kept.into_iter().collect()))
}

/// The values of a field in the head of a METADATA text.
fn field<'t>(metadata: &'t str, name: &str) -> impl Iterator<Item = &'t str> {
    let head = metadata.lines().take_while(|line| !line.is_empty());
    head.filter_map(move |line| Some(line.strip_prefix(name)?.strip_prefix(':')?.trim()))
}

/// The requirements of one release from the METADATA of its file for each platform. A line that only some of them have gets
/// the marker of those platforms.
fn stated(texts: &[(String, &str)]) -> Stated {
    let mut requires = BTreeSet::new();
    let mut extras = BTreeSet::new();
    for (platform, text) in texts {
        extras.extend(field(text, "Provides-Extra").map(str::to_string));
        for line in field(text, "Requires-Dist") {
            let everywhere = texts.iter().all(|(_, other)| field(other, "Requires-Dist").any(|theirs| theirs == line));
            requires.insert(match (everywhere, line.split_once(';')) {
                (true, _) => line.to_string(),
                (false, Some((what, marker))) => format!("{} ; ({}) and ({platform})", what.trim(), marker.trim()),
                (false, None) => format!("{line} ; {platform}"),
            });
        }
    }
    Stated { requires: requires.into_iter().collect(), extras }
}

/// The `Requires-Dist` lines of a METADATA text, or those that concern `names`. None when one of them is not valid.
fn requires_dist(metadata: &str, names: Option<&BTreeSet<PackageName>>) -> Option<Vec<Dist>> {
    let mut out = Vec::new();
    for text in field(metadata, "Requires-Dist") {
        let end = text.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))).unwrap_or(text.len());
        let name = PackageName::new(&text[..end]);
        if names.is_some_and(|names| !names.contains(&name)) {
            continue;
        }
        let r = pep508_rs::Requirement::<VerbatimUrl>::from_str(text).ok()?;
        let limits = match r.version_or_url {
            Some(VersionOrUrl::VersionSpecifier(s)) => Limits::from_specifiers(s),
            Some(VersionOrUrl::Url(_)) | None => Limits::none(),
        };
        out.push((name, r.extras.iter().map(ToString::to_string).collect(), r.marker, limits));
    }
    Some(out)
}

#[cfg(test)]
mod tests;
