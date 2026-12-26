//! The indexes that only a dependency's own `tool.uv.sources` names. uv and pixi follow that table for git and path
//! dependencies. It is a development setting: published metadata never carries it.
use super::outside::Outside;
use crate::types::{Location, PackageName, Requirement, Result, Source};
use pep508_rs::VerbatimUrl;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    str::FromStr,
};

const PROJECT_FILE: &str = "pyproject.toml";

/// An index that a dependency names for one package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Named {
    pub(super) index: String,
    pub(super) at: Location,
}

/// A folder with a Python project.
struct Folder {
    dir: PathBuf,
    extras: Vec<String>,
    /// The root of its checkout and `<url>@<commit>`. None for a path source.
    checkout: Option<(PathBuf, String)>,
}

struct File {
    path: PathBuf,
    text: String,
    table: toml::Value,
}

impl File {
    /// None when there is no such file or it is not valid. Detection and uv report the invalid ones.
    fn read(dir: &Path) -> Option<Self> {
        let path = dir.join(PROJECT_FILE);
        let text = fs::read_to_string(&path).ok()?;
        let table = toml::Value::Table(toml::from_str(&text).ok()?);
        Some(Self { path, text, table })
    }

    fn get(&self, keys: &[&str]) -> Option<&toml::Value> {
        keys.iter().try_fold(&self.table, |value, key| value.get(*key))
    }

    fn name(&self) -> Option<PackageName> {
        self.get(&["project", "name"])?.as_str().map(PackageName::new)
    }

    fn index(&self, name: &str) -> Option<&str> {
        let list = self.get(&["tool", "uv", "index"])?.as_array()?;
        list.iter().find(|i| i.get("name").and_then(toml::Value::as_str) == Some(name))?.get("url")?.as_str()
    }

    /// The declared dependencies with those of the requested extras: name and extras.
    fn needed(&self, extras: &[String]) -> BTreeMap<PackageName, Vec<String>> {
        let optional = self.get(&["project", "optional-dependencies"]).and_then(toml::Value::as_table);
        let asked = |extra: &str| extras.iter().any(|e| PackageName::new(e) == PackageName::new(extra));
        let lists = optional.into_iter().flatten().filter(|(extra, _)| asked(extra)).map(|(_, list)| list);
        lists
            .chain(self.get(&["project", "dependencies"]))
            .filter_map(toml::Value::as_array)
            .flatten()
            .filter_map(|text| pep508_rs::Requirement::<VerbatimUrl>::from_str(text.as_str()?).ok())
            .map(|r| (PackageName::new(r.name.as_ref()), r.extras.iter().map(ToString::to_string).collect()))
            .collect()
    }

    /// The folders of a uv workspace, its root included.
    fn members(&self) -> Vec<PathBuf> {
        let root = self.path.parent().unwrap_or(&self.path).to_path_buf();
        let patterns = self.get(&["tool", "uv", "workspace", "members"]).and_then(toml::Value::as_array);
        let patterns = patterns.into_iter().flatten().filter_map(toml::Value::as_str);
        let mut out: Vec<PathBuf> = patterns.flat_map(|pattern| expand(&root, pattern)).collect();
        out.push(root);
        out
    }
}

/// The folders that `packages/*` stands for.
fn expand(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut dirs = vec![root.to_path_buf()];
    for part in pattern.split('/').filter(|part| !matches!(*part, "" | ".")) {
        dirs = match part.split_once('*') {
            None => dirs.into_iter().map(|dir| dir.join(part)).collect(),
            Some((start, end)) => {
                let entries = dirs.iter().filter_map(|dir| fs::read_dir(dir).ok()).flatten().flatten();
                let fits = |name: &str| name.starts_with(start) && name.ends_with(end);
                entries.filter(|e| e.file_name().to_str().is_some_and(fits)).map(|e| e.path()).collect()
            }
        };
    }
    dirs
}

/// Two spellings of one index. uv.lock has no credentials and may lack the last slash.
pub(super) fn same_index(a: &str, b: &str) -> bool {
    let plain = |url: &str| {
        let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
        (scheme.to_string(), host.to_string(), path.trim_end_matches('/').to_string())
    };
    plain(a) == plain(b)
}

/// Every package for which a git or path dependency, or one that it needs in turn, names an index. A package that one of
/// them takes from a repository, a file or its own workspace is not in the answer: uv has to follow that.
pub(super) fn named_indexes<'r>(
    root: &Path,
    requirements: impl Iterator<Item = &'r Requirement>,
    outside: &dyn Outside,
) -> Result<BTreeMap<PackageName, Named>> {
    let mut queue = Vec::new();
    for r in requirements {
        match &r.source {
            Source::Git { url, rev, subdirectory } => {
                let checkout = outside.checkout(url, rev.as_deref())?;
                let dir = checkout.0.join(subdirectory.as_deref().unwrap_or(""));
                queue.push(Folder { dir, extras: r.extras.clone(), checkout: Some(checkout) });
            }
            Source::Path { path, .. } => {
                queue.push(Folder { dir: root.join(path), extras: r.extras.clone(), checkout: None });
            }
            Source::Registry { .. } | Source::Url { .. } => {}
        }
    }
    let mut named: BTreeMap<PackageName, Named> = BTreeMap::new();
    let mut elsewhere: BTreeSet<PackageName> = BTreeSet::new();
    let mut seen = BTreeSet::new();
    while let Some(folder) = queue.pop() {
        if !seen.insert((folder.dir.clone(), folder.extras.clone())) {
            continue;
        }
        let Some(project) = File::read(&folder.dir) else { continue };
        let needed = project.needed(&folder.extras);
        let inside = |dir: &&Path| folder.checkout.as_ref().is_none_or(|(top, _)| dir.starts_with(top));
        let workspace = folder
            .dir
            .ancestors()
            .take_while(inside)
            .filter_map(File::read)
            .find(|file| file.get(&["tool", "uv", "workspace"]).is_some());
        // What the project says about a package comes before what its workspace says.
        let files: Vec<&File> = std::iter::once(&project).chain(&workspace).collect();
        let mut told = BTreeSet::new();
        for file in &files {
            let sources = file.get(&["tool", "uv", "sources"]).and_then(toml::Value::as_table);
            for (key, value) in sources.into_iter().flatten() {
                let name = PackageName::new(key);
                if !told.insert(name.clone()) {
                    continue;
                }
                let base = file.path.parent().unwrap_or(&folder.dir);
                let entries = value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice);
                for entry in entries {
                    let text = |key: &str| entry.get(key).and_then(toml::Value::as_str);
                    if let Some(index) = text("index") {
                        if let Some(url) = files.iter().find_map(|f| f.index(index)) {
                            let at = location(root, &folder, file, key);
                            named.entry(name.clone()).or_insert(Named { index: url.to_string(), at });
                        }
                        continue;
                    }
                    elsewhere.insert(name.clone());
                    let Some(extras) = needed.get(&name) else { continue };
                    let next = |dir, checkout| Folder { dir, extras: extras.clone(), checkout };
                    if let Some(url) = text("git") {
                        // If the repository does not answer, uv says so when it needs it.
                        let rev = text("rev").or(text("tag")).or(text("branch"));
                        if let Ok(checkout) = outside.checkout(url, rev) {
                            queue.push(next(checkout.0.join(text("subdirectory").unwrap_or("")), Some(checkout)));
                        }
                    } else if let Some(path) = text("path") {
                        queue.push(next(base.join(path), folder.checkout.clone()));
                    } else if entry.get("workspace").is_some() {
                        let members = workspace.iter().flat_map(File::members);
                        let same = |dir: &PathBuf| File::read(dir).and_then(|f| f.name()).as_ref() == Some(&name);
                        queue.extend(members.filter(same).map(|dir| next(dir, folder.checkout.clone())));
                    }
                }
            }
        }
    }
    named.retain(|name, _| !elsewhere.contains(name));
    Ok(named)
}

/// Never a path in the cache: `<url>@<commit>/<file>`, or a path relative to the workspace.
fn location(root: &Path, folder: &Folder, file: &File, key: &str) -> Location {
    let shown = |base: &Path| file.path.strip_prefix(base).unwrap_or(&file.path).display().to_string();
    let line = file.text.lines().position(|line| line.trim_start().starts_with(key) && line.contains("index"));
    Location {
        file: match &folder.checkout {
            Some((top, source)) => format!("{source}/{}", shown(top)),
            None => shown(root),
        },
        line: line.map(|line| line + 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::tests::{Script, at};

    #[test]
    fn an_index_is_found_through_a_repository_and_a_repository_source_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let write = |file: &str, text: &str| {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write(
            "app/pyproject.toml",
            "[project]\nname = \"app\"\nversion = \"1\"\ndependencies = [\"warp-sim>=1\"]\n\
             [tool.uv.sources]\nwarp-sim = { git = \"https://example.org/sim\", rev = \"abc\" }\n",
        );
        write(
            "sim/pyproject.toml",
            "[project]\nname = \"warp-sim\"\nversion = \"1\"\ndependencies = [\"physics>=3\", \"part\"]\n\
             [[tool.uv.index]]\nname = \"nightly\"\nurl = \"https://example.org/nightly/\"\nexplicit = true\n\
             [tool.uv.workspace]\nmembers = [\"parts/*\"]\n\
             [tool.uv.sources]\npart = { workspace = true }\nphysics = { index = \"nightly\" }\n",
        );
        write("sim/parts/one/pyproject.toml", "[project]\nname = \"part\"\nversion = \"1\"\n");
        let mut script = Script::default();
        script.checkouts.insert("https://example.org/sim", dir.path().join("sim"));
        let app = Requirement {
            name: PackageName::new("app"),
            extras: Vec::new(),
            specifier: String::new(),
            marker: None,
            source: Source::Path { path: "app".into(), editable: true },
            at: at(1),
        };
        let found = named_indexes(dir.path(), [&app].into_iter(), &script).unwrap();
        assert_eq!(found.keys().map(PackageName::as_str).collect::<Vec<_>>(), ["physics"]);
        let physics = &found[&PackageName::new("physics")];
        assert_eq!(physics.index, "https://example.org/nightly/");
        assert_eq!(physics.at, Location { file: "https://example.org/sim@commit/pyproject.toml".into(), line: Some(13) });
    }

    #[test]
    fn credentials_and_the_last_slash_do_not_make_another_index() {
        assert!(same_index("https://user:key@example.org/simple/", "https://example.org/simple"));
        assert!(!same_index("https://example.org/simple", "https://example.org/nightly"));
    }
}
