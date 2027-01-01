//! The `git` that jj runs in a repository that several sessions share.
//!
//! `jj git push` forces a branch to its new commit when the remote still has the commit that jj last saw. In a shared
//! repository another session's fetch renews that record, so a push can drop a merge that landed a moment before.
//! A push without force cannot: git refuses it unless the new commit contains the remote's.
use crate::process::{Outcome, fail};
use std::ffi::{OsStr, OsString};
use std::os::unix::process::CommandExt;
use std::process::Command;

pub const HELP: &str = "\
Let jj push to main, master and dev without force, so git refuses a push that would drop commits from them.
Every other branch and command passes through unchanged.

Turn it on for a repository:
  jj config set --repo git.executable-path ~/.claude/bin/jj-git

To rewrite one of these branches on purpose, use `git push --force-with-lease`.";

/// The branches that PRs land on.
const LANDING: [&str; 3] = ["main", "master", "dev"];

/// Whether `reference` is the full name of a landing branch.
fn lands(reference: &str) -> bool {
    reference.strip_prefix("refs/heads/").is_some_and(|branch| LANDING.contains(&branch))
}

/// Whether `word` lets git force a landing branch.
fn forces(word: &OsStr) -> bool {
    let lease = word.to_str().and_then(|text| text.strip_prefix("--force-with-lease="));
    lease.is_some_and(|lease| lands(lease.split_once(':').map_or(lease, |(reference, _)| reference)))
}

/// The landing branch that the refspec `word` deletes.
fn deleted(word: &OsStr) -> Option<&str> {
    word.to_str()?.strip_prefix(':').filter(|reference| lands(reference))
}

/// The arguments for git: those of jj without force for a landing branch. Fail when a push deletes one.
fn plain(words: Vec<OsString>) -> Outcome<Vec<OsString>> {
    if !words.iter().any(|word| word == "push") {
        return Ok(words);
    }
    if let Some(reference) = words.iter().find_map(|word| deleted(word)) {
        return Err(fail(1, format!("kit jj-git: this push would delete {reference} on the remote")));
    }
    Ok(words.into_iter().filter(|word| !forces(word)).collect())
}

pub fn main(words: Vec<OsString>) -> Outcome {
    let words = plain(words)?;
    Err(fail(127, format!("kit jj-git: git: {}", Command::new("git").args(words).exec())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<OsString> {
        line.split(' ').map(OsString::from).collect()
    }

    #[test]
    fn a_push_loses_its_force_for_landing_branches_alone() {
        for (given, kept) in [
            ("-c a=b push --porcelain --force-with-lease=refs/heads/dev:1a -- github 2b:refs/heads/dev", "-c a=b push --porcelain -- github 2b:refs/heads/dev"),
            ("push --force-with-lease=refs/heads/main: -- github 2b:refs/heads/main", "push -- github 2b:refs/heads/main"),
            ("push --force-with-lease=refs/heads/topic:1a -- github 2b:refs/heads/topic", "push --force-with-lease=refs/heads/topic:1a -- github 2b:refs/heads/topic"),
            ("push --force-with-lease=refs/heads/dev/x:1a -- github :refs/heads/dev/x", "push --force-with-lease=refs/heads/dev/x:1a -- github :refs/heads/dev/x"),
            ("push --force-with-lease=refs/tags/dev:1a -- github 2b:refs/tags/dev", "push --force-with-lease=refs/tags/dev:1a -- github 2b:refs/tags/dev"),
            ("fetch --prune -- github +refs/heads/dev:refs/jj/dev", "fetch --prune -- github +refs/heads/dev:refs/jj/dev"),
        ] {
            assert_eq!(plain(words(given)).unwrap(), words(kept), "{given}");
        }
    }

    #[test]
    fn a_push_may_not_delete_a_landing_branch() {
        for branch in LANDING {
            assert!(plain(words(&format!("push --force-with-lease=refs/heads/{branch}:1a -- github :refs/heads/{branch}"))).is_err());
        }
    }
}
