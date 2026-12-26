//! What `retread test` found, by environment and NVIDIA driver, in `.retread/tested.json`.
//!
//! No package says which drivers it works with. So every test on a GPU is remembered, and the file is committed: a computer with
//! another driver, or with one that failed, is then told so before the work starts.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::types::Workspace;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Tested {
    environment: String,
    driver: String,
    /// Of the environment's lock. A result says nothing about another lock.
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
    let path = workspace.root.join(".retread").join("lock").join(format!("{name}.toml"));
    Some(format!("{:x}", Sha256::digest(std::fs::read(path).ok()?)))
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
        Err(why) => eprintln!("warning: the result is not remembered: {why}"),
    }
}

/// Tells what is known about an environment with the driver of this computer.
pub fn tell(workspace: &Workspace, name: &str) {
    let (Some(driver), Some(lock)) = (driver(), lock(workspace, name)) else { return };
    match read(workspace) {
        Ok(all) => {
            if let Some(advice) = advice(&all, name, &driver, &lock) {
                eprintln!("warning: {advice}");
            }
        }
        Err(why) => eprintln!("warning: {why}"),
    }
}

fn advice(all: &[Tested], name: &str, driver: &str, lock: &str) -> Option<String> {
    let same: Vec<&Tested> = all.iter().filter(|t| t.environment == name && t.lock == lock).collect();
    let working: Vec<&str> = same.iter().filter(|t| t.failure.is_none()).map(|t| t.driver.as_str()).collect();
    let here = same.iter().find(|t| t.driver == driver);
    match (here.map(|t| &t.failure), working.is_empty()) {
        (Some(None), _) | (None, true) => None,
        (Some(Some(failure)), true) => {
            Some(format!("`{name}` fails with NVIDIA driver {driver}: {failure}. No other driver was tested with this lock"))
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
