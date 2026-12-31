//! The known facts of `facts.toml`, applied to one environment. A top-level entry always wins: a fact that it
//! contradicts is recorded as a decision, or is a `Problem` when the entry cannot meet a security minimum.
//! A PyPI addition with the name of a top-level entry supplies a source.
//! It carries a version only where that entry states none, or where the version names a build of the stated one; otherwise its
//! specifier is empty.

use std::{collections::{BTreeMap, BTreeSet}, str::FromStr, sync::LazyLock};

use pep440_rs::{Version, VersionSpecifiers};
use serde::Deserialize;

use crate::{
    libraries::{self, Library},
    types::{
        Additions, Code, CondaRequirement, Decision, Environment, Found, LockedPackage, Location, PackageName, Problem, Requirement,
        Result, Source,
    },
};

/// Part of the input key of every lock. Raise it whenever `facts.toml` or the rules here change a result.
pub const VERSION: &str = "14";
/// Equal to `facts.toml`; a test checks it.
pub const MINIMUM_PIXI: &str = "0.86.0";
/// Equal to `facts.toml`; a test checks it.
pub const MINIMUM_UV: &str = "0.13.10";

static FACTS: LazyLock<Facts> = LazyLock::new(|| {
    toml::from_str(include_str!("facts.toml")).expect("facts.toml is checked by a test")
});

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Facts {
    minimum: Minimums,
    cpp_library: CppLibrary,
    torch: Torch,
    torch_builds: TorchBuilds,
    unstated: Vec<Unstated>,
    needs_conda: Vec<NeedsConda>,
    compiler: BTreeMap<String, Floor>,
    activation: Vec<Activation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct Minimums {
    uv: Floor,
    pixi: Floor,
    python: Floor,
    pip: PipFloor,
    certifi: Floor,
    ca_certificates: Floor,
    sigstore: Floor,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Floor {
    version: String,
    reason: String,
    #[serde(rename = "source")]
    _source: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PipFloor {
    version: String,
    reason: String,
    #[serde(rename = "source")]
    _source: String,
    conda_needs_python: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CppLibrary {
    conda: String,
    reason: String,
    #[serde(rename = "source")]
    _source: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Torch {
    index_base: String,
    reason: String,
    #[serde(rename = "source")]
    _source: String,
    release: Vec<TorchRelease>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TorchRelease {
    torch: String,
    // Absent means the pairing is not verified.
    torchvision: Option<String>,
    torchaudio: Option<String>,
    cuda: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TorchBuilds {
    index: String,
    reason: String,
    #[serde(rename = "source")]
    _source: String,
    packages: Vec<String>,
    from_source: Vec<FromSource>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FromSource {
    package: String,
    repository: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Unstated {
    package: String,
    with: String,
    reason: String,
    #[serde(rename = "source")]
    _source: String,
    fits: Vec<Fits>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NeedsConda {
    package: String,
    conda: String,
    version: String,
    reason: String,
    #[serde(rename = "source")]
    _source: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fits {
    is: String,
    versions: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Activation {
    when_conda: Vec<String>,
    name: String,
    value: String,
    reason: String,
    #[serde(rename = "source")]
    _source: String,
}

/// What has to change so that the selected packages fit each other: the limits that no metadata states, torchvision and torchaudio
/// of the release of torch and from the same index, and the conda packages whose libraries a selected package loads. `libraries`
/// is what `retread test` found about those. PyPI has
/// torchvision and torchaudio for one CUDA version only, and a package that asks for them can mean those of another torch.
pub fn companions(env: &Environment, additions: &Additions, selected: &[LockedPackage], libraries: &[Library]) -> Additions {
    let mut out = Additions::default();
    for pair in &FACTS.unstated {
        let version = |name: &str| Version::from_str(&selected.iter().find(|p| p.name.as_str() == name)?.version).ok();
        let (Some(other), Some(ours)) = (version(&pair.with), version(&pair.package)) else { continue };
        let allows = |limits: &str, version: &Version| VersionSpecifiers::from_str(limits).is_ok_and(|limits| limits.contains(version));
        // A version that the table does not know, such as an older torch, proves nothing.
        let Some(fits) = pair.fits.iter().find(|fits| allows(&fits.is, &other)) else { continue };
        let name = PackageName::new(&pair.package);
        // Once is enough: a limit of pixi.retread.toml can win against it.
        if allows(&fits.versions, &ours) || additions.pypi.iter().chain(&out.pypi).any(|r| r.name == name && r.at == at()) {
            continue;
        }
        out.pypi.push(Requirement {
            name,
            extras: Vec::new(),
            specifier: fits.versions.clone(),
            marker: None,
            source: Source::Registry { index: None },
            at: at(),
        });
        out.decisions.push(Decision::KnownFact { entry: format!("{} {}", pair.package, fits.versions), reason: format!("{}; this is for {} {other}", pair.reason, pair.with) });
    }
    for need in &FACTS.needs_conda {
        let has_it = env.conda.iter().chain(&additions.conda).any(|c| c.name == need.conda);
        if has_it || !selected.iter().any(|p| p.name.as_str() == need.package) {
            continue;
        }
        out.conda.push(CondaRequirement { name: need.conda.clone(), spec: need.version.clone(), at: at() });
        out.decisions.push(Decision::KnownFact { entry: format!("{} {}", need.conda, need.version), reason: need.reason.clone() });
    }
    for library in libraries::lacking(libraries, env, additions, selected) {
        let at = Location { file: libraries::FILE.into(), line: None };
        out.conda.push(CondaRequirement { name: library.conda.clone(), spec: library.version.clone(), at: at.clone() });
        let reason = format!("{} loads {} and does not bring it; `retread test` found it in this conda package", library.package, library.library);
        out.decisions.push(Decision::Detected { package: PackageName::new(&library.conda), found: Found::ByRetread, reason, at });
    }
    let index_of = |name: &str| selected.iter().find(|p| p.name.as_str() == name);
    let Some(index) = index_of("torch").and_then(|torch| torch.index.as_ref()) else { return out };
    if !index.starts_with(FACTS.torch.index_base.as_str()) {
        return out;
    }
    let public = |version: &str| version.split('+').next().unwrap_or_default().to_owned();
    let torch = index_of("torch").map(|torch| public(&torch.version)).unwrap_or_default();
    let release = FACTS.torch.release.iter().find(|release| release.torch == torch);
    let pairs = [("torchvision", release.and_then(|r| r.torchvision.as_ref())), ("torchaudio", release.and_then(|r| r.torchaudio.as_ref()))];
    for (name, paired) in pairs {
        let Some(package) = index_of(name).filter(|p| p.index.is_some()) else { continue };
        if env.pypi.iter().chain(&additions.pypi).any(|r| r.name == package.name) {
            continue;
        }
        let selected = public(&package.version);
        let version = paired.unwrap_or(&selected);
        if package.index.as_ref() == Some(index) && *version == selected {
            continue;
        }
        out.pypi.push(Requirement {
            name: package.name.clone(),
            extras: Vec::new(),
            specifier: format!("=={version}"),
            marker: None,
            source: Source::Registry { index: Some(index.clone()) },
            at: at(),
        });
        out.decisions.push(Decision::KnownFact {
            entry: format!("{name} from {index} =={version}"),
            reason: format!("{} torch comes from there", FACTS.torch.reason),
        });
    }
    out
}

/// The facts for one environment, as additions. `found` is what detection adds; it is not repeated here. `files` gives the names
/// of the files on a page of an index.
pub fn apply(env: &Environment, found: &Additions, files: &dyn Fn(&str) -> Result<Vec<String>>) -> Result<Additions> {
    Ok(applied(env, found, files)?.out)
}

/// The packages in `found` that have to be compiled from their repository, because nobody built a file that fits. Each still has
/// its version limit, and no revision.
pub fn from_source(env: &Environment, found: &Additions, files: &dyn Fn(&str) -> Result<Vec<String>>) -> Result<Vec<Requirement>> {
    Ok(applied(env, found, files)?.from_source)
}

fn applied<'a>(env: &'a Environment, found: &'a Additions, files: &'a dyn Fn(&str) -> Result<Vec<String>>) -> Result<Apply<'a>> {
    let mut apply = Apply {
        facts: &FACTS,
        env,
        found,
        files,
        out: Additions::default(),
        from_source: Vec::new(),
        torch_cuda: None,
    };
    apply.python()?;
    apply.floors()?;
    apply.torch()?;
    apply.compilers()?;
    apply.activation();
    Ok(apply)
}

struct Apply<'a> {
    facts: &'static Facts,
    env: &'a Environment,
    found: &'a Additions,
    files: &'a dyn Fn(&str) -> Result<Vec<String>>,
    out: Additions,
    from_source: Vec<Requirement>,
    /// The CUDA version of the chosen torch, `12.8`.
    torch_cuda: Option<String>,
}

/// A file such as `pytorch3d-0.7.9+d9839a9pt2.10.0cu128-cp312-cp312-linux_x86_64.whl`.
struct Build {
    version: Version,
    torch: String,
    cuda: String,
}

impl Build {
    /// None when it is for another Python or system.
    fn read(file: &str, python: (u64, u64)) -> Option<Self> {
        let tag = format!("cp{}{}", python.0, python.1);
        let named = file.strip_suffix("-linux_x86_64.whl")?.strip_suffix(&format!("-{tag}-{tag}"))?;
        let version = named.split_once('-')?.1;
        let (torch, cuda) = version.split_once('+')?.1.split_once("pt")?.1.split_once("cu")?;
        Some(Self { version: Version::from_str(version).ok()?, torch: torch.into(), cuda: format!("cu{cuda}") })
    }

    /// The version that the project itself gave, for a message.
    fn public(&self) -> String {
        self.version.to_string().split('+').next().unwrap_or_default().to_owned()
    }
}

fn at() -> Location {
    Location {
        file: "facts.toml".into(),
        line: None,
    }
}

impl<'a> Apply<'a> {
    fn top_conda(&self, name: &str) -> Option<&'a CondaRequirement> {
        self.env.conda.iter().find(|c| c.name == name)
    }

    fn top_pypi(&self, name: &str) -> Option<&'a Requirement> {
        let name = PackageName::new(name);
        self.env.pypi.iter().find(|r| r.name == name)
    }

    /// The top-level entry, else the detected one.
    fn pypi(&self, name: &str) -> Option<&'a Requirement> {
        let found = PackageName::new(name);
        self.top_pypi(name)
            .or_else(|| self.found.pypi.iter().find(|r| r.name == found))
    }

    fn note(&mut self, entry: String, reason: &str) {
        self.out.decisions.push(Decision::KnownFact {
            entry,
            reason: reason.into(),
        });
    }

    fn push_pypi(&mut self, name: &str, specifier: &str, source: Source) {
        self.out.pypi.push(Requirement {
            name: PackageName::new(name),
            extras: Vec::new(),
            specifier: specifier.into(),
            marker: None,
            source,
            at: at(),
        });
    }

    fn push_conda(&mut self, name: &str, spec: &str) {
        self.out.conda.push(CondaRequirement {
            name: name.into(),
            spec: spec.into(),
            at: at(),
        });
    }

    /// True, and recorded, if the top-level manifest states `name`: its entry wins over the fact `wanted`.
    fn top_wins(&mut self, name: &str, wanted: &str, why: &str) -> bool {
        let stated = self
            .top_pypi(name)
            .map(|r| (r.specifier.clone(), &r.at))
            .or_else(|| self.top_conda(name).map(|c| (c.spec.clone(), &c.at)));
        let Some((stated, at)) = stated else {
            return false;
        };
        if stated != wanted {
            let line = at.line.map(|l| format!(":{l}")).unwrap_or_default();
            let reason = format!(
                "not applied: {}{line} states `{}`, which wins. The fact exists because: {why}",
                at.file,
                if stated.is_empty() { "*" } else { stated.as_str() }
            );
            self.note(format!("{name} {wanted}"), &reason);
        }
        true
    }

    /// A variable that the user sets is not added.
    fn set_variable(&mut self, name: &str, value: &str, reason: &str) {
        let env = self.env;
        match env.activation.get(name) {
            None => {
                self.out.activation.insert(name.into(), value.into());
                self.note(format!("activation {name}={value}"), reason);
            }
            Some(theirs) if theirs != value => self.note(
                format!("activation {name}={value}"),
                &format!("not applied: pixi.retread.toml sets {name} to {theirs}, which wins"),
            ),
            Some(_) => {}
        }
    }

    fn python(&self) -> Result<()> {
        let floor = &self.facts.minimum.python;
        match self.top_conda("python") {
            Some(python) if allows_at_least(&python.spec, &floor.version) == Some(false) => {
                Err(below(
                    "python",
                    &python.spec,
                    &python.at,
                    &floor.version,
                    &floor.reason,
                    format!("require python {} or newer", floor.version),
                ))
            }
            _ => Ok(()),
        }
    }

    fn floors(&mut self) -> Result<()> {
        let facts: &'static Facts = self.facts;
        let minimum = &facts.minimum;
        if self.top_conda("python").is_some() || !self.env.pypi.is_empty() {
            self.pip(&minimum.pip)?;
        }
        if self.top_pypi("certifi").is_some() {
            self.pypi_floor("certifi", &minimum.certifi.version, &minimum.certifi.reason)?;
        } else {
            self.conda_floor("certifi", &minimum.certifi.version, &minimum.certifi.reason)?;
        }
        self.conda_floor(
            "ca-certificates",
            &minimum.ca_certificates.version,
            &minimum.ca_certificates.reason,
        )?;
        let sigstore = &minimum.sigstore;
        if self.top_conda("sigstore").is_some() {
            self.conda_floor("sigstore", &sigstore.version, &sigstore.reason)?;
        }
        if self.pypi("sigstore").is_some() {
            self.pypi_floor("sigstore", &sigstore.version, &sigstore.reason)?;
        }
        let cpp = &facts.cpp_library;
        let linux = self.env.platforms.iter().any(|p| p.subdir.starts_with("linux"));
        if linux && self.top_conda(&cpp.conda).is_none() && !(self.env.pypi.is_empty() && self.found.pypi.is_empty()) {
            self.push_conda(&cpp.conda, "*");
            self.note(cpp.conda.clone(), &cpp.reason);
        }
        Ok(())
    }

    fn pip(&mut self, floor: &PipFloor) -> Result<()> {
        let Some(pip) = self.top_conda("pip") else {
            return self.pypi_floor("pip", &floor.version, &floor.reason);
        };
        let old_python = self
            .top_conda("python")
            .is_some_and(|p| allows_at_least(&p.spec, &floor.conda_needs_python) == Some(false));
        if old_python {
            return Err(below(
                "pip",
                &pip.spec,
                &pip.at,
                &floor.version,
                &format!(
                    "conda-forge has no pip this new for Python below {}",
                    floor.conda_needs_python
                ),
                format!(
                    "remove `pip` from [dependencies] and add `pip = \">={}\"` to [pypi-dependencies]",
                    floor.version
                ),
            ));
        }
        self.conda_floor("pip", &floor.version, &floor.reason)
    }

    fn conda_floor(&mut self, name: &str, minimum: &str, reason: &str) -> Result<()> {
        let wanted = format!(">={minimum}");
        if let Some(stated) = self.top_conda(name) {
            let allows = allows_at_least(&stated.spec, minimum);
            if allows == Some(false) {
                return Err(below(
                    name,
                    &stated.spec,
                    &stated.at,
                    minimum,
                    reason,
                    format!("change it to `{name} = \"{wanted}\"`"),
                ));
            }
            // A table or an `|` spec cannot be joined with a lower bound.
            if stated.spec.starts_with('{') || stated.spec.contains('|') {
                self.note(
                    format!("{name} {wanted}"),
                    &format!("not added: it cannot be joined with `{}`", stated.spec),
                );
                return Ok(());
            }
        }
        self.push_conda(name, &wanted);
        self.note(format!("{name} {wanted}"), reason);
        Ok(())
    }

    fn pypi_floor(&mut self, name: &str, minimum: &str, reason: &str) -> Result<()> {
        let wanted = format!(">={minimum}");
        if let Some(stated) = self.top_pypi(name) {
            if allows_at_least(&stated.specifier, minimum) == Some(false) {
                return Err(below(
                    name,
                    &stated.specifier,
                    &stated.at,
                    minimum,
                    reason,
                    format!("change it to `{name} = \"{wanted}\"`"),
                ));
            }
            self.top_wins(name, &wanted, reason);
            return Ok(());
        }
        self.push_pypi(name, &wanted, Source::Registry { index: None });
        self.note(format!("{name} {wanted}"), reason);
        Ok(())
    }

    /// The CUDA version the environment builds for: a conda `cuda-version`, else the linux-64 platform's.
    fn cuda(&self) -> Option<(u64, Option<u64>)> {
        let stated = match self.top_conda("cuda-version") {
            Some(c) => Some(c.spec.as_str()),
            None => self
                .env
                .platforms
                .iter()
                .filter(|p| p.subdir == "linux-64")
                .find_map(|p| p.virtual_packages.get("cuda").map(String::as_str)),
        }?;
        let start = stated.find(|c: char| c.is_ascii_digit())?;
        let mut parts = stated[start..]
            .split(|c: char| !c.is_ascii_digit() && c != '.')
            .next()?
            .split('.');
        let major = parts.next()?.parse().ok()?;
        Some((major, parts.next().and_then(|m| m.parse().ok())))
    }

    /// CUDA index, companion versions and builds of other packages for a torch that PyPI would otherwise choose.
    fn torch(&mut self) -> Result<()> {
        let all: &'static Facts = self.facts;
        let torch = &all.torch;
        if !self.env.platforms.iter().any(|p| p.subdir == "linux-64") {
            return Ok(());
        }
        let Some(stated) = self.pypi("torch") else {
            return Ok(());
        };
        if !matches!(stated.source, Source::Registry { index: None }) {
            return Ok(());
        }
        let Some((major, minor)) = self.cuda() else {
            return Ok(());
        };
        let mut skip = |reason: String| {
            self.out.decisions.push(Decision::Skipped {
                subject: "torch".into(),
                reason,
                at: stated.at.clone(),
            });
            Ok(())
        };
        // Only a `==` pin names the release whose indexes and companions are meant.
        let release = stated
            .specifier
            .starts_with("==")
            .then(|| pick(&stated.specifier, &torch.release, |r| &r.torch))
            .flatten();
        let Some(release) = release else {
            return skip(format!(
                "no CUDA index chosen: `{}` does not pin a known release with `==`",
                stated.specifier
            ));
        };
        let cuda = release
            .cuda
            .iter()
            .filter_map(|tag| {
                let number: u64 = tag.strip_prefix("cu")?.parse().ok()?;
                let fits = number / 10 == major && minor.is_none_or(|m| number % 10 <= m);
                fits.then_some((number, tag))
            })
            .max()
            .map(|(_, tag)| tag);
        let Some(cuda) = cuda else {
            return skip(format!("no PyTorch index of torch {} fits this CUDA", release.torch));
        };
        let index = format!("{}{cuda}", torch.index_base);
        self.torch_cuda = cuda.strip_prefix("cu").and_then(|v| v.split_at_checked(v.len() - 1)).map(|(major, minor)| format!("{major}.{minor}"));
        let companions = [
            ("torch", Some(&release.torch)),
            ("torchvision", release.torchvision.as_ref()),
            ("torchaudio", release.torchaudio.as_ref()),
        ];
        for (name, version) in companions {
            let Some(entry) = self.pypi(name) else {
                continue;
            };
            if !matches!(entry.source, Source::Registry { index: None }) {
                continue;
            }
            // A stated limit stays the only one; without one the fact chooses the version.
            let specifier = match version {
                Some(version) if entry.specifier.is_empty() => format!("=={version}"),
                _ => String::new(),
            };
            let source = Source::Registry {
                index: Some(index.clone()),
            };
            self.push_pypi(name, &specifier, source);
            let chosen = if specifier.is_empty() {
                String::new()
            } else {
                format!("; {specifier} is the version that pairs with torch {}", release.torch)
            };
            self.note(
                format!("{name} from {index} {specifier}"),
                &format!("{}{chosen}", torch.reason),
            );
        }
        self.torch_builds(&release.torch, cuda)
    }

    /// Files built for the chosen torch, CUDA and Python, for packages that PyPI has no such files of.
    fn torch_builds(&mut self, torch: &str, cuda: &str) -> Result<()> {
        let all: &'static Facts = self.facts;
        let facts = &all.torch_builds;
        // The resolver explains what is wrong with any other `python` entry.
        let Some(python) = self.top_conda("python").and_then(|python| crate::resolve::python_minor(&python.spec)) else { return Ok(()) };
        for name in facts.packages.iter().chain(facts.from_source.iter().map(|row| &row.package)) {
            let Some(entry) = self.pypi(name) else { continue };
            // An entry with a source, or with the full version of a build, is already a choice.
            if !matches!(entry.source, Source::Registry { index: None }) {
                continue;
            }
            let files = (self.files)(&format!("{}/{name}/", facts.index))?;
            let builds: Vec<Build> = files.iter().filter_map(|file| Build::read(file, python)).collect();
            let fits = |build: &&Build| build.torch == torch && build.cuda == cuda;
            let allowed = VersionSpecifiers::from_str(&entry.specifier).unwrap_or_else(|_| VersionSpecifiers::empty());
            let chosen = builds.iter().filter(fits).filter(|build| allowed.contains(&build.version)).max_by(|a, b| a.version.cmp(&b.version));
            let Some(build) = chosen else {
                let has: BTreeSet<String> = builds.iter().map(|build| format!("torch {} {} (version {})", build.torch, build.cuda, build.public())).collect();
                let what = format!("no build of {name} {} for torch {torch}, {cuda} and Python {}.{}", entry.specifier, python.0, python.1);
                let source = facts.from_source.iter().find(|row| row.package == *name);
                if let Some(row) = source {
                    if self.top_pypi(name).is_none() {
                        let source = Source::Git { url: row.repository.clone(), rev: None, subdirectory: None };
                        self.from_source.push(Requirement { source, ..entry.clone() });
                        continue;
                    }
                    let why = vec!["its source on PyPI is built before torch is installed, which fails or leaves the compiled code out".into()];
                    let fix = format!("compile a release with the torch of the environment: write `{name} = {{ git = \"{}\", tag = \"v<version>\" }}`", row.repository);
                    return Err(Problem::new(Code::ReleaseUnknown, what, why, Some(entry.at.clone()), fix).about(&entry.name));
                }
                let mut why = vec![format!("{name}: {}", facts.reason), format!("{} has these for this Python:", facts.index)];
                why.extend(has);
                let fix = format!("state a torch and CUDA version from this list, or give `{name}` your own source, such as its git repository");
                return Err(Problem::new(Code::ReleaseUnknown, what, why, Some(entry.at.clone()), fix).about(&entry.name));
            };
            let specifier = format!("=={}", build.version);
            self.push_pypi(name, &specifier, Source::Registry { index: Some(facts.index.clone()) });
            self.note(
                format!("{name} from {} {specifier}", facts.index),
                &format!("{}; this is the one for torch {torch}, {cuda} and Python {}.{}", facts.reason, python.0, python.1),
            );
        }
        Ok(())
    }

    /// What `compile` needs. An entry of pixi.retread.toml for the same compiler wins.
    fn compilers(&mut self) -> Result<()> {
        let facts: &'static Facts = self.facts;
        let Some(first) = self.found.compiled.first() else { return Ok(()) };
        let mut systems: Vec<&str> = self.env.platforms.iter().map(|p| p.subdir.as_str()).collect();
        systems.dedup();
        let [system] = systems.as_slice() else {
            let what = format!("`{}` has to be compiled, and the environment `{}` is for several systems", first.name, self.env.name);
            let fix = "give the environment a feature with `platforms` of one system".into();
            return Err(Problem::new(Code::PlatformUnsupported, what, vec![], Some(first.at.clone()), fix).about(&first.name));
        };
        for (name, others) in [("setuptools", &[] as &[&str]), ("gxx", &["cxx-compiler", "gxx", "gxx_impl"])] {
            let Floor { version, reason, .. } = &facts.compiler[name];
            let conda = if others.is_empty() { name.to_string() } else { format!("{name}_{system}") };
            let stated = |n: &str| self.top_conda(n).is_some() || self.top_pypi(n).is_some();
            if !stated(&conda) && !others.iter().any(|n| stated(n)) {
                self.push_conda(&conda, version);
                self.note(format!("{conda} {version}"), reason);
            }
        }
        let Some(first) = self.found.compiled.iter().find(|c| c.cuda) else { return Ok(()) };
        let nvcc = format!("cuda-nvcc_{system}");
        if [nvcc.as_str(), "cuda-nvcc", "cuda-toolkit", "cuda"].iter().any(|n| self.top_conda(n).is_some()) {
            return Ok(());
        }
        let Some(cuda) = self.torch_cuda.clone() else {
            let what = format!("`{}` compiles CUDA code, and the CUDA version of torch is not known", first.name);
            let known: Vec<&str> = facts.torch.release.iter().map(|r| r.torch.as_str()).collect();
            let why = vec![format!("the CUDA version is known for torch {}", known.join(", "))];
            let fix = format!("state one of these as `torch = \"==...\"` and `cuda` in `platforms`, or `{nvcc}` under [dependencies]");
            return Err(Problem::new(Code::ReleaseUnknown, what, why, Some(first.at.clone()), fix).about(&first.name));
        };
        self.push_conda(&nvcc, &format!("{cuda}.*"));
        self.note(format!("{nvcc} {cuda}.*"), "the CUDA version of the chosen torch, for the projects that are compiled against it");
        self.set_variable("CUDA_HOME", "$CONDA_PREFIX", "the build of torch extensions looks for nvcc there");
        Ok(())
    }

    fn activation(&mut self) {
        let facts: &'static Facts = self.facts;
        for row in &facts.activation {
            if row.when_conda.iter().any(|n| self.top_conda(n).is_some()) {
                self.set_variable(&row.name, &row.value, &row.reason);
            }
        }
    }
}

fn below(
    name: &str,
    stated: &str,
    at: &Location,
    minimum: &str,
    reason: &str,
    fix: String,
) -> Box<Problem> {
    Problem::new(
        Code::MinimumExcluded,
        format!("`{name} = \"{stated}\"` cannot meet the minimum {minimum}"),
        vec![reason.into()],
        Some(at.clone()),
        fix,
    )
    .about(&PackageName::new(name))
}

/// The highest release that a PEP 440 specifier allows. Empty allows all.
fn pick<'r, T>(
    specifier: &str,
    releases: &'r [T],
    version: impl Fn(&T) -> &String,
) -> Option<&'r T> {
    let allowed = VersionSpecifiers::from_str(specifier).ok()?;
    releases
        .iter()
        .filter_map(|r| Some((Version::from_str(version(r)).ok()?, r)))
        .filter(|(v, _)| allowed.contains(v))
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, r)| r)
}

/// Whether a conda or PEP 440 spec has room for `minimum` or anything newer. None when it cannot be read.
fn allows_at_least(spec: &str, minimum: &str) -> Option<bool> {
    // `intent` keeps a conda entry that is more than a version as the text of its inline table.
    let version = if spec.starts_with('{') {
        let table: toml::Table = toml::from_str(&format!("entry = {spec}")).ok()?;
        table.get("entry")?.get("version")?.as_str()?.to_owned()
    } else {
        spec.to_owned()
    };
    let minimum = Version::from_str(minimum).ok()?;
    let mut any = false;
    for alternative in version.split('|') {
        let mut fits = true;
        for clause in alternative.split(',') {
            fits &= clause_allows(clause.trim(), &minimum)?;
        }
        any |= fits;
    }
    Some(any)
}

/// Only an upper bound or a pin can rule out everything from `minimum` up.
fn clause_allows(clause: &str, minimum: &Version) -> Option<bool> {
    // A build string follows a space, or a second `=`.
    let clause = match clause.find(|c: char| c.is_ascii_digit()) {
        Some(start) => {
            let (operator, rest) = clause.split_at(start);
            let end = rest.find(['=', ' ']).unwrap_or(rest.len());
            (operator.trim(), &rest[..end])
        }
        None => return (clause.is_empty() || clause == "*").then_some(true),
    };
    let (operator, text) = clause;
    let wildcard = text.ends_with('*');
    let version = Version::from_str(text.trim_end_matches('*').trim_end_matches('.')).ok()?;
    let within = |prefix: &[u64]| {
        let floor: &[u64] = &minimum.release();
        floor[..floor.len().min(prefix.len())] <= *prefix
    };
    Some(match operator {
        ">" | ">=" | "!=" => true,
        "<" => version > *minimum,
        "<=" => version >= *minimum,
        "~=" => {
            let release: &[u64] = &version.release();
            within(&release[..release.len().saturating_sub(1)])
        }
        "==" if !wildcard => version >= *minimum,
        "" | "=" | "==" => within(&version.release()),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seen with unitree-rl-lab: torch for CUDA 12.8 with a torchaudio for 12.6, which refuses to load.
    #[test]
    fn torchaudio_comes_from_the_index_of_torch() {
        let package = |name: &str, version: &str, index: &str| LockedPackage {
            name: PackageName::new(name),
            version: version.into(),
            index: Some(index.into()),
        };
        let (cu128, pypi) = ("https://download.pytorch.org/whl/cu128", "https://pypi.org/simple");
        let selected = [package("torch", "2.7.0+cu128", cu128), package("torchaudio", "2.7.0", pypi), package("torchvision", "0.22.0+cu128", cu128)];
        let env = environment("", "numpy", "");
        let found = companions(&env, &Additions::default(), &selected, &[]);
        let list: Vec<_> = found.pypi.iter().map(|r| (r.name.as_str(), r.specifier.as_str(), &r.source)).collect();
        assert_eq!(list, [("torchaudio", "==2.7.0", &Source::Registry { index: Some(cu128.into()) })]);
        assert!(companions(&env, &found, &selected, &[]).pypi.is_empty(), "asked for once");
        // Seen with BEHAVIOR-1K: Isaac Sim pins the torchvision of another torch.
        let pinned = [package("torch", "2.7.0+cu128", cu128), package("torchvision", "0.26.0+cu128", cu128)];
        assert_eq!(companions(&env, &Additions::default(), &pinned, &[]).pypi[0].specifier, "==0.22.0");
        assert!(companions(&env, &Additions::default(), &[package("torch", "2.7.0", pypi), package("torchaudio", "2.7.0", pypi)], &[]).pypi.is_empty());
    }

    /// Seen with openpi: torch 2.7.1 with torchcodec 1.0.0.
    #[test]
    fn a_version_that_fits_the_selected_torch_is_asked_for_once() {
        let package = |name: &str, version: &str| LockedPackage { name: PackageName::new(name), version: version.into(), index: None };
        let env = environment("", "numpy", "");
        let asked = |torch: &str, codec: &str| {
            let found = companions(&env, &Additions::default(), &[package("torch", torch), package("torchcodec", codec)], &[]);
            found.pypi.first().map(|r| r.specifier.clone())
        };
        assert_eq!(asked("2.7.1", "1.0.0").as_deref(), Some(">=0.3,<0.6"));
        assert_eq!(asked("2.10.0+cu128", "0.10.0"), None);
        assert_eq!(asked("2.12.0", "0.11.0").as_deref(), Some(">=0.12"));
        assert_eq!(asked("2.1.0", "1.0.0"), None);
        let selected = [package("torch", "2.7.1"), package("torchcodec", "1.0.0")];
        let found = companions(&env, &Additions::default(), &selected, &[]);
        assert_eq!(found.conda[0].name, "ffmpeg", "its libraries are not in the wheel");
        let again = companions(&env, &found, &selected, &[]);
        assert!(again.pypi.is_empty() && again.conda.is_empty());
    }

    fn environment(torch: &str, package: &str, specifier: &str) -> Environment {
        let plain = |name: &str, specifier: &str| Requirement {
            name: PackageName::new(name),
            extras: Vec::new(),
            specifier: specifier.into(),
            marker: None,
            source: Source::Registry { index: None },
            at: at(),
        };
        let platform = crate::types::Platform { name: "linux-64".into(), subdir: "linux-64".into(), virtual_packages: BTreeMap::from([("cuda".into(), "12".into())]) };
        Environment {
            name: "a".into(),
            features: Vec::new(),
            channels: vec!["conda-forge".into()],
            platforms: vec![platform],
            conda: vec![CondaRequirement { name: "python".into(), spec: "3.12.*".into(), at: at() }],
            pypi: vec![plain("torch", torch), plain(package, specifier)],
            extra_indexes: Vec::new(),
            activation: BTreeMap::new(),
        }
    }

    #[test]
    fn a_build_for_this_torch_cuda_and_python_is_chosen() {
        // From the page of pytorch3d on 2026-12-26.
        let files = |_: &str| {
            Ok(["0.7.9+d9839a9pt2.10.0cu128-cp312-cp312", "0.7.9+pt2.10.0cu128-cp312-cp312", "0.7.9+pt2.10.0cu126-cp312-cp312",
                "0.7.9+pt2.10.0cu128-cp311-cp311", "0.7.9+pt2.10.0cpu-cp312-cp312", "0.7.8+pt2.7.0cu128-cp312-cp312"]
                .map(|text| format!("pytorch3d-{text}-linux_x86_64.whl"))
                .to_vec())
        };
        let specifier = |torch: &str, package: &str, stated: &str| {
            let out = apply(&environment(torch, package, stated), &Additions::default(), &files)?;
            let name = PackageName::new(package);
            Ok::<_, Box<Problem>>(out.pypi.iter().find(|r| r.name == name).map(|r| r.specifier.clone()))
        };
        assert_eq!(specifier("==2.10.0", "pytorch3d", "").unwrap().as_deref(), Some("==0.7.9+pt2.10.0cu128"));
        assert_eq!(specifier("==2.7.0", "pytorch3d", "==0.7.8").unwrap().as_deref(), Some("==0.7.8+pt2.7.0cu128"));
        let problem = specifier("==2.9.1", "pytorch3d", "").unwrap_err();
        assert!(problem.why.iter().any(|line| line == "torch 2.7.0 cu128 (version 0.7.8)"), "{:?}", problem.why);
        // PyPI has its source only. An entry of pixi.retread.toml gets the line to write, a detected one is compiled.
        assert!(specifier("==2.9.1", "flash-attn", "").unwrap_err().fix.contains("flash-attention.git"));
        let mut env = environment("==2.9.1", "flash-attn", ">=2");
        let found = Additions { pypi: vec![env.pypi.pop().unwrap()], ..Additions::default() };
        let sources = from_source(&env, &found, &files).unwrap();
        assert_eq!((sources[0].specifier.as_str(), sources.len()), (">=2", 1));
        assert!(matches!(&sources[0].source, Source::Git { url, .. } if url.ends_with("flash-attention.git")));
    }

    #[test]
    fn the_table_parses_and_matches_the_constants() {
        assert_eq!(FACTS.minimum.pixi.version, MINIMUM_PIXI);
        assert_eq!(FACTS.minimum.uv.version, MINIMUM_UV);
    }

    #[test]
    fn a_spec_below_a_floor_is_seen() {
        for spec in ["*", ">=26", ">=26.2.2", "26.2.*", "==26.3", "26.*|==1"] {
            assert_eq!(allows_at_least(spec, "26.2.2"), Some(true), "{spec}");
        }
        for spec in ["<26.2.2", "==26.2.1", "26.1.*", "=25", ">=20,<=26.2"] {
            assert_eq!(allows_at_least(spec, "26.2.2"), Some(false), "{spec}");
        }
        assert_eq!(allows_at_least(">=3.10,<3.11", "3.11"), Some(false));
    }

    #[test]
    fn a_specifier_picks_the_newest_release_it_allows() {
        for (specifier, version) in [("==2.10.*", "2.10.0"), (">=2.5,<2.10", "2.9.1"), ("", "2.11.0")] {
            let release = pick(specifier, &FACTS.torch.release, |r| &r.torch).unwrap();
            assert_eq!(release.torch, version, "{specifier}");
        }
        assert!(pick("==2.6.*", &FACTS.torch.release, |r| &r.torch).is_none());
    }
}
