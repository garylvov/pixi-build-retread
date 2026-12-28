# retread

One lock for conda and PyPI, from a short `pixi.retread.toml`. retread finds what your code imports, solves every environment with uv,
loosens limits only where nothing else fits, and tells you what it did. Your `pixi.retread.toml` always wins.

Linux, x86 or ARM. The package brings uv, and a pixi of its own:

    pixi global install --channel https://prefix.dev/garylvov --channel conda-forge retread

```toml
# pixi.retread.toml, in the syntax of pixi.toml
[workspace]
channels = ["conda-forge"]
platforms = [{ subdir = "linux-64", glibc = "2.35", cuda = "12" }]

[dependencies]
python = "3.12.*"

[pypi-dependencies]
my-project = { path = ".", editable = true }
torch = "==2.10.0"
```

    retread lock                              # find, solve, write .retread/ (commit it)
    retread run --env default python train.py # install if needed, then run
    retread test --env default                # imports, import order, GPU driver, your smoke tests

- **Fast:** nothing is solved twice. Only environments whose inputs changed are solved again.
- **Old machines:** if the machine's glibc is older than you declare, Python gets a newer one. No root, no container.
- **No silent failures:** warnings are in `.retread/issues.json`, every decision is in `.retread/log/`.
- **Research repositories:** an `environment.yml` is read, and CUDA extensions are compiled against your torch.

Examples, with what retread wrote for them in `.retread/`: [small](examples/small/pixi.retread.toml),
[nine robotics projects](examples/robotics/pixi.retread.toml), [FoundationPose](examples/foundationpose/pixi.retread.toml),
[openfold](examples/openfold/pixi.retread.toml), [openpi](examples/openpi/pixi.retread.toml), [curobo](examples/curobo/pixi.retread.toml),
[mmdetection3d](examples/mmdetection3d/pixi.retread.toml), [Sage](examples/sage/pixi.retread.toml),
[RoboGen](examples/robogen/pixi.retread.toml), [BEHAVIOR-1K](examples/behavior-1k/pixi.retread.toml) (needs its own data to run),
[Isaac Sim 5.1](examples/isaac-sim/pixi.retread.toml) with the NVIDIA drivers it was tested on.
Not solved yet, because a server it needs is down: [gaussian-splatting](examples/gaussian-splatting/pixi.retread.toml).
More: [using it](docs/USAGE.md), [how it works](docs/DESIGN.md).
