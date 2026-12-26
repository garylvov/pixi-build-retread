//! The imports of one Python file.
use ruff_python_ast::{
    BoolOp, ExceptHandler, Expr, Number, Operator, Stmt, UnaryOp,
    visitor::{self, Visitor},
};
use ruff_python_parser::parse_module;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What happens when the module is missing.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Guard {
    Required,
    /// In the body of a `try` that catches ImportError, or under TYPE_CHECKING.
    Optional,
    /// In the `except ImportError` handler of a `try` that imports `instead_of`. Needed when one of those is missing.
    Fallback { instead_of: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Import {
    /// The full dotted name. `from a.b import c` gives `a.b.c`, because `c` can be a module.
    pub module: String,
    pub line: usize,
    pub guard: Guard,
}

#[derive(Debug, Default)]
pub struct Imports {
    pub imports: Vec<Import>,
    /// What Python needs as soon as the file is imported: no import in a function or one that may fail. The number is that of
    /// the leading dots, 0 for an absolute import.
    pub at_load: Vec<(u32, String)>,
    pub sys_path: Vec<SysPath>,
}

/// One addition to `sys.path`. `folder` is None when the code does not state it literally.
#[derive(Debug, PartialEq, Eq)]
pub struct SysPath {
    pub folder: Option<Folder>,
    pub line: usize,
    /// Inside a function. Other files cannot count on it.
    pub lazy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Folder {
    /// Built from `__file__`, relative to the source tree.
    InTree(String),
    /// A plain relative string, which Python takes from the working directory.
    Relative(String),
}

/// `file` is relative to the source tree. The error is a line and a message.
pub fn scan(source: &str, file: &str) -> Result<Imports, (usize, String)> {
    let parsed = parse_module(source)
        .map_err(|e| (line_at(source, usize::from(e.location.start())), e.error.to_string()))?;
    let body = &parsed.syntax().body;
    let mut scanner = Scanner {
        source,
        file,
        names: BTreeMap::new(),
        guard: Guard::Required,
        type_checking: false,
        lazy: false,
        found: Imports::default(),
    };
    for stmt in body {
        if let Stmt::Assign(assign) = stmt
            && let [Expr::Name(name)] = assign.targets.as_slice()
        {
            scanner.names.insert(name.id.as_str(), &assign.value);
        }
    }
    scanner.visit_body(body);
    Ok(scanner.found)
}

pub fn line_at(source: &str, offset: usize) -> usize {
    source.as_bytes().iter().take(offset).filter(|b| **b == b'\n').count() + 1
}

struct Scanner<'a> {
    source: &'a str,
    file: &'a str,
    /// Assignments of the module and of the functions around the current place, to follow `ROOT = Path(__file__).parent`.
    names: BTreeMap<&'a str, &'a Expr>,
    guard: Guard,
    type_checking: bool,
    lazy: bool,
    found: Imports,
}

impl<'a> Scanner<'a> {
    fn at_load(&mut self, dots: u32, module: &str) {
        if !self.lazy && !self.type_checking && self.guard == Guard::Required {
            self.found.at_load.push((dots, module.to_owned()));
        }
    }

    fn import(&mut self, module: String, offset: usize) {
        self.at_load(0, &module);
        let guard = if self.type_checking { Guard::Optional } else { self.guard.clone() };
        self.found.imports.push(Import { module, line: line_at(self.source, offset), guard });
    }

    fn with_guard(&mut self, guard: Guard, body: &'a [Stmt]) {
        let outer = std::mem::replace(&mut self.guard, guard);
        self.visit_body(body);
        self.guard = outer;
    }

    fn with_type_checking(&mut self, type_checking: bool, body: &'a [Stmt]) {
        let outer = self.type_checking;
        self.type_checking = outer || type_checking;
        self.visit_body(body);
        self.type_checking = outer;
    }

    fn call(&mut self, call: &'a ruff_python_ast::ExprCall) {
        let name = dotted(&call.func);
        let offset = usize::from(call.range_start);
        match name.as_deref() {
            Some("importlib.import_module" | "import_module" | "__import__") => {
                if let Some(Expr::StringLiteral(module)) = call.arguments.args.first()
                    && !module.value.to_str().starts_with('.')
                {
                    self.import(module.value.to_str().to_owned(), offset);
                }
            }
            Some("site.addsitedir") => self.sys_path(call.arguments.args.first(), offset),
            Some(name) => match name.rsplit_once('.') {
                Some((list, "append" | "insert")) if is_sys_path(list) => self.sys_path(call.arguments.args.last(), offset),
                Some((list, "extend")) if is_sys_path(list) => self.sys_path_list(call.arguments.args.first(), offset),
                _ => {}
            },
            None => {}
        }
    }

    fn sys_path(&mut self, added: Option<&'a Expr>, offset: usize) {
        let folder = added.and_then(|arg| match text(arg) {
            Some(path) if path.starts_with('/') => None,
            Some(path) => Some(Folder::Relative(path.to_owned())),
            None if self.is_working_directory(arg, 0) => Some(Folder::Relative(String::new())),
            None => self.path(arg, 0).map(Folder::InTree),
        });
        self.found.sys_path.push(SysPath { folder, line: line_at(self.source, offset), lazy: self.lazy });
    }

    fn sys_path_list(&mut self, added: Option<&'a Expr>, offset: usize) {
        match added {
            Some(Expr::List(list)) => list.elts.iter().for_each(|folder| self.sys_path(Some(folder), offset)),
            Some(Expr::Tuple(list)) => list.elts.iter().for_each(|folder| self.sys_path(Some(folder), offset)),
            _ => self.sys_path(None, offset),
        }
    }

    /// `os.getcwd()` and `Path.cwd()`, also inside `str()` or behind a name.
    fn is_working_directory(&self, expr: &'a Expr, depth: usize) -> bool {
        match expr {
            Expr::Name(name) if depth < 16 => {
                self.names.get(name.id.as_str()).is_some_and(|value| self.is_working_directory(value, depth + 1))
            }
            Expr::Call(call) => match dotted(&call.func).as_deref() {
                Some("os.getcwd" | "getcwd" | "Path.cwd" | "pathlib.Path.cwd") => true,
                Some("str") => call.arguments.args.first().is_some_and(|arg| self.is_working_directory(arg, depth)),
                _ => false,
            },
            _ => false,
        }
    }

    /// The tree-relative path of an expression built from `__file__`.
    fn path(&self, expr: &'a Expr, depth: usize) -> Option<String> {
        // An assignment can refer to itself: `root = root.parent`.
        if depth > 16 {
            return None;
        }
        match expr {
            Expr::Name(name) if name.id.as_str() == "__file__" => Some(self.file.to_owned()),
            Expr::Name(name) => self.path(self.names.get(name.id.as_str())?, depth + 1),
            Expr::Attribute(attribute) if attribute.attr.as_str() == "parent" => {
                parent(&self.path(&attribute.value, depth + 1)?)
            }
            // `parents[1]` is `parent.parent`.
            Expr::Subscript(subscript) => match (&*subscript.value, &*subscript.slice) {
                (Expr::Attribute(attribute), Expr::NumberLiteral(number)) if attribute.attr.as_str() == "parents" => {
                    let Number::Int(index) = &number.value else { return None };
                    let start = self.path(&attribute.value, depth + 1)?;
                    (0..=index.as_usize()?).try_fold(start, |path, _| parent(&path))
                }
                _ => None,
            },
            Expr::BinOp(op) if matches!(op.op, Operator::Div) => {
                join(&self.path(&op.left, depth + 1)?, text(&op.right)?)
            }
            Expr::Call(call) => {
                let args = &call.arguments.args;
                if let Expr::Attribute(method) = &*call.func
                    && matches!(method.attr.as_str(), "resolve" | "absolute" | "as_posix")
                {
                    return self.path(&method.value, depth + 1);
                }
                match dotted(&call.func)?.rsplit('.').next()? {
                    "dirname" => parent(&self.path(args.first()?, depth + 1)?),
                    "abspath" | "realpath" | "normpath" | "fspath" | "str" | "Path" => {
                        self.path(args.first()?, depth + 1)
                    }
                    "join" => {
                        let base = self.path(args.first()?, depth + 1)?;
                        args.iter().skip(1).try_fold(base, |base, part| join(&base, text(part)?))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

impl<'a> Visitor<'a> for Scanner<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::Import(import) => {
                for alias in &import.names {
                    self.import(alias.name.as_str().to_owned(), usize::from(import.range.start()));
                }
            }
            Stmt::ImportFrom(import) => {
                if import.level == 0
                    && let Some(module) = &import.module
                {
                    for alias in &import.names {
                        let name = format!("{}.{}", module.as_str(), alias.name.as_str());
                        self.import(name, usize::from(import.range.start()));
                    }
                } else if import.level > 0 {
                    for alias in &import.names {
                        let module = import.module.as_ref().map(|module| format!("{}.", module.as_str())).unwrap_or_default();
                        self.at_load(import.level, &format!("{module}{}", alias.name.as_str()));
                    }
                }
            }
            Stmt::Try(stmt) => {
                let catches = stmt.handlers.iter().any(catches_import_error);
                let body_guard = if catches { Guard::Optional } else { self.guard.clone() };
                let first = self.found.imports.len();
                self.with_guard(body_guard, &stmt.body);
                let instead_of: Vec<String> =
                    self.found.imports[first..].iter().map(|i| i.module.clone()).collect();
                for handler in &stmt.handlers {
                    let ExceptHandler::ExceptHandler(inner) = handler;
                    let guard = if catches_import_error(handler)
                        && self.guard == Guard::Required
                        && !instead_of.is_empty()
                    {
                        Guard::Fallback { instead_of: instead_of.clone() }
                    } else {
                        self.guard.clone()
                    };
                    self.with_guard(guard, &inner.body);
                }
                self.visit_body(&stmt.orelse);
                self.visit_body(&stmt.finalbody);
            }
            Stmt::If(stmt) => {
                self.visit_expr(&stmt.test);
                self.with_type_checking(is_type_checking(&stmt.test), &stmt.body);
                let negated = matches!(&*stmt.test, Expr::UnaryOp(not)
                    if matches!(not.op, UnaryOp::Not) && is_type_checking(&not.operand));
                for clause in &stmt.elif_else_clauses {
                    let type_checking = match &clause.test {
                        Some(test) => {
                            self.visit_expr(test);
                            negated || is_type_checking(test)
                        }
                        None => negated,
                    };
                    self.with_type_checking(type_checking, &clause.body);
                }
            }
            // The body runs later, outside the `try` that surrounds the definition.
            Stmt::FunctionDef(_) => {
                let outer = std::mem::replace(&mut self.guard, Guard::Required);
                let lazy = std::mem::replace(&mut self.lazy, true);
                let names = self.names.clone();
                visitor::walk_stmt(self, stmt);
                (self.guard, self.lazy, self.names) = (outer, lazy, names);
            }
            Stmt::Assign(assign) => {
                visitor::walk_stmt(self, stmt);
                if let [Expr::Name(name)] = assign.targets.as_slice() {
                    self.names.insert(name.id.as_str(), &assign.value);
                }
            }
            Stmt::AugAssign(assign) => {
                if dotted(&assign.target).is_some_and(|list| is_sys_path(&list)) {
                    self.sys_path_list(Some(&assign.value), usize::from(assign.range.start()));
                }
                visitor::walk_stmt(self, stmt);
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if let Expr::Call(call) = expr {
            self.call(call);
        }
        visitor::walk_expr(self, expr);
    }
}

/// `sys.path`, also as `os.sys.path` or after `import sys as _sys`.
fn is_sys_path(list: &str) -> bool {
    let mut parts = list.rsplit('.');
    parts.next() == Some("path") && parts.next().is_some_and(|module| module.trim_start_matches('_') == "sys")
}

fn catches_import_error(handler: &ExceptHandler) -> bool {
    fn names(expr: &Expr) -> bool {
        match expr {
            Expr::Tuple(tuple) => tuple.elts.iter().any(names),
            Expr::Name(name) => matches!(name.id.as_str(), "ImportError" | "ModuleNotFoundError"),
            Expr::Attribute(a) => matches!(a.attr.as_str(), "ImportError" | "ModuleNotFoundError"),
            _ => false,
        }
    }
    let ExceptHandler::ExceptHandler(handler) = handler;
    handler.type_.as_deref().is_some_and(names)
}

fn is_type_checking(test: &Expr) -> bool {
    match test {
        Expr::Name(name) => name.id.as_str() == "TYPE_CHECKING",
        Expr::Attribute(attribute) => attribute.attr.as_str() == "TYPE_CHECKING",
        Expr::BoolOp(op) => matches!(op.op, BoolOp::And) && op.values.iter().any(is_type_checking),
        _ => false,
    }
}

fn text(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::StringLiteral(literal) => Some(literal.value.to_str()),
        _ => None,
    }
}

pub fn dotted(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Name(name) => Some(name.id.as_str().to_owned()),
        Expr::Attribute(a) => Some(format!("{}.{}", dotted(&a.value)?, a.attr.as_str())),
        _ => None,
    }
}

fn parent(path: &str) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    Some(path.rsplit_once('/').map_or(String::new(), |(parent, _)| parent.to_owned()))
}

/// Joins two tree-relative paths. None when the result leaves the tree.
pub fn join(base: &str, more: &str) -> Option<String> {
    if more.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = base.split('/').filter(|p| !p.is_empty()).collect();
    for part in more.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guards(source: &str) -> Vec<(String, Guard)> {
        scan(source, "pkg/a.py").unwrap().imports.into_iter().map(|i| (i.module, i.guard)).collect()
    }

    #[test]
    fn only_a_try_that_catches_import_error_makes_an_import_optional() {
        for handler in ["ImportError", "ModuleNotFoundError", "(OSError, ImportError)"] {
            let source = format!("try:\n    import a\nexcept {handler}:\n    pass\n");
            assert_eq!(guards(&source), [("a".into(), Guard::Optional)], "{handler}");
        }
        for source in [
            "try:\n    import a\nexcept ValueError:\n    pass\n",
            "try:\n    import a\nfinally:\n    pass\n",
            "try:\n    pass\nexcept ImportError:\n    pass\nelse:\n    import a\n",
            "try:\n    def f():\n        import a\nexcept ImportError:\n    pass\n",
        ] {
            assert_eq!(guards(source), [("a".into(), Guard::Required)], "{source}");
        }
    }

    #[test]
    fn a_handler_import_is_a_fallback_for_the_body() {
        let found = guards("try:\n    import tomllib\nexcept ImportError:\n    import tomli\n");
        assert_eq!(found[1], ("tomli".into(), Guard::Fallback { instead_of: vec!["tomllib".into()] }));
    }

    #[test]
    fn the_else_branch_of_type_checking_is_required() {
        let found = guards("if TYPE_CHECKING:\n    import a\nelse:\n    import b\n");
        assert_eq!(found, [("a".into(), Guard::Optional), ("b".into(), Guard::Required)]);
        let found = guards("if not typing.TYPE_CHECKING:\n    import a\nelse:\n    import b\n");
        assert_eq!(found, [("a".into(), Guard::Required), ("b".into(), Guard::Optional)]);
    }

    #[test]
    fn names_lines_and_relative_imports() {
        let found = scan("import a.b\nfrom c.d import e\nfrom . import f\nimportlib.import_module('g')\n", "a.py");
        let found: Vec<_> = found.unwrap().imports.into_iter().map(|i| (i.module, i.line)).collect();
        assert_eq!(found, [("a.b".into(), 1), ("c.d.e".into(), 2), ("g".into(), 4)]);
    }

    #[test]
    fn sys_path_additions_are_read_when_literal() {
        let folder = |source: &str| scan(source, "tools/run/a.py").unwrap().sys_path.remove(0).folder;
        let in_tree = |path: &str| Some(Folder::InTree(path.into()));
        assert_eq!(folder("sys.path.append('lib')\n"), Some(Folder::Relative("lib".into())));
        assert_eq!(folder("sys.path.insert(0, os.path.join(os.path.dirname(__file__), '..', 'lib'))\n"), in_tree("tools/lib"));
        assert_eq!(folder("ROOT = Path(__file__).resolve().parent\nsys.path.append(str(ROOT / 'lib'))\n"), in_tree("tools/run/lib"));
        assert_eq!(folder("sys.path.append(find())\n"), None);
    }

    #[test]
    fn every_usual_spelling_of_a_sys_path_addition_is_read() {
        let source = "_sys.path.insert(0, 'a')\nos.sys.path.append('b')\nsys.path.extend(['c', x])\nsys.path += ['d']\n\
                      site.addsitedir('e')\nsys.path.append(os.getcwd())\nother.path.append('f')\n";
        let found: Vec<_> = scan(source, "a.py").unwrap().sys_path.into_iter().map(|added| added.folder).collect();
        let relative = |path: &str| Some(Folder::Relative(path.into()));
        assert_eq!(found, [relative("a"), relative("b"), relative("c"), None, relative("d"), relative("e"), relative("")]);
    }

    #[test]
    fn a_function_can_extend_sys_path_for_its_own_import() {
        let source = "def load():\n    try:\n        import far\n    except ImportError:\n        pass\n    \
                      root = Path(__file__).resolve().parents[1]\n    src = root / 'far/src'\n    \
                      sys.path.insert(0, str(src))\n    import far\n";
        let found = scan(source, "tools/run/a.py").unwrap();
        let folder = Some(Folder::InTree("tools/far/src".into()));
        assert_eq!(found.sys_path, [SysPath { folder, line: 8, lazy: true }]);
        let guards: Vec<_> = found.imports.into_iter().map(|i| i.guard).collect();
        assert_eq!(guards, [Guard::Optional, Guard::Required]);
    }

    #[test]
    fn a_syntax_error_has_a_line() {
        assert_eq!(scan("import a\nprint 'x'\n", "a.py").unwrap_err().0, 2);
    }
}
