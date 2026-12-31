//! The main checkout of a jj repository, which holds the branch log `branches.tsv` and the workspaces in `.worktrees/`.
use crate::process::{Outcome, fail, quiet, quiet_with_retries, read_in};
use jiff::{Timestamp, tz::TimeZone};
use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

/// The jj options that keep commits that became unreachable in Git.
const KEEP_UNREACHABLE: [&str; 2] = ["--config", "git.abandon-unreachable-commits=false"];

/// The waits before each new try of a fetch with rejected ref updates.
const FETCH_WAITS: [Duration; 4] = [Duration::from_millis(200), Duration::from_millis(500), Duration::from_secs(1), Duration::from_secs(2)];

/// Recognize jj's error label and ref rejection message. Accept color codes around the label.
static REJECTED_FETCH_REFS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[\r\n])(?:\x1b\[[0-9;]*m)*Error: (?:\x1b\[[0-9;]*m)*Failed to update refs: ").expect("a literal pattern")
});

/// Run jj without abandoning commits that became unreachable in Git.
pub fn jj_preserving_commits(arguments: &[&str]) -> Outcome {
    quiet(&[&["jj"][..], arguments, &KEEP_UNREACHABLE].concat())
}

/// Run `jj git fetch` with `options` and keep commits left behind by moved refs.
/// Retry rejected ref updates because another workspace can be updating the same refs.
pub fn fetch_preserving_commits(options: &[&str]) -> Outcome {
    let retryable = |output: &std::process::Output| {
        output.status.code() == Some(1) && REJECTED_FETCH_REFS.is_match(&String::from_utf8_lossy(&output.stderr))
    };
    quiet_with_retries(&[&["jj", "git", "fetch"][..], options, &KEEP_UNREACHABLE].concat(), retryable, &FETCH_WAITS)
}

/// Run jj in `directory` without a snapshot of its working copy: one per call costs about 40 ms.
pub fn jj(directory: &Path, words: &[&str]) -> Outcome<String> {
    Ok(String::from_utf8_lossy(&read_in(directory, &[&["jj", "--ignore-working-copy"], words].concat())?).trim().to_owned())
}

/// The branch that PRs land on, from the setting `revset-aliases."trunk()"`, or `main` without one. `jj git clone` writes the
/// setting for the remote's default branch. Change it with `jj config set --repo 'revset-aliases."trunk()"' NAME@REMOTE`.
pub fn trunk(directory: &Path) -> Outcome<String> {
    let alias = jj(directory, &["config", "list", "--include-defaults", r#"revset-aliases."trunk()""#, "-T", r#"if(source != "default", value.as_string())"#])?;
    trunk_name(&alias).map(str::to_owned).ok_or_else(|| fail(1, format!("kit: the jj setting trunk() is {alias:?}; it must be NAME@REMOTE")))
}

/// The branch of the alias `NAME@REMOTE`; `main` without an alias.
fn trunk_name(alias: &str) -> Option<&str> {
    static REMOTE_BOOKMARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^([A-Za-z0-9_./-]+)@[A-Za-z0-9_.-]+$").expect("a literal pattern"));
    if alias.is_empty() { Some("main") } else { Some(REMOTE_BOOKMARK.captures(alias)?.get(1)?.as_str()) }
}

/// Recognize the workspace name reserved for reviewers.
pub fn is_review(workspace: &str) -> bool {
    workspace.starts_with("review-")
}

/// The main checkout of the repository around `start`: the directory whose `.jj/repo` is a directory.
pub fn main_checkout(start: &Path) -> Outcome<PathBuf> {
    let here = PathBuf::from(jj(start, &["root"])?);
    let store = here.join(".jj");
    let pointer = store.join("repo");
    if pointer.is_dir() {
        return Ok(here);
    }
    let repo = store.join(fs::read_to_string(&pointer)?.trim()).canonicalize()?;
    repo.ancestors().nth(2).map(Path::to_owned).ok_or_else(|| fail(1, format!("{} names no checkout", pointer.display())))
}

/// The local time as `branches.tsv` writes it.
pub fn stamp() -> String {
    TimeZone::system().to_datetime(Timestamp::now()).strftime("%Y-%m-%dT%H:%M:%S").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_trunk_is_the_aliased_remote_bookmark_or_main() {
        for (alias, name) in [("", "main"), ("dev@github", "dev"), ("release/1.x@origin", "release/1.x"), ("main@origin", "main")] {
            assert_eq!(trunk_name(alias), Some(name));
        }
        for expression in ["dev", "root()", r#""dev"@github"#, "present(dev@github)", "dev@github | main@github"] {
            assert_eq!(trunk_name(expression), None, "{expression}");
        }
    }
}
