//! Whole detection runs on tests/fixtures/detect. No network.
use super::*;
use crate::types::CondaRequirement;

fn at(line: usize) -> Location {
    Location { file: "pixi.retread.toml".into(), line: Some(line) }
}

fn path(name: &str, dir: &str) -> Requirement {
    Requirement {
        name: PackageName::new(name),
        extras: vec![],
        specifier: String::new(),
        marker: None,
        source: Source::Path { path: dir.into(), editable: true },
        at: at(10),
    }
}

fn run(pypi: Vec<Requirement>, conda: &[(&str, &str)]) -> Result<Additions> {
    run_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/detect"), pypi, conda)
}

/// A workspace with the submodule `repo`, whose project `tools/app` needs its neighbour `core`.
fn repository(app_setup: &str, app_code: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let core = "[project]\nname = \"core\"\nversion = \"1\"\nrequires-python = \">=3.11,<3.12\"\n";
    for (name, text) in [
        ("repo/.git", "gitdir: elsewhere\n"),
        ("repo/tools/app/setup.py", app_setup),
        ("repo/tools/app/app/__init__.py", app_code),
        ("repo/core/pyproject.toml", core),
        ("repo/core/core/__init__.py", ""),
    ] {
        let file = dir.path().join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    dir
}

fn run_in(root: PathBuf, pypi: Vec<Requirement>, conda: &[(&str, &str)]) -> Result<Additions> {
    let env = Environment {
        name: "test".into(),
        features: vec![],
        channels: vec![],
        platforms: vec![],
        conda: conda
            .iter()
            .map(|(name, spec)| CondaRequirement { name: (*name).into(), spec: (*spec).into(), at: at(5) })
            .collect(),
        pypi,
        extra_indexes: vec![],
        activation: Default::default(),
    };
    let ws = Workspace { manifest: root.join("pixi.retread.toml"), root, environments: vec![] };
    let cache = tempfile::tempdir().unwrap();
    let conda_names = |name: &str| {
        Ok(match name {
            "cmake" => Some(vec![]),
            "hmmer" => None,
            "pytorch" => Some(vec![PackageName::new("torch")]),
            name => Some(vec![PackageName::new(name)]),
        })
    };
    let build = |folder: &Path, _: &str| Ok(folder.ends_with("unbuildable").then(|| "two packages".into()));
    detect_with(&ws, &env, &Store::at(cache.path()), &build, &conda_names, &[])
}

/// Seen with mmdetection3d, which needs mmcv below 2.2, and only 2.2.0 has builds for new versions of torch.
#[test]
fn the_newest_allowed_release_is_compiled() {
    let wanted = |specifier: &str| Requirement {
        name: PackageName::new("mmcv"),
        extras: vec![],
        specifier: specifier.into(),
        marker: None,
        source: Source::Git { url: "https://x.org/mmcv.git".into(), rev: None, subdirectory: None },
        at: Location { file: "requirements/mminstall.txt".into(), line: Some(1) },
    };
    let tags = ["v2.0.0rc4", "v2.1.0", "v2.2.0", "v2.3.0rc1", "nightly"].map(str::to_owned);
    let chosen = |specifier: &str| Release::choose(&wanted(specifier), &tags).map(|release| (release.version, release.requirement.source));
    let (version, source) = chosen(">=2.0.0rc4,<2.2.0").unwrap();
    assert_eq!(version, "2.1.0");
    assert!(matches!(source, Source::Git { rev: Some(rev), .. } if rev == "v2.1.0"));
    assert_eq!(chosen("").unwrap().0, "2.2.0", "a finished release goes first");
    assert!(chosen(">=3").is_err());
}

/// Seen with FlashSAC, which is run from its folder.
#[test]
fn a_project_without_a_build_system_that_does_not_build_is_not_installed() {
    let dir = tempfile::tempdir().unwrap();
    let project = "[project]\nname = \"flash\"\nversion = \"1\"\ndependencies = [\"numpy\"]\n";
    let builds = format!("{project}[build-system]\nrequires = []\n");
    for (folder, text, expected) in [("unbuildable", project, 1), ("fine", project, 0), ("stated/unbuildable", &builds, 0)] {
        let folder = dir.path().join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("pyproject.toml"), text).unwrap();
        let found = run_in(dir.path().into(), vec![path("flash", folder.to_str().unwrap())], &[PYTHON]).unwrap();
        assert_eq!(found.not_installed.len(), expected, "{}", folder.display());
    }
}

/// Seen with mmdetection3d, whose requirements/mminstall.txt no other file includes.
#[test]
fn an_import_takes_its_package_from_a_requirements_file_that_nothing_includes() {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in [
        ("det/pyproject.toml", "[project]\nname = \"det\"\nversion = \"1\"\ndependencies = []\n"),
        ("det/det/__init__.py", "import mmcv\nimport nowhere\n"),
        ("det/requirements/mminstall.txt", "mmcv>=2.0.0rc4,<2.2.0\nmmdet>=3\n"),
    ] {
        let file = dir.path().join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    let found = run_in(dir.path().into(), vec![path("det", "det")], &[PYTHON]).unwrap();
    assert_eq!(added(&found), [("mmcv", ">=2.0.0rc4, <2.2.0")], "mmdet is not imported");
    assert!(skipped(&found, "nowhere").is_some());
}

/// Seen with gaussian-splatting: no project files, an environment.yml, and projects in subfolders.
#[test]
fn a_folder_without_a_project_gets_what_its_environment_file_and_its_code_need() {
    let dir = tempfile::tempdir().unwrap();
    let environment = "dependencies:\n  - python=3.7\n  - pytorch=1.12.1\n  - cmake\n  - hmmer\n  - pip:\n    - ext/knn\n    - joblib\n";
    for (name, text) in [
        ("splat/.git", "gitdir: elsewhere\n"),
        ("splat/environment.yml", environment),
        ("splat/train.py", "import torch, scene, plyfile\n"),
        ("splat/scene/__init__.py", ""),
        ("splat/ext/knn/pyproject.toml", "[project]\nname = \"knn\"\nversion = \"1\"\n"),
        ("export/.git", "gitdir: elsewhere\n"),
        ("export/environment.yaml", "dependencies:\n  - zlib=1.2.13=h1_4\n  - plyfile=1.0=py_0\n"),
        ("export/run.py", "import plyfile\n"),
    ] {
        let file = dir.path().join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    let found = run_in(dir.path().into(), vec![path("splat", "splat")], &[PYTHON]).unwrap();
    assert_eq!(found.code_only, [PackageName::new("splat")]);
    let limits: BTreeMap<&str, &str> = added(&found).into_iter().collect();
    assert_eq!(limits["torch"], "==1.12.1.*");
    assert!(limits.contains_key("joblib") && limits.contains_key("knn"), "{limits:?}");
    assert_eq!(found.conda.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["cmake"]);
    assert!(found.decisions.iter().any(|d| matches!(d, Decision::Unavailable { package, .. } if package == "hmmer")));

    let found = run_in(dir.path().into(), vec![path("export", "export")], &[PYTHON]).unwrap();
    assert_eq!(added(&found), [("plyfile", "")]);
    assert!(found.conda.is_empty());
    let preferred: Vec<(&str, &str)> = found.preferred.iter().map(|p| (p.name.as_str(), p.version.as_str())).collect();
    assert_eq!(preferred, [("plyfile", "1.0"), ("zlib", "1.2.13")]);
}

/// Seen with the submodules of gaussian-splatting, and with nvdiffrast, which guards the import.
#[test]
fn a_build_that_imports_torch_is_left_to_the_installation() {
    let cuda = "from setuptools import setup\nfrom torch.utils.cpp_extension import CUDAExtension\nsetup(name='knn', version='1.5', ext_modules=[CUDAExtension('a', [])])\n";
    let guarded = "import setuptools\ntry:\n    from torch.utils.cpp_extension import CppExtension\nexcept ImportError:\n    exit(1)\nsetuptools.setup(name='knn')\n";
    // Seen with mmcv.
    let computed = "import os\nfrom setuptools import setup\ntry:\n    import torch\nexcept ModuleNotFoundError:\n    pass\nflags = 'nvcc'\nsetup(name='knn' if os.getenv('OPS') else 'knn-lite')\n";
    // Seen with curobo: uv would compile it with the newest torch.
    let own_torch = "[build-system]\nrequires = ['setuptools', 'torch']\n[project]\nname = 'knn'\nversion = '1'\n";
    for (setup, pyproject, expected) in [(cuda, "", ("1.5", true)), (guarded, "", ("0", false)), (computed, "", ("0", true)), (cuda, own_torch, ("1", true))] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("knn")).unwrap();
        std::fs::write(dir.path().join("knn/setup.py"), setup).unwrap();
        if !pyproject.is_empty() {
            std::fs::write(dir.path().join("knn/pyproject.toml"), pyproject).unwrap();
        }
        let found = run_in(dir.path().into(), vec![path("knn", "knn")], &[PYTHON]).unwrap();
        let compiled: Vec<(&str, bool)> = found.compiled.iter().map(|c| (c.version.as_str(), c.cuda)).collect();
        assert_eq!(compiled, [expected]);
        assert!(added(&found).iter().any(|(name, _)| *name == "torch"));
    }
}

/// Seen with mycuda of FoundationPose.
#[test]
fn a_build_for_an_older_system_is_told_where_things_are() {
    let setup = "from setuptools import setup\nfrom torch.utils.cpp_extension import CUDAExtension\nflags = ['-O3', '-std=c++14']\n\
                 setup(name='common', ext_modules=[CUDAExtension('common', [])], include_dirs=['/usr/local/include/eigen3', '/usr/include/eigen3/'])\n";
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("common")).unwrap();
    std::fs::write(dir.path().join("common/setup.py"), setup).unwrap();
    let found = run_in(dir.path().into(), vec![path("common", "common")], &[PYTHON]).unwrap();
    assert_eq!(found.compiled[0].headers, ["eigen3"]);
    assert!(found.compiled[0].newer_standard);
    assert!(skipped(&found, "-std=c++14 of common").is_some());
    assert!(found.compiled[0].optional.is_empty(), "pixi.retread.toml names it");
}

fn added(additions: &Additions) -> Vec<(&str, &str)> {
    additions.pypi.iter().map(|r| (r.name.as_str(), r.specifier.as_str())).collect()
}

fn skipped<'a>(additions: &'a Additions, name: &str) -> Option<(&'a str, &'a Location)> {
    additions.decisions.iter().find_map(|d| match d {
        Decision::Skipped { subject, reason, at } if subject == name => Some((reason.as_str(), at)),
        Decision::Missing { module, reason, at, .. } if module == name => Some((reason.as_str(), at)),
        _ => None,
    })
}

const PYTHON: (&str, &str) = ("python", "3.11.*");

#[test]
fn a_project_gets_its_undeclared_packages() {
    let found = run(vec![path("robot", "robot")], &[PYTHON]).unwrap();
    assert_eq!(added(&found), [("scipy", ">=1.10, <1.15"), ("opencv-python", ""), ("wandb", "")]);
    assert_eq!(found.extra_indexes, ["https://download.pytorch.org/whl/cu128"]);
    let wandb = found.decisions.iter().find_map(|d| match d {
        Decision::Detected { package, at, .. } if package.as_str() == "wandb" => Some(at),
        _ => None,
    });
    assert_eq!(wandb, Some(&Location { file: "robot/robot/__init__.py".into(), line: Some(6) }));
}

#[test]
fn what_is_not_added_is_reported() {
    let found = run(vec![path("robot", "robot")], &[PYTHON]).unwrap();
    let (_, at) = skipped(&found, "mystery").unwrap();
    assert!(found.decisions.iter().any(|d| matches!(d, Decision::Missing { module, fix, .. } if module == "mystery" && fix.contains("pixi.retread.toml"))));
    assert_eq!((at.file.as_str(), at.line), ("robot/robot/__init__.py", Some(7)));
    assert!(skipped(&found, "rich").unwrap().0.contains("optional"));
    assert!(skipped(&found, "imports in tests").unwrap().0.contains("hypothesis"));
    assert!(skipped(&found, "tomli").is_none(), "tomllib is in the standard library of 3.11");
}

#[test]
fn a_fallback_is_needed_when_the_standard_library_lacks_the_module() {
    let found = run(vec![path("robot", "robot")], &[("python", "3.10.*")]).unwrap();
    assert!(added(&found).contains(&("tomli", "")));
}

#[test]
fn the_top_level_is_never_added_again() {
    let conda = [PYTHON, ("py-opencv", "*"), ("wandb", "*"), ("scipy", "1.12.*")];
    let found = run(vec![path("robot", "robot")], &conda).unwrap();
    assert!(found.pypi.is_empty(), "{:?}", found.pypi);
}

#[test]
fn a_source_without_a_project_at_its_root_names_the_projects_it_has() {
    let problem = run(vec![path("tasks", "many")], &[PYTHON]).unwrap_err();
    assert!(problem.why[0].contains("source/tasks"));
}

#[test]
fn an_imported_project_of_the_same_source_is_added() {
    let found = run(vec![path("both", "nested")], &[PYTHON]).unwrap();
    assert_eq!(added(&found), [("assets", "")]);
    assert_eq!(found.pypi[0].source, Source::Path { path: "nested/source/assets".into(), editable: true });
    assert!(skipped(&found, "other projects in the same source").unwrap().0.contains("source/unused"));
}

#[test]
fn what_is_found_in_a_checkout_has_no_cache_path() {
    let place = Place::Git { url: "https://x.org/a.git".into(), rev: Some("main".into()) };
    let source = Loaded { place, commit: Some("abc".into()), tree: None };
    let at = source.at(&Location { file: "pkg/a.py".into(), line: Some(3) });
    assert_eq!(at, Location { file: "https://x.org/a.git@abc/pkg/a.py".into(), line: Some(3) });
}

#[test]
fn a_path_inside_a_repository_finds_its_neighbours() {
    let dir = repository("setup(name='app', install_requires=['core'])\n", "");
    let found = run_in(dir.path().into(), vec![path("app", "repo/tools/app")], &[PYTHON]).unwrap();
    assert_eq!(added(&found), [("core", "")]);
    assert_eq!(found.pypi[0].source, Source::Path { path: "repo/core".into(), editable: true });
    assert_eq!(found.pypi[0].at, Location { file: "repo/tools/app/setup.py".into(), line: Some(1) });

    let from_inside = source_tree(&dir.path().join("repo/tools"), Path::new("app"));
    assert_eq!(from_inside.dir, "", "the repository of the workspace itself does not count");
    let outside = source_tree(&dir.path().join("elsewhere"), Path::new("../repo/tools/app"));
    assert_eq!((outside.root, outside.dir.as_str()), (dir.path().join("repo"), "tools/app"));
    assert_eq!(relative_to(Path::new("/a/b/c"), Path::new("/a/d")), Path::new("../../d"));
}

/// Seen with UWLab, whose `scripts/reinforcement_learning/rl_games/train.py` lies outside every project of the repository.
#[test]
fn a_script_outside_the_projects_counts_when_it_uses_one_of_them() {
    let dir = repository("setup(name='app')\n", "");
    for (name, text) in [
        ("train.py", "import app.tasks\nimport rl_games\nimport helper\nimport scripts.tools\n"),
        ("helper.py", "import wandb\n"),
        ("other.py", "import ray\n"),
        ("tests/check.py", "import app\nimport hypothesis\n"),
    ] {
        let file = dir.path().join("repo/scripts").join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    let found = run_in(dir.path().into(), vec![path("app", "repo/tools/app")], &[PYTHON]).unwrap();
    let mut names: Vec<_> = added(&found).into_iter().map(|(name, _)| name).collect();
    names.sort();
    assert_eq!(names, ["rl-games", "wandb"]);
    assert!(!found.decisions.iter().any(|d| matches!(d, Decision::Missing { .. })), "{:?}", found.decisions);
    assert!(found.decisions.iter().any(|d| matches!(d, Decision::Read { subject, what, .. }
        if subject == "script scripts/train.py" && what.contains("scripts/helper.py"))));
    // helper.py on its own and other.py.
    assert!(skipped(&found, "other scripts in the same source").unwrap().0.starts_with("2 Python files"));
}

#[test]
fn a_neighbour_for_another_python_is_not_added() {
    let old = [("python", "3.10.*")];
    let dir = repository("setup(name='app')\n", "import core\n");
    let found = run_in(dir.path().into(), vec![path("app", "repo/tools/app")], &old).unwrap();
    assert!(found.pypi.is_empty());
    let (reason, at) = skipped(&found, "core").unwrap();
    assert!(reason.contains(">=3.11,<3.12") && reason.contains("3.10.*"), "{reason}");
    assert_eq!(at.file, "repo/tools/app/app/__init__.py");

    let dir = repository("setup(name='app', install_requires=['core'])\n", "");
    assert!(run_in(dir.path().into(), vec![path("app", "repo/tools/app")], &old).is_err(), "a declared need is a problem");
}

#[test]
fn ignored_files_are_reported_once_per_source() {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in [(".gitignore", "generated/\n"), ("a.py", "")] {
        std::fs::write(dir.path().join(name), text).unwrap();
    }
    let subjects = |use_gitignore: bool| -> Vec<String> {
        tree::collect(dir.path(), use_gitignore).unwrap().tree_notes.into_iter().map(|n| n.subject).collect()
    };
    assert_eq!(subjects(true), [".gitignore"]);
    assert!(subjects(false).is_empty(), "everything in a checkout is tracked");
}

#[test]
fn conda_sources_are_scanned_too() {
    let conda = [PYTHON, ("robot", "{ path = \"robot\" }")];
    assert!(added(&run(vec![], &conda).unwrap()).contains(&("wandb", "")));
}

#[test]
fn failures_are_problems() {
    assert!(run(vec![path("robot", "absent")], &[PYTHON]).is_err());
    let problem = run(vec![path("robot", "broken")], &[PYTHON]).unwrap_err();
    assert_eq!(problem.at.unwrap().file, "broken/pyproject.toml");
    assert!(run(vec![path("robot", "robot")], &[]).is_err(), "the Python version is unknown");
}

#[test]
fn without_sources_there_is_nothing_to_do() {
    assert_eq!(run(vec![], &[]).unwrap(), Additions::default());
}
