//! The step logic with uv, the indexes and the name mapping replaced by recorded and hand-written answers.
use super::outside::Run;
use super::*;
use crate::types::{Found, Platform};
use std::{cell::RefCell, path::PathBuf};

const NUMPY: &str = include_str!("../../tests/fixtures/resolve/scipy_against_opencv.stderr");
const STARLETTE: &str = include_str!("../../tests/fixtures/resolve/isaaclab_against_fastapi.stderr");
const FLATDICT: &str = include_str!("../../tests/fixtures/resolve/flatdict_build_failure.stderr");

const NUMPY_LOG: &str = "\
DEBUG Adding direct dependency: scipy>=1.11.4, <1.11.4+
DEBUG Adding transitive dependency for scipy==1.11.4: numpy>=1.21.6, <1.28.0
DEBUG Adding transitive dependency for opencv-python==4.12.0.88: numpy>=2, <2.3.0
";
const STARLETTE_LOG: &str = "\
DEBUG Adding transitive dependency for fastapi==0.115.7: starlette>=0.40.0, <0.46.0
DEBUG Adding transitive dependency for isaaclab==0.54.2: starlette>=0.49.1, <0.49.1+
DEBUG Adding transitive dependency for isaaclab==0.54.2: flatdict>=4.0.1, <4.0.1+
";

/// Answers `uv lock` from a list and records the projects it was given.
#[derive(Default)]
pub(super) struct Script {
    answers: RefCell<Vec<Run>>,
    projects: RefCell<Vec<toml::Table>>,
    held: RefCell<Vec<Option<String>>>,
    /// The files of a repository, by its address.
    pub(super) checkouts: BTreeMap<&'static str, PathBuf>,
    metadata: BTreeMap<&'static str, &'static str>,
    conda: BTreeMap<(&'static str, &'static str), &'static str>,
    conda_dependencies: BTreeMap<&'static str, &'static str>,
    /// What conda-forge asks for in a PyPI release, one build for linux-64.
    conda_asks: BTreeMap<(&'static str, &'static str), &'static str>,
    /// The code in a wheel, by file name.
    code: BTreeMap<&'static str, Vec<(&'static str, u32)>>,
    /// Packages that do not build, with the error.
    broken: BTreeMap<&'static str, &'static str>,
    /// The PyPI names in a conda file, by its hash.
    files: BTreeMap<&'static str, &'static str>,
    pypi: BTreeMap<&'static str, &'static str>,
    waits: RefCell<u32>,
}

impl Script {
    fn new(answers: Vec<Run>) -> Self {
        Self { answers: RefCell::new(answers), ..Default::default() }
    }

    /// An override for one asking package reads `package: dependencies`.
    fn overrides(&self, solve: usize) -> Vec<String> {
        self.projects.borrow()[solve]["tool"]["uv"]["override-dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| match o.as_str() {
                Some(everywhere) => everywhere.to_string(),
                None => {
                    let list = o["dependencies"].as_array().unwrap().iter().map(|d| d.as_str().unwrap());
                    format!("{}: {}", o["package"]["name"].as_str().unwrap(), list.collect::<Vec<_>>().join(", "))
                }
            })
            .collect()
    }
}

impl Outside for Script {
    fn lock(&self, pyproject: &str, held: Option<&str>, _: (u64, u64), _: &crate::progress::Step) -> Result<Run> {
        self.held.borrow_mut().push(held.map(str::to_string));
        self.projects.borrow_mut().push(toml::from_str(pyproject).unwrap());
        assert!(!self.answers.borrow().is_empty(), "one uv run more than expected");
        Ok(self.answers.borrow_mut().remove(0))
    }
    fn checkout(&self, url: &str, _: Option<&str>) -> Result<(PathBuf, String)> {
        let path = self.checkouts.get(url).cloned().unwrap_or_else(|| PathBuf::from("/nowhere"));
        Ok((path, format!("{url}@commit")))
    }
    fn wheel_metadata(&self, wheels: &[&lock::Wheel]) -> Result<Vec<Option<String>>> {
        Ok(wheels.iter().map(|w| self.metadata.get(w.filename().unwrap()).map(|text| text.to_string())).collect())
    }
    fn conda_name(&self, name: &PackageName, version: &str) -> Result<Option<String>> {
        Ok(self.conda.get(&(name.as_str(), version)).map(|name| name.to_string()))
    }
    fn conda_dependencies(&self, conda_name: &str, _: &str) -> Result<Option<Vec<String>>> {
        Ok(Some(self.conda_dependencies.get(conda_name).map(|name| name.to_string()).into_iter().collect()))
    }
    fn conda_releases(&self, releases: &[&(PackageName, String)]) -> Result<Vec<Option<CondaRelease>>> {
        let build = |ask: &&str| CondaBuild { subdir: "linux-64".into(), number: 0, asks: vec!["python_abi 3.11.* *_cp311".into(), ask.to_string()] };
        let of = |(name, version): &(PackageName, String)| {
            let release = (name.as_str(), version.as_str());
            self.conda_asks.get(&release).or(self.conda.get(&release).map(|_| &"libfoo")).map(build)
        };
        Ok(releases.iter().map(|r| Some(CondaRelease { name: format!("{}-core {}", r.0, r.1), same: true, builds: vec![of(r)?] })).collect())
    }
    fn pypi_names(&self, conda_name: &str) -> Result<Vec<PackageName>> {
        Ok(self.pypi.get(conda_name).map(|name| PackageName::new(name)).into_iter().collect())
    }
    fn pypi_names_of_files(&self, sha256: &[&str]) -> Result<Vec<Option<Vec<PackageName>>>> {
        let names = |text: &&str| text.split_whitespace().map(PackageName::new).collect();
        Ok(sha256.iter().map(|hash| self.files.get(hash).map(names)).collect())
    }
    fn wheel_files(&self, wheels: &[&lock::Wheel]) -> Result<Vec<Option<files::Files>>> {
        let of = |wheel: &&lock::Wheel| self.code.get(wheel.filename().unwrap());
        Ok(wheels.iter().map(|w| Some(of(w).into_iter().flatten().map(|(path, sum)| (path.to_string(), *sum)).collect())).collect())
    }
    fn build_errors(&self, releases: &[&(PackageName, String)], _: (u64, u64)) -> Result<Vec<Option<String>>> {
        Ok(releases.iter().map(|(name, _)| self.broken.get(name.as_str()).map(|error| error.to_string())).collect())
    }
    fn wait(&self, _: u32) {
        *self.waits.borrow_mut() += 1;
    }
}

fn failed(log: &str, text: &str) -> Run {
    Run { lock: None, stderr: format!("{log}{text}") }
}

fn locked(packages: &str) -> Run {
    Run { lock: Some(format!("version = 1\nrevision = 3\nrequires-python = \"==3.11.*\"\n{packages}")), stderr: String::new() }
}

/// One index package with a pure Python wheel.
fn package(name: &str, version: &str, dependencies: &[&str]) -> String {
    let edges: Vec<_> = dependencies.iter().map(|d| format!("{{ name = \"{d}\" }}")).collect();
    let file = format!("{}-{version}-py3-none-any.whl", name.replace('-', "_"));
    format!(
        "[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = {{ registry = \"https://pypi.org/simple\" }}\n\
         dependencies = [{}]\nwheels = [{{ url = \"https://files.pythonhosted.org/{file}\" }}]\n",
        edges.join(", ")
    )
}

fn root(dependencies: &[&str]) -> String {
    let edges: Vec<_> = dependencies.iter().map(|d| format!("{{ name = \"{d}\" }}")).collect();
    format!(
        "[[package]]\nname = \"{}\"\nversion = \"0\"\nsource = {{ virtual = \".\" }}\ndependencies = [{}]\n",
        project::NAME,
        edges.join(", ")
    )
}

fn held(name: &str, version: &str) -> LockedPackage {
    LockedPackage { name: PackageName::new(name), version: version.into(), index: Some(lock::PYPI.into()) }
}

pub(super) fn at(line: usize) -> Location {
    Location { file: "pixi.retread.toml".into(), line: Some(line) }
}

fn environment(pypi: &[(&str, &str)]) -> Environment {
    Environment {
        name: "test".into(),
        features: vec!["default".into()],
        channels: vec!["https://prefix.dev/conda-forge".into()],
        platforms: vec![Platform {
            name: "linux-64".into(),
            subdir: "linux-64".into(),
            virtual_packages: BTreeMap::from([("glibc".to_string(), "2.35".to_string())]),
        }],
        conda: vec![CondaRequirement { name: "python".into(), spec: "3.11.*".into(), at: at(5) }],
        pypi: pypi
            .iter()
            .enumerate()
            .map(|(i, (name, specifier))| Requirement {
                name: PackageName::new(name),
                extras: Vec::new(),
                specifier: specifier.to_string(),
                marker: None,
                source: Source::Registry { index: None },
                at: at(10 + i),
            })
            .collect(),
        extra_indexes: Vec::new(),
        activation: Default::default(),
    }
}

fn run(env: &Environment, script: &Script) -> Result<Resolution> {
    resolve_with(Path::new("/work/space"), env, &Additions::default(), &[], &[], script)
}

#[test]
fn a_strict_solve_relaxes_nothing() {
    let script = Script::new(vec![locked(&(root(&["fastapi"]) + &package("fastapi", "0.115.7", &[])))]);
    let result = run(&environment(&[("fastapi", "==0.115.7")]), &script).unwrap();
    assert_eq!(result.solves, 1);
    assert!(result.overrides.is_empty() && result.decisions.is_empty());
    assert_eq!(result.packages, [held("fastapi", "0.115.7")]);
}

/// Seen with robogen: conda brings cloudpickle 3.1.2, uv selected 3.1.3, and pixi installs the one from conda.
#[test]
fn uv_solves_around_what_conda_brings() {
    let answer = |version: &str| locked(&(root(&["joblib"]) + &package("joblib", "1.5", &["cloudpickle"]) + &package("cloudpickle", version, &[])));
    let script = Script::new(vec![answer("3.1.2")]);
    let conda = CondaRequirement { name: "cloudpickle".into(), spec: "==3.1.2".into(), at: at(1) };
    let given = [(PackageName::new("cloudpickle"), conda)];
    let env = environment(&[("joblib", "")]);
    let result = resolve_with(Path::new("/work/space"), &env, &Additions::default(), &[], &given, &script).unwrap();
    assert!(!result.packages.iter().any(|p| p.name.as_str() == "cloudpickle"), "conda installs it");
    let asked = script.projects.borrow()[0].to_string();
    assert!(asked.contains("cloudpickle==3.1.2"), "{asked}");
}

/// Seen with isaacsim-core 5.1.0.0, whose aarch64 file asks for networkx 3.4.2 and whose x86_64 file asks for 3.3. uv read
/// the first one for an x86_64 environment.
#[test]
fn the_requirements_of_the_file_that_is_installed_count() {
    let answer = |networkx: &str| {
        let core = package("core", "5.1", &["networkx"]).replace("py3-none-any", "cp311-none-manylinux_2_35_x86_64");
        locked(&(root(&["core"]) + &core + &package("networkx", networkx, &[])))
    };
    let mut script = Script::new(vec![answer("3.4.2"), answer("3.3")]);
    script.metadata.insert("core-5.1-cp311-none-manylinux_2_35_x86_64.whl", "Name: core\nRequires-Dist: networkx==3.3\n\ntext");
    let result = run(&environment(&[("core", "==5.1")]), &script).unwrap();
    assert!(result.packages.contains(&held("networkx", "3.3")));
    assert_eq!(result.solves, 1);
    let projects = script.projects.borrow();
    let told = &projects[1]["tool"]["uv"]["dependency-metadata"][0];
    assert_eq!((told["name"].as_str(), told["requires-dist"][0].as_str()), (Some("core"), Some("networkx==3.3")));
}

/// Seen with Isaac Sim: pyarrow 26 has no requirements on PyPI and does not load with numpy 1.
#[test]
fn a_limit_that_only_conda_forge_states_is_kept() {
    let answer = |pyarrow: &str| {
        let wheel = package("pyarrow", pyarrow, &[]).replace("py3-none-any", "cp311-cp311-manylinux_2_28_x86_64");
        locked(&(root(&["pyarrow", "numpy"]) + &wheel + &package("numpy", "1.26.0", &[])))
    };
    let mut script = Script::new(vec![answer("26.0.1"), answer("25.0.1")]);
    script.metadata.insert("pyarrow-26.0.1-cp311-cp311-manylinux_2_28_x86_64.whl", "Name: pyarrow\n\ntext");
    script.metadata.insert("pyarrow-25.0.1-cp311-cp311-manylinux_2_28_x86_64.whl", "Name: pyarrow\n\ntext");
    script.conda_asks.insert(("pyarrow", "26.0.1"), "numpy >=2.0,<3");
    script.conda_asks.insert(("pyarrow", "25.0.1"), "numpy >=1.23,<3");
    let result = run(&environment(&[("pyarrow", ""), ("numpy", "==1.26.0")]), &script).unwrap();
    assert!(result.packages.contains(&held("pyarrow", "25.0.1")));
    let projects = script.projects.borrow();
    let told = &projects[1]["tool"]["uv"]["dependency-metadata"][0];
    assert_eq!(told["name"].as_str(), Some("pyarrow"));
    assert!(told["requires-dist"][0].as_str().unwrap().starts_with("numpy>=2.0,<3 ; "), "{told}");
    let Decision::KnownFact { entry, .. } = &result.decisions[0] else { panic!("{:?}", result.decisions) };
    assert_eq!(entry, "pyarrow 26.0.1 needs numpy>=2.0,<3");
}

#[test]
fn conda_builds_that_disagree_and_old_upper_limits_do_not_count() {
    let build = |ask: &str| CondaBuild { subdir: "linux-64".into(), number: 0, asks: vec![ask.into()] };
    let release = |same, asks: &[&str]| CondaRelease { name: "x 1".into(), same, builds: asks.iter().map(|a| build(a)).collect() };
    let limits = |release: &CondaRelease| conda_limits(release, "linux-64", (3, 11), &PackageName::new("numpy")).map(|l| l.text);
    assert_eq!(limits(&release(true, &["numpy >=2.0,<3"])).as_deref(), Some(">=2.0,<3"));
    assert_eq!(limits(&release(false, &["numpy >=2.0,<3"])).as_deref(), Some(">=2.0"));
    assert_eq!(limits(&release(true, &["numpy >=2.0,<3", "numpy >=1.23,<3"])), None);
    assert_eq!(limits(&release(true, &["numpy >=2.0,<3", "scipy"])), None);
    assert_eq!(limits(&release(true, &["numpy"])), None);
    // pyarrow-core 26.0.0 was built again with the right limit.
    let mut corrected = release(true, &["numpy >=1.23,<3", "numpy >=2.0,<3"]);
    corrected.builds[1].number = 1;
    assert_eq!(limits(&corrected).as_deref(), Some(">=2.0,<3"));
}

#[test]
fn a_requirement_of_one_platform_gets_its_marker() {
    let (arm, x86) = ("Requires-Dist: a==1\nRequires-Dist: b\n", "Requires-Dist: a==2 ; extra == 'x'\nRequires-Dist: b\n");
    let both = stated(&[("machine == 'arm'".into(), arm), ("machine == 'x86'".into(), x86)]);
    assert_eq!(both.requires, ["a==1 ; machine == 'arm'", "a==2 ; (extra == 'x') and (machine == 'x86')", "b"]);
}

#[test]
fn scipy_against_opencv_drops_only_scipys_limit() {
    let graph = root(&["scipy", "opencv-python"])
        + &package("scipy", "1.11.4", &["numpy"])
        + &package("opencv-python", "4.12.0.88", &["numpy"])
        + &package("numpy", "2.2.6", &[]);
    let script = Script::new(vec![failed(NUMPY_LOG, NUMPY), locked(&graph)]);
    let env = environment(&[("scipy", "==1.11.4"), ("opencv-python", "==4.12.0.88")]);
    let result = run(&env, &script).unwrap();
    assert!(script.overrides(0).is_empty());
    // uv itself keeps the limit of opencv-python. pixi cannot replace the requirement of scipy alone, so it gets versions.
    assert_eq!(script.overrides(1), ["scipy: numpy"]);
    assert_eq!(result.overrides[0].specifier, "==2.2.6");
    assert_eq!(result.solves, 2);
    assert_eq!(
        result.decisions,
        [Decision::Relaxed {
            package: PackageName::new("numpy"),
            asked_by: "scipy 1.11.4".into(),
            asked: ">=1.21.6,<1.28.0".into(),
            using: "2.2.6".into(),
            because: Vec::new(),
        }]
    );
    assert_eq!(result.overrides[0].at.file, "https://pypi.org/simple/numpy/");
}

/// Seen with Isaac Sim and opencv-python >=4.12: 4.12 asks for numpy>=2,<2.3.0 and 5.1 for numpy>=2. Each release brought the
/// limit back in other words, until no solves were left.
#[test]
fn a_dropped_limit_stays_dropped_when_another_release_words_it_differently() {
    let opencv = "DEBUG Adding transitive dependency for opencv-python==4.12.0.88: numpy>=2, <2.3.0\n";
    let first = format!("DEBUG Adding transitive dependency for kernel==1: numpy>=1.26.0, <1.26.0+\n{opencv}");
    let second = format!("DEBUG Adding transitive dependency for numba==1: numpy>=1.22, <1.27\n{opencv}");
    let graph = root(&["kernel", "numba", "opencv-python"])
        + &package("kernel", "1", &["numpy"])
        + &package("numba", "1", &["numpy"])
        + &package("opencv-python", "5.1", &["numpy"])
        + &package("numpy", "1.26.0", &[]);
    let mut script = Script::new(vec![
        failed(&first, &NUMPY.replace("scipy", "kernel")),
        failed(&second, &NUMPY.replace("scipy", "numba")),
        locked(&graph),
    ]);
    script.metadata.insert("opencv_python-5.1-py3-none-any.whl", "Name: opencv-python\nRequires-Dist: numpy>=2\n\n");
    let env = environment(&[("kernel", ""), ("numba", ""), ("opencv-python", ">=4.12")]);
    let result = run(&env, &script).unwrap();
    assert_eq!(script.overrides(2), ["opencv-python: numpy"]);
    assert_eq!(result.solves, 3);
    let relaxed: Vec<_> = result
        .decisions
        .iter()
        .filter_map(|d| match d {
            Decision::Relaxed { asked_by, asked, .. } => Some((asked_by.as_str(), asked.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(relaxed, [("opencv-python 5.1", ">=2")]);
}

#[test]
fn isaaclab_loses_its_starlette_pin_and_flatdict_comes_from_conda() {
    let graph = root(&["isaaclab", "fastapi"])
        + &package("isaaclab", "0.54.2", &["starlette", "flatdict"])
        + &package("fastapi", "0.115.7", &["starlette"])
        + &package("starlette", "0.45.3", &[])
        + "[[package]]\nname = \"flatdict\"\nversion = \"4.0.1\"\nsource = { registry = \"https://pypi.org/simple\" }\n\
           sdist = { url = \"https://files.pythonhosted.org/flatdict-4.0.1.tar.gz\" }\n";
    let mut script = Script::new(vec![
        failed(STARLETTE_LOG, STARLETTE),
        failed("", FLATDICT),
        locked(&graph),
    ]);
    script.conda.insert(("flatdict", "4.0.1"), "flatdict");
    let env = environment(&[("fastapi", "==0.115.7"), ("isaaclab", "")]);
    let result = run(&env, &script).unwrap();
    // The run that ended in a failed build gave no answer and is not a solve.
    assert_eq!(result.solves, 2);
    assert_eq!(script.overrides(2), ["isaaclab: starlette"]);
    assert_eq!(
        script.projects.borrow()[2]["tool"]["uv"]["dependency-metadata"][0]["name"].as_str(),
        Some("flatdict")
    );
    assert_eq!(
        result.decisions,
        [
            Decision::Relaxed {
                package: PackageName::new("starlette"),
                asked_by: "isaaclab 0.54.2".into(),
                asked: "==0.49.1".into(),
                using: "0.45.3".into(),
                because: Vec::new(),
            },
            Decision::TakenFromConda {
                package: PackageName::new("flatdict"),
                version: "4.0.1".into(),
                conda_name: "flatdict".into(),
            },
        ]
    );
    assert_eq!(result.conda[0].spec, "==4.0.1");
    assert!(result.packages.iter().all(|p| p.name.as_str() != "flatdict"));
}

#[test]
fn a_failed_build_without_a_conda_package_is_an_error() {
    let script = Script::new(vec![failed("", FLATDICT)]);
    let problem = run(&environment(&[("flatdict", "==4.0.1")]), &script).unwrap_err();
    assert!(problem.what.contains("`flatdict` 4.0.1"));
    assert!(problem.output.iter().any(|line| line.contains("pkg_resources")));
    assert_eq!(problem.at, Some(at(10)));
}

#[test]
fn a_source_only_release_is_taken_from_conda_without_a_failure() {
    let graph = root(&["flatdict"])
        + "[[package]]\nname = \"flatdict\"\nversion = \"4.0.1\"\nsource = { registry = \"https://pypi.org/simple\" }\n\
           sdist = { url = \"https://files.pythonhosted.org/flatdict-4.0.1.tar.gz\" }\n";
    let mut script = Script::new(vec![locked(&graph)]);
    script.conda.insert(("flatdict", "4.0.1"), "flatdict");
    let result = run(&environment(&[("flatdict", "==4.0.1")]), &script).unwrap();
    assert_eq!(result.conda[0].name, "flatdict");
}

/// Seen with pyopengl 3.1.0, which conda-forge has for Python 2.7 to 3.6.
#[test]
fn a_conda_package_for_another_python_is_not_taken() {
    let graph = root(&["flatdict"])
        + "[[package]]\nname = \"flatdict\"\nversion = \"4.0.1\"\nsource = { registry = \"https://pypi.org/simple\" }\n\
           sdist = { url = \"https://files.pythonhosted.org/flatdict-4.0.1.tar.gz\" }\n";
    for (python, taken) in [("python 3.6*", false), ("python 2.7*", false), ("python >=3.11,<3.12.0a0", true), ("python >=3.6", true)] {
        let mut script = Script::new(vec![locked(&graph)]);
        script.conda.insert(("flatdict", "4.0.1"), "flatdict");
        script.conda_asks.insert(("flatdict", "4.0.1"), python);
        let result = run(&environment(&[("flatdict", "==4.0.1")]), &script).unwrap();
        assert_eq!(!result.conda.is_empty(), taken, "{python}");
    }
}

/// Seen with sentence-transformers 2.2.2: conda's package brought conda's torch into an environment with torch from PyPI.
#[test]
fn a_conda_package_that_brings_its_own_copy_of_a_pypi_package_is_not_taken() {
    let graph = root(&["sentence", "torch"])
        + &package("torch", "2.0.0", &[])
        + "[[package]]\nname = \"sentence\"\nversion = \"2.2.2\"\nsource = { registry = \"https://pypi.org/simple\" }\n\
           dependencies = [{ name = \"torch\" }]\nsdist = { url = \"https://files.pythonhosted.org/sentence-2.2.2.tar.gz\" }\n";
    let mut script = Script::new(vec![locked(&graph)]);
    script.conda.insert(("sentence", "2.2.2"), "sentence");
    script.conda_dependencies.insert("sentence", "pytorch");
    script.pypi.insert("pytorch", "torch");
    let result = run(&environment(&[("sentence", ""), ("torch", "==2.0.0")]), &script).unwrap();
    assert!(result.conda.is_empty());
    assert_eq!(result.packages, [held("sentence", "2.2.2"), held("torch", "2.0.0")]);
}

#[test]
fn a_top_level_entry_wins_and_the_loser_is_recorded() {
    let log = "DEBUG Adding transitive dependency for scipy==1.11.4: numpy>=1.21.6, <1.28.0\n";
    let text = "error: No solution found when resolving dependencies\n  cause: Because scipy==1.11.4 depends on numpy>=1.21.6,<1.28.0\n";
    let graph = root(&["scipy", "numpy"]) + &package("scipy", "1.11.4", &["numpy"]) + &package("numpy", "2.2.6", &[]);
    let script = Script::new(vec![failed(log, text), locked(&graph)]);
    let result = run(&environment(&[("scipy", "==1.11.4"), ("numpy", "==2.2.6")]), &script).unwrap();
    assert_eq!(script.overrides(1), ["scipy: numpy"]);
    assert_eq!(result.overrides[0].at, at(11));
    assert!(matches!(
        result.decisions.as_slice(),
        [Decision::Relaxed { because, using, .. }] if using == "2.2.6" && *because == ["pixi.retread.toml line 11: numpy ==2.2.6"]
    ));
}

#[test]
fn an_override_keeps_the_extras_another_package_asks_for() {
    let log = "DEBUG Adding transitive dependency for fastapi==0.115.7: uvicorn[standard]>=0.30\n";
    let text = "error: No solution found when resolving dependencies\n  cause: Because fastapi==0.115.7 depends on uvicorn>=0.30\n";
    let graph = root(&["fastapi", "uvicorn"]) + &package("fastapi", "0.115.7", &["uvicorn"]) + &package("uvicorn", "0.29.0", &[]);
    let script = Script::new(vec![failed(log, text), locked(&graph)]);
    run(&environment(&[("fastapi", "==0.115.7"), ("uvicorn", "==0.29.0")]), &script).unwrap();
    assert_eq!(script.overrides(1), ["fastapi: uvicorn[standard]"]);
}

#[test]
fn contradicting_top_level_entries_fail_before_uv_runs() {
    let script = Script::new(Vec::new());
    let problem = run(&environment(&[("numpy", "==1.26.4"), ("numpy", ">=2")]), &script).unwrap_err();
    assert_eq!(problem.why, ["pixi.retread.toml line 10: numpy ==1.26.4", "pixi.retread.toml line 11: numpy >=2"]);
}

/// Seen with nsight-compute, which the table by name calls pip.
#[test]
fn what_is_known_about_a_conda_file_counts_more_than_its_name() {
    let mut script = Script::new(Vec::new());
    script.pypi.insert("nsight-compute", "pip");
    script.pypi.insert("pytorch", "torch");
    script.files.insert("aa", "");
    script.files.insert("bb", "ruamel-yaml ruamel-yaml-clib");
    let conda = |name: &str, hash: &str| conda::Package {
        name: name.into(),
        version: "2.5.1".into(),
        sha256: Some(hash.into()),
        conda_forge: true,
    };
    let packages = [conda("nsight-compute", "aa"), conda("ruamel.yaml", "bb"), conda("pytorch", "unknown")];
    let given = given_with(&environment(&[]), &packages, &script).unwrap();
    let given: Vec<_> = given.iter().map(|(name, conda)| (name.as_str(), conda.name.as_str())).collect();
    assert_eq!(given, [("ruamel-yaml", "ruamel.yaml"), ("ruamel-yaml-clib", "ruamel.yaml"), ("torch", "pytorch")]);
}

/// Seen with gym 0.21 from conda, for which conda selected numpy 2.2.6 beside `numpy = "<2"` from PyPI.
#[test]
fn conda_is_told_the_limits_of_pypi_entries() {
    let script = Script::new(Vec::new());
    let brings = |version: &str| {
        let conda = CondaRequirement { name: "numpy".into(), spec: format!("=={version}"), at: at(1) };
        [(PackageName::new("numpy"), conda)]
    };
    let ask = |env: &Environment, given: &[Given]| {
        let found = constraints_with(Path::new("/work/space"), env, &Additions::default(), given, &script).unwrap();
        (found.all.iter().map(|r| format!("{} {}", r.name, r.spec)).collect::<Vec<_>>(), found.broken)
    };
    let mut env = environment(&[("numpy", "<2")]);
    assert_eq!(ask(&env, &[]), (vec![], false), "conda brings none");
    assert_eq!(ask(&env, &brings("2.2.6")), (vec!["numpy <2".to_string()], true));
    assert_eq!(ask(&env, &brings("1.26.4")), (vec!["numpy <2".to_string()], false), "stated also when it holds, so that it stays");
    env.conda.push(CondaRequirement { name: "numpy".into(), spec: "*".into(), at: at(6) });
    assert_eq!(ask(&env, &brings("2.2.6")), (vec![], false), "the user states it for conda");
}

#[test]
fn a_conflict_without_a_package_to_relax_stops_and_names_the_lines() {
    let text = "error: No solution found when resolving dependencies\n  cause: Because there is no version of numpy==99 and your project depends on numpy==99, we can conclude that your project's requirements are unsatisfiable.\n";
    let script = Script::new(vec![failed("", text)]);
    let problem = run(&environment(&[("numpy", "==99")]), &script).unwrap_err();
    assert!(problem.output.iter().any(|line| line.contains("no version of numpy==99")));
    assert_eq!(problem.why, ["pixi.retread.toml line 10: numpy ==99"]);
    assert!(problem.fix.contains("pixi.retread.toml line 10"));
}

#[test]
fn transport_errors_are_tried_twice_more_and_are_not_solves() {
    let text = "error: Failed to fetch: https://pypi.org/simple/numpy/\n  cause: HTTP status server error (503 Service Unavailable)\n";
    let good = locked(&(root(&["numpy"]) + &package("numpy", "2.2.6", &[])));
    let script = Script::new(vec![failed("", text), failed("", text), good]);
    assert_eq!(run(&environment(&[("numpy", "")]), &script).unwrap().solves, 1);
    assert_eq!(*script.waits.borrow(), 2);

    let script = Script::new(vec![failed("", text), failed("", text), failed("", text)]);
    assert!(run(&environment(&[("numpy", "")]), &script).unwrap_err().what.contains("did not answer"));
}

#[test]
fn a_wheel_for_a_newer_glibc_names_the_glibc_to_declare() {
    let graph = root(&["isaacsim"])
        + "[[package]]\nname = \"isaacsim\"\nversion = \"5.1.0.0\"\nsource = { registry = \"https://pypi.nvidia.com/\" }\n\
           wheels = [{ url = \"https://pypi.nvidia.com/isaacsim/isaacsim-5.1.0.0-cp311-none-manylinux_2_35_x86_64.whl\" }]\n";
    let mut env = environment(&[("isaacsim", "==5.1.0")]);
    env.platforms[0].virtual_packages.insert("glibc".into(), "2.34".into());
    let problem = run(&env, &Script::new(vec![locked(&graph)])).unwrap_err();
    assert!(problem.what.contains("2.35"));
    assert!(problem.fix.contains("glibc = \"2.35\""));
}

fn addition(name: &str, specifier: &str, extras: &[&str], source: Source) -> Requirement {
    Requirement {
        name: PackageName::new(name),
        extras: extras.iter().map(|e| e.to_string()).collect(),
        specifier: specifier.into(),
        marker: None,
        source,
        at: Location { file: "facts.toml".into(), line: None },
    }
}

fn isaaclab_source() -> Source {
    Source::Git {
        url: "https://github.com/isaac-sim/IsaacLab.git".into(),
        rev: Some("37ddf626871758333d6ed89cf64ad702aef127d0".into()),
        subdirectory: Some("source/isaaclab".into()),
    }
}

/// Isaac Lab 2.3.2 from git, which numbers itself 0.54.2. uv did not reach fastapi's limit before the conflict. starlette has
/// an index of its own, so its override holds for all packages.
fn late_starlette(last: Run) -> (Environment, Additions, Script) {
    let log = "DEBUG Adding transitive dependency for isaaclab==0.54.2: starlette>=0.49.1, <0.49.1+\n\
               DEBUG Adding transitive dependency for gradio==5.0.0: starlette>=0.40.0\n";
    let mut script = Script::new(vec![
        failed(log, STARLETTE),
        locked(&isaaclab_graph("1.11.2", &["starlette"], "")),
        last,
    ]);
    script.metadata.insert(
        "fastapi-0.115.7-py3-none-any.whl",
        "Metadata-Version: 2.1\nName: fastapi\nRequires-Dist: starlette<0.46.0,>=0.40.0\n\n",
    );
    let add = Additions { pypi: vec![addition("isaaclab", "", &[], isaaclab_source())], ..Additions::default() };
    let mut env = environment(&[("fastapi", "==0.115.7"), ("isaaclab", "==2.3.*"), ("starlette", "")]);
    env.pypi[2].source = Source::Registry { index: Some(lock::PYPI.into()) };
    (env, add, script)
}

fn isaaclab_graph(starlette: &str, fastapi_needs: &[&str], more: &str) -> String {
    root(&["isaaclab", "fastapi"])
        + "[[package]]\nname = \"isaaclab\"\nversion = \"0.54.2\"\n\
           source = { git = \"https://github.com/isaac-sim/IsaacLab.git?subdirectory=source%2Fisaaclab&rev=v2.3.2#37ddf626871758333d6ed89cf64ad702aef127d0\" }\n\
           dependencies = [{ name = \"starlette\" }]\n"
        + &package("fastapi", "0.115.7", fastapi_needs)
        + &package("starlette", starlette, &[])
        + more
}

/// Measured with uv 0.14.0: `starlette` without an upper limit selected 1.11.2, which fastapi does not allow either.
#[test]
fn an_override_that_cancels_fastapis_limit_is_tightened() {
    let (env, add, script) = late_starlette(locked(&isaaclab_graph("0.45.3", &["starlette"], "")));
    let result = resolve_with(Path::new("/work/space"), &env, &add, &[], &[], &script).unwrap();
    assert_eq!(script.overrides(1), ["starlette>=0.40.0"]);
    assert_eq!(script.overrides(2), ["starlette>=0.40.0,<0.46.0"]);
    let lines = script.projects.borrow()[0]["project"]["dependencies"].clone();
    assert_eq!(lines, toml::Value::from(vec!["fastapi==0.115.7", "isaaclab", "starlette"]));
    assert_eq!(result.solves, 3);
    assert!(matches!(
        result.decisions.as_slice(),
        [Decision::Relaxed { asked_by, asked, .. }] if asked_by == "isaaclab 0.54.2" && asked == "==0.49.1"
    ));
}

#[test]
fn solving_goes_on_until_every_limit_that_can_be_kept_is_kept() {
    let sse = package("sse-starlette", "2.1.0", &["starlette"]);
    let (env, add, mut script) = late_starlette(locked(&isaaclab_graph("0.45.3", &["starlette", "sse-starlette"], &sse)));
    script.metadata.insert(
        "sse_starlette-2.1.0-py3-none-any.whl",
        "Metadata-Version: 2.1\nName: sse-starlette\nRequires-Dist: starlette<0.45\n\n",
    );
    let last = locked(&isaaclab_graph("0.44.0", &["starlette", "sse-starlette"], &package("sse-starlette", "2.1.0", &["starlette"])));
    script.answers.borrow_mut().push(last);
    let result = resolve_with(Path::new("/work/space"), &env, &add, &[], &[], &script).unwrap();
    assert_eq!(script.overrides(3), ["starlette>=0.40.0,<0.45"]);
    assert_eq!(result.decisions.len(), 1);
}

#[test]
fn an_addition_supplies_only_what_the_top_level_entry_leaves_open() {
    let index = |url: &str| Source::Registry { index: Some(url.to_string()) };
    let mut env = environment(&[("torch", "==2.7.*"), ("torchvision", "*"), ("isaaclab", "==2.3.*"), ("own", ""), ("pip", "<27")]);
    env.pypi[0].extras = vec!["opt".into()];
    env.pypi[3].source = Source::Path { path: "own".into(), editable: true };
    let add = Additions {
        pypi: vec![
            addition("torch", "", &["other"], index("https://example.org/cu128")),
            addition("torchvision", "==0.22.0", &["other"], index("https://example.org/cu128")),
            addition("isaaclab", "", &["all"], isaaclab_source()),
            addition("own", "", &["all"], isaaclab_source()),
            addition("pip", ">=26", &[], Source::Registry { index: None }),
            addition("certifi", ">=2026.10", &[], Source::Registry { index: None }),
            Requirement { at: at(1), ..addition("new", ">=1", &[], Source::Registry { index: None }) },
        ],
        ..Additions::default()
    };
    let mut decisions = Vec::new();
    let (own, added) = merge(&env, &add, &mut decisions);
    let seen: Vec<_> = own.iter().map(|r| (r.specifier.as_str(), r.extras.join(","), &r.source == &env.pypi[3].source)).collect();
    assert_eq!(
        seen,
        [
            ("==2.7.*", "opt".to_string(), false),
            ("==0.22.0", "other".to_string(), false),
            ("", "all".to_string(), false),
            ("", String::new(), true),
            ("<27,>=26", String::new(), false),
            (">=2026.10", String::new(), false),
        ]
    );
    assert_eq!(own[2].source, isaaclab_source());
    assert_eq!(added.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["new"]);
    assert!(matches!(decisions.as_slice(), [Decision::Skipped { .. }]));
}

/// Rule A: the user's limits and extras with the added index, as one dependency.
#[test]
fn an_added_index_keeps_the_users_limits() {
    let script = Script::new(vec![locked(&(root(&["torch"]) + &package("torch", "2.7.1", &[])))]);
    let url = "https://example.org/cu128";
    let add = Additions {
        pypi: vec![addition("torch", "", &[], Source::Registry { index: Some(url.into()) })],
        ..Additions::default()
    };
    resolve_with(Path::new("/work/space"), &environment(&[("torch", "==2.7.*")]), &add, &[], &[], &script).unwrap();
    let projects = script.projects.borrow();
    assert_eq!(projects[0]["project"]["dependencies"], toml::Value::from(vec!["torch==2.7.*"]));
    let index = &projects[0]["tool"]["uv"]["index"][0];
    assert_eq!(index["url"].as_str(), Some(url));
    assert_eq!(projects[0]["tool"]["uv"]["sources"]["torch"][0]["index"], index["name"]);
}

#[test]
fn a_known_fact_is_never_relaxed() {
    let log = "DEBUG Adding transitive dependency for old==1.0: pip>=20, <24\n";
    let text = "error: No solution found when resolving dependencies\n  cause: Because old==1.0 depends on pip>=20,<24\n";
    let graph = root(&["old", "pip"]) + &package("old", "1.0", &["pip"]) + &package("pip", "26.3", &[]);
    let script = Script::new(vec![failed(log, text), locked(&graph)]);
    let add = Additions {
        pypi: vec![addition("pip", ">=26.2.2", &[], Source::Registry { index: None })],
        ..Additions::default()
    };
    let result = resolve_with(Path::new("/work/space"), &environment(&[("old", "==1.0")]), &add, &[], &[], &script).unwrap();
    assert_eq!(script.overrides(1), ["old: pip"]);
    let dependencies = script.projects.borrow()[1]["project"]["dependencies"].clone();
    assert!(dependencies.as_array().unwrap().iter().any(|d| d.as_str() == Some("pip>=26.2.2")), "{dependencies}");
    assert_eq!(result.overrides[0].at.file, "facts.toml");
    assert!(matches!(result.decisions.as_slice(), [Decision::Relaxed { .. }]));
}

#[test]
fn markers_are_settled_for_the_platforms_of_the_environment() {
    let entry = |line: usize, specifier: &str, marker: &str| Requirement {
        at: at(line),
        marker: Some(marker.into()),
        ..addition("foo", specifier, &[], Source::Registry { index: None })
    };
    let detected = |line: usize| Decision::Detected { package: PackageName::new("foo"), found: Found::Declared, reason: "requirements.txt".into(), at: at(line) };
    let found = Additions {
        pypi: vec![entry(1, "==1", "python_version < '3.11'"), entry(2, "==2", "python_version >= '3.11'")],
        decisions: vec![detected(1), detected(2)],
        ..Additions::default()
    };
    let mut env = environment(&[]);
    let mut settled = found.clone();
    settle_markers(&env, &mut settled).unwrap();
    assert_eq!(settled.pypi, [Requirement { marker: None, ..found.pypi[1].clone() }]);
    assert_eq!(settled.decisions, [detected(2)]);

    env.conda.clear();
    assert!(settle_markers(&env, &mut found.clone()).unwrap_err().what.contains("does not state its Python version"));
}

fn open3d(version: &str, tag: &str) -> Run {
    locked(&(root(&["open3d"])
        + &format!(
            "[[package]]\nname = \"open3d\"\nversion = \"{version}\"\nsource = {{ registry = \"https://pypi.org/simple\" }}\n\
             wheels = [{{ url = \"https://files.pythonhosted.org/open3d-{version}-cp311-cp311-{tag}.whl\" }}]\n"
        )))
}

#[test]
fn a_release_for_a_newer_glibc_is_passed_over() {
    let mut env = environment(&[]);
    env.platforms[0].virtual_packages.insert("glibc".into(), "2.34".into());
    let detected = Requirement { at: at(3), ..addition("open3d", "", &[], Source::Registry { index: None }) };
    let add = Additions { pypi: vec![detected], ..Additions::default() };

    let script = Script::new(vec![open3d("0.20.0", "manylinux_2_35_x86_64"), open3d("0.19.0", "manylinux_2_31_x86_64")]);
    let result = resolve_with(Path::new("/work/space"), &env, &add, &[], &[], &script).unwrap();
    assert_eq!(script.projects.borrow()[1]["tool"]["uv"]["constraint-dependencies"][0].as_str(), Some("open3d<0.20.0"));
    assert_eq!(result.solves, 1);
    assert_eq!(result.packages[0].version, "0.19.0");
    let [Decision::Skipped { subject, reason, at }] = result.decisions.as_slice() else {
        panic!("{:?}", result.decisions);
    };
    assert_eq!(subject, "open3d 0.20.0");
    assert!(reason.contains("2.35") && reason.contains("2.34"));
    assert_eq!(at.file, "https://pypi.org/project/open3d/0.20.0/");

    let text = "error: No solution found when resolving dependencies\n  cause: Because only open3d>=0.20.0 is available\n";
    let script = Script::new(vec![open3d("0.20.0", "manylinux_2_35_x86_64"), failed("", text)]);
    let problem = resolve_with(Path::new("/work/space"), &env, &add, &[], &[], &script).unwrap_err();
    assert!(problem.what.contains("glibc 2.34, but 2.35 is needed"));
    assert!(problem.why[0].contains("asked for by detection (pixi.retread.toml line 3)"));
    assert!(problem.output.last().unwrap().contains("only open3d>=0.20.0 is available"));
}

/// uv names every package on the way to a conflict. Dropping such a limit let Isaac Sim 4.5 packages into a 5.1 environment.
#[test]
fn an_undisputed_limit_is_never_dropped() {
    let log = "DEBUG Adding transitive dependency for isaacsim==5.1.0.0: isaacsim-kernel>=5.1.0.0, <5.1.0.0+\n";
    let text = "error: No solution found when resolving dependencies\n  cause: Because isaacsim==5.1.0.0 depends on isaacsim-kernel==5.1.0.0 and scipy==1.15.3, they are incompatible.\n";
    let script = Script::new(vec![failed(log, text)]);
    let problem = run(&environment(&[("isaacsim", "==5.1.0.0"), ("scipy", "==1.15.3")]), &script).unwrap_err();
    assert!(problem.what.contains("no set of PyPI packages fits"));
}

/// Seen with mujoco 4.0.0.dev1014259113, whose index only the pyproject.toml of mujoco-warp names.
#[test]
fn uv_is_asked_about_a_package_with_the_index_it_came_from() {
    let text = "error: No solution found when resolving dependencies\n  cause: Because scipy==1.0 depends on numpy>=2\n";
    let log = "DEBUG Adding transitive dependency for scipy==1.0: numpy>=2\n";
    let index = "https://py.mujoco.org/";
    let graph = root(&["mujoco", "numpy"])
        + &package("mujoco", "4.0.0.dev1", &["numpy"]).replace("https://pypi.org/simple", index)
        + &package("numpy", "1.26.4", &[]);
    let read = failed("DEBUG Adding transitive dependency for mujoco==4.0.0.dev1: glfw*\n", text);
    let script = Script::new(vec![failed(log, text), locked(&graph), read]);
    let result = run(&environment(&[("mujoco", ">=3.3.7"), ("numpy", "==1.26.4")]), &script).unwrap();
    // uv has read the package, so no requirement on numpy is an answer.
    assert!(matches!(
        result.decisions.as_slice(),
        [Decision::DependencyIndex { index, named_by: None, .. }] if index == "https://py.mujoco.org/"
    ));
    let projects = script.projects.borrow();
    let uv = &projects[2]["tool"]["uv"];
    assert_eq!(uv["index"][0]["url"].as_str(), Some(index));
    assert_eq!(uv["sources"]["mujoco"][0]["index"], uv["index"][0]["name"]);
}

/// Seen with cyclonedds 0.10.2, whose build needs a C library that its metadata does not mention.
#[test]
#[cfg_attr(not(target_arch = "x86_64"), ignore = "its environment is for x86, and a build can only be tried on the same CPU type")]
fn a_release_that_does_not_build_is_left_out_unless_someone_wants_it() {
    let cyclonedds = package("cyclonedds", "0.10.2", &[]).replace("wheels = [{", "sdist = { url = \"https://files.pythonhosted.org/c.tar.gz\" }\nunused = [{");
    let with = || locked(&(root(&["sdk"]) + &package("sdk", "1", &["cyclonedds"]) + &cyclonedds));
    let without = locked(&(root(&["sdk"]) + &package("sdk", "1", &[])));
    let mut script = Script::new(vec![with(), without]);
    script.broken.insert("cyclonedds", "Could not locate cyclonedds");
    let result = run(&environment(&[("sdk", "")]), &script).unwrap();
    assert_eq!(script.overrides(1), ["cyclonedds ; python_version < '0'"]);
    let told = format!("{:?}", result.decisions);
    assert!(told.contains("Dropped") && told.contains("Could not locate cyclonedds"), "{told}");

    let mut script = Script::new(vec![with()]);
    script.broken.insert("cyclonedds", "Could not locate cyclonedds");
    let mut env = environment(&[("sdk", "")]);
    env.conda.push(CondaRequirement { name: "cyclonedds".into(), spec: "*".into(), at: at(6) });
    assert!(run(&env, &script).unwrap().packages.contains(&held("cyclonedds", "0.10.2")), "conda has the library");
}

/// Seen with openfold, which pins dm-tree 0.1.6. That has only source, and later releases have wheels.
#[test]
#[cfg_attr(not(target_arch = "x86_64"), ignore = "its environment is for x86, and a build can only be tried on the same CPU type")]
fn a_pin_on_a_release_that_does_not_build_is_dropped_before_the_package() {
    let source = package("dm-tree", "0.1.6", &[]).replace("wheels = [{", "sdist = { url = \"https://files.pythonhosted.org/d.tar.gz\" }\nunused = [{");
    let pinned = || locked(&(root(&["a", "dm-tree"]) + &package("a", "1", &[]) + &source));
    let pin = Requirement { specifier: "==0.1.6".into(), at: at(3), ..environment(&[("dm-tree", "")]).pypi.remove(0) };
    let add = Additions { pypi: vec![pin], ..Additions::default() };
    let solve = |second: Vec<Run>| {
        let mut script = Script::new(std::iter::once(pinned()).chain(second).collect());
        script.broken.insert("dm-tree", "no CMake");
        let result = resolve_with(Path::new("/work/space"), &environment(&[("a", "")]), &add, &[], &[], &script).unwrap();
        (script, result)
    };
    let (script, result) = solve(vec![locked(&(root(&["a", "dm-tree"]) + &package("a", "1", &[]) + &package("dm-tree", "0.1.9", &[])))]);
    assert!(result.packages.contains(&held("dm-tree", "0.1.9")), "{:?}", result.packages);
    let limits = script.projects.borrow()[1]["tool"]["uv"]["constraint-dependencies"].to_string();
    assert!(limits.contains("dm-tree!=0.1.6"), "{limits}");

    let none = failed("", "error: No solution found when resolving dependencies\n  cause: Because only dm-tree==0.1.6 is available, your project cannot be used\n");
    let (_, result) = solve(vec![none, locked(&(root(&["a"]) + &package("a", "1", &[])))]);
    assert!(result.decisions.iter().any(|d| matches!(d, Decision::Dropped { package, .. } if package.as_str() == "dm-tree")));
}

/// Seen with mujoco 3.8 beside mujoco-core 4.2, which the newest mujoco-mjx asks for.
#[test]
fn an_older_release_is_used_when_the_newest_one_brings_files_of_another_package() {
    let clash = || {
        let mjx = package("mujoco-mjx", "4.2.0", &["mujoco-core"]);
        locked(&(root(&["mujoco", "mujoco-mjx"]) + &package("mujoco", "3.8.1", &[]) + &mjx + &package("mujoco-core", "4.2.0", &[])))
    };
    let good = || locked(&(root(&["mujoco", "mujoco-mjx"]) + &package("mujoco", "3.8.1", &[]) + &package("mujoco-mjx", "3.8.1", &["mujoco"])));
    let env = environment(&[("mujoco", ""), ("mujoco-mjx", "")]);
    let with_files = |answers| {
        let mut script = Script::new(answers);
        script.code.insert("mujoco-3.8.1-py3-none-any.whl", vec![("mujoco/__init__.py", 1)]);
        script.code.insert("mujoco_core-4.2.0-py3-none-any.whl", vec![("mujoco/__init__.py", 2)]);
        script
    };
    let script = with_files(vec![clash(), good(), good()]);
    let result = run(&env, &script).unwrap();
    assert!(result.packages.contains(&held("mujoco-mjx", "3.8.1")), "{:?}", result.packages);
    let limits = script.projects.borrow()[1]["tool"]["uv"]["constraint-dependencies"].to_string();
    assert!(limits.contains("mujoco-core<0"), "{limits}");

    // The second one is for mujoco in place of mujoco-core.
    let none = || failed("", "error: No solution found when resolving dependencies\n  cause: Because mujoco-mjx==4.2.0 depends on mujoco-core>=4.2.0\n");
    // The third one is for another release of mujoco-core.
    let script = with_files(vec![clash(), none(), none(), none()]);
    let result = run(&env, &script).unwrap();
    assert!(result.decisions.iter().any(|d| matches!(d, Decision::Clash { .. })), "nothing else fits, so it is a warning");
}

/// Seen with BEHAVIOR-1K: Isaac Sim pins mujoco 3.12.0, and mujoco-warp needs mujoco-core 4. Only mujoco 4 is made to work with that.
#[test]
fn a_pin_gives_way_when_its_release_overwrites_another_package() {
    let warp = package("warp", "4.1.0", &["mujoco-core"]);
    let core = package("mujoco-core", "4.1.0", &[]);
    let lock = |mujoco: &str, asks: &[&str]| root(&["sim", "warp"]) + &package("sim", "1", &["mujoco"]) + &warp + &core + &package("mujoco", mujoco, asks);
    let log = "DEBUG Adding transitive dependency for sim==1: mujoco==3.12.0\nDEBUG Adding transitive dependency for warp==4.1.0: mujoco-core>=4.0.0\n";
    let clash = Run { stderr: log.into(), ..locked(&lock("3.12.0", &[])) };
    let good = || locked(&lock("4.1.0", &["mujoco-core"]));
    let none = || failed("", "error: No solution found when resolving dependencies\n  cause: Because warp==4.1.0 depends on mujoco-core>=4.0.0, your project cannot be used\n");
    // Without one of the two, and with one in place of the other, there is no solution.
    let mut script = Script::new(vec![clash, none(), none(), none(), none(), none(), good(), good()]);
    script.code.insert("mujoco-3.12.0-py3-none-any.whl", vec![("mujoco/__init__.py", 1)]);
    script.code.insert("mujoco_core-4.1.0-py3-none-any.whl", vec![("mujoco/__init__.py", 2)]);
    let result = run(&environment(&[("sim", ""), ("warp", "")]), &script).unwrap();
    assert!(result.packages.contains(&held("mujoco", "4.1.0")), "{:?}", result.packages);
    let limits = script.projects.borrow().last().unwrap()["tool"]["uv"]["constraint-dependencies"].to_string();
    assert!(limits.contains("mujoco>3.12.0"), "{limits}");
    let told = |d: &Decision| matches!(d, Decision::Relaxed { asked, because, .. } if asked == "==3.12.0" && because.iter().any(|b| b.contains("mujoco 3.12.0 overwrites files of mujoco-core 4.1.0")));
    assert!(result.decisions.iter().any(told), "{:?}", result.decisions);
}

/// Seen with opencv-python and opencv-python-headless, which other packages ask for.
#[test]
fn of_two_variants_of_a_release_the_one_with_less_code_is_left_out() {
    let both = locked(&(root(&["a", "b"]) + &package("a", "1", &["cv"]) + &package("b", "1", &["cv-headless"])
        + &package("cv", "4", &[]) + &package("cv-headless", "4", &[])));
    let one = locked(&(root(&["a", "b"]) + &package("a", "1", &["cv"]) + &package("b", "1", &[]) + &package("cv", "4", &[])));
    let with_files = |answers| {
        let mut script = Script::new(answers);
        script.code.insert("cv-4-py3-none-any.whl", vec![("cv2/__init__.py", 1), ("cv2/qt.py", 3), ("cv.libs/x.so.1", 5)]);
        script.code.insert("cv_headless-4-py3-none-any.whl", vec![("cv2/__init__.py", 2), ("cv_headless.libs/x.so.1", 5)]);
        script
    };
    let named = root(&["a", "b", "cv-headless"]) + &package("a", "1", &["cv"]) + &package("b", "1", &["cv-headless"]);
    let headless = package("cv-headless", "4", &[]);
    let script = with_files(vec![locked(&(named.clone() + &package("cv", "4", &[]) + &headless)), locked(&(named.replace("{ name = \"cv\" }", "") + &headless))]);
    run(&environment(&[("a", ""), ("b", ""), ("cv-headless", "")]), &script).unwrap();
    assert_eq!(script.overrides(1), ["cv ; python_version < '0'"], "the one that pixi.retread.toml names stays");

    let script = with_files(vec![both, one]);
    let result = run(&environment(&[("a", ""), ("b", "")]), &script).unwrap();
    assert_eq!(script.overrides(1), ["cv-headless ; python_version < '0'"]);
    assert!(result.decisions.iter().any(|d| matches!(d, Decision::Dropped { package, .. } if package.as_str() == "cv-headless")));
}

/// Seen with BEHAVIOR-1K: lerobot asks for an older opencv-python-headless than the opencv-python of others.
#[test]
fn a_variant_stands_in_for_another_one_within_its_limits() {
    let lock = root(&["a", "b"]) + &package("a", "1", &["cv"]) + &package("b", "1", &["cv-headless"]) + &package("cv", "5", &[]) + &package("cv-headless", "4", &[]);
    let both = Run { stderr: "DEBUG Adding transitive dependency for b==1: cv-headless<4.14\n".into(), ..locked(&lock) };
    let one = || locked(&(root(&["a", "b"]) + &package("a", "1", &["cv"]) + &package("b", "1", &[]) + &package("cv", "4", &[])));
    let none = || failed("", "error: No solution found when resolving dependencies\n  cause: Because b==1 depends on cv-headless, your project cannot be used\n");
    // The first two answers are for doing without one of them.
    let mut script = Script::new(vec![both, none(), none(), one(), one()]);
    script.code.insert("cv-5-py3-none-any.whl", vec![("cv2/__init__.py", 1), ("cv2/config-5.py", 3)]);
    script.code.insert("cv_headless-4-py3-none-any.whl", vec![("cv2/__init__.py", 2), ("cv2/config-4.py", 3)]);
    let result = run(&environment(&[("a", ""), ("b", "")]), &script).unwrap();
    assert!(result.packages.contains(&held("cv", "4")), "{:?}", result.packages);
    let limits = script.projects.borrow()[3]["tool"]["uv"]["constraint-dependencies"].to_string();
    assert!(limits.contains("cv<4.14"), "{limits}");
    assert!(result.decisions.iter().any(|d| matches!(d, Decision::Dropped { package, reason, .. } if package.as_str() == "cv-headless" && reason.contains("stands in"))));
}

/// Seen with openpi, which imports orbax and asks for orbax-checkpoint.
#[test]
fn a_selected_wheel_can_provide_a_missing_import() {
    let missing = |module: &str| Decision::Missing { module: module.into(), reason: String::new(), fix: String::new(), at: at(1) };
    let add = Additions { decisions: ["orbax", "orb", "dlimp", "single", "native"].map(missing).to_vec(), ..Additions::default() };
    let mut script = Script::new(vec![locked(&(root(&["orbax-checkpoint"]) + &package("orbax-checkpoint", "1", &[])))]);
    let files = vec![("orbax/checkpoint/__init__.py", 1), ("single.py", 2), ("native.cpython-311-x86_64-linux-gnu.so", 3)];
    script.code.insert("orbax_checkpoint-1-py3-none-any.whl", files);
    let env = environment(&[("orbax-checkpoint", "")]);
    let result = resolve_with(Path::new("/work/space"), &env, &add, &[], &[], &script).unwrap();
    assert_eq!(result.modules.iter().map(String::as_str).collect::<Vec<_>>(), ["native", "orbax", "single"]);
}

#[test]
fn packages_that_overwrite_each_other_are_told() {
    let lock = locked(&(root(&["mujoco", "mujoco-core"]) + &package("mujoco", "3.8.1", &[]) + &package("mujoco-core", "4.2.0", &[])));
    let mut script = Script::new(vec![lock]);
    script.code.insert("mujoco-3.8.1-py3-none-any.whl", vec![("mujoco/__init__.py", 1), ("google/__init__.py", 7)]);
    script.code.insert("mujoco_core-4.2.0-py3-none-any.whl", vec![("mujoco/__init__.py", 2), ("google/__init__.py", 7)]);
    let result = run(&environment(&[("mujoco", ""), ("mujoco-core", "")]), &script).unwrap();
    let (package, other) = (PackageName::new("mujoco"), PackageName::new("mujoco-core"));
    assert_eq!(result.decisions, [Decision::Clash { package, other, count: 1, files: vec!["mujoco/__init__.py".into()] }]);
}

const USD_CORE: &str = include_str!("../../tests/fixtures/resolve/usd_core_on_arm.stderr");

#[test]
fn a_package_without_a_file_is_left_out_unless_pixi_toml_names_it() {
    let log = "DEBUG Adding transitive dependency for uwlab-assets==0.5.2: usd-core*\n";
    let good = locked(&(root(&["uwlab-assets"]) + &package("uwlab-assets", "0.5.2", &[])));
    let script = Script::new(vec![failed(log, USD_CORE), failed("", USD_CORE), good]);
    let result = run(&environment(&[("uwlab-assets", "")]), &script).unwrap();
    assert_eq!(result.solves, 1);
    assert_eq!(script.overrides(2), ["usd-core ; python_version < '0'"]);
    assert_eq!(
        result.decisions,
        [Decision::Dropped {
            package: PackageName::new("usd-core"),
            reason: "it has no file there".into(),
            platforms: vec!["linux-64".into()],
            asked_by: vec!["uwlab-assets".into()],
        }]
    );

    let script = Script::new(vec![failed(log, USD_CORE)]);
    let problem = run(&environment(&[("uwlab-assets", ""), ("usd-core", "")]), &script).unwrap_err();
    assert!(problem.fix.contains("usd-core"));
}

#[test]
fn a_package_that_has_another_release_with_a_file_is_not_left_out() {
    let available = locked(&(root(&["usd-core"]) + &package("usd-core", "26.8", &[])));
    let script = Script::new(vec![failed("", USD_CORE), available]);
    assert!(run(&environment(&[("uwlab-assets", "")]), &script).is_err());
}

/// A path dependency `sim` that asks for `physics` and names an index of nightly builds for it.
fn nightly() -> (tempfile::TempDir, Environment) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("pyproject.toml"),
        "[project]\nname = \"sim\"\nversion = \"1.0\"\ndependencies = [\"physics>=3\"]\n\
         [[tool.uv.index]]\nname = \"nightly\"\nurl = \"https://example.org/nightly/\"\nexplicit = true\n\
         [tool.uv.sources]\nphysics = { index = \"nightly\" }\n",
    )
    .unwrap();
    let mut env = environment(&[("sim", "")]);
    env.pypi[0].source = Source::Path { path: dir.path().to_path_buf(), editable: true };
    (dir, env)
}

const SIM_LOG: &str = "DEBUG Adding transitive dependency for sim==1.0: physics>=3\n";

#[test]
fn an_index_that_only_a_dependency_names_is_not_used() {
    let (_dir, env) = nightly();
    let graph = root(&["sim"]) + &package("sim", "1.0", &["physics"]) + &package("physics", "3.4", &[]);
    let solved = Run { stderr: SIM_LOG.into(), ..locked(&graph) };
    let script = Script::new(vec![solved]);
    let result = run(&env, &script).unwrap();
    assert_eq!(script.projects.borrow()[0]["tool"]["uv"]["no-sources-package"], toml::Value::from(vec!["physics"]));
    assert!(result.decisions.is_empty());
    // pixi would follow the dependency, so it gets the version as an override without that index.
    let [physics] = result.overrides.as_slice() else { panic!("{:?}", result.overrides) };
    assert_eq!((physics.name.as_str(), physics.specifier.as_str()), ("physics", "==3.4"));
    assert_eq!(physics.source, Source::Registry { index: None });
}

#[test]
fn an_index_that_a_dependency_names_is_used_when_the_normal_ones_have_nothing() {
    let (_dir, env) = nightly();
    let text = "error: No solution found when resolving dependencies\n  cause: Because there is no version of physics>=3 and sim==1.0 depends on physics>=3\n";
    let theirs = package("physics", "3.0.dev1", &[]).replace("https://pypi.org/simple", "https://example.org/nightly");
    let graph = root(&["sim"]) + &package("sim", "1.0", &["physics"]) + &theirs;
    let script = Script::new(vec![failed(SIM_LOG, text), failed("", text), locked(&(root(&["physics"]) + &theirs)), locked(&graph)]);
    let result = run(&env, &script).unwrap();
    assert_eq!(result.solves, 1);
    let projects = script.projects.borrow();
    for (project, ignored) in [(0, 1), (1, 1), (2, 0), (3, 0)] {
        let list = projects[project]["tool"]["uv"]["no-sources-package"].as_array().unwrap();
        assert_eq!(list.len(), ignored, "run {project}");
    }
    assert!(result.overrides.is_empty());
    assert!(matches!(
        result.decisions.as_slice(),
        [Decision::DependencyIndex { package, named_by: Some(_), .. }] if package.as_str() == "physics"
    ));
}

#[test]
fn every_solve_starts_from_the_last_lock() {
    let graph = root(&["scipy", "numpy"]) + &package("scipy", "1.11.4", &["numpy"]) + &package("numpy", "2.2.6", &[]);
    let log = "DEBUG Adding transitive dependency for scipy==1.11.4: numpy>=1.21.6, <1.28.0\n";
    let text = "error: No solution found when resolving dependencies\n  cause: Because scipy==1.11.4 depends on numpy>=1.21.6,<1.28.0\n";
    let script = Script::new(vec![failed(log, text), locked(&graph)]);
    let env = environment(&[("scipy", "==1.11.4"), ("numpy", ">=2")]);
    resolve_with(Path::new("/work/space"), &env, &Additions::default(), &[held("numpy", "2.2.6")], &[], &script).unwrap();
    let locks = script.held.borrow();
    assert!(locks[0].as_ref().unwrap().contains("2.2.6"));
    assert_eq!(locks[0], locks[1]);
}

/// Seen in the run of 2026-12-25: all limits on numpy were lost, although only two pins exclude each other.
#[test]
fn only_one_of_two_pins_is_dropped() {
    let log = "DEBUG Adding transitive dependency for kernel==5.1: numpy>=1.26.0, <1.26.0+\n\
               DEBUG Adding transitive dependency for sonic==0.1: numpy>=1.26.4, <1.26.4+\n\
               DEBUG Adding transitive dependency for lab==0.5: numpy<2\n";
    let text = "error: No solution found when resolving dependencies\n  cause: Because kernel==5.1 depends on numpy==1.26.0 and sonic==0.1 depends on numpy==1.26.4, they are incompatible.\n";
    let parents = package("kernel", "5.1", &["numpy"]) + &package("sonic", "0.1", &["numpy"]) + &package("lab", "0.5", &["numpy"]);
    let graph = |numpy: &str| locked(&(root(&["kernel", "sonic", "lab"]) + &parents + &package("numpy", numpy, &[])));
    let env = environment(&[("kernel", ""), ("sonic", ""), ("lab", "")]);
    let script = Script::new(vec![failed(log, text), graph("1.26.4")]);
    let result = run(&env, &script).unwrap();
    assert_eq!(script.overrides(1), ["kernel: numpy"]);
    assert!(matches!(
        result.decisions.as_slice(),
        [Decision::Relaxed { asked_by, because, .. }] if asked_by == "kernel 5.1" && because.is_empty()
    ));

    // If that gives no solution, the other pin goes instead, and the limit that nobody excludes stays.
    let gone = "error: No solution found when resolving dependencies\n  cause: Because there is no version of numpy==1.26.4 and sonic==0.1 depends on numpy==1.26.4\n";
    let script = Script::new(vec![failed(log, text), failed("", gone), graph("1.26.0")]);
    let result = run(&env, &script).unwrap();
    assert_eq!(script.overrides(2), ["sonic: numpy"]);
    assert!(matches!(
        result.decisions.as_slice(),
        [Decision::Relaxed { asked_by, because, .. }]
            if asked_by == "sonic 0.1" && *because == ["tried without numpy==1.26.0: no solution"]
    ));

    // What a project of pixi.retread.toml states itself counts more than what something deeper states.
    let deep = package("kernel", "5.1", &["numpy"]) + &package("sonic", "0.1", &["numpy"]) + &package("lab", "0.5", &["numpy", "sonic"]);
    let deep = locked(&(root(&["kernel", "lab"]) + &deep + &package("numpy", "1.26.0", &[])));
    let script = Script::new(vec![failed(log, text), deep]);
    run(&environment(&[("kernel", ""), ("lab", "")]), &script).unwrap();
    assert_eq!(script.overrides(1), ["sonic: numpy"]);
}

/// Seen with BEHAVIOR-1K: uv stopped at omnigibson's cffi, before it read what its extras ask for, and nobody was told that newton
/// has another version than omnigibson asks for.
#[test]
fn the_limits_of_an_extra_are_read_although_another_limit_was_dropped() {
    let cffi = "DEBUG Adding transitive dependency for sim==1.0: cffi>=1.17, <1.17+\n\
                DEBUG Adding transitive dependency for kernel==5.0: cffi>=2.1, <2.1+\n";
    let newton = "DEBUG Adding transitive dependency for sim==1.0: newton>=1.6, <1.6+\n\
                  DEBUG Adding transitive dependency for kernel==5.0: newton>=1.9, <1.9+\n";
    let conflict = |name: &str, low: &str, high: &str| {
        format!(
            "error: No solution found when resolving dependencies\n  \
             cause: Because sim==1.0 depends on {name}=={low} and kernel==5.0 depends on {name}=={high}, they are incompatible.\n"
        )
    };
    let mut env = environment(&[("sim", ""), ("kernel", "")]);
    env.pypi[0].extras = vec!["physics".into()];
    env.pypi[0].source = Source::Git { url: "https://example.org/sim.git".into(), rev: None, subdirectory: None };
    let graph = root(&["sim", "kernel"]).replace("{ name = \"sim\" }", "{ name = \"sim\", extra = [\"physics\"] }")
        + "[[package]]\nname = \"sim\"\nversion = \"1.0\"\n\
           source = { git = \"https://example.org/sim.git#37ddf626871758333d6ed89cf64ad702aef127d0\" }\n\
           dependencies = [{ name = \"cffi\" }]\n[package.optional-dependencies]\nphysics = [{ name = \"newton\" }]\n"
        + &package("kernel", "5.0", &["cffi", "newton"])
        + &package("cffi", "2.1", &[])
        + &package("newton", "1.9", &[]);
    let of_sim = |log: &str| format!("{}\n", log.lines().next().unwrap());
    let read = Run { lock: Some("version = 1\n".into()), stderr: of_sim(cffi) + &of_sim(newton) };
    let script = Script::new(vec![
        failed(cffi, &conflict("cffi", "1.17", "2.1")),
        failed(newton, &conflict("newton", "1.6", "1.9")),
        locked(&graph),
        failed(&of_sim(cffi), &conflict("cffi", "1.17", "2.1")),
        failed(&(of_sim(cffi) + &of_sim(newton)), &conflict("newton", "1.6", "1.9")),
        read,
    ]);
    let result = run(&env, &script).unwrap();
    let relaxed: Vec<&str> = result
        .decisions
        .iter()
        .filter_map(|d| match d {
            Decision::Relaxed { package, asked_by, .. } if asked_by == "sim 1.0" => Some(package.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(relaxed, ["cffi", "newton"]);
}
