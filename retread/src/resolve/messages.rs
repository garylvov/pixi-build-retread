//! What uv prints: the explanation of a failure, and the requirements it logs with `--verbose`.
use super::limits::Limits;
use crate::types::PackageName;
use std::collections::BTreeSet;

/// Why a `uv lock` run ended without a lock.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    /// The network or an index did not answer. Worth another try.
    Transport,
    /// A source release of an index could not be built.
    Build { name: PackageName, version: String },
    Conflict,
    Other,
}

const LEVELS: &[&str] = &["TRACE ", "DEBUG ", "INFO ", "WARN "];

const TRANSPORT: &[&str] = &[
    "HTTP status server error",
    "429 Too Many Requests",
    "error sending request",
    "Connection reset by peer",
    "connection closed before message completed",
    "operation timed out",
    "dns error",
    "failed to lookup address information",
    "Temporary failure in name resolution",
    "error decoding response body",
];

/// uv's own explanation without its log. Since 0.13 it starts with `error:`, before with a line that has a `×`.
pub(super) fn explanation(stderr: &str) -> Vec<String> {
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| !LEVELS.iter().any(|level| line.starts_with(level)))
        .collect();
    let start = lines
        .iter()
        .position(|line| line.starts_with("error:") || line.trim_start().starts_with('×'))
        .unwrap_or(0);
    lines[start..].iter().map(|line| line.trim_end().to_string()).filter(|line| !line.is_empty()).collect()
}

pub(super) fn classify(explanation: &[String]) -> Failure {
    let headline = explanation.first().map_or("", String::as_str);
    if headline.contains("No solution found when resolving") {
        return Failure::Conflict;
    }
    if explanation.iter().any(|line| TRANSPORT.iter().any(|sign| line.contains(sign))) {
        return Failure::Transport;
    }
    // "Failed to build `flatdict==4.0.1`" or "Failed to download and build `flatdict==4.0.1`".
    let built = headline
        .contains("Failed to")
        .then(|| headline.split_once("build `"))
        .flatten()
        .and_then(|(_, rest)| rest.split_once('`'))
        .and_then(|(package, _)| package.split_once("=="));
    match built {
        Some((name, version)) => Failure::Build { name: PackageName::new(name), version: version.to_string() },
        None => Failure::Other,
    }
}

/// Packages of which uv says that some releases have no usable wheels: `<name><versions> has no ... wheels`. Other
/// releases may have them, so this only tells what to ask uv about.
pub(super) fn without_files(explanation: &[String]) -> BTreeSet<PackageName> {
    const NEAR: usize = 25;
    let lines = explanation.iter().take_while(|line| !line.trim_start().starts_with("hint:"));
    let words: Vec<&str> = lines.flat_map(|line| line.split_whitespace()).collect();
    let mut out = BTreeSet::new();
    for (index, pair) in words.windows(2).enumerate() {
        let says_so = matches!(pair[0], "has" | "have")
            && pair[1] == "no"
            && words[index + 2..].iter().take(NEAR).any(|word| word.trim_end_matches([',', '.']) == "wheels");
        let Some(before) = index.checked_sub(1).filter(|_| says_so).map(|i| words[i]) else { continue };
        let end = before.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')));
        let name = &before[..end.unwrap_or(before.len())];
        if !name.is_empty() {
            out.insert(PackageName::new(name));
        }
    }
    out
}

/// The names in the explanation of a conflict. Hints are left out: they name packages that are not part of it.
pub(super) fn named(explanation: &[String]) -> Vec<PackageName> {
    explanation
        .iter()
        .take_while(|line| !line.trim_start().starts_with("hint:"))
        .flat_map(|line| line.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))))
        .filter(|word| !word.is_empty())
        .map(|word| PackageName::new(word.trim_end_matches('.')))
        .collect()
}

/// One `Adding transitive dependency for parent==version: child[extra]{marker}range` line.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Logged {
    pub(super) parent: PackageName,
    pub(super) version: String,
    pub(super) child: PackageName,
    pub(super) extra: Option<String>,
    pub(super) marker: Option<String>,
    pub(super) limits: Limits,
}

pub(super) fn logged(stderr: &str) -> Vec<Logged> {
    stderr
        .lines()
        .filter_map(|line| line.strip_prefix("DEBUG Adding transitive dependency for "))
        .filter_map(logged_line)
        // An extra depends on its own package, and every package on Python.
        .filter(|line| line.parent != line.child && line.child.as_str() != "python")
        .collect()
}

fn logged_line(line: &str) -> Option<Logged> {
    let (parent, dependency) = line.split_once(": ")?;
    let (parent, version) = parent.split_once("==")?;
    let end = dependency.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))?;
    let (child, mut rest) = dependency.split_at(end);
    let mut extra = None;
    if let Some(inner) = rest.strip_prefix('[') {
        let (name, after) = inner.split_once(']')?;
        extra = Some(name.to_string());
        rest = after;
    }
    let mut marker = None;
    if let Some(inner) = rest.strip_prefix('{') {
        let (text, after) = inner.split_once('}')?;
        marker = Some(text.to_string());
        rest = after;
    }
    Some(Logged {
        parent: PackageName::new(parent),
        version: version.to_string(),
        child: PackageName::new(child),
        extra,
        marker,
        limits: Limits::from_uv_range(rest.trim())?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NUMPY: &str = include_str!("../../tests/fixtures/resolve/scipy_against_opencv.stderr");
    const FLATDICT: &str = include_str!("../../tests/fixtures/resolve/flatdict_build_failure.stderr");
    const PACKAGING: &str = include_str!("../../tests/fixtures/resolve/isaacsim_packaging_uv_0_13.stderr");

    #[test]
    fn a_conflict_keeps_uvs_words_without_the_log() {
        let text = explanation(&format!("DEBUG Using request connect timeout of 10s\n{NUMPY}"));
        assert!(text[0].starts_with("error: No solution found"));
        assert!(text.iter().all(|line| !line.starts_with("DEBUG")));
        assert_eq!(classify(&text), Failure::Conflict);
        assert!(named(&text).contains(&PackageName::new("numpy")));
    }

    #[test]
    fn the_older_message_format_is_read_too() {
        let text = explanation(PACKAGING);
        assert_eq!(classify(&text), Failure::Conflict);
        assert!(named(&text).contains(&PackageName::new("packaging")));
        let core: Vec<_> = logged(PACKAGING).into_iter().filter(|l| l.child.as_str() == "isaacsim-core").collect();
        assert_eq!(core[0].limits.text, "==5.1.0.0");
        assert_eq!(core[0].parent.as_str(), "isaacsim");
    }

    #[test]
    fn a_package_without_files_is_named() {
        let text = explanation(include_str!("../../tests/fixtures/resolve/usd_core_on_arm.stderr"));
        assert_eq!(without_files(&text), BTreeSet::from([PackageName::new("usd-core")]));
        assert!(without_files(&explanation(NUMPY)).is_empty());
    }

    #[test]
    fn a_build_failure_is_not_a_conflict() {
        let text = explanation(FLATDICT);
        assert_eq!(
            classify(&text),
            Failure::Build { name: PackageName::new("flatdict"), version: "4.0.1".into() }
        );
        assert!(text.iter().any(|line| line.contains("pkg_resources")));
    }

    #[test]
    fn a_server_error_is_transport() {
        let text = explanation(
            "DEBUG Sending fresh GET request for: https://pypi.nvidia.com/pybullet/\n\
             error: Failed to fetch: https://pypi.nvidia.com/pybullet/\n  \
             cause: HTTP status server error (503 Service Unavailable) for url (https://pypi.nvidia.com/pybullet/)\n",
        );
        assert_eq!(classify(&text), Failure::Transport);
    }

    #[test]
    fn extras_and_markers_are_read_from_the_log() {
        let lines = logged(
            "DEBUG Adding transitive dependency for fastapi==0.115.7: uvicorn[standard]>=0.12.0\n\
             DEBUG Adding transitive dependency for click==8.1.7: colorama{sys_platform == 'win32'}*\n\
             DEBUG Adding transitive dependency for uvicorn==0.29.0: uvicorn==0.29.0\n\
             DEBUG Adding direct dependency: fastapi>=0.115.7, <0.115.7+\n",
        );
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].extra.as_deref(), Some("standard"));
        assert_eq!(lines[0].limits.text, ">=0.12.0");
        assert_eq!(lines[1].marker.as_deref(), Some("sys_platform == 'win32'"));
        assert_eq!(lines[1].limits, Limits::none());
    }
}
