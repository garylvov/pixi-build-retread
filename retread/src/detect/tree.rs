//! The scan of one source tree. It depends on the content only, so environments share it through the store.
use super::{
    environment::is_environment_file,
    imports::{self, Folder, Guard, Imports, join},
    metadata::{self, Metadata},
    modules::{self, Modules, Names, Provider},
    requirements::{self, Requirements},
};
use crate::types::{Code, Location, PackageName, Problem, Requirement, Result};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
    path::Path,
};

/// Raise it when the scan of unchanged files gives a different result.
const SCAN_VERSION: &str = "16";
/// Folders whose imports are reported and not added.
const SIDE_FOLDERS: [&str; 9] =
    ["test", "tests", "doc", "docs", "example", "examples", "benchmark", "benchmarks", "scratch"];

/// The files that matter. Names are relative to the tree, with `/`.
#[derive(Debug, Default)]
pub struct Files {
    /// Python sources and compiled modules.
    pub modules: BTreeSet<String>,
    /// Python sources, project metadata, requirements files and extension.toml.
    pub texts: BTreeMap<String, String>,
    /// Folders that are git repositories of their own, such as submodules.
    pub repositories: BTreeSet<String>,
    pub notes: Vec<Note>,
    /// Notes about the whole tree, whichever of its projects are used.
    pub tree_notes: Vec<Note>,
}

/// Something that was seen and not used. The location is relative to the tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub subject: String,
    pub reason: String,
    pub at: Location,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Tree {
    pub projects: Vec<Project>,
    /// Folders with code and dependencies, and without project files: nothing there can be installed. `code_only` is set.
    pub folders: Vec<Project>,
    /// Python files outside every project, such as `scripts/train.py`, one entry per file. `dir` is the file.
    pub scripts: Vec<Project>,
    /// Folders whose project files cannot be read. Only a problem when that project is needed.
    pub broken: BTreeMap<String, Problem>,
    pub notes: Vec<Note>,
}

/// The folders below `/usr/include` and `/usr/local/include` that a setup.py names.
fn system_headers(script: &str) -> BTreeSet<String> {
    let named = ["/usr/include/", "/usr/local/include/"].into_iter().flat_map(|root| script.split(root).skip(1));
    let folder = |rest: &str| rest.split(|c: char| !(c.is_ascii_alphanumeric() || "+-._/".contains(c))).next().map(|name| name.trim_end_matches('/').to_owned());
    named.filter_map(folder).filter(|name| !name.is_empty() && !name.contains("..")).collect()
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Project {
    /// Relative to the tree, empty for its root.
    pub dir: String,
    pub name: Option<PackageName>,
    pub requires_python: Option<String>,
    pub dependencies: Vec<Requirement>,
    pub extras: BTreeMap<String, Vec<Requirement>>,
    pub uv_sources: BTreeSet<PackageName>,
    /// Modules that other projects can import once this one is installed. `space.part` for a part of a namespace package.
    pub exported: BTreeSet<String>,
    /// For each of `exported` with code here: the modules of others that Python needs as soon as it is imported.
    pub loads: BTreeMap<String, BTreeSet<String>>,
    /// How many Python files and notebooks of its own were read.
    pub files: usize,
    /// Files outside the project that its code reaches: through `sys.path`, or because they lie beside the importing file.
    /// Their imports count too.
    pub reached: Vec<String>,
    /// Imports of modules that are not the project's own, one entry per module, guard and side folder.
    pub imports: Vec<Import>,
    /// Modules that a folder on `sys.path` provides, with the file or folder there and the first import.
    pub local: BTreeMap<String, (String, Location)>,
    pub requirements: Requirements,
    /// Of requirements files that nothing includes. An import takes its package from them.
    pub unread: Vec<Requirement>,
    pub notes: Vec<Note>,
    pub states_build: bool,
    /// None when no file states it literally.
    pub version: Option<String>,
    pub build_requires: Vec<Requirement>,
    /// What setup.py cannot run without, except for files beside it, and torch in any case.
    pub build_imports: BTreeSet<String>,
    /// setup.py compiles for the GPU.
    pub builds_cuda: bool,
    /// What setup.py wants from `/usr/include`, such as `eigen3`. The environment has it in its own `include`.
    pub system_headers: BTreeSet<String>,
    /// The C++ standard that setup.py asks for, when it is older than the headers of torch allow.
    pub old_standard: Option<String>,
    /// It has no project files, so only its dependencies can be installed.
    pub code_only: bool,
    /// A folder in its `tool.uv.sources` that does not exist. Nothing can install such a project, so its dependencies are in
    /// `requirements`, where a project of the same repository can take the place of the folder.
    pub elsewhere: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Import {
    pub module: String,
    /// The second name of the import, when the first is a namespace package of this tree.
    pub part: Option<String>,
    pub guard: Guard,
    /// The folder of `SIDE_FOLDERS` that the file is in, or the file itself when it is a notebook.
    pub side_folder: Option<String>,
    /// A module of that name in this tree.
    pub local: Option<Local>,
    pub at: Location,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Local {
    pub file: String,
    /// It lies beside the importing file, or the code adds a folder to `sys.path` that could not be worked out.
    pub importable: bool,
}

/// Whether one of the `exported` modules is what an import of `module` with its second name `part` needs.
pub fn exports<S: Borrow<str> + Ord>(exported: &BTreeSet<S>, module: &str, part: Option<&str>) -> bool {
    let top = module.split('.').next().unwrap_or(module);
    exported.contains(top)
        || match part {
            Some(part) => exported.contains(format!("{top}.{part}").as_str()),
            None => {
                let start = format!("{top}.");
                let mut from = exported.range::<str, _>((Bound::Included(start.as_str()), Bound::Unbounded));
                from.next().is_some_and(|name| <S as Borrow<str>>::borrow(name).starts_with(&start))
            }
        }
}

fn is_code(file: &str) -> bool {
    file.ends_with(".py") || file.ends_with(".ipynb")
}

pub fn folder_of(file: &str) -> &str {
    file.rsplit_once('/').map_or("", |(folder, _)| folder)
}

fn below<'a>(folder: &str, file: &'a str) -> Option<&'a str> {
    if folder.is_empty() { Some(file) } else { file.strip_prefix(folder)?.strip_prefix('/') }
}

pub fn child(folder: &str, name: &str) -> String {
    if folder.is_empty() { name.to_owned() } else { format!("{folder}/{name}") }
}

/// Reads the files of a tree. `use_gitignore` is false for a checkout, where everything is tracked.
pub fn collect(root: &Path, use_gitignore: bool) -> Result<Files> {
    let seen = |name: &str, files: &mut Files, paths: &mut Vec<String>| {
        if name.ends_with(".py") {
            files.modules.insert(name.to_owned());
        }
        let base = name.rsplit('/').next().unwrap_or(name);
        // Isaac-style setup.py files read their version and dependencies from extension.toml. It only counts for the key.
        let is_metadata = metadata::FILES.contains(&base) || base == "extension.toml";
        if is_code(name) || is_metadata || is_requirements_file(name) || is_environment_file(name) {
            paths.push(name.to_owned());
        }
    };
    let unreadable = |path: &Path, why: String| {
        Problem::new(
            Code::SourceUnavailable,
            format!("cannot read `{}`", path.display()),
            vec![why],
            None,
            "make the source readable, or remove the dependency on it".into(),
        )
    };
    let mut files = Files::default();
    let mut paths = Vec::new();
    let mut gitignores = Vec::new();
    // Ignore files outside the tree and the user's own git settings would make the result depend on the machine.
    let walk = WalkBuilder::new(root)
        .standard_filters(false)
        .hidden(true)
        .git_ignore(use_gitignore)
        .require_git(false)
        .filter_entry(|entry| {
            !entry.file_type().is_some_and(|t| t.is_dir())
                || !(is_generated(entry.path(), entry.depth())
                    || entry.path().join("pyvenv.cfg").exists())
        })
        // The notes are part of the cache key, so their order must not depend on the filesystem.
        .sort_by_file_name(|a, b| a.cmp(b))
        .build();
    for entry in walk {
        let entry = entry.map_err(|e| unreadable(root, e.to_string()))?;
        let path = entry.path();
        let Ok(relative) = path.strip_prefix(root) else { continue };
        let Some(name) = relative.to_str() else {
            files.note("file name", "it is not UTF-8, so the file is not scanned", &relative.to_string_lossy());
            continue;
        };
        // `.git` is a file in a submodule.
        if !name.is_empty() && path.is_dir() && path.join(".git").exists() {
            files.repositories.insert(name.to_owned());
        }
        if use_gitignore && path.is_dir() && path.join(".gitignore").is_file() {
            gitignores.push(child(name, ".gitignore"));
        }
        if entry.path_is_symlink() && path.is_dir() && !name.is_empty() {
            files.note(name, "it is a symbolic link to a folder, which is not followed", name);
        } else if path.is_file() {
            // In a path source a compiled module is built in place on one machine, and the lock must not depend on that.
            let compiled = !use_gitignore && [".so", ".pyd"].iter().any(|end| name.ends_with(end));
            if compiled {
                files.modules.insert(name.to_owned());
            }
            seen(name, &mut files, &mut paths);
        }
    }
    if use_gitignore {
        let repositories: Vec<String> = std::iter::once(String::new()).chain(files.repositories.iter().cloned()).collect();
        for repository in repositories {
            match ignored_and_tracked(&root.join(&repository)) {
                Ok(names) => {
                    for name in names.iter().map(|name| child(&repository, name)) {
                        let mut folders = name.match_indices('/').map(|(end, _)| &name[..end]);
                        let skipped = name.split('/').any(|part| part.starts_with('.'))
                            || folders.any(|folder| is_generated(&root.join(folder), folder.split('/').count()));
                        if !skipped && root.join(&name).is_file() {
                            seen(&name, &mut files, &mut paths);
                        }
                    }
                }
                Err(why) => {
                    let subject = if repository.is_empty() { "." } else { &repository };
                    files.note(subject, &format!("git cannot list the committed files that .gitignore names, so they are not scanned: {why}"), &repository);
                }
            }
        }
    }
    if let Some(first) = files.repositories.first() {
        let list: Vec<&str> = files.repositories.iter().map(String::as_str).collect();
        let reason = format!(
            "code in other git repositories inside this one only counts for the projects there that are used: {}",
            list.join(", ")
        );
        files.tree_notes.push(Note { subject: "submodules".into(), reason, at: Location { file: first.clone(), line: None } });
    }
    if let Some(first) = gitignores.first() {
        let reason = "files that git ignores are not scanned unless they are committed; add to pixi.retread.toml what they need".to_owned();
        files.tree_notes.push(Note { subject: ".gitignore".into(), reason, at: Location { file: first.clone(), line: None } });
    }
    while let Some(name) = paths.pop() {
        if files.texts.contains_key(&name) {
            continue;
        }
        let path = root.join(&name);
        let bytes = std::fs::read(&path).map_err(|e| unreadable(&path, e.to_string()))?;
        let text = match String::from_utf8(bytes) {
            Ok(text) => text.trim_start_matches('\u{feff}').to_owned(),
            Err(_) => {
                files.note(&name, "the file is not UTF-8, so it is not scanned", &name);
                continue;
            }
        };
        let text = if name.ends_with(".ipynb") {
            match notebook(&text) {
                Ok(code) => code,
                Err(why) => {
                    files.note(&name, &format!("the notebook cannot be read, so its imports are not known: {why}"), &name);
                    continue;
                }
            }
        } else {
            text
        };
        if ![".py", ".ipynb", ".toml", ".cfg"].iter().any(|end| name.ends_with(end)) {
            paths.extend(requirements::included(&text, &name).into_iter().filter(|f| root.join(f).is_file()));
        }
        files.texts.insert(name, text);
    }
    Ok(files)
}

/// The Python code of a notebook. Lines for IPython itself become `pass`, and cells in another language are left out.
fn notebook(text: &str) -> std::result::Result<String, String> {
    let notebook: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let mut code = String::new();
    for cell in notebook["cells"].as_array().into_iter().flatten().filter(|cell| cell["cell_type"] == "code") {
        let source: String = match &cell["source"] {
            serde_json::Value::Array(lines) => lines.iter().filter_map(|line| line.as_str()).collect(),
            source => source.as_str().unwrap_or_default().to_owned(),
        };
        let magic = source.trim_start().strip_prefix("%%").map(|rest| rest.split_whitespace().next().unwrap_or_default());
        if magic.is_some_and(|name| !matches!(name, "time" | "timeit" | "capture" | "prun")) {
            continue;
        }
        for line in source.lines() {
            let start = line.trim_start();
            if start.starts_with(['%', '!', '?']) {
                code.push_str(&line[..line.len() - start.len()]);
                code.push_str("pass\n");
            } else {
                code.push_str(line);
                code.push('\n');
            }
        }
    }
    Ok(code)
}

/// Folders that tools fill, not the author.
fn is_generated(folder: &Path, depth: usize) -> bool {
    let name = folder.file_name().unwrap_or_default().to_string_lossy();
    let beside_project = || folder.parent().is_some_and(|p| metadata::FILES.iter().any(|file| p.join(file).is_file()));
    matches!(name.as_ref(), "__pycache__" | "node_modules" | "site-packages")
        || name.ends_with(".egg-info")
        || matches!(name.as_ref(), "build" | "dist") && (depth == 1 || depth > 1 && beside_project())
}

/// By name. Files that `-r` and `-c` lines name come on top.
/// The committed files below `folder` that a .gitignore names all the same. Git goes on tracking them, so they are source.
fn ignored_and_tracked(folder: &Path) -> std::result::Result<Vec<String>, String> {
    let output = std::process::Command::new("git")
        .args(["ls-files", "-z", "--cached", "--ignored", "--exclude-standard"])
        .current_dir(folder)
        .env_remove("GIT_DIR")
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        let names = String::from_utf8_lossy(&output.stdout).into_owned();
        return Ok(names.split('\0').filter(|name| !name.is_empty()).map(str::to_owned).collect());
    }
    let why = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if why.contains("not a git repository") { Ok(Vec::new()) } else { Err(why) }
}

pub fn is_requirements_file(name: &str) -> bool {
    let mut parts = name.rsplit('/');
    let base = parts.next().unwrap_or(name);
    let folder = parts.next().unwrap_or_default();
    (base.ends_with(".txt") || base.ends_with(".in"))
        && (base.contains("requirements") || base.contains("constraints") || folder == "requirements")
}

impl Files {
    fn note(&mut self, subject: &str, reason: &str, file: &str) {
        let at = Location { file: file.to_owned(), line: None };
        self.notes.push(Note { subject: subject.to_owned(), reason: reason.to_owned(), at });
    }

    /// The key of everything that the scan depends on.
    pub fn key(&self) -> String {
        let modules = self.modules.iter().map(String::as_str);
        let texts = self.texts.iter().flat_map(|(name, text)| [name.as_str(), text.as_str()]);
        let notes = self.notes.iter().chain(&self.tree_notes);
        let notes = notes.flat_map(|n| [n.subject.as_str(), n.reason.as_str(), n.at.file.as_str()]);
        let repositories = self.repositories.iter().map(String::as_str);
        let modules = modules.chain(["/repositories"]).chain(repositories);
        key(modules.chain(["/texts"]).chain(texts).chain(["/notes"]).chain(notes))
    }

    /// The names that Python can import from `root`, with whether each is a package with `__init__.py`.
    /// `counts` tells which files may make a name.
    fn importable(&self, root: &str, counts: impl Fn(&str) -> bool) -> BTreeMap<&str, bool> {
        let mut names = BTreeMap::new();
        for file in &self.modules {
            let Some(rest) = below(root, file) else { continue };
            match rest.split_once('/') {
                Some((top, _)) => {
                    let package = self.modules.contains(&child(root, &format!("{top}/__init__.py")));
                    if !top.contains(['.', '-']) && (package || counts(file)) {
                        names.insert(top, package);
                    }
                }
                None => {
                    // `name.cpython-311-x86_64-linux-gnu.so` is imported as `name`.
                    let stem = rest.split('.').next().unwrap_or(rest);
                    if counts(file) && !matches!(rest, "__init__.py" | "setup.py" | "conftest.py") {
                        names.entry(stem).or_insert(false);
                    }
                }
            }
        }
        names
    }
}

/// The cache key of the scan of one commit.
pub fn commit_key(commit: &str) -> String {
    key(["/commit", commit])
}

fn key<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut hash = Sha256::new();
    for part in [SCAN_VERSION, modules::TABLE].into_iter().chain(parts) {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

pub fn scan(files: &Files, table: &Modules) -> Tree {
    let folders: BTreeSet<&str> = files
        .texts
        .keys()
        .filter(|file| metadata::FILES.contains(&file.rsplit('/').next().unwrap_or_default()))
        .map(|file| folder_of(file))
        .collect();
    let mut found = Vec::new();
    let mut broken = BTreeMap::new();
    for dir in folders {
        match metadata::read(files, dir) {
            Ok(Some(metadata)) => found.push((dir, metadata)),
            Ok(None) => {}
            Err(problem) => {
                broken.insert(dir.to_owned(), *problem);
            }
        }
    }
    let dirs = found.iter().map(|(dir, _)| (*dir).to_owned()).chain(broken.keys().cloned()).collect();
    let scan = Scan::new(files, table, dirs);
    let mut projects = Vec::new();
    for (dir, metadata) in found {
        match scan.project(dir, metadata, false) {
            Ok(project) => projects.push(project),
            Err(problem) => {
                broken.insert(dir.to_owned(), *problem);
            }
        }
    }
    let mut folders = Vec::new();
    for dir in scan.code_folders() {
        match scan.project(&dir, Metadata::default(), true) {
            Ok(project) => folders.push(project),
            Err(problem) => {
                broken.insert(dir, *problem);
            }
        }
    }
    let scripts = scan.scripts();
    Tree { projects, folders, scripts, broken, notes: files.tree_notes.clone() }
}

struct Scan<'a> {
    files: &'a Files,
    table: &'a Modules,
    /// The folders of the projects.
    dirs: BTreeSet<String>,
    parsed: BTreeMap<&'a str, std::result::Result<Imports, (usize, String)>>,
    /// The files that make a module: `foo` for `a/foo.py` and `a/foo/__init__.py`.
    places: BTreeMap<&'a str, Vec<&'a str>>,
    /// The names that Python can import from each folder.
    importable: BTreeMap<&'a str, BTreeSet<&'a str>>,
    /// Folders without `__init__.py` that hold packages.
    namespaces: BTreeSet<&'a str>,
}

/// A folder that code adds to `sys.path`.
struct Added<'a> {
    /// None when the code does not state it literally.
    folder: Option<String>,
    /// Set when a function adds it: other files cannot count on it.
    only_file: Option<&'a str>,
    /// Set when code in a side folder adds it.
    only_side: Option<String>,
}

impl Added<'_> {
    fn applies(&self, file: &str, side: &Option<String>) -> bool {
        self.only_file.is_none_or(|only| only == file) && (self.only_side.is_none() || self.only_side == *side)
    }
}

/// What the files of one project import.
struct Found {
    imports: Vec<Import>,
    local: BTreeMap<String, (String, Location)>,
    reached: Vec<String>,
    notes: Vec<Note>,
}

impl<'a> Scan<'a> {
    fn new(files: &'a Files, table: &'a Modules, dirs: BTreeSet<String>) -> Self {
        let code = files.texts.iter().filter(|(file, _)| is_code(file));
        let parsed = code.map(|(file, text)| (file.as_str(), imports::scan(text, file))).collect();
        let mut places: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        let mut importable: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        let mut namespaces = BTreeSet::new();
        for file in &files.modules {
            let (mut folder, base) = (folder_of(file), file.rsplit('/').next().unwrap_or(file));
            if !matches!(base, "__init__.py" | "setup.py" | "conftest.py") {
                // `name.cpython-311-x86_64-linux-gnu.so` is imported as `name`.
                importable.entry(folder).or_default().insert(base.split('.').next().unwrap_or(base));
            }
            while !folder.is_empty() {
                let name = folder.rsplit('/').next().unwrap_or(folder);
                folder = folder_of(folder);
                if !name.contains(['.', '-']) && !importable.entry(folder).or_default().insert(name) {
                    // The folders above are known too.
                    break;
                }
            }
            let Some(stem) = file.strip_suffix(".py") else { continue };
            let module = match stem.strip_suffix("/__init__") {
                Some(package) => {
                    let around = folder_of(package);
                    if !around.is_empty() && !files.modules.contains(&child(around, "__init__.py")) {
                        namespaces.insert(around.rsplit('/').next().unwrap_or(around));
                    }
                    package
                }
                None => stem,
            };
            let name = module.rsplit('/').next().unwrap_or(module);
            if !matches!(name, "__init__" | "setup" | "conftest") {
                places.entry(name).or_default().push(file);
            }
        }
        Self { files, table, dirs, parsed, places, importable, namespaces }
    }

    /// The innermost project around a file, in the same git repository.
    fn project_of<'f>(&self, file: &'f str) -> Option<&'f str> {
        let mut folder = folder_of(file);
        loop {
            if self.dirs.contains(folder) {
                return Some(folder);
            }
            if folder.is_empty() || self.files.repositories.contains(folder) {
                return None;
            }
            folder = folder_of(folder);
        }
    }

    fn in_submodule(&self, file: &str) -> bool {
        self.files.repositories.iter().any(|repository| below(repository, file).is_some())
    }

    /// Whether the table of known modules has it.
    fn is_known(&self, module: &str) -> bool {
        let nothing = Names { pypi: BTreeSet::new(), conda: BTreeSet::new() };
        self.table.provider(self.table.key(module), &nothing) != Provider::Unknown
    }

    /// The file that makes `folder` provide the module `top`.
    fn module_file(&self, folder: &str, top: &str) -> Option<&'a str> {
        [format!("{top}.py"), format!("{top}/__init__.py")]
            .iter()
            .find_map(|name| self.files.modules.get(&child(folder, name)))
            .map(String::as_str)
    }

    /// The modules from outside `roots` that `import name` needs: follows the imports that run at once, file by file.
    fn loads(&self, roots: &[String], name: &str) -> BTreeSet<String> {
        let mut outside = BTreeSet::new();
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut files: Vec<&str> = roots.iter().flat_map(|root| self.files_of(root, name)).collect();
        while let Some(file) = files.pop() {
            let Some((_, Ok(scanned))) = self.parsed.get_key_value(file).filter(|_| seen.insert(file)) else { continue };
            for (dots, module) in &scanned.at_load {
                if *dots > 0 {
                    let folder = (1..*dots).fold(folder_of(file), |folder, _| folder_of(folder));
                    files.extend(self.files_of(folder, module));
                    continue;
                }
                let own: Vec<&str> = roots.iter().flat_map(|root| self.files_of(root, module)).collect();
                if own.is_empty() {
                    outside.insert(module.clone());
                }
                files.extend(own);
            }
        }
        outside
    }

    /// The files that Python runs for the dotted `module` below `folder`: every `__init__.py` on the way, and the last one.
    fn files_of(&self, folder: &str, module: &str) -> Vec<&'a str> {
        let mut out = Vec::new();
        let mut folder = folder.to_owned();
        for part in module.split('.') {
            out.extend(self.module_file(&folder, part));
            folder = child(&folder, part);
        }
        out
    }

    /// All code of the module `top` in `folder`, without its tests and examples.
    fn code_of(&self, folder: &str, top: &str) -> Vec<&'a str> {
        let package = child(folder, top);
        let start = format!("{package}/");
        let inside = self.parsed.range::<str, _>((Bound::Included(start.as_str()), Bound::Unbounded)).map(|(file, _)| *file);
        let inside = inside.take_while(|file| file.starts_with(&start)).filter(|file| side_folder(&package, file).is_none());
        let file = self.parsed.get_key_value(format!("{package}.py").as_str()).map(|(file, _)| *file);
        file.into_iter().chain(inside).collect()
    }

    /// Outside every project, and in this repository.
    fn is_outside(&self, file: &str) -> bool {
        self.project_of(file).is_none() && !self.in_submodule(file)
    }

    /// The folders outside every project that state dependencies, and the root when nothing else says what the tree is.
    fn code_folders(&self) -> BTreeSet<String> {
        let texts = self.files.texts.keys().filter(|file| self.is_outside(file) && side_folder("", file).is_none());
        let states = |file: &str| is_environment_file(file) || file.rsplit('/').next() == Some("requirements.txt");
        let mut out: BTreeSet<String> = texts.clone().filter(|file| states(file)).map(|file| folder_of(file).to_owned()).collect();
        if out.is_empty() && self.dirs.iter().all(|dir| self.in_submodule(&child(dir, "setup.py"))) && texts.clone().any(|file| is_code(file)) {
            out.insert(String::new());
        }
        out
    }

    fn scripts(&self) -> Vec<Project> {
        // Folders of the tree look like modules when a script runs from the root of the tree.
        let is_folder = |top: &str| self.importable.get("").is_some_and(|names| names.contains(top));
        let mut out = Vec::new();
        for &script in self.parsed.keys().filter(|file| self.is_outside(file) && side_folder("", file).is_none()) {
            // Python looks for modules in the folder of the script first.
            let first = Added { folder: Some(folder_of(script).to_owned()), only_file: None, only_side: None };
            let mut found = self.imports_of("", BTreeSet::from([script]), vec![first], &BTreeSet::new());
            found.imports.retain(|import| {
                let top = import.module.split('.').next().unwrap_or_default();
                !is_folder(top) || self.is_known(&import.module)
            });
            if !found.imports.is_empty() || !found.notes.is_empty() {
                let Found { imports, local, reached, notes } = found;
                out.push(Project { dir: script.to_owned(), files: 1, reached, imports, local, notes, ..Project::default() });
            }
        }
        out
    }

    /// The modules below the folder `name` in `root` when that is a namespace package: `name.part` for each.
    fn parts(&self, root: &str, name: &str, counts: &impl Fn(&str) -> bool) -> Vec<String> {
        let space = child(root, name);
        if !self.namespaces.contains(name) || self.module_file(root, name).is_some() {
            return Vec::new();
        }
        let packages = |part: &str| self.files.modules.contains(&child(&space, &format!("{part}/__init__.py")));
        let parts = self.files.importable(&space, counts);
        if !parts.keys().any(|part| packages(part)) {
            return Vec::new();
        }
        parts.into_keys().map(|part| format!("{name}.{part}")).collect()
    }

    fn project(&self, dir: &str, metadata: Metadata, code_only: bool) -> Result<Project> {
        let files = self.files;
        let owns = |file: &str| match code_only {
            true => self.is_outside(file) && below(dir, file).is_some(),
            false => self.project_of(file) == Some(dir),
        };
        let src = child(dir, "src");
        let has_src = files.modules.iter().any(|f| below(&src, f).is_some() && owns(f))
            && !files.modules.contains(&child(&src, "__init__.py"));
        let stated: Vec<String> = metadata.roots.iter().filter(|root| root.as_str() != dir).cloned().collect();
        let states_dir = metadata.roots.iter().any(|root| root == dir);
        let mut roots = if stated.is_empty() && has_src { vec![src] } else { stated };
        if roots.is_empty() || states_dir {
            roots.push(dir.to_owned());
        }

        let mut own: BTreeSet<String> = metadata.modules.clone();
        let mut exported = own.clone();
        if let Some(name) = &metadata.name {
            own.insert(name.as_str().replace('-', "_"));
        }
        for root in &roots {
            for (name, package) in files.importable(root, owns) {
                let parts = self.parts(root, name, &owns);
                if !parts.is_empty() && !SIDE_FOLDERS.contains(&name) {
                    // Another project can hold the other parts.
                    own.remove(name);
                    exported.remove(name);
                    own.extend(parts.iter().cloned());
                    exported.extend(parts);
                    continue;
                }
                // The root of a flat layout also holds scripts and folders that are not installed.
                let installed = root != dir || package || metadata.name.as_ref() == Some(&PackageName::new(name));
                if installed && !SIDE_FOLDERS.contains(&name) {
                    exported.insert(name.to_owned());
                }
                own.insert(name.to_owned());
            }
        }

        let mut notes = metadata.notes;
        notes.extend(files.notes.iter().filter(|note| owns(&note.at.file)).cloned());
        // The imports of setup.py are needed to build, and the build installs them itself.
        let build_script = child(dir, "setup.py");
        let python: BTreeSet<&str> =
            self.parsed.keys().copied().filter(|file| owns(file) && **file != *build_script).collect();
        let count = python.len();
        // `try: import torch` ends the build too when torch is missing: such a setup.py has nothing to build without it.
        let mut build_imports = BTreeSet::new();
        if let Some(Ok(script)) = self.parsed.get(build_script.as_str()) {
            let needed = script.at_load.iter().filter(|(dots, _)| *dots == 0).map(|(_, module)| module.as_str());
            let torch = script.imports.iter().map(|import| import.module.as_str()).filter(|module| module.split('.').next() == Some("torch"));
            let here = |top: &str| self.importable.get(dir).is_some_and(|names| names.contains(top));
            let tops = needed.chain(torch).filter_map(|module| module.split('.').next());
            build_imports.extend(tops.filter(|top| !here(top)).map(str::to_owned));
        }
        let script = files.texts.get(&build_script).map_or("", |text| text.as_str());
        let builds_cuda = script.contains("CUDAExtension") || script.contains("nvcc");
        let system_headers = system_headers(script);
        let old_standard = ["-std=c++11", "-std=c++14"].into_iter().find(|flag| script.contains(flag)).map(str::to_owned);
        let found = self.imports_of(dir, python, Vec::new(), &own);
        notes.extend(found.notes);
        let inside = |other: &&str| *other != dir && self.project_of(other) == Some(dir);
        let nested: Vec<&str> = self.dirs.iter().map(String::as_str).filter(inside).collect();
        if let Some(first) = nested.first() {
            notes.push(Note {
                subject: "projects inside this one".into(),
                reason: format!("they have project files of their own, so they count only where something needs them: {}", nested.join(", ")),
                at: Location { file: (*first).to_owned(), line: None },
            });
        }

        let main = child(dir, "requirements.txt");
        let environments = ["environment.yml", "environment.yaml"].map(|name| child(dir, name));
        let mut stated: Vec<&str> = environments.iter().chain([&main]).map(String::as_str).filter(|file| files.texts.contains_key(*file)).collect();
        if metadata.dependencies.as_ref().is_some_and(|list| !list.is_empty()) {
            for file in stated.extract_if(.., |file| is_environment_file(file)) {
                notes.push(Note {
                    subject: file.to_owned(),
                    reason: "the project states its dependencies itself, so this file is not used; add to pixi.retread.toml what you need of it".into(),
                    at: Location { file: file.to_owned(), line: None },
                });
            }
        }
        let mut requirements = requirements::read_all(files, &stated, dir, &self.dirs)?;
        let unread: Vec<&str> = files
            .texts
            .keys()
            .filter(|file| is_requirements_file(file) && owns(file) && side_folder(dir, file).is_none())
            .filter(|file| !requirements.files.contains(*file) && !metadata.files.contains(*file))
            .map(String::as_str)
            .collect();
        if let Some(first) = unread.first() {
            notes.push(Note {
                subject: "other requirements files".into(),
                reason: format!("only requirements.txt is used in full, and what the code imports from {}; add to pixi.retread.toml what else you need", unread.join(", ")),
                at: Location { file: (*first).to_owned(), line: None },
            });
        }

        // One that cannot be read is one more file that is not used.
        let read = |file: &&str| requirements::read(files, file, dir, &self.dirs).map(|read| read.entries).unwrap_or_default();
        let unread = unread.iter().flat_map(read).collect();

        let mut dependencies = metadata.dependencies.unwrap_or_default();
        let mut uv_sources = metadata.uv_sources;
        let elsewhere = dependencies.iter().find_map(|r| metadata.elsewhere.get(&r.name)).cloned();
        if elsewhere.is_some() {
            uv_sources.retain(|name| !metadata.elsewhere.contains_key(name));
            requirements.entries.append(&mut dependencies);
        }
        let installable = !code_only && elsewhere.is_none();
        Ok(Project {
            dir: dir.to_owned(),
            name: metadata.name.filter(|_| installable),
            requires_python: metadata.requires_python,
            dependencies,
            extras: metadata.extras,
            uv_sources,
            loads: exported.iter().map(|name| (name.clone(), self.loads(&roots, name))).collect(),
            // Python finds the modules of a folder only from the folder itself.
            exported: if installable { exported } else { BTreeSet::new() },
            files: count,
            reached: found.reached,
            imports: found.imports,
            local: found.local,
            requirements,
            unread,
            notes,
            states_build: metadata.states_build,
            version: metadata.version,
            build_requires: metadata.build_requires,
            build_imports,
            builds_cuda,
            system_headers,
            old_standard,
            code_only,
            elsewhere,
        })
    }

    /// What the files in `start` import, without the modules in `own`, and what the files import that they reach. `dir` is the
    /// folder that relative `sys.path` additions start from.
    fn imports_of(&self, dir: &str, start: BTreeSet<&'a str>, path: Vec<Added<'a>>, own: &BTreeSet<String>) -> Found {
        let mut python = start.clone();
        loop {
            let (imports, local, reached, notes) = self.read(dir, &start, &python, &path, own);
            let before = python.len();
            python.extend(reached);
            if python.len() == before {
                let reached = python.difference(&start).map(|file| (*file).to_owned()).collect();
                return Found { imports, local, reached, notes };
            }
        }
    }

    fn read(
        &self,
        dir: &str,
        start: &BTreeSet<&'a str>,
        python: &BTreeSet<&'a str>,
        path: &[Added<'a>],
        own: &BTreeSet<String>,
    ) -> (Vec<Import>, BTreeMap<String, (String, Location)>, BTreeSet<&'a str>, Vec<Note>) {
        // A file that required code reaches is required, wherever it lies.
        let side_of = |file: &str| if start.contains(file) { side_folder(dir, file) } else { None };
        let mut notes = Vec::new();
        let mut added: Vec<Added> = Vec::new();
        for &file in python {
            let at = |line: usize| Location { file: file.to_owned(), line: (!file.ends_with(".ipynb")).then_some(line) };
            let scanned = match &self.parsed[file] {
                Ok(scanned) => scanned,
                Err((line, why)) => {
                    let reason = format!("the file cannot be parsed, so its imports are not known: {why}");
                    notes.push(Note { subject: file.to_owned(), reason, at: at(*line) });
                    continue;
                }
            };
            for addition in &scanned.sys_path {
                let folders = match &addition.folder {
                    Some(Folder::InTree(folder)) => vec![Some(folder.clone())],
                    // The working directory is not known. Both usual ones are tried.
                    Some(Folder::Relative(path)) => vec![join(dir, path), join(folder_of(file), path)],
                    None => {
                        let reason = "the added folder is not a literal path in this source; a module from there is found when \
                                      only one place in the source has its name";
                        notes.push(Note { subject: "sys.path".into(), reason: reason.into(), at: at(addition.line) });
                        vec![None]
                    }
                };
                let known = addition.folder.is_some();
                for folder in folders.into_iter().filter(|folder| folder.is_some() || !known) {
                    added.push(Added { folder, only_file: addition.lazy.then_some(file), only_side: side_of(file) });
                }
            }
        }

        let mut unique = BTreeMap::new();
        let mut local_modules = BTreeMap::new();
        let mut reached = BTreeSet::new();
        // Modules whose code is in `reached` already.
        let mut followed: BTreeSet<String> = BTreeSet::new();
        let mut follow = |folder: &str, top: &str| {
            if followed.insert(child(folder, top)) {
                reached.extend(self.code_of(folder, top));
            }
        };
        for &file in python {
            let Ok(scanned) = &self.parsed[file] else { continue };
            let side = side_of(file);
            let here: Vec<&Added> = path.iter().chain(&added).filter(|a| a.applies(file, &side)).collect();
            let unclear = here.iter().any(|a| a.folder.is_none());
            // The first ones come first, as in Python, and each only once.
            let mut folders: Vec<&str> = Vec::new();
            let mut seen = BTreeSet::new();
            folders.extend(here.iter().filter_map(|a| a.folder.as_deref()).filter(|folder| seen.insert(*folder)));
            for import in &scanned.imports {
                let mut names = import.module.split('.');
                let top = names.next().unwrap_or_default();
                let part = names.next().filter(|_| self.namespaces.contains(top));
                if exports(own, top, part) {
                    continue;
                }
                let known = self.is_known(&import.module);
                let needed = import.guard == Guard::Required && side.is_none();
                // A folder without `__init__.py` does not hide an installed package.
                let provides = |folder: &&&str| {
                    self.importable.get(**folder).is_some_and(|names| names.contains(top))
                        && (!known || self.module_file(folder, top).is_some())
                };
                let at = Location { file: file.to_owned(), line: (!file.ends_with(".ipynb")).then_some(import.line) };
                if let Some(folder) = folders.iter().find(provides) {
                    let place = self.module_file(folder, top).map_or_else(|| child(folder, top), str::to_owned);
                    local_modules.entry(top.to_owned()).or_insert((place, at));
                    if needed {
                        follow(folder, top);
                    }
                    continue;
                }
                let beside = self.module_file(folder_of(file), top);
                let places = self.places.get(top).map_or(&[] as &[&str], Vec::as_slice);
                let local = beside.or(places.first().copied()).map(|place| Local {
                    file: place.to_owned(),
                    importable: beside.is_some() || unclear,
                });
                // Another project is installed as a whole, with the dependencies it declares.
                let reachable = beside.or(match places {
                    [only] if unclear && self.project_of(only).is_none_or(|project| project == dir) => Some(*only),
                    _ => None,
                });
                if let Some(place) = reachable.filter(|_| needed && !known) {
                    let module = place.strip_suffix("/__init__.py").unwrap_or(place);
                    follow(folder_of(module), top);
                }
                let module = self.table.key(&import.module).to_owned();
                let guard = match &import.guard {
                    Guard::Fallback { instead_of } => Guard::Fallback {
                        instead_of: instead_of.iter().map(|module| self.table.key(module).to_owned()).collect(),
                    },
                    guard => guard.clone(),
                };
                let part = part.map(str::to_owned);
                unique
                    .entry((module.clone(), part.clone(), guard.clone(), side.clone()))
                    .or_insert(Import { module, part, guard, side_folder: side.clone(), local, at });
            }
        }
        (unique.into_values().collect(), local_modules, reached, notes)
    }
}

/// The outermost folder of `SIDE_FOLDERS` around a file, inside the project `dir`.
fn side_folder(dir: &str, file: &str) -> Option<String> {
    if file.ends_with(".ipynb") {
        return Some(file.to_owned());
    }
    let mut path = dir.to_owned();
    for part in folder_of(below(dir, file)?).split('/') {
        path = child(&path, part);
        if SIDE_FOLDERS.contains(&part) {
            return Some(path);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_texts(texts: &[(&str, &str)]) -> Tree {
        let mut files = Files::default();
        for (name, text) in texts {
            files.texts.insert((*name).into(), (*text).into());
            if name.ends_with(".py") {
                files.modules.insert((*name).into());
            }
        }
        scan(&files, &Modules::load().unwrap())
    }

    fn found(tree: &Tree) -> Vec<(&str, Option<&str>)> {
        tree.projects[0].imports.iter().map(|i| (i.module.as_str(), i.side_folder.as_deref())).collect()
    }

    const PROJECT: (&str, &str) = ("pyproject.toml", "[project]\nname = \"pkg\"\n");

    #[test]
    fn a_file_deep_in_the_tree_does_not_hide_a_package() {
        let tree = scan_texts(&[PROJECT, ("pkg/__init__.py", "import wandb\nimport pkg.utils\n"), ("pkg/utils/wandb.py", "")]);
        assert_eq!(found(&tree), [("wandb", None)]);
    }

    #[test]
    fn own_modules_are_the_names_at_the_package_root() {
        let own = "import helper\nimport space.part\nimport pkg\nimport numpy\n";
        let tree = scan_texts(&[PROJECT, ("pkg/__init__.py", own), ("helper.py", ""), ("space/part/a.py", "")]);
        assert_eq!(found(&tree), [("numpy", None)]);
        // Folders beside `src` cannot be imported from an installed project.
        let tree = scan_texts(&[PROJECT, ("src/pkg/__init__.py", "import wandb\n"), ("wandb/run.py", "")]);
        assert_eq!(found(&tree), [("wandb", None)]);
        assert_eq!(tree.projects[0].exported, BTreeSet::from(["pkg".to_owned()]));
    }

    #[test]
    fn a_literal_sys_path_addition_makes_modules_own() {
        let main = "import sys\nsys.path.append('vendor')\nimport vendored\nimport numpy\n";
        let tree = scan_texts(&[PROJECT, ("pkg/__init__.py", main), ("vendor/vendored.py", "")]);
        assert_eq!(found(&tree), [("numpy", None), ("sys", None)]);
        assert_eq!(tree.projects[0].local["vendored"].0, "vendor/vendored.py");
    }

    /// Seen with a workspace whose scripts add folders to `sys.path` that no project installs.
    #[test]
    fn code_reached_through_sys_path_counts() {
        let main = "import sys\nsys.path.append('vendor')\nimport vendored\n";
        let vendor = [("vendor/vendored/__init__.py", "import wandb\n"), ("vendor/vendored/tests/a.py", "import ray\n")];
        let texts = [("app/pyproject.toml", PROJECT.1), ("app/pkg/__init__.py", main)];
        let tree = scan_texts(&[&texts[..], &vendor].concat());
        assert_eq!(found(&tree), [("sys", None), ("vendored", None)], "app/vendor is meant, which does not exist");
        let main = "import sys\nsys.path.append(unknown())\nimport vendored\n";
        let tree = scan_texts(&[&[texts[0], ("app/pkg/__init__.py", main)][..], &vendor].concat());
        assert_eq!(found(&tree).iter().filter(|(module, _)| *module == "wandb").count(), 1);
        assert_eq!(tree.projects[0].reached, ["vendor/vendored/__init__.py"]);
    }

    #[test]
    fn a_local_module_is_recognised_and_only_followed_when_the_code_can_import_it() {
        let other = ("tools/deep/runtime.py", "import ray\n");
        let tree = scan_texts(&[("app/pyproject.toml", PROJECT.1), ("app/pkg/__init__.py", "import runtime\n"), other]);
        let import = &tree.projects[0].imports[0];
        assert_eq!(import.local, Some(Local { file: "tools/deep/runtime.py".into(), importable: false }));
        assert_eq!(found(&tree).len(), 1);
        let beside = [PROJECT, ("pkg/__init__.py", ""), ("pkg/sub/a.py", "import b\n"), ("pkg/sub/b.py", "import wandb\n")];
        let tree = scan_texts(&beside);
        assert!(tree.projects[0].imports.iter().any(|i| i.module == "b" && i.local.as_ref().is_some_and(|l| l.importable)));
    }

    /// Seen with HOVER, whose `neural_wbc` is spread over several projects.
    #[test]
    fn the_parts_of_a_namespace_package_belong_to_their_projects() {
        let tree = scan_texts(&[
            ("core/setup.py", "setup(name='space_core')\n"),
            ("core/space/core/__init__.py", "from space.data import motions\nimport space.core.maths\n"),
            ("data/setup.py", "setup(name='space_data')\n"),
            ("data/space/data/__init__.py", ""),
        ]);
        let core = &tree.projects[0];
        assert_eq!(core.exported, BTreeSet::from(["space.core".to_owned()]));
        let [import] = core.imports.as_slice() else { panic!("{:?}", core.imports) };
        assert_eq!((import.module.as_str(), import.part.as_deref()), ("space", Some("data")));
        assert!(exports(&tree.projects[1].exported, "space", Some("data")) && !exports(&core.exported, "space", Some("data")));
    }

    #[test]
    fn a_notebook_is_read_and_reported_only() {
        let text = r#"{"cells": [{"cell_type": "code", "source": ["%matplotlib inline\n", "import wandb\n"]},
            {"cell_type": "code", "source": "%%bash\nimport nothing"}, {"cell_type": "markdown", "source": "import text"}]}"#;
        let code = notebook(text).unwrap();
        let tree = scan_texts(&[PROJECT, ("pkg/__init__.py", ""), ("play.ipynb", &code)]);
        assert_eq!(found(&tree), [("wandb", Some("play.ipynb"))]);
    }

    #[test]
    fn side_folders_are_marked() {
        let tree = scan_texts(&[PROJECT, ("pkg/__init__.py", ""), ("tests/unit/test_a.py", "import torch\n")]);
        assert_eq!(found(&tree), [("torch", Some("tests"))]);
    }

    #[test]
    fn nested_projects_keep_their_own_files() {
        let tree = scan_texts(&[
            PROJECT,
            ("pkg/__init__.py", ""),
            ("source/other/setup.py", "setup(name='other')\n"),
            ("source/other/other/__init__.py", "import torch\n"),
        ]);
        assert_eq!(tree.projects.iter().map(|p| p.dir.as_str()).collect::<Vec<_>>(), ["", "source/other"]);
        assert!(tree.projects[0].imports.is_empty());
        assert!(tree.projects[0].notes.iter().any(|note| note.reason.contains("source/other")), "the log names it");
        assert!(tree.projects[1].notes.is_empty());
        assert_eq!(tree.projects[1].imports[0].module, "torch");
    }

    /// Seen with pace_sim2real, whose `__init__.py` leads to Isaac Lab.
    #[test]
    fn what_a_package_needs_to_load_is_followed_through_its_files() {
        let tree = scan_texts(&[
            PROJECT,
            ("pkg/__init__.py", "from .tasks import *\nimport pkg.late\ndef later():\n    import torch\n"),
            ("pkg/late.py", "try:\n    import yaml\nexcept ImportError:\n    pass\n"),
            ("pkg/tasks/__init__.py", "from isaaclab_tasks.utils import import_packages\nfrom .. import late\n"),
            ("pkg/unused.py", "import omni\n"),
        ]);
        assert_eq!(tree.projects[0].loads["pkg"], BTreeSet::from(["isaaclab_tasks.utils.import_packages".to_owned()]));
    }

    #[test]
    fn files_of_a_submodule_do_not_belong_to_the_project_around_it() {
        let mut files = Files::default();
        for (name, text) in [
            PROJECT,
            ("pkg/__init__.py", "import numpy\n"),
            ("third_party/other/play.py", "import torch\n"),
            ("third_party/other/lib/setup.py", "setup(name='lib')\n"),
            ("third_party/other/lib/lib/__init__.py", "import wandb\n"),
        ] {
            files.texts.insert(name.into(), text.into());
            files.modules.extend(name.ends_with(".py").then(|| name.to_owned()));
        }
        files.repositories.insert("third_party/other".into());
        let tree = scan(&files, &Modules::load().unwrap());
        assert_eq!(found(&tree), [("numpy", None)]);
        assert_eq!(tree.projects[1].imports[0].module, "wandb");
    }

    #[test]
    fn an_unparsable_python_file_is_noted_with_its_line() {
        let tree = scan_texts(&[PROJECT, ("pkg/__init__.py", "import numpy\n"), ("pkg/old.py", "x = 1\nprint 'a'\n")]);
        let note = &tree.projects[0].notes[0];
        assert_eq!((note.subject.as_str(), note.at.line), ("pkg/old.py", Some(2)));
        assert_eq!(found(&tree), [("numpy", None)]);
    }

    #[test]
    fn a_broken_project_file_is_kept_as_a_problem() {
        let tree = scan_texts(&[("pyproject.toml", "[project\n")]);
        assert!(tree.broken.contains_key(""));
    }

    /// Seen with GR00T, whose .gitignore has `data/` and whose code has a committed folder of that name.
    #[test]
    fn a_committed_file_counts_although_gitignore_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let git = |arguments: &[&str]| {
            assert!(std::process::Command::new("git").args(arguments).current_dir(dir.path()).status().unwrap().success());
        };
        std::fs::create_dir_all(dir.path().join("pkg/data")).unwrap();
        for (name, text) in [(".gitignore", "data/\n"), ("pkg/data/tracked.py", ""), ("pkg/data/local.py", "")] {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        git(&["init", "--quiet"]);
        git(&["add", "--force", "pkg/data/tracked.py"]);
        let files = collect(dir.path(), true).unwrap();
        assert_eq!(files.modules.iter().map(String::as_str).collect::<Vec<_>>(), ["pkg/data/tracked.py"]);
        assert!(files.texts.contains_key("pkg/data/tracked.py"));
    }

    #[test]
    fn unused_requirements_files_are_noted() {
        let tree = scan_texts(&[PROJECT, ("requirements.txt", "numpy\n"), ("requirements-dev.txt", "ruff\n")]);
        assert_eq!(tree.projects[0].requirements.entries.len(), 1);
        assert!(tree.projects[0].notes[0].reason.contains("requirements-dev.txt"));
    }
}
