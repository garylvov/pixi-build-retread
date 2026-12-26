//! Finds uv and pixi on PATH and refuses a version below the minimum.

use std::{
    ffi::OsStr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    str::FromStr,
};

use pep440_rs::Version;

use crate::{
    facts::{MINIMUM_PIXI, MINIMUM_UV},
    types::{Code, Problem, Result},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tool {
    pub path: PathBuf,
    pub version: String,
}

pub fn uv() -> Result<Tool> {
    let fix = format!("curl -LsSf https://astral.sh/uv/{MINIMUM_UV}/install.sh | sh");
    find("uv", MINIMUM_UV, &fix, std::env::var_os("PATH").as_deref())
}

pub fn pixi() -> Result<Tool> {
    let fix = format!("curl -fsSL https://pixi.sh/install.sh | PIXI_VERSION=v{MINIMUM_PIXI} sh");
    find("pixi", MINIMUM_PIXI, &fix, std::env::var_os("PATH").as_deref())
}

fn problem(what: String, why: String, fix: &str) -> Box<Problem> {
    Problem::new(
        Code::ToolMissing,
        what,
        vec![why],
        None,
        format!("install it with: {fix}"),
    )
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn find(name: &str, minimum: &str, fix: &str, search: Option<&OsStr>) -> Result<Tool> {
    let path = search
        .and_then(|list| {
            std::env::split_paths(list)
                .map(|dir| dir.join(name))
                .find(|candidate| is_executable(candidate))
        })
        .ok_or_else(|| {
            problem(
                format!("{name} is not on PATH"),
                format!("{name} {minimum} or newer is required"),
                fix,
            )
        })?;

    let output = Command::new(&path).arg("--version").output().map_err(|error| {
        problem(
            format!("{} --version could not be run", path.display()),
            error.to_string(),
            fix,
        )
    })?;
    let printed = String::from_utf8_lossy(&output.stdout);
    let version = parse_version(&printed).filter(|_| output.status.success()).ok_or_else(|| {
        problem(
            format!("{} --version gave no version", path.display()),
            format!("status {}, output {:?}", output.status, printed.trim()),
            fix,
        )
    })?;

    if older(&version, minimum) {
        return Err(problem(
            format!("{name} {version} is too old"),
            format!(
                "{} is version {version}; the minimum is {minimum}",
                path.display()
            ),
            fix,
        ));
    }
    Ok(Tool { path, version })
}

/// `uv 0.13.10 (abc 2026-01-01)` and `pixi 0.86.0` both give the second word.
fn parse_version(printed: &str) -> Option<String> {
    let word = printed.split_whitespace().nth(1)?;
    Version::from_str(word).ok()?;
    Some(word.to_string())
}

fn older(version: &str, minimum: &str) -> bool {
    match (Version::from_str(version), Version::from_str(minimum)) {
        (Ok(version), Ok(minimum)) => version < minimum,
        _ => true,
    }
}

/// How much of the output of a failed build is shown.
const SHOWN_LINES: usize = 12;

/// From the first line that names an error; compilers and CMake go on after it.
pub fn first_error(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let is_error = |line: &&str| line.to_ascii_lowercase().contains("error") && !line.starts_with('×');
    let start = lines.iter().position(is_error).unwrap_or(lines.len().saturating_sub(SHOWN_LINES));
    let words = lines[start..].iter().take(SHOWN_LINES).flat_map(|line| line.split_whitespace());
    // Other absolute paths are temporary folders and the cache.
    words.map(|word| if word.trim_start_matches(['"', '\'', '`', '(']).starts_with('/') { "<path>" } else { word }).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_compared_numerically() {
        assert_eq!(parse_version("uv 0.13.10 (abc 2026-01-01)\n").as_deref(), Some("0.13.10"));
        assert!(older("0.13.9", "0.13.10"));
        assert!(!older("0.100.0", "0.86.0"));
    }
}
