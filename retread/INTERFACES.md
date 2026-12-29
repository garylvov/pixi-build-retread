# Module interfaces

`src/types.rs` is the contract. A module may use another module only through the functions below. Design: `../docs/DESIGN.md`.

| File | Function | Does |
|---|---|---|
| `intent.rs` | `load(manifest: &Path) -> Result<Workspace>` | reads pixi.retread.toml, merges features per environment, keeps line numbers |
| `detect.rs`, `detect/*` | `detect(ws: &Workspace, env: &Environment, store: &Store) -> Result<Additions>` | imports, requirements files, subpackages of every path and git dependency |
| `facts.rs`, `facts.toml` | `apply(env: &Environment, found: &Additions, files: &dyn Fn(&str) -> Result<Vec<String>>) -> Result<Additions>` | known-facts table and minimum versions |
| `resolve.rs`, `resolve/*` | `resolve(ws: &Workspace, env: &Environment, add: &Additions, held: &[LockedPackage], uv: &Tool, store: &Store) -> Result<Resolution>` | at most `MAX_SOLVES` uv solves, each started from the versions in `held` |
| `lockfile.rs` | `input_key(ws, env, store) -> Result<String>`, `read(ws, env) -> Result<Option<EnvironmentLock>>`, `write(ws, &EnvironmentLock) -> Result<()>` | committed lock |
| `store.rs`, `store/*` | `Store::open(ws_root: &Path) -> Result<Store>`, `store.checkout(url, rev) -> Result<Checkout>`, `store.cached(kind, key, build) -> Result<PathBuf>`, `store.scratch() -> Result<TempDir>`, `store.describe() -> Vec<String>` | content store, storage detection, budget |
| `tools.rs` | `uv() -> Result<Tool>`, `pixi() -> Result<Tool>`; `Tool { path, version }` | finds a tool and checks its minimum version |
| `emit.rs` | `write(ws: &Workspace, locks: &[EnvironmentLock]) -> Result<PathBuf>` | generated full manifest `.retread/pixi.toml` |
| `compile.rs`, `compile_project.py` | `requirement(&Compiled, Option<&Requirement>) -> Requirement`, `write(retread: &Path, all) -> Result<()>` | projects in `.retread/build/` that compile the real ones once torch is installed |
| `issues.rs` | `collect(&[EnvironmentReport], &[Box<Problem>]) -> Vec<Issue>`, `of_decision(&Decision) -> Option<Issue>`, `json(&[Issue]) -> String`, `text(&[Issue]) -> String` | one record per warning or error, for `.retread/issues.json` and the terminal |
| `conda.rs` | `locked(text) -> BTreeMap<String, Vec<Package>>` | the conda packages of each environment in a pixi.lock, with the hashes of their files |
| `report.rs` | `text(storage, reports, issues, not_generated) -> String`, `json(..)` with the same arguments, `log(environment, report) -> String`, `explain(ws, locks, package) -> String` | the terminal and `.retread/log/<environment>.txt` |
| `install.rs` | `lock_glibc(ws, store, newer) -> Result<()>`, `install(ws, store, name) -> Result<()>`, `run(ws, store, name, command)`, `test(ws, store, name) -> Result<bool>` with `test_environment.py` | installs from the lock, and gives the environment's Python a newer glibc where the machine's is older than declared |
| `progress.rs` | `say(text)`, `step(what) -> Step`, `output(command, step, look) -> (ExitStatus, String)`, `follow(child, step, file, look) -> ExitStatus` | every message while something runs; `compile_project.py` and `test_environment.py` report through the file in `RETREAD_PROGRESS` |
| `tested.rs` | `remember(ws, name, failure)`, `tell(ws, name)` | keeps in `.retread/tested.json` which NVIDIA drivers an environment's lock worked or failed with, and warns |
| `main.rs` | `retread lock`, `install`, `run`, `check`, `explain`; arguments in `USAGE` | runs environments in parallel |

`Checkout { path: PathBuf, commit: String }`.

## Rules measured on uv and pixi (2026-12-25)

- A uv override for all packages replaces extras and markers and cancels every limit on the package. A dropped limit is
  therefore a scoped override (`{ package = { name = "isaacsim-kernel" }, dependencies = ["numpy"] }`, uv 0.13.10), which
  replaces only what that package asks for: uv itself keeps the other limits, and selects older releases if need be. Scoped
  overrides cannot state a source, so a package with an index of its own still gets an override for all packages, with extras
  and markers restored and the limits that did not lose.
- pixi 0.86 has only overrides for all packages. It gets the version uv selected as the override. `pypi-constraints` has
  the version of every other package too: pixi solves again, and without them it took newer releases than uv in 10 of 21
  environments.
- uv reads the metadata of one wheel per release, the first by name, whatever its platform. For isaacsim-core 5.1 that is
  the aarch64 wheel, which asks for other versions than the x86_64 one; for open3d the macOS wheel, which does not ask for
  ipywidgets. So after every solve `misread` compares the lock with the metadata of the wheels that are installed, and
  states the right requirements to uv (`dependency-metadata`) where they differ.
- pixi selects the conda packages first and pins PyPI to what they contain. So `take_from_conda` asks pixi for the
  conda part alone before uv solves, and uv gets those versions as fixed. It asks again when uv had to take a package from
  conda that it cannot build. Which PyPI packages a conda file brings comes from the
  mapping entry of that file, as in pixi. The table by name is only a first guess: it calls nsight-compute `pip`.
  Each lock is saved as soon as its environment needs no further solve, so an interrupted run keeps what it has.
- A project of the same source that only an import asks for is left out when it cannot load in the environment (importing it
  needs a module such as isaaclab that only the user chooses), or when it has native code and does not build.
- Compiled packages that state no requirements at all on PyPI can still have some: pyarrow 26 refuses numpy 1 when it is loaded.
  `add_unstated` takes the limits on selected packages from the same release on conda-forge. If conda-forge does not have the
  release yet, only the lower limits of the one before it count. They can be relaxed like any other limit.
- `clashes` compares the code files of all selected wheels by the list at the end of each archive, read with range requests
  (`resolve/files.rs`). `settle_clashes` settles what pixi.retread.toml leaves open: of two variants of
  one release the one that pixi.retread.toml names stays, else the one that has all code of the other, and for different releases older ones are tried that need only one of the
  packages. No limit is given up for it. What stays is the warning `files-clash`.
- Every test build goes through `Store::run_build`, which bounds the compilers of all builds together by the workers.
- A release with source only is test-built (`leave_unbuilt`), because its metadata does not say that a C library is missing.
  What does not build is left out with a warning, unless pixi.retread.toml names it or conda brings a package of that name.
- A project of pixi.retread.toml that states no build system (no `[build-system]`, setup.cfg or setup.py) and does not build is not
  installed, as in uv. Its direct dependencies stand in for it (`Additions::not_installed`, `Resolution::stand_in`), with a
  warning. The solver still sees the project, so its limits can be relaxed like those of any other.
- The log names every module that a folder on `sys.path` provides, and the projects inside a project, whose files are not read.
- torchvision and torchaudio come from the index of torch, also when only another package asks for them
  (`facts::companions`). PyPI has them for one CUDA version.
- Compare every selected package's wheels with the declared glibc of the platform. No match is a `Problem` that names the
  glibc needed and the platform line to change. (Isaac Sim 5.1 needs 2.35; with 2.34 pixi silently read Windows metadata.)
- pixi solves conda first and does not tell it the PyPI limits. So an environment with a conda package that has Python code
  gets `constraints` with the limits of the PyPI entries of pixi.retread.toml. They only hold for packages conda needs anyway. The
  exact versions of uv would be too strict: conda-forge's cloudpickle 3.1.3 needs Python 3.11, that of PyPI does not.
- Source-only on PyPI and the same version on conda-forge: take it from conda (`TakenFromConda`), unless the conda package
  depends on a package that the environment has from PyPI. Example: flatdict 4.0.1 is taken; sentence-transformers 2.2.2 is
  not, because conda's brings its own torch.
- pip comes from PyPI, never from conda: conda pip brings `wheel` and with it a `packaging` that conflicts with Isaac Sim.
- A conflict of uv proves that the limits it names cannot all stay. `Search::run` in `resolve.rs` therefore keeps a list of
  conflicts and always solves next with the smallest set of dropped limits that has one of each. Ties: more exact pins
  dropped, then the order of names and texts.
- `no-sources-package` of uv drops the whole `tool.uv.sources` entry of that package in every project, also a git or path
  source and also one of the generated project. `no-sources` does so for every package. So `resolve/sources.rs` lists only
  packages that dependencies give nothing but an index. Read in the source of uv 0.13.10, not measured.
- pixi has no such setting. An override without an index replaces the index that a dependency names, so every ignored one
  becomes an override in the lock.
- Two different indexes for one package are an error in uv, also when the project itself states one. An override of the
  package settles it.
- Python files outside every project of a source on disk (`scripts/train.py`) belong to an environment when they import one of
  its projects from the same source. Then their imports count like those of a project. All others are one line in the lock.
- pixi platform tables use `subdir`; `platform` is deprecated.
