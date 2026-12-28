//! conda's environment.yml.
use serde_yaml::Value;

/// An entry with the line it stands on.
pub type Entry = (String, usize);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Environment {
    pub conda: Vec<Entry>,
    /// The lines of its `pip:` lists, in the syntax of requirements.txt.
    pub pip: Vec<Entry>,
    /// It lists what was installed once, with builds, and not what the code needs.
    pub export: bool,
}

/// One conda entry such as `pytorch::pytorch=2.5=py3.10_cuda12.4_0`.
#[derive(Debug, PartialEq, Eq)]
pub struct Spec<'a> {
    pub name: &'a str,
    /// In conda's syntax, `*` for any.
    pub version: String,
    pub build: bool,
}

pub fn is_environment_file(name: &str) -> bool {
    matches!(name.rsplit('/').next(), Some("environment.yml" | "environment.yaml"))
}

pub fn parse(text: &str) -> Result<Environment, String> {
    let value: Value = serde_yaml::from_str(text).map_err(|e| e.to_string())?;
    let list = value.get("dependencies").and_then(Value::as_sequence).ok_or("it has no list `dependencies`")?;
    // The parser does not tell lines. An entry is the first one of its text.
    let line_of = |entry: &str| {
        let starts = |line: &str| line.trim_start().strip_prefix('-').is_some_and(|l| l.trim_start().trim_start_matches(['"', '\'']).starts_with(entry));
        text.lines().position(starts).map_or(1, |index| index + 1)
    };
    let mut out = Environment::default();
    for item in list {
        if let Some(entry) = item.as_str() {
            out.conda.push((entry.trim().to_owned(), line_of(entry)));
        } else if let Some(pip) = item.get("pip").and_then(Value::as_sequence) {
            let entries = pip.iter().filter_map(Value::as_str);
            out.pip.extend(entries.map(|entry| (entry.trim().to_owned(), line_of(entry))));
        } else {
            return Err("`dependencies` has an entry that is neither a text nor a `pip` list".into());
        }
    }
    let builds = out.conda.iter().filter(|(entry, _)| spec(entry).build).count();
    out.export = builds * 2 > out.conda.len();
    Ok(out)
}

pub fn spec(entry: &str) -> Spec<'_> {
    let entry = entry.rsplit("::").next().unwrap_or(entry).trim();
    let end = entry.find(|c: char| "=<>!~[ ".contains(c)).unwrap_or(entry.len());
    let (name, rest) = entry.split_at(end);
    let rest = rest.split('[').next().unwrap_or_default().trim();
    let (version, build) = if rest.starts_with(['<', '>', '!', '~']) || rest.starts_with("==") {
        (rest.replace(' ', ""), false)
    } else if let Some(fuzzy) = rest.strip_prefix('=') {
        // `=1.2=build` is exactly 1.2, `=1.2` is any 1.2.
        match fuzzy.split_once('=') {
            Some((version, _)) => (format!("=={version}"), true),
            None => (format!("={fuzzy}"), false),
        }
    } else {
        let mut words = rest.split_whitespace();
        let version = words.next().map(|v| format!("=={v}")).unwrap_or_default();
        (version, words.next().is_some())
    };
    Spec { name, version: if version.is_empty() { "*".into() } else { version }, build }
}

/// The version in PyPI's syntax, empty for any. None when PyPI's syntax cannot say it.
pub fn to_pypi(version: &str) -> Option<String> {
    if version == "*" {
        return Some(String::new());
    }
    if version.contains('|') {
        return None;
    }
    match version.strip_prefix('=').filter(|v| !v.starts_with('=')) {
        Some(fuzzy) => Some(format!("=={}.*", fuzzy.trim_end_matches(".*"))),
        None => Some(version.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_of_conda_are_understood() {
        let read = |entry: &'static str| {
            let spec = spec(entry);
            (spec.name, to_pypi(&spec.version), spec.build)
        };
        assert_eq!(read("tqdm"), ("tqdm", Some("".into()), false));
        assert_eq!(read("pytorch::pytorch=2.5"), ("pytorch", Some("==2.5.*".into()), false));
        assert_eq!(read("modelcif==0.7"), ("modelcif", Some("==0.7".into()), false));
        assert_eq!(read("numpy >=1.2, <2"), ("numpy", Some(">=1.2,<2".into()), false));
        assert_eq!(read("zlib=1.2.13=h166bdaf_4"), ("zlib", Some("==1.2.13".into()), true));
        assert_eq!(read("scipy 1.9.* py39_0"), ("scipy", Some("==1.9.*".into()), true));
        assert_eq!(read("scipy=1.9|1.10"), ("scipy", None, false));
    }

    #[test]
    fn a_file_has_conda_and_pip_entries_with_their_lines() {
        let read = parse("name: a\ndependencies:\n  - cmake\n  - pip:\n    - -r requirements.txt\n    - joblib\n").unwrap();
        assert_eq!(read.conda, [("cmake".to_owned(), 3)]);
        assert_eq!(read.pip, [("-r requirements.txt".to_owned(), 5), ("joblib".to_owned(), 6)]);
        assert!(!read.export);
        assert!(parse("dependencies:\n  - zlib=1.2.13=h1_4\n  - pip\n  - tk=8.6=h2_0\n").unwrap().export);
        assert!(parse("name: a\n").is_err());
    }
}
