//! The environment's Python version and its standard library.
use crate::types::{Code, Environment, Problem, Result};
use pep440_rs::{Version, VersionSpecifiers};
use std::{collections::BTreeSet, str::FromStr};

/// `sys.stdlib_module_names` of each supported Python 3 minor version.
const TABLES: &[(u64, &str)] = &[
    (10, include_str!("stdlib/3.10.txt")),
    (11, include_str!("stdlib/3.11.txt")),
    (12, include_str!("stdlib/3.12.txt")),
    (13, include_str!("stdlib/3.13.txt")),
];
/// Bounds of the versions a spec is tried against. They reach past the tables so that an open or newer spec is noticed.
const MINORS: std::ops::RangeInclusive<u64> = 0..=30;
const PATCHES: std::ops::RangeInclusive<u64> = 0..=40;

pub struct Python {
    pub standard_library: BTreeSet<&'static str>,
    /// As written in pixi.retread.toml.
    pub spec: String,
    /// Minor and patch of every Python 3 that the spec allows.
    versions: Vec<(u64, u64)>,
}

impl Python {
    /// For example `3.11`.
    pub fn minor(&self) -> String {
        self.versions.first().map(|(minor, _)| format!("3.{minor}")).unwrap_or_default()
    }

    /// Whether some version of the environment satisfies a `requires-python`. One that is not PEP 440 is left to uv.
    pub fn satisfies(&self, requires: &str) -> bool {
        VersionSpecifiers::from_str(requires)
            .map_or(true, |r| self.versions.iter().any(|(minor, patch)| r.contains(&Version::new([3, *minor, *patch]))))
    }
}

/// Reads the Python of the environment. A version that is not known exactly to its minor is a problem.
pub fn read(env: &Environment) -> Result<Python> {
    let Some(python) = env.conda.iter().find(|c| c.name == "python") else {
        return Err(Problem::new(
            Code::PythonUnclear,
            "the environment does not declare python".into(),
            vec!["import detection needs the Python version to know the standard library".into()],
            None,
            "add `python = \"3.11.*\"` (your version) under [dependencies] in pixi.retread.toml".into(),
        ));
    };
    let problem = |why: String, fix: &str| {
        Problem::new(
            Code::PythonUnclear,
            format!("the Python version is not known from `{}`", python.spec),
            vec![why],
            Some(python.at.clone()),
            fix.into(),
        )
    };
    let version = match conda_table(&python.spec) {
        Some(table) => table.get("version").and_then(|v| v.as_str()).map(str::to_owned),
        None => Some(python.spec.clone()),
    };
    let Some(version) = version else {
        return Err(problem("the entry has no version".into(), "add `version = \"3.11.*\"` to the entry"));
    };
    let versions = allowed_versions(&version)
        .map_err(|why| problem(why, "write the version as `python = \"3.11.*\"`"))?;
    let minors = minors(&versions);
    let [minor] = minors.as_slice() else {
        let why = match (minors.first(), minors.last()) {
            (Some(first), Some(last)) => format!("it allows several minor versions, from 3.{first} to 3.{last}"),
            _ => "it allows no version of Python 3".into(),
        };
        return Err(problem(why, "name one minor version, for example `python = \"3.11.*\"`"));
    };
    let Some((_, table)) = TABLES.iter().find(|(known, _)| known == minor) else {
        let known: Vec<String> = TABLES.iter().map(|(m, _)| format!("3.{m}")).collect();
        return Err(problem(
            format!("there is no standard library table for Python 3.{minor}, only for {}", known.join(", ")),
            "use one of these versions, or add a table to retread/src/detect/stdlib",
        ));
    };
    let standard_library = table.lines().filter(|line| !line.is_empty() && !line.starts_with('#')).collect();
    Ok(Python { standard_library, spec: version, versions })
}

/// `intent` keeps a conda entry that is more than a version as the text of its inline table.
pub fn conda_table(spec: &str) -> Option<toml::Table> {
    if !spec.starts_with('{') {
        return None;
    }
    let mut entry: toml::Table = toml::from_str(&format!("entry = {spec}")).ok()?;
    match entry.remove("entry") {
        Some(toml::Value::Table(table)) => Some(table),
        _ => None,
    }
}

fn minors(versions: &[(u64, u64)]) -> Vec<u64> {
    versions.iter().map(|(minor, _)| *minor).collect::<BTreeSet<u64>>().into_iter().collect()
}

/// The minor and patch versions of Python 3 that a conda version spec allows.
fn allowed_versions(spec: &str) -> std::result::Result<Vec<(u64, u64)>, String> {
    // A build string follows a space or a single `=`: `3.11.* *_cpython`, `3.11.9=h1234_cpython`.
    let version = spec.split_whitespace().next().unwrap_or_default();
    let joined: String = if spec.contains(',') { spec.split_whitespace().collect() } else { version.to_owned() };
    let alternatives = joined
        .split('|')
        .map(|alternative| {
            let clauses: Vec<String> =
                alternative.split(',').filter(|c| !c.is_empty() && *c != "*").map(clause).collect();
            VersionSpecifiers::from_str(&clauses.join(",")).map_err(|e| e.to_string())
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(MINORS
        .flat_map(|minor| PATCHES.map(move |patch| (minor, patch)))
        .filter(|(minor, patch)| {
            let version = Version::new([3, *minor, *patch]);
            alternatives.iter().any(|a| a.contains(&version))
        })
        .collect())
}

/// One conda clause as PEP 440. `3.11`, `=3.11` and `3.11.*` all mean `==3.11.*`.
fn clause(text: &str) -> String {
    if text.starts_with(['<', '>', '!', '~']) || text.starts_with("==") {
        return text.to_owned();
    }
    let version = text.trim_start_matches('=');
    let version = version.split('=').next().unwrap_or(version);
    format!("=={}.*", version.trim_end_matches('*').trim_end_matches('.'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{CondaRequirement, Location};

    fn env(spec: &str) -> Environment {
        Environment {
            name: "test".into(),
            features: vec![],
            channels: vec![],
            platforms: vec![],
            conda: vec![CondaRequirement {
                name: "python".into(),
                spec: spec.into(),
                at: Location { file: "pixi.retread.toml".into(), line: Some(1) },
            }],
            pypi: vec![],
            extra_indexes: vec![],
            activation: Default::default(),
        }
    }

    #[test]
    fn conda_specs_name_one_minor_version() {
        for spec in ["3.11.*", "3.11", "=3.11", "==3.11.9", "3.11.9=h12_cpython", "3.11.* *_cpython", ">=3.11,<3.12", ">=3.11, <3.12"] {
            assert_eq!(allowed_versions(spec).map(|v| minors(&v)), Ok(vec![11]), "{spec}");
        }
    }

    #[test]
    fn the_table_matches_the_environment() {
        assert!(!read(&env("3.10.*")).unwrap().standard_library.contains("tomllib"));
        assert!(read(&env("3.11.*")).unwrap().standard_library.contains("tomllib"));
        assert!(read(&env("{ version = \"3.11.*\", channel = \"x\" }")).unwrap().standard_library.contains("tomllib"));
        assert!(read(&env("3.11.*")).unwrap().standard_library.contains("distutils"));
        assert!(!read(&env("3.12.*")).unwrap().standard_library.contains("distutils"));
    }

    #[test]
    fn requires_python_is_compared_with_the_environment() {
        let python = read(&env("3.11.*")).unwrap();
        for (requires, satisfied) in [(">=3.10", true), (">=3.11.4", true), (">=3.12,<3.13", false), ("^3.12", true)] {
            assert_eq!(python.satisfies(requires), satisfied, "{requires}");
        }
    }

    #[test]
    fn an_unknown_version_is_a_problem() {
        for spec in ["*", ">=3.11", "3.9.*", "3.14.*", "nonsense"] {
            assert!(read(&env(spec)).is_err(), "{spec}");
        }
    }
}
