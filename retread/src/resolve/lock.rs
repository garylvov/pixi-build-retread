//! Reading uv.lock: the selected packages, their files, and who depends on whom on one platform.
use crate::types::{PackageName, Source};
use anyhow::{Context, Result, anyhow, ensure};
use pep508_rs::{MarkerEnvironment, MarkerTree};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

pub(super) const PYPI: &str = "https://pypi.org/simple";

/// One `source = { ... }` table. A local project has another key (`directory`, `editable`), which nothing here needs.
#[derive(Debug, Default, Deserialize)]
pub(super) struct RawSource {
    pub(super) registry: Option<String>,
    git: Option<String>,
    url: Option<String>,
    path: Option<String>,
    #[serde(rename = "virtual")]
    virtual_: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct Wheel {
    url: Option<String>,
    path: Option<String>,
    filename: Option<String>,
    pub(super) hash: Option<String>,
}

impl Wheel {
    pub(super) fn filename(&self) -> Option<&str> {
        let whole = self.filename.as_deref().or(self.url.as_deref()).or(self.path.as_deref())?;
        whole.split(['?', '#']).next()?.rsplit('/').next()
    }

    pub(super) fn url(&self) -> Option<&str> {
        self.url.as_deref()
    }
}

#[derive(Debug, Deserialize)]
struct RawEdge {
    name: String,
    version: Option<String>,
    #[serde(default)]
    extra: Vec<String>,
    marker: Option<String>,
}

/// One entry of `[package.metadata] requires-dist`.
#[derive(Debug, Deserialize)]
pub(super) struct Declaration {
    pub(super) name: String,
    #[serde(default)]
    pub(super) extras: Vec<String>,
    pub(super) marker: Option<String>,
    pub(super) specifier: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct RawMetadata {
    #[serde(default)]
    requires_dist: Vec<Declaration>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct RawPackage {
    name: String,
    version: Option<String>,
    source: RawSource,
    #[serde(default)]
    resolution_markers: Vec<String>,
    #[serde(default)]
    dependencies: Vec<RawEdge>,
    #[serde(default)]
    optional_dependencies: BTreeMap<String, Vec<RawEdge>>,
    sdist: Option<toml::Table>,
    #[serde(default)]
    wheels: Vec<Wheel>,
    metadata: Option<RawMetadata>,
}

#[derive(Debug, Deserialize)]
struct RawLock {
    version: u32,
    #[serde(default)]
    package: Vec<RawPackage>,
}

#[derive(Debug)]
struct Edge {
    name: PackageName,
    version: Option<String>,
    extras: Vec<String>,
    marker: MarkerTree,
}

#[derive(Debug)]
pub(super) struct Package {
    pub(super) name: PackageName,
    /// uv leaves it out for a local project whose version is computed by its build.
    pub(super) version: Option<String>,
    pub(super) source: RawSource,
    pub(super) has_sdist: bool,
    pub(super) wheels: Vec<Wheel>,
    /// What the package declares. None when uv.lock does not say (index and git packages).
    pub(super) declared: Option<Vec<Declaration>>,
    markers: Vec<MarkerTree>,
    edges: Vec<Edge>,
    extra_edges: BTreeMap<String, Vec<Edge>>,
}

impl Package {
    pub(super) fn label(&self) -> String {
        match &self.version {
            Some(version) => format!("{} {version}", self.name),
            None => self.name.to_string(),
        }
    }

    /// A single wheel given by URL or path, or an index release: things that must have a fitting file.
    pub(super) fn is_release(&self) -> bool {
        self.source.registry.is_some() || self.source.url.is_some() || self.source.path.is_some()
    }

    pub(super) fn requirement_source(&self) -> Result<Source> {
        let source = &self.source;
        if let Some(registry) = &source.registry {
            // The index matters: a parent can name one that nobody else knows.
            return Ok(Source::Registry { index: (registry != PYPI).then(|| registry.clone()) });
        }
        if let Some(url) = &source.url {
            return Ok(Source::Url { url: url.clone() });
        }
        // `https://host/repo?subdirectory=a%2Fb&rev=main#<commit>`
        let git = source.git.as_deref().with_context(|| format!("{} is a local package", self.name))?;
        let (address, commit) = git
            .split_once('#')
            .with_context(|| format!("uv.lock: git source `{git}` has no commit"))?;
        let (url, query) = address.split_once('?').unwrap_or((address, ""));
        let subdirectory = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("subdirectory="))
            .map(|path| path.replace("%2F", "/").replace("%2f", "/"));
        Ok(Source::Git { url: url.to_string(), rev: Some(commit.to_string()), subdirectory })
    }
}

/// A package that is installed on one platform, with the extras asked of it and the packages it depends on there.
#[derive(Debug, Default)]
pub(super) struct Active {
    pub(super) extras: BTreeSet<String>,
    pub(super) children: BTreeSet<usize>,
}

#[derive(Debug)]
pub(super) struct Lock {
    pub(super) packages: Vec<Package>,
    root: usize,
}

fn marker(text: &str) -> Result<MarkerTree> {
    MarkerTree::from_str(text).map_err(|e| anyhow!("uv.lock: marker `{text}`: {e}"))
}

fn edges(raw: Vec<RawEdge>) -> Result<Vec<Edge>> {
    raw.into_iter()
        .map(|edge| {
            Ok(Edge {
                name: PackageName::new(&edge.name),
                version: edge.version,
                extras: edge.extra,
                marker: edge.marker.as_deref().map_or(Ok(MarkerTree::TRUE), marker)?,
            })
        })
        .collect()
}

impl Lock {
    /// `project` is the name of the generated project, the root of the graph.
    pub(super) fn parse(text: &str, project: &str) -> Result<Self> {
        let raw: RawLock = toml::from_str(text).context("uv.lock is not readable")?;
        ensure!(raw.version == 1, "uv.lock has format version {}, known is 1", raw.version);
        let packages = raw
            .package
            .into_iter()
            .map(|p| {
                let immutable = p.source.registry.is_some() || p.source.git.is_some();
                Ok(Package {
                    name: PackageName::new(&p.name),
                    version: p.version,
                    has_sdist: p.sdist.is_some(),
                    wheels: p.wheels,
                    // uv leaves the table out when there is nothing to declare, and always for index and git packages.
                    declared: (!immutable).then(|| p.metadata.unwrap_or_default().requires_dist),
                    source: p.source,
                    markers: p.resolution_markers.iter().map(|m| marker(m)).collect::<Result<_>>()?,
                    edges: edges(p.dependencies)?,
                    extra_edges: p
                        .optional_dependencies
                        .into_iter()
                        .map(|(extra, list)| Ok((extra, edges(list)?)))
                        .collect::<Result<_>>()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let root = packages
            .iter()
            .position(|p| p.source.virtual_.is_some() && p.name.as_str() == project)
            .context("uv.lock does not contain the generated project")?;
        Ok(Self { packages, root })
    }

    pub(super) fn is_root(&self, index: usize) -> bool {
        index == self.root
    }

    fn target(&self, edge: &Edge, on: &MarkerEnvironment) -> Result<usize> {
        self.packages
            .iter()
            .position(|p| {
                p.name == edge.name
                    && (edge.version.is_none() || p.version == edge.version)
                    && (p.markers.is_empty() || p.markers.iter().any(|m| m.evaluate(on, &[])))
            })
            .with_context(|| format!("uv.lock: no package entry for the dependency `{}`", edge.name))
    }

    /// The direct dependencies of a package on one platform, each with the extras that are asked for.
    pub(super) fn direct(&self, index: usize, extras: &BTreeSet<String>, on: &MarkerEnvironment) -> Result<BTreeMap<usize, BTreeSet<String>>> {
        let package = &self.packages[index];
        let mut found: BTreeMap<usize, BTreeSet<String>> = BTreeMap::new();
        let of_extras = extras.iter().filter_map(|extra| package.extra_edges.get(extra)).flatten();
        for edge in package.edges.iter().chain(of_extras).filter(|edge| edge.marker.evaluate(on, &[])) {
            found.entry(self.target(edge, on)?).or_default().extend(edge.extras.iter().cloned());
        }
        Ok(found)
    }

    /// Everything reachable from the project on one platform.
    pub(super) fn active(&self, on: &MarkerEnvironment) -> Result<BTreeMap<usize, Active>> {
        let mut found: BTreeMap<usize, Active> = BTreeMap::new();
        let mut seen: BTreeSet<(usize, Option<String>)> = BTreeSet::new();
        let mut queue = vec![(self.root, None)];
        while let Some((index, extra)) = queue.pop() {
            if !seen.insert((index, extra.clone())) {
                continue;
            }
            let package = &self.packages[index];
            let active = found.entry(index).or_default();
            // uv does not write an extra that adds nothing.
            let list = match &extra {
                None => Some(&package.edges),
                Some(extra) => {
                    active.extras.insert(extra.clone());
                    package.extra_edges.get(extra)
                }
            };
            for edge in list.into_iter().flatten() {
                if !edge.marker.evaluate(on, &[]) {
                    continue;
                }
                let child = self.target(edge, on)?;
                active.children.insert(child);
                queue.push((child, None));
                queue.extend(edge.extras.iter().map(|e| (child, Some(e.clone()))));
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolve::platform::Target;
    use crate::types::Platform;

    const LOCK: &str = include_str!("../../tests/fixtures/resolve/extras_and_markers.uv.lock");

    fn linux() -> MarkerEnvironment {
        let platform = Platform {
            name: "linux-64".into(),
            subdir: "linux-64".into(),
            virtual_packages: BTreeMap::new(),
        };
        Target::new(&platform, (3, 12)).unwrap().markers
    }

    #[test]
    fn only_requested_extras_and_true_markers_are_followed() {
        let lock = Lock::parse(LOCK, "probe").unwrap();
        let active = lock.active(&linux()).unwrap();
        let names: Vec<_> = active.keys().map(|i| lock.packages[*i].name.as_str()).collect();
        assert_eq!(names, ["click", "h11", "probe", "uvicorn", "uvloop"]);
        let uvicorn = lock.packages.iter().position(|p| p.name.as_str() == "uvicorn").unwrap();
        assert_eq!(active[&uvicorn].extras, BTreeSet::from(["standard".to_string()]));
        assert_eq!(active[&uvicorn].children.len(), 3);
    }

    #[test]
    fn a_git_source_becomes_a_requirement_source() {
        let lock = Lock::parse(LOCK, "probe").unwrap();
        let package = lock.packages.iter().find(|p| p.name.as_str() == "isaaclab").unwrap();
        assert_eq!(
            package.requirement_source().unwrap(),
            Source::Git {
                url: "https://github.com/isaac-sim/IsaacLab.git".into(),
                rev: Some("37ddf626871758333d6ed89cf64ad702aef127d0".into()),
                subdirectory: Some("source/isaaclab".into()),
            }
        );
        assert!(package.declared.is_none());
    }
}
