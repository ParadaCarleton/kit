//! Land one PR on main, or on the branch that `checkout::trunk` names: check its review and Corset records, let GitHub merge
//! the reviewed commit, retarget the stacked PRs and delete the branch.
//!
//! The merge commit keeps the ids of the PR's commits, so a stacked PR keeps its review and needs no rebase.
//! Run it from a workspace of the PR's repository. It moves no working copy. Delete landed workspaces with `branches --prune`.
use crate::checkout::{fetch_preserving_commits, jj_preserving_commits, trunk};
use crate::github::github_remote;
use crate::process::{Failure, Outcome, fail, limit_silent_http, quiet, quiet_with_retries, read, show};
use regex::Regex;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

/// How often to ask GitHub for a result that it computes in the background, and the seconds between two questions.
const POLLS: usize = 24;
const POLL_SECONDS: &str = "5";

/// The waits before each new try of a merge that lost a race with another push to the trunk.
const MERGE_WAITS: [Duration; 4] = [Duration::from_millis(500), Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(4)];

fn refuse(message: impl AsRef<str>) -> Failure {
    fail(1, format!("land-pr: {}", message.as_ref()))
}

/// Whether some line of `text` matches `pattern`.
fn has_line(text: &str, pattern: &str) -> bool {
    Regex::new(&format!("(?m){pattern}")).expect("the pattern is a literal of this file").is_match(text)
}

fn log(revset: &str, template: &str) -> Outcome<String> {
    read(&["jj", "log", "-r", revset, "--no-graph", "-T", template])
}

/// Fetch `remote` and keep the commits that a moved remote branch leaves.
fn fetch(remote: &str) -> Outcome {
    // Read the refs of our own push first. During the fetch, another session's command could read them and abandon.
    jj_preserving_commits(&["git", "import"])?;
    fetch_preserving_commits(&["--remote", remote])
}

/// One field of a PR, read through `gh`.
fn field(pr: &str, name: &str, query: &str) -> Outcome<String> {
    read(&["gh", "pr", "view", pr, "--json", name, "-q", query])
}

/// Require the PR to target the trunk.
fn check_target(pr: &str, trunk: &str) -> Outcome {
    let base = field(pr, "baseRefName", ".baseRefName")?;
    if base == "main" && base != trunk {
        return Err(refuse(format!("PR {pr} targets main, and PRs land on {trunk} now; run: gh pr edit {pr} --base {trunk}")));
    }
    if base != trunk {
        return Err(refuse(format!("PR {pr} targets {base}; land {base} first")));
    }
    Ok(())
}

/// Waive the Corset record for `fork` or an explicit Julia version at or above 1.14.
/// Remove the waiver when Corset loads on Julia 1.14.
pub fn waives_corset(channel: &str) -> bool {
    if channel == "fork" {
        return true;
    }
    let parts: Option<Vec<u32>> =
        channel.split('.').map(|part| part.bytes().all(|byte| byte.is_ascii_digit()).then(|| part.parse().ok()).flatten()).collect();
    match parts.as_deref() {
        Some([1, minor] | [1, minor, _]) => *minor >= 14,
        Some([major] | [major, _] | [major, _, _]) => *major >= 2,
        _ => false,
    }
}

/// The `julia` channel of the trunk's `warmd.toml`; empty when the file names none.
fn julia_channel(base: &str) -> Outcome<String> {
    let text = read(&["jj", "file", "show", "-r", base, "warmd.toml"])?;
    let settings: toml::Table = text.parse().map_err(|error| refuse(format!("warmd.toml at {base}: {error}")))?;
    match settings.get("julia") {
        None => Ok(String::new()),
        Some(toml::Value::String(channel)) => Ok(channel.clone()),
        Some(_) => Err(refuse("warmd.toml julia must be a channel string")),
    }
}

/// Whether the comment `verdict` is a `Claude review: PASS` of the commit `head`: the one after `Commit read:`, or else the first
/// that it names. A later one can be a base or an earlier faulty version.
fn passes(verdict: &str, head: &str) -> bool {
    let commit = Regex::new(r"\b[0-9a-f]{7,40}\b").expect("a literal pattern");
    let covered = verdict.split_once("Commit read:").map_or(verdict, |(_, rest)| rest);
    let first = verdict.strip_prefix("Claude review:").and_then(|text| text.split_whitespace().next());
    first.is_some_and(|word| word.trim_end_matches(|mark: char| mark.is_ascii_punctuation()) == "PASS") && commit.find(covered).is_some_and(|name| head.starts_with(name.as_str()))
}

/// Require a review record. On main that is a `Review:` comment, which names a reviewer of another model family. On another trunk
/// a Claude review stands in for it, and the newest one must pass `head`.
fn check_review(pr: &str, headers: &str, trunk: &str, head: &str) -> Outcome {
    if trunk != "main" {
        let verdict = field(pr, "comments", r#"[.comments[].body | select(startswith("Claude review:"))] | last // """#)?;
        if !verdict.is_empty() {
            return if passes(&verdict, head) {
                Ok(())
            } else {
                Err(refuse(format!("the newest `Claude review:` comment of PR {pr} does not say PASS for {head}; nothing changed")))
            };
        }
    }
    if !has_line(headers, r"^Review:[ \t]*\S") {
        return Err(refuse(format!("PR {pr} has no comment starting `Review:` that names its reviewer; nothing changed")));
    }
    Ok(())
}

/// Refuse a change to the `src` or `ext` of a nested package on an older Julia without a Corset record.
fn check_records(pr: &str, headers: &str, revision: &str, base: &str) -> Outcome {
    let paths = read(&[
        "jj", "diff", "--from", &format!("fork_point({base} | {revision})"), "--to", revision,
        "-T", r#"source.path() ++ "\n" ++ target.path() ++ "\n""#,
    ])?;
    if has_line(&paths, "^[^/]+/(src|ext)/") && !waives_corset(&julia_channel(base)?) && !has_line(headers, r"^Corset:[ \t]*\S") {
        return Err(refuse(format!("PR {pr} changes a package's src or ext and has no comment starting `Corset:` that names its check")));
    }
    Ok(())
}

/// The numbers of the open PRs whose base is `bookmark`.
fn stacked_prs(bookmark: &str) -> Outcome<Vec<String>> {
    let numbers = read(&[
        "gh", "api", "--method", "GET", "--paginate", "repos/{owner}/{repo}/pulls",
        "-f", &format!("base={bookmark}"), "-f", "state=open", "-q", ".[].number",
    ])?;
    Ok(numbers.split_whitespace().map(str::to_owned).collect())
}

/// Require the PR, its branch on `remote` and the local bookmark, where one exists, to be at one commit, and return it.
fn reviewed_head(pr: &str, remote: &str, bookmark: &str, expected: Option<&str>) -> Outcome<String> {
    let live = field(pr, "headRefOid", ".headRefOid")?;
    let head = expected.unwrap_or(&live);
    let published = log(&format!("present({bookmark}@{remote})"), "commit_id")?;
    let local = log(&format!("present({bookmark})"), "commit_id")?;
    if live != head || published != head || !(local.is_empty() || local == head) {
        return Err(refuse(format!(
            "PR {pr} or its bookmark moved. Expected {head}; the PR is at {live}, {bookmark}@{remote} at {published}, {bookmark} at {local}; nothing changed"
        )));
    }
    Ok(live)
}

/// Whether GitHub can merge the PR. GitHub computes the answer anew after each push to either branch.
fn mergeable(pr: &str) -> Outcome<String> {
    for _ in 0..POLLS {
        let state = field(pr, "mergeable", ".mergeable")?;
        if state != "UNKNOWN" {
            return Ok(state);
        }
        quiet(&["sleep", POLL_SECONDS])?;
    }
    Err(refuse(format!("GitHub does not say whether PR {pr} can merge; nothing changed")))
}

/// Let GitHub merge `head` and no other commit of the PR. A lost reply counts as a merge when GitHub reports one.
fn merge(pr: &str, head: &str) -> Outcome {
    let lost_a_race = |output: &Output| String::from_utf8_lossy(&output.stderr).contains("try the merge again");
    let merged = quiet_with_retries(&["gh", "pr", "merge", pr, "--merge", "--match-head-commit", head], lost_a_race, &MERGE_WAITS);
    if merged.is_err() && field(pr, "state", ".state")? != "MERGED" {
        return Err(refuse(format!("GitHub did not merge PR {pr}; nothing changed")));
    }
    Ok(())
}

/// Fetch until the trunk on `remote` holds `head`.
fn wait_landed(pr: &str, remote: &str, trunk: &str, head: &str) -> Outcome {
    for _ in 0..POLLS {
        fetch(remote)?;
        if !log(&format!("{head} & ::{trunk}@{remote}"), "commit_id")?.is_empty() {
            return Ok(());
        }
        quiet(&["sleep", POLL_SECONDS])?;
    }
    Err(refuse(format!("GitHub merged PR {pr}, but {trunk} on {remote} does not hold {head} after 2 min; the branch stays")))
}

/// Land `pr` at the head that GitHub shows, or at `expected_head`.
pub fn main(pr: &str, expected_head: Option<&str>) -> Outcome {
    limit_silent_http()?;
    let remote = github_remote("land-pr")?;
    let remote = remote.as_str();
    let trunk = trunk(Path::new("."))?;
    let trunk = trunk.as_str();
    check_target(pr, trunk)?;
    match field(pr, "isCrossRepository", ".isCrossRepository")?.as_str() {
        "false" => {}
        "true" => return Err(refuse(format!("PR {pr} comes from a fork; land-pr requires a branch in the base repository"))),
        _ => return Err(refuse(format!("could not determine the source repository for PR {pr}"))),
    }
    let bookmark = field(pr, "headRefName", ".headRefName")?;
    let bookmark = bookmark.as_str();
    if bookmark == trunk || bookmark == "main" {
        return Err(refuse(format!("PR {pr} comes from {bookmark}, and a landing deletes its branch; merge it by hand")));
    }
    let headers = field(pr, "comments", r#".comments[].body | split("\n")[0]"#)?;
    fetch(remote)?;
    let head = reviewed_head(pr, remote, bookmark, expected_head)?;
    let head = head.as_str();
    check_review(pr, &headers, trunk, head)?;
    check_records(pr, &headers, head, &format!("{trunk}@{remote}"))?;
    if mergeable(pr)? == "CONFLICTING" {
        return Err(refuse(format!("GitHub reports PR {pr} conflicts with {trunk}; nothing changed")));
    }

    merge(pr, head)?;
    wait_landed(pr, remote, trunk, head)?;
    println!("landed PR {pr} at {}", &head[..8]);

    // GitHub closes a PR whose base branch is deleted, so stacked PRs move to the trunk first.
    for stacked in stacked_prs(bookmark)? {
        quiet(&["gh", "pr", "edit", &stacked, "--base", trunk])?;
        println!("retargeted PR {stacked} to {trunk}");
    }
    // The lease deletes only a branch still at the landed commit; the fetch then drops an unmoved local bookmark.
    let git_directory = format!("--git-dir={}", read(&["jj", "git", "root"])?);
    let branch = format!("refs/heads/{bookmark}");
    let deletion = show(&["git", &git_directory, "push", &format!("--force-with-lease={branch}:{head}"), remote, &format!(":{branch}")]);
    fetch(remote)?;
    deletion.map_err(|_| refuse(format!("PR {pr} landed, but the branch {bookmark} on {remote} is not deleted")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_julia_channel_waives_corset_for_fork_or_versions_from_1_14() {
        for channel in ["1.14", "1.14.0", "1.20", "2", "2.0", "10.1.3", "fork"] {
            assert!(waives_corset(channel), "{channel}");
        }
        for channel in ["", "1", "1.13", "1.13.9", "release", "nightly", "1.14.0-rc1", "1.14.", "1.14~x64", "+2", "fork2"] {
            assert!(!waives_corset(channel), "{channel}");
        }
    }

    #[test]
    fn a_pass_counts_for_the_commit_it_names() {
        let head = "4be1f00d".repeat(5);
        for verdict in ["Claude review: PASS at 4be1f00d", "Claude review: PASS (4be1f00)", "Claude review: PASS.\n\nCovers 4be1f00d4be1.", "Claude review: PASS — `4be1f00d`", "Claude review: PASS\n\nOn base 1234567.\n\nCommit read: 4be1f00d, not 7654321."] {
            assert!(passes(verdict, &head), "{verdict}");
        }
        for verdict in ["", "Claude review: PASS", "Claude review: PASS at 0000000", "Claude review: PASS at 4be1", "Claude review: PASSABLE 4be1f00d", "Claude review: CHANGES NEEDED 4be1f00d", "Claude review: NOT PASS 4be1f00d", "Claude review: PASS at 1234567, which cures 4be1f00d", "Claude review: PASS\n\nCommit read: 1234567. The fault of 4be1f00d is gone."] {
            assert!(!passes(verdict, &head), "{verdict}");
        }
    }
}
