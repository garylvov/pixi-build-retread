# Using retread

The short version is in `../README.md`, how it works inside in `DESIGN.md`.

## Commands

    retread lock [--env NAME]... [--json] [--manifest PATH]   resolve what changed, then check it with pixi lock
    retread lock --upgrade [PACKAGE]                          also solve again for newer versions
    retread install --env NAME... [--manifest PATH]           install from the lock; nothing is solved
    retread run --env NAME [--manifest PATH] COMMAND...       install if needed, then run a command in the environment
    retread test --env NAME... [--manifest PATH]              install if needed, then test the environment on this machine
    retread check [--json]                                    fail if a lock is missing or out of date; no network
    retread explain PACKAGE                                   say from the locks why a package is there

A solve starts from the versions in the committed lock of the environment, so a change to one entry does not move unrelated
packages. The same holds for a lock that an older retread wrote. An environment without a lock starts from another one with the same Python, platforms and indexes: the first in
`pixi.retread.toml` with a committed lock, else the first one solved in this run. `--upgrade` starts from nothing, `--upgrade PACKAGE`
(repeatable) gives up only the version of that package.

If the limits that packages set on each other exclude each other, retread drops as few as possible, and only after uv has
found no solution with them. The warning names what was tried before. Entries of `pixi.retread.toml` are never dropped.

A package that `pixi.retread.toml` does not name and that has no file for a platform is left out there with a warning, and so is one that
has only source and does not build. One that you name is an error. If you name a project that states no build system and does
not build, its dependencies are installed without it, with a warning; run its code from its own folder.

An index that only a dependency names, in its own `tool.uv.sources`, is not used while the normal indexes have a solution.
If they have no fitting release, it is used with a warning. Name the index in `pixi.retread.toml` to choose it yourself. The
repositories and paths that a dependency names are always followed.

## What it prints while it works

Every line on stderr starts with the time since the start. In a log file, a step that takes longer than 5 seconds is named, and
whatever still runs is named again after 30 seconds of silence, with how far it is: which run of uv and what for, how many packages
are in place, how many files are compiled, how many modules are imported, or the last line that uv, pixi or a smoke task printed. On a terminal the same is
in one line at the bottom that is updated.

Warnings do not wait for the end: `retread lock` counts them by kind when an environment is saved, `retread install` and `retread test` name the kinds that
the lock has and show what pixi warns about, and a test names the modules that do not load while it runs. The whole text is in the table of `retread lock` and
`retread check`, and in `.retread/issues.json`.

pixi shows nothing of a compilation that succeeds. retread says when one starts, ends, or is tried again because the memory ran out, and keeps all that the
compilers print in `.retread/output/ENVIRONMENT/compile-PACKAGE.log`, which git ignores.

## Testing an environment

A lock says that versions fit according to their metadata. `retread test` finds what metadata does not say, on the machine it
runs on:

1. Everything that your projects import at module level is there.
2. Every module of every installed package loads, each in a process of its own.
3. Compiled packages load together in the orders that your code imports them. If one order fails, it names the two packages,
   and says whether the other order works.
4. With an NVIDIA GPU: it searches the compiled files of all packages for CUDA, Vulkan, OptiX and EGL, and tries each one that is
   used, in the Python of the environment. That covers any package, but only up to the driver.
5. What your packages have to be able to do, you say as a pixi task. `smoke` runs on every machine, `smoke-gpu` only where a GPU
   is. Each may take 15 minutes:

       [feature.gpu.tasks]
       smoke-gpu = "python -c \"import torch; print(torch.ones(9, device='cuda').sum())\""

Everything runs in a process of its own, so a crash cannot hide. If one crashes instead of failing with an error, the test says
so, with the signal, the library that crashed if there is a crash report, and the line of Python that ran. A crash that needs
real work, such as rendering, only shows with a smoke task.

Two kinds of failed imports are explained and not only shown, for any package:

- **A missing C library.** Some packages load a library that their wheel lacks and their metadata does not state. The test sees which
  one the code asks for, looks for a conda-forge package that has it, by the package's own list of files, and writes the row to
  `.retread/libraries.json`. Then it locks and tests again. Commit that file: `retread lock` reads it, so nobody else has to
  find out again. If your code loads and only a part of a package does not, the test names the library and does not add it. If no
  package is found, it prints the library, and you name the package under `[dependencies]`.
- **Missing data.** Some projects do not load without a folder of data. The test tries the environment variables that the project's code
  reads, with an empty folder. If one makes the import work, the environment `works, and needs data`, and the test names the
  variable and the line that reads it.

No package says which NVIDIA drivers it works with, so retread remembers each test on a GPU in `.retread/tested.json`. Commit that
file. `retread install` and `retread run` then warn if the driver of a computer failed with this lock or was not tested with it,
and name the drivers that work.

It prints the glibc and the GPU driver, because the result depends on them. The results and the whole output of what failed
are in `.retread/test/`, which git ignores.

## Packages in your home folder

Python also loads packages from `~/.local`, where `pip install --user` puts them, and prefers them over those of the
environment. Every environment that retread writes sets `PYTHONNOUSERSITE=1`, so they are not used. Set the variable yourself,
also to an empty value, to choose otherwise.

## Why the file is not called pixi.toml

`pixi.retread.toml` has the syntax of a `pixi.toml` and is short: retread adds the rest. pixi would solve the short file on its
own and give you other packages than the lock, so it has a name that pixi does not look for. Tools that need a pixi manifest
can use the generated one. It also works on a computer without retread, except for the newer glibc on old machines:

    pixi run --frozen --manifest-path .retread/pixi.toml -e ENV COMMAND

To add a package, write it in `pixi.retread.toml` and run `retread lock`.

## glibc

State in `pixi.retread.toml` the glibc that your packages need, not the one of your machine:

    platforms = [{ subdir = "linux-64", glibc = "2.35" }]

On a machine with an older one, `retread install` and `retread run` install a newer glibc from conda-forge (locked in
`.retread/glibc/`) and make the Python of the environment start with it. They print a line when they do. It needs no root and
no container, and other programs keep the machine's glibc. Not covered: programs other than Python that need the newer glibc
themselves, and an environment folder that is later used from a machine with a newer glibc than the installed one. `pixi run`
works too once the environment is installed.

`GLIBCXX_... not found` has another cause: some packages load the machine's old C++ library, and all later ones then get it too. Python
therefore loads the C++ library of the environment first. `retread install` sets both up, so pixi alone does not have them.

Commit `.retread/`. A valid lock is used as it is: no network, no uv.

## Example

Three environments before the first run:

    cpu  = { features = ["cpu"] }
    gpu  = { features = ["gpu"] }          # torch = "==2.10.0"
    training = { features = ["training"] } # isaacsim = "==4.2.0.2"

Three lines of report (an illustration, not measurements):

    ENV   RESULT     TIME   PACKAGES  DETECTED  RELAXED
    cpu   unchanged  0.1s   42        0         0
    gpu   resolved   18.4s  311       6         2
    training  FAILED     9.0s

## Reading the report

The first lines say where the cache and scratch space are and why. Then one row per environment:
`unchanged` (lock was valid), `resolved` (lock rewritten) or `FAILED`.
Below the table are the warnings and the errors, each with its code, the environments it concerns and how to fix it. Warnings are
`import-missing`, `no-file-for-platform`, `build-failed`, `files-clash` (two packages overwrite each
other's files, which no solver sees), `limit-relaxed` and `dependency-index-used`. A failure does not stop the other
environments.

`.retread/issues.json` has the same warnings and errors for all environments, one entry per environment, without times and
in a fixed order. Only `retread lock` writes it; `--json` prints the same list under `issues`. The codes are `Code` in
`../retread/src/types.rs`, the fields are `Issue` in `../retread/src/issues.rs`.

`.retread/log/<environment>.txt` has every decision in plain words, each with its file and line: the code that was read, what
pixi.retread.toml declares, what was found by scanning the code, what the projects declare in their own files, what retread added by itself,
what comes from conda, which limits were dropped, what is imported but has no package,
which imports are files of your own, and what was seen and not added.

## What is read

All Python files and notebooks of every path and git dependency, the requirements files, and `environment.yml`. Hidden folders, build folders and
files that git ignores are not read, unless they are committed. What is read is not always added:

- Added: what the installed projects import, and what scripts outside every project import if they use one of those projects.
- Listed in the log only: imports in tests, docs, examples, benchmarks and notebooks, optional imports, and projects of the same
  repository that nothing needs.

Imports of your own code are recognised in this order: the modules of the project itself, those of the other projects of the
repository (also the parts of a namespace package that several projects share), files beside the importing file, and folders
that the code adds to `sys.path`. The path is worked out from `__file__`, `os.getcwd()`, `os.path` and `pathlib`. If that is not
possible, a module counts as your own when exactly one place in the repository has its name. Code reached this way is read too,
and what it imports is added.

### environment.yml

Used when the project does not state its dependencies itself. A conda entry that is a Python package is taken from PyPI, the others come
from conda. `python`, `pip` and conda's CUDA packages are skipped, because PyPI's torch brings CUDA. An entry that conda-forge lacks is
the warning `package-unavailable`. A file made by `conda env export` lists everything that was once installed, so only the packages
that the code imports are added from it. Its versions are used wherever they fit, because the code once worked with them. They are no limits.

### Other requirements files

retread uses `requirements.txt` and what it includes. From files such as `requirements/dev.txt` it takes only what the code imports, with the
limits stated there. The log lists these files.

### Git repositories in requirements files

They are read like those in `pixi.retread.toml`: their imports and requirements count too. A line without a package name is fine.

### Repositories without a pyproject.toml

Name one like any other dependency. It cannot be installed, but everything it needs is, and a warning says so. Run its code
from its own folder.

### Projects that name folders on another computer

uv refuses a project whose `tool.uv.sources` names a folder that does not exist, such as `/home/somebody/code/lib`. retread then installs what the
project needs, but not the project itself, and a warning says so. A project of that name in the same repository takes the place of the folder.

### Packages that compile against torch

Some setup.py files import torch, so they fail when torch is not installed yet. retread finds them, adds the compilers (nvcc in the
CUDA version of your torch) and has pixi compile them last. Nothing has to be written for that. The first installation takes minutes;
the compiled wheel is kept in `~/.cache/retread/compiled` and used again. The log lists them under "COMPILED".

Some code does not compile with a newer torch, and no choice of versions changes that. If you name the project, the installation fails. If
only an import in some repository asks for it, the rest is installed: `retread install` warns with `not-compiled`, and importing it raises an
error with the compiler's messages.

Some packages publish no files on PyPI that fit your torch: pytorch3d, detectron2, nvdiffrast, tinycudann, fused-ssim,
diff-gaussian-rasterization, flash-attn and mmcv. `pytorch3d = "*"` is enough: retread takes the build for your torch, CUDA and Python from
https://miropsota.github.io/torch_packages_builder, which is not made by the authors of these packages. The log names it. When there is
none, the error lists the versions that have one. An entry with your own source is left as it is.

retread also chooses torchvision, torchaudio and torchcodec that fit your torch, and adds FFmpeg from conda for torchcodec.

Some packages break with a version of another one and do not say so, such as transformers with an old torch. The known cases are the `[[unstated]]`
table in [facts.toml](../retread/src/facts.toml); the log names each one that was applied.

flash-attn and mmcv can also be compiled. When a repository asks for them and no build fits, retread compiles the newest release that its
limits allow, with your torch and CUDA. If you name them yourself, the error has the line to write.

Exit code: 0, or 1 if anything failed, or 2 for wrong usage.
