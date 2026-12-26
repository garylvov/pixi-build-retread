//! Which distribution provides a module: declared names and the committed table `modules.toml`, nothing else.
use crate::types::{Code, PackageName, Problem, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

pub const TABLE: &str = include_str!("modules.toml");

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    distributions: Vec<String>,
    conda: Vec<String>,
    add: bool,
}

pub struct Modules(BTreeMap<String, Entry>);

/// Names that the environment will have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Names {
    pub pypi: BTreeSet<PackageName>,
    pub conda: BTreeSet<PackageName>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Provider {
    Declared,
    Known(PackageName),
    /// The table knows providers but leaves the choice to the user.
    Choice(Vec<String>),
    Unknown,
}

impl Modules {
    pub fn load() -> Result<Self> {
        toml::from_str(TABLE).map(Self).map_err(|e| {
            Problem::new(
                Code::Internal,
                "the table retread/src/detect/modules.toml is broken".into(),
                vec![e.to_string()],
                None,
                "this is a bug in retread; correct the table".into(),
            )
        })
    }

    /// Shortens a dotted import to the part that decides its distribution: the longest table key, or the top level.
    pub fn key<'a>(&self, dotted: &'a str) -> &'a str {
        let ends = dotted.match_indices('.').map(|(at, _)| at).chain([dotted.len()]);
        let prefixes: Vec<&'a str> = ends.map(|end| &dotted[..end]).collect();
        let known = prefixes.iter().rev().find(|prefix| self.0.contains_key(**prefix));
        known.or(prefixes.first()).copied().unwrap_or(dotted)
    }

    pub fn provider(&self, module: &str, names: &Names) -> Provider {
        let Some(entry) = self.0.get(module) else {
            // A declared distribution covers the module of the same name. This only ever avoids an addition.
            return if names.has(&PackageName::new(module)) { Provider::Declared } else { Provider::Unknown };
        };
        if entry.is_in(names) {
            return Provider::Declared;
        }
        match entry.distributions.first() {
            Some(first) if entry.add => Provider::Known(PackageName::new(first)),
            _ => Provider::Choice(entry.distributions.clone()),
        }
    }

    /// Whether `name` or another distribution of the same modules is declared, `opencv-python-headless` for example.
    pub fn is_declared(&self, name: &PackageName, names: &Names) -> bool {
        names.has(name)
            || self.0.values().any(|e| {
                // `setuptools` and `usd-core` also stand in entries that only report. Those say nothing about each other.
                e.add && e.distributions.iter().any(|d| PackageName::new(d) == *name) && e.is_in(names)
            })
    }
}

impl Entry {
    fn is_in(&self, names: &Names) -> bool {
        self.distributions.iter().any(|d| names.has(&PackageName::new(d)))
            || self.conda.iter().any(|c| names.conda.contains(&PackageName::new(c)))
    }
}

impl Names {
    pub fn has(&self, name: &PackageName) -> bool {
        self.pypi.contains(name) || self.conda.contains(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(pypi: &[&str], conda: &[&str]) -> Names {
        let set = |names: &[&str]| names.iter().map(|n| PackageName::new(n)).collect();
        Names { pypi: set(pypi), conda: set(conda) }
    }

    #[test]
    fn every_entry_names_a_distribution() {
        assert!(Modules::load().unwrap().0.values().all(|e| !e.distributions.is_empty()));
    }

    #[test]
    fn the_longest_key_wins() {
        let modules = Modules::load().unwrap();
        assert_eq!(modules.key("google.protobuf.message"), "google.protobuf");
        assert_eq!(modules.key("google.cloud.storage"), "google");
        assert_eq!(modules.key("foo.bar"), "foo");
    }

    #[test]
    fn a_module_is_never_guessed_to_be_a_distribution() {
        let modules = Modules::load().unwrap();
        assert_eq!(modules.provider("some_module", &names(&[], &[])), Provider::Unknown);
        assert_eq!(modules.provider("some_module", &names(&["some-module"], &[])), Provider::Declared);
    }

    #[test]
    fn other_distributions_and_conda_names_count_as_declared() {
        let modules = Modules::load().unwrap();
        assert_eq!(modules.provider("cv2", &names(&[], &[])), Provider::Known(PackageName::new("opencv-python")));
        assert_eq!(modules.provider("cv2", &names(&["opencv-python-headless"], &[])), Provider::Declared);
        assert_eq!(modules.provider("torch", &names(&[], &["pytorch"])), Provider::Declared);
        // conda's `yaml` is the C library. PyPI has no such name, so a conda entry must not cover pyyaml.
        assert_eq!(modules.provider("yaml", &names(&[], &["yaml"])), Provider::Known(PackageName::new("pyyaml")));
        assert!(modules.is_declared(&PackageName::new("torch"), &names(&[], &["pytorch"])));
    }
}
