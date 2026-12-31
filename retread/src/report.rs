//! What people read: the table and the issues on the terminal, and `.retread/log/<environment>.txt` with every decision.
//! Plain ASCII, stable order.

use std::fmt::Write as _;

use serde::Serialize;

use crate::{
    issues::{self, Issue},
    types::{Decision, Environment, EnvironmentLock, EnvironmentReport, Found, Outcome, PackageName, Workspace},
};

const HEADER: [&str; 6] = ["ENV", "RESULT", "TIME", "PACKAGES", "DETECTED", "RELAXED"];

/// `storage` is `Store::describe()`, printed once above the table. `not_generated` names the environments
/// whose failure kept `.retread/pixi.toml` and `.retread/pixi.lock` from being updated.
pub fn text(storage: &[String], reports: &[EnvironmentReport], issues: &[Issue], not_generated: &[String]) -> String {
    let mut out = String::new();
    for line in storage {
        let _ = writeln!(out, "{}", ascii(line));
    }
    let mut rows = vec![HEADER.map(String::from)];
    rows.extend(reports.iter().map(row));
    let widths: Vec<usize> = (0..HEADER.len())
        .map(|column| rows.iter().map(|row| row[column].len()).max().unwrap_or(0))
        .collect();
    for row in &rows {
        let line: Vec<String> = row
            .iter()
            .zip(&widths)
            .map(|(cell, &width)| format!("{cell:<width$}"))
            .collect();
        let _ = writeln!(out, "{}", line.join("  ").trim_end());
    }
    let issues = ascii(&issues::text(issues));
    if !issues.is_empty() {
        out.push('\n');
        out.push_str(&issues);
    }
    if !not_generated.is_empty() {
        let _ = writeln!(
            out,
            "\n.retread/pixi.toml and .retread/pixi.lock were left as they were, because these environments failed: {}",
            ascii(&not_generated.join(", "))
        );
    }
    out
}

pub fn json(storage: &[String], reports: &[EnvironmentReport], issues: &[Issue], not_generated: &[String]) -> String {
    #[derive(Serialize)]
    struct Output<'a> {
        storage: &'a [String],
        environments: &'a [EnvironmentReport],
        issues: &'a [Issue],
        /// Null unless failures kept the generated manifest from being updated.
        manifest_left_as_it_was: Option<LeftAsItWas<'a>>,
    }
    #[derive(Serialize)]
    struct LeftAsItWas<'a> {
        failed_environments: &'a [String],
    }
    let output = Output {
        storage,
        environments: reports,
        issues,
        manifest_left_as_it_was: (!not_generated.is_empty()).then_some(LeftAsItWas {
            failed_environments: not_generated,
        }),
    };
    let mut out = serde_json::to_string_pretty(&output)
        .expect("a report holds only strings, numbers and UTF-8 paths");
    out.push('\n');
    out
}

fn ascii(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii() { c } else { '?' })
        .collect()
}

fn row(report: &EnvironmentReport) -> [String; 6] {
    let name = ascii(&report.environment);
    let time = format!("{:.1}s", report.seconds);
    let (result, lock) = match &report.outcome {
        Outcome::Unchanged { lock } => ("unchanged", Some(lock)),
        Outcome::Resolved { lock } => ("resolved", Some(lock)),
        Outcome::Failed { .. } => ("FAILED", None),
    };
    let Some(lock) = lock else {
        return [name, result.into(), time, String::new(), String::new(), String::new()];
    };
    let all = lock.decisions();
    let detected = all.iter().filter(|d| matches!(d, Decision::Detected { .. })).count();
    let relaxed = all.iter().filter(|d| matches!(d, Decision::Relaxed { .. })).count();
    [
        name,
        result.into(),
        time,
        lock.resolution.packages.len().to_string(),
        detected.to_string(),
        relaxed.to_string(),
    ]
}

/// The kind word and the sentence of one decision.
fn sentence(decision: &Decision) -> (String, String) {
    if let Some(issue) = issues::of_decision(decision) {
        return (issue.code.to_string(), issue.message);
    }
    let (kind, what) = match decision {
        Decision::Read { subject, what, at } => ("read", format!("{subject}: {what} ({at})")),
        Decision::Local { module, file, at } => ("local", format!("{module}: a file of the same source, {file} ({at})")),
        Decision::Detected { package, found, reason, at } => (found_as(*found), format!("{package}: {reason} ({at})")),
        Decision::Skipped { subject, reason, at } => ("skipped", format!("{subject}: {reason} ({at})")),
        Decision::Compiled { package, needs, at } => {
            ("compiled", format!("{package}: its build imports {}, so it is compiled after those are installed ({at})", needs.join(", ")))
        }
        Decision::TakenFromConda { package, version, conda_name } => {
            ("conda", format!("{package} {version}: source only on PyPI, taken from conda as {conda_name}"))
        }
        Decision::KnownFact { entry, reason } => ("fact", format!("{entry}: {reason}")),
        Decision::Missing { .. }
        | Decision::Unavailable { .. }
        | Decision::Dropped { .. }
        | Decision::NotInstalled { .. }
        | Decision::Clash { .. }
        | Decision::DependencyIndex { .. }
        | Decision::Relaxed { .. } => unreachable!("these are issues"),
    };
    (kind.to_string(), what)
}

fn found_as(found: Found) -> &'static str {
    match found {
        Found::Imported => "imported",
        Found::Declared => "declared",
        Found::ByRetread => "added",
    }
}

/// The folder in `.retread` with one readable file per environment.
pub const LOG: &str = "log";

/// The parts of the log, in reading order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Read,
    TopLevel,
    Imported,
    Declared,
    ByRetread,
    Compiled,
    Conda,
    Relaxed,
    Index,
    Clash,
    Dropped,
    Missing,
    Local,
    Skipped,
}

impl Part {
    const ALL: [(Part, &str); 14] = [
        (Part::Read, "CODE THAT WAS READ"),
        (Part::TopLevel, "DECLARED IN pixi.retread.toml, always wins"),
        (Part::Imported, "FOUND BY SCANNING THE CODE: it is imported"),
        (Part::Declared, "DECLARED BY THE PROJECTS, in files such as environment.yml; the code can import it too"),
        (Part::ByRetread, "ADDED BY RETREAD, each for the reason below it"),
        (Part::Compiled, "COMPILED when it is installed, because its build imports packages of the environment"),
        (Part::Conda, "TAKEN FROM CONDA, because PyPI has only its source"),
        (Part::Relaxed, "LIMITS OF PACKAGES THAT WERE DROPPED, because they contradict something else"),
        (Part::Index, "FOUND ONLY ON AN INDEX THAT A DEPENDENCY NAMES"),
        (Part::Clash, "OVERWRITE EACH OTHER'S FILES"),
        (Part::Dropped, "LEFT OUT, because it cannot be installed"),
        (Part::Missing, "IMPORTED, but no package provides it: needs your decision"),
        (Part::Local, "IMPORTED, and a file of the same source: nothing to install"),
        (Part::Skipped, "SEEN AND NOT ADDED"),
    ];
}

/// Everything that was read and decided for one environment, with the place of each. Made from the lock alone.
pub fn log(environment: &Environment, report: &EnvironmentReport) -> String {
    let mut out = format!("What retread read and decided for the environment {}. Generated, do not edit.\n", environment.name);
    let lock = match &report.outcome {
        Outcome::Unchanged { lock } | Outcome::Resolved { lock } => lock,
        Outcome::Failed { problem } => {
            let _ = writeln!(out, "\nIt has no valid lock: {}\nSee ../{}.", problem.what, issues::FILE);
            return ascii(&out);
        }
    };
    let packages = &lock.resolution.packages;
    let with_version = |name: &PackageName| match packages.iter().find(|p| &p.name == name) {
        Some(package) => format!("{name} {}", package.version),
        None => name.to_string(),
    };
    // Each entry: what it is about, then the lines below it.
    let mut entries: Vec<(Part, String, Vec<String>)> = Vec::new();
    for r in &environment.pypi {
        let asked = if r.specifier.is_empty() { "any version" } else { &r.specifier };
        entries.push((Part::TopLevel, with_version(&r.name), vec![format!("PyPI, {asked}"), r.at.to_string()]));
    }
    for r in &environment.conda {
        entries.push((Part::TopLevel, r.name.clone(), vec![format!("conda, {}", r.spec), r.at.to_string()]));
    }
    for decision in lock.decisions() {
        entries.push(match decision {
            Decision::Read { subject, what, at } => (Part::Read, subject.clone(), vec![what.clone(), at.to_string()]),
            Decision::Detected { package, found, reason, at } => {
                let part = match found {
                    Found::Imported => Part::Imported,
                    Found::Declared => Part::Declared,
                    Found::ByRetread => Part::ByRetread,
                };
                (part, with_version(package), vec![reason.clone(), at.to_string()])
            }
            Decision::KnownFact { entry, reason } => (Part::ByRetread, entry.clone(), vec![reason.clone()]),
            Decision::TakenFromConda { package, version, conda_name } => {
                (Part::Conda, format!("{package} {version}"), vec![format!("as the conda package {conda_name}")])
            }
            Decision::Relaxed { package, asked_by, asked, using, because } => {
                let mut lines = vec![format!("{asked_by} asks for {asked}, and {using} is used")];
                lines.extend(because.iter().cloned());
                (Part::Relaxed, package.to_string(), lines)
            }
            Decision::DependencyIndex { package, version, index, named_by } => {
                let mut lines = vec![index.clone()];
                lines.extend(named_by.as_ref().map(ToString::to_string));
                (Part::Index, format!("{package} {version}"), lines)
            }
            Decision::Dropped { package, reason, platforms, asked_by } => {
                let lines = vec![reason.clone(), format!("on {}", platforms.join(", ")), format!("asked for by {}", asked_by.join(", "))];
                (Part::Dropped, package.to_string(), lines)
            }
            Decision::Clash { package, other, count, files } => {
                (Part::Clash, format!("{package} and {other}"), vec![format!("{count} files, such as {}", files.join(", "))])
            }
            Decision::NotInstalled { package, reason, at } => {
                let what = "it is not installed, only its dependencies";
                (Part::Dropped, package.to_string(), vec![what.into(), reason.clone(), at.to_string()])
            }
            Decision::Unavailable { package: module, reason, fix, at } | Decision::Missing { module, reason, fix, at } => {
                (Part::Missing, module.clone(), vec![reason.clone(), format!("to fix it, {fix}"), at.to_string()])
            }
            Decision::Compiled { package, needs, at } => {
                (Part::Compiled, package.to_string(), vec![format!("its build imports {}", needs.join(", ")), at.to_string()])
            }
            Decision::Local { module, file, at } => {
                (Part::Local, module.clone(), vec![format!("it is {file}"), format!("imported at {at}")])
            }
            Decision::Skipped { subject, reason, at } => {
                (Part::Skipped, subject.clone(), vec![reason.clone(), at.to_string()])
            }
        });
    }
    entries.sort();
    for (part, title) in Part::ALL {
        let here: Vec<_> = entries.iter().filter(|(of, _, _)| *of == part).collect();
        if here.is_empty() {
            continue;
        }
        let _ = writeln!(out, "\n{title} ({})", here.len());
        for (_, subject, lines) in here {
            let _ = writeln!(out, "  {subject}");
            for line in lines {
                let _ = writeln!(out, "      {line}");
            }
        }
    }
    let _ = writeln!(out, "\n{} packages in total, all in ../lock/{}.toml.", packages.len(), environment.name);
    ascii(&out)
}

/// Why `package` is in each environment, from the committed locks and the top-level entries. Empty if it is in none.
pub fn explain(
    workspace: &Workspace,
    locks: &[EnvironmentLock],
    package: &PackageName,
) -> String {
    let mut out = String::new();
    for lock in locks {
        let environment = workspace
            .environments
            .iter()
            .find(|e| e.name == lock.environment);
        let reasons = reasons(environment, lock, package);
        let version = lock
            .resolution
            .packages
            .iter()
            .find(|p| &p.name == package)
            .map(|p| p.version.as_str());
        if version.is_none() && reasons.is_empty() {
            continue;
        }
        let version = version.unwrap_or("(conda)");
        let _ = writeln!(out, "{}  {package} {version}", ascii(&lock.environment));
        if reasons.is_empty() {
            let _ = writeln!(out, "    needed by another package; the lock does not record which");
        }
        for reason in reasons {
            let _ = writeln!(out, "    {}", ascii(&reason));
        }
    }
    out
}

fn reasons(
    environment: Option<&Environment>,
    lock: &EnvironmentLock,
    package: &PackageName,
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(environment) = environment {
        for r in environment.pypi.iter().filter(|r| &r.name == package) {
            out.push(format!("listed as a PyPI dependency at {}", r.at));
        }
        for r in environment.conda.iter().filter(|r| &PackageName::new(&r.name) == package) {
            out.push(format!("listed as a conda dependency at {}", r.at));
        }
    }
    for decision in lock.decisions() {
        let about = match decision {
            Decision::Detected { package: p, .. }
            | Decision::Dropped { package: p, .. }
            | Decision::NotInstalled { package: p, .. }
            | Decision::Compiled { package: p, .. }
            | Decision::DependencyIndex { package: p, .. }
            | Decision::TakenFromConda { package: p, .. } => p == package,
            Decision::Relaxed { package: p, asked_by, .. } => {
                p == package || &PackageName::new(asked_by) == package
            }
            Decision::Read { .. } => false,
            Decision::Clash { package: p, other, .. } => p == package || other == package,
            Decision::Skipped { subject, .. }
            | Decision::Local { module: subject, .. }
            | Decision::Unavailable { package: subject, .. }
            | Decision::Missing { module: subject, .. } => {
                &PackageName::new(subject) == package
            }
            Decision::KnownFact { entry, .. } => entry
                .split_whitespace()
                .next()
                .is_some_and(|word| &PackageName::new(word) == package),
        };
        if about {
            let (kind, what) = sentence(decision);
            out.push(format!("{kind}: {what}"));
        }
    }
    out
}
