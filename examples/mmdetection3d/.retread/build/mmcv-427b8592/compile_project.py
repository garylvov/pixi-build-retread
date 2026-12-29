"""Compiles a project with the packages of the environment. Written by retread; source.json says what to compile.

pixi reads the dependencies of a project before torch is installed, so a setup.py that imports torch cannot tell them. The
pyproject.toml beside this file states them. The project itself is compiled at the end of the installation. Its wheel is kept, because a
compilation takes minutes.
"""
import base64, csv, hashlib, io, json, os, pathlib, platform, re, shutil, subprocess, sys, sysconfig, tempfile, time, zipfile
from importlib import metadata

HERE = pathlib.Path(__file__).resolve().parent
# What nvcc takes for a large file of a torch extension. 16 at once did not fit into 64 GB with Sage and BEHAVIOR-1K.
MEMORY_OF_A_COMPILER = 6 << 30
# How often retread hears how far a compilation is, and how much of the end of its output is read for that.
LOOK_S = 5
LAST_OUTPUT = 1 << 18


def say(text):
    print(f"retread: {text}", file=sys.stderr, flush=True)
    progress("", text)


def progress(name, text):
    """Tell retread, which waits for pixi, because pixi shows nothing of a build until it fails. Without a name the text is shown as it is."""
    if file := os.environ.get("RETREAD_PROGRESS"):
        with open(file, "a") as out:
            out.write(f"{name}\t{text}\n")


def git(folder, *arguments):
    return subprocess.run(["git", *arguments], cwd=folder, check=True, stdout=subprocess.PIPE, text=True).stdout


def fetch(source, folder):
    """The commit, with the submodules that the project needs."""
    folder.mkdir()
    git(folder, "init", "-q")
    git(folder, "remote", "add", "origin", source["git"])
    try:
        git(folder, "fetch", "-q", "--depth", "1", "origin", source["rev"])
    except subprocess.CalledProcessError:
        # Some servers refuse to serve a commit by its id.
        git(folder, "fetch", "-q", "--tags", "origin")
    git(folder, "checkout", "-q", "--detach", source["rev"])
    if (folder / ".gitmodules").is_file():
        paths = [line.split(" ", 1)[1] for line in git(folder, "config", "-f", ".gitmodules", "--get-regexp", r"\.path$").splitlines()]
        around = [path for path in paths if (source["subdirectory"] + "/").startswith(path + "/")]
        git(folder, "submodule", "update", "-q", "--init", "--recursive", "--", *(around or paths))


def architectures():
    """The GPU architectures that this torch was built for. The compiler of conda-forge asks for others too, which torch refuses."""
    import torch

    names = [flag[3:] for flag in torch._C._cuda_getArchFlags().split() if flag.startswith("sm_")]
    known = [f"{name[:-1]}.{name[-1]}" for name in names if name.isdigit()]
    given = os.environ.get("TORCH_CUDA_ARCH_LIST", "").replace(" ", ";").split(";")
    return [entry for entry in given if entry.split("+")[0] in known] or known


def settings(source):
    """Environment variables for the compilation."""
    prefix = pathlib.Path(sys.prefix)
    out = {"PATH": os.pathsep.join([str(prefix / "bin"), os.environ.get("PATH", "")]), "SETUPTOOLS_SCM_PRETEND_VERSION": source["version"]}
    if "MAX_JOBS" not in os.environ:
        out["MAX_JOBS"] = str(max(1, min(len(os.sched_getaffinity(0)), free_memory() // MEMORY_OF_A_COMPILER)))
    headers = [prefix / "include" / name for name in source["headers"]]
    if source["cuda"]:
        # The headers of torch include those of CUDA's libraries, and PyPI's torch brings them in these packages.
        headers += sorted(pathlib.Path(sysconfig.get_path("purelib"), "nvidia").glob("*/include"))
    # The compiler looks here after every folder that the project names.
    given = [folder for folder in [os.environ.get("CPATH")] if folder]
    if found := given + [str(folder) for folder in headers if folder.is_dir()]:
        out["CPATH"] = os.pathsep.join(found)
    if source["newer_standard"]:
        # nvcc uses the last standard it is given.
        out["NVCC_APPEND_FLAGS"] = " ".join([os.environ.get("NVCC_APPEND_FLAGS", ""), "-std=c++17"]).strip()
    if source["cuda"]:
        out["CUDA_HOME"] = str(prefix)
        # Many projects compile without CUDA, and do not say so, when the computer has no GPU. This is their common switch.
        out["FORCE_CUDA"] = "1"
        out["TORCH_CUDA_ARCH_LIST"] = ";".join(architectures())
        for folder in prefix.glob("targets/*/include"):
            out["CUDA_INC_PATH"] = str(folder)
    return out


def version_of(program):
    path = shutil.which(program)
    return subprocess.run([path, "--version"], stdout=subprocess.PIPE, text=True).stdout if path else "none"


def key(source, variables):
    """Everything that decides what the wheel holds."""
    packages = sorted(f"{d.metadata['Name']} {d.version}" for d in metadata.distributions() if d.metadata["Name"] in source["needs"])
    compilers = [version_of(os.environ.get("CXX", "c++")), version_of("nvcc") if source["cuda"] else ""]
    folders = [pathlib.Path(sys.prefix, "include", name) for name in source["headers"]]
    headers = sorted(f"{path.relative_to(sys.prefix)} {path.stat().st_size}" for folder in folders for path in folder.rglob("*") if path.is_file())
    parts = [source, packages, headers, compilers, variables.get("TORCH_CUDA_ARCH_LIST"), sys.version, platform.machine(), pathlib.Path(__file__).read_text()]
    return hashlib.sha256(json.dumps(parts, sort_keys=True).encode()).hexdigest()


def as_locked(wheel, source, folder):
    """The wheel with the version that the lock states. A project without a literal version builds as another one."""
    name, version, tags = re.fullmatch(r"([^-]+)-([^-]+)((?:-[^-]+){3,4})\.whl", wheel.name).groups()
    if version == source["version"]:
        return wheel
    say(f"it calls itself version {version}, and the lock has {source['version']}")
    out = folder / f"{name}-{source['version']}{tags}.whl"
    old, new = f"{name}-{version}.dist-info/", f"{name}-{source['version']}.dist-info/"
    records = []
    with zipfile.ZipFile(wheel) as read, zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as write:
        for entry in read.infolist():
            if entry.filename == old + "RECORD" or entry.is_dir():
                continue
            data = read.read(entry)
            if entry.filename == old + "METADATA":
                data = re.sub(rb"(?m)^Version: .*$", b"Version: " + source["version"].encode(), data, count=1)
            entry.filename = entry.filename.replace(old, new, 1)
            write.writestr(entry, data)
            digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest()).rstrip(b"=").decode()
            records.append((entry.filename, f"sha256={digest}", len(data)))
        text = io.StringIO()
        csv.writer(text, lineterminator="\n").writerows([*records, (new + "RECORD", "", "")])
        write.writestr(new + "RECORD", text.getvalue())
    return out


def copy(source, folder):
    """The folder of the workspace. A build writes into its folder, and the user's stays as it is. Returns a digest of the files."""
    ignored = shutil.ignore_patterns(".git", ".pixi", ".retread", ".venv", "build", "dist", "*.egg-info", "__pycache__")
    shutil.copytree(HERE / source["path"], folder, ignore=ignored, symlinks=True)
    digest = hashlib.sha256()
    for path in sorted(path for path in folder.rglob("*") if path.is_file()):
        content = hashlib.sha256(path.read_bytes()).hexdigest()
        digest.update(f"{path.relative_to(folder)} {content}\n".encode())
    return digest.hexdigest()


class DoesNotCompile(Exception):
    """Holds the output of the compilation."""


def stand_in(source, output, folder):
    """A wheel for a project that nobody named and that does not compile. Its modules say why when they are imported."""
    lines = list(dict.fromkeys(line.strip() for line in output.replace(f"{folder / 'source'}{os.sep}", "").splitlines()))
    # What Python prints after an error of the compiler only repeats that there was one.
    errors = [line for line in lines if " error: " in line] or [line for line in lines if "Error: " in line]
    with_versions = ", ".join(f"{name} {metadata.version(name)}" for name in source["needs"])
    text = "\n".join([f"{source['name']} does not compile with {with_versions}, so {', '.join(source['optional'])} cannot be imported.", *(line[:300] for line in errors[:8]),
                      f"To make this an error of the installation, name {source['name']} in pixi.retread.toml."]) + "\n"
    info = f"{re.sub('[-_.]+', '_', source['name'])}-{source['version']}.dist-info"
    files = {f"{module}.py": f"raise ImportError({text!r})\n" for module in source["optional"]}
    files[f"{info}/METADATA"] = f"Metadata-Version: 2.1\nName: {source['name']}\nVersion: {source['version']}\n"
    files[f"{info}/WHEEL"] = "Wheel-Version: 1.0\nGenerator: retread\nRoot-Is-Purelib: true\nTag: py3-none-any\n"
    files[f"{info}/retread-not-compiled.txt"] = text
    wheel = folder / f"{info.removesuffix('.dist-info')}-py3-none-any.whl"
    with zipfile.ZipFile(wheel, "w") as write:
        for name, content in files.items():
            write.writestr(name, content)
        write.writestr(f"{info}/RECORD", "".join(f"{name},,\n" for name in [*files, f"{info}/RECORD"]))
    return wheel


def free_memory():
    """Bytes that this job can still take: what the computer has, or less when a cluster or container limits the job."""
    free = [int(re.search(r"^MemAvailable: +(\d+)", pathlib.Path("/proc/meminfo").read_text(), re.M).group(1)) << 10]
    for line in pathlib.Path("/proc/self/cgroup").read_text().splitlines():
        _, controllers, group = line.split(":", 2)
        if controllers and "memory" not in controllers.split(","):
            continue
        top = pathlib.Path("/sys/fs/cgroup/memory" if controllers else "/sys/fs/cgroup")
        limit, used, cache = ("memory.limit_in_bytes", "memory.usage_in_bytes", "total_cache") if controllers else ("memory.max", "memory.current", "file")
        folder = top / group.lstrip("/")
        # The limit of a cluster job is often on a folder above that of its processes.
        for folder in [folder, *(parent for parent in folder.parents if parent.is_relative_to(top))]:
            try:
                stat = dict(entry.split() for entry in (folder / "memory.stat").read_text().splitlines())
                # The system gives up cached files, but not those on a RAM disk.
                cached = int(stat[cache]) - int(stat["total_shmem" if controllers else "shmem"])
                free.append(int((folder / limit).read_text()) - int((folder / used).read_text()) + cached)
            except (OSError, KeyError, ValueError):
                continue
    return max(0, min(free))


def killed_for_memory():
    """How many processes of this job the system has killed because the memory ran out. 0 when it does not tell."""
    for line in pathlib.Path("/proc/self/cgroup").read_text().splitlines():
        _, controllers, group = line.split(":", 2)
        file = f"/sys/fs/cgroup{group}/memory.events" if not controllers else f"/sys/fs/cgroup/memory{group}/memory.oom_control"
        if not controllers or "memory" in controllers.split(","):
            try:
                return int(re.search(r"^oom_kill (\d+)", pathlib.Path(file).read_text(), re.M).group(1))
            except (OSError, AttributeError):
                continue
    return 0


def output_file(source, folder):
    """Where all that the compilation prints goes: .retread/output/ENVIRONMENT, or the temporary folder without retread."""
    if kept := os.environ.get("RETREAD_OUTPUT"):
        try:
            os.makedirs(kept, exist_ok=True)
            pathlib.Path(kept, ".gitignore").write_text("*\n")
            return pathlib.Path(kept, f"compile-{source['name']}.log")
        except OSError as error:
            say(f"cannot keep the output of the compilation: {error}")
    return folder / "output.log"


def how_far(output, project):
    """What ninja or make says last, or else the number of compiled files."""
    with open(output, "rb") as read:
        read.seek(max(0, output.stat().st_size - LAST_OUTPUT))
        last = read.read().decode(errors="replace")
    if steps := re.findall(r"^\[(\d+)/(\d+)\]", last, re.M):
        return f"{steps[-1][0]} of {steps[-1][1]} files"
    if percent := re.findall(r"^\[ *(\d+%)\]", last, re.M):
        return percent[-1]
    return f"{sum(1 for _ in project.rglob('*.o'))} files compiled"


def compile_wheel(source, variables, folder):
    begun = time.monotonic()
    progress(source["name"], "downloads the source" if "git" in source else "starts")
    if "git" in source:
        fetch(source, folder / "source")
    project = folder / "source" / source["subdirectory"]
    (folder / "wheel").mkdir()
    build = "import sys; sys.path.insert(0, '.'); from setuptools import build_meta; build_meta.build_wheel(sys.argv[1])"
    output = output_file(source, folder)
    say(f"compiles {source['name']} with {', '.join(source['needs'])} of the environment, all it prints: {output}")

    def run(**more):
        before = killed_for_memory()
        with open(output, "ab") as out:
            started = subprocess.Popen([sys.executable, "-c", build, str(folder / "wheel")], cwd=project, env={**os.environ, **more}, stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT)
            while True:
                progress(source["name"], how_far(output, project))
                try:
                    code = started.wait(timeout=LOOK_S)
                    break
                except subprocess.TimeoutExpired:
                    continue
        return code, code != 0 and killed_for_memory() > before

    output.write_text(f"{variables}\n")
    code, no_memory = run()
    if no_memory:
        # The compiler that was killed prints nothing.
        say(f"the memory ran out while {source['name']} compiled, so it is tried again with one file at a time")
        code, no_memory = run(MAX_JOBS="1", NVCC_APPEND_FLAGS=f"{os.environ.get('NVCC_APPEND_FLAGS', '')} --threads=1".strip())
    if code:
        text = output.read_text(errors="replace")
        if no_memory:
            text += "\nError: the memory ran out, also with one file at a time; install on a computer with more memory\n"
        # pixi shows this only when the build fails as a whole.
        print(text, file=sys.stderr, flush=True)
        raise DoesNotCompile(text)
    warnings = len(re.findall(r"\bwarning\b[^:\n]{0,20}:", output.read_text(errors="replace")))
    say(f"{source['name']} is compiled, {(time.monotonic() - begun) / 60:.1f} min, {warnings} warnings of the compilers")
    [wheel] = (folder / "wheel").glob("*.whl")
    return as_locked(wheel, source, folder)


def get_requires_for_build_wheel(config_settings=None):
    return []


def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
    source = json.loads((HERE / "source.json").read_text())
    variables = settings(source)
    os.environ.update(variables)
    with tempfile.TemporaryDirectory(prefix="retread-compile-") as directory:
        if "path" in source:
            source["files"] = copy(source, pathlib.Path(directory, "source"))
        home = pathlib.Path(os.environ.get("XDG_CACHE_HOME") or pathlib.Path.home() / ".cache")
        cache = home / "retread" / "compiled" / key(source, variables)
        kept = next(iter(cache.glob("*.whl")), None)
        if kept is None:
            try:
                wheel = compile_wheel(source, variables, pathlib.Path(directory))
            except DoesNotCompile as failure:
                say(f"{source['name']} does not compile")
                if not source["optional"]:
                    raise SystemExit(f"{source['name']} does not compile, see above") from None
                # Not kept in the cache: another machine or a later try can do better.
                wheel = stand_in(source, str(failure), pathlib.Path(directory))
                shutil.copyfile(wheel, pathlib.Path(wheel_directory, wheel.name))
                return wheel.name
            finally:
                progress(source["name"], "")
            cache.mkdir(parents=True, exist_ok=True)
            # In two steps, because another installation can compile the same.
            partial = cache / f"{wheel.name}.{os.getpid()}"
            shutil.copyfile(wheel, partial)
            kept = cache / wheel.name
            partial.replace(kept)
        else:
            say(f"{source['name']} was compiled before with the same packages, so that is used")
        shutil.copyfile(kept, pathlib.Path(wheel_directory, kept.name))
    return kept.name
