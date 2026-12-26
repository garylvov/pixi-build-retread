//! Step 2: finds what the path and git dependencies of an environment need but the top level does not declare.
//! uv reads the metadata of an installed project itself, so its declared dependencies are not repeated. Added are the
//! entries of requirements.txt, imports whose distribution is known, and projects of the same source that are needed.
mod build;
mod imports;
mod metadata;
mod modules;
mod python;
mod requirements;
mod tree;

use crate::{
    resolve::Given,
    store::Store,
    types::{Additions, Code, Decision, Environment, Location, PackageName, Problem, Requirement, Resolution, Result, Source, Workspace},
};
use imports::{Guard, join};
use modules::{Modules, Names, Provider};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Component, Path, PathBuf},
};
use tree::{Import, Note, Project, Tree, exports};

/// Where a source tree comes from. Dependencies on several projects of one repository share it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Path(PathBuf),
    Git { url: String, rev: Option<String> },
}

/// One declared dependency on a source tree.
struct Seed {
    name: String,
    place: Place,
    /// The project folder in the tree.
    dir: String,
    extras: Vec<String>,
    editable: bool,
    /// A conda source can be a recipe without any Python project.
    conda: bool,
    at: Location,
}

struct Loaded {
    place: Place,
    commit: Option<String>,
    /// None for a file such as a wheel, whose own metadata is complete.
    tree: Option<Tree>,
}

/// One project that will be installed.
struct Member<'a> {
    source: &'a Loaded,
    tree: &'a Tree,
    project: &'a Project,
    extras: Vec<String>,
    editable: bool,
}

/// A project of the same source that a member needs.
struct Sibling<'a> {
    project: &'a Project,
    extras: Vec<String>,
    why: String,
    /// Relative to the tree.
    at: Location,
    /// The marker of the dependency.
    marker: Option<String>,
    /// The imported module, when an import is the only need.
    module: Option<String>,
}

/// The constraints of one requirements file, each with whether it was applied.
type Limits<'a> = BTreeMap<&'a PackageName, (&'a Requirement, bool)>;

pub fn detect(ws: &Workspace, env: &Environment, store: &Store) -> Result<Additions> {
    detect_with(ws, env, store, &|folder, python| build::error(store, &ws.root, folder, python))
}

/// Tells for a folder and a Python version why the project does not build.
type Build<'a> = &'a dyn Fn(&Path, &str) -> Result<Option<String>>;

fn detect_with(ws: &Workspace, env: &Environment, store: &Store, build: Build) -> Result<Additions> {
    let seeds = seeds(ws, env)?;
    if seeds.is_empty() {
        return Ok(Additions::default());
    }
    let python = python::read(env)?;
    let table = &Modules::load()?;
    let mut places: BTreeMap<&Place, &Location> = BTreeMap::new();
    for seed in &seeds {
        places.entry(&seed.place).or_insert(&seed.at);
    }
    let loaded = std::thread::scope(|scope| {
        let running: Vec<_> = places
            .into_iter()
            .map(|(place, at)| scope.spawn(move || load(ws, store, table, place, at)))
            .collect();
        running
            .into_iter()
            .map(|thread| thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .collect::<Result<Vec<Loaded>>>()
    })?;
    let top = Names {
        pypi: env.pypi.iter().map(|r| r.name.clone()).collect(),
        conda: env.conda.iter().map(|c| PackageName::new(&c.name)).collect(),
    };
    let mut detection = Detection { root: &ws.root, build, env, table, python, top, excluded: BTreeSet::new(), out: Additions::default() };
    let members = detection.members(&seeds, &loaded)?;
    let scripts = detection.scripts(&members, &loaded);
    detection.requirements_and_imports(&members, &scripts);
    Ok(detection.out)
}

/// The source tree around a path dependency.
pub struct SourceTree {
    /// Absolute, without `.` and `..`.
    pub root: PathBuf,
    /// The path dependency in the tree, empty for its root.
    pub dir: String,
}

/// A path dependency inside a repository sees all of it, so that it finds its neighbours. The workspace's own
/// repository does not count: every edit there would make every lock stale. `lockfile` uses the same tree.
pub fn source_tree(ws_root: &Path, path: &Path) -> SourceTree {
    let workspace = normalize(ws_root);
    let full = normalize(&workspace.join(path));
    let repository = full
        .ancestors()
        .take_while(|folder| !workspace.starts_with(folder))
        // `.git` is a file in a submodule.
        .find(|folder| full.is_dir() && folder.join(".git").exists());
    let inside = repository.and_then(|root| Some((root.to_owned(), full.strip_prefix(root).ok()?.to_str()?.to_owned())));
    match inside {
        Some((root, dir)) => SourceTree { root, dir },
        None => SourceTree { root: full, dir: String::new() },
    }
}

/// Removes `.` and `..` without touching the filesystem.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// `path` as seen from the folder `base`. Both are absolute and normal.
fn relative_to(base: &Path, path: &Path) -> PathBuf {
    let common = base.components().zip(path.components()).take_while(|(a, b)| a == b).count();
    let up = base.components().skip(common).map(|_| Component::ParentDir);
    up.chain(path.components().skip(common)).collect()
}

/// Drops `Missing` for the imports that turned out to be provided: by a known fact, by a dependency of a dependency or by a
/// package that conda brings.
pub fn settle_missing(env: &Environment, additions: &mut Additions, resolution: &Resolution, given: &[Given]) -> Result<()> {
    let table = Modules::load()?;
    let conda = env.conda.iter().chain(&additions.conda).chain(&resolution.conda);
    let names = Names {
        pypi: resolution.packages.iter().map(|p| &p.name).chain(given.iter().map(|(name, _)| name)).cloned().collect(),
        conda: conda.map(|c| PackageName::new(&c.name)).collect(),
    };
    additions.decisions.retain(|d| match d {
        Decision::Missing { module, .. } => {
            [module.as_str(), top_level(module)].iter().all(|name| table.provider(name, &names) != Provider::Declared)
        }
        _ => true,
    });
    Ok(())
}

/// The key of everything in a path source that detection depends on. `lockfile` uses it to see that a lock is stale.
pub fn source_key(root: &Path) -> Result<String> {
    if root.is_dir() {
        return Ok(tree::collect(root, true)?.key());
    }
    let content = std::fs::read(root).map_err(|e| {
        Problem::new(
            Code::SourceUnavailable,
            format!("cannot read the path dependency `{}`", root.display()),
            vec![e.to_string()],
            None,
            "correct the path or make the file readable".into(),
        )
    })?;
    Ok(format!("{:x}", Sha256::digest(&content)))
}

/// The path of a conda entry that is a path source, as written.
pub fn conda_path(spec: &str) -> Option<PathBuf> {
    python::conda_table(spec)?.get("path")?.as_str().map(PathBuf::from)
}

fn seeds(ws: &Workspace, env: &Environment) -> Result<Vec<Seed>> {
    // The lock holds these paths, so they stay relative to the workspace.
    let place = |path: &Path| {
        let tree = source_tree(&ws.root, path);
        (Place::Path(relative_to(&normalize(&ws.root), &tree.root)), tree.dir)
    };
    let mut seeds = Vec::new();
    for r in &env.pypi {
        let (place, dir, editable) = match &r.source {
            Source::Path { path, editable } => {
                let (place, dir) = place(path);
                (place, dir, *editable)
            }
            Source::Git { url, rev, subdirectory } => {
                let dir = folder(subdirectory.as_deref().unwrap_or(""), &r.at)?;
                (Place::Git { url: url.clone(), rev: rev.clone() }, dir, false)
            }
            Source::Registry { .. } | Source::Url { .. } => continue,
        };
        seeds.push(Seed {
            name: r.name.to_string(),
            place,
            dir,
            extras: r.extras.clone(),
            editable,
            conda: false,
            at: r.at.clone(),
        });
    }
    for c in &env.conda {
        let Some(table) = python::conda_table(&c.spec) else { continue };
        let text = |key: &str| table.get(key).and_then(|v| v.as_str()).map(str::to_owned);
        let (place, dir) = match (text("path"), text("git")) {
            (Some(path), _) => place(Path::new(&path)),
            (None, Some(url)) => {
                let dir = folder(&text("subdirectory").unwrap_or_default(), &c.at)?;
                (Place::Git { url, rev: text("rev").or(text("tag")).or(text("branch")) }, dir)
            }
            (None, None) => continue,
        };
        seeds.push(Seed {
            name: c.name.clone(),
            place,
            dir,
            extras: vec![],
            editable: false,
            conda: true,
            at: c.at.clone(),
        });
    }
    Ok(seeds)
}

fn folder(subdirectory: &str, at: &Location) -> Result<String> {
    join("", subdirectory).ok_or_else(|| {
        Problem::new(
            Code::ManifestInvalid,
            format!("the subdirectory `{subdirectory}` is outside the source"),
            vec![],
            Some(at.clone()),
            "give a path relative to the root of the repository".into(),
        )
    })
}

fn load(ws: &Workspace, store: &Store, table: &Modules, place: &Place, at: &Location) -> Result<Loaded> {
    let (root, commit) = match place {
        Place::Git { url, rev } => {
            let checkout = store.checkout(url, rev.as_deref()).map_err(|mut problem| {
                problem.at.get_or_insert_with(|| at.clone());
                problem
            })?;
            (checkout.path, Some(checkout.commit))
        }
        Place::Path(path) => (ws.root.join(path), None),
    };
    if root.is_file() {
        return Ok(Loaded { place: place.clone(), commit, tree: None });
    }
    if !root.is_dir() {
        return Err(Problem::new(
            Code::SourceUnavailable,
            format!("the path dependency `{}` does not exist", root.display()),
            vec![],
            Some(at.clone()),
            "correct the path, or fetch the submodule or folder it names".into(),
        ));
    }
    let entry = match &commit {
        Some(commit) => store.cached("scan", &tree::commit_key(commit), |dir| {
            save(dir, &tree::scan(&tree::collect(&root, false)?, table))
        })?,
        None => {
            let files = tree::collect(&root, true)?;
            store.cached("scan", &files.key(), |dir| save(dir, &tree::scan(&files, table)))?
        }
    };
    Ok(Loaded { place: place.clone(), commit, tree: Some(read_saved(&entry)?) })
}

const SAVED: &str = "scan.json";

fn save(dir: &Path, tree: &Tree) -> Result<()> {
    let file = dir.join(SAVED);
    let text = serde_json::to_vec(tree).map_err(|e| cache_problem("write", &file, e.to_string()))?;
    std::fs::write(&file, text).map_err(|e| cache_problem("write", &file, e.to_string()))
}

fn read_saved(dir: &Path) -> Result<Tree> {
    let file = dir.join(SAVED);
    let text = std::fs::read(&file).map_err(|e| cache_problem("read", &file, e.to_string()))?;
    serde_json::from_slice(&text).map_err(|e| cache_problem("read", &file, e.to_string()))
}

fn cache_problem(action: &str, file: &Path, why: String) -> Box<Problem> {
    Problem::new(
        Code::FileAccess,
        format!("cannot {action} the scan result `{}`", file.display()),
        vec![why],
        None,
        "check the free space and permissions of the cache directory, or delete this folder".into(),
    )
}

impl Loaded {
    /// A location in the tree, relative to the workspace or as `<url>@<commit>/<file>`. Never a path in the cache.
    fn at(&self, at: &Location) -> Location {
        let file = match &self.place {
            Place::Path(path) => within(path, &at.file).to_string_lossy().into_owned(),
            Place::Git { url, .. } => {
                let commit = self.commit.as_deref().unwrap_or("HEAD");
                format!("{url}@{commit}/{}", at.file)
            }
        };
        Location { file, line: at.line }
    }

    fn folder(&self, dir: &str) -> Location {
        self.at(&Location { file: dir.to_owned(), line: None })
    }

    fn problem(&self, problem: &Problem) -> Box<Problem> {
        let mut problem = problem.clone();
        problem.at = problem.at.as_ref().map(|at| self.at(at));
        Box::new(problem)
    }
}

impl<'a> Member<'a> {
    /// The dependencies that the project declares, with those of the requested extras.
    fn declared(&self) -> Vec<&'a Requirement> {
        let project = self.project;
        let mut declared: Vec<&'a Requirement> = project.dependencies.iter().collect();
        for (extra, list) in &project.extras {
            if self.extras.iter().any(|wanted| PackageName::new(wanted) == PackageName::new(extra)) {
                declared.extend(list);
            }
        }
        declared
    }

    /// The extra that would bring `module`. Only asked for modules that no requested extra brings.
    fn other_extra(&self, module: &str, table: &Modules) -> Option<&'a str> {
        let project = self.project;
        for (extra, list) in &project.extras {
            let names = Names { pypi: list.iter().map(|r| r.name.clone()).collect(), conda: BTreeSet::new() };
            if table.provider(module, &names) == Provider::Declared {
                return Some(extra);
            }
        }
        None
    }

    fn siblings(&self, detection: &Detection) -> Vec<Sibling<'a>> {
        let own = self.project.dir.as_str();
        let projects: &'a [Project] = &self.tree.projects;
        let others = || projects.iter().filter(move |p| p.dir != own);
        let mut needed = Vec::new();
        for r in self.declared().into_iter().chain(&self.project.requirements.entries) {
            // uv finds a dependency whose place the project states.
            if !matches!(r.source, Source::Registry { .. }) || self.project.uv_sources.contains(&r.name) {
                continue;
            }
            if let Some(project) = others().find(|p| p.name.as_ref() == Some(&r.name)) {
                needed.push(Sibling {
                    project,
                    extras: r.extras.clone(),
                    why: "required by".into(),
                    at: r.at.clone(),
                    marker: r.marker.clone(),
                    module: None,
                });
            }
        }
        for local in &self.project.requirements.local {
            if let Some(project) = others().find(|p| p.dir == local.dir) {
                let extras = local.extras.clone();
                let (why, at) = ("required by".into(), local.at.clone());
                needed.push(Sibling { project, extras, why, at, marker: None, module: None });
            }
        }
        let project: &'a Project = self.project;
        for import in &project.imports {
            let top = top_level(&import.module);
            let known = detection.python.standard_library.contains(top)
                || detection.table.provider(&import.module, &detection.top) == Provider::Declared;
            if import.guard != Guard::Required || import.side_folder.is_some() || known {
                continue;
            }
            let mut exporting = others().filter(|p| exports(&p.exported, top, import.part.as_deref()));
            // With two candidates the import stays unknown and is reported.
            if let (Some(project), None) = (exporting.next(), exporting.next()) {
                let module = shown_module(import);
                let why = format!("`{module}` is imported by");
                needed.push(Sibling { project, extras: vec![], why, at: import.at.clone(), marker: None, module: Some(module) });
            }
        }
        needed
    }
}

/// `path.join("")` would add a slash at the end, and the workspace itself is `.`.
fn within(path: &Path, file: &str) -> PathBuf {
    match (path.as_os_str().is_empty(), file.is_empty()) {
        (true, true) => PathBuf::from("."),
        (false, true) => path.to_owned(),
        _ => path.join(file),
    }
}

/// `space.part` for an import from a namespace package.
fn shown_module(import: &Import) -> String {
    match &import.part {
        Some(part) => format!("{}.{part}", top_level(&import.module)),
        None => import.module.clone(),
    }
}

fn top_level(module: &str) -> &str {
    module.split('.').next().unwrap_or(module)
}

struct Detection<'e> {
    root: &'e Path,
    build: Build<'e>,
    env: &'e Environment,
    table: &'e Modules,
    python: python::Python,
    top: Names,
    /// Imported modules of projects that the environment's Python cannot install. They are reported once.
    excluded: BTreeSet<String>,
    out: Additions,
}

impl Detection<'_> {
    fn skip(&mut self, subject: impl Into<String>, reason: impl Into<String>, at: Location) {
        self.out.decisions.push(Decision::Skipped { subject: subject.into(), reason: reason.into(), at });
    }

    fn note(&mut self, source: &Loaded, note: &Note) {
        self.skip(note.subject.clone(), note.reason.clone(), source.at(&note.at));
    }

    /// The declared projects and every project of their sources that they need. The needed ones are added.
    fn members<'a>(&mut self, seeds: &[Seed], loaded: &'a [Loaded]) -> Result<Vec<Member<'a>>> {
        let mut queue = VecDeque::new();
        for seed in seeds {
            let Some(source) = loaded.iter().find(|l| l.place == seed.place) else { continue };
            let Some(tree) = &source.tree else {
                self.skip(seed.name.clone(), "it is a file, whose own metadata lists its dependencies", seed.at.clone());
                continue;
            };
            if let Some(problem) = tree.broken.get(&seed.dir) {
                return Err(source.problem(problem));
            }
            match tree.projects.iter().find(|p| p.dir == seed.dir) {
                Some(project) => {
                    if let (Place::Path(path), false, false) = (&source.place, seed.conda, project.states_build)
                        && let Some(reason) = (self.build)(&self.root.join(within(path, &project.dir)), &self.python.minor())?
                    {
                        let package = PackageName::new(&seed.name);
                        self.out.not_installed.push(package.clone());
                        self.out.decisions.push(Decision::NotInstalled { package, reason, at: seed.at.clone() });
                    }
                    let (extras, editable) = (seed.extras.clone(), seed.editable);
                    queue.push_back(Member { source, tree, project, extras, editable });
                }
                None if seed.conda => {
                    self.skip(seed.name.clone(), "this conda source has no Python project to scan", seed.at.clone());
                }
                None => return Err(no_project(seed, source, tree)),
            }
        }

        let mut members: Vec<Member<'a>> = Vec::new();
        while let Some(mut member) = queue.pop_front() {
            let known = members
                .iter()
                .position(|m| m.source.place == member.source.place && m.project.dir == member.project.dir);
            if let Some(index) = known {
                let known = members.remove(index);
                let more = member.extras.iter().any(|extra| !known.extras.contains(extra));
                if !more {
                    members.insert(index, known);
                    continue;
                }
                // More extras can need more projects, so the member is looked at again with all of them.
                member.extras.extend(known.extras);
                member.extras.sort();
                member.extras.dedup();
            }
            self.siblings(&member, &mut queue)?;
            members.push(member);
        }
        self.whole_trees(&members, loaded);
        Ok(members)
    }

    fn siblings<'a>(&mut self, member: &Member<'a>, queue: &mut VecDeque<Member<'a>>) -> Result<()> {
        for Sibling { project, extras, why, at, marker, module } in member.siblings(self) {
            let at = member.source.at(&at);
            let Some(name) = &project.name else {
                self.skip(
                    format!("project `{}`", project.dir),
                    "it is needed, but its files do not state its name literally; add it to pixi.toml",
                    at,
                );
                continue;
            };
            if self.table.is_declared(name, &self.top) {
                continue;
            }
            let requires = project.requires_python.as_deref().filter(|requires| !self.python.satisfies(requires));
            if let Some(requires) = requires {
                let versions = format!("requires Python {requires}, and this environment has {}", self.python.spec);
                if let Some(module) = module {
                    if self.excluded.insert(module.clone()) {
                        self.skip(name.to_string(), format!("`{module}` is imported, but its project in the same source {versions}"), at);
                    }
                    continue;
                }
                // With a marker the need can be for another Python, which uv decides.
                if marker.is_none() {
                    return Err(Problem::new(
                        Code::PythonExcluded,
                        format!("`{name}` cannot be installed: it {versions}"),
                        vec![format!("{why} {}", shown_project(member.project))],
                        Some(at),
                        "use a Python version that both allow, or remove the dependency that needs it".into(),
                    ));
                }
            }
            // A project that cannot load here is of no use: Isaac Lab, for example, is only there when pixi.toml names it.
            if let Some(module) = &module
                && let Some(needs) = self.cannot_load(project, module)
            {
                if self.excluded.insert(module.clone()) {
                    let reason = format!("`{module}` is imported, but its project in the same source cannot load here: it needs `{needs}`, which pixi.toml does not name for this environment");
                    self.skip(name.to_string(), reason, at);
                }
                continue;
            }
            // A project that only an import asks for is left out when it cannot be installed. One in a git repository is not
            // tried: a build would write into the shared checkout.
            if let (Some(module), Place::Path(path)) = (&module, &member.source.place) {
                let folder = self.root.join(within(path, &project.dir));
                if self.excluded.contains(module) {
                    continue;
                }
                if build::has_native_code(&folder)
                    && let Some(error) = (self.build)(&folder, &self.python.minor())?
                {
                    self.excluded.insert(module.clone());
                    let reason = format!("it is imported, and its project `{name}` in the same source does not build, so it is left out: {error}");
                    let folder = within(path, &project.dir);
                    let fix = format!("make `{}` build and add `{name}` to pixi.toml, or ignore this if you do not need it here", folder.display());
                    self.out.decisions.push(Decision::Missing { module: module.clone(), reason, fix, at });
                    continue;
                }
            }
            let source = match &member.source.place {
                Place::Path(path) => Source::Path { path: within(path, &project.dir), editable: member.editable },
                Place::Git { url, .. } => Source::Git {
                    url: url.clone(),
                    rev: member.source.commit.clone(),
                    subdirectory: (!project.dir.is_empty()).then(|| project.dir.clone()),
                },
            };
            let requirement = Requirement {
                name: name.clone(),
                extras: extras.clone(),
                specifier: String::new(),
                marker,
                source,
                at,
            };
            self.add(requirement, format!("{why} {} and part of the same source", shown_project(member.project)));
            let (source, tree, editable) = (member.source, member.tree, member.editable);
            queue.push_back(Member { source, tree, project, extras, editable });
        }
        Ok(())
    }

    /// A module that `project` needs as soon as `module` is imported, and that only the user can choose to have.
    fn cannot_load(&self, project: &Project, module: &str) -> Option<String> {
        let top = top_level(module);
        let needs = project.loads.iter().filter(|(name, _)| *name == top || *name == module).flat_map(|(_, needs)| needs);
        let mut names = self.top.clone();
        names.pypi.extend(project.dependencies.iter().map(|r| r.name.clone()));
        needs.map(|need| top_level(need)).find(|need| matches!(self.table.provider(need, &names), Provider::Choice(_))).map(str::to_owned)
    }

    /// The files outside every project that import a project of this environment. Only for sources on disk: a git dependency is
    /// used as a library, and nobody runs its scripts.
    fn scripts<'a>(&mut self, members: &[Member<'a>], loaded: &'a [Loaded]) -> Vec<Member<'a>> {
        let mut out = Vec::new();
        for source in loaded.iter().filter(|source| matches!(source.place, Place::Path(_))) {
            let Some(tree) = &source.tree else { continue };
            let here = members.iter().filter(|m| m.source.place == source.place);
            let exported: BTreeSet<&str> = here.flat_map(|m| m.project.exported.iter().map(String::as_str)).collect();
            let uses = |i: &Import| i.guard == Guard::Required && exports(&exported, &i.module, i.part.as_deref());
            let (used, unused): (Vec<_>, Vec<_>) = tree.scripts.iter().partition(|script| script.imports.iter().any(uses));
            out.extend(used.into_iter().map(|project| Member { source, tree, project, extras: vec![], editable: false }));
            if let Some(first) = unused.first() {
                let imports = unused.iter().flat_map(|script| &script.imports).filter(|i| i.guard == Guard::Required);
                let modules: BTreeSet<String> = imports
                    .filter(|i| !self.python.standard_library.contains(top_level(&i.module)))
                    .map(shown_module)
                    .collect();
                let files: Vec<&str> = unused.iter().map(|script| script.dir.as_str()).collect();
                let reason = format!(
                    "{} Python files outside every project import none of the projects used here; add to pixi.toml what you need \
                     of {} for {}",
                    unused.len(),
                    modules.into_iter().collect::<Vec<_>>().join(", "),
                    files.join(", ")
                );
                self.skip("other scripts in the same source", reason, source.folder(&first.dir));
            }
        }
        out
    }

    fn whole_trees(&mut self, members: &[Member], loaded: &[Loaded]) {
        for source in loaded {
            let Some(tree) = &source.tree else { continue };
            for note in &tree.notes {
                self.note(source, note);
            }
            let dirs = tree.projects.iter().map(|p| p.dir.as_str()).chain(tree.broken.keys().map(String::as_str));
            let unused: Vec<&str> = dirs
                .filter(|dir| !members.iter().any(|m| m.source.place == source.place && m.project.dir == *dir))
                .map(|dir| if dir.is_empty() { "the root folder" } else { dir })
                .collect();
            if !unused.is_empty() {
                let list = unused.join(", ");
                let reason = format!("nothing that is installed needs them; add to pixi.toml what you want of {list}");
                self.skip("other projects in the same source", reason, source.folder(""));
            }
        }
    }

    /// Records an addition. Entries for one package are merged when they differ only in version and extras.
    fn add(&mut self, requirement: Requirement, reason: String) {
        let known = self
            .out
            .pypi
            .iter_mut()
            .find(|r| r.name == requirement.name && r.marker == requirement.marker);
        if let Some(known) = known {
            if known.source != requirement.source {
                let reason = format!("it is already added from another place, see {}", known.at.file);
                self.skip(requirement.name.to_string(), reason, requirement.at);
                return;
            }
            let extras: Vec<String> =
                requirement.extras.iter().filter(|extra| !known.extras.contains(extra)).cloned().collect();
            let same_version = requirement.specifier.is_empty() || requirement.specifier == known.specifier;
            if extras.is_empty() && same_version {
                return;
            }
            known.extras.extend(extras);
            if !same_version {
                known.specifier = and(&known.specifier, &requirement.specifier);
            }
        } else {
            self.out.pypi.push(requirement.clone());
        }
        self.out.decisions.push(Decision::Detected { package: requirement.name, reason, at: requirement.at });
    }

    fn requirements_and_imports(&mut self, members: &[Member], scripts: &[Member]) {
        let mut names = self.top.clone();
        let mut installed: BTreeSet<&str> = BTreeSet::new();
        let mut declared: BTreeMap<&PackageName, (&Member, &Requirement)> = BTreeMap::new();
        for member in members {
            names.pypi.extend(member.project.name.clone());
            if member.project.name.as_ref().is_none_or(|name| !self.out.not_installed.contains(name)) {
                installed.extend(member.project.exported.iter().map(String::as_str));
            }
            for r in member.declared() {
                names.pypi.insert(r.name.clone());
                declared.entry(&r.name).or_insert((member, r));
            }
        }
        for (member, kind) in members.iter().map(|m| (m, "project")).chain(scripts.iter().map(|s| (s, "script"))) {
            self.read(member, kind);
        }
        // All requirements files come first, because one project's file can provide what another one imports.
        let mut all_limits: Vec<Limits> = Vec::new();
        for member in members {
            for note in member.project.notes.iter().chain(&member.project.requirements.notes) {
                self.note(member.source, note);
            }
            let mut limits: Limits =
                member.project.requirements.constraints.iter().map(|c| (&c.name, (c, false))).collect();
            self.requirements_file(member, members, &declared, &mut names, &mut limits);
            all_limits.push(limits);
        }
        for (member, mut limits) in members.iter().zip(all_limits) {
            self.imports(member, &installed, &mut names, &mut limits);
            self.unused_constraints(member, &limits);
        }
        for script in scripts {
            for note in &script.project.notes {
                self.note(script.source, note);
            }
            self.imports(script, &installed, &mut names, &mut Limits::new());
        }
    }

    fn read(&mut self, member: &Member, kind: &str) {
        let project = member.project;
        let mut what = match project.files {
            1 => "1 Python file".to_owned(),
            files => format!("{files} Python files"),
        };
        if !project.exported.is_empty() {
            let modules: Vec<&str> = project.exported.iter().map(String::as_str).collect();
            what.push_str(&format!(", which provide {}", modules.join(", ")));
        }
        if !project.requirements.files.is_empty() {
            let files: Vec<&str> = project.requirements.files.iter().map(String::as_str).collect();
            what.push_str(&format!("; {}", files.join(", ")));
        }
        if !project.reached.is_empty() {
            let reached = project.reached.join(", ");
            what.push_str(&format!("; also the files its code reaches through sys.path or beside its own: {reached}"));
        }
        let subject = format!("{kind} {}", shown_project(project));
        self.out.decisions.push(Decision::Read { subject, what, at: member.source.folder(&project.dir) });
    }

    fn requirements_file(
        &mut self,
        member: &Member,
        members: &[Member],
        declared: &BTreeMap<&PackageName, (&Member, &Requirement)>,
        names: &mut Names,
        limits: &mut Limits,
    ) {
        let file = &member.project.requirements;
        let indexes: String = file.indexes.iter().map(|i| format!("; its index {} is added too", i.url)).collect();
        let mut added = false;
        for r in &file.entries {
            let at = member.source.at(&r.at);
            // The top level wins, and a project of the same source is already added.
            let is_member = members.iter().any(|m| m.project.name.as_ref() == Some(&r.name));
            if is_member || self.table.is_declared(&r.name, &self.top) {
                continue;
            }
            if let Some((owner, known)) = declared.get(&r.name) {
                if known.source != r.source || !r.specifier.is_empty() && known.specifier != r.specifier {
                    let place = owner.source.at(&known.at).file;
                    let reason = format!("the project metadata in {place} declares `{}`, which is used", shown(known));
                    self.skip(shown(r), reason, at);
                }
                continue;
            }
            let mut r = Requirement { at, ..r.clone() };
            limit(&mut r, limits);
            names.pypi.insert(r.name.clone());
            self.add(r, format!("listed in requirements.txt{indexes}"));
            added = true;
        }
        for index in &file.indexes {
            let same = |known: &String| known.trim_end_matches('/') == index.url.trim_end_matches('/');
            if self.env.extra_indexes.iter().chain(&self.out.extra_indexes).any(same) {
                continue;
            }
            if added {
                self.out.extra_indexes.push(index.url.clone());
            } else {
                self.skip(
                    format!("package index {}", index.url),
                    "no package of this requirements file is added; if you need the index, add it to extra-index-urls in pixi.toml",
                    member.source.at(&index.at),
                );
            }
        }
    }

    fn imports(&mut self, member: &Member, installed: &BTreeSet<&str>, names: &mut Names, limits: &mut Limits) {
        let mut needed: BTreeMap<(&str, Option<&str>), &Import> = BTreeMap::new();
        let mut optional: BTreeMap<(&str, Option<&str>), &Import> = BTreeMap::new();
        let mut side: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for import in &member.project.imports {
            let module = import.module.as_str();
            let key = (module, import.part.as_deref());
            let available = |module: &str, part: Option<&str>| {
                let top = top_level(module);
                top == "__main__"
                    || self.python.standard_library.contains(top)
                    || exports(installed, module, part)
                    || self.table.provider(module, names) == Provider::Declared
            };
            if available(module, import.part.as_deref()) || self.excluded.contains(&shown_module(import)) {
                continue;
            }
            if let Some(folder) = &import.side_folder {
                side.entry(folder.as_str()).or_default().insert(module);
                continue;
            }
            match &import.guard {
                Guard::Required => {
                    needed.insert(key, import);
                }
                Guard::Optional => {
                    optional.entry(key).or_insert(import);
                }
                Guard::Fallback { instead_of } => {
                    if !instead_of.iter().all(|module| available(module, None)) {
                        needed.entry(key).or_insert(import);
                    }
                }
            }
        }

        for (module, (file, at)) in &member.project.local {
            self.out.decisions.push(Decision::Local { module: module.clone(), file: file.clone(), at: member.source.at(at) });
        }
        for (&(module, _), import) in &needed {
            let at = member.source.at(&import.at);
            let provider = self.table.provider(module, names);
            if provider == Provider::Declared {
                // An import before this one added the same distribution.
                continue;
            }
            if let Some(extra) = member.other_extra(module, self.table) {
                let reason = format!("it belongs to the extra `{extra}`, which is not requested; request it in pixi.toml if you need it");
                self.skip(module, reason, at);
                continue;
            }
            let hint = match &import.local {
                Some(local) => format!(". This source has {} too, so it can also be that one", local.file),
                None => String::new(),
            };
            let write = match provider {
                Provider::Known(name) => {
                    let mut r = Requirement {
                        name,
                        extras: vec![],
                        specifier: String::new(),
                        marker: None,
                        source: Source::Registry { index: None },
                        at,
                    };
                    limit(&mut r, limits);
                    names.pypi.insert(r.name.clone());
                    self.add(r, format!("imported as `{module}`{hint}"));
                    continue;
                }
                Provider::Unknown if import.local.as_ref().is_some_and(|local| local.importable) => {
                    let file = import.local.as_ref().map(|local| local.file.clone()).unwrap_or_default();
                    self.out.decisions.push(Decision::Local { module: shown_module(import), file, at });
                    continue;
                }
                Provider::Choice(providers) => format!("the one you want of {}", providers.join(", ")),
                Provider::Declared | Provider::Unknown => "`<the package that provides it> = \"*\"`".to_owned(),
            };
            let reason = format!("it is imported, but no package of the environment provides it{hint}");
            let fix = format!("write {write} under [pypi-dependencies] in pixi.toml");
            self.out.decisions.push(Decision::Missing { module: shown_module(import), reason, fix, at });
        }
        for (key, import) in &optional {
            if !needed.contains_key(key) {
                let reason = "it is an optional import; add its package to pixi.toml if you need it";
                self.skip(shown_module(import), reason, member.source.at(&import.at));
            }
        }
        for (folder, modules) in side {
            let list = modules.into_iter().collect::<Vec<_>>().join(", ");
            let reason = format!("this is not part of the installed project; add to pixi.toml what you need of {list}");
            self.skip(format!("imports in {folder}"), reason, member.source.folder(folder));
        }
    }

    fn unused_constraints(&mut self, member: &Member, limits: &Limits) {
        let mut files: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for (constraint, used) in limits.values() {
            if !*used && !self.table.is_declared(&constraint.name, &self.top) {
                files.entry(constraint.at.file.as_str()).or_default().push(shown(constraint));
            }
        }
        for (file, list) in files {
            let list = list.join(", ");
            let reason = format!("they limit packages that detection does not add; add to pixi.toml what you need of {list}");
            self.skip("constraints", reason, member.source.folder(file));
        }
    }
}

/// Applies the constraint of a requirements file to a package that is added.
fn limit(requirement: &mut Requirement, limits: &mut Limits) {
    let Some((constraint, used)) = limits.get_mut(&requirement.name) else { return };
    let registry = |r: &Requirement| matches!(r.source, Source::Registry { .. });
    if constraint.marker.is_none() && registry(constraint) && registry(requirement) {
        requirement.specifier = and(&requirement.specifier, &constraint.specifier);
        *used = true;
    }
}

fn and(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_owned(),
        (_, true) => a.to_owned(),
        _ => format!("{a}, {b}"),
    }
}

fn shown(r: &Requirement) -> String {
    match &r.source {
        Source::Registry { .. } => format!("{}{}", r.name, r.specifier),
        Source::Url { url } | Source::Git { url, .. } => format!("{} @ {url}", r.name),
        Source::Path { path, .. } => format!("{} @ {}", r.name, path.display()),
    }
}

fn shown_project(project: &Project) -> &str {
    project.name.as_ref().map_or(project.dir.as_str(), PackageName::as_str)
}

fn no_project(seed: &Seed, source: &Loaded, tree: &Tree) -> Box<Problem> {
    let place = if seed.dir.is_empty() { "the root of its source".to_owned() } else { format!("`{}`", seed.dir) };
    let dirs: Vec<String> = match &source.place {
        // `path` is written from the workspace.
        Place::Path(path) => tree.projects.iter().map(|p| within(path, &p.dir).display().to_string()).collect(),
        Place::Git { .. } => tree.projects.iter().map(|p| p.dir.clone()).collect(),
    };
    let (why, fix) = match (&seed.place, dirs.is_empty()) {
        (_, true) => (vec![], "depend on a source that has a pyproject.toml, setup.cfg or setup.py"),
        (place, false) => {
            let fix = match place {
                Place::Path(_) => "let `path` name one of these folders",
                Place::Git { .. } => "add `subdirectory = \"...\"` with one of these folders",
            };
            (vec![format!("the source has Python projects in: {}", dirs.join(", "))], fix)
        }
    };
    Problem::new(
        Code::SourceInvalid,
        format!("`{}`: there is no Python project in {place}", seed.name),
        why,
        Some(seed.at.clone()),
        fix.into(),
    )
}

#[cfg(test)]
mod tests;
