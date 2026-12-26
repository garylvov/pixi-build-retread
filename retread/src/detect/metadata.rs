//! Static project metadata: pyproject.toml, setup.cfg and setup.py. setup.py is parsed, never run.
//! uv reads the dependencies of an installed project itself; here they tell what is already declared.
use super::{
    imports::{dotted, join, line_at},
    requirements,
    tree::{Files, Note},
};
use crate::types::{Code, Location, PackageName, Problem, Requirement, Result, Source};
use ruff_python_ast::{
    Expr, ExprCall, Operator, Stmt,
    visitor::{self, Visitor},
};
use ruff_python_parser::parse_module;
use std::collections::{BTreeMap, BTreeSet};

pub const FILES: [&str; 3] = ["pyproject.toml", "setup.cfg", "setup.py"];
/// Subject of the note about dynamic dependencies. It is dropped when setup.cfg or setup.py states them.
const DYNAMIC: &str = "project.dependencies";

#[derive(Debug, Default)]
pub struct Metadata {
    pub name: Option<PackageName>,
    pub requires_python: Option<String>,
    /// None when no file states it literally.
    pub version: Option<String>,
    /// What the build installs for itself. Empty: not stated.
    pub build_requires: Vec<Requirement>,
    /// None when no file states them literally.
    pub dependencies: Option<Vec<Requirement>>,
    pub extras: BTreeMap<String, Vec<Requirement>>,
    /// Dependencies whose place the project itself states under `[tool.uv.sources]`.
    pub uv_sources: BTreeSet<PackageName>,
    /// Those whose place is a folder at an absolute path that does not exist, with the path. uv refuses to read such a project.
    pub elsewhere: BTreeMap<PackageName, String>,
    /// Folders that hold the top-level packages, relative to the source tree. Empty: not stated.
    pub roots: Vec<String>,
    /// Module names that a `package_dir` maps to a folder.
    pub modules: BTreeSet<String>,
    pub notes: Vec<Note>,
    /// It has a `[build-system]`, setup.cfg or setup.py. uv does not install a project without one.
    pub states_build: bool,
    /// Requirements files that the metadata itself refers to.
    pub files: BTreeSet<String>,
}

/// Reads the project in `dir`, or None when the files there do not make one.
pub fn read(files: &Files, dir: &str) -> Result<Option<Metadata>> {
    let path = |name: &str| if dir.is_empty() { name.to_owned() } else { format!("{dir}/{name}") };
    let mut found: Option<Metadata> = None;
    let readers: [fn(&Files, &str, &str, &str) -> Result<Option<Metadata>>; 3] = [pyproject, setup_cfg, setup_py];
    for (name, reader) in FILES.iter().zip(readers) {
        let file = path(name);
        if let Some(text) = files.texts.get(&file)
            && let Some(next) = reader(files, dir, &file, text)?
        {
            let next = Metadata { states_build: next.states_build || *name != FILES[0], ..next };
            found = Some(match found {
                Some(first) => first.or(next),
                None => next,
            });
        }
    }
    Ok(found)
}

impl Metadata {
    fn or(mut self, next: Metadata) -> Metadata {
        self.states_build |= next.states_build;
        self.name = self.name.or(next.name);
        self.version = self.version.or(next.version);
        if self.build_requires.is_empty() {
            self.build_requires = next.build_requires;
        }
        self.requires_python = self.requires_python.or(next.requires_python);
        let use_dependencies = self.dependencies.is_none() && next.dependencies.is_some();
        let use_extras = self.extras.is_empty() && !next.extras.is_empty();
        if use_dependencies {
            self.dependencies = next.dependencies;
            self.notes.retain(|note| note.subject != DYNAMIC);
        }
        if use_extras {
            self.extras = next.extras;
        }
        if use_dependencies || use_extras {
            self.notes.extend(next.notes);
        }
        if self.roots.is_empty() {
            self.roots = next.roots;
        }
        self.modules.extend(next.modules);
        self.files.extend(next.files);
        self
    }

    /// The names and texts of requirements that a metadata file refers to.
    fn add_file(&mut self, files: &Files, dir: &str, target: &str) -> Result<()> {
        if let Some(file) = join(dir, target.trim()) {
            let read = requirements::read(files, &file, dir, &BTreeSet::new())?;
            self.dependencies.get_or_insert_default().extend(read.entries);
            self.files.extend(read.files);
        }
        Ok(())
    }

    fn requirement(&mut self, text: &str, at: Location) -> Option<Requirement> {
        match requirements::parse_requirement(text, at.clone()) {
            Ok(requirement) => Some(requirement),
            Err(why) => {
                let reason = format!("the dependency is not valid, so it does not count as declared: {why}");
                self.notes.push(Note { subject: text.to_owned(), reason, at });
                None
            }
        }
    }

    fn requirements(&mut self, texts: Vec<(String, Location)>) -> Vec<Requirement> {
        texts.into_iter().filter_map(|(text, at)| self.requirement(&text, at)).collect()
    }
}

fn broken(file: &str, line: Option<usize>, why: String) -> Box<Problem> {
    Problem::new(
        Code::SourceInvalid,
        format!("cannot parse `{file}`"),
        vec![why],
        Some(Location { file: file.to_owned(), line }),
        "correct the file, or use a version of this source where it is valid".into(),
    )
}

fn pyproject(files: &Files, dir: &str, file: &str, text: &str) -> Result<Option<Metadata>> {
    let table: toml::Table = toml::from_str(text)
        .map_err(|e| broken(file, e.span().map(|span| line_at(text, span.start)), e.message().to_owned()))?;
    let document = toml::Value::Table(table);
    let get = |path: &[&str]| path.iter().try_fold(&document, |value, key| value.get(*key));
    let (project, poetry) = (get(&["project"]), get(&["tool", "poetry"]));
    if project.is_none() && poetry.is_none() && get(&["build-system"]).is_none() {
        return Ok(None);
    }
    let at = |needle: &str| Location {
        file: file.to_owned(),
        line: text.lines().position(|line| line.contains(needle)).map(|index| index + 1),
    };
    let located = |value: Option<&toml::Value>| -> Vec<(String, Location)> {
        strings(value).into_iter().map(|text| (text.to_owned(), at(text))).collect()
    };
    let mut out = Metadata::default();
    let name = get(&["project", "name"]).or(get(&["tool", "poetry", "name"])).and_then(toml::Value::as_str);
    out.name = name.map(PackageName::new);
    out.requires_python = get(&["project", "requires-python"]).and_then(toml::Value::as_str).map(str::to_owned);

    if project.is_some() {
        let dynamic = strings(get(&["project", "dynamic"]));
        if dynamic.contains(&"dependencies") {
            for target in strings(get(&["tool", "setuptools", "dynamic", "dependencies", "file"])) {
                out.add_file(files, dir, target)?;
            }
            if out.dependencies.is_none() {
                out.notes.push(Note {
                    subject: DYNAMIC.into(),
                    reason: "they are dynamic, so only the build knows them; an import they cover can be added again".into(),
                    at: at("dynamic"),
                });
            }
        } else {
            let dependencies = out.requirements(located(get(&["project", "dependencies"])));
            out.dependencies = Some(dependencies);
        }
        if let Some(extras) = get(&["project", "optional-dependencies"]).and_then(toml::Value::as_table) {
            for (extra, texts) in extras {
                let list = out.requirements(located(Some(texts)));
                out.extras.insert(extra.clone(), list);
            }
        }
    } else if let Some(table) = get(&["tool", "poetry", "dependencies"]).and_then(toml::Value::as_table) {
        // Poetry has its own version syntax. Only the names matter here.
        let named = table.iter().filter(|(name, value)| {
            *name != "python" && value.get("optional").and_then(toml::Value::as_bool) != Some(true)
        });
        out.dependencies = Some(
            named
                .map(|(name, _)| Requirement {
                    name: PackageName::new(name),
                    extras: vec![],
                    specifier: String::new(),
                    marker: None,
                    source: Source::Registry { index: None },
                    at: at(name),
                })
                .collect(),
        );
    }
    if let Some(sources) = get(&["tool", "uv", "sources"]).and_then(toml::Value::as_table) {
        out.uv_sources = sources.keys().map(|name| PackageName::new(name)).collect();
        for (name, source) in sources {
            let entries = source.as_array().map_or(std::slice::from_ref(source), Vec::as_slice);
            let mut paths = entries.iter().filter_map(|entry| entry.get("path")?.as_str());
            if let Some(path) = paths.find(|path| path.starts_with('/') && !std::path::Path::new(path).exists()) {
                out.elsewhere.insert(PackageName::new(name), path.to_owned());
            }
        }
    }

    let mut roots: Vec<&str> = strings(get(&["tool", "setuptools", "packages", "find", "where"]));
    if let Some(folders) = get(&["tool", "setuptools", "package-dir"]).and_then(toml::Value::as_table) {
        for (module, folder) in folders {
            match folder.as_str() {
                Some(folder) if module.is_empty() => roots.push(folder),
                _ => out.modules.extend(module.split('.').next().map(str::to_owned)),
            }
        }
    }
    roots.extend(strings(get(&["tool", "maturin", "python-source"])));
    for package in strings(get(&["tool", "hatch", "build", "targets", "wheel", "packages"])) {
        roots.push(package.trim_end_matches('/').rsplit_once('/').map_or("", |(parent, _)| parent));
    }
    if let Some(packages) = get(&["tool", "poetry", "packages"]).and_then(toml::Value::as_array) {
        roots.extend(packages.iter().map(|p| p.get("from").and_then(toml::Value::as_str).unwrap_or("")));
    }
    out.states_build = get(&["build-system"]).is_some();
    out.version = get(&["project", "version"]).and_then(toml::Value::as_str).map(str::to_owned);
    out.build_requires = out.requirements(located(get(&["build-system", "requires"])));
    out.roots = roots.into_iter().filter_map(|root| join(dir, root)).collect();
    Ok(Some(out))
}

/// The strings of an array, or the one string itself.
fn strings(value: Option<&toml::Value>) -> Vec<&str> {
    match value {
        Some(toml::Value::String(text)) => vec![text.as_str()],
        Some(toml::Value::Array(items)) => items.iter().filter_map(toml::Value::as_str).collect(),
        _ => vec![],
    }
}

/// Section and key to the value's lines.
type Ini = BTreeMap<(String, String), Vec<(usize, String)>>;

fn setup_cfg(files: &Files, dir: &str, file: &str, text: &str) -> Result<Option<Metadata>> {
    let ini = parse_ini(file, text)?;
    let get = |section: &str, key: &str| ini.get(&(section.to_owned(), key.to_owned()));
    let first = |section: &str, key: &str| get(section, key).and_then(|lines| lines.first()).map(|(_, text)| text.as_str());
    if first("metadata", "name").is_none() && !ini.keys().any(|(section, _)| section == "options") {
        return Ok(None);
    }
    let located = |lines: &[(usize, String)]| -> Vec<(String, Location)> {
        lines
            .iter()
            .map(|(line, text)| (text.clone(), Location { file: file.to_owned(), line: Some(*line) }))
            .collect()
    };
    let mut out = Metadata {
        name: first("metadata", "name").map(PackageName::new),
        requires_python: first("options", "python_requires").map(str::to_owned),
        ..Metadata::default()
    };
    if let Some(lines) = get("options", "install_requires") {
        match lines.first().and_then(|(_, text)| text.strip_prefix("file:")) {
            Some(targets) => {
                for target in targets.split(',') {
                    out.add_file(files, dir, target)?;
                }
            }
            None => {
                let dependencies = out.requirements(located(lines));
                out.dependencies = Some(dependencies);
            }
        }
    }
    for ((section, extra), lines) in &ini {
        if section == "options.extras_require" {
            let list = out.requirements(located(lines));
            out.extras.insert(extra.clone(), list);
        }
    }
    let mut roots: Vec<&str> = first("options.packages.find", "where").into_iter().collect();
    for (_, line) in get("options", "package_dir").into_iter().flatten() {
        match line.split_once('=').map(|(module, folder)| (module.trim(), folder.trim())) {
            Some(("", folder)) => roots.push(folder),
            Some((module, _)) => out.modules.extend(module.split('.').next().map(str::to_owned)),
            None => {}
        }
    }
    out.roots = roots.into_iter().filter_map(|root| join(dir, root)).collect();
    Ok(Some(out))
}

fn parse_ini(file: &str, text: &str) -> Result<Ini> {
    let mut ini = Ini::new();
    let mut section = String::new();
    let mut key: Option<(String, String)> = None;
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if raw.starts_with([' ', '\t'])
            && let Some(key) = &key
        {
            ini.entry(key.clone()).or_default().push((index + 1, line.to_owned()));
        } else if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name.trim().to_owned();
            key = None;
        } else if let Some(at) = line.find(['=', ':']) {
            let new = (section.clone(), line[..at].trim().to_owned());
            let value = line[at + 1..].trim();
            let lines = ini.entry(new.clone()).or_default();
            if !value.is_empty() {
                lines.push((index + 1, value.to_owned()));
            }
            key = Some(new);
        } else {
            return Err(broken(file, Some(index + 1), "the line is neither a section nor a `key = value`".into()));
        }
    }
    Ok(ini)
}

fn setup_py(_files: &Files, dir: &str, file: &str, text: &str) -> Result<Option<Metadata>> {
    let parsed = parse_module(text).map_err(|e| {
        broken(file, Some(line_at(text, usize::from(e.location.start()))), e.error.to_string())
    })?;
    let body = &parsed.syntax().body;
    let mut finder = SetupCall(None);
    finder.visit_body(body);
    // A module can be called setup.py without being a build script.
    let Some(call) = finder.0 else { return Ok(None) };
    let literals = Literals::of(body);
    let keyword = |name: &str| call.arguments.find_keyword(name).map(|k| &k.value);
    let at = |offset: usize| Location { file: file.to_owned(), line: Some(line_at(text, offset)) };

    let mut out = Metadata::default();
    out.name = keyword("name").and_then(|e| literals.text(e)).map(PackageName::new);
    out.requires_python = keyword("python_requires").and_then(|e| literals.text(e)).map(str::to_owned);
    out.version = keyword("version").and_then(|e| literals.text(e)).map(str::to_owned);
    let mut texts = Vec::new();
    let hidden = call.arguments.keywords.iter().any(|k| k.arg.is_none());
    let literal = match keyword("install_requires") {
        Some(list) => literals.strings(list, 0, &mut texts),
        None => !hidden,
    };
    if !literal {
        out.notes.push(Note {
            subject: "install_requires".into(),
            reason: "it is not a literal list, so only the build knows all of it; an import it covers can be added again".into(),
            at: at(usize::from(call.range_start)),
        });
    }
    let located = |texts: Vec<(&str, usize)>| -> Vec<(String, Location)> {
        texts.into_iter().map(|(text, offset)| (text.to_owned(), at(offset))).collect()
    };
    let dependencies = out.requirements(located(texts));
    out.dependencies = Some(dependencies);

    for (extra, list) in keyword("extras_require").map(|e| literals.items(e)).unwrap_or_default() {
        let mut texts = Vec::new();
        if !literals.strings(list, 0, &mut texts) {
            out.notes.push(Note {
                subject: format!("extra `{extra}`"),
                reason: "it is not a literal list, so only the build knows all of it".into(),
                at: at(usize::from(call.range_start)),
            });
        }
        let list = out.requirements(located(texts));
        out.extras.insert(extra.to_owned(), list);
    }

    let mut extensions = Extensions(Vec::new());
    extensions.visit_body(body);
    out.modules.extend(extensions.0.into_iter().filter_map(|name| name.split('.').next()).map(str::to_owned));

    let mut roots = Vec::new();
    for (module, folder) in keyword("package_dir").map(|e| literals.items(e)).unwrap_or_default() {
        match literals.text(folder) {
            Some(folder) if module.is_empty() => roots.push(folder),
            _ => out.modules.extend(module.split('.').next().map(str::to_owned)),
        }
    }
    if let Some(Expr::Call(find)) = keyword("packages") {
        let place = find.arguments.find_keyword("where").map(|k| &k.value).or(find.arguments.args.first());
        roots.extend(place.and_then(|e| literals.text(e)));
    }
    out.roots = roots.into_iter().filter_map(|root| join(dir, root)).collect();
    Ok(Some(out))
}

struct SetupCall<'a>(Option<&'a ExprCall>);

impl<'a> Visitor<'a> for SetupCall<'a> {
    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Call(call) = expr
            && matches!(dotted(&call.func).as_deref(), Some("setup" | "setuptools.setup" | "distutils.core.setup" | "skbuild.setup"))
        {
            self.0.get_or_insert(call);
        }
        visitor::walk_expr(self, expr);
    }
}

/// The names of the compiled modules: `Extension("a.b", ...)`, `CUDAExtension(name="a.b", ...)`.
struct Extensions<'a>(Vec<&'a str>);

impl<'a> Visitor<'a> for Extensions<'a> {
    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Call(call) = expr
            && dotted(&call.func).is_some_and(|name| name.ends_with("Extension"))
        {
            let name = call.arguments.find_keyword("name").map(|k| &k.value).or(call.arguments.args.first());
            if let Some(Expr::StringLiteral(name)) = name {
                self.0.push(name.value.to_str());
            }
        }
        visitor::walk_expr(self, expr);
    }
}

/// Module-level assignments of a setup.py.
struct Literals<'a> {
    /// `NAME = value` and every `NAME += value` after it.
    names: BTreeMap<&'a str, Vec<&'a Expr>>,
    /// `NAME["key"] = value`.
    items: BTreeMap<&'a str, Vec<(&'a str, &'a Expr)>>,
    /// Names that change under an `if`, in a loop or in a `try`, so only the build knows their value.
    computed: BTreeSet<&'a str>,
}

/// The list and the value of `NAME.append(value)`, `NAME.extend(value)` and `NAME.insert(at, value)`.
fn appended(call: &ExprCall) -> Option<(&str, &Expr)> {
    let Expr::Attribute(method) = &*call.func else { return None };
    let Expr::Name(name) = &*method.value else { return None };
    if !matches!(method.attr.as_str(), "append" | "extend" | "insert") {
        return None;
    }
    Some((name.id.as_str(), call.arguments.args.last()?))
}

struct Changes<'b, 'a>(&'b mut BTreeSet<&'a str>);

impl<'a> Visitor<'a> for Changes<'_, 'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        let targets: &'a [Expr] = match stmt {
            Stmt::Assign(assign) => &assign.targets,
            Stmt::AugAssign(assign) => std::slice::from_ref(&*assign.target),
            _ => &[],
        };
        for target in targets {
            if let Expr::Name(name) = target {
                self.0.insert(name.id.as_str());
            }
        }
        visitor::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Call(call) = expr
            && let Some((name, _)) = appended(call)
        {
            self.0.insert(name);
        }
        visitor::walk_expr(self, expr);
    }
}

impl<'a> Literals<'a> {
    fn of(body: &'a [Stmt]) -> Self {
        let mut out = Self { names: BTreeMap::new(), items: BTreeMap::new(), computed: BTreeSet::new() };
        for stmt in body {
            match stmt {
                Stmt::Assign(assign) => match assign.targets.as_slice() {
                    [Expr::Name(name)] => {
                        out.names.insert(name.id.as_str(), vec![&*assign.value]);
                    }
                    [Expr::Subscript(target)] => {
                        if let (Expr::Name(name), Expr::StringLiteral(key)) = (&*target.value, &*target.slice) {
                            out.items.entry(name.id.as_str()).or_default().push((key.value.to_str(), &*assign.value));
                        }
                    }
                    _ => {}
                },
                Stmt::AugAssign(assign) if matches!(assign.op, Operator::Add) => {
                    if let Expr::Name(name) = &*assign.target {
                        out.names.entry(name.id.as_str()).or_default().push(&*assign.value);
                    }
                }
                Stmt::Expr(stmt) => {
                    if let Expr::Call(call) = &*stmt.value
                        && let Some((name, value)) = appended(call)
                    {
                        out.names.entry(name).or_default().push(value);
                    }
                }
                Stmt::If(_) | Stmt::For(_) | Stmt::While(_) | Stmt::With(_) | Stmt::Try(_) => {
                    Changes(&mut out.computed).visit_stmt(stmt);
                }
                _ => {}
            }
        }
        out
    }

    fn text(&self, expr: &'a Expr) -> Option<&'a str> {
        match expr {
            Expr::StringLiteral(text) => Some(text.value.to_str()),
            Expr::Name(name) => match self.names.get(name.id.as_str())?.as_slice() {
                [Expr::StringLiteral(text)] => Some(text.value.to_str()),
                _ => None,
            },
            _ => None,
        }
    }

    /// Collects the strings of a list with their offsets. Returns whether all of it was literal.
    fn strings(&self, expr: &'a Expr, depth: usize, out: &mut Vec<(&'a str, usize)>) -> bool {
        // An assignment can refer to itself: `A = A + ["x"]`.
        if depth > 16 {
            return false;
        }
        let mut all = |exprs: &mut dyn Iterator<Item = &'a Expr>| {
            exprs.fold(true, |literal, expr| self.strings(expr, depth + 1, out) && literal)
        };
        match expr {
            Expr::StringLiteral(text) => {
                let offset = usize::from(text.range.start());
                out.extend(text.value.to_str().lines().map(str::trim).filter(|l| !l.is_empty()).map(|l| (l, offset)));
                true
            }
            Expr::List(list) => all(&mut list.elts.iter()),
            Expr::Tuple(tuple) => all(&mut tuple.elts.iter()),
            Expr::Starred(starred) => all(&mut std::iter::once(&*starred.value)),
            Expr::BinOp(op) if matches!(op.op, Operator::Add) => all(&mut [&*op.left, &*op.right].into_iter()),
            Expr::Name(name) => match self.names.get(name.id.as_str()) {
                Some(values) => all(&mut values.iter().copied()) && !self.computed.contains(name.id.as_str()),
                None => false,
            },
            _ => false,
        }
    }

    /// The entries of a dictionary, with those that are assigned one by one.
    fn items(&self, expr: &'a Expr) -> Vec<(&'a str, &'a Expr)> {
        match expr {
            Expr::Dict(dict) => dict
                .items
                .iter()
                .filter_map(|item| match &item.key {
                    Some(Expr::StringLiteral(key)) => Some((key.value.to_str(), &item.value)),
                    _ => None,
                })
                .collect(),
            Expr::Name(name) => {
                let dicts = self.names.get(name.id.as_str()).into_iter().flatten().copied();
                let literal = dicts.filter(|e| matches!(e, Expr::Dict(_))).flat_map(|e| self.items(e));
                literal.chain(self.items.get(name.id.as_str()).into_iter().flatten().copied()).collect()
            }
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(name: &str, text: &str) -> Result<Option<Metadata>> {
        let mut files = Files::default();
        files.texts.insert(name.into(), text.into());
        files.texts.insert("requirements.txt".into(), "scipy\n".into());
        read(&files, "")
    }

    fn names(list: &[Requirement]) -> Vec<(&str, Option<usize>)> {
        list.iter().map(|r| (r.name.as_str(), r.at.line)).collect()
    }

    #[test]
    fn setup_py_is_read_through_its_assignments() {
        let text = "INSTALL = [\n    'numpy',\n]\nINSTALL += ['torch>=2']\nEXTRAS = {'rl': ['rsl-rl-lib']}\n\
                    EXTRAS['all'] = list(chain(EXTRAS))\n\
                    setup(name='my_pkg', version=DATA['v'], install_requires=INSTALL, extras_require=EXTRAS,\n\
                    package_dir={'': 'lib'})\n";
        let found = metadata("setup.py", text).unwrap().unwrap();
        assert_eq!(found.name, Some(PackageName::new("my-pkg")));
        assert_eq!(names(&found.dependencies.unwrap()), [("numpy", Some(2)), ("torch", Some(4))]);
        assert_eq!(names(&found.extras["rl"]), [("rsl-rl-lib", Some(5))]);
        assert_eq!(found.roots, ["lib"]);
        assert_eq!(found.notes[0].subject, "extra `all`");
    }

    #[test]
    fn a_computed_list_is_noted() {
        let found = metadata("setup.py", "setup(name='a', install_requires=read())\n").unwrap().unwrap();
        assert_eq!((found.notes[0].subject.as_str(), found.notes[0].at.line), ("install_requires", Some(1)));
    }

    #[test]
    fn a_list_that_changes_under_a_condition_is_noted() {
        let text = "A = ['numpy']\nA.append('scipy')\nif cp311:\n    A.append(f'x @ {url}')\nsetup(name='a', install_requires=A)\n";
        let found = metadata("setup.py", text).unwrap().unwrap();
        assert_eq!(found.notes[0].subject, "install_requires");
        assert_eq!(names(&found.dependencies.unwrap()), [("numpy", Some(1)), ("scipy", Some(2))]);
    }

    #[test]
    fn files_that_do_not_make_a_project() {
        assert!(metadata("setup.py", "def run():\n    pass\n").unwrap().is_none());
        assert!(metadata("pyproject.toml", "[tool.black]\nline-length = 100\n").unwrap().is_none());
        assert!(metadata("setup.cfg", "[flake8]\nmax-line-length = 100\n").unwrap().is_none());
    }

    #[test]
    fn a_broken_file_is_a_problem_with_a_line() {
        for (name, text) in [("pyproject.toml", "[project]\nname = \n"), ("setup.py", "x = 1\nsetup(\n")] {
            let problem = metadata(name, text).unwrap_err();
            assert!(problem.at.unwrap().line.unwrap() >= 2, "{name}");
        }
    }

    #[test]
    fn pyproject_and_setup_cfg() {
        let text = "[project]\nname = \"a\"\ndependencies = [\n  \"numpy<3\",\n]\n[project.optional-dependencies]\nx = [\"wandb\"]\n\
                    [tool.uv.sources]\nnumpy = { git = \"x\" }\n[tool.setuptools.packages.find]\nwhere = [\"python\"]\n";
        let found = metadata("pyproject.toml", text).unwrap().unwrap();
        assert_eq!(names(&found.dependencies.unwrap()), [("numpy", Some(4))]);
        assert_eq!(names(&found.extras["x"]), [("wandb", Some(7))]);
        assert!(found.uv_sources.contains(&PackageName::new("numpy")));
        assert_eq!(found.roots, ["python"]);

        let text = "[metadata]\nname = a\n[options]\npackage_dir =\n    = src\ninstall_requires =\n    numpy\n    scipy>=1\n";
        let found = metadata("setup.cfg", text).unwrap().unwrap();
        assert_eq!(names(&found.dependencies.unwrap()), [("numpy", Some(7)), ("scipy", Some(8))]);
        assert_eq!(found.roots, ["src"]);
    }

    #[test]
    fn dynamic_dependencies_are_read_from_their_file() {
        let text = "[project]\nname = \"a\"\ndynamic = [\"dependencies\"]\n[tool.setuptools.dynamic]\ndependencies = { file = [\"requirements.txt\"] }\n";
        let found = metadata("pyproject.toml", text).unwrap().unwrap();
        assert_eq!(names(&found.dependencies.unwrap()), [("scipy", Some(1))]);
        assert!(found.files.contains("requirements.txt"));
    }
}
