"""Test one installed environment on this machine. `retread test` runs this inside the environment.

Usage: python test_environment.py WORKSPACE ENVIRONMENT OUT.json
1. What the workspace's own projects import at module level has to be there. Imports inside functions, `try` and `if` count as
   optional. Not found is a failure unless retread has reported the module in .retread/issues.json, noted it in the log of the
   environment, or its folder is inside an installed package that adds it when its app starts.
2. Every module of every installed package is imported in a process of its own, so that one crash hides no other. Errors in
   what the own projects need are failures, the rest are warnings.
3. Compiled packages are imported together in the orders that the own code uses. If an order fails, the two packages that do
   not work in it are named.
4. If there is an NVIDIA GPU, the driver interfaces that installed packages use are tried in this Python: CUDA, Vulkan, OptiX and
   EGL. If a package uses CUDA, it has to work.
What a package does with them is not known here. For that, pixi.retread.toml can have a task `smoke` or `smoke-gpu`.
Own projects are the distributions installed from a folder of WORKSPACE. Runs on Python 3.10, so without tomllib.
"""
import ast, concurrent.futures, ctypes, importlib.metadata, importlib.util, json, os, pathlib, re, signal, subprocess, sys, tempfile
from urllib.parse import unquote, urlparse

IMPORT_TIMEOUT_S = 300
PARALLEL_IMPORTS = 8
# How packages reach a GPU: (name, what their compiled files mention). It does not matter which package it is.
GPU_INTERFACES = {"CUDA": "libcuda.so", "Vulkan": "libvulkan.so", "OptiX": "libnvoptix.so", "EGL": "libEGL.so"}
GPU_TIMEOUT_S = 120


def own_projects(workspace):
    """name -> (distribution, folder) of all that was installed from the workspace."""
    out = {}
    for dist in importlib.metadata.distributions():
        text = dist.read_text("direct_url.json")
        url = json.loads(text)["url"] if text else ""
        folder = pathlib.Path(unquote(urlparse(url).path)) if url.startswith("file:") else None
        if folder and folder.is_dir() and folder.resolve().is_relative_to(workspace):
            out[dist.metadata["Name"]] = (dist, folder.resolve())
    return out


def found(module):
    try:
        return importlib.util.find_spec(module)
    except (ImportError, ValueError, AttributeError):
        return None


def packages(dist, folder):
    """The importable top-level packages of a project: installed as a copy, or used in its folder."""
    copied = [file for file in dist.files or [] if len(file.parts) == 2 and file.name == "__init__.py"]
    out = {file.parts[0]: pathlib.Path(dist.locate_file(file)).parent for file in copied}
    for init in folder.rglob("__init__.py"):
        package = init.parent
        if (package.parent / "__init__.py").exists() or any(part.startswith(".") for part in package.relative_to(folder).parts):
            continue
        spec = found(package.name) if package.name.isidentifier() else None
        if spec and spec.origin and pathlib.Path(spec.origin).resolve() == init.resolve():
            out[package.name] = package
    return out


def imports(package):
    """(required, optional): top-level module -> first place that imports it."""
    required, optional, unread = {}, {}, []
    # A folder with a project file of its own is another project, which retread names in the log and does not read.
    nested = {file.parent for name in ("pyproject.toml", "setup.py") for file in package.rglob(name) if file.parent != package}
    for file in sorted(package.rglob("*.py")):
        if nested & set(file.parents):
            continue
        try:
            tree = ast.parse(file.read_bytes())
        except (SyntaxError, ValueError):
            unread.append(str(file))
            continue
        top = {id(node) for node in tree.body}
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                names = [alias.name for alias in node.names]
            elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
                names = [node.module]
            else:
                continue
            for name in names:
                (required if id(node) in top else optional).setdefault(name.split(".")[0], f"{file}:{node.lineno}")
    return required, optional, unread


def reported(workspace, environment):
    """The top-level modules that retread says are missing here."""
    issues = json.loads((workspace / ".retread" / "issues.json").read_text())
    mine = [issue["message"] for issue in issues if issue["code"] == "import-missing" and issue["environment"] == environment]
    return {message.split("`")[1].split(".")[0] for message in mine}


def inside_packages(modules):
    """module -> folder, for modules that are deeper in an installed package than Python looks."""
    out = {}
    for root in {pathlib.Path(path) for path in sys.path if path.endswith("site-packages")}:
        for folder, folders, _ in os.walk(root):
            for name in modules & set(folders):
                out.setdefault(name, str(pathlib.Path(folder, name).relative_to(root)))
    return out


def libraries():
    """The top-level modules of all installed distributions."""
    skip = {"tests", "test", "docs", "examples", "example", "scripts", "benchmarks", "tools"}
    names = importlib.metadata.packages_distributions()
    return {name for name in names if name.isidentifier() and not name.startswith("_") and name not in skip and found(name)}


def load(module):
    """None, or why it cannot be imported. A package can count on another one to have loaded a library: such a pair is right."""
    error = error_of(f"import {module}")
    library = re.search(r"ImportError: ([\w.+-]+): cannot open shared object file", error or "")
    for owner in owners_of(library.group(1)) if library else ():
        if not error_of(f"import {owner}; import {module}"):
            return None
    return error


def owners_of(library):
    """The top-level modules of the distributions that bring a library."""
    with_it = {dist.metadata["Name"] for dist in importlib.metadata.distributions() if any(file.name == library for file in dist.files or [])}
    return sorted(name for name, owners in importlib.metadata.packages_distributions().items() if with_it & set(owners) and name.isidentifier())


def error_of(code):
    """None, or the last lines of the error."""
    with tempfile.TemporaryDirectory() as empty:
        try:
            done = subprocess.run([sys.executable, "-X", "faulthandler", "-c", code], cwd=empty, capture_output=True, text=True, timeout=IMPORT_TIMEOUT_S, stdin=subprocess.DEVNULL)
        except subprocess.TimeoutExpired:
            return f"no end after {IMPORT_TIMEOUT_S}s"
    if done.returncode == 0:
        return None
    last = [crash(done)] if done.returncode < 0 else done.stderr.strip().splitlines()[-3:]
    return "\n".join(last + involved(done.stderr)) or f"exit code {done.returncode}"


def crash(done):
    """The signal that ended a process, and the line of Python that ran."""
    where = [f"{file}:{line}" for file, line in re.findall(r'File "([^"]+)", line (\d+)', done.stderr) if not file.startswith("<")]
    return f"crashed in native code ({signal.Signals(-done.returncode).name}){', at ' + where[0] if where else ''}"


def involved(text):
    """The versions of the packages whose files are in a traceback, and who else has files in the folder of the last one."""
    folders = list(dict.fromkeys(re.findall(r"site-packages/(\w+)", text)))
    owners = {}
    for dist in importlib.metadata.distributions():
        for top in {file.parts[0] for file in dist.files or [] if len(file.parts) > 1} & set(folders):
            owners.setdefault(top, set()).add(f"{dist.metadata['Name']} {dist.version}")
    return [f"files of {folder}: {', '.join(sorted(owners[folder]))}" for folder in folders if folder in owners]


def compiled():
    """The top-level modules of packages with compiled files. Only those can disturb each other by the order they load in."""
    with_files = {dist.metadata["Name"] for dist in importlib.metadata.distributions() if any(".so" in file.name for file in dist.files or [])}
    return {name for name, owners in importlib.metadata.packages_distributions().items() if with_files & set(owners)}


def orders(package, wanted):
    """The orders in which the files of a package import the wanted modules."""
    out = set()
    for file in package.rglob("*.py"):
        try:
            tree = ast.parse(file.read_bytes())
        except (SyntaxError, ValueError):
            continue
        names = []
        for node in tree.body:
            if isinstance(node, ast.Import):
                names += [alias.name for alias in node.names]
            elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
                names.append(node.module)
        out.add(tuple(dict.fromkeys(name.split(".")[0] for name in names if name.split(".")[0] in wanted)))
    return out


def longest(found_orders):
    """Without the orders that are part of another one."""
    def inside(short, long):
        rest = iter(long)
        return all(name in rest for name in short)

    kept = []
    for order in sorted(found_orders, key=lambda order: (-len(order), order)):
        if len(order) > 1 and not any(inside(order, other) for other in kept):
            kept.append(order)
    return kept


def in_order(order):
    """None, or what does not work in this order and in which order it does."""
    if not error_of("; ".join(f"import {name}" for name in order)):
        return None
    for last in range(1, len(order)):
        if not error_of("; ".join(f"import {name}" for name in order[: last + 1])):
            continue
        late = order[last]
        for early in order[:last]:
            error = error_of(f"import {early}; import {late}")
            if error:
                other_way = error_of(f"import {late}; import {early}")
                advice = f"neither order of {early} and {late} works" if other_way else f"import {late} before {early}"
                return f"{late} fails after {early}: {advice}", error
        return f"{late} fails after {', '.join(order[:last])} together", error_of("; ".join(f"import {name}" for name in order[: last + 1]))
    return f"{', '.join(order)} failed once and then worked", ""


def machine():
    """What the results depend on besides the lock."""
    try:
        cards = subprocess.run(["nvidia-smi", "--query-gpu=name,driver_version", "--format=csv,noheader"], capture_output=True, text=True, timeout=60)
        cards = cards.stdout.strip().splitlines() if cards.returncode == 0 else []
    except (FileNotFoundError, subprocess.TimeoutExpired):
        cards = []
    return {"glibc of this Python": os.confstr("CS_GNU_LIBC_VERSION"), "GPUs and their driver": cards}


def cuda():
    """Write to the memory of the first GPU and read it back."""
    lib, size = ctypes.CDLL("libcuda.so.1"), ctypes.c_size_t(1 << 20)
    device, context, memory, back = ctypes.c_int(), ctypes.c_void_p(), ctypes.c_uint64(), ctypes.create_string_buffer(4)
    for name, arguments in [
        ("cuInit", (0,)),
        ("cuDeviceGet", (ctypes.byref(device), 0)),
        ("cuDevicePrimaryCtxRetain", (ctypes.byref(context), device)),
        ("cuCtxSetCurrent", (context,)),
        ("cuMemAlloc_v2", (ctypes.byref(memory), size)),
        ("cuMemsetD8_v2", (memory, ctypes.c_ubyte(7), size)),
        ("cuMemcpyDtoH_v2", (back, memory, ctypes.c_size_t(4))),
    ]:
        code = getattr(lib, name)(*arguments)
        if code:
            sys.exit(f"{name} of the NVIDIA driver returned {code}")
    if back.raw != b"\x07" * 4:
        sys.exit("the GPU returned other data than was written")


def vulkan():
    """Ask NVIDIA's Vulkan driver for its GPUs."""
    class CreateInfo(ctypes.Structure):
        _fields_ = [("type", ctypes.c_uint32), ("next", ctypes.c_void_p), ("flags", ctypes.c_uint32), ("application", ctypes.c_void_p),
                    ("layers", ctypes.c_uint32), ("layer_names", ctypes.c_void_p), ("extensions", ctypes.c_uint32), ("extension_names", ctypes.c_void_p)]

    lib = ctypes.CDLL("libGLX_nvidia.so.0")
    lib.vk_icdNegotiateLoaderICDInterfaceVersion(ctypes.byref(ctypes.c_uint32(5)))
    get = lib.vk_icdGetInstanceProcAddr
    get.restype, get.argtypes = ctypes.c_void_p, [ctypes.c_void_p, ctypes.c_char_p]
    info, instance, count = CreateInfo(type=1), ctypes.c_void_p(), ctypes.c_uint32()
    create = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.POINTER(CreateInfo), ctypes.c_void_p, ctypes.POINTER(ctypes.c_void_p))(get(None, b"vkCreateInstance"))
    code = create(ctypes.byref(info), None, ctypes.byref(instance))
    if code:
        sys.exit(f"vkCreateInstance of the NVIDIA driver returned {code}")
    devices = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_void_p, ctypes.POINTER(ctypes.c_uint32), ctypes.c_void_p)(get(instance, b"vkEnumeratePhysicalDevices"))
    code = devices(instance, ctypes.byref(count), None)
    if code or not count.value:
        sys.exit(f"Vulkan finds {count.value} GPUs, code {code}")


def optix():
    ctypes.CDLL("libnvoptix.so.1").optixQueryFunctionTable


def egl():
    ctypes.CDLL("libEGL_nvidia.so.0")


def users_of(text):
    """The top-level folders of site-packages with compiled files that mention a library."""
    out = set()
    for root in {path for path in sys.path if path.endswith("site-packages")}:
        done = subprocess.run(["grep", "-rlaF", "--include=*.so*", "-e", text, "."], cwd=root, capture_output=True, text=True)
        out |= {pathlib.PurePath(line).parts[0] for line in done.stdout.splitlines()}
    return sorted(out)


def on_the_gpu(cards):
    """interface -> whether it works here and who uses it, and whether CUDA fails although a package uses it."""
    if not cards:
        return {}, False
    with concurrent.futures.ThreadPoolExecutor() as pool:
        users = dict(zip(GPU_INTERFACES, pool.map(users_of, GPU_INTERFACES.values())))
    out, broken = {}, set()
    for name in (name for name, folders in users.items() if folders):
        try:
            run = subprocess.run([sys.executable, "-X", "faulthandler", __file__, "--interface", name], stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=GPU_TIMEOUT_S)
            error = "" if run.returncode == 0 else crash(run) if run.returncode < 0 else (run.stderr.strip().splitlines() or [f"exit code {run.returncode}"])[-1]
        except subprocess.TimeoutExpired:
            error = f"no answer after {GPU_TIMEOUT_S} s"
        out[name] = f"{'FAILED: ' + error if error else 'works'}, used by {', '.join(users[name][:12])}{' and others' if len(users[name]) > 12 else ''}"
        broken |= {name} if error else set()
    # Computers without a screen often lack the parts for graphics, and many packages can use them but need not.
    return out, "CUDA" in broken


def main():
    workspace, environment, out = pathlib.Path(sys.argv[1]).resolve(), sys.argv[2], pathlib.Path(sys.argv[3])
    projects = own_projects(workspace)
    own, required, optional, unread = {}, {}, {}, []
    for dist, folder in projects.values():
        own.update(packages(dist, folder))
    for package in own.values():
        needed, maybe, bad = imports(package)
        required = {**needed, **required}
        optional = {**maybe, **optional}
        unread += bad
    known = set(sys.stdlib_module_names) | {"__main__"}
    required = {name: at for name, at in required.items() if name not in known}
    missing = {name: at for name, at in sorted(required.items()) if name not in own and not found(name)}
    missing_optional = {name: at for name, at in sorted(optional.items()) if name not in known | set(own) | set(required) and not found(name)}
    log_text = (workspace / ".retread" / "log" / f"{environment}.txt").read_text()
    # Code that cannot be installed is not found here. The log names what it imports.
    for name in re.findall(r"^ +imported as `(\w+)", log_text, re.M):
        if name not in known and found(name):
            required.setdefault(name, f"the log of {environment}")
    known_to_retread = reported(workspace, environment)
    told = {name: at for name, at in missing.items() if name in known_to_retread}
    log = set(re.findall(r"\w+", log_text))
    noted = {name: at for name, at in missing.items() if name not in told and name in log}
    inside = inside_packages(set(missing) - set(told) - set(noted))
    missing = {name: at for name, at in missing.items() if name not in told and name not in noted and name not in inside}
    to_load = sorted((set(required) | set(own)) - set(missing) - set(told) - set(noted) - set(inside))
    others = sorted(libraries() - set(to_load))
    with concurrent.futures.ThreadPoolExecutor(PARALLEL_IMPORTS) as pool:
        errors = {name: error for name, error in zip(to_load, pool.map(load, to_load)) if error}
        library_errors = {name: error for name, error in zip(others, pool.map(load, others)) if error}
    # A project that needs such a module as soon as it loads can only be tested in the running app.
    absent = {name: match.group(1).split(".")[0] for name, error in errors.items() if (match := re.search(r"No module named '([^']+)'", error))}
    later = inside_packages(set(absent.values()))
    inside.update({name: f"needs {absent[name]}, which is in {later[absent[name]]}" for name in absent if absent[name] in later})
    errors = {name: error for name, error in errors.items() if name not in inside}
    # What needs a module that retread has reported or left out cannot load, and that is no news.
    explained = {name for name in errors if absent.get(name) in known_to_retread | log}
    told.update({name: f"needs {absent[name]}, which retread has reported or left out" for name in explained})
    errors = {name: error for name, error in errors.items() if name not in explained}
    # Cluster nodes have no display, so this says nothing about the environment.
    no_display = {name: error for name, error in errors.items() if "DISPLAY" in error}
    errors = {name: error for name, error in errors.items() if name not in no_display}
    loadable = (compiled() & (set(to_load) | set(others))) - set(errors) - set(library_errors) - set(own)
    tried = longest(set().union(*(orders(package, loadable) for package in own.values())))
    with concurrent.futures.ThreadPoolExecutor(PARALLEL_IMPORTS) as pool:
        wrong = dict(filter(None, pool.map(in_order, tried)))
    here = machine()
    gpu, gpu_failed = on_the_gpu(here["GPUs and their driver"])
    result = dict(machine=here, gpu=gpu, orders=len(tried), wrong_order=wrong, python=sys.version.split()[0], projects={name: str(folder) for name, (_, folder) in projects.items()}, own=sorted(own), loaded=len(to_load) - len(errors), libraries=len(others) - len(library_errors), missing=missing, load_errors=errors, library_errors=library_errors, reported_by_retread=told, only_in_the_log=noted, there_once_an_app_runs=inside, needs_a_display=no_display, missing_optional=missing_optional, unread=unread)
    out.write_text(json.dumps(result, indent=1).replace(str(workspace) + os.sep, ""))
    # A check that looked at nothing must not pass.
    if projects and not own or not to_load and not others:
        sys.exit(f"no importable package found in {sorted(projects) or 'the environment'}")
    print(f"{environment}: {'FAILED' if missing or errors or gpu_failed or wrong else 'works'}, Python {result['python']}, {here['glibc of this Python']}, {'; '.join(here['GPUs and their driver']) or 'no GPU'}")
    print(f"  own packages {result['own']}, {result['loaded']} modules load, and {result['libraries']} modules of other libraries, {len(tried)} import orders tried")
    for title in ("gpu", "missing", "load_errors", "wrong_order", "library_errors", "needs_a_display", "there_once_an_app_runs", "only_in_the_log", "reported_by_retread", "missing_optional"):
        for module, text in result[title].items():
            print(f"  {title} {module}: {text}"[:1200])
    sys.exit(1 if missing or errors or gpu_failed or wrong else 0)


if __name__ == "__main__":
    if sys.argv[1] == "--interface":
        {"CUDA": cuda, "Vulkan": vulkan, "OptiX": optix, "EGL": egl}[sys.argv[2]]()
    else:
        main()
