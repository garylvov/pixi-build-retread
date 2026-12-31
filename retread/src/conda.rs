//! The conda packages of each environment in a pixi.lock.
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    pub name: String,
    pub version: String,
    /// The hash of its file. Of the first one where platforms have their own.
    pub sha256: Option<String>,
    pub conda_forge: bool,
}

/// Every conda package, by environment. Without the packages whose platforms differ in the version. The list of an
/// environment names files, `cloudpickle-3.1.2-pyhd8ed1ab_0.conda`; the list of all packages below it has their hashes.
pub fn locked(text: &str) -> BTreeMap<String, Vec<Package>> {
    let mut hashes: BTreeMap<&str, &str> = BTreeMap::new();
    let mut file = None;
    for line in text.lines().skip_while(|line| *line != "packages:") {
        if let Some(entry) = line.strip_prefix("- ") {
            file = entry.strip_prefix("conda: ");
        } else if let (Some(file), Some(hash)) = (file, line.strip_prefix("  sha256: ")) {
            hashes.insert(file, hash);
        }
    }
    let mut found: BTreeMap<String, BTreeMap<&str, BTreeMap<&str, &str>>> = BTreeMap::new();
    let mut environment = None;
    let inside = text.lines().skip_while(|line| *line != "environments:").skip(1);
    for line in inside.take_while(|line| line.starts_with(' ')) {
        let name = line.strip_prefix("  ").filter(|rest| !rest.starts_with([' ', '-'])).and_then(|rest| rest.strip_suffix(':'));
        if let Some(name) = name {
            environment = Some(name.trim_matches(['"', '\'']).to_owned());
        } else if let (Some(environment), Some(url)) = (&environment, line.trim_start().strip_prefix("- conda: "))
            && let Some((name, version)) = release(url)
        {
            found.entry(environment.clone()).or_default().entry(name).or_default().entry(version).or_insert(url);
        }
    }
    let one = |(name, versions): (&str, BTreeMap<&str, &str>)| {
        let [(version, url)] = versions.into_iter().collect::<Vec<_>>()[..] else { return None };
        Some(Package { name: name.into(), version: version.into(), sha256: hashes.get(url).map(|hash| hash.to_string()), conda_forge: url.contains("/conda-forge/") })
    };
    found.into_iter().map(|(name, packages)| (name, packages.into_iter().filter_map(one).collect())).collect()
}

/// A pixi.lock without its PyPI packages, for a manifest that asks for none. With them pixi sees only that they are too many, and keeps the
/// conda packages without a look at what is asked for: `verify_platform_satisfiability` in pixi 0.87.
pub fn without_pypi(text: &str) -> String {
    let mut inside: Option<usize> = None;
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let rest = line.trim_start();
        let depth = line.len() - rest.len();
        if inside.is_some_and(|start| depth > start) {
            continue;
        }
        inside = rest.starts_with("- pypi: ").then_some(depth);
        if inside.is_none() {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Name and version from the address of a conda file.
fn release(url: &str) -> Option<(&str, &str)> {
    let file = url.trim().rsplit('/').next()?;
    let stem = file.strip_suffix(".conda").or_else(|| file.strip_suffix(".tar.bz2"))?;
    let mut parts = stem.rsplitn(3, '-').skip(1);
    let version = parts.next()?;
    Some((parts.next()?, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_without_pypi_keeps_all_of_conda() {
        let conda = "environments:\n  default:\n    packages:\n      linux-64:\n      - conda: https://x/a-1-0.conda\n      - conda: https://x/b-1-0.conda\npackages:\n- conda: https://x/a-1-0.conda\n  depends:\n  - b\n- conda: https://x/b-1-0.conda\n  size: 1\n";
        let both = conda
            .replace("      - conda: https://x/b", "      - pypi: https://y/c.whl\n      - conda: https://x/b")
            .replace("\n- conda: https://x/b", "\n- pypi: https://y/c.whl\n  name: c\n  requires_dist:\n  - d\n- conda: https://x/b");
        assert_ne!(both, conda);
        assert_eq!(without_pypi(&(both + "- pypi: ./e\n  name: e\n")), conda);
    }

    #[test]
    fn the_versions_of_each_environment_are_read() {
        let text = "version: 7\nenvironments:\n  cpu:\n    channels:\n    - url: https://x.org/conda-forge/\n    packages:\n      \
                    linux-64:\n      - conda: https://x.org/conda-forge/noarch/ruamel.yaml-clib-0.2.8-py_1.conda\n      \
                    - conda: https://x.org/conda-forge/linux-64/numpy-1.26.4-h1_0.conda\n      \
                    - pypi: https://x.org/a-1-py3-none-any.whl\n      linux-aarch64:\n      \
                    - conda: https://x.org/conda-forge/linux-aarch64/numpy-2.0.0-h1_0.conda\npackages:\n\
                    - conda: https://x.org/conda-forge/noarch/other-1-0.conda\n  sha256: aa\n\
                    - conda: https://x.org/conda-forge/noarch/ruamel.yaml-clib-0.2.8-py_1.conda\n  sha256: bb\n";
        let found = locked(text);
        let only = Package { name: "ruamel.yaml-clib".into(), version: "0.2.8".into(), sha256: Some("bb".into()), conda_forge: true };
        assert_eq!(found["cpu"], [only]);
        assert_eq!(found.len(), 1);
    }
}
