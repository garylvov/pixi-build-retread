//! Projects whose build needs packages of the environment, such as a setup.py that imports torch. pixi cannot ask them for
//! their dependencies, because torch is not installed yet at that moment. So `.retread/build/` gets a small project for each
//! that states what detection read, and that compiles the real one when pixi installs it, after everything else.
use crate::types::{Code, Compiled, Problem, Requirement, Result, Source};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::{Path, PathBuf}};

/// In `.retread`.
pub const FOLDER: &str = "build";
/// In the dist-info folder of an optional project that did not compile, with the errors. `compile_project.py` writes it.
pub const NOT_COMPILED: &str = "retread-not-compiled.txt";
const BACKEND: &str = "compile_project";
const BACKEND_TEXT: &str = include_str!("compile_project.py");

/// `source.json`, which the backend reads.
#[derive(Serialize)]
struct Told<'a> {
    name: &'a str,
    version: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    git: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rev: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    subdirectory: &'a str,
    /// Of a folder in the workspace, so that a change of its files compiles it again.
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<&'a str>,
    cuda: bool,
    headers: &'a [String],
    newer_standard: bool,
    optional: &'a [String],
    needs: &'a [String],
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct Pyproject<'a> {
    project: ProjectTable<'a>,
    build_system: BuildSystem,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct ProjectTable<'a> {
    name: &'a str,
    version: &'a str,
    dependencies: &'a [String],
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    optional_dependencies: &'a std::collections::BTreeMap<String, Vec<String>>,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct BuildSystem {
    requires: [&'static str; 0],
    build_backend: &'static str,
    backend_path: [&'static str; 1],
}

/// The files of the small project, in a fixed order.
fn files(compiled: &Compiled) -> Vec<(String, String)> {
    let (git, rev, path, subdirectory) = match &compiled.source {
        Source::Git { url, rev, subdirectory } => {
            (Some(url.strip_prefix("git+").unwrap_or(url)), rev.as_deref(), None, subdirectory.as_deref().unwrap_or(""))
        }
        Source::Path { path, .. } => (None, None, Some(Path::new("../../..").join(path).to_string_lossy().into_owned()), ""),
        // Detection only reads folders and repositories.
        Source::Registry { .. } | Source::Url { .. } => (None, None, None, ""),
    };
    let name = compiled.name.as_str();
    let told = Told {
        name,
        version: &compiled.version,
        git,
        rev,
        path,
        subdirectory,
        digest: compiled.digest.as_deref(),
        cuda: compiled.cuda,
        headers: &compiled.headers,
        newer_standard: compiled.newer_standard,
        optional: &compiled.optional,
        needs: &compiled.needs,
    };
    let pyproject = Pyproject {
        project: ProjectTable {
            name,
            version: &compiled.version,
            dependencies: &compiled.dependencies,
            optional_dependencies: &compiled.extras,
        },
        build_system: BuildSystem { requires: [], build_backend: BACKEND, backend_path: ["."] },
    };
    let pyproject = toml::to_string(&pyproject).expect("the project holds only strings");
    let told = serde_json::to_string_pretty(&told).expect("the source holds only strings");
    vec![
        ("pyproject.toml".into(), format!("# Written by retread. Do not edit; commit this folder.\n{pyproject}")),
        ("source.json".into(), format!("{told}\n")),
        (format!("{BACKEND}.py"), BACKEND_TEXT.into()),
    ]
}

/// The folder in `.retread/build`. Environments with the same content share it.
fn folder(compiled: &Compiled) -> String {
    let mut hash = Sha256::new();
    for (_, text) in files(compiled) {
        hash.update(text);
    }
    format!("{}-{}", compiled.name, &format!("{:x}", hash.finalize())[..8])
}

/// The entry of the generated manifest, relative to the workspace.
pub fn requirement(compiled: &Compiled, stated: Option<&Requirement>) -> Requirement {
    Requirement {
        name: compiled.name.clone(),
        extras: stated.map(|r| r.extras.clone()).unwrap_or_default(),
        specifier: String::new(),
        marker: stated.and_then(|r| r.marker.clone()),
        source: Source::Path { path: PathBuf::from(".retread").join(FOLDER).join(folder(compiled)), editable: false },
        at: compiled.at.clone(),
    }
}

/// Writes the projects to `.retread` and removes those of earlier locks.
pub fn write<'a>(retread: &Path, all: impl Iterator<Item = &'a Compiled>) -> Result<()> {
    let root = retread.join(FOLDER);
    let problem = |path: &Path, e: std::io::Error| {
        let what = format!("cannot write {}", path.display());
        Problem::new(Code::FileAccess, what, vec![e.to_string()], None, "check permissions and free space".into())
    };
    let mut wanted = BTreeSet::new();
    for compiled in all {
        let name = folder(compiled);
        let folder = root.join(&name);
        if !wanted.insert(name) {
            continue;
        }
        std::fs::create_dir_all(&folder).map_err(|e| problem(&folder, e))?;
        for (file, text) in files(compiled) {
            let path = folder.join(file);
            // uv compiles again when the time of a file changes.
            if std::fs::read(&path).ok().as_deref() != Some(text.as_bytes()) {
                std::fs::write(&path, text).map_err(|e| problem(&path, e))?;
            }
        }
    }
    let Ok(entries) = std::fs::read_dir(&root) else { return Ok(()) };
    for entry in entries.flatten().filter(|entry| !wanted.contains(&*entry.file_name().to_string_lossy())) {
        let folder = entry.path();
        // Only what retread wrote. A folder with other files stays.
        for file in ["pyproject.toml", "source.json", "compile_project.py"] {
            let _ = std::fs::remove_file(folder.join(file));
        }
        let _ = std::fs::remove_dir(&folder);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Location, PackageName};

    #[test]
    fn the_backend_writes_the_file_that_install_looks_for() {
        assert!(BACKEND_TEXT.contains(NOT_COMPILED));
    }

    #[test]
    fn a_project_states_its_metadata_and_old_ones_go() {
        let dir = tempfile::tempdir().unwrap();
        let mut compiled = Compiled {
            name: PackageName::new("fused-ssim"),
            version: "1.0".into(),
            source: Source::Git { url: "git+https://x.org/a".into(), rev: Some("abc".into()), subdirectory: None },
            dependencies: vec!["torch".into()],
            extras: Default::default(),
            needs: vec!["torch".into()],
            cuda: true,
            headers: Vec::new(),
            newer_standard: false,
            optional: Vec::new(),
            digest: None,
            at: Location { file: "setup.py".into(), line: None },
        };
        write(dir.path(), [&compiled, &compiled].into_iter()).unwrap();
        let first = dir.path().join(FOLDER).join(folder(&compiled));
        let text = std::fs::read_to_string(first.join("pyproject.toml")).unwrap();
        let read: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(read["project"]["dependencies"][0].as_str(), Some("torch"));
        assert_eq!(read["build-system"]["build-backend"].as_str(), Some("compile_project"));
        let told: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(first.join("source.json")).unwrap()).unwrap();
        assert_eq!(told["git"], "https://x.org/a");

        compiled.source = Source::Path { path: "ext/ssim".into(), editable: true };
        write(dir.path(), std::iter::once(&compiled)).unwrap();
        assert!(!first.exists());
        let told = std::fs::read_to_string(dir.path().join(FOLDER).join(folder(&compiled)).join("source.json")).unwrap();
        assert!(told.contains("\"../../../ext/ssim\""));
    }
}
