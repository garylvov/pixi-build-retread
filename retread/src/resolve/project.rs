//! The generated uv project of one solve.
use crate::types::{Compiled, LockedPackage, PackageName, Requirement, Source};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

pub(super) const NAME: &str = "retread-environment";

/// Requirements that replace what packages ask for.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Overrides {
    /// Replace every requirement on a package, also those of the project itself.
    pub(super) everywhere: Vec<Requirement>,
    /// Replace only what one package, the key, asks for. uv accepts no source in these.
    pub(super) scoped: BTreeMap<PackageName, Vec<Requirement>>,
}

/// What a release asks for, stated to uv in place of what it would read.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Stated {
    pub(super) requires: Vec<String>,
    pub(super) extras: BTreeSet<String>,
}

/// Everything one `uv lock` run is asked.
pub(super) struct Project<'a> {
    /// The workspace root, which every `Source::Path` is relative to.
    pub(super) root: &'a Path,
    pub(super) python: (u64, u64),
    /// `tool.uv.environments`
    pub(super) environments: &'a BTreeSet<String>,
    pub(super) indexes: &'a [String],
    pub(super) dependencies: Vec<Requirement>,
    pub(super) constraints: Vec<Requirement>,
    pub(super) overrides: Overrides,
    /// Packages left out of the graph altogether.
    pub(super) removed: Vec<PackageName>,
    /// Releases conda provides. uv must select them without building them.
    pub(super) not_built: Vec<(PackageName, String)>,
    /// Projects that uv must not build, because their build needs packages of the environment.
    pub(super) compiled: &'a [Compiled],
    /// Releases for which uv reads the requirements of a file for another platform.
    pub(super) stated: BTreeMap<(PackageName, String), Stated>,
    /// Packages whose index in the `tool.uv.sources` of a dependency is not used. uv skips the whole entry, also one of
    /// this project, so a package with a stated source is never in here.
    pub(super) sources_ignored: Vec<PackageName>,
    /// The versions of the last lock.
    pub(super) held: &'a [LockedPackage],
}

/// A uv.lock that holds only versions. It never fits the project, so uv always solves again, and prefers these.
#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct HeldLock<'a> {
    version: u32,
    requires_python: String,
    package: Vec<HeldPackage<'a>>,
}

#[derive(Serialize)]
struct HeldPackage<'a> {
    name: &'a str,
    version: &'a str,
    source: HeldSource<'a>,
}

#[derive(Serialize)]
struct HeldSource<'a> {
    registry: &'a str,
}

#[derive(Serialize)]
struct Pyproject {
    project: ProjectTable,
    tool: Tool,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct ProjectTable {
    name: &'static str,
    version: &'static str,
    requires_python: String,
    dependencies: Vec<String>,
}

#[derive(Serialize)]
struct Tool {
    uv: Uv,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct Uv {
    package: bool,
    environments: Vec<String>,
    index_strategy: &'static str,
    no_sources_package: Vec<String>,
    constraint_dependencies: Vec<String>,
    override_dependencies: Vec<Override>,
    index: Vec<Index>,
    dependency_metadata: Vec<Metadata>,
    sources: BTreeMap<String, Vec<SourceEntry>>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Override {
    Everywhere(String),
    Scoped { package: Scope, dependencies: Vec<String> },
}

#[derive(Serialize)]
struct Scope {
    name: String,
}

#[derive(Serialize)]
struct Index {
    name: String,
    url: String,
    explicit: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct Metadata {
    name: String,
    version: String,
    requires_dist: Vec<String>,
    provides_extra: Vec<String>,
}

#[derive(Clone, Default, PartialEq, Serialize)]
struct SourceEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    index: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subdirectory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    editable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    package: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    marker: Option<String>,
}

/// `name[extras]specifier ; marker`. Where a package comes from is written in `tool.uv.sources`.
fn pep508(r: &Requirement) -> String {
    let mut out = r.name.to_string();
    if !r.extras.is_empty() {
        out.push_str(&format!("[{}]", r.extras.join(",")));
    }
    if matches!(r.source, Source::Registry { .. }) {
        out.push_str(&r.specifier);
    }
    if let Some(marker) = &r.marker {
        out.push_str(&format!(" ; {marker}"));
    }
    out
}

impl Project<'_> {
    fn requires_python(&self) -> String {
        format!("=={}.{}.*", self.python.0, self.python.1)
    }

    /// The uv.lock to start from. None when there is nothing to hold.
    pub(super) fn held_lock(&self) -> Result<Option<String>, toml::ser::Error> {
        let package: Vec<HeldPackage> = self
            .held
            .iter()
            .filter_map(|p| {
                let registry = p.index.as_deref()?;
                Some(HeldPackage { name: p.name.as_str(), version: &p.version, source: HeldSource { registry } })
            })
            .collect();
        if package.is_empty() {
            return Ok(None);
        }
        toml::to_string(&HeldLock { version: 1, requires_python: self.requires_python(), package }).map(Some)
    }

    pub(super) fn render(&self) -> Result<String, toml::ser::Error> {
        let mut index: Vec<Index> = Vec::new();
        for url in self.indexes {
            if index.iter().all(|i| i.url != *url) {
                index.push(Index { name: format!("extra-{}", index.len()), url: url.clone(), explicit: false });
            }
        }
        let mut sources: BTreeMap<String, Vec<SourceEntry>> = BTreeMap::new();
        for r in &self.dependencies {
            let Some(mut entry) = source_entry(&r.source, self.root, &mut index) else {
                continue;
            };
            let entries = sources.entry(r.name.to_string()).or_default();
            // One source for a package holds everywhere; several are told apart by their markers.
            if !entries.iter().any(|e| SourceEntry { marker: None, ..e.clone() } == entry) {
                entry.marker = r.marker.clone();
                entries.push(entry);
            }
        }
        for (name, entries) in &mut sources {
            let elsewhere = |r: &Requirement| r.name.as_str() == name && r.source == (Source::Registry { index: None });
            if let [only] = entries.as_mut_slice()
                && !self.dependencies.iter().any(elsewhere)
            {
                only.marker = None;
            }
        }
        let everywhere = self.overrides.everywhere.iter().map(pep508);
        let removed = self.removed.iter().map(|name| format!("{name} ; {}", super::NEVER));
        let scoped = self.overrides.scoped.iter().map(|(parent, list)| Override::Scoped {
            package: Scope { name: parent.to_string() },
            dependencies: list.iter().map(pep508).collect(),
        });
        let overrides = everywhere.chain(removed).map(Override::Everywhere).chain(scoped).collect();
        toml::to_string(&Pyproject {
            project: ProjectTable {
                name: NAME,
                version: "0",
                requires_python: self.requires_python(),
                dependencies: self.dependencies.iter().map(pep508).collect(),
            },
            tool: Tool {
                uv: Uv {
                    package: false,
                    environments: self.environments.iter().cloned().collect(),
                    index_strategy: "unsafe-best-match",
                    no_sources_package: self.sources_ignored.iter().map(ToString::to_string).collect(),
                    constraint_dependencies: self.constraints.iter().map(pep508).collect(),
                    override_dependencies: overrides,
                    index,
                    dependency_metadata: self
                        .compiled
                        .iter()
                        .map(|c| Metadata {
                            name: c.name.to_string(),
                            version: c.version.clone(),
                            requires_dist: c.requires_dist(),
                            provides_extra: c.extras.keys().cloned().collect(),
                        })
                        .chain(self.not_built.iter().map(|(name, version)| Metadata {
                            name: name.to_string(),
                            version: version.clone(),
                            requires_dist: Vec::new(),
                            provides_extra: Vec::new(),
                        }))
                        .chain(self.stated.iter().map(|((name, version), stated)| Metadata {
                            name: name.to_string(),
                            version: version.clone(),
                            requires_dist: stated.requires.clone(),
                            provides_extra: stated.extras.iter().cloned().collect(),
                        }))
                        .collect(),
                    sources,
                },
            },
        })
    }
}

fn source_entry(source: &Source, root: &Path, index: &mut Vec<Index>) -> Option<SourceEntry> {
    Some(match source {
        Source::Registry { index: None } => return None,
        Source::Registry { index: Some(url) } => {
            let name = match index.iter().find(|i| i.url == *url) {
                Some(known) => known.name.clone(),
                None => {
                    let name = format!("only-{}", index.len());
                    index.push(Index { name: name.clone(), url: url.clone(), explicit: true });
                    name
                }
            };
            SourceEntry { index: Some(name), ..Default::default() }
        }
        Source::Url { url } => {
            // uv takes the subdirectory of an archive as a separate key.
            let (url, subdirectory) = match url.split_once("#subdirectory=") {
                Some((url, subdirectory)) => (url, Some(subdirectory.to_string())),
                None => (url.as_str(), None),
            };
            SourceEntry { url: Some(url.to_string()), subdirectory, ..Default::default() }
        }
        Source::Git { url, rev, subdirectory } => SourceEntry {
            git: Some(url.strip_prefix("git+").unwrap_or(url).to_string()),
            rev: rev.clone(),
            subdirectory: subdirectory.clone(),
            ..Default::default()
        },
        // Never editable here, whatever pixi.retread.toml says: that matters only for the installation, and pixi locks without it too.
        // uv keeps what it builds of an editable project in another place, where pixi does not find it. Pixi then builds the
        // project again, and installs the whole environment first.
        Source::Path { path, .. } => {
            let path = root.join(path);
            // A project without a build system is a package for pixi. uv accepts the key only for a folder.
            let package = path.is_dir().then_some(true);
            SourceEntry { path: Some(path), editable: Some(false), package, ..Default::default() }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Location;

    fn requirement(name: &str, specifier: &str, source: Source) -> Requirement {
        Requirement {
            name: PackageName::new(name),
            extras: Vec::new(),
            specifier: specifier.into(),
            marker: None,
            source,
            at: Location { file: "pixi.retread.toml".into(), line: Some(1) },
        }
    }

    #[test]
    fn sources_indexes_and_overrides_are_written() {
        let cu128 = "https://download.pytorch.org/whl/cu128";
        let mut uvicorn = requirement("uvicorn", "==0.29.0", Source::Registry { index: None });
        uvicorn.extras = vec!["standard".into()];
        uvicorn.marker = Some("sys_platform == 'linux'".into());
        let project = Project {
            root: Path::new("/work/space"),
            python: (3, 11),
            environments: &BTreeSet::from(["sys_platform == 'linux'".to_string()]),
            indexes: &["https://pypi.nvidia.com".to_string()],
            dependencies: vec![
                requirement("torch", "==2.7.0", Source::Registry { index: Some(cu128.into()) }),
                requirement("torchvision", "==0.22.0", Source::Registry { index: Some(cu128.into()) }),
                requirement(
                    "isaaclab",
                    "",
                    Source::Git {
                        url: "https://github.com/isaac-sim/IsaacLab.git".into(),
                        rev: Some("37ddf62".into()),
                        subdirectory: Some("source/isaaclab".into()),
                    },
                ),
                requirement("assets", "", Source::Path { path: "source/assets".into(), editable: true }),
            ],
            constraints: Vec::new(),
            overrides: Overrides {
                everywhere: vec![uvicorn],
                scoped: BTreeMap::from([(PackageName::new("kernel"), vec![requirement("scipy", "", Source::Registry { index: None })])]),
            },
            removed: vec![PackageName::new("numpy")],
            not_built: vec![(PackageName::new("flatdict"), "4.0.1".into())],
            stated: BTreeMap::new(),
            sources_ignored: vec![PackageName::new("mujoco")],
            compiled: &[],
            held: &[
                LockedPackage { name: PackageName::new("numpy"), version: "2.2.6".into(), index: Some("https://pypi.org/simple".into()) },
                LockedPackage { name: PackageName::new("isaaclab"), version: "0.54.2".into(), index: None },
            ],
        };
        let held: toml::Table = toml::from_str(&project.held_lock().unwrap().unwrap()).unwrap();
        assert_eq!(held["package"].as_array().unwrap().len(), 1);
        assert_eq!(held["package"][0]["source"]["registry"].as_str(), Some("https://pypi.org/simple"));
        let text = project.render().unwrap();
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        let uv = &parsed["tool"]["uv"];
        assert_eq!(parsed["project"]["requires-python"].as_str(), Some("==3.11.*"));
        assert_eq!(uv["no-sources-package"][0].as_str(), Some("mujoco"));
        assert_eq!(uv["index"].as_array().unwrap().len(), 2);
        assert_eq!(uv["index"][1]["explicit"].as_bool(), Some(true));
        assert_eq!(uv["sources"]["torch"][0]["index"], uv["index"][1]["name"]);
        assert_eq!(uv["sources"]["isaaclab"][0]["subdirectory"].as_str(), Some("source/isaaclab"));
        assert_eq!(uv["sources"]["assets"][0]["path"].as_str(), Some("/work/space/source/assets"));
        // As pixi locks it, so that pixi finds what uv has built.
        assert_eq!(uv["sources"]["assets"][0]["editable"].as_bool(), Some(false));
        let overrides = uv["override-dependencies"].as_array().unwrap();
        assert_eq!(
            overrides.iter().filter_map(|o| o.as_str()).collect::<Vec<_>>(),
            ["uvicorn[standard]==0.29.0 ; sys_platform == 'linux'", "numpy ; python_version < '0'"]
        );
        assert_eq!(overrides[2]["package"]["name"].as_str(), Some("kernel"));
        assert_eq!(overrides[2]["dependencies"][0].as_str(), Some("scipy"));
        assert_eq!(uv["dependency-metadata"][0]["name"].as_str(), Some("flatdict"));
    }
}
