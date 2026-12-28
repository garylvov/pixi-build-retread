//! git as a subprocess with an explicit environment and no prompts.
use super::{Store, child_environment, problem};
use crate::types::{Code, Result};
use std::{
    path::Path,
    process::{Command, Stdio},
};

fn git(dir: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut command = Command::new("git");
    command
        .env_clear()
        .envs(child_environment())
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
        .stdin(Stdio::null());
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let shown = format!("git {}", args.join(" "));
    let output = command.args(args).output().map_err(|e| {
        problem(
            Code::ToolMissing,
            format!("cannot run `{shown}`"),
            vec![e.to_string()],
            "install git and put it on PATH".into(),
        )
    })?;
    if !output.status.success() {
        let printed = String::from_utf8_lossy(&output.stderr)
            .lines()
            .map(str::to_string)
            .collect();
        return Err(problem(
            Code::SourceUnavailable,
            format!("`{shown}` failed"),
            Vec::new(),
            "check the URL, the revision and your git credentials".into(),
        )
        .printed(printed));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn is_hex(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn resolve(store: &Store, url: &str, rev: Option<&str>) -> Result<String> {
    let name = rev.unwrap_or("HEAD");
    if matches!(name.len(), 40 | 64) && is_hex(name) {
        return Ok(name.to_ascii_lowercase());
    }
    let head = format!("refs/heads/{name}");
    let tag = format!("refs/tags/{name}");
    // The peeled form is the commit behind an annotated tag.
    let peeled_tag = format!("{tag}^{{}}");
    let peeled_name = format!("{name}^{{}}");
    let exact = name == "HEAD" || name.starts_with("refs/");
    let listing = if exact {
        git(None, &["ls-remote", "--", url, name, &peeled_name])?
    } else {
        git(None, &["ls-remote", "--", url, &head, &tag, &peeled_tag])?
    };
    let find = |wanted: &str| {
        listing.lines().find_map(|line| {
            let (commit, reference) = line.split_once('\t')?;
            (reference == wanted).then(|| commit.to_string())
        })
    };
    let found = if exact {
        find(&peeled_name).or_else(|| find(name))
    } else {
        let branch = find(&head);
        let tagged = find(&peeled_tag).or_else(|| find(&tag));
        if branch.is_some() && tagged.is_some() && branch != tagged {
            return Err(problem(
                Code::ManifestInvalid,
                format!("`{name}` is both a branch and a tag of {url}"),
                vec![format!("{head} and {tag} point to different commits")],
                format!("write `{head}` or `{tag}` in pixi.retread.toml"),
            ));
        }
        tagged.or(branch)
    };
    if let Some(commit) = found {
        return Ok(commit);
    }
    if name.len() >= 7 && is_hex(name) {
        return resolve_short(store, url, name);
    }
    Err(problem(
        Code::SourceUnavailable,
        format!("{url} has no branch or tag `{name}`"),
        Vec::new(),
        "correct the revision in pixi.retread.toml".into(),
    ))
}

/// The names of all tags.
pub(super) fn tags(url: &str) -> Result<Vec<String>> {
    let listing = git(None, &["ls-remote", "--tags", "--refs", "--", url])?;
    Ok(listing.lines().filter_map(|line| Some(line.split_once("refs/tags/")?.1.to_owned())).collect())
}

/// An abbreviated commit can only be expanded with the history at hand.
fn resolve_short(store: &Store, url: &str, short: &str) -> Result<String> {
    let scratch = store.scratch()?;
    let dir = Some(scratch.path());
    git(dir, &["init", "-q", "--bare"])?;
    git(
        dir,
        &[
            "fetch",
            "-q",
            "--",
            url,
            "+refs/heads/*:refs/heads/*",
            "+refs/tags/*:refs/tags/*",
        ],
    )?;
    let wanted = format!("{short}^{{commit}}");
    let out = git(dir, &["rev-parse", "--verify", &wanted])?;
    Ok(out.trim().to_string())
}

pub(super) fn fetch(url: &str, commit: &str, into: &Path) -> Result<()> {
    let dir = Some(into);
    git(dir, &["init", "-q"])?;
    git(dir, &["remote", "add", "--", "origin", url])?;
    let shallow = ["fetch", "-q", "--depth", "1", "--no-tags", "origin", commit];
    if git(dir, &shallow).is_err() {
        // Some servers refuse to serve a commit by its id; the full history gives the same commit.
        git(dir, &["fetch", "-q", "--tags", "origin"])?;
    }
    git(dir, &["checkout", "-q", "--detach", commit])?;
    if into.join(".gitmodules").is_file() {
        git(dir, &["submodule", "update", "-q", "--init", "--recursive"])?;
    }
    Ok(())
}
