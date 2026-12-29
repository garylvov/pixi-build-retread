//! One record per warning or error. `.retread/issues.json`, `--json` and the terminal are all made from these.
use crate::types::{Code, Decision, EnvironmentReport, Location, Outcome, PackageName, Problem};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

pub const FILE: &str = "issues.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Severity {
    Warning,
    Error,
}

/// The order of the fields is the order of the list. Every key is always written; null or `[]` when there is nothing to say.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Issue {
    pub code: Code,
    pub severity: Severity,
    /// None when the issue belongs to the whole workspace.
    pub environment: Option<String>,
    /// None for an import, which `message` names.
    pub package: Option<PackageName>,
    pub platforms: Vec<String>,
    pub asked_by: Vec<String>,
    pub asked: Option<String>,
    pub using: Option<String>,
    pub at: Option<Location>,
    /// One sentence.
    pub message: String,
    pub why: Vec<String>,
    pub fix: String,
    /// What uv, pixi or git printed, by line.
    pub output: Vec<String>,
}

fn plain(severity: Severity, code: Code, message: String, fix: String) -> Issue {
    Issue {
        code,
        severity,
        environment: None,
        package: None,
        platforms: Vec::new(),
        asked_by: Vec::new(),
        asked: None,
        using: None,
        at: None,
        message,
        why: Vec::new(),
        fix,
        output: Vec::new(),
    }
}

/// How many warnings of each kind there are, such as `3 warnings (2 import-missing, 1 relaxed)`. None without any.
pub fn count(decisions: &[&Decision]) -> Option<String> {
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    for issue in decisions.iter().filter_map(|decision| of_decision(decision)) {
        *kinds.entry(issue.code.to_string()).or_default() += 1;
    }
    let all: usize = kinds.values().sum();
    let kinds: Vec<String> = kinds.iter().map(|(kind, number)| format!("{number} {kind}")).collect();
    (all > 0).then(|| format!("{all} warning{} ({})", if all == 1 { "" } else { "s" }, kinds.join(", ")))
}

/// The warning a decision stands for. None for the decisions that leave nothing out and change nothing a package asks for.
pub fn of_decision(decision: &Decision) -> Option<Issue> {
    Some(match decision {
        Decision::Read { .. }
        | Decision::Detected { .. }
        | Decision::Local { .. }
        | Decision::Skipped { .. }
        | Decision::Compiled { .. }
        | Decision::TakenFromConda { .. }
        | Decision::KnownFact { .. } => return None,
        Decision::Missing { module, reason, fix, at } => Issue {
            at: Some(at.clone()),
            ..plain(Severity::Warning, Code::ImportMissing, format!("`{module}`: {reason}"), fix.clone())
        },
        Decision::Unavailable { package, reason, fix, at } => Issue {
            at: Some(at.clone()),
            ..plain(Severity::Warning, Code::PackageUnavailable, format!("`{package}`: {reason}"), fix.clone())
        },
        Decision::Clash { package, other, count, files } => Issue {
            package: Some(package.clone()),
            ..plain(
                Severity::Warning,
                Code::FilesClash,
                format!("{package} and {other} both install {count} files, with different content, such as {}", files.join(", ")),
                format!("state a version of `{package}`, `{other}` or what asks for them in pixi.retread.toml, so that only one of them is needed"),
            )
        },
        Decision::NotInstalled { package, reason, at } => Issue {
            package: Some(package.clone()),
            at: Some(at.clone()),
            ..plain(
                Severity::Warning,
                Code::BuildFailed,
                format!("`{package}` is not installed, only its dependencies: {reason}"),
                format!("run its code from its own folder; to have `{package}` installed, its pyproject.toml needs a [build-system] and sources that work on this computer"),
            )
        },
        Decision::Dropped { package, reason, platforms, asked_by } => Issue {
            package: Some(package.clone()),
            platforms: platforms.clone(),
            asked_by: asked_by.clone(),
            ..plain(
                Severity::Warning,
                Code::NoFileForPlatform,
                format!("{package} is left out for {}: {reason}", platforms.join(", ")),
                format!("nothing if it is not needed there; to require it, name `{package}` in pixi.retread.toml"),
            )
        },
        Decision::DependencyIndex { package, version, index, named_by } => Issue {
            package: Some(package.clone()),
            using: Some(format!("{version} from {index}")),
            at: named_by.clone(),
            ..plain(
                Severity::Warning,
                Code::DependencyIndexUsed,
                format!("{package} {version} comes from {index}, which only a dependency names"),
                format!("state the version or the index of `{package}` in pixi.retread.toml"),
            )
        },
        Decision::Relaxed { package, asked_by, asked, using, because } => Issue {
            package: Some(package.clone()),
            asked_by: vec![asked_by.clone()],
            asked: Some(asked.clone()),
            using: Some(using.clone()),
            why: because.clone(),
            ..plain(
                Severity::Warning,
                Code::LimitRelaxed,
                format!("{asked_by} asks for {package} {asked}, and {using} is used"),
                format!("nothing if it works; otherwise state a version of `{package}` in pixi.retread.toml"),
            )
        },
    })
}

fn of_problem(problem: &Problem) -> Issue {
    let Problem { code, what, why, at, fix, package, platforms, output } = problem.clone();
    Issue { package, platforms, at, why, output, ..plain(Severity::Error, code, what, fix) }
}

/// The issues of the environments and those of the whole workspace, sorted.
pub fn collect(reports: &[EnvironmentReport], problems: &[Box<Problem>]) -> Vec<Issue> {
    let mut out: Vec<Issue> = problems.iter().map(|problem| of_problem(problem)).collect();
    for report in reports {
        let issues: Vec<Issue> = match &report.outcome {
            Outcome::Unchanged { lock } | Outcome::Resolved { lock } => {
                lock.decisions().into_iter().filter_map(of_decision).collect()
            }
            Outcome::Failed { problem } => vec![of_problem(problem)],
        };
        out.extend(issues.into_iter().map(|issue| Issue { environment: Some(report.environment.clone()), ..issue }));
    }
    out.sort();
    out
}

pub fn json(issues: &[Issue]) -> String {
    let mut out = serde_json::to_string_pretty(issues).expect("an issue holds only strings and numbers");
    out.push('\n');
    out
}

/// The imports without a package that the same environments share, as one group that lists the modules.
fn imports_together<'a>(groups: Vec<(Issue, Vec<&'a str>, &'a [String])>) -> Vec<(Issue, Vec<&'a str>, &'a [String])> {
    let (imports, mut out): (Vec<_>, Vec<_>) = groups.into_iter().partition(|(issue, _, _)| issue.code == Code::ImportMissing);
    let mut by_place: BTreeMap<Vec<&str>, Vec<Issue>> = BTreeMap::new();
    for (issue, environments, _) in imports {
        by_place.entry(environments).or_default().push(issue);
    }
    for (environments, mut issues) in by_place {
        if issues.len() > 1 {
            // A message starts with the module in backticks.
            let modules: BTreeSet<&str> = issues.iter().filter_map(|issue| issue.message.split('`').nth(1)).collect();
            let list: Vec<&str> = modules.into_iter().collect();
            issues = vec![plain(
                Severity::Warning,
                Code::ImportMissing,
                format!("no package of the environment provides these imports: {}", list.join(", ")),
                format!(
                    "write the packages you need under [pypi-dependencies] in pixi.retread.toml; .retread/{FILE} has the place and the fix of each import"
                ),
            )];
        }
        out.extend(issues.into_iter().map(|issue| (issue, environments.clone(), &[] as &[String])));
    }
    out
}

/// Warnings first, so that errors are the last thing on the screen. An issue that several environments share is shown once;
/// what a tool printed is then that of the first one.
pub fn text(issues: &[Issue]) -> String {
    let mut groups: Vec<(Issue, Vec<&str>, &[String])> = Vec::new();
    for issue in issues {
        let same = Issue { environment: None, output: Vec::new(), ..issue.clone() };
        let environment = issue.environment.as_deref();
        match groups.iter_mut().find(|(known, _, _)| *known == same) {
            Some((_, environments, _)) => environments.extend(environment),
            None => groups.push((same, environment.into_iter().collect(), issue.output.as_slice())),
        }
    }
    let mut groups = imports_together(groups);
    groups.sort_by_key(|(issue, _, _)| issue.severity);
    let mut out = String::new();
    for (issue, environments, output) in &groups {
        let severity = match issue.severity {
            Severity::Warning => "warning",
            Severity::Error => "ERROR",
        };
        let place = if environments.is_empty() { "workspace".to_string() } else { environments.join(", ") };
        let _ = writeln!(out, "{severity:<7}  {}  [{place}]", issue.code);
        let mut field = |label: &str, text: &str| {
            for (index, line) in text.lines().enumerate() {
                let label = if index == 0 { label } else { "" };
                let _ = writeln!(out, "    {label:<6}  {line}");
            }
        };
        field("what", &issue.message);
        for why in &issue.why {
            field("why", why);
        }
        if let Some(at) = &issue.at {
            field("where", &at.to_string());
        }
        field("fix", &issue.fix);
        field("output", &output.join("\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(environment: &str, output: &str) -> EnvironmentReport {
        let at = Some(Location { file: "pixi.retread.toml".into(), line: Some(41) });
        let why = vec!["a needs b<1".into()];
        let problem = Problem::new(Code::NoSolution, "nothing fits".into(), why, at, "change line 41".into());
        let outcome = Outcome::Failed { problem: problem.printed(vec![output.into()]) };
        EnvironmentReport { environment: environment.into(), seconds: 9.0, outcome }
    }

    #[test]
    fn imports_without_a_package_are_one_entry_per_group_of_environments() {
        let import = |module: &str, environment: &str| Issue {
            environment: Some(environment.into()),
            ..plain(Severity::Warning, Code::ImportMissing, format!("`{module}`: it is imported"), "write it".into())
        };
        let shown = text(&[import("ipdb", "a"), import("ipdb", "b"), import("bpy", "a"), import("bpy", "b"), import("rclpy", "b")]);
        assert_eq!(shown.matches("import-missing").count(), 2);
        assert!(shown.contains("[a, b]") && shown.contains("bpy, ipdb") && shown.contains("`rclpy`: it is imported"));
    }

    #[test]
    fn a_failure_that_two_environments_share_is_shown_once_with_everything_it_says() {
        let issues = collect(&[failed("sage", "first"), failed("gpu", "second")], &[]);
        assert_eq!(issues.len(), 2);
        let out = text(&issues);
        for part in ["no-solution  [gpu, sage]", "nothing fits", "a needs b<1", "pixi.retread.toml:41", "change line 41", "second"] {
            assert_eq!(out.matches(part).count(), 1, "{part} in {out}");
        }
        let json: serde_json::Value = serde_json::from_str(&json(&issues)).unwrap();
        assert_eq!(json[0]["code"], "no-solution");
        assert_eq!(json[1]["environment"], "sage");
        assert_eq!(json[1]["at"]["line"], 41);
    }
}
