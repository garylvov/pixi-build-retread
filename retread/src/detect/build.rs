//! Whether a project that detection wants to add can be built here. A project that the user states is never asked: if that one
//! does not build, pixi has to say so.
use crate::{
    store::Store,
    tools,
    types::{Code, Problem, Result},
};
use sha2::{Digest, Sha256};
use std::{
    path::Path,
    process::Command,
};

/// Endings of files that a compiler reads, and files that start a build of native code.
const COMPILED: [&str; 10] = ["c", "cc", "cpp", "cxx", "cu", "pyx", "rs", "f90", "swg", "i"];
const BUILD_FILES: [&str; 3] = ["CMakeLists.txt", "Cargo.toml", "meson.build"];

/// The error of the build when `folder` does not build. The text gets into the committed lock, so it names no folder of this
/// machine.
pub(super) fn error(store: &Store, root: &Path, folder: &Path, python: &str) -> Result<Option<String>> {
    let key = format!("{:x}", Sha256::digest(format!("{} {python}", super::source_key(folder)?)));
    let problem = |code: Code, why: String| {
        let what = format!("cannot build {}", folder.display());
        Problem::new(code, what, vec![why], None, "correct the build of this project".into())
    };
    let built = store.cached("project-builds", &key, |dir| {
        let scratch = store.scratch()?;
        let uv = tools::uv()?;
        let mut command = Command::new(&uv.path);
        command
            .args(["build", "--wheel", "--no-progress", "--color", "never", "--python", python, "--out-dir"])
            .arg(scratch.path())
            .arg(folder);
        let output = store.run_build(&folder.strip_prefix(root).unwrap_or(folder).display().to_string(), &mut command)
            .map_err(|e| problem(Code::ToolMissing, e.to_string()))?;
        if output.status.success() {
            return std::fs::write(dir.join("built"), "").map_err(|e| problem(Code::FileAccess, e.to_string()));
        }
        let text = String::from_utf8_lossy(&output.stderr).replace(&format!("{}/", root.display()), "");
        Err(problem(Code::BuildFailed, tools::first_error(&text)))
    });
    match built {
        Ok(_) => Ok(None),
        Err(problem) if problem.code == Code::BuildFailed => Ok(Some(problem.why.join("\n"))),
        Err(problem) => Err(problem),
    }
}

pub(super) fn has_native_code(folder: &Path) -> bool {
    ignore::WalkBuilder::new(folder).build().flatten().any(|entry| {
        let path = entry.path();
        let named = |list: &[&str], part: Option<&std::ffi::OsStr>| part.and_then(|p| p.to_str()).is_some_and(|p| list.contains(&p));
        path.is_file() && (named(&COMPILED, path.extension()) || named(&BUILD_FILES, path.file_name()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_error_is_shown_and_pure_python_is_not_built() {
        let text = "-- Configuring done\nCMake Error at CMakeLists.txt:10 (add_library):\n  Cannot find source file:\n\n    api.cpp\n  /tmp/x1\n";
        assert_eq!(tools::first_error(text), "CMake Error at CMakeLists.txt:10 (add_library): Cannot find source file: api.cpp <path>");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.py"), "").unwrap();
        assert!(!has_native_code(dir.path()));
        std::fs::write(dir.path().join("a.cpp"), "").unwrap();
        assert!(has_native_code(dir.path()));
    }
}
