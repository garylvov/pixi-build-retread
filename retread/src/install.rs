//! `retread install` and `retread run`: pixi installs what is locked, and the environment gets a newer C library (glibc) where
//! the machine has an older one than pixi.retread.toml declares.
//!
//! The C library is a conda package with a lock of its own in `.retread/glibc`. The Python of the environment is changed to
//! start with the loader of that package, so everything it loads uses the same C library. Nothing is set in the shell, so
//! programs of the machine that Python starts keep the machine's C library.
//!
//! Python also loads the C++ library of the environment when it starts. Some packages look for it only in the system, and the
//! first one that is loaded serves all: `GLIBCXX_3.4.30 not found` is a package that came after such a one.

use std::{
    collections::{BTreeMap, BTreeSet},
    os::unix::process::{CommandExt, ExitStatusExt},
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

use crate::{
    compile::NOT_COMPILED,
    declared_system, issues,
    lockfile::{self, LockState},
    pixi_error, progress, run_pixi,
    store::{Store, added_git_environment},
    tested,
    tools,
    types::{Code, Environment, Problem, Result, Workspace},
    version_parts,
};

/// The parts of the C library that packages load by name. Python loads them first, because a package that has its own search
/// path would find the machine's.
const PARTS: [&str; 8] = [
    "libc.so.6", "libm.so.6", "libdl.so.2", "libpthread.so.0", "librt.so.1", "libutil.so.1", "libresolv.so.2", "libanl.so.1",
];
/// What the C library's own environment says the machine has. It brings its own, so the machine's must not decide which one
/// is chosen: pixi would take an old one.
const ANY_GLIBC: &str = "99";
/// Tasks of pixi.retread.toml that `retread test` runs: what a user's packages have to be able to do. The second only with a GPU.
const SMOKE_TASKS: [&str; 2] = ["smoke", "smoke-gpu"];
const SMOKE_LIMIT_S: &str = "900";
/// Tells `compile_project.py` the folder for what the compilers print.
const OUTPUT_VARIABLE: &str = "RETREAD_OUTPUT";
/// How many lines with an error of a failed task are shown.
const SMOKE_ERRORS: usize = 8;
const LOAD_CPP: &str = "import ctypes, os, sys; _cpp = os.path.join(sys.base_prefix, 'lib', 'libstdc++.so.6'); os.path.exists(_cpp) and ctypes.CDLL(_cpp)\n";
/// Runs inside the environment.
const TEST: &str = include_str!("test_environment.py");
/// Prints the C library that a Python really runs with.
const ASK_PYTHON: &str = "import os; print(os.confstr('CS_GNU_LIBC_VERSION'))";

fn folder(workspace: &Workspace) -> PathBuf {
    workspace.root.join(".retread").join("glibc")
}

fn problem(code: Code, what: String, why: Vec<String>, fix: &str) -> Box<Problem> {
    Problem::new(code, what, why, None, fix.into())
}

fn io(what: &str, path: &Path, e: &std::io::Error) -> Box<Problem> {
    problem(Code::FileAccess, format!("cannot {what} {}", path.display()), vec![e.to_string()], "check the permissions and the free space")
}

/// The manifest of the C library: the newest one that conda-forge has, for each system whose glibc pixi.retread.toml declares.
fn manifest(workspace: &Workspace) -> Option<String> {
    let subdirs: BTreeSet<&str> = workspace
        .environments
        .iter()
        .flat_map(|e| &e.platforms)
        .filter(|p| p.virtual_packages.contains_key("glibc"))
        .map(|p| p.subdir.as_str())
        .collect();
    if subdirs.is_empty() {
        return None;
    }
    // Without a name: pixi refuses the name of the subdir for a platform that declares something.
    let list: Vec<String> =
        subdirs.iter().map(|s| format!("{{ subdir = \"{s}\", glibc = \"{ANY_GLIBC}\" }}")).collect();
    let mut text = format!(
        "# Written by retread: a newer C library for machines whose own is older than pixi.retread.toml declares.\n\
         [workspace]\nname = \"glibc\"\nchannels = [\"conda-forge\"]\nplatforms = [{}]\n\n[dependencies]\npatchelf = \"*\"\n",
        list.join(", ")
    );
    for subdir in subdirs {
        // 9999 stands for the machine's own files.
        text.push_str(&format!("\n[target.{subdir}.dependencies]\nsysroot_{subdir} = \"<9999\"\n"));
    }
    Some(text)
}

/// Locks the C library, unless that is done. `command` is a pixi command that gives up old versions.
pub fn lock_glibc(workspace: &Workspace, store: &Store, command: Option<&[String]>) -> Result<()> {
    let Some(text) = manifest(workspace) else { return Ok(()) };
    let folder = folder(workspace);
    let (path, lock) = (folder.join("pixi.toml"), folder.join("pixi.lock"));
    let same = std::fs::read_to_string(&path).is_ok_and(|old| old == text) && lock.is_file();
    if same && command.is_none() {
        return Ok(());
    }
    std::fs::create_dir_all(&folder).map_err(|e| io("create", &folder, &e))?;
    std::fs::write(&path, text).map_err(|e| io("write", &path, &e))?;
    run_pixi(workspace, store, &path, command.unwrap_or(&["lock".to_string()]), "pixi locks the C library")
}

/// Installs one environment from its lock and gives it a newer C library where the machine needs one.
pub fn install(workspace: &Workspace, store: &Store, name: &str) -> Result<()> {
    let environment = environment(workspace, name)?;
    let lock = match lockfile::state(workspace, environment, store)? {
        LockState::Valid(lock) => lock,
        LockState::Missing => return Err(problem(Code::LockMissing, format!("`{name}` has no lock"), Vec::new(), "run `retread lock`")),
        LockState::Stale(_) => {
            return Err(problem(Code::LockOutOfDate, format!("the lock of `{name}` is out of date"), Vec::new(), "run `retread lock`"));
        }
    };
    let manifest = generated(workspace);
    let installed = prefix(&manifest, name)?;
    // Only for an installation that takes long enough to be shown, because reading a large pixi.lock takes seconds.
    let mut all = None;
    let mut from_pypi = BTreeMap::new();
    let mut look = || {
        let all = all.get_or_insert_with(|| own_subdir().and_then(|subdir| tested::count(workspace, name, subdir)));
        let (conda_now, pypi_now) = count_installed(&installed, &mut from_pypi);
        Some(match *all {
            Some((conda, pypi)) => format!("{} of {conda} conda and {} of {pypi} PyPI packages are in place", conda_now.min(conda), pypi_now.min(pypi)),
            None => format!("{conda_now} conda and {pypi_now} PyPI packages are in place"),
        })
    };
    pixi_install(pixi(workspace, store)?, &manifest, name, &format!("installs `{name}`"), Some(&output_folder(workspace, name)), &mut look)?;
    load_cpp_first(&installed)?;
    if lock.additions.compiled.iter().any(|compiled| !compiled.optional.is_empty()) {
        tell_not_compiled(&installed, name);
    }

    let Some(declared) = declared_glibc(environment) else { return Ok(()) };
    let machine = machine_glibc();
    if machine.as_ref().is_some_and(|machine| version_parts(machine) >= version_parts(&declared)) {
        return Ok(());
    }
    let python = installed.join("bin").join("python");
    if !python.exists() {
        return Ok(());
    }
    let own = folder(workspace).join("pixi.toml");
    if !own.is_file() {
        return Err(problem(Code::LockMissing, "the C library has no lock".into(), Vec::new(), "run `retread lock`"));
    }
    let mut any = pixi(workspace, store)?;
    any.env("CONDA_OVERRIDE_GLIBC", ANY_GLIBC);
    pixi_install(any, &own, "default", "installs the C library", None, &mut || None)?;
    let library = prefix(&own, "default")?;
    let version = give(&python, &library)?;
    if version_parts(&version) < version_parts(&declared) {
        return Err(problem(
            Code::GlibcTooOld,
            format!("pixi.retread.toml declares glibc {declared}, and the newest one of conda-forge is {version}"),
            Vec::new(),
            "declare an older glibc, or use a machine that has it",
        ));
    }
    let machine = machine.unwrap_or_else(|| "none".into());
    progress::say(&format!("glibc: this machine has {machine} and pixi.retread.toml declares {declared}, so the Python of `{name}` uses {version} from conda-forge"));
    Ok(())
}

/// The folder of the installed Python packages. conda has a second name for it, a link.
fn site_packages(prefix: &Path) -> BTreeSet<PathBuf> {
    let versions = std::fs::read_dir(prefix.join("lib")).into_iter().flatten().flatten();
    versions.filter_map(|entry| entry.path().join("site-packages").canonicalize().ok()).collect()
}

/// The conda and PyPI packages that are installed. `known` keeps which of the folders that describe a package are from PyPI,
/// because conda packages have such folders too.
fn count_installed(prefix: &Path, known: &mut BTreeMap<PathBuf, bool>) -> (usize, usize) {
    let conda = std::fs::read_dir(prefix.join("conda-meta")).into_iter().flatten().flatten();
    let conda = conda.filter(|entry| entry.path().extension().is_some_and(|end| end == "json")).count();
    let mut pypi = 0;
    for entry in site_packages(prefix).iter().flat_map(std::fs::read_dir).flatten().flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|end| end == "dist-info") {
            // The file is among the last ones that are written, so without it the package is not there yet.
            let from_pypi = known.get(&path).copied().or_else(|| {
                let installer = std::fs::read_to_string(path.join("INSTALLER")).ok()?;
                Some(*known.entry(path).or_insert(installer.trim() != "conda"))
            });
            pypi += usize::from(from_pypi == Some(true));
        }
    }
    (conda, pypi)
}

/// Where the output of compilations is kept. git ignores it.
fn output_folder(workspace: &Workspace, name: &str) -> PathBuf {
    workspace.root.join(".retread").join("output").join(name)
}

/// Python runs this line when it starts.
fn load_cpp_first(prefix: &Path) -> Result<()> {
    if !prefix.join("lib").join("libstdc++.so.6").exists() {
        return Ok(());
    }
    for folder in site_packages(prefix) {
        let path = folder.join("retread-cpp-library.pth");
        if std::fs::read_to_string(&path).ok().as_deref() != Some(LOAD_CPP) {
            std::fs::write(&path, LOAD_CPP).map_err(|e| io("write", &path, &e))?;
        }
    }
    Ok(())
}

/// Warns about the projects that were left out because they did not compile, see `Compiled::optional`.
fn tell_not_compiled(prefix: &Path, name: &str) {
    let packages = site_packages(prefix).into_iter().flat_map(|folder| std::fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()));
    for reason in packages.filter_map(|package| std::fs::read_to_string(package.join(NOT_COMPILED)).ok()) {
        progress::say(&format!("warning  not-compiled  [{name}]\n    {}", reason.trim_end().replace('\n', "\n    ")));
    }
}

/// Installs if needed, then becomes the command. Returns only when that fails.
pub fn run(workspace: &Workspace, store: &Store, name: &str, command: &[String]) -> Box<Problem> {
    let start = || -> Result<std::convert::Infallible> {
        install(workspace, store, name)?;
        tested::tell(workspace, name);
        let error = pixi(workspace, store)?.args(["run", "--frozen", "-e", name, "--manifest-path"]).arg(generated(workspace)).args(command).exec();
        Err(problem(Code::ToolMissing, "pixi could not be run".into(), vec![error.to_string()], "check the pixi installation"))
    };
    match start() {
        Ok(never) => match never {},
        Err(problem) => problem,
    }
}

/// Where the result of the imports in the last test is.
pub fn test_result(workspace: &Workspace, name: &str) -> PathBuf {
    workspace.root.join(".retread").join("test").join(format!("{name}.json"))
}

/// Installs if needed, then tests the environment on this machine. Returns whether it works.
pub fn test(workspace: &Workspace, store: &Store, name: &str) -> Result<bool> {
    install(workspace, store, name)?;
    tell_warnings(workspace, name)?;
    // The results are about this machine, so git ignores them.
    let folder = workspace.root.join(".retread").join("test");
    let script = folder.join("test_environment.py");
    std::fs::create_dir_all(&folder).map_err(|e| io("create", &folder, &e))?;
    for (path, text) in [(folder.join(".gitignore"), "*\n"), (script.clone(), TEST)] {
        std::fs::write(&path, text).map_err(|e| io("write", &path, &e))?;
    }
    // An old result must not pass for the one of this test.
    let result = test_result(workspace, name);
    if result.exists() {
        std::fs::remove_file(&result).map_err(|e| io("remove", &result, &e))?;
    }
    let mut command = pixi(workspace, store)?;
    command
        .args(["run", "--frozen", "-e", name, "--manifest-path"])
        .arg(generated(workspace))
        .arg("python")
        .arg(&script)
        .arg(&workspace.root)
        .arg(name)
        .arg(&result);
    let (status, printed) = watched(&mut command, &format!("tests `{name}`"), &mut || None)?;
    print!("{printed}");
    let mut failures = Vec::new();
    if !status.success() {
        failures.push("the test of imports and drivers failed".to_string());
    }
    let gpu = output(Command::new("nvidia-smi").arg("-L")).is_ok_and(|cards| cards.contains("GPU 0:"));
    for task in SMOKE_TASKS.iter().filter(|task| gpu || !task.ends_with("-gpu")) {
        if has_task(workspace, environment(workspace, name)?, task)? {
            failures.extend(smoke(workspace, name, task, &folder)?.map(|why| format!("task {task}: {why}")));
        } else if gpu && task.ends_with("-gpu") {
            println!("  task {task}: pixi.retread.toml has none for `{name}`, so a crash while the GPU works would not be seen");
        }
    }
    let works = failures.is_empty();
    // Last, because a smoke task can fail after everything has loaded.
    let verdict = match works {
        true if needs_data(&result) => "works, and needs data".to_string(),
        true => "works".to_string(),
        false => format!("FAILED: {}", failures.join("; ")),
    };
    println!("{name}: {verdict}");
    if gpu {
        tested::remember(workspace, name, (!works).then(|| failures.join("; ")));
    }
    Ok(works)
}

/// Whether something only loads once an environment variable names a folder, as the test wrote it down.
fn needs_data(result: &Path) -> bool {
    let read = std::fs::read_to_string(result).ok().and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    read.is_some_and(|result| result["needs_data"].as_object().is_some_and(|data| !data.is_empty()))
}

/// Whether one of the environment's features has a task of this name.
fn has_task(workspace: &Workspace, environment: &Environment, task: &str) -> Result<bool> {
    let text = std::fs::read_to_string(&workspace.manifest).map_err(|e| io("read", &workspace.manifest, &e))?;
    let manifest: toml::Table = toml::from_str(&text).unwrap_or_default();
    let feature = |name: &String| match name.as_str() {
        "default" => manifest.get("tasks"),
        name => manifest.get("feature").and_then(|f| f.get(name)).and_then(|f| f.get("tasks")),
    };
    Ok(environment.features.iter().filter_map(feature).any(|tasks| tasks.get(task).is_some()))
}

/// Runs a task of pixi.retread.toml and keeps all it prints. Returns why it failed.
fn smoke(workspace: &Workspace, name: &str, task: &str, folder: &Path) -> Result<Option<String>> {
    let log = folder.join(format!("{name}.{task}.log"));
    let out = std::fs::File::create(&log).map_err(|e| io("write", &log, &e))?;
    let err = out.try_clone().map_err(|e| io("write", &log, &e))?;
    let pixi = tools::pixi()?.path;
    let started = std::time::Instant::now();
    let step = progress::step(format!("task {task} of `{name}`"));
    // `timeout` also ends what the task has started.
    let mut child = Command::new("timeout")
        .args(["--kill-after=10", SMOKE_LIMIT_S])
        .arg(pixi)
        .envs(declared_system(workspace))
        .args(["run", "--frozen", "-e", name, "--manifest-path"])
        .arg(generated(workspace))
        .arg(task)
        // Python then says which line ran when native code crashes.
        .env("PYTHONFAULTHANDLER", "1")
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
        .map_err(|e| problem(Code::ToolMissing, "`timeout` could not be run".into(), vec![e.to_string()], "install coreutils"))?;
    let status = progress::follow(&mut child, &step, None, &mut || progress::last_line(&log).map(|line| format!("last printed: {line}")))
        .map_err(|e| io("follow", &log, &e))?;
    drop(step);
    let result = if status.success() { "works".to_string() } else { format!("FAILED, {status}") };
    println!("  task {task}: {result}, {:.0}s, all it printed: {}", started.elapsed().as_secs_f64(), log.display());
    if status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&std::fs::read(&log).map_err(|e| io("read", &log, &e))?).into_owned();
    let crash = crash(exit_code(status), &text);
    if let Some(crash) = &crash {
        println!("    {crash}");
    }
    let bad = |line: &&str| ["error", "fatal", "exception"].iter().any(|word| line.to_lowercase().contains(word));
    for line in text.lines().filter(bad).take(SMOKE_ERRORS) {
        println!("    {line}");
    }
    Ok(Some(crash.unwrap_or_else(|| status.to_string())))
}

/// As a shell reports it: 128 more than the signal when one ended the program.
fn exit_code(status: ExitStatus) -> i32 {
    status.code().or_else(|| status.signal().map(|signal| 128 + signal)).unwrap_or(1)
}

/// Says that a program crashed instead of failing with an error: the signal, the library at the top of the crash report that is
/// not one of the system's, and the line of Python that ran. A shell reports signal N as exit code 128 + N.
fn crash(code: i32, log: &str) -> Option<String> {
    const SYSTEM: [&str; 7] = ["libc.", "libpthread", "ld-linux", "libstdc++", "libgcc_s", "libm.", "libdl"];
    let signal = match code - 128 {
        4 => "SIGILL, an instruction that this CPU does not have",
        6 => "SIGABRT, it stopped itself",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => return Some("killed (SIGKILL), which is what happens when the memory runs out".into()),
        11 => "SIGSEGV",
        _ => return None,
    };
    // `libx.so.1!symbol`, `libx.so(symbol+0x1)` and `libx.so+0x1` are the forms of stack lines.
    let library = |line: &str| {
        let end = line.find(".so")?;
        let rest = line[end + 3..].trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
        let name = line[..end].rsplit(|c: char| !(c.is_alphanumeric() || "._+-".contains(c))).next()?;
        let stack = rest.starts_with(['!', '(', '+']) && !SYSTEM.iter().any(|system| format!("{name}.").starts_with(system));
        stack.then(|| format!(", in {name}.so"))
    };
    let library = log.lines().find_map(library).unwrap_or_default();
    let python = log.rfind("Fatal Python error").and_then(|at| {
        log[at..].lines().map(str::trim).find(|line| line.starts_with("File \"") && !line.contains("<frozen"))
    });
    let python = python.map(|line| format!(", while Python ran {line}")).unwrap_or_default();
    Some(format!("crashed in native code ({signal}){library}{python}"))
}

fn environment<'a>(workspace: &'a Workspace, name: &str) -> Result<&'a Environment> {
    workspace.environments.iter().find(|e| e.name == name).ok_or_else(|| {
        let names: Vec<&str> = workspace.environments.iter().map(|e| e.name.as_str()).collect();
        problem(Code::ManifestInvalid, format!("there is no environment `{name}`"), vec![format!("pixi.retread.toml has {}", names.join(", "))], "name one of them")
    })
}

fn generated(workspace: &Workspace) -> PathBuf {
    workspace.root.join(".retread").join("pixi.toml")
}

/// Pixi with the user's own settings, and the system that pixi.retread.toml declares instead of the machine's.
fn pixi(workspace: &Workspace, store: &Store) -> Result<Command> {
    let mut command = Command::new(tools::pixi()?.path);
    command.envs(declared_system(workspace)).envs(store.pixi_cache());
    Ok(command)
}

/// Runs a program and says how far it is. Returns all that it printed.
fn watched(command: &mut Command, what: &str, look: &mut dyn FnMut() -> Option<String>) -> Result<(ExitStatus, String)> {
    let step = progress::step(what);
    let (status, printed) = progress::output(command, &step, &mut |_| look()).map_err(|e| {
        let what = format!("`{}` could not be run", command_name(command));
        problem(Code::ToolMissing, what, vec![e.to_string()], "check the installation of that program, and the space in the temporary folder")
    })?;
    step.done(if status.success() { "done" } else { "failed" });
    Ok((status, printed))
}

/// Names the kinds of warnings that the lock of an environment has.
pub fn tell_warnings(workspace: &Workspace, name: &str) -> Result<()> {
    let lock = lockfile::read(workspace, environment(workspace, name)?)?;
    if let Some(warnings) = lock.and_then(|lock| issues::count(&lock.decisions())) {
        progress::say(&format!("`{name}` is locked with {warnings}; `retread check` shows them"));
    }
    Ok(())
}

/// `what` says it to the user. With `output`, the projects that pixi compiles keep there what their compilers print.
fn pixi_install(
    mut pixi: Command,
    manifest: &Path,
    name: &str,
    what: &str,
    output: Option<&Path>,
    look: &mut dyn FnMut() -> Option<String>,
) -> Result<()> {
    // As when it was locked: uv leaves the files of Git LFS as pointers, so a missing git-lfs must not stop it.
    pixi.envs(added_git_environment());
    if let Some(folder) = output {
        pixi.env(OUTPUT_VARIABLE, folder);
    }
    let (status, printed) = watched(pixi.args(["install", "--frozen", "-e", name, "--manifest-path"]).arg(manifest), what, look)?;
    if !status.success() {
        return Err(problem(Code::PixiRefused, format!("pixi cannot install `{name}`"), vec![format!("{status}, from {}", manifest.display())], "see what pixi printed")
            .printed(pixi_error(&printed)));
    }
    // Its warnings. That the environment is installed is no news.
    let news: Vec<&str> = printed.lines().filter(|line| !line.trim().is_empty() && !line.contains("environment has been installed")).collect();
    if !news.is_empty() {
        progress::say(&news.join("\n         "));
    }
    Ok(())
}

/// Where pixi keeps an environment. It can be told to keep them elsewhere, so it is asked.
fn prefix(manifest: &Path, name: &str) -> Result<PathBuf> {
    let printed = output(Command::new(tools::pixi()?.path).args(["info", "--json", "--manifest-path"]).arg(manifest))?;
    let info: serde_json::Value = serde_json::from_str(&printed).unwrap_or_default();
    let found = info["environments_info"].as_array().into_iter().flatten().find(|e| e["name"] == name);
    found.and_then(|e| e["prefix"].as_str()).map(PathBuf::from).ok_or_else(|| {
        problem(Code::PixiRefused, format!("pixi does not say where `{name}` is installed"), Vec::new(), "report a retread bug")
    })
}

fn output(command: &mut Command) -> Result<String> {
    let result = command.output();
    let failed = |why: String| problem(Code::ToolMissing, format!("`{}` failed", command_name(command)), vec![why], "report a retread bug");
    match result {
        Ok(output) if output.status.success() => Ok(String::from_utf8_lossy(&output.stdout).trim().to_string()),
        Ok(output) => Err(failed(String::from_utf8_lossy(&output.stderr).trim().to_string())),
        Err(e) => Err(failed(e.to_string())),
    }
}

fn command_name(command: &Command) -> String {
    let words = std::iter::once(command.get_program()).chain(command.get_args());
    words.map(|word| word.to_string_lossy()).collect::<Vec<_>>().join(" ")
}

/// What conda calls this kind of machine.
fn own_subdir() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Some("linux-64"),
        "aarch64" => Some("linux-aarch64"),
        _ => None,
    }
}

/// The glibc that pixi.retread.toml declares for this kind of machine.
fn declared_glibc(environment: &Environment) -> Option<String> {
    let subdir = own_subdir()?;
    let declared = environment.platforms.iter().filter(|p| p.subdir == subdir).filter_map(|p| p.virtual_packages.get("glibc"));
    declared.max_by_key(|version| version_parts(version)).cloned()
}

/// None on a system without glibc.
fn machine_glibc() -> Option<String> {
    let printed = output(Command::new("getconf").arg("GNU_LIBC_VERSION")).ok()?;
    printed.strip_prefix("glibc ").map(str::to_string)
}

/// Changes a Python to start with the C library of `library`, and returns the version it then runs with.
fn give(python: &Path, library: &Path) -> Result<String> {
    let missing = || problem(Code::Internal, "the C library package has no loader".into(), vec![library.display().to_string()], "report a retread bug");
    let loader = loader(library).ok_or_else(missing)?;
    let libraries = loader.parent().ok_or_else(missing)?;
    let patchelf = library.join("bin").join("patchelf");
    // `python` is a link to `python3.11`, and the packages in the cache share the file with the environment: it gets a new one.
    let real = python.canonicalize().map_err(|e| io("find", python, &e))?;
    let ask = |question: &str| output(Command::new(&patchelf).arg(question).arg(&real));
    if Path::new(&ask("--print-interpreter")?) != loader {
        let folder = real.parent().ok_or_else(missing)?;
        let copy = tempfile::NamedTempFile::new_in(folder).map_err(|e| io("write in", folder, &e))?.into_temp_path();
        std::fs::copy(&real, &copy).map_err(|e| io("copy", &real, &e))?;
        let path = search_path(&ask("--print-rpath")?, library, libraries);
        let loaded = ask("--print-needed")?;
        let mut change = Command::new(&patchelf);
        change.arg("--set-interpreter").arg(&loader).args(["--force-rpath", "--set-rpath", &path]);
        for part in PARTS.iter().filter(|part| !loaded.lines().any(|l| l == **part) && libraries.join(part).exists()) {
            change.args(["--add-needed", part]);
        }
        output(change.arg(copy.as_os_str()))?;
        version_of(&copy)?;
        copy.persist(&real).map_err(|e| io("replace", &real, &e.error))?;
    }
    version_of(&real)
}

fn version_of(python: &Path) -> Result<String> {
    let printed = output(Command::new(python).args(["-I", "-c", ASK_PYTHON]))?;
    printed.strip_prefix("glibc ").map(str::to_string).ok_or_else(|| {
        problem(Code::Internal, format!("{} does not say which glibc it uses", python.display()), vec![printed], "report a retread bug")
    })
}

/// The search path of Python: its own folders, then those of the C library. Folders of an earlier C library go.
fn search_path(own: &str, library: &Path, libraries: &Path) -> String {
    let library = library.display().to_string();
    let own = own.split(':').filter(|folder| !folder.is_empty() && !folder.starts_with(&library) && !folder.contains("/sysroot/"));
    own.map(str::to_string).chain([libraries.display().to_string()]).collect::<Vec<_>>().join(":")
}

/// `<machine>-conda-linux-gnu/sysroot/lib64/ld-linux-*.so.*` in the C library package.
fn loader(library: &Path) -> Option<PathBuf> {
    let entries = |folder: &Path| std::fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
    let named = |path: &PathBuf| path.file_name().is_some_and(|n| n.to_string_lossy().starts_with("ld-linux"));
    let folders = entries(library).into_iter().map(|folder| folder.join("sysroot"));
    // On aarch64 the loader is in lib and the libraries are in lib64, unless one is a link to the other.
    folders.flat_map(|root| ["lib64", "lib"].map(|name| root.join(name))).find_map(|folder| entries(&folder).into_iter().find(named))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::types::Platform;

    fn workspace(glibc: &[(&str, Option<&str>)]) -> Workspace {
        let platform = |(subdir, glibc): &(&str, Option<&str>)| Platform {
            name: (*subdir).into(),
            subdir: (*subdir).into(),
            virtual_packages: glibc.map(|v| ("glibc".to_string(), v.to_string())).into_iter().collect::<BTreeMap<_, _>>(),
        };
        let environment = Environment {
            name: "a".into(),
            features: Vec::new(),
            channels: Vec::new(),
            platforms: glibc.iter().map(platform).collect(),
            conda: Vec::new(),
            pypi: Vec::new(),
            extra_indexes: Vec::new(),
            activation: BTreeMap::new(),
        };
        Workspace { root: PathBuf::from("/w"), manifest: PathBuf::from("/w/pixi.retread.toml"), environments: vec![environment] }
    }

    #[test]
    fn only_systems_with_a_declared_glibc_get_one() {
        assert_eq!(manifest(&workspace(&[("linux-64", None)])), None);
        let text = manifest(&workspace(&[("linux-64", Some("2.35")), ("osx-arm64", None)])).unwrap();
        let read: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(read["workspace"]["platforms"].as_array().unwrap().len(), 1);
        assert_eq!(read["target"]["linux-64"]["dependencies"]["sysroot_linux-64"].as_str(), Some("<9999"));
        assert_eq!(read["workspace"]["platforms"][0]["glibc"].as_str(), Some(ANY_GLIBC));
    }

    #[test]
    fn a_crash_is_explained_by_its_own_report() {
        let kit = "[Fatal] 000: libc.so.6!__sigaction+0x50 (??:?)\n[Fatal] 001: librtx.scenedb.plugin.so!void std::vector<int>\n";
        assert_eq!(crash(139, kit).unwrap(), "crashed in native code (SIGSEGV), in librtx.scenedb.plugin.so");
        let python = "cannot open libx.so: no such file\nFatal Python error: Segmentation fault\n\nCurrent thread 0x1 (most recent call first):\n  \
                      File \"<frozen importlib._bootstrap>\", line 241 in _call\n  File \"/a/b.py\", line 3 in run\n";
        assert_eq!(crash(139, python).unwrap(), "crashed in native code (SIGSEGV), while Python ran File \"/a/b.py\", line 3 in run");
        // `timeout` ends itself with the signal that ended the task, and a shell returns 128 more than the signal.
        assert_eq!(exit_code(ExitStatus::from_raw(11)), 139);
        assert_eq!(exit_code(ExitStatus::from_raw(139 << 8)), 139);
        assert_eq!(crash(1, kit), None);
        assert_eq!(crash(124, kit), None);
    }

    #[test]
    fn an_earlier_c_library_leaves_the_search_path() {
        let path = search_path("$ORIGIN/../lib:/old/x86_64-conda-linux-gnu/sysroot/lib64", Path::new("/new"), Path::new("/new/a/sysroot/lib64"));
        assert_eq!(path, "$ORIGIN/../lib:/new/a/sysroot/lib64");
    }

    #[test]
    fn the_loader_is_found() {
        let library = tempfile::tempdir().unwrap();
        let folder = library.path().join("x86_64-conda-linux-gnu/sysroot/lib64");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("ld-linux-x86-64.so.2"), "").unwrap();
        assert_eq!(loader(library.path()), Some(folder.join("ld-linux-x86-64.so.2")));
    }
}
