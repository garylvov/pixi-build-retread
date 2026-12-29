//! What `retread test` found, by environment and NVIDIA driver, in `.retread/tested.json`.
//!
//! No package says which drivers it works with. So every test on a GPU is remembered, and the file is committed: a computer with
//! another driver, or with one that failed, is then told so before the work starts.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{progress, types::Workspace};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Tested {
    environment: String,
    driver: String,
    /// Checksum of the environment's packages, see `packages_in`. A result says nothing about other packages.
    lock: String,
    /// None if everything worked.
    failure: Option<String>,
}

fn file(workspace: &Workspace) -> PathBuf {
    workspace.root.join(".retread").join("tested.json")
}

/// The driver that is loaded here, from the kernel, because `nvidia-smi` can take seconds.
fn driver() -> Option<String> {
    version_in(&std::fs::read_to_string("/proc/driver/nvidia/version").ok()?)
}

/// `NVRM version: NVIDIA UNIX x86_64 Kernel Module  615.71.10  Tue ...`
fn version_in(text: &str) -> Option<String> {
    let version = |word: &&str| word.contains('.') && word.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    text.lines().next()?.split_whitespace().find(version).map(str::to_string)
}

fn lock(workspace: &Workspace, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(workspace.root.join(".retread").join("pixi.lock")).ok()?;
    Some(format!("{:x}", Sha256::digest(packages_in(&text, name)?)))
}

/// One line for each package that pixi installs in an environment, sorted. The rest of the lock files says how it was found, and
/// can change while the packages stay the same.
fn packages_in(pixi_lock: &str, name: &str) -> Option<String> {
    let lock: serde_yaml::Value = serde_yaml::from_str(pixi_lock).ok()?;
    let platforms = lock.get("environments")?.get(name)?.get("packages")?.as_mapping()?;
    let mut lines = Vec::new();
    for (platform, packages) in platforms {
        for package in packages.as_sequence()? {
            for (kind, place) in package.as_mapping()? {
                lines.push(format!("{} {} {}\n", platform.as_str()?, kind.as_str()?, place.as_str().unwrap_or_default()));
            }
        }
    }
    lines.sort();
    Some(lines.concat())
}

fn read(workspace: &Workspace) -> Result<Vec<Tested>, String> {
    let path = file(workspace);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("{} is not readable: {e}; delete it", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{} is not readable: {e}", path.display())),
    }
}

/// Remembers the result of a test on a GPU, and says whether the driver makes the difference.
pub fn remember(workspace: &Workspace, name: &str, failure: Option<String>) {
    let (Some(driver), Some(lock)) = (driver(), lock(workspace, name)) else { return };
    let now = Tested { environment: name.into(), driver, lock, failure };
    let written = read(workspace).and_then(|mut all| {
        // Results for an earlier lock of this environment are of no more use.
        all.retain(|t| t.environment != now.environment || t.lock == now.lock && t.driver != now.driver);
        all.push(now.clone());
        all.sort();
        let text = serde_json::to_string_pretty(&all).map_err(|e| e.to_string())?;
        std::fs::write(file(workspace), text + "\n").map_err(|e| format!("cannot write {}: {e}", file(workspace).display()))?;
        Ok(all)
    });
    match written {
        Ok(all) if now.failure.is_some() => println!("  {}", advice(&all, name, &now.driver, &now.lock).unwrap_or_default()),
        Ok(_) => {}
        Err(why) => progress::say(&format!("warning: the result is not remembered: {why}")),
    }
}

/// How many conda and PyPI packages pixi installs in an environment on this kind of machine. None if that depends on more, such as
/// on a GPU.
pub fn count(workspace: &Workspace, name: &str, subdir: &str) -> Option<(usize, usize)> {
    count_in(&std::fs::read_to_string(workspace.root.join(".retread").join("pixi.lock")).ok()?, name, subdir)
}

fn count_in(pixi_lock: &str, name: &str, subdir: &str) -> Option<(usize, usize)> {
    let lock: serde_yaml::Value = serde_yaml::from_str(pixi_lock).ok()?;
    let text = |value: &serde_yaml::Value, key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_string);
    // pixi.retread.toml can give platforms names of their own.
    let ours: Vec<String> = lock.get("platforms")?.as_sequence()?.iter().filter(|p| text(p, "subdir").as_deref() == Some(subdir)).filter_map(|p| text(p, "name")).collect();
    let platforms = lock.get("environments")?.get(name)?.get("packages")?.as_mapping()?;
    let mut fitting = platforms.iter().filter(|(platform, _)| platform.as_str().is_some_and(|platform| platform == subdir || ours.iter().any(|name| name == platform)));
    let packages = fitting.next()?.1.as_sequence()?;
    if fitting.next().is_some() {
        return None;
    }
    let of = |kind: &str| packages.iter().filter(|package| package.get(kind).is_some()).count();
    Some((of("conda"), of("pypi")))
}

/// Tells what is known about an environment with the driver of this computer.
pub fn tell(workspace: &Workspace, name: &str) {
    let Some(driver) = driver() else { return };
    match read(workspace) {
        Ok(all) => {
            // pixi.lock can be large, so it is only read when there is a result to compare with.
            let lock = all.iter().any(|t| t.environment == name).then(|| lock(workspace, name)).flatten();
            if let Some(advice) = lock.and_then(|lock| advice(&all, name, &driver, &lock)) {
                progress::say(&format!("warning: {advice}"));
            }
        }
        Err(why) => progress::say(&format!("warning: {why}")),
    }
}

fn advice(all: &[Tested], name: &str, driver: &str, lock: &str) -> Option<String> {
    let same: Vec<&Tested> = all.iter().filter(|t| t.environment == name && t.lock == lock).collect();
    let working: Vec<&str> = same.iter().filter(|t| t.failure.is_none()).map(|t| t.driver.as_str()).collect();
    let here = same.iter().find(|t| t.driver == driver);
    match (here.map(|t| &t.failure), working.is_empty()) {
        (Some(None), _) | (None, true) => None,
        (Some(Some(failure)), true) => {
            Some(format!("`{name}` fails with NVIDIA driver {driver}: {failure}. No other driver was tested with this lock: `retread test --env {name}` on a computer with another one shows whether the driver is the cause"))
        }
        (Some(Some(failure)), false) => Some(format!(
            "`{name}` fails with NVIDIA driver {driver}: {failure}. The same lock works with {}, so look at the driver or the card first",
            working.join(", ")
        )),
        (None, false) => {
            Some(format!("`{name}` was tested with NVIDIA driver {}, and this computer has {driver}: run `retread test --env {name}`", working.join(", ")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tested(driver: &str, failure: Option<&str>) -> Tested {
        Tested { environment: "sim".into(), driver: driver.into(), lock: "a".into(), failure: failure.map(str::to_string) }
    }

    #[test]
    fn the_driver_is_read_from_both_kinds_of_kernel_module() {
        let closed = "NVRM version: NVIDIA UNIX x86_64 Kernel Module  615.71.10  Tue Oct  6 01:02:03 UTC 2026\nGCC version:  gcc 13.3.0\n";
        let open = "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  595.71.05  Release Build  (builder)\n";
        assert_eq!(version_in(closed).as_deref(), Some("615.71.10"));
        assert_eq!(version_in(open).as_deref(), Some("595.71.05"));
        assert_eq!(version_in(""), None);
    }

    #[test]
    fn a_result_belongs_to_the_installed_packages() {
        let lock = "version: 6\nenvironments:\n  sim:\n    channels: []\n    packages:\n      linux-64:\n      - pypi: https://b.whl\n      - conda: https://a.conda\npackages: []\n";
        assert_eq!(packages_in(lock, "sim").as_deref(), Some("linux-64 conda https://a.conda\nlinux-64 pypi https://b.whl\n"));
        assert_eq!(packages_in(lock, "other"), None);
    }

    #[test]
    fn packages_are_counted_for_a_platform_with_a_name_of_its_own() {
        let lock = "version: 7\nplatforms:\n- name: cpu\n  subdir: linux-64\n- name: cuda\n  subdir: linux-64\nenvironments:\n  one:\n    packages:\n      cpu:\n      - conda: https://a.conda\n      - pypi: https://b.whl\n      - pypi: https://c.whl\n  two:\n    packages:\n      cpu:\n      - conda: https://a.conda\n      cuda:\n      - conda: https://a.conda\n";
        assert_eq!(count_in(lock, "one", "linux-64"), Some((1, 2)));
        assert_eq!(count_in(lock, "one", "linux-aarch64"), None);
        assert_eq!(count_in(lock, "two", "linux-64"), None);
    }

    #[test]
    fn a_driver_that_failed_is_told_with_those_that_work() {
        let all = [tested("580.65.06", None), tested("615.71.10", Some("it crashed"))];
        let told = advice(&all, "sim", "615.71.10", "a").unwrap();
        assert!(told.contains("fails with NVIDIA driver 615.71.10: it crashed. The same lock works with 580.65.06"), "{told}");
        assert!(advice(&all, "sim", "600.1", "a").unwrap().contains("run `retread test --env sim`"));
        assert_eq!(advice(&all, "sim", "580.65.06", "a"), None);
        // Another lock or environment has no result yet.
        assert_eq!(advice(&all, "sim", "615.71.10", "b"), None);
        assert_eq!(advice(&all, "other", "615.71.10", "a"), None);
    }
}
