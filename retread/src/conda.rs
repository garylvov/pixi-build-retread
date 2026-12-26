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
