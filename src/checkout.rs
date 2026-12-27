//! The main checkout of a jj repository, which holds the branch log `branches.tsv` and the workspaces in `.worktrees/`.
use crate::process::{Outcome, fail, quiet, read_in};
use jiff::{Timestamp, tz::TimeZone};
use std::fs;
use std::path::{Path, PathBuf};

/// Run jj without abandoning commits that became unreachable in Git.
pub fn jj_preserving_commits(arguments: &[&str]) -> Outcome {
    quiet(&[&["jj"][..], arguments, &["--config", "git.abandon-unreachable-commits=false"]].concat())
}

/// Run jj in `directory` without a snapshot of its working copy: one per call costs about 40 ms.
pub fn jj(directory: &Path, words: &[&str]) -> Outcome<String> {
    Ok(String::from_utf8_lossy(&read_in(directory, &[&["jj", "--ignore-working-copy"], words].concat())?).trim().to_owned())
}

/// Whether a workspace belongs to a reviewer. Its commits follow the branch that it reviews.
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
