# retread

`pixi` solves and fixes conda packages first, then hands PyPI packages to `uv`. If a PyPI package needs a different version of a package conda chose, or two PyPI packages pin conflicting versions, the solve fails. You then pin by hand. Projects also import packages they never declare.

`retread` scans the code of path and git dependencies for imports and reads their requirements files and `environment.yml`. It adds missing packages. It then gives conda the PyPI limits and solves again. When nothing else fits, it drops the fewest conflicting limits of dependencies and reports each. It never changes entries in `pixi.retread.toml`.

## Install

`retread` is an alpha release for Linux (x86 and ARM). The conda package brings `uv` and its own `pixi`.

```sh
pixi global install --channel https://prefix.dev/garylvov --channel conda-forge retread
```

## Usage

Write `pixi.retread.toml` in `pixi.toml` syntax:

```toml
[workspace]
channels = ["conda-forge"]
platforms = [{ subdir = "linux-64", glibc = "2.35", cuda = "12" }]

[dependencies]
python = "3.12.*"

[pypi-dependencies]
my-project = { path = ".", editable = true }
torch = "==2.10.0"
```

Commands:

```sh
retread lock                                # scan and solve into .retread/
retread run --env default python train.py   # install if needed, then run
retread test --env default                  # import every module and run smoke tests; report a failing GPU driver
retread explain numpy                       # show why a package is there
```

`retread` re-solves only environments whose inputs changed. If the machine's glibc is older than the declared glibc, Python gets a newer glibc without root or a container. `retread` compiles CUDA extensions against the environment's `torch`.

## Output

Commit `.retread/`:

- `pixi.toml` and `pixi.lock` are ordinary files. `pixi` can install them without `retread`, unless the machine's glibc is too old.
- `issues.json` lists warnings and errors.
- `log/ENVIRONMENT.txt` gives the reason for each package, separating what you declared, what the scan found, what projects declare, and what `retread` added.

## Examples

Each solved example includes its `.retread/` folder: [small](examples/small/pixi.retread.toml), [nine robotics projects](examples/robotics/pixi.retread.toml), [FoundationPose](examples/foundationpose/pixi.retread.toml), [openfold](examples/openfold/pixi.retread.toml), [openpi](examples/openpi/pixi.retread.toml), [curobo](examples/curobo/pixi.retread.toml), [mmdetection3d](examples/mmdetection3d/pixi.retread.toml), [Sage](examples/sage/pixi.retread.toml), [RoboGen](examples/robogen/pixi.retread.toml), [BEHAVIOR-1K](examples/behavior-1k/pixi.retread.toml) (needs its own data to run), and [Isaac Sim 5.1](examples/isaac-sim/pixi.retread.toml) (with the NVIDIA drivers tested). [gaussian-splatting](examples/gaussian-splatting/pixi.retread.toml) has no solve yet because a server it needs is down.

## Docs

See [docs/USAGE.md](docs/USAGE.md) for how to use `retread` and [docs/DESIGN.md](docs/DESIGN.md) for how it works.
