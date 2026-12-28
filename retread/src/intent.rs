//! Reads the top-level pixi.retread.toml. A key that is not understood is an error, never ignored.
use crate::types::{Code, CondaRequirement, Environment, Location, PackageName, Platform, Problem, Requirement, Result, Source, Workspace};
use pep440_rs::{Version, VersionSpecifiers};
use std::{collections::BTreeMap, path::Component, path::Path, path::PathBuf, str::FromStr};
use toml_edit::{Document, InlineTable, Item, TableLike};

pub fn load(manifest: &Path) -> Result<Workspace> {
    let file = manifest.file_name().map_or_else(|| manifest.display().to_string(), |n| n.to_string_lossy().into_owned());
    let unreadable = |e: std::io::Error| {
        let fix = if manifest.with_file_name("pixi.toml").is_file() {
            "there is a pixi.toml, which is for pixi alone; to lock it with retread, rename it to pixi.retread.toml"
        } else {
            "write a pixi.retread.toml here, or name one with --manifest"
        };
        problem(Location { file: file.clone(), line: None }, format!("cannot read {}: {e}", manifest.display()), fix)
    };
    let absolute = std::path::absolute(manifest).map_err(unreadable)?;
    let text = std::fs::read_to_string(&absolute).map_err(unreadable)?;
    let doc = Document::parse(text.as_str()).map_err(|e| {
        let line = e.span().map(|s| line_of(&text, s.start));
        problem(Location { file: file.clone(), line }, format!("{file} is not valid TOML: {}", e.message()), "correct the syntax")
    })?;
    let root = absolute.parent().map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
    let reader = Reader { text: &text, file };
    let environments = reader.workspace(doc.as_table())?;
    Ok(Workspace { root, manifest: absolute, environments })
}

fn line_of(text: &str, offset: usize) -> usize {
    text.as_bytes()[..offset.min(text.len())].iter().filter(|&&b| b == b'\n').count() + 1
}

fn problem(at: Location, what: String, fix: &str) -> Box<Problem> {
    Problem::new(Code::ManifestInvalid, what, Vec::new(), Some(at), fix.to_string())
}

fn clash(what: String, first: &Location, second: &Location) -> Box<Problem> {
    let show = |l: &Location| format!("{} line {}", l.file, l.line.map_or_else(|| "?".to_string(), |n| n.to_string()));
    Problem::new(
        Code::EntriesContradict,
        what,
        vec![format!("first: {}", show(first)), format!("second: {}", show(second))],
        Some(second.clone()),
        "keep one of the two entries, or make them agree".to_string(),
    )
}

struct Entry<'a> {
    key: &'a str,
    item: &'a Item,
    at: Location,
}

/// A requirement and the `target.<selector>` table it was written in.
struct Scoped<T> {
    target: Option<(String, Location)>,
    value: T,
}

#[derive(Default)]
struct Feature {
    conda: Vec<Scoped<CondaRequirement>>,
    pypi: Vec<Scoped<Requirement>>,
    channels: Option<Vec<(i64, String)>>,
    platforms: Option<Vec<(String, Location)>>,
    extra_indexes: Vec<String>,
    overrides: Vec<Requirement>,
    activation: Vec<Scoped<(String, String)>>,
    system: Vec<(&'static str, String, Location)>,
}

struct Declared {
    name: String,
    features: Vec<String>,
    default_feature: bool,
    at: Location,
}

struct Head {
    channels: Vec<(i64, String)>,
    platforms: Vec<Platform>,
}

struct Reader<'a> {
    text: &'a str,
    file: String,
}

impl Reader<'_> {
    fn at(&self, span: Option<std::ops::Range<usize>>) -> Location {
        Location { file: self.file.clone(), line: span.map(|s| line_of(self.text, s.start)) }
    }

    fn entries<'t>(&self, table: &'t dyn TableLike) -> Vec<Entry<'t>> {
        table
            .iter()
            .filter_map(|(key, _)| table.get_key_value(key))
            .map(|(key, item)| Entry { key: key.get(), item, at: self.at(key.span().or_else(|| item.span())) })
            .collect()
    }

    fn table<'t>(&self, e: &Entry<'t>) -> Result<&'t dyn TableLike> {
        e.item.as_table_like().ok_or_else(|| problem(e.at.clone(), format!("`{}` must be a table", e.key), "write it as a table"))
    }

    fn string(&self, e: &Entry) -> Result<String> {
        e.item.as_str().map(str::to_string).ok_or_else(|| problem(e.at.clone(), format!("`{}` must be a string", e.key), "write it as a string"))
    }

    fn boolean(&self, e: &Entry) -> Result<bool> {
        e.item.as_bool().ok_or_else(|| problem(e.at.clone(), format!("`{}` must be true or false", e.key), "write true or false"))
    }

    fn strings(&self, e: &Entry) -> Result<Vec<String>> {
        let bad = || problem(e.at.clone(), format!("`{}` must be a list of strings", e.key), "write a list of strings");
        let array = e.item.as_array().ok_or_else(bad)?;
        array.iter().map(|v| v.as_str().map(str::to_string).ok_or_else(bad)).collect()
    }

    fn unknown(&self, e: &Entry, table: &str) -> Box<Problem> {
        problem(e.at.clone(), format!("`{}` in {table} is not supported by retread", e.key), "remove it, or use a form retread supports")
    }

    fn workspace(&self, root: &dyn TableLike) -> Result<Vec<Environment>> {
        let mut head = None;
        let mut default = Feature::default();
        let mut features: BTreeMap<String, Feature> = BTreeMap::new();
        let mut declared = Vec::new();
        for e in self.entries(root) {
            match e.key {
                "workspace" | "project" => head = Some(self.head(&e)?),
                "feature" => {
                    for f in self.entries(self.table(&e)?) {
                        if f.key == "default" {
                            return Err(self.unknown(&f, "[feature]"));
                        }
                        let mut feature = Feature::default();
                        for part in self.entries(self.table(&f)?) {
                            self.feature_entry(&mut feature, &part, false)?;
                        }
                        features.insert(f.key.to_string(), feature);
                    }
                }
                "environments" => declared = self.environments(&e)?,
                "$schema" | "tool" | "package" => {}
                "channels" | "platforms" | "channel-priority" | "solve-strategy" => return Err(self.unknown(&e, "the top level")),
                _ => self.feature_entry(&mut default, &e, true)?,
            }
        }
        let nowhere = Location { file: self.file.clone(), line: None };
        let head = head.ok_or_else(|| problem(nowhere.clone(), "there is no [workspace] table".to_string(), "add [workspace] with name, channels and platforms"))?;
        if !declared.iter().any(|d: &Declared| d.name == "default") {
            declared.insert(0, Declared { name: "default".to_string(), features: Vec::new(), default_feature: true, at: nowhere });
        }
        declared.iter().map(|d| self.compose(&head, &default, &features, d)).collect()
    }

    fn head(&self, e: &Entry) -> Result<Head> {
        let (mut channels, mut platforms) = (None, None);
        for w in self.entries(self.table(e)?) {
            match w.key {
                "channels" => channels = Some(self.channels(&w)?),
                "platforms" => platforms = Some(self.platforms(&w)?),
                "name" | "version" | "description" | "authors" | "license" | "license-file" | "readme" | "homepage" | "repository" | "documentation"
                | "preview" | "build-variants" | "build-variants-files" | "conda-pypi-map" | "channel-priority" | "solve-strategy"
                | "requires-pixi" | "target" | "s3-options" => {}
                _ => return Err(self.unknown(&w, "[workspace]")),
            }
        }
        let need = |key: &str| problem(e.at.clone(), format!("[workspace] has no `{key}`"), "add it");
        Ok(Head {
            channels: channels.ok_or_else(|| need("channels"))?,
            platforms: platforms.ok_or_else(|| need("platforms"))?,
        })
    }

    fn channels(&self, e: &Entry) -> Result<Vec<(i64, String)>> {
        let bad = || problem(e.at.clone(), "`channels` must list names or { channel, priority } tables".to_string(), "correct the list");
        let array = e.item.as_array().ok_or_else(bad)?;
        let mut out = Vec::new();
        for v in array.iter() {
            if let Some(name) = v.as_str() {
                out.push((0, name.to_string()));
                continue;
            }
            let table = v.as_inline_table().ok_or_else(bad)?;
            if table.iter().any(|(k, _)| k != "channel" && k != "priority") {
                return Err(bad());
            }
            let name = table.get("channel").and_then(|c| c.as_str()).ok_or_else(bad)?;
            let priority = match table.get("priority") {
                Some(p) => p.as_integer().ok_or_else(bad)?,
                None => 0,
            };
            out.push((priority, name.to_string()));
        }
        Ok(out)
    }

    fn platforms(&self, e: &Entry) -> Result<Vec<Platform>> {
        let bad = || problem(e.at.clone(), "`platforms` must list subdir names or tables".to_string(), "correct the list");
        let array = e.item.as_array().ok_or_else(bad)?;
        let mut out: Vec<Platform> = Vec::new();
        for v in array.iter() {
            let at = self.at(v.span());
            let platform = if let Some(s) = v.as_str() {
                Platform { name: s.to_string(), subdir: s.to_string(), virtual_packages: BTreeMap::new() }
            } else {
                let table = v.as_inline_table().ok_or_else(bad)?;
                let (mut name, mut subdir, mut virtual_packages) = (None, None, BTreeMap::new());
                for (key, value) in table.iter() {
                    let text = value.as_str().ok_or_else(|| problem(at.clone(), format!("platform key `{key}` must be a string"), "quote the value"))?.to_string();
                    match key {
                        "name" => name = Some(text),
                        "subdir" | "platform" => {
                            if subdir.replace(text).is_some() {
                                return Err(problem(at, "a platform has both `subdir` and `platform`".to_string(), "keep `subdir`"));
                            }
                        }
                        _ => {
                            let package = match key.trim_start_matches("__") {
                                "osx" => "macos",
                                k @ ("cuda" | "glibc" | "linux" | "macos" | "windows" | "amdgpu" | "archspec") => k,
                                _ => return Err(problem(at, format!("platform key `{key}` is not supported by retread"), "remove it")),
                            };
                            if virtual_packages.insert(package.to_string(), text).is_some() {
                                return Err(problem(at, format!("a platform declares `{package}` twice"), "keep one"));
                            }
                        }
                    }
                }
                let subdir = subdir.ok_or_else(|| problem(at.clone(), "a platform table has no `subdir`".to_string(), "add subdir"))?;
                Platform { name: name.unwrap_or_else(|| subdir.clone()), subdir, virtual_packages }
            };
            if out.iter().any(|p| p.name == platform.name) {
                return Err(problem(at, format!("platform `{}` is declared twice", platform.name), "give each platform its own name"));
            }
            out.push(platform);
        }
        Ok(out)
    }

    /// One key of the default feature (the top level) or of `[feature.X]`.
    fn feature_entry(&self, feature: &mut Feature, e: &Entry, top: bool) -> Result<()> {
        match e.key {
            "dependencies" | "pypi-dependencies" => self.dependencies(feature, e, None)?,
            "activation" => self.activation_env(feature, e, None)?,
            "tasks" => {}
            "description" if !top => {}
            "channels" if !top => feature.channels = Some(self.channels(e)?),
            "channel-priority" | "solve-strategy" if !top => {}
            "platforms" if !top => {
                let names = self.strings(e)?;
                feature.platforms = Some(names.into_iter().map(|n| (n, e.at.clone())).collect());
            }
            "target" => {
                for t in self.entries(self.table(e)?) {
                    for part in self.entries(self.table(&t)?) {
                        match part.key {
                            "dependencies" | "pypi-dependencies" => self.dependencies(feature, &part, Some((t.key.to_string(), t.at.clone())))?,
                            "activation" => self.activation_env(feature, &part, Some((t.key.to_string(), t.at.clone())))?,
                            "tasks" => {}
                            _ => return Err(self.unknown(&part, "a [target] table")),
                        }
                    }
                }
            }
            "pypi-options" => self.pypi_options(feature, e)?,
            "system-requirements" => self.system_requirements(feature, e)?,
            _ => return Err(self.unknown(e, if top { "the top level" } else { "a [feature] table" })),
        }
        Ok(())
    }

    /// Only `env` is read; scripts stay in the user's manifest.
    fn activation_env(&self, feature: &mut Feature, e: &Entry, target: Option<(String, Location)>) -> Result<()> {
        for part in self.entries(self.table(e)?) {
            if part.key == "env" {
                for v in self.entries(self.table(&part)?) {
                    feature.activation.push(Scoped { target: target.clone(), value: (v.key.to_string(), self.string(&v)?) });
                }
            }
        }
        Ok(())
    }

    /// The older way of stating virtual packages; merged into the platforms of each environment.
    fn system_requirements(&self, feature: &mut Feature, e: &Entry) -> Result<()> {
        for s in self.entries(self.table(e)?) {
            let (key, version) = match s.key {
                "cuda" => ("cuda", self.string(&s)?),
                "linux" => ("linux", self.string(&s)?),
                "macos" => ("macos", self.string(&s)?),
                "archspec" => ("archspec", self.string(&s)?),
                "libc" if s.item.as_str().is_some() => ("glibc", self.string(&s)?),
                "libc" => {
                    let mut version = None;
                    for f in self.entries(self.table(&s)?) {
                        match f.key {
                            "version" => version = Some(self.string(&f)?),
                            "family" if self.string(&f)? == "glibc" => {}
                            _ => return Err(self.unknown(&f, "[system-requirements] libc")),
                        }
                    }
                    ("glibc", version.ok_or_else(|| problem(s.at.clone(), "libc has no version".to_string(), "add it"))?)
                }
                _ => return Err(self.unknown(&s, "[system-requirements]")),
            };
            feature.system.push((key, version, s.at.clone()));
        }
        Ok(())
    }

    fn pypi_options(&self, feature: &mut Feature, e: &Entry) -> Result<()> {
        for o in self.entries(self.table(e)?) {
            match o.key {
                "extra-index-urls" => feature.extra_indexes.extend(self.strings(&o)?),
                // Passed through to the generated manifest; it does not change which requirements exist.
                "no-build-isolation" => {}
                "index-strategy" if self.string(&o)? == crate::emit::INDEX_STRATEGY => {}
                "index-strategy" => {
                    return Err(problem(
                        o.at.clone(),
                        format!("retread resolves only with index-strategy = \"{}\"", crate::emit::INDEX_STRATEGY),
                        "remove this line; retread writes that strategy itself",
                    ));
                }
                "dependency-overrides" => {
                    for d in self.entries(self.table(&o)?) {
                        feature.overrides.push(self.requirement(&d)?);
                    }
                }
                _ => return Err(self.unknown(&o, "[pypi-options]")),
            }
        }
        Ok(())
    }

    fn dependencies(&self, feature: &mut Feature, e: &Entry, target: Option<(String, Location)>) -> Result<()> {
        let mut seen: BTreeMap<String, Location> = BTreeMap::new();
        for d in self.entries(self.table(e)?) {
            let conda = e.key == "dependencies";
            let name = if conda { d.key.to_ascii_lowercase() } else { PackageName::new(d.key).as_str().to_string() };
            if let Some(first) = seen.insert(name.clone(), d.at.clone()) {
                return Err(clash(format!("`{name}` is listed twice"), &first, &d.at));
            }
            let target = target.clone();
            if conda {
                feature.conda.push(Scoped { target, value: CondaRequirement { name, spec: self.conda_spec(&d)?, at: d.at.clone() } });
            } else {
                feature.pypi.push(Scoped { target, value: self.requirement(&d)? });
            }
        }
        Ok(())
    }

    /// The version text, or for any other table form the TOML inline table itself.
    fn conda_spec(&self, d: &Entry) -> Result<String> {
        if let Some(s) = d.item.as_str() {
            return Ok(s.to_string());
        }
        let table = self.table(d)?;
        let mut inline = InlineTable::new();
        for f in self.entries(table) {
            match f.key {
                "version" | "build" | "build-number" | "channel" | "subdir" | "md5" | "sha256" | "file-name" | "license" | "url" | "path" | "git"
                | "branch" | "tag" | "rev" | "subdirectory" | "extras" | "flags" | "lfs" | "license-family" | "track-features" => {}
                _ => return Err(self.unknown(&f, "a conda dependency")),
            }
            let mut value = f.item.as_value().ok_or_else(|| self.unknown(&f, "a conda dependency"))?.clone();
            value.decor_mut().clear();
            inline.insert(f.key, value);
        }
        if inline.len() == 1 {
            if let Some(v) = inline.get("version").and_then(|v| v.as_str()) {
                return Ok(v.to_string());
            }
        }
        inline.fmt();
        Ok(inline.to_string().trim().to_string())
    }

    fn requirement(&self, d: &Entry) -> Result<Requirement> {
        let mut fields: BTreeMap<&str, String> = BTreeMap::new();
        let (mut extras, mut editable) = (Vec::new(), None);
        if let Some(s) = d.item.as_str() {
            fields.insert("version", s.to_string());
        } else {
            for f in self.entries(self.table(d)?) {
                match f.key {
                    "version" | "index" | "url" | "git" | "rev" | "tag" | "branch" | "subdirectory" | "path" | "env-markers" => {
                        fields.insert(f.key, self.string(&f)?);
                    }
                    "extras" => extras = self.strings(&f)?,
                    "editable" => editable = Some(self.boolean(&f)?),
                    _ => return Err(self.unknown(&f, "a PyPI dependency")),
                }
            }
        }
        let bad = |what: &str| problem(d.at.clone(), format!("`{}`: {what}", d.key), "correct this entry");
        let marker = fields.remove("env-markers");
        let version = fields.remove("version");
        let specifier = match version.as_deref().map(str::trim) {
            None | Some("*") => String::new(),
            Some(v) => {
                VersionSpecifiers::from_str(v).map_err(|_| bad("the version is not a PEP 440 specifier"))?;
                v.to_string()
            }
        };
        let kinds = ["url", "git", "path"].iter().filter(|k| fields.contains_key(**k)).count();
        if kinds > 1 {
            return Err(bad("more than one of url, git and path"));
        }
        if kinds == 1 && (version.is_some() || fields.contains_key("index")) {
            return Err(bad("version and index cannot be combined with url, git or path"));
        }
        let refs: Vec<String> = ["rev", "tag", "branch"].iter().filter_map(|k| fields.remove(*k)).collect();
        if refs.len() > 1 || (!refs.is_empty() && !fields.contains_key("git")) {
            return Err(bad("give at most one of rev, tag and branch, together with git"));
        }
        if editable.is_some() && !fields.contains_key("path") {
            return Err(bad("editable needs path"));
        }
        let subdirectory = fields.remove("subdirectory");
        if subdirectory.is_some() && !fields.contains_key("git") && !fields.contains_key("url") {
            return Err(bad("subdirectory needs git or url"));
        }
        let source = if let Some(url) = fields.remove("git") {
            Source::Git { url, rev: refs.into_iter().next(), subdirectory }
        } else if let Some(url) = fields.remove("url") {
            let url = match subdirectory {
                Some(s) => format!("{url}{}subdirectory={s}", if url.contains('#') { '&' } else { '#' }),
                None => url,
            };
            Source::Url { url }
        } else if let Some(path) = fields.remove("path") {
            // Not stating editable means not editable in pixi.
            Source::Path { path: normalize(Path::new(&path)), editable: editable == Some(true) }
        } else {
            Source::Registry { index: fields.remove("index") }
        };
        Ok(Requirement { name: PackageName::new(d.key), extras, specifier, marker, source, at: d.at.clone() })
    }

    fn environments(&self, e: &Entry) -> Result<Vec<Declared>> {
        let mut out = Vec::new();
        for env in self.entries(self.table(e)?) {
            let (mut features, mut default_feature) = (None, true);
            if env.item.as_array().is_some() {
                features = Some(self.strings(&env)?);
            } else {
                for f in self.entries(self.table(&env)?) {
                    match f.key {
                        "features" => features = Some(self.strings(&f)?),
                        "no-default-feature" => default_feature = !self.boolean(&f)?,
                        // Each environment is solved on its own.
                        "solve-group" => {}
                        _ => return Err(self.unknown(&f, "an environment")),
                    }
                }
            }
            let features = features.unwrap_or_default();
            out.push(Declared { name: env.key.to_string(), features, default_feature, at: env.at.clone() });
        }
        Ok(out)
    }

    fn compose(&self, head: &Head, default: &Feature, named: &BTreeMap<String, Feature>, d: &Declared) -> Result<Environment> {
        let mut parts: Vec<(&str, &Feature)> = Vec::new();
        for name in &d.features {
            let feature = named
                .get(name)
                .ok_or_else(|| problem(d.at.clone(), format!("environment `{}` uses feature `{name}`, which does not exist", d.name), "define the feature or remove it"))?;
            parts.push((name, feature));
        }
        if d.default_feature {
            parts.push(("default", default));
        }

        let mut platforms = head.platforms.clone();
        for (_, feature) in &parts {
            let Some(allowed) = &feature.platforms else { continue };
            if let Some((n, at)) = allowed.iter().find(|(n, _)| !head.platforms.iter().any(|p| &p.name == n)) {
                return Err(problem(at.clone(), format!("platform `{n}` is not declared in [workspace]"), "declare it there"));
            }
            platforms.retain(|p| allowed.iter().any(|(n, _)| n == &p.name));
        }
        if platforms.is_empty() {
            return Err(problem(d.at.clone(), format!("environment `{}` has no platform common to all its features", d.name), "align the features' platforms"));
        }

        for (key, version, at) in parts.iter().flat_map(|(_, f)| &f.system) {
            for p in &mut platforms {
                let os = p.subdir.split('-').next();
                if (matches!(*key, "linux" | "glibc") && os != Some("linux")) || (*key == "macos" && os != Some("osx")) {
                    continue;
                }
                if p.virtual_packages.entry(key.to_string()).or_insert_with(|| version.clone()) != version {
                    return Err(problem(at.clone(), format!("system requirement `{key}` disagrees with platform `{}`", p.name), "state it in one place"));
                }
            }
        }

        let mut channels: Vec<(i64, String)> = parts.iter().flat_map(|(_, f)| f.channels.as_ref().unwrap_or(&head.channels).clone()).collect();
        channels.sort_by_key(|(priority, _)| std::cmp::Reverse(*priority));

        let mut env = Environment {
            name: d.name.clone(),
            features: parts.iter().map(|(n, _)| n.to_string()).collect(),
            channels: Vec::new(),
            platforms,
            conda: Vec::new(),
            pypi: Vec::new(),
            extra_indexes: Vec::new(),
            activation: BTreeMap::new(),
        };
        for (_, name) in channels {
            push_unique(&mut env.channels, &name);
        }
        for (_, feature) in &parts {
            for url in &feature.extra_indexes {
                push_unique(&mut env.extra_indexes, url);
            }
            for s in &feature.conda {
                if applies(&s.target, &head.platforms, &env)? {
                    add_conda(&mut env.conda, &s.value)?;
                }
            }
            for s in &feature.pypi {
                if applies(&s.target, &head.platforms, &env)? {
                    add_pypi(&mut env.pypi, &s.value)?;
                }
            }
        }
        // The first feature wins; within a feature a matching target table wins over the plain one.
        for (_, feature) in &parts {
            let (targeted, plain): (Vec<_>, Vec<_>) = feature.activation.iter().partition(|s| s.target.is_some());
            for s in targeted.into_iter().chain(plain) {
                if applies(&s.target, &head.platforms, &env)? {
                    let (name, value) = &s.value;
                    env.activation.entry(name.clone()).or_insert_with(|| value.clone());
                }
            }
        }
        // The contract has no field for user overrides, so only one that restates a requirement can be honoured.
        for o in parts.iter().flat_map(|(_, f)| &f.overrides) {
            if !env.pypi.iter().any(|r| same_pypi(r, o)) {
                return Err(problem(
                    o.at.clone(),
                    format!("dependency override `{}` does not repeat a dependency of environment `{}`", o.name, env.name),
                    "state the same requirement in pypi-dependencies, or remove the override",
                ));
            }
        }
        Ok(env)
    }
}

/// Removes `.` and, where a directory precedes it, `..`, without touching the filesystem. A path stays relative to
/// the workspace root as written, because it ends up in the committed lock and the generated manifest.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if matches!(out.components().next_back(), Some(Component::Normal(_))) => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    if !list.iter().any(|v| v == value) {
        list.push(value.to_string());
    }
}

fn selects(selector: &str, p: &Platform) -> bool {
    let os = p.subdir.split('-').next();
    match selector {
        "unix" => matches!(os, Some("linux" | "osx")),
        "linux" => os == Some("linux"),
        "win" => os == Some("win"),
        "osx" | "macos" => os == Some("osx"),
        s => s == p.name || s == p.subdir,
    }
}

fn applies(target: &Option<(String, Location)>, declared: &[Platform], env: &Environment) -> Result<bool> {
    let Some((selector, at)) = target else { return Ok(true) };
    let known = ["unix", "linux", "win", "osx", "macos", "linux-64", "linux-aarch64", "linux-ppc64le", "osx-64", "osx-arm64", "win-64", "win-arm64"];
    if !known.contains(&selector.as_str()) && !declared.iter().any(|p| &p.name == selector) {
        return Err(problem(at.clone(), format!("unknown target `{selector}`"), "use a platform name, subdir or family"));
    }
    let hits = env.platforms.iter().filter(|p| selects(selector, p)).count();
    if hits != 0 && hits != env.platforms.len() {
        return Err(problem(
            at.clone(),
            format!("target `{selector}` applies to only some platforms of environment `{}`", env.name),
            "move these dependencies to a feature used by an environment with only those platforms",
        ));
    }
    Ok(hits != 0)
}

/// An `==` pin that the other specifier excludes. Other contradictions are left to the solver.
fn excludes(a: &str, b: &str) -> bool {
    let pin = a.trim().strip_prefix("==").and_then(|v| Version::from_str(v.trim()).ok());
    match (pin, VersionSpecifiers::from_str(b)) {
        (Some(v), Ok(s)) => !s.contains(&v),
        _ => false,
    }
}

fn add_conda(list: &mut Vec<CondaRequirement>, new: &CondaRequirement) -> Result<()> {
    for old in list.iter().filter(|r| r.name == new.name) {
        if old.spec == new.spec {
            return Ok(());
        }
        if excludes(&old.spec, &new.spec) || excludes(&new.spec, &old.spec) {
            return Err(clash(format!("`{}` is required as both `{}` and `{}`", new.name, old.spec, new.spec), &old.at, &new.at));
        }
    }
    list.push(new.clone());
    Ok(())
}

fn same_pypi(a: &Requirement, b: &Requirement) -> bool {
    a.name == b.name && a.extras == b.extras && a.specifier == b.specifier && a.marker == b.marker && a.source == b.source
}

fn add_pypi(list: &mut Vec<Requirement>, new: &Requirement) -> Result<()> {
    for old in list.iter().filter(|r| r.name == new.name) {
        if same_pypi(old, new) {
            return Ok(());
        }
        if old.marker != new.marker {
            continue;
        }
        let sources_clash = match (&old.source, &new.source) {
            (Source::Registry { index: a }, Source::Registry { index: b }) => a.is_some() && b.is_some() && a != b,
            (a, b) => a != b,
        };
        if sources_clash || excludes(&old.specifier, &new.specifier) || excludes(&new.specifier, &old.specifier) {
            return Err(clash(format!("`{}` has two contradictory PyPI entries", new.name), &old.at, &new.at));
        }
    }
    list.push(new.clone());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(body: &str) -> Result<Workspace> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pixi.retread.toml");
        let head = "[workspace]\nname = \"t\"\nchannels = [\"conda-forge\"]\nplatforms = [\"linux-64\", \"linux-aarch64\"]\n";
        std::fs::write(&path, format!("{head}{body}")).unwrap();
        load(&path)
    }

    #[test]
    fn merges_features_and_keeps_lines() {
        let ws = load(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/intent/pixi.retread.toml")).unwrap();
        let gpu = ws.environments.iter().find(|e| e.name == "gpu").unwrap();
        assert_eq!(gpu.features, ["gpu", "default"]);
        assert_eq!(gpu.platforms.len(), 1);
        assert_eq!(gpu.platforms[0].virtual_packages["cuda"], "12");
        assert_eq!(gpu.conda.iter().filter(|r| r.name == "python").count(), 1);
        let torch = gpu.pypi.iter().find(|r| r.name.as_str() == "torch").unwrap();
        assert_eq!(torch.at.line, Some(19));
    }

    #[test]
    fn contradictions_name_both_lines() {
        let p = read("[dependencies]\nnumpy = \"==1.26.4\"\n[feature.a.dependencies]\nnumpy = \">=2\"\n[environments]\ne = [\"a\"]\n").unwrap_err();
        assert_eq!(p.why, ["first: pixi.retread.toml line 8", "second: pixi.retread.toml line 6"]);
    }

    #[test]
    fn paths_stay_relative_to_the_workspace() {
        for (written, kept) in [("./a/../pkg", "pkg"), ("../../pkg", "../../pkg"), ("a/../..", ".."), ("./", ".")] {
            assert_eq!(normalize(Path::new(written)), Path::new(kept), "{written}");
        }
    }

    #[test]
    fn a_folder_with_only_a_manifest_for_pixi_is_told_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let wanted = dir.path().join("pixi.retread.toml");
        assert!(load(&wanted).unwrap_err().fix.starts_with("write a pixi.retread.toml"));
        std::fs::write(dir.path().join("pixi.toml"), "").unwrap();
        assert!(load(&wanted).unwrap_err().fix.contains("rename it to pixi.retread.toml"));
    }

    #[test]
    fn what_is_not_understood_is_an_error() {
        assert!(read("[pypi-dependencies]\na = { version = \"*\", flavour = \"x\" }\n").is_err());
        assert!(read("[constraints]\na = \"*\"\n").is_err());
        assert!(read("[target.linux-64.dependencies]\na = \"*\"\n").is_err());
        assert!(read("[pypi-options.dependency-overrides]\na = \">=1\"\n").is_err());
    }
}
