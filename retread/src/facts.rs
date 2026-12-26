//! The known facts of `facts.toml`, applied to one environment. A top-level entry always wins: a fact that it
//! contradicts is recorded as a decision, or is a `Problem` when the entry cannot meet a security minimum.
//! A PyPI addition with the name of a top-level entry supplies a source.
//! It carries a version only where that entry states none; otherwise its specifier is empty.

use std::{str::FromStr, sync::LazyLock};

use pep440_rs::{Version, VersionSpecifiers};
use serde::Deserialize;

use crate::types::{
    Additions, Code, CondaRequirement, Decision, Environment, LockedPackage, Location, PackageName, Problem,
    Requirement, Result, Source,
};

/// Part of the input key of every lock. Raise it whenever `facts.toml` or the rules here change a result.
pub const VERSION: &str = "3";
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
    torch: Torch,
    pytorch3d: Pytorch3d,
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
struct Pytorch3d {
    index: String,
    reason: String,
    #[serde(rename = "source")]
    _source: String,
    build: Vec<Pytorch3dBuild>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pytorch3dBuild {
    torch: String,
    cuda: String,
    version: String,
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

/// The facts for one environment, as additions. `found` is what detection adds; it is not repeated here.
/// torchvision and torchaudio that uv selected from another index than torch. PyPI has them for one CUDA version only, and a
/// package that asks for them does not say which. They are the same versions from the index of torch.
pub fn companions(additions: &Additions, selected: &[LockedPackage]) -> Additions {
    let mut out = Additions::default();
    let index_of = |name: &str| selected.iter().find(|p| p.name.as_str() == name);
    let Some(index) = index_of("torch").and_then(|torch| torch.index.as_ref()) else { return out };
    if !index.starts_with(FACTS.torch.index_base.as_str()) {
        return out;
    }
    for name in ["torchvision", "torchaudio"] {
        let Some(package) = index_of(name).filter(|p| p.index.as_ref().is_some_and(|theirs| theirs != index)) else { continue };
        if additions.pypi.iter().any(|r| r.name == package.name) {
            continue;
        }
        let version = package.version.split('+').next().unwrap_or(&package.version);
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

pub fn apply(env: &Environment, found: &Additions) -> Result<Additions> {
    let mut apply = Apply {
        facts: &FACTS,
        env,
        found,
        out: Additions::default(),
    };
    apply.python()?;
    apply.floors()?;
    apply.torch()?;
    apply.activation();
    Ok(apply.out)
}

struct Apply<'a> {
    facts: &'static Facts,
    env: &'a Environment,
    found: &'a Additions,
    out: Additions,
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
                &format!("not applied: pixi.toml sets {name} to {theirs}, which wins"),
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

    /// CUDA index, companion versions and pytorch3d builds for a torch that PyPI would otherwise choose.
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
        self.pytorch3d(&release.torch, cuda)
    }

    fn pytorch3d(&mut self, torch: &str, cuda: &str) -> Result<()> {
        let all: &'static Facts = self.facts;
        let facts = &all.pytorch3d;
        let Some(entry) = self.pypi("pytorch3d") else {
            return Ok(());
        };
        if !matches!(entry.source, Source::Registry { index: None }) {
            return Ok(());
        }
        // A stated limit stays the only one; without one the build for this torch and CUDA is chosen.
        let (specifier, reason) = if entry.specifier.is_empty() {
            let build = facts
                .build
                .iter()
                .find(|b| b.torch == torch && b.cuda == cuda);
            let Some(build) = build else {
                return Err(Problem::new(
                    Code::ReleaseUnknown,
                    format!("no known pytorch3d build for torch {torch} and {cuda}"),
                    vec![facts.reason.clone()],
                    Some(entry.at.clone()),
                    format!(
                        "write the build, for example `pytorch3d = \"==<version>+pt{torch}{cuda}\"`, or give your own source"
                    ),
                )
                .about(&entry.name));
            };
            let reason = format!("{}; this is the build for torch {torch} and {cuda}", facts.reason);
            (format!("=={}", build.version), reason)
        } else {
            (String::new(), facts.reason.clone())
        };
        let source = Source::Registry {
            index: Some(facts.index.clone()),
        };
        self.push_pypi("pytorch3d", &specifier, source);
        self.note(
            format!("pytorch3d from {} {specifier}", facts.index),
            &reason,
        );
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
        let found = companions(&Additions::default(), &selected);
        let list: Vec<_> = found.pypi.iter().map(|r| (r.name.as_str(), r.specifier.as_str(), &r.source)).collect();
        assert_eq!(list, [("torchaudio", "==2.7.0", &Source::Registry { index: Some(cu128.into()) })]);
        assert!(companions(&found, &selected).pypi.is_empty(), "asked for once");
        assert!(companions(&Additions::default(), &[package("torch", "2.7.0", pypi), package("torchaudio", "2.7.0", pypi)]).pypi.is_empty());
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
