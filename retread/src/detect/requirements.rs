//! Requirement text and requirements files. Every line is used or becomes a note.
use super::{
    environment,
    imports::join,
    tree::{Files, Note, child, folder_of},
};
use crate::types::{Code, Location, PackageName, Problem, Requirement, Result, Source};
use pep508_rs::{Pep508Url, VersionOrUrl};
use serde::{Deserialize, Serialize};
use std::{collections::{BTreeMap, BTreeSet}, convert::Infallible, fmt, path::Path, str::FromStr};

/// What a requirements file and the files it includes say. All locations are relative to the source tree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requirements {
    pub entries: Vec<Requirement>,
    pub constraints: Vec<Requirement>,
    /// Repositories without a package name, as pip allows. They have the name of the repository until its project is read.
    pub unnamed: Vec<Requirement>,
    pub local: Vec<Local>,
    pub indexes: Vec<Index>,
    /// Entries of environment.yml, whose names are conda's.
    pub conda: Vec<CondaEntry>,
    /// What an exported environment.yml lists, with its version. It is added when the code imports it.
    pub offered: BTreeMap<PackageName, String>,
    pub notes: Vec<Note>,
    /// Every file that was read.
    pub files: BTreeSet<String>,
}

/// `-e ./folder[extra]` or a plain path: a project in the same source tree.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Local {
    pub dir: String,
    pub extras: Vec<String>,
    pub at: Location,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CondaEntry {
    pub name: String,
    /// In conda's syntax.
    pub version: String,
    pub at: Location,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub url: String,
    pub at: Location,
}

/// The URL as written. `pep508_rs::VerbatimUrl` would expand environment variables.
#[derive(Clone, Debug)]
struct RawUrl(String);

impl fmt::Display for RawUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Pep508Url for RawUrl {
    type Err = Infallible;
    fn parse_url(url: &str, _working_dir: Option<&Path>) -> std::result::Result<Self, Infallible> {
        Ok(Self(url.trim().to_owned()))
    }
}

/// Parses one PEP 508 requirement. The error is the reason in words.
pub fn parse_requirement(text: &str, at: Location) -> std::result::Result<Requirement, String> {
    let parsed = pep508_rs::Requirement::<RawUrl>::from_str(text).map_err(|e| e.message.to_string())?;
    let (specifier, source) = match &parsed.version_or_url {
        None => (String::new(), Source::Registry { index: None }),
        Some(VersionOrUrl::VersionSpecifier(version)) => (version.to_string(), Source::Registry { index: None }),
        Some(VersionOrUrl::Url(url)) => (String::new(), url_source(&url.0)?),
    };
    Ok(Requirement {
        name: PackageName::new(parsed.name.as_ref()),
        extras: parsed.extras.iter().map(ToString::to_string).collect(),
        specifier,
        marker: parsed.marker.try_to_string(),
        source,
        at,
    })
}

fn url_source(url: &str) -> std::result::Result<Source, String> {
    if has_secret(url) {
        return Err("its URL has credentials or a variable, which must not reach the lock".into());
    }
    let Some(git) = url.strip_prefix("git+") else {
        return if url.starts_with("https://") || url.starts_with("http://") {
            Ok(Source::Url { url: url.to_owned() })
        } else {
            Err("only git and http(s) URLs can be used".into())
        };
    };
    let (address, fragment) = git.split_once('#').unwrap_or((git, ""));
    let subdirectory = fragment_value(fragment, "subdirectory").map(str::to_owned);
    let host = address.find("://").map_or(0, |at| at + 3);
    let path = address[host..].find('/').map_or(address.len(), |at| host + at);
    let (url, rev) = match address[path..].rfind('@') {
        Some(at) => (&address[..path + at], Some(address[path + at + 1..].to_owned())),
        None => (address, None),
    };
    Ok(Source::Git { url: url.to_owned(), rev, subdirectory })
}

fn fragment_value<'a>(fragment: &'a str, key: &str) -> Option<&'a str> {
    fragment.split('&').find_map(|part| part.strip_prefix(key)?.strip_prefix('='))
}

/// `user:password@` or `${TOKEN}`. The user name alone, as in `ssh://git@host`, is not a secret.
fn has_secret(url: &str) -> bool {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = after_scheme.split('/').next().unwrap_or_default();
    let token_as_user = url.contains("http") && host.contains('@');
    url.contains("${") || token_as_user || host.split_once('@').is_some_and(|(user, _)| user.contains(':'))
}

/// Reads `file` and everything it includes. `dir` is the project folder, `projects` are all project folders of the tree.
pub fn read(files: &Files, file: &str, dir: &str, projects: &BTreeSet<String>) -> Result<Requirements> {
    read_all(files, &[file], dir, projects)
}

/// Several files as one, requirements files and environment.yml.
pub fn read_all(files: &Files, names: &[&str], dir: &str, projects: &BTreeSet<String>) -> Result<Requirements> {
    let mut reader = Reader { files, dir, projects, out: Requirements::default() };
    for name in names {
        if environment::is_environment_file(name) { reader.environment(name)? } else { reader.file(name, false)? }
    }
    Ok(reader.out)
}

/// The files that `-r` and `-c` lines of `text` name, relative to the source tree.
pub fn included(text: &str, file: &str) -> Vec<String> {
    if environment::is_environment_file(file) {
        let pip = environment::parse(text).map(|read| read.pip).unwrap_or_default();
        return pip.iter().flat_map(|(line, _)| included(line, &child(folder_of(file), "requirements.txt"))).collect();
    }
    logical_lines(text)
        .iter()
        .filter_map(|(_, line)| match option(line)? {
            ("-r" | "--requirement" | "-c" | "--constraint", target) => join(folder_of(file), target),
            _ => None,
        })
        .collect()
}

struct Reader<'a> {
    files: &'a Files,
    dir: &'a str,
    projects: &'a BTreeSet<String>,
    out: Requirements,
}

impl Reader<'_> {
    fn note(&mut self, subject: &str, reason: impl Into<String>, at: &Location) {
        self.out.notes.push(Note { subject: subject.to_owned(), reason: reason.into(), at: at.clone() });
    }

    fn file(&mut self, file: &str, constraint: bool) -> Result<()> {
        if !self.out.files.insert(file.to_owned()) {
            return Ok(());
        }
        let Some(text) = self.files.texts.get(file) else {
            return Err(Problem::new(
                Code::SourceInvalid,
                format!("cannot read the requirements file `{file}`"),
                vec!["it is named by another file but is not in the source tree".into()],
                Some(Location { file: file.to_owned(), line: None }),
                "correct the `-r` or `-c` line, or add the file".into(),
            ));
        };
        for (number, line) in logical_lines(text) {
            self.line(&line, constraint, &Location { file: file.to_owned(), line: Some(number) })?;
        }
        Ok(())
    }

    fn line(&mut self, line: &str, constraint: bool, at: &Location) -> Result<()> {
        match option(line) {
            Some(("-r" | "--requirement", target)) => self.include(target, constraint, at)?,
            Some(("-c" | "--constraint", target)) => self.include(target, true, at)?,
            Some(("-e" | "--editable", target)) => self.source(target, true, constraint, at),
            Some(("-i" | "--index-url" | "--extra-index-url", url)) => self.index(url, at),
            Some((name, _)) => self.note(name, "this requirements file option is not used", at),
            None => self.source(line, false, constraint, at),
        }
        Ok(())
    }

    fn environment(&mut self, file: &str) -> Result<()> {
        self.out.files.insert(file.to_owned());
        let at = |line| Location { file: file.to_owned(), line };
        let text = self.files.texts.get(file).map(String::as_str).unwrap_or_default();
        let read = match environment::parse(text) {
            Ok(read) => read,
            Err(why) => {
                self.note(file, format!("it cannot be read, so only the imports tell what is needed: {why}"), &at(None));
                return Ok(());
            }
        };
        if !read.export {
            for (entry, line) in &read.conda {
                let spec = environment::spec(entry);
                self.out.conda.push(CondaEntry { name: spec.name.to_lowercase(), version: spec.version, at: at(Some(*line)) });
            }
            return read.pip.iter().try_for_each(|(entry, line)| self.line(entry, false, &at(Some(*line))));
        }
        let exact = |version: &str| version.strip_prefix("==").unwrap_or_default().to_owned();
        for (entry, _) in &read.conda {
            let spec = environment::spec(entry);
            self.out.offered.insert(PackageName::new(spec.name), exact(&spec.version));
        }
        for (entry, line) in &read.pip {
            match parse_requirement(entry, at(Some(*line))) {
                Ok(r) if matches!(r.source, Source::Registry { .. }) => {
                    self.out.offered.insert(r.name, exact(&r.specifier));
                }
                _ => self.line(entry, false, &at(Some(*line)))?,
            }
        }
        let count = read.conda.len() + read.pip.len();
        let reason = format!(
            "it is an export of {count} installed packages, so the ones that the code imports are added, and the exported versions are used where they fit"
        );
        self.note(file, reason, &at(None));
        Ok(())
    }

    fn include(&mut self, target: &str, constraint: bool, at: &Location) -> Result<()> {
        if target.contains("://") {
            self.note("requirements file", "it is included by URL, which is not followed; copy its entries to pixi.retread.toml", at);
            return Ok(());
        }
        match join(folder_of(&at.file), target) {
            Some(file) => self.file(&file, constraint),
            None => {
                self.note(target, "the included file is outside the source tree; copy its entries to pixi.retread.toml", at);
                Ok(())
            }
        }
    }

    fn index(&mut self, url: &str, at: &Location) {
        if has_secret(url) {
            self.note("package index", "its URL has credentials or a variable; add the index to pixi.retread.toml", at);
        } else if url.trim_end_matches('/') != "https://pypi.org/simple" {
            self.out.indexes.push(Index { url: url.to_owned(), at: at.clone() });
        }
    }

    fn source(&mut self, text: &str, editable: bool, constraint: bool, at: &Location) {
        let (text, options) = match text.find(" --") {
            Some(end) => (text[..end].trim_end(), text[end..].trim_start()),
            None => (text, ""),
        };
        if !options.is_empty() {
            let name = options.split(['=', ' ']).next().unwrap_or(options);
            self.note(text, format!("its option `{name}` is not used"), at);
        }
        let before_url = text.split_once("://").map(|(before, _)| before);
        let path_like = text.split([';', '@', '[', ' ']).next().is_some_and(|first| first.contains('/'));
        if before_url.is_none() && (editable || text.starts_with('.') || path_like) {
            return self.local(text, at);
        }
        let named = match before_url {
            Some(before) if !before.contains('@') => match url_name(text) {
                Some(name) => format!("{name} @ {text}"),
                None if repository_name(text).is_some() && !constraint => {
                    let named = format!("{} @ {text}", repository_name(text).unwrap_or_default());
                    return match parse_requirement(&named, at.clone()) {
                        Ok(requirement) => self.out.unnamed.push(requirement),
                        Err(why) => self.note("requirement by URL", why, at),
                    };
                }
                None => return self.note("requirement by URL", "the URL does not state the package name; add it to pixi.retread.toml", at),
            },
            _ => text.to_owned(),
        };
        match parse_requirement(&named, at.clone()) {
            Ok(requirement) if constraint => self.out.constraints.push(requirement),
            Ok(requirement) => self.out.entries.push(requirement),
            Err(why) if has_secret(text) => self.note("requirement by URL", why, at),
            Err(why) => self.note(text, format!("the line is not a valid requirement: {why}"), at),
        }
    }

    fn local(&mut self, text: &str, at: &Location) {
        let text = text.split(';').next().unwrap_or(text).trim();
        let (path, extras) = match text.strip_suffix(']').and_then(|t| t.split_once('[')) {
            Some((path, extras)) => (path, extras.split(',').map(|e| e.trim().to_owned()).collect()),
            None => (text, Vec::new()),
        };
        // pip takes the path from the working directory, which is normally the project folder.
        let candidates = [join(self.dir, path), join(folder_of(&at.file), path)];
        match candidates.into_iter().flatten().find(|dir| self.projects.contains(dir)) {
            Some(dir) => self.out.local.push(Local { dir, extras, at: at.clone() }),
            None => self.note(path, "this path is not a Python project in the same source; add it to pixi.retread.toml", at),
        }
    }
}

/// The package name that a bare URL states: `#egg=name` or a wheel file name.
fn url_name(url: &str) -> Option<&str> {
    let url = url.split_whitespace().next()?;
    let (address, fragment) = url.split_once('#').unwrap_or((url, ""));
    match fragment_value(fragment, "egg") {
        Some(egg) => egg.split('[').next(),
        None => address.rsplit('/').next()?.strip_suffix(".whl")?.split('-').next(),
    }
}

/// `dllogger` in `git+https://github.com/NVIDIA/dllogger.git@main`.
fn repository_name(url: &str) -> Option<&str> {
    let address = url.strip_prefix("git+")?.split(['#', ' ', ';']).next()?;
    let last = address.rsplit('/').next()?.split('@').next()?;
    let name = last.strip_suffix(".git").unwrap_or(last);
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))).then_some(name)
}

/// Splits an option line in its name and value: `-r a.txt`, `-ra.txt`, `--requirement=a.txt`.
fn option(line: &str) -> Option<(&str, &str)> {
    if !line.starts_with('-') {
        return None;
    }
    let end = if line.starts_with("--") {
        line.find(['=', ' ', '\t']).unwrap_or(line.len())
    } else {
        line.char_indices().nth(2).map_or(line.len(), |(at, _)| at)
    };
    Some((&line[..end], line[end..].trim_start_matches(['=', ' ', '\t']).trim_end()))
}

/// Lines with continuations joined and comments removed, each with the number of its first line.
fn logical_lines(text: &str) -> Vec<(usize, String)> {
    let mut lines = Vec::new();
    let mut open: Option<(usize, String)> = None;
    for (index, raw) in text.lines().enumerate() {
        let (number, mut line) = open.take().unwrap_or((index + 1, String::new()));
        match raw.strip_suffix('\\') {
            Some(start) if !raw.trim_start().starts_with('#') => {
                line.push_str(start);
                open = Some((number, line));
            }
            _ => {
                line.push_str(raw);
                lines.push((number, line));
            }
        }
    }
    lines.extend(open);
    lines
        .into_iter()
        .map(|(number, line)| {
            let line = if line.trim_start().starts_with('#') { "" } else { line.split(" #").next().unwrap_or("") };
            (number, line.trim().to_owned())
        })
        .filter(|(_, line)| !line.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(texts: &[(&str, &str)]) -> Files {
        let mut files = Files::default();
        for (name, text) in texts {
            files.texts.insert((*name).into(), (*text).into());
        }
        files
    }

    fn read_root(texts: &[(&str, &str)], projects: &[&str]) -> Result<Requirements> {
        let projects = projects.iter().map(|p| (*p).to_owned()).collect();
        read(&files(texts), "requirements.txt", "", &projects)
    }

    #[test]
    fn no_line_is_dropped_silently() {
        let text = "numpy>=1.26 # why\n-r more/base.txt\n-c limits.txt\n-e .\n-e ./sub[dev]\n./missing\n\
                    --extra-index-url https://download.pytorch.org/whl/cu128\n--pre\n--find-links=wheels\n";
        let texts = [("requirements.txt", text), ("more/base.txt", "scipy\n"), ("limits.txt", "scipy<1.15\n")];
        let read = read_root(&texts, &["", "sub"]).unwrap();
        let names: Vec<_> = read.entries.iter().map(|r| (r.name.as_str(), r.at.line)).collect();
        assert_eq!(names, [("numpy", Some(1)), ("scipy", Some(1))]);
        assert_eq!(read.constraints[0].specifier, "<1.15");
        assert_eq!(read.local.iter().map(|l| l.dir.as_str()).collect::<Vec<_>>(), ["", "sub"]);
        assert_eq!(read.local[1].extras, ["dev"]);
        assert_eq!(read.indexes[0].url, "https://download.pytorch.org/whl/cu128");
        assert_eq!(
            read.notes.iter().map(|n| n.subject.as_str()).collect::<Vec<_>>(),
            ["./missing", "--pre", "--find-links"]
        );
    }

    #[test]
    fn a_missing_included_file_is_a_problem() {
        assert!(read_root(&[("requirements.txt", "-r absent.txt\n")], &[""]).is_err());
    }

    #[test]
    fn continuations_and_invalid_lines() {
        let read = read_root(&[("requirements.txt", "a \\\n  >=1\nnot a requirement\n")], &[""]).unwrap();
        assert_eq!((read.entries[0].specifier.as_str(), read.entries[0].at.line), (">=1", Some(1)));
        assert_eq!(read.notes[0].at.line, Some(3));
    }

    #[test]
    fn urls_become_sources() {
        let text = "git+https://github.com/a/b.git@v1#egg=b&subdirectory=py\n\
                    c @ git+ssh://git@github.com/a/c.git\nhttps://x.org/d-1.0-py3-none-any.whl\n";
        let nameless = read_root(&[("requirements.txt", "git+https://github.com/NVIDIA/dllogger.git@v1\n")], &[""]).unwrap();
        assert_eq!(nameless.unnamed[0].name.as_str(), "dllogger");
        let read = read_root(&[("requirements.txt", text)], &[""]).unwrap();
        let git = |url: &str, rev: Option<&str>, sub: Option<&str>| Source::Git {
            url: url.into(),
            rev: rev.map(Into::into),
            subdirectory: sub.map(Into::into),
        };
        assert_eq!(read.entries[0].source, git("https://github.com/a/b.git", Some("v1"), Some("py")));
        assert_eq!(read.entries[1].source, git("ssh://git@github.com/a/c.git", None, None));
        assert_eq!(read.entries[2].name.as_str(), "d");
    }

    #[test]
    fn secrets_are_not_repeated() {
        let text = "--index-url https://user:hunter2@x.org/simple\ngit+https://${TOKEN}@github.com/a/b.git#egg=b\n";
        let read = read_root(&[("requirements.txt", text)], &[""]).unwrap();
        assert!(read.entries.is_empty() && read.indexes.is_empty());
        assert_eq!(read.notes.len(), 2);
        assert!(!format!("{read:?}").contains("hunter2") && !format!("{read:?}").contains("TOKEN"));
    }
}
