//! What a declared platform is to PyPI: marker values, and which wheels it can install.
use crate::types::{Code, Platform, Problem, Result};
use pep508_rs::{MarkerEnvironment, MarkerEnvironmentBuilder};

/// What pixi itself assumes for a platform that does not state these.
/// https://pixi.sh/latest/workspace/multi_platform_configuration/#default-declared-virtual-packages
const PIXI_GLIBC: (u64, u64) = (2, 28);
const PIXI_MACOS: (u64, u64) = (13, 0);

struct Subdir {
    name: &'static str,
    sys_platform: &'static str,
    platform_system: &'static str,
    os_name: &'static str,
    machine: &'static str,
}

const SUBDIRS: &[Subdir] = &[
    Subdir { name: "linux-64", sys_platform: "linux", platform_system: "Linux", os_name: "posix", machine: "x86_64" },
    Subdir { name: "linux-aarch64", sys_platform: "linux", platform_system: "Linux", os_name: "posix", machine: "aarch64" },
    Subdir { name: "linux-ppc64le", sys_platform: "linux", platform_system: "Linux", os_name: "posix", machine: "ppc64le" },
    Subdir { name: "osx-64", sys_platform: "darwin", platform_system: "Darwin", os_name: "posix", machine: "x86_64" },
    Subdir { name: "osx-arm64", sys_platform: "darwin", platform_system: "Darwin", os_name: "posix", machine: "arm64" },
    Subdir { name: "win-64", sys_platform: "win32", platform_system: "Windows", os_name: "nt", machine: "AMD64" },
];

pub(super) struct Target {
    pub(super) name: String,
    pub(super) markers: MarkerEnvironment,
    pub(super) glibc: (u64, u64),
    macos: (u64, u64),
    python_minor: u64,
    subdir: &'static Subdir,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Fit {
    Yes,
    /// Only a newer glibc than the platform declares is missing.
    NeedsGlibc((u64, u64)),
    No,
}

fn pair(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().map_or(Some(0), |p| p.parse().ok())?;
    Some((major, minor))
}

impl Target {
    /// Whether this machine can build and run code for the platform.
    pub(super) fn is_this_machine(&self) -> bool {
        let machine = match std::env::consts::ARCH {
            "aarch64" if cfg!(target_os = "macos") => "arm64",
            other => other,
        };
        self.markers.platform_machine() == machine && cfg!(target_os = "macos") == (self.markers.sys_platform() == "darwin")
    }

    pub(super) fn new(platform: &Platform, python: (u64, u64)) -> Result<Self> {
        let problem = |why: String, fix: &str| {
            let what = format!("platform `{}` cannot be resolved", platform.name);
            Problem::new(Code::PlatformUnsupported, what, vec![why], None, fix.to_string()).on(&platform.name)
        };
        let subdir = SUBDIRS.iter().find(|s| s.name == platform.subdir).ok_or_else(|| {
            problem(
                format!("retread does not know the PyPI name of `{}`", platform.subdir),
                "remove that platform from the environment",
            )
        })?;
        let declared = |names: [&str; 2], otherwise: (u64, u64)| {
            match names.iter().find_map(|name| platform.virtual_packages.get(*name)) {
                None => Ok(otherwise),
                Some(text) => pair(text).ok_or_else(|| {
                    problem(format!("`{}` is not a version: {text}", names[0]), "write it like `2.35`")
                }),
            }
        };
        let short = format!("{}.{}", python.0, python.1);
        // The patch release is not known before pixi solves; the latest is the likely one.
        let full = format!("{short}.99");
        let markers = MarkerEnvironment::try_from(MarkerEnvironmentBuilder {
            implementation_name: "cpython",
            implementation_version: &full,
            os_name: subdir.os_name,
            platform_machine: subdir.machine,
            platform_python_implementation: "CPython",
            platform_release: "",
            platform_system: subdir.platform_system,
            platform_version: "",
            python_full_version: &full,
            python_version: &short,
            sys_platform: subdir.sys_platform,
        })
        .map_err(|e| problem(e.to_string(), "state one Python minor release"))?;
        Ok(Self {
            name: platform.name.clone(),
            markers,
            glibc: declared(["glibc", "__glibc"], PIXI_GLIBC)?,
            macos: declared(["macos", "osx"], PIXI_MACOS)?,
            python_minor: python.1,
            subdir,
        })
    }

    pub(super) fn subdir_name(&self) -> &'static str {
        self.subdir.name
    }

    /// The `tool.uv.environments` entry.
    pub(super) fn uv_environment(&self) -> String {
        format!("sys_platform == '{}' and platform_machine == '{}'", self.subdir.sys_platform, self.subdir.machine)
    }

    /// The best fit among several wheels of one release.
    pub(super) fn fit<'a>(&self, filenames: impl IntoIterator<Item = &'a str>) -> Fit {
        let mut needed: Option<(u64, u64)> = None;
        for filename in filenames {
            match self.fit_one(filename) {
                Fit::Yes => return Fit::Yes,
                Fit::NeedsGlibc(glibc) => needed = Some(needed.map_or(glibc, |n| n.min(glibc))),
                Fit::No => {}
            }
        }
        needed.map_or(Fit::No, Fit::NeedsGlibc)
    }

    /// `name-version(-build)-python-abi-platform.whl`, each of the last three possibly a `.`-joined set.
    fn fit_one(&self, filename: &str) -> Fit {
        let Some(stem) = filename.strip_suffix(".whl") else {
            return Fit::No;
        };
        let mut parts = stem.rsplitn(4, '-');
        let (Some(platforms), Some(abis), Some(pythons)) = (parts.next(), parts.next(), parts.next()) else {
            return Fit::No;
        };
        let interpreter = pythons.split('.').any(|python| abis.split('.').any(|abi| self.runs(python, abi)));
        if !interpreter {
            return Fit::No;
        }
        let mut needed: Option<(u64, u64)> = None;
        for platform in platforms.split('.') {
            match self.fit_platform(platform) {
                Fit::Yes => return Fit::Yes,
                Fit::NeedsGlibc(glibc) => needed = Some(needed.map_or(glibc, |n| n.min(glibc))),
                Fit::No => {}
            }
        }
        needed.map_or(Fit::No, Fit::NeedsGlibc)
    }

    fn runs(&self, python: &str, abi: &str) -> bool {
        let minor = |prefix: &str| python.strip_prefix(prefix).and_then(|m| m.parse::<u64>().ok());
        if python == "py3" {
            return abi == "none";
        }
        if let Some(minor) = minor("py3") {
            return abi == "none" && minor <= self.python_minor;
        }
        match minor("cp3") {
            Some(minor) if minor == self.python_minor => abi == "none" || abi == "abi3" || abi == python,
            Some(minor) => minor < self.python_minor && abi == "abi3",
            None => false,
        }
    }

    fn fit_platform(&self, tag: &str) -> Fit {
        let yes = |fits: bool| if fits { Fit::Yes } else { Fit::No };
        if tag == "any" {
            return Fit::Yes;
        }
        match self.subdir.sys_platform {
            "linux" => {
                let Some(system) = tag.strip_suffix(self.subdir.machine).and_then(|t| t.strip_suffix('_')) else {
                    return Fit::No;
                };
                let needed = match system {
                    "linux" => return Fit::Yes,
                    "manylinux1" => Some((2, 5)),
                    "manylinux2010" => Some((2, 12)),
                    "manylinux2014" => Some((2, 17)),
                    other => other.strip_prefix("manylinux_").and_then(|v| pair(&v.replace('_', "."))),
                };
                match needed {
                    Some(needed) if needed <= self.glibc => Fit::Yes,
                    Some(needed) => Fit::NeedsGlibc(needed),
                    None => Fit::No,
                }
            }
            "darwin" => {
                let Some(rest) = tag.strip_prefix("macosx_") else {
                    return Fit::No;
                };
                let fits = [self.subdir.machine, "universal2"].iter().any(|machine| {
                    rest.strip_suffix(machine)
                        .and_then(|v| pair(&v.trim_end_matches('_').replace('_', ".")))
                        .is_some_and(|needed| needed <= self.macos)
                });
                yes(fits)
            }
            _ => yes(tag == "win_amd64"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn target(glibc: &str) -> Target {
        let platform = Platform {
            name: "linux-64-gpu".into(),
            subdir: "linux-64".into(),
            virtual_packages: BTreeMap::from([("glibc".to_string(), glibc.to_string())]),
        };
        Target::new(&platform, (3, 11)).unwrap()
    }

    #[test]
    fn isaac_sim_needs_glibc_2_35() {
        let wheels = [
            "isaacsim-5.1.0.0-cp311-none-manylinux_2_35_aarch64.whl",
            "isaacsim-5.1.0.0-cp311-none-manylinux_2_35_x86_64.whl",
            "isaacsim-5.1.0.0-cp311-none-win_amd64.whl",
        ];
        assert_eq!(target("2.34").fit(wheels), Fit::NeedsGlibc((2, 35)));
        assert_eq!(target("2.35").fit(wheels), Fit::Yes);
    }

    #[test]
    fn python_and_abi_tags() {
        let target = target("2.28");
        let fits = |name: &str| target.fit([name]) == Fit::Yes;
        assert!(fits("opencv_python-4.12.0.88-cp37-abi3-manylinux2014_x86_64.manylinux_2_17_x86_64.whl"));
        assert!(fits("fastapi-0.115.7-py3-none-any.whl"));
        assert!(fits("six-1.16.0-py2.py3-none-any.whl"));
        assert!(fits("foo-1.0-1-cp311-cp311-linux_x86_64.whl"));
        assert!(!fits("scipy-1.11.4-cp310-cp310-manylinux_2_17_x86_64.manylinux2014_x86_64.whl"));
        assert!(!fits("numpy-2.0.0-cp311-cp311-musllinux_1_2_x86_64.whl"));
        assert!(!fits("foo-1.0-cp312-abi3-any.whl"));
        assert!(!fits("foo-1.0-cp311-cp311t-any.whl"));
    }
}
