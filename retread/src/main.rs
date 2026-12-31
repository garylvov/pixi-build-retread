mod compile;
mod conda;
mod detect;
mod emit;
mod facts;
mod install;
mod intent;
mod issues;
mod libraries;
mod lockfile;
mod progress;
mod report;
mod resolve;
mod store;
mod tested;
mod tools;
mod types;

use std::os::unix::process::ExitStatusExt;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    sync::{
        Condvar, Mutex, OnceLock, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use sha2::{Digest, Sha256};

use crate::{
    lockfile::LockState,
    resolve::Given,
    store::Store,
    tools::Tool,
    types::{
        Additions, Code, Decision, Environment, EnvironmentLock, EnvironmentReport, LockedPackage, Location, Outcome,
        PackageName, Problem, Requirement, Resolution, Result, Source, Workspace,
    },
};

const USAGE: &str = "usage:
  retread lock [--env NAME]... [--upgrade [PACKAGE]]... [--json] [--manifest PATH]
  retread install --env NAME... [--manifest PATH]
  retread run --env NAME [--manifest PATH] COMMAND...
  retread test --env NAME... [--manifest PATH]
  retread check [--json]
  retread explain PACKAGE
  retread --version | --help
The manifest is ./pixi.retread.toml unless --manifest names another.";

const MANIFEST: &str = "pixi.retread.toml";
/// How often pixi is asked for conda packages because an answer changed what to ask.
const MAX_CONDA_ROUNDS: u8 = 4;
/// How often an environment is tested again because libraries were found. A library can need another one.
const MAX_LIBRARY_ROUNDS: u8 = 3;
/// Exit code for wrong usage.
const USAGE_ERROR: u8 = 2;

/// Which versions of the last lock are given up.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Upgrade {
    Nothing,
    Packages(Vec<PackageName>),
    Everything,
}

impl Upgrade {
    /// Whether this package is solved without its last version.
    fn covers(&self, package: &PackageName) -> bool {
        match self {
            Upgrade::Nothing => false,
            Upgrade::Packages(list) => list.contains(package),
            Upgrade::Everything => true,
        }
    }

    /// Whether an environment has to be solved although its lock is valid.
    fn concerns(&self, lock: &EnvironmentLock) -> bool {
        *self == Upgrade::Everything || lock.resolution.packages.iter().any(|p| self.covers(&p.name))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Lock {
        environments: Vec<String>,
        upgrade: Upgrade,
        json: bool,
        manifest: PathBuf,
    },
    Install {
        environments: Vec<String>,
        manifest: PathBuf,
    },
    Test {
        environments: Vec<String>,
        manifest: PathBuf,
    },
    Run {
        environment: String,
        command: Vec<String>,
        manifest: PathBuf,
    },
    Check {
        json: bool,
    },
    Explain {
        package: String,
    },
    Version,
    Help,
}

fn parse(arguments: &[String]) -> std::result::Result<Action, String> {
    let (command, rest) = arguments.split_first().ok_or("no command")?;
    let unknown = |argument: &str| format!("unknown argument `{argument}`");
    match (command.as_str(), rest) {
        ("--version", []) => return Ok(Action::Version),
        ("--help", []) => return Ok(Action::Help),
        _ => {}
    }
    match command.as_str() {
        "lock" => {
            let (mut environments, mut json, mut manifest) = (Vec::new(), false, None);
            let mut upgrade = Upgrade::Nothing;
            let mut rest = rest.iter().peekable();
            while let Some(argument) = rest.next() {
                if argument == "--upgrade" {
                    let package = rest.next_if(|v| !v.starts_with("--")).map(|v| PackageName::new(v));
                    upgrade = match (upgrade, package) {
                        (Upgrade::Nothing, None) => Upgrade::Everything,
                        (Upgrade::Nothing, Some(package)) => Upgrade::Packages(vec![package]),
                        (Upgrade::Packages(mut list), Some(package)) => {
                            list.push(package);
                            Upgrade::Packages(list)
                        }
                        _ => return Err("`--upgrade` without a package already means all of them".into()),
                    };
                    continue;
                }
                let mut value = || {
                    rest.next()
                        .filter(|v| !v.starts_with("--"))
                        .cloned()
                        .ok_or(format!("`{argument}` needs a value"))
                };
                match argument.as_str() {
                    "--env" => environments.push(value()?),
                    "--manifest" if manifest.is_none() => manifest = Some(PathBuf::from(value()?)),
                    "--json" => json = true,
                    other => return Err(unknown(other)),
                }
            }
            Ok(Action::Lock {
                environments,
                upgrade,
                json,
                manifest: manifest.unwrap_or_else(|| PathBuf::from(MANIFEST)),
            })
        }
        "install" | "test" | "run" => {
            let (mut environments, mut manifest) = (Vec::new(), None);
            let mut rest = rest.iter().peekable();
            while let Some(argument) = rest.next_if(|v| v.starts_with("--")) {
                let mut value = || rest.next().filter(|v| !v.starts_with("--")).cloned().ok_or(format!("`{argument}` needs a value"));
                match argument.as_str() {
                    "--env" => environments.push(value()?),
                    "--manifest" if manifest.is_none() => manifest = Some(PathBuf::from(value()?)),
                    other => return Err(unknown(other)),
                }
            }
            let words: Vec<String> = rest.cloned().collect();
            let manifest = manifest.unwrap_or_else(|| PathBuf::from(MANIFEST));
            match (command.as_str(), words.is_empty()) {
                ("install" | "test", false) => Err(unknown(&words.join(" "))),
                ("install" | "test", true) if environments.is_empty() => Err(format!("`{command}` needs at least one `--env NAME`")),
                ("install", true) => Ok(Action::Install { environments, manifest }),
                ("test", true) => Ok(Action::Test { environments, manifest }),
                (_, true) => Err("`run` needs a command".into()),
                (_, false) => match <[String; 1]>::try_from(environments) {
                    Ok([environment]) => Ok(Action::Run { environment, command: words, manifest }),
                    Err(_) => Err("`run` needs exactly one `--env NAME`".into()),
                },
            }
        }
        "check" => match rest {
            [] => Ok(Action::Check { json: false }),
            [flag] if flag == "--json" => Ok(Action::Check { json: true }),
            _ => Err(unknown(&rest.join(" "))),
        },
        "explain" => match rest {
            [package] if !package.starts_with('-') => Ok(Action::Explain {
                package: package.clone(),
            }),
            _ => Err("`explain` needs exactly one package".into()),
        },
        other => Err(unknown(other)),
    }
}

fn main() -> ExitCode {
    progress::begin();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match parse(&arguments) {
        Ok(Action::Version) => {
            println!("retread {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(Action::Help) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(Action::Lock {
            environments,
            upgrade,
            json,
            manifest,
        }) => lock(&environments, &upgrade, json, &manifest),
        Ok(Action::Install { environments, manifest }) => {
            let install = || {
                let (workspace, store) = open(&manifest)?;
                environments.iter().try_for_each(|name| -> Result<()> {
                    install::install(&workspace, &store, name)?;
                    install::tell_warnings(&workspace, name)?;
                    tested::tell(&workspace, name);
                    Ok(())
                })
            };
            match install() {
                Ok(()) => ExitCode::SUCCESS,
                Err(problem) => finish(false, &[], &[], &[problem], &[]),
            }
        }
        Ok(Action::Test { environments, manifest }) => {
            let test = || {
                let (workspace, store) = open(&manifest)?;
                let mut works = true;
                for name in &environments {
                    works &= test(&manifest, &workspace, &store, name)?;
                }
                Ok(works)
            };
            match test() {
                Ok(true) => ExitCode::SUCCESS,
                Ok(false) => ExitCode::FAILURE,
                Err(problem) => finish(false, &[], &[], &[problem], &[]),
            }
        }
        Ok(Action::Run { environment, command, manifest }) => {
            let problem = match open(&manifest) {
                Ok((workspace, store)) => install::run(&workspace, &store, &environment, &command),
                Err(problem) => problem,
            };
            finish(false, &[], &[], &[problem], &[])
        }
        Ok(Action::Check { json }) => check(json),
        Ok(Action::Explain { package }) => explain(&PackageName::new(&package)),
        Err(message) => usage(&message),
    }
}

/// Tests one environment. When packages miss C libraries that conda has, those are added, and it is locked and tested again.
fn test(manifest: &Path, workspace: &Workspace, store: &Store, name: &str) -> Result<bool> {
    let mut works = install::test(workspace, store, name)?;
    let Some(environment) = workspace.environments.iter().find(|e| e.name == name) else { return Ok(works) };
    for _ in 0..MAX_LIBRARY_ROUNDS {
        let before = libraries::read(workspace)?;
        let found = libraries::find(store, environment, &before, &install::test_result(workspace, name))?;
        if found.is_empty() {
            break;
        }
        let mut all: Vec<_> = before.iter().cloned().chain(found).collect();
        all.sort();
        libraries::write(workspace, &all)?;
        let has_lock = |e: &&Environment| matches!(lockfile::read(workspace, e), Ok(Some(_)));
        let locked: Vec<String> = workspace.environments.iter().filter(has_lock).map(|e| e.name.clone()).collect();
        // It prints what goes wrong.
        let _ = lock(&locked, &Upgrade::Nothing, false, manifest);
        if !matches!(lockfile::state(workspace, environment, store)?, LockState::Valid(_)) {
            libraries::write(workspace, &before)?;
            println!("  library: `{name}` has no solution with that, so {} is as before", libraries::FILE);
            break;
        }
        println!("  `{name}` is tested again");
        works = install::test(workspace, store, name)?;
    }
    Ok(works)
}

fn usage(message: &str) -> ExitCode {
    eprintln!("retread: {message}\n{USAGE}");
    ExitCode::from(USAGE_ERROR)
}

fn open(manifest: &Path) -> Result<(Workspace, Store)> {
    let workspace = intent::load(manifest)?;
    let store = Store::open(&workspace.root)?;
    Ok((workspace, store))
}

fn entry(name: &str, seconds: f64, outcome: Outcome) -> EnvironmentReport {
    EnvironmentReport {
        environment: name.into(),
        seconds,
        outcome,
    }
}

/// Prints the report and turns it into the exit code. `problems` belong to no environment.
fn finish(
    json: bool,
    storage: &[String],
    reports: &[EnvironmentReport],
    problems: &[Box<Problem>],
    not_generated: &[String],
) -> ExitCode {
    let issues = issues::collect(reports, problems);
    let text = if json {
        report::json(storage, reports, &issues, not_generated)
    } else {
        report::text(storage, reports, &issues, not_generated)
    };
    print!("{text}");
    let any_failed = reports
        .iter()
        .any(|r| matches!(r.outcome, Outcome::Failed { .. }));
    if any_failed || !problems.is_empty() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn lock(names: &[String], upgrade: &Upgrade, json: bool, manifest: &Path) -> ExitCode {
    let (workspace, store) = match open(manifest) {
        Ok(opened) => opened,
        Err(problem) => return finish(json, &[], &[], &[problem], &[]),
    };
    if let Some(name) = names
        .iter()
        .find(|name| !workspace.environments.iter().any(|e| &e.name == *name))
    {
        return usage(&format!("there is no environment `{name}`"));
    }
    let selected: Vec<&Environment> = workspace
        .environments
        .iter()
        .filter(|e| names.is_empty() || names.contains(&e.name))
        .collect();
    let libraries = match libraries::read(&workspace) {
        Ok(libraries) => libraries,
        Err(problem) => return finish(json, &[], &[], &[problem], &[]),
    };

    // The committed lock comes first: a valid one needs no network and no uv.
    let mut reports: Vec<Option<EnvironmentReport>> = Vec::with_capacity(selected.len());
    // Environments that can start from each other. The first one of a group is solved before the others.
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut state_seconds = vec![0.0; selected.len()];
    // The versions of the last lock that uv starts from. None without a lock.
    let mut held: Vec<Option<Vec<LockedPackage>>> = vec![None; selected.len()];
    let mut concerned = *upgrade == Upgrade::Nothing;
    let comparing = progress::step("compares the locks with pixi.retread.toml and the code");
    for (index, environment) in selected.iter().enumerate() {
        let started = Instant::now();
        let state = lockfile::state(&workspace, environment, &store);
        state_seconds[index] = started.elapsed().as_secs_f64();
        if let Ok(LockState::Valid(lock) | LockState::Stale(lock)) = &state {
            concerned |= upgrade.concerns(lock);
            let kept = lock.resolution.packages.iter().filter(|p| !upgrade.covers(&p.name));
            held[index] = Some(kept.cloned().collect());
        } else if let (Ok(LockState::Missing), Some(mut versions)) = (&state, lockfile::older_versions(&workspace, environment)) {
            progress::say(&format!("{}: an older retread wrote its lock, so it is solved again from the versions in it", environment.name));
            let all = versions.len();
            versions.retain(|package| !upgrade.covers(&package.name));
            concerned |= versions.len() < all;
            held[index] = Some(versions);
        }
        reports.push(match state {
            Ok(LockState::Valid(lock)) if !upgrade.concerns(&lock) => Some(entry(
                &environment.name,
                state_seconds[index],
                Outcome::Unchanged { lock },
            )),
            Ok(LockState::Missing | LockState::Stale(_) | LockState::Valid(_)) => {
                groups.entry(kind(environment)).or_default().push(index);
                None
            }
            Err(problem) => Some(entry(&environment.name, state_seconds[index], Outcome::Failed { problem })),
        });
    }
    drop(comparing);
    if let (Upgrade::Packages(list), false) = (upgrade, concerned) {
        let list: Vec<&str> = list.iter().map(PackageName::as_str).collect();
        return usage(&format!("no lock of the chosen environments has {}", list.join(", ")));
    }

    // An environment without a lock starts from another one of its kind: the first in pixi.retread.toml that has a committed lock,
    // else the first of its group, which is solved now. So the end of a solve never decides who starts from whom.
    let committed_locks: Vec<(String, EnvironmentLock)> = if held.contains(&None) {
        let read = |e: &Environment| Some((kind(e), lockfile::read(&workspace, e).ok()??));
        workspace.environments.iter().filter_map(read).collect()
    } else {
        Vec::new()
    };
    let leader_of: BTreeMap<usize, usize> =
        groups.values().flat_map(|group| group.iter().map(|&member| (member, group[0]))).collect();
    let results: Vec<OnceLock<Vec<LockedPackage>>> = selected.iter().map(|_| OnceLock::new()).collect();
    let start = |index: usize| -> Vec<LockedPackage> {
        if *upgrade == Upgrade::Everything {
            return Vec::new();
        }
        if let Some(own) = &held[index] {
            return own.clone();
        }
        let same = kind(selected[index]);
        if let Some((_, lock)) = committed_locks.iter().find(|(kind, _)| *kind == same) {
            return lock.resolution.packages.iter().filter(|p| !upgrade.covers(&p.name)).cloned().collect();
        }
        results[leader_of[&index]].get().cloned().unwrap_or_default()
    };

    let pending: Vec<usize> = groups.values().flatten().copied().collect();
    if !pending.is_empty() {
        let names: Vec<&str> = pending.iter().map(|index| selected[*index].name.as_str()).collect();
        progress::say(&format!("to solve: {}; {} unchanged", names.join(", "), reports.iter().flatten().filter(|r| matches!(r.outcome, Outcome::Unchanged { .. })).count()));
    }
    // First what conda brings, then uv around it: that is the order in which pixi selects.
    let uv: OnceLock<Result<Tool>> = OnceLock::new();
    let workers = store.workers();
    let mut open: BTreeMap<usize, Open> = BTreeMap::new();
    let mut fail = |index: usize, seconds: f64, problem: Box<Problem>| {
        reports[index] = Some(entry(&selected[index].name, state_seconds[index] + seconds, Outcome::Failed { problem }));
    };
    for (index, (seconds, prepared)) in alone(&pending, workers, |index| {
        let _step = progress::step(format!("{}: finds what its code needs", selected[index].name));
        prepare(&workspace, selected[index], &store, &uv)
    }) {
        match prepared {
            Ok(lock) => {
                open.insert(index, Open { lock, given: Vec::new(), seconds });
            }
            Err(problem) => fail(index, seconds, problem),
        }
    }
    if !pending.is_empty() {
        progress::say("sources downloaded and read");
    }
    let saved = AtomicUsize::new(0);
    let mut to_solve: BTreeSet<usize> = open.keys().copied().collect();
    let mut rounds = 0;
    let mut added: Vec<String> = Vec::new();
    while !to_solve.is_empty() {
        rounds += 1;
        let chosen: Vec<String> = open.keys().map(|index| selected[*index].name.clone()).collect();
        let command = pixi_command(if names.is_empty() { names } else { &chosen }, upgrade);
        let asked = if rounds > MAX_CONDA_ROUNDS {
            Err(pixi_problem(Code::NoSolution, "conda and PyPI do not settle on versions that fit both", std::mem::take(&mut added), "state versions of the packages that both have in pixi.retread.toml"))
        } else {
            take_from_conda(&workspace, &store, &selected, &mut open, &uv, &command)
        };
        if let Err(problem) = asked {
            // Nothing can be solved without what conda brings.
            for (index, one) in std::mem::take(&mut open) {
                fail(index, one.seconds, problem.clone());
            }
            break;
        }
        progress::say(&format!("conda packages chosen, round {rounds}"));
        let order: Vec<Vec<usize>> = groups.values().map(|group| group.iter().copied().filter(|index| to_solve.contains(index)).collect()).collect();
        let solved = leaders_first(order, workers, |index| {
            let started = Instant::now();
            let one = &open[&index];
            let before = &one.lock.resolution;
            // A second solve starts from the first one.
            let mut from = if rounds == 1 { start(index) } else { before.packages.clone() };
            // The versions of an exported environment.yml come after those of its own lock, and before those of another environment.
            let preferred = &one.lock.additions.preferred;
            if rounds == 1 && held[index].is_none() {
                from.retain(|package| !preferred.iter().any(|p| p.name == package.name));
            }
            let missing: Vec<LockedPackage> = preferred.iter().filter(|p| !from.iter().any(|package| package.name == p.name)).cloned().collect();
            from.extend(missing);
            let resolution = uv
                .get_or_init(tools::uv)
                .clone()
                .and_then(|uv| resolve::resolve(&workspace, selected[index], &one.lock.additions, &from, &one.given, &uv, &store))
                .map(|mut resolution| {
                    results[index].get_or_init(|| resolution.packages.clone());
                    resolution.conda_constraints = before.conda_constraints.clone();
                    resolution.solves += before.solves;
                    resolution
                });
            // Saved as soon as it is done, so that a run that is stopped has not solved it for nothing. If it cannot be written,
            // the end of the run says so.
            if let Ok(resolution) = &resolution
                && resolution.conda.is_empty()
                && facts::companions(selected[index], &one.lock.additions, &resolution.packages, &libraries) == Additions::default()
            {
                let mut lock = one.lock.clone();
                lock.resolution = one.with_earlier(resolution.clone());
                if save(&workspace, selected[index], &mut lock, &one.given).is_ok() {
                    let number = saved.fetch_add(1, Ordering::Relaxed) + 1;
                    let warnings = issues::count(&lock.decisions()).map(|warnings| format!(", {warnings}")).unwrap_or_default();
                    progress::say(&format!("{} is saved, {number} of {}: {} packages{warnings}", selected[index].name, pending.len(), lock.resolution.packages.len()));
                }
            }
            (started.elapsed().as_secs_f64(), resolution)
        });
        progress::say(&format!("PyPI packages solved, round {rounds}"));
        to_solve.clear();
        for (index, (seconds, resolution)) in solved {
            let Some(one) = open.get_mut(&index) else { continue };
            one.seconds += seconds;
            match resolution {
                Ok(resolution) => {
                    // uv could not build these, so conda has to bring them, and with them their own dependencies.
                    let mut new: Vec<String> = resolution.conda.iter().map(|r| format!("{} {} from conda", r.name, r.spec)).collect();
                    if !resolution.conda.is_empty() {
                        to_solve.insert(index);
                    }
                    let resolution = one.with_earlier(resolution);
                    let companions = facts::companions(selected[index], &one.lock.additions, &resolution.packages, &libraries);
                    if companions != Additions::default() {
                        to_solve.insert(index);
                    }
                    new.extend(companions.pypi.iter().map(|r| format!("{} {}", r.name, r.specifier)));
                    new.extend(companions.conda.iter().map(|r| format!("{} {} from conda", r.name, r.spec)));
                    if !new.is_empty() {
                        let new = format!("{} is solved again after round {rounds}, with {}", selected[index].name, new.join(", "));
                        progress::say(&new);
                        added.push(new);
                    }
                    one.lock.additions.pypi.extend(companions.pypi);
                    one.lock.additions.conda.extend(companions.conda);
                    one.lock.additions.decisions.extend(companions.decisions);
                    one.lock.resolution = resolution;
                }
                Err(problem) => {
                    fail(index, one.seconds, problem);
                    open.remove(&index);
                }
            }
        }
    }
    let mut problems = Vec::new();
    for (index, mut one) in open {
        let Open { lock, given, seconds } = &mut one;
        match save(&workspace, selected[index], lock, given) {
            Ok(()) => reports[index] = Some(entry(&selected[index].name, state_seconds[index] + *seconds, Outcome::Resolved { lock: one.lock })),
            Err(problem) => problems.push(problem),
        }
    }
    let reports: Vec<EnvironmentReport> = reports.into_iter().flatten().collect();

    let not_generated: Vec<String> = reports
        .iter()
        .filter(|r| matches!(r.outcome, Outcome::Failed { .. }))
        .map(|r| r.environment.clone())
        .collect();
    if not_generated.is_empty() && problems.is_empty() {
        let changed = reports
            .iter()
            .any(|r| matches!(r.outcome, Outcome::Resolved { .. }));
        let everything = pixi_command(&[], upgrade);
        let newer = (*upgrade == Upgrade::Everything && names.is_empty()).then_some(everything.as_slice());
        let (generated, glibc) = std::thread::scope(|scope| {
            let glibc = scope.spawn(|| install::lock_glibc(&workspace, &store, newer));
            let generated = generate(&workspace, &store, &reports, changed, &pixi_command(names, upgrade));
            (generated, glibc.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
        });
        problems.extend(generated.err());
        problems.extend(glibc.err());
        if changed {
            progress::say("pixi.lock written and accepted by pixi");
        }
    }
    problems.extend(write_records(&workspace, &store, &reports, &problems).err());
    finish(json, &store.describe(), &reports, &problems, &not_generated)
}

/// What two environments must share for the versions of one to be a start for the other: Python, platforms and indexes.
fn kind(environment: &Environment) -> String {
    let python: Vec<&str> =
        environment.conda.iter().filter(|r| r.name == "python").map(|r| r.spec.as_str()).collect();
    let indexes: BTreeSet<&String> = environment.extra_indexes.iter().collect();
    format!("{python:?} {:?} {indexes:?}", environment.platforms)
}

/// The pixi command that gives up the same versions of `.retread/pixi.lock` as `--upgrade` does of the locks.
fn pixi_command(names: &[String], upgrade: &Upgrade) -> Vec<String> {
    let mut command: Vec<String> = Vec::new();
    match upgrade {
        Upgrade::Nothing => return vec!["lock".into()],
        Upgrade::Packages(list) => command.extend(list.iter().map(ToString::to_string)),
        Upgrade::Everything => {}
    }
    command.splice(0..0, ["update".to_string(), "--no-install".to_string()]);
    command.extend(names.iter().flat_map(|name| ["--environment".to_string(), name.clone()]));
    command
}

/// What the committed lock of an environment is worth, without solving anything.
fn committed(workspace: &Workspace, environment: &Environment, store: &Store) -> EnvironmentReport {
    let started = Instant::now();
    let unusable = |code: Code, what: &str| {
        let fix = "run `retread lock` and commit .retread/".to_string();
        Outcome::Failed { problem: Problem::new(code, what.to_string(), Vec::new(), None, fix) }
    };
    let outcome = match lockfile::state(workspace, environment, store) {
        Ok(LockState::Valid(lock)) => Outcome::Unchanged { lock },
        Ok(LockState::Missing) => unusable(Code::LockMissing, "there is no lock, or an older retread wrote it"),
        Ok(LockState::Stale(_)) => unusable(Code::LockOutOfDate, "the lock is out of date"),
        Err(problem) => Outcome::Failed { problem },
    };
    entry(&environment.name, started.elapsed().as_secs_f64(), outcome)
}

/// Writes `.retread/issues.json` and `.retread/log/` for the whole workspace. Environments that --env left out count with their committed lock.
fn write_records(
    workspace: &Workspace,
    store: &Store,
    reports: &[EnvironmentReport],
    problems: &[Box<Problem>],
) -> Result<()> {
    let all: Vec<EnvironmentReport> = workspace
        .environments
        .iter()
        .map(|environment| {
            let known = reports.iter().find(|r| r.environment == environment.name);
            known.cloned().unwrap_or_else(|| committed(workspace, environment, store))
        })
        .collect();
    let folder = workspace.root.join(".retread");
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(folder.join(report::LOG))?;
        std::fs::write(folder.join(issues::FILE), issues::json(&issues::collect(&all, problems)))?;
        for (environment, report) in workspace.environments.iter().zip(&all) {
            let file = folder.join(report::LOG).join(format!("{}.txt", environment.name));
            std::fs::write(file, report::log(environment, report))?;
        }
        Ok(())
    };
    write().map_err(|e| {
            Problem::new(
                Code::FileAccess,
                format!("cannot write `.retread/{}` or `.retread/{}/`", issues::FILE, report::LOG),
                vec![e.to_string()],
                None,
                "make the folder writable".into(),
            )
        })
}

/// An environment that is being locked.
struct Open {
    lock: EnvironmentLock,
    /// The PyPI packages that conda brings.
    given: Vec<Given>,
    seconds: f64,
}

impl Open {
    /// A new resolution with what earlier rounds took from conda and the limits they learned, which it starts from.
    fn with_earlier(&self, mut resolution: Resolution) -> Resolution {
        let before = &self.lock.resolution;
        resolution.conda.extend(before.conda.iter().cloned());
        let earlier = before.decisions.iter().filter(|d| matches!(d, Decision::TakenFromConda { .. } | Decision::KnownFact { .. }));
        resolution.decisions.extend(earlier.cloned());
        resolution
    }
}

/// Writes a finished lock. A lock on disk counts as valid, so this is only for one that needs no further solve.
fn save(workspace: &Workspace, environment: &Environment, lock: &mut EnvironmentLock, given: &[Given]) -> Result<()> {
    detect::settle_missing(environment, &mut lock.additions, &lock.resolution, given)?;
    lockfile::write(workspace, lock)
}

/// `work` on each of `jobs`, with its seconds.
fn alone<T: Send>(jobs: &[usize], workers: usize, work: impl Fn(usize) -> T + Sync) -> Vec<(usize, (f64, T))> {
    leaders_first(jobs.iter().map(|&job| vec![job]).collect(), workers, |job| {
        let started = Instant::now();
        let result = work(job);
        (started.elapsed().as_secs_f64(), result)
    })
}

/// Everything before the solve: detect, facts, merge.
fn prepare(workspace: &Workspace, environment: &Environment, store: &Store, uv: &OnceLock<Result<Tool>>) -> Result<EnvironmentLock> {
    let uv = uv.get_or_init(tools::uv).clone()?;
    let files = resolve::files_of_index(&uv, store);
    let mut found = detect::detect(workspace, environment, store, &uv, &[])?;
    resolve::settle_markers(environment, &mut found)?;
    let sources = facts::from_source(environment, &found, &files)?;
    if !sources.is_empty() {
        // Their own dependencies count too, so everything is read again with them.
        let choose = |wanted: &Requirement| match &wanted.source {
            Source::Git { url, .. } => detect::Release::choose(wanted, &store.tags(url)?),
            _ => unreachable!("facts give the repository"),
        };
        let releases = sources.iter().map(choose).collect::<Result<Vec<_>>>()?;
        found = detect::detect(workspace, environment, store, &uv, &releases)?;
        resolve::settle_markers(environment, &mut found)?;
    }
    let known = facts::apply(environment, &found, &files)?;
    Ok(EnvironmentLock {
        schema: lockfile::SCHEMA,
        environment: environment.name.clone(),
        input_key: lockfile::input_key(workspace, environment, store)?,
        uv_version: uv.version.clone(),
        additions: merge(found, known)?,
        resolution: Resolution::default(),
    })
}

/// Adds the facts to what detection found. One requirement per name, except that a version from a fact stays apart from a
/// detected one: the detected limit can lose against other packages, the fact cannot. Facts state a version or an index. An
/// index applies to a detected entry without a source; two different sources are an error.
fn merge(mut found: Additions, known: Additions) -> Result<Additions> {
    let plain = Source::Registry { index: None };
    for fact in known.pypi {
        let Some(old) = found.pypi.iter_mut().find(|r| r.name == fact.name) else {
            found.pypi.push(fact);
            continue;
        };
        if old.source == plain && fact.source == plain {
            let marker = old.marker.clone();
            found.pypi.push(Requirement { marker, ..fact });
            continue;
        }
        if old.source != fact.source && old.source != plain && fact.source != plain {
            return Err(Problem::new(
                Code::EntriesContradict,
                format!("`{}` has two different sources", fact.name),
                vec![format!("detection found one at {} and a known fact gives another", old.at.file)],
                Some(old.at.clone()),
                format!("state the source of `{}` in pixi.retread.toml", fact.name),
            )
            .about(&fact.name));
        }
        if old.source == plain {
            old.source = fact.source;
        }
        // A repository or a file decides the version itself.
        if matches!(old.source, Source::Registry { .. }) && old.specifier != fact.specifier {
            let both = [old.specifier.as_str(), fact.specifier.as_str()];
            old.specifier = both.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(",");
        }
    }
    found.conda.extend(known.conda);
    found.activation.extend(known.activation);
    found.decisions.extend(known.decisions);
    Ok(found)
}

/// Asks pixi which conda packages it selects for the open environments, and notes what they bring. When one breaks a limit of
/// pixi.retread.toml, pixi is told the limit and asked again.
fn take_from_conda(
    workspace: &Workspace,
    store: &Store,
    selected: &[&Environment],
    open: &mut BTreeMap<usize, Open>,
    uv: &OnceLock<Result<Tool>>,
    command: &[String],
) -> Result<()> {
    let uv = uv.get_or_init(tools::uv).clone()?;
    let mut prefer = true;
    for _ in 0..=MAX_CONDA_ROUNDS {
        let asked = ask_conda(workspace, store, &open.values().map(|one| &one.lock).collect::<Vec<_>>(), command);
        let wished = prefer && open.values().any(|one| !one.lock.additions.preferred.is_empty() && !one.lock.resolution.conda_constraints.is_empty());
        let by_conda = match asked {
            Err(_) if wished => {
                progress::say("conda cannot bring all versions of the exported environment.yml, so it chooses itself");
                prefer = false;
                open.values_mut().for_each(|one| one.lock.resolution.conda_constraints.clear());
                continue;
            }
            asked => asked?,
        };
        let indexes: Vec<usize> = open.keys().copied().collect();
        let answers = alone(&indexes, store.workers(), |index| -> Result<(Vec<Given>, resolve::CondaConstraints)> {
            let environment = selected[index];
            let packages = by_conda.get(&environment.name).map_or(&[] as &[conda::Package], Vec::as_slice);
            let given = resolve::given_by_conda(environment, packages, &uv, store)?;
            let mut additions = open[&index].lock.additions.clone();
            if !prefer {
                additions.preferred.clear();
            }
            let constraints = resolve::conda_constraints(workspace, environment, &additions, &given, &uv, store)?;
            Ok((given, constraints))
        });
        let mut broken = false;
        for (index, (seconds, answer)) in answers {
            let (given, constraints) = answer?;
            let Some(one) = open.get_mut(&index) else { continue };
            broken |= constraints.broken;
            one.given = given;
            one.lock.resolution.conda_constraints = constraints.all;
            one.seconds += seconds;
        }
        if !broken {
            return Ok(());
        }
    }
    Err(pixi_problem(
        Code::NoSolution,
        "conda keeps selecting packages that break limits of pixi.retread.toml",
        Vec::new(),
        "loosen the limits of the packages that conda brings, or state them under [dependencies]",
    ))
}

/// The conda packages that pixi selects for each environment, without looking at PyPI.
fn ask_conda(workspace: &Workspace, store: &Store, locks: &[&EnvironmentLock], command: &[String]) -> Result<BTreeMap<String, Vec<conda::Package>>> {
    let io = |what: &str, e: std::io::Error| {
        Problem::new(Code::FileAccess, format!("cannot {what} in the workspace"), vec![e.to_string()], None, "make the folder writable".into())
    };
    // As deep as .retread, because the manifest has relative paths.
    let folder = tempfile::Builder::new().prefix(".retread-conda-").tempdir_in(&workspace.root).map_err(|e| io("create a folder", e))?;
    let manifest = emit::write_conda_part(workspace, &all_locks(workspace, store, locks)?, folder.path())?;
    let lock_file = workspace.root.join(".retread").join("pixi.lock");
    if lock_file.is_file() {
        let text = std::fs::read_to_string(&lock_file).map_err(|e| io("read pixi.lock", e))?;
        std::fs::write(folder.path().join("pixi.lock"), conda::without_pypi(&text)).map_err(|e| io("write a copy of pixi.lock", e))?;
    }
    run_pixi(workspace, store, &manifest, command, "pixi chooses the conda packages")?;
    let text = std::fs::read_to_string(folder.path().join("pixi.lock")).map_err(|e| io("read what pixi wrote", e))?;
    Ok(conda::locked(&text))
}

/// `known` and the valid locks of all other environments, such as those that --env left out.
fn all_locks(workspace: &Workspace, store: &Store, known: &[&EnvironmentLock]) -> Result<Vec<EnvironmentLock>> {
    let mut locks = Vec::new();
    for environment in &workspace.environments {
        locks.extend(match known.iter().find(|lock| lock.environment == environment.name) {
            Some(lock) => Some((*lock).clone()),
            None => match lockfile::state(workspace, environment, store)? {
                LockState::Valid(lock) => Some(lock),
                LockState::Missing | LockState::Stale(_) => None,
            },
        });
    }
    Ok(locks)
}

fn pixi_problem(code: Code, what: &str, why: Vec<String>, fix: &str) -> Box<Problem> {
    let at = Location { file: ".retread/pixi.toml".into(), line: None };
    Problem::new(code, what.into(), why, Some(at), fix.into())
}

/// Runs `pixi lock` or `pixi update` on a generated manifest.
/// What pixi has to log so that `pixi_builds` finds it.
const PIXI_BUILDS: &str = "pixi_core::lock_file::resolve=debug,uv_distribution::source=debug";

/// The packages that pixi built only to learn their dependencies, and the environments that it installed for that. Both are
/// slow and take gigabytes, and pixi itself does not mention them.
fn pixi_builds(log: &str) -> BTreeSet<String> {
    let after = |line: &str, mark: &str| Some(line.split_once(mark)?.1.trim().trim_matches('\'').to_string());
    log.lines()
        .filter_map(|line| {
            let installed = || Some(format!("pixi installed {} to build", after(line, "instantiation of conda prefix for ")?));
            after(line, "Preparing metadata for: ").map(|name| format!("pixi built {name}")).or_else(installed)
        })
        .collect()
}

/// `what` says to the user what it is for.
fn run_pixi(workspace: &Workspace, store: &Store, manifest: &Path, command: &[String], what: &str) -> Result<()> {
    // `pixi update` refuses to start without a lock, and then there is nothing to give up either.
    let first = ["lock".to_string()];
    let command: &[String] = if manifest.with_file_name("pixi.lock").is_file() { command } else { &first };
    let pixi = tools::pixi()?;
    let step = progress::step(what);
    let mut run = Command::new(&pixi.path);
    run.args(command)
        .arg("--manifest-path")
        .arg(manifest)
        .env_clear()
        .envs(store.child_environment())
        .envs(store.pixi_cache())
        .envs(declared_system(workspace))
        .env("RUST_LOG", PIXI_BUILDS);
    let (status, printed) = progress::output(&mut run, &step, &mut progress::last_line)
        .map_err(|e| pixi_problem(Code::ToolMissing, "pixi could not be run", vec![e.to_string()], "check the pixi installation"))?;
    for line in pixi_builds(&printed) {
        progress::say(&line);
    }
    if status.success() {
        return Ok(());
    }
    // It said nothing wrong with the manifest.
    if let Some(signal) = status.signal() {
        let memory = if signal == 9 { ", which is what happens when the memory runs out" } else { "" };
        return Err(pixi_problem(
            Code::PixiRefused,
            "pixi was stopped before it was done",
            vec![format!("by signal {signal}{memory}")],
            "run again with more memory, or lock fewer environments at once with --env",
        ));
    }
    Err(pixi_problem(
        Code::PixiRefused,
        "pixi cannot lock the generated manifest",
        Vec::new(),
        "change the entry pixi names in pixi.retread.toml; if retread added it, report a retread bug",
    )
    .printed(pixi_error(&printed)))
}

/// Writes `.retread/pixi.toml` and lets pixi lock it with `command`, unless nothing changed since pixi last accepted it.
fn generate(
    workspace: &Workspace,
    store: &Store,
    reports: &[EnvironmentReport],
    changed: bool,
    command: &[String],
) -> Result<()> {
    let known: Vec<&EnvironmentLock> = reports
        .iter()
        .filter_map(|r| match &r.outcome {
            Outcome::Unchanged { lock } | Outcome::Resolved { lock } => Some(lock),
            Outcome::Failed { .. } => None,
        })
        .collect();
    let locks = all_locks(workspace, store, &known)?;
    let without = workspace.environments.iter().map(|e| e.name.as_str()).filter(|name| locks.iter().all(|lock| lock.environment != *name));
    let without: Vec<&str> = without.collect();
    if !without.is_empty() {
        progress::say(&format!("not in .retread/pixi.toml, because they have no valid lock: {}; `retread lock` makes one", without.join(", ")));
    }
    let manifest = emit::write(workspace, &locks)?;
    let lock_file = manifest.with_file_name("pixi.lock");
    // Committed beside the lock, so that a new machine with valid locks needs no network.
    let accepted = manifest.with_file_name("pixi.accepted");
    let digest = || -> Option<String> {
        let mut digest = String::new();
        for path in [&manifest, &lock_file] {
            digest.push_str(&format!("{:x}\n", Sha256::digest(std::fs::read(path).ok()?)));
        }
        Some(digest)
    };
    if !changed && digest().is_some_and(|d| std::fs::read_to_string(&accepted).ok() == Some(d)) {
        return Ok(());
    }
    run_pixi(workspace, store, &manifest, command, "pixi writes .retread/pixi.lock")?;
    let digest = digest().ok_or_else(|| {
        pixi_problem(Code::PixiRefused, "pixi wrote no lock file", Vec::new(), "check .retread/pixi.toml")
    })?;
    std::fs::write(&accepted, digest).map_err(|e| {
        pixi_problem(
            Code::FileAccess,
            "cannot write .retread/pixi.accepted",
            vec![e.to_string()],
            "check the permissions and free space of the workspace",
        )
    })
}

fn version_parts(text: &str) -> Vec<u64> {
    text.split('.').map(|part| part.parse().unwrap_or(0)).collect()
}

/// The system that the platforms declare, for pixi's own check of the machine: a lock must not depend on where it is made,
/// and a node without a GPU or with an older glibc has to lock for the others. The highest value counts, because a
/// platform accepts every system at or above what it declares.
fn declared_system(workspace: &Workspace) -> BTreeMap<&'static str, String> {
    const OVERRIDES: [(&str, &str); 2] = [("glibc", "CONDA_OVERRIDE_GLIBC"), ("cuda", "CONDA_OVERRIDE_CUDA")];
    let platforms = || workspace.environments.iter().flat_map(|e| &e.platforms);
    OVERRIDES
        .into_iter()
        .filter_map(|(package, variable)| {
            let declared = platforms().filter_map(|p| p.virtual_packages.get(package));
            Some((variable, declared.max_by_key(|text| version_parts(text))?.clone()))
        })
        .collect()
}

/// Pixi's error without the warnings it prints first. All of it if there is no such line.
fn pixi_error(text: &str) -> Vec<String> {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.iter().position(|l| l.trim_start().starts_with("Error:")).unwrap_or(0);
    lines[start..].iter().map(ToString::to_string).collect()
}

/// Runs the first job of each group before the rest of its group, on at most `workers` threads.
fn leaders_first<T: Send>(
    groups: Vec<Vec<usize>>,
    workers: usize,
    work: impl Fn(usize) -> T + Sync,
) -> Vec<(usize, T)> {
    struct Queue {
        /// A job and the jobs that become ready when it ends.
        ready: VecDeque<(usize, Vec<usize>)>,
        running: usize,
    }
    /// Releases the followers when the job ends, also by a panic, so that no worker waits forever.
    struct Running<'a> {
        queue: &'a Mutex<Queue>,
        wake: &'a Condvar,
        followers: Vec<usize>,
    }
    impl Drop for Running<'_> {
        fn drop(&mut self) {
            let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            queue.running -= 1;
            queue
                .ready
                .extend(self.followers.drain(..).map(|job| (job, Vec::new())));
            self.wake.notify_all();
        }
    }

    let jobs: usize = groups.iter().map(Vec::len).sum();
    let ready = groups
        .into_iter()
        .filter_map(|group| {
            let (&leader, followers) = group.split_first()?;
            Some((leader, followers.to_vec()))
        })
        .collect();
    let queue = Mutex::new(Queue { ready, running: 0 });
    let wake = Condvar::new();
    let done = Mutex::new(Vec::with_capacity(jobs));
    std::thread::scope(|scope| {
        for _ in 0..workers.clamp(1, jobs.max(1)) {
            scope.spawn(|| {
                loop {
                    let (job, running) = {
                        let mut state = queue.lock().unwrap_or_else(PoisonError::into_inner);
                        loop {
                            if let Some((job, followers)) = state.ready.pop_front() {
                                state.running += 1;
                                let running = Running {
                                    queue: &queue,
                                    wake: &wake,
                                    followers,
                                };
                                break (job, running);
                            }
                            if state.running == 0 {
                                return;
                            }
                            state = wake.wait(state).unwrap_or_else(PoisonError::into_inner);
                        }
                    };
                    let result = work(job);
                    done.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push((job, result));
                    drop(running);
                }
            });
        }
    });
    done.into_inner().unwrap_or_else(PoisonError::into_inner)
}

/// Never uses the network: only reads the committed locks.
fn check(json: bool) -> ExitCode {
    let (workspace, store) = match open(Path::new(MANIFEST)) {
        Ok(opened) => opened,
        Err(problem) => return finish(json, &[], &[], &[problem], &[]),
    };
    let reports: Vec<EnvironmentReport> =
        workspace.environments.iter().map(|environment| committed(&workspace, environment, &store)).collect();
    finish(json, &store.describe(), &reports, &[], &[])
}

fn explain(package: &PackageName) -> ExitCode {
    let read = || -> Result<(Workspace, Vec<EnvironmentLock>)> {
        let workspace = intent::load(Path::new(MANIFEST))?;
        let mut locks = Vec::new();
        for environment in &workspace.environments {
            locks.extend(lockfile::read(&workspace, environment)?);
        }
        Ok((workspace, locks))
    };
    match read() {
        Ok((workspace, locks)) => {
            let text = report::explain(&workspace, &locks, package);
            if text.is_empty() {
                println!("{package} is in no committed lock");
                return ExitCode::FAILURE;
            }
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(problem) => finish(false, &[], &[], &[problem], &[]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn what_pixi_builds_is_told() {
        let log = "DEBUG uv_distribution::source: Preparing metadata for: flatdict==4.0.0\n\
                   DEBUG pixi_core::lock_file::resolve::build_dispatch: PyPI solve requires instantiation of conda prefix for 'gpu'\n\
                   DEBUG uv_distribution::source: Using cached metadata for: gym==0.26.2\n";
        let told: Vec<String> = pixi_builds(log).into_iter().collect();
        assert_eq!(told, ["pixi built flatdict==4.0.0", "pixi installed gpu to build"]);
    }

    #[test]
    fn unknown_and_incomplete_arguments_are_refused() {
        for text in ["", "lock --env", "lock --env --json", "lock --fast", "lock --upgrade --upgrade numpy", "check --env a", "explain", "install", "install --env a b",
            "run --env a", "run python", "run --env a --env b python"] {
            assert!(parse(&arguments(text)).is_err(), "{text}");
        }
        assert_eq!(
            parse(&arguments("lock --env a --env b")),
            Ok(Action::Lock {
                environments: arguments("a b"),
                upgrade: Upgrade::Nothing,
                json: false,
                manifest: MANIFEST.into(),
            })
        );
        assert_eq!(
            parse(&arguments("run --env a python -c --env")),
            Ok(Action::Run { environment: "a".into(), command: arguments("python -c --env"), manifest: MANIFEST.into() })
        );
        for (text, expected) in [
            ("lock --upgrade --json", Upgrade::Everything),
            ("lock --upgrade Numpy --upgrade scipy", Upgrade::Packages(vec![PackageName::new("numpy"), PackageName::new("scipy")])),
        ] {
            let Ok(Action::Lock { upgrade, .. }) = parse(&arguments(text)) else { panic!("{text}") };
            assert_eq!(upgrade, expected);
        }
        let names = arguments("gpu");
        let upgrade = Upgrade::Packages(vec![PackageName::new("numpy")]);
        assert_eq!(pixi_command(&names, &upgrade), arguments("update --no-install numpy --environment gpu"));
        assert_eq!(pixi_command(&names, &Upgrade::Nothing), ["lock"]);
    }

    #[test]
    fn a_group_waits_for_its_first_job_and_every_job_runs_once() {
        let order = Mutex::new(Vec::new());
        let done = leaders_first(vec![vec![0, 1, 2], vec![3, 4]], 4, |job| {
            order.lock().unwrap().push(job);
        });
        assert_eq!(done.len(), 5);
        let order = order.into_inner().unwrap();
        let place = |job| order.iter().position(|&j| j == job).unwrap();
        assert!(place(0) < place(1) && place(0) < place(2) && place(3) < place(4));
    }
}
