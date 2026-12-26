# retread

One lock for conda and PyPI, from a short `pixi.toml`. retread finds what your code imports, solves every environment with uv,
loosens limits only where nothing else fits, and tells you what it did. Your `pixi.toml` always wins.

Linux, uv 0.13.10 or newer, pixi 0.86.0 or newer.

    cargo install --path retread    # in a clone of this repository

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

    retread lock                              # find, solve, write .retread/ (commit it)
    retread run --env default python train.py # install if needed, then run
    retread test --env default                # imports, import order, GPU driver, your smoke tests

- **Fast:** nothing is solved twice. Only environments whose inputs changed are solved again.
- **Old machines:** if the machine's glibc is older than you declare, Python gets a newer one. No root, no container.
- **No silent failures:** warnings are in `.retread/issues.json`, every decision is in `.retread/log/`.

More: [an example](example/pixi.toml), [using it](docs/USAGE.md), [how it works](docs/DESIGN.md).
