# Design of retread

How retread works inside. How to use it: `USAGE.md`. Modules: `../retread/INTERFACES.md`. Minimum versions:
`../retread/src/facts.toml`.

## Rules

1. The top-level `pixi.retread.toml` is the highest authority. Its entries are never relaxed, dropped or reordered.
2. Detection is on by default for every path, git and pack dependency.
3. No hidden failures. Every fallback, skip, drop or relaxation is an error or a line in the report. Nothing important is
   logged only at debug level.
4. The committed lock is checked before anything else. Valid: no network, no uv. Broken: an error.
5. One of each: one relaxation routine, one cache, one report, one table of known facts.

## Steps

Facts are collected first, then everything is solved once.

1. `intent` reads pixi.retread.toml.
2. `detect` reads the whole source of every path and git dependency: imports, requirements, neighbour projects, `sys.path`.
3. `facts` adds the known-facts table: PyTorch builds for a CUDA version, minimum tool versions.
4. pixi solves the conda part alone. What conda brings is read from its lock, and the PyPI names of each file are looked up
   by the hash of the file, as pixi does. uv gets these packages as fixed.
5. `resolve` lets uv solve the PyPI part. Each conflict it reports rules out sets of limits; the smallest set that is left is
   dropped next, and only for the package that asks for it. Of two equal sets, what a project named in `pixi.retread.toml` states
   itself stays, and what something deeper states goes. Then it checks the answer against reality: the metadata inside
   the wheels that are really installed, and a test build of releases with source only.
6. `emit` writes `.retread/pixi.toml` with uv's exact versions as `pypi-constraints`, and pixi writes `.retread/pixi.lock`.
7. `lock` and `report` write `.retread/lock/<environment>.toml`, `.retread/log/<environment>.txt` and `.retread/issues.json`.

Steps 4 and 5 repeat only when uv has to take a package from conda that it cannot build, or when conda breaks a limit.

## Projects that compile against torch

pixi asks a project for its dependencies before it installs PyPI's torch, so a setup.py that imports torch cannot answer. For each such
project `compile` writes a small one to `.retread/build/`. Its pyproject.toml states the dependencies that detection read, and its
build backend (`compile_project.py`) fetches the real source and compiles it. The generated manifest lists it under
`no-build-isolation`, so pixi builds it after everything else, with torch present.

The backend needs nothing of retread, so pixi alone can install from the lock. It sets what such projects expect of the machine: `CUDA_HOME`,
the GPU architectures that this torch was built for, the headers in torch's own CUDA packages, folders such as `/usr/include/eigen3`
in the environment, and C++17 for nvcc when the project asks for an older standard than torch's headers allow. The source is not
changed. The wheel is cached by the source, the versions of what it needs, the headers, the compilers and the architectures.

## What is left out, and how it is told

Everything here is a warning in `.retread/issues.json` and in the log of the environment.

| Case | What happens |
|---|---|
| Two variants of a package with the same files, in different versions, such as opencv-python and opencv-python-headless | one stays, within the limits stated for both |
| Two packages of different releases overwrite each other's files, such as mujoco 3.12 and mujoco-core 4.1 | another release of one is used, without a limit that forbids it; if none fits, both stay with a warning |
| A limit asks for a release that has only source and does not build | the limit is dropped, and another release is tried once |
| A package that pixi.retread.toml does not name has no file for the platform, or has only source that does not build | left out |
| A neighbour project that only an import asks for does not build, or cannot load without something only the user can choose | left out |
| A neighbour project that only an import asks for does not compile against torch, which shows when it is installed | a stand-in is installed that raises the compiler's errors when it is imported; `retread install` warns |
| A project of pixi.retread.toml states no build system and does not build | its dependencies are installed, not the project |
| A package that pixi.retread.toml names cannot be installed | error |

Whether a release builds can only be tried on the same CPU type. An ARM computer that locks for x86 does not try it, so such a failure shows at
installation.

Not seen by any solver: a library that needs another version than its metadata says. The import check after an install
(`retread test`) finds those. The remedy is a limit in pixi.retread.toml, because the metadata is wrong at its source.

A C library that a wheel loads and neither brings nor states is not in any metadata either, so only an import can show it. `retread
test` repeats the failed import with a Python audit hook on `ctypes.dlopen` and reads the names in the error. Candidates on conda-forge
are packages with a name like that of the library, and what conda-forge's own build of the same Python package depends on. A name
proves nothing: the library has to be in the list of files of the package, which is read from the `info-` part of the `.conda` file
without downloading the rest. The result is an input of the next lock, for the environments that have the package.

## Parallel work

| Level | Runs in parallel | Limit |
|---|---|---|
| Environments | one solve each, independent | CPUs and memory budget |
| Sources | git checkout and import scan, once per commit, shared by all environments | network |
| Builds | one per distinct wheel or pack, shared by all environments | memory budget |
| Cluster | one CPU task per environment for install and import tests | job limits |

- Identical work is keyed by content and done once: six Isaac Sim 5.1 environments scan and build shared sources once.
- One environment per group of indexes starts first and fills uv's metadata cache; the rest of the group then starts warm.
- One process owns the budget. No cross-process leases.

## Caching

| Cache | Key | Kept where |
|---|---|---|
| Committed lock | hash of the inputs of one environment | the repository |
| uv's own cache | uv's | persistent cache directory |
| Content store: checkouts, scan results, built wheels, packs | sha256 of the inputs and the builder version | persistent cache directory |

No key contains a path, host name, time or unrelated environment. Publish is write to a temporary name, then rename.

## Fast storage, automatic

1. Read the filesystem type of the cache, the environment and each scratch candidate (`statfs`, longest matching mount).
2. Network (NFS, Lustre, GPFS, BeeGFS, Ceph, Weka): work on local scratch, then copy back verified results.
   Local disk: work in place.
3. Unknown type: a short timed test of small-file writes decides, and the report says so.
4. RAM disk: only when the size from the lock fits the memory limit of the job with a margin.
5. The choice, the reason and the free space are printed once. Not enough space is an error before work starts.

## Report

One line per environment (state, seconds, packages, detected, relaxed), then the warnings and errors. Every decision with its
place is in `.retread/log/<environment>.txt`:

    ENV            RESULT     TIME    PACKAGES  DETECTED  RELAXED
    gpu            unchanged  0.1s    42        0         0
    simulation     resolved   18.4s   311       6         2
    training       FAILED     9.0s

    simulation   relaxed   numpy: scipy asked <1.28, using 2.2.6 (pixi.retread.toml line 41 wins)
    training     FAILED    <what>, <which two requirements>, <file and line>, <what to change>

The same data is written as JSON with `--json`. Any failed environment gives a non-zero exit code; the others still finish.
The numbers above are an illustration, not measurements.
