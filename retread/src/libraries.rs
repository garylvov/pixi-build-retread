//! C libraries that a package from PyPI loads and neither brings nor states. `retread test` sees them missing, finds the conda
//! package that has them, and writes that to `.retread/libraries.json`. The file is committed, and `retread lock` reads it, so a
//! lock does not depend on what was tested where.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    progress, resolve,
    store::Store,
    tools,
    types::{Additions, Code, Environment, LockedPackage, PackageName, Problem, Result, Workspace},
};

/// Relative to the workspace.
pub const FILE: &str = ".retread/libraries.json";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Library {
    /// The package from PyPI that loads it.
    pub package: PackageName,
    pub library: String,
    pub conda: String,
    pub version: String,
}

/// A failed import, as `test_environment.py` reports it.
#[derive(Deserialize)]
struct Missing {
    package: String,
    version: String,
    /// Any one of them is enough. A name with `*` at its end stands for all versions of the library.
    libraries: Vec<String>,
    /// The modules that do not load.
    modules: Vec<String>,
    /// Whether the code of the workspace or a project that it names does not load, or nothing of an installed package does.
    needed: bool,
}

#[derive(Deserialize)]
struct Tested {
    missing_libraries: Vec<Missing>,
}

fn problem(what: String, why: String, fix: &str) -> Box<Problem> {
    Problem::new(Code::FileAccess, what, vec![why], None, fix.into())
}

pub fn read(workspace: &Workspace) -> Result<Vec<Library>> {
    let path = workspace.root.join(FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| problem(format!("{FILE} is not readable"), e.to_string(), "restore it from git, or delete it and run `retread test`")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(problem(format!("cannot read {}", path.display()), e.to_string(), "check the permissions")),
    }
}

pub fn write(workspace: &Workspace, libraries: &[Library]) -> Result<()> {
    let path: PathBuf = workspace.root.join(FILE);
    let done = if libraries.is_empty() {
        std::fs::remove_file(&path)
    } else {
        serde_json::to_string_pretty(libraries).map_err(std::io::Error::other).and_then(|text| std::fs::write(&path, text + "\n"))
    };
    done.map_err(|e| problem(format!("cannot write {}", path.display()), e.to_string(), "check the permissions and the free space"))
}

/// The rows that an environment needs and does not have.
pub fn lacking<'l>(libraries: &'l [Library], env: &Environment, additions: &Additions, selected: &[LockedPackage]) -> Vec<&'l Library> {
    let mut out: Vec<&Library> = Vec::new();
    for library in libraries {
        let has_it = env.conda.iter().chain(&additions.conda).any(|c| c.name == library.conda) || out.iter().any(|l| l.conda == library.conda);
        if !has_it && selected.iter().any(|p| p.name == library.package) {
            out.push(library);
        }
    }
    out
}

/// Finds conda packages with the libraries that the last test of an environment missed. Says what it finds and what not, and
/// returns the new rows.
pub fn find(store: &Store, env: &Environment, known: &[Library], result: &Path) -> Result<Vec<Library>> {
    let text = std::fs::read_to_string(result).map_err(|e| problem(format!("cannot read {}", result.display()), e.to_string(), "run `retread test` again"))?;
    let tested: Tested = serde_json::from_str(&text).map_err(|e| problem(format!("{} is not readable", result.display()), e.to_string(), "report it to retread"))?;
    let mut out: Vec<Library> = Vec::new();
    let _step = progress::step(format!("looks for the C libraries that `{}` misses", env.name));
    let subdirs: Vec<&str> = env.platforms.iter().map(|p| p.subdir.as_str()).collect();
    for Missing { package, version, libraries, modules, needed } in tested.missing_libraries {
        let package = PackageName::new(&package);
        let shown = libraries.iter().map(|name| name.trim_end_matches('*')).collect::<Vec<_>>().join(" or ");
        let has_conda_forge = env.channels.iter().any(|channel| channel.trim_end_matches('/').ends_with("conda-forge"));
        let found = if has_conda_forge {
            resolve::package_with_library(&tools::uv()?, store, &package, &version, &libraries, &subdirs)?
        } else {
            None
        };
        match found {
            Some((conda, _, library)) if known.iter().chain(&out).any(|l| l.package == package && l.conda == conda) => {
                println!("  library {package}: conda's {conda} is there and has {library}, and {package} still does not load");
            }
            Some((conda, _, library)) if !needed => {
                println!("  library {package}: {} needs {library}, which conda's {conda} has. Your code and the rest of {package} load without it, so it is not added", modules.join(", "));
            }
            Some((conda, version, library)) => {
                println!("  library {package}: it loads {library}, which conda's {conda} has, so that is added to {FILE}");
                out.push(Library { package, library, conda, version });
            }
            None => println!("  library {package}: it loads {shown}, and no conda-forge package with that was found; name the one that has it under [dependencies]"),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CondaRequirement, Location};

    #[test]
    fn a_library_is_added_once_and_only_where_its_package_is() {
        let library = |package: &str, conda: &str| Library { package: PackageName::new(package), library: "liba.so".into(), conda: conda.into(), version: "*".into() };
        let all = [library("hid", "libhidapi"), library("hid-too", "libhidapi"), library("soundfile", "libsndfile")];
        let env = Environment {
            name: "a".into(),
            features: Vec::new(),
            channels: Vec::new(),
            platforms: Vec::new(),
            conda: Vec::new(),
            pypi: Vec::new(),
            extra_indexes: Vec::new(),
            activation: Default::default(),
        };
        let selected = ["hid", "hid-too"].map(|name| LockedPackage { name: PackageName::new(name), version: "1".into(), index: None });
        let mut additions = Additions::default();
        assert_eq!(lacking(&all, &env, &additions, &selected), [&all[0]]);
        additions.conda.push(CondaRequirement { name: "libhidapi".into(), spec: "*".into(), at: Location { file: FILE.into(), line: None } });
        assert!(lacking(&all, &env, &additions, &selected).is_empty());
    }
}
