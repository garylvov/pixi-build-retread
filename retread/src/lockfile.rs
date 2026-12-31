//! The committed lock, `.retread/lock/<environment>.toml`, and the key that says whether it is current.
use crate::{
    detect::{SourceTree, conda_path, normalize, source_key, source_tree},
    libraries,
    store::Store,
    types::{
        Code, CondaRequirement, Environment, EnvironmentLock, Location, LockedPackage, Platform, Problem, Requirement,
        Result, Source, Workspace,
    },
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

/// Raised when the format changes or the same input resolves differently. A lock with a lower number is solved again, from its versions.
pub const SCHEMA: u32 = 17;
/// What decides how a conda path source is built, besides the files that detection reads.
const RECIPE_FILES: [&str; 5] =
    ["pixi.toml", "recipe.yaml", "recipe.yml", "recipe/recipe.yaml", "recipe/recipe.yml"];

#[derive(Clone, Debug)]
pub enum LockState {
    Missing,
    Stale(EnvironmentLock),
    Valid(EnvironmentLock),
}

pub fn state(ws: &Workspace, env: &Environment, store: &Store) -> Result<LockState> {
    let Some(lock) = read(ws, env)? else {
        return Ok(LockState::Missing);
    };
    // Only the environments with that package are concerned by a library that was found, so it is not part of the key.
    let libraries = libraries::read(ws)?;
    let complete = libraries::lacking(&libraries, env, &lock.additions, &lock.resolution.packages).is_empty();
    Ok(if complete && lock.input_key == input_key(ws, env, store)? {
        LockState::Valid(lock)
    } else {
        LockState::Stale(lock)
    })
}

/// The parts of an environment that a resolution depends on. No line numbers and no absolute paths.
#[derive(Serialize)]
struct Inputs<'a> {
    schema: u32,
    facts: &'a str,
    name: &'a str,
    channels: &'a [String],
    platforms: &'a [Platform],
    conda: Vec<(&'a str, &'a str)>,
    pypi: Vec<String>,
    extra_indexes: &'a [String],
    activation: &'a std::collections::BTreeMap<String, String>,
    /// Content of each path source, by its location relative to the workspace.
    paths: BTreeSet<(String, String)>,
}

#[derive(Serialize)]
struct Entry<'a> {
    name: &'a str,
    extras: BTreeSet<&'a str>,
    specifier: &'a str,
    marker: Option<&'a str>,
    source: Source,
}

pub fn input_key(ws: &Workspace, env: &Environment, store: &Store) -> Result<String> {
    let mut paths = BTreeSet::new();
    let mut pypi = Vec::with_capacity(env.pypi.len());
    for requirement in &env.pypi {
        let Requirement {
            name,
            extras,
            specifier,
            marker,
            source,
            at,
        } = requirement;
        let source = match source {
            Source::Path { path, editable } => {
                let tree = source_tree(&ws.root, path);
                let (root, shown) = portable(&ws.root, &tree);
                paths.insert((root, store.digest(&tree.root, || path_digest(&tree.root, at))?));
                Source::Path {
                    path: PathBuf::from(shown),
                    editable: *editable,
                }
            }
            other => other.clone(),
        };
        let entry = Entry {
            name: name.as_str(),
            extras: extras.iter().map(String::as_str).collect(),
            specifier,
            marker: marker.as_deref(),
            source,
        };
        pypi.push(json(&entry)?);
    }
    pypi.sort();
    for CondaRequirement { name: _, spec, at } in &env.conda {
        let Some(path) = conda_path(spec) else {
            continue;
        };
        let tree = source_tree(&ws.root, &path);
        let (root, shown) = portable(&ws.root, &tree);
        paths.insert((root, store.digest(&tree.root, || path_digest(&tree.root, at))?));
        for name in RECIPE_FILES {
            let file = tree.root.join(&tree.dir).join(name);
            if file.is_file() {
                paths.insert((format!("{shown}/{name}"), path_digest(&file, at)?));
            }
        }
    }
    let mut conda: Vec<_> = env
        .conda
        .iter()
        .map(|CondaRequirement { name, spec, at: _ }| (name.as_str(), spec.as_str()))
        .collect();
    conda.sort();
    let canonical = json(&Inputs {
        schema: SCHEMA,
        facts: crate::facts::VERSION,
        name: &env.name,
        channels: &env.channels,
        platforms: &env.platforms,
        conda,
        pypi,
        extra_indexes: &env.extra_indexes,
        activation: &env.activation,
        paths,
    })?;
    Ok(format!("{:x}", Sha256::digest(canonical.as_bytes())))
}

fn json(value: &impl Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(|e| {
        problem(
            Code::ManifestInvalid,
            "cannot compute the input key".into(),
            vec![e.to_string()],
            "use only UTF-8 paths in pixi.retread.toml".into(),
        )
    })
}

/// Names for a source tree and for the path source in it that do not change when the workspace moves. Outside the
/// workspace only the name of the tree's folder is kept; the content digest beside it tells sources apart.
fn portable(ws_root: &Path, tree: &SourceTree) -> (String, String) {
    let root = match tree.root.strip_prefix(normalize(ws_root)) {
        Ok(inside) => format!("./{}", inside.to_string_lossy()),
        Err(_) => format!(
            "outside/{}",
            tree.root.file_name().unwrap_or_default().to_string_lossy()
        ),
    };
    let shown = if tree.dir.is_empty() {
        root.clone()
    } else {
        format!("{root}/{}", tree.dir)
    };
    (root, shown)
}

/// Detection itself says which files matter, so a lock is stale exactly when a scan could differ.
fn path_digest(source: &Path, at: &Location) -> Result<String> {
    let located = |mut problem: Box<Problem>| {
        problem.at = Some(at.clone());
        problem
    };
    fs::metadata(source).map_err(|e| {
        located(problem(
            Code::SourceUnavailable,
            format!("cannot read the path dependency {}", source.display()),
            vec![e.to_string()],
            "correct the path or make the files readable".into(),
        ))
    })?;
    source_key(source).map_err(located)
}

fn lock_path(ws: &Workspace, environment: &str) -> Result<PathBuf> {
    if environment.is_empty() || environment.starts_with('.') || environment.contains(['/', '\\']) {
        return Err(problem(
            Code::ManifestInvalid,
            format!("`{environment}` cannot be used as a lock file name"),
            Vec::new(),
            "rename the environment in pixi.retread.toml".into(),
        ));
    }
    Ok(ws
        .root
        .join(".retread")
        .join("lock")
        .join(format!("{environment}.toml")))
}

/// `None` when there is no lock file, or one that an older retread wrote.
pub fn read(ws: &Workspace, env: &Environment) -> Result<Option<EnvironmentLock>> {
    let path = lock_path(ws, &env.name)?;
    let broken = |why: String| {
        problem(
            Code::LockInvalid,
            format!("the lock {} cannot be used", path.display()),
            vec![why],
            format!(
                "restore it from version control, or delete it and run `retread lock --env {}`",
                env.name
            ),
        )
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(broken(e.to_string())),
    };
    // The schema is checked first, so a lock of another version is not reported as a parse error.
    let table: toml::Table = toml::from_str(&text).map_err(|e| broken(e.to_string()))?;
    let schema = table.get("schema").and_then(|v| v.as_integer());
    if schema.is_some_and(|found| found < i64::from(SCHEMA)) {
        return Ok(None);
    }
    if schema != Some(i64::from(SCHEMA)) {
        return Err(broken(match schema {
            Some(found) => format!("it has schema {found}, this retread reads schema {SCHEMA}"),
            None => "it has no schema number".into(),
        }));
    }
    let lock: EnvironmentLock = toml::from_str(&text).map_err(|e| broken(e.to_string()))?;
    if lock.environment != env.name {
        return Err(broken(format!(
            "it belongs to the environment `{}`",
            lock.environment
        )));
    }
    if lock.input_key.len() != 64 || !lock.input_key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(broken("its input_key is not a sha256".into()));
    }
    // One name may appear once per version when platforms differ.
    let mut seen = BTreeSet::new();
    let twice = lock
        .resolution
        .packages
        .iter()
        .find(|p| !seen.insert((p.name.clone(), p.version.clone())));
    if let Some(twice) = twice {
        return Err(broken(format!("it lists {} twice", twice.name)));
    }
    Ok(Some(lock))
}

/// The versions in a lock that an older retread wrote, so that a newer retread alone changes none. None for any other lock.
pub fn older_versions(ws: &Workspace, env: &Environment) -> Option<Vec<LockedPackage>> {
    let table: toml::Table = toml::from_str(&fs::read_to_string(lock_path(ws, &env.name).ok()?).ok()?).ok()?;
    let older = table.get("schema")?.as_integer()? < i64::from(SCHEMA);
    older.then(|| table.get("resolution")?.get("packages")?.clone().try_into().ok())?
}

pub fn write(ws: &Workspace, lock: &EnvironmentLock) -> Result<()> {
    let path = lock_path(ws, &lock.environment)?;
    let fail = |why: String| {
        problem(
            Code::FileAccess,
            format!("cannot write the lock {}", path.display()),
            vec![why],
            "check the permissions and free space of the workspace".into(),
        )
    };
    let body = toml::to_string_pretty(lock).map_err(|e| fail(e.to_string()))?;
    let dir = ws.root.join(".retread").join("lock");
    fs::create_dir_all(&dir).map_err(|e| fail(e.to_string()))?;
    let mut file = tempfile::NamedTempFile::new_in(&dir).map_err(|e| fail(e.to_string()))?;
    file.write_all(b"# Written by retread. Do not edit; commit this file.\n")
        .and_then(|()| file.write_all(body.as_bytes()))
        // Temporary files are private by default; this one is committed.
        .and_then(|()| {
            file.as_file()
                .set_permissions(fs::Permissions::from_mode(0o644))
        })
        .and_then(|()| file.as_file().sync_all())
        .map_err(|e| fail(e.to_string()))?;
    file.persist(&path).map_err(|e| fail(e.to_string()))?;
    Ok(())
}

fn problem(code: Code, what: String, why: Vec<String>, fix: String) -> Box<Problem> {
    Problem::new(code, what, why, None, fix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PackageName;

    fn workspace(root: &Path, code: &str, line: usize) -> (Workspace, Environment) {
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join("pkg/module.py"), code).unwrap();
        let env = Environment {
            name: "default".into(),
            features: Vec::new(),
            channels: vec!["conda-forge".into()],
            platforms: Vec::new(),
            conda: Vec::new(),
            pypi: vec![Requirement {
                name: PackageName::new("pkg"),
                extras: Vec::new(),
                specifier: String::new(),
                marker: None,
                source: Source::Path {
                    path: "pkg".into(),
                    editable: true,
                },
                at: Location {
                    file: "pixi.retread.toml".into(),
                    line: Some(line),
                },
            }],
            extra_indexes: Vec::new(),
            activation: Default::default(),
        };
        let ws = Workspace {
            root: root.to_path_buf(),
            manifest: root.join("pixi.retread.toml"),
            environments: vec![env.clone()],
        };
        (ws, env)
    }

    #[test]
    fn a_lock_of_an_older_retread_keeps_its_versions() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, env) = workspace(dir.path(), "", 1);
        let write = |schema: u32| {
            fs::create_dir_all(dir.path().join(".retread/lock")).unwrap();
            let text = format!("schema = {schema}\nsomething = \"else\"\n[[resolution.packages]]\nname = \"numpy\"\nversion = \"2.5.5\"\n");
            fs::write(dir.path().join(".retread/lock/default.toml"), text).unwrap();
        };
        assert_eq!(older_versions(&ws, &env), None);
        write(SCHEMA);
        assert_eq!(older_versions(&ws, &env), None);
        write(SCHEMA - 1);
        assert_eq!(older_versions(&ws, &env), Some(vec![LockedPackage { name: PackageName::new("numpy"), version: "2.5.5".into(), index: None }]));
    }

    fn key(root: &Path, code: &str, line: usize) -> String {
        let (ws, env) = workspace(root, code, line);
        input_key(&ws, &env, &Store::at(root)).unwrap()
    }

    #[test]
    fn key_follows_content_not_location() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let first = key(a.path(), "import numpy\n", 1);
        assert_eq!(first, key(b.path(), "import numpy\n", 9));
        assert_ne!(first, key(b.path(), "import scipy\n", 9));
        fs::write(b.path().join("pkg/constraints.txt"), "numpy<2\n").unwrap();
        assert_ne!(first, key(b.path(), "import numpy\n", 9));
    }

    #[test]
    fn key_follows_the_repository_around_a_path_source() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, mut env) = workspace(dir.path(), "", 1);
        fs::create_dir_all(dir.path().join("repo/app")).unwrap();
        fs::write(dir.path().join("repo/.git"), "gitdir: elsewhere\n").unwrap();
        env.pypi[0].source = Source::Path { path: "repo/app".into(), editable: true };
        let key = || input_key(&ws, &env, &Store::at(dir.path())).unwrap();
        let first = key();
        fs::write(dir.path().join("pkg/module.py"), "import numpy\n").unwrap();
        assert_eq!(first, key(), "the rest of the workspace does not count");
        fs::write(dir.path().join("repo/neighbour.py"), "").unwrap();
        assert_ne!(first, key());
    }

    #[test]
    fn key_follows_conda_path_sources() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, mut env) = workspace(dir.path(), "", 1);
        env.conda.push(CondaRequirement {
            name: "recipe-only".into(),
            spec: "{ path = \"pack\" }".into(),
            at: env.pypi[0].at.clone(),
        });
        let pack = dir.path().join("pack");
        fs::create_dir_all(pack.join("config")).unwrap();
        let mut keys = BTreeSet::new();
        for file in ["recipe.yaml", "pixi.toml", "config/extension.toml", "module.py"] {
            fs::write(pack.join(file), "# changed\n").unwrap();
            keys.insert(input_key(&ws, &env, &Store::at(dir.path())).unwrap());
        }
        assert_eq!(keys.len(), 4);
    }

    #[test]
    fn corrupt_lock_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (ws, env) = workspace(dir.path(), "", 1);
        assert!(read(&ws, &env).unwrap().is_none());
        let path = lock_path(&ws, &env.name).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "schema = 1\nenvironment = ").unwrap();
        assert!(read(&ws, &env).is_err());
    }
}
