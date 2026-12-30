//! Land one PR on main, or on the branch that `checkout::trunk` names: check its review and Corset records, rebase, push, confirm MERGED, retarget stacked PRs.
//!
//! Run it from a workspace of the PR's repository, in a jj workspace. Delete landed workspaces with
//! `branches --prune`. Every step stops the run on failure, so a failed gate never reaches the bookmark deletion.
use crate::checkout::{fetch_preserving_commits, is_review, jj_preserving_commits, trunk};
use crate::github::github_remote;
use crate::process::{Failure, Outcome, carries, fail, limit_silent_http, quiet, read, show, token};
use regex::Regex;
use std::path::Path;

const MERGED_POLLS: usize = 24;

/// How often one run rebases again after another push reached main first.
const MAIN_RACES: usize = 5;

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

fn commit_at(operation: &str, revision: &str) -> Outcome<String> {
    read(&["jj", "--at-op", operation, "log", "-r", revision, "--no-graph", "-T", "commit_id"])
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

/// The rebase of this run, told apart from another session's operation by its recorded arguments.
struct Rebase {
    before: String,
    token: String,
}

/// How far back to look for an operation that ended moments ago: a scan of all 111,184 operations took 15 s.
const RECENT_OPERATIONS: &str = "1000";

/// The operation holding the bookmark and the commit selected for publication.
struct Landing {
    operation: String,
    commit: String,
}

impl Rebase {
    /// Rebase the branch of `revision` onto main.
    fn run(revision: &str, base: &str, on_main: bool, reviews: &[String]) -> Outcome<Self> {
        let rebase = Self { before: read(&["jj", "op", "log", "--no-graph", "-n", "1", "-T", "id"])?, token: token("land-pr") };
        if !on_main {
            let movable = std::iter::once("@").chain(reviews.iter().map(String::as_str)).collect::<Vec<_>>().join(" | ");
            let source = format!("{revision} | exactly(({}) ~ ({movable}), 0)", work_to_keep(base, revision));
            show(&["jj", "rebase", "-b", &source, "-d", base, "--config", &format!("land-pr.rebase-token='{}'", rebase.token)])?;
        }
        Ok(rebase)
    }

    /// Find the bookmark in this rebase's operation and check its original target.
    fn landing(&self, bookmark: &str, checked: &str) -> Outcome<Landing> {
        let lookup = format!(
            r#"if({}, id ++ " " ++ parents.map(|p| p.id()).join(" ") ++ "\n")"#,
            carries(&self.token)
        );
        let operations = read(&["jj", "--ignore-working-copy", "op", "log", "--no-graph", "-n", RECENT_OPERATIONS, "-T", &lookup])?;
        let ids: Vec<&str> = operations.lines().next().unwrap_or("").split_whitespace().collect();
        let [operation, parent] = ids.as_slice() else {
            return Err(refuse("could not identify this rebase and its parent; inspect the operation log before retrying"));
        };
        if commit_at(parent, bookmark)? != checked {
            return Err(refuse(format!("bookmark {bookmark} moved before the rebase; nothing pushed")));
        }
        Ok(Landing { operation: (*operation).to_owned(), commit: commit_at(operation, bookmark)? })
    }

    /// Undo the rebase and return the failure `reason`. A no-op rebase can leave another session's operation newest.
    fn abort(&self, reason: &str) -> Failure {
        let template = format!(
            r#"id ++ " " ++ parents.map(|p| p.id()).join(",") ++ " " ++ if({}, "owned", "other")"#,
            carries(&self.token)
        );
        let newest = match read(&["jj", "--ignore-working-copy", "op", "log", "--no-graph", "-n", "1", "-T", &template]) {
            Ok(newest) => newest,
            Err(failure) => return failure,
        };
        let mut words = newest.split_whitespace();
        let (operation, parent, owner) = (words.next().unwrap_or(""), words.next().unwrap_or(""), words.next().unwrap_or(""));
        let mut recovery = "No local rebase to revert.";
        if operation != self.before {
            if parent != self.before || owner != "owned" {
                return refuse(format!("{reason}, and another jj operation ran beside the rebase; inspect the operation log before reverting by hand"));
            }
            if let Err(failure) = quiet(&["jj", "op", "revert", operation]) {
                return failure;
            }
            recovery = "Local rebase reverted.";
        }
        refuse(format!("{reason}. {recovery} Stopped before the landing push."))
    }
}

/// Main, the PR's local bookmark and its remote branch, all read from one jj operation.
/// Every later step names these commits, so a bookmark that another session moves cannot change what lands.
struct Heads {
    /// The branch that the PR lands on.
    trunk: String,
    operation: String,
    base: String,
    branch: String,
    published: String,
}

impl Heads {
    /// Read the newest operation. Run it right after a fetch.
    fn read(pr: &str, remote: &str, bookmark: &str, trunk: &str) -> Outcome<Self> {
        let operation = read(&["jj", "--ignore-working-copy", "op", "log", "--no-graph", "-n", "1", "-T", "id"])?;
        let base = commit_at(&operation, &format!("{trunk} & {trunk}@{remote}"))?;
        if base.is_empty() {
            return Err(refuse(format!("local {trunk} differs from {trunk} on {remote}; reconcile them before landing PR {pr}")));
        }
        let branch = commit_at(&operation, bookmark)?;
        let published = commit_at(&operation, &format!("{bookmark}@{remote}"))?;
        Ok(Self { trunk: trunk.to_owned(), operation, base, branch, published })
    }
}

/// Whether the comment `verdict` is a `Claude review: PASS` that names the commit `head`.
fn passes(verdict: &str, head: &str) -> bool {
    let commit = Regex::new(r"\b[0-9a-f]{7,40}\b").expect("a literal pattern");
    let first = verdict.strip_prefix("Claude review:").and_then(|text| text.split_whitespace().next());
    first.is_some_and(|word| word.trim_end_matches(|mark: char| mark.is_ascii_punctuation()) == "PASS") && commit.find_iter(verdict).any(|name| head.starts_with(name.as_str()))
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

/// Refuse a branch with commits of main that another trunk lacks: the rebase would land copies of them.
fn check_holds_no_main(pr: &str, remote: &str, heads: &Heads) -> Outcome {
    let Heads { trunk, operation, base, branch, .. } = heads;
    if trunk != "main" && !commit_at(operation, &format!("latest({base}..{branch} & ::present(main@{remote}))"))?.is_empty() {
        return Err(refuse(format!("PR {pr} holds commits of main that {trunk} lacks; bring {trunk} up to date with main first; nothing changed")));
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

/// The working copy after the landing. One with edits or a `KEEP:` label (main-docs, which `branches --prune` skips) moves
/// onto main and keeps both. Any other gets an empty child of main, which reads `landed` and prunes; a rebase would rewrite
/// its children. Leave the working copy on its unlanded stack. Keep unlanded bookmarked commits and parents in place too.
fn move_working_copy(pr: &str, landed: &str, trunk: &str) -> Outcome<bool> {
    let protected_revisions = &format!("({trunk}..@-) | ((@ & (bookmarks() | remote_bookmarks() | parents(children(@)))) ~ ::{trunk})");
    let head = log("@", "commit_id")?;
    if !read(&["jj", "log", "-r", protected_revisions, "--limit", "1", "--no-graph", "-T", "change_id"])?.is_empty() {
        println!("land-pr: left the working copy where it is. It holds unlanded work.");
        return Ok(true);
    }
    let edits = log(&format!("@ ~ ::{trunk} ~ empty()"), "change_id")?;
    let label = log(&format!("@ ~ ::{trunk}"), "description.first_line()")?;
    // Test the workspace and its anchors in the operation that would move it.
    let destination = format!("exactly({trunk} | ({protected_revisions}) | (@ ~ {head} ~ ::{trunk}), 1)");
    let moved = if !edits.is_empty() || label.starts_with("KEEP:") {
        quiet(&["jj", "rebase", "-r", "@", "-d", &destination])
    } else {
        quiet(&["jj", "new", &destination])
    };
    if moved.is_err() {
        eprintln!("land-pr: PR {pr} landed at {landed}. Could not move the working copy.");
    }
    Ok(moved.is_ok())
}

/// Select working copies a branch rebase would move. Their files can have unsnapshotted edits.
fn work_to_keep(base: &str, branch: &str) -> String {
    format!("({base}..{branch}):: & working_copies()")
}

/// Select empty, unlabelled leaves with no refs to preserve.
fn resting_on(branch: &str) -> String {
    format!(r#"({branch}+ & empty() & description(exact:"") ~ merges() ~ parents(all()) ~ (bookmarks() | remote_bookmarks() | tags()))"#)
}

/// A commit that other workspaces have checked out above the branch.
#[derive(serde::Deserialize)]
struct Held {
    commit: String,
    workspaces: Vec<String>,
    /// An empty leaf directly on this branch, or on the stack that this workspace holds. Its files can still hold unsnapshotted edits.
    resting: bool,
    follows_branch: bool,
}

#[derive(Default)]
struct HeldWork {
    reviewers: Vec<String>,
    others: Vec<Held>,
}

/// List the commits of other workspaces that a rebase would move: the reviewers' and the rest.
fn work_above(heads: &Heads) -> Outcome<HeldWork> {
    let own_line = format!("({0} | ({0}:: & ::@))", heads.branch);
    let resting = serde_json::json!(resting_on(&own_line));
    let followers = serde_json::json!(format!("{}::", heads.branch));
    let template = format!(concat!(
        r#"json({{"commit" => commit_id, "workspaces" => working_copies.filter(|copy| !copy.current_workspace()).map(|copy| copy.name()),"#,
        r#" "resting" => self.contained_in({}), "follows_branch" => self.contained_in({})}}) ++ "\n""#,
    ), resting, followers);
    let mut work = HeldWork::default();
    for line in log(&work_to_keep(&heads.base, &heads.branch), &template)?.lines() {
        let held: Held = serde_json::from_str(line).map_err(|error| refuse(format!("could not read commit ownership from jj: {error}")))?;
        if held.workspaces.is_empty() {
            continue;
        }
        if held.follows_branch && held.workspaces.iter().all(|name| is_review(name)) {
            work.reviewers.push(held.commit);
        } else {
            work.others.push(held);
        }
    }
    Ok(work)
}

/// The numbers of the open PRs whose base is `bookmark`.
fn stacked_prs(bookmark: &str) -> Outcome<Vec<String>> {
    let numbers = read(&[
        "gh", "api", "--method", "GET", "--paginate", "repos/{owner}/{repo}/pulls",
        "-f", &format!("base={bookmark}"), "-f", "state=open", "-q", ".[].number",
    ])?;
    Ok(numbers.split_whitespace().map(str::to_owned).collect())
}

/// Move the bookmark from `old` to `new`.
fn move_bookmark(bookmark: &str, old: &str, new: &str) -> Outcome {
    // The revision is one commit only while the bookmark still names `old`.
    quiet(&["jj", "bookmark", "set", bookmark, "--allow-backwards", "-r", &format!("exactly({new} | ({bookmark} ~ {old}), 1)")])
}

/// Move this workspace from `old` to `new` when it has no work beyond the branch.
fn move_resting_workspace(old: &str, new: &str) -> Outcome {
    let head = log(&format!("@ & ({old} | {})", resting_on(old)), "commit_id")?;
    if !head.is_empty() {
        // A new working copy moves only this workspace. Rewriting its old commit could move another workspace as well.
        let destination = format!("{new} | exactly(@ ~ {head}, 0)");
        return quiet(&["jj", "new", &destination]);
    }
    Ok(())
}

/// Copy the branch beside itself and return the copy's head.
fn copy_branch(heads: &Heads) -> Outcome<String> {
    let Heads { base, branch, .. } = heads;
    let token = token("land-pr-copy");
    quiet(&["jj", "duplicate", &format!("{base}..{branch}"),
        "--config", &format!("land-pr.copy-token='{token}'"), "--config", "templates.duplicate_description='description'",
    ])?;
    let lookup = format!(r#"if({}, id ++ "\n")"#, carries(&token));
    let operations = read(&["jj", "--ignore-working-copy", "op", "log", "--no-graph", "-n", RECENT_OPERATIONS, "-T", &lookup])?;
    let operation = operations.lines().next().ok_or_else(|| refuse("could not identify the copy of the branch; inspect the operation log before retrying"))?;
    commit_at(operation, "exactly(heads(all() ~ at_operation(@-, all())), 1)")
}

/// Rebase the PR's branch onto main, push it and return its new commit. When another workspace has work above the branch,
/// land a copy: that work keeps its commits, and its owner moves it. A copy cuts off the PRs stacked on the branch, so refuse
/// it when only resting workspaces are in the way.
fn push_branch(heads: &Heads, git_directory: &str, remote: &str, bookmark: &str) -> Outcome<String> {
    let Heads { operation, base, branch, published, .. } = heads;
    let on_main = !log(&format!("{branch} & {base}::"), "commit_id")?.is_empty();
    let HeldWork { reviewers, others } = if on_main { HeldWork::default() } else { work_above(heads)? };
    let workspaces: Vec<&str> = others.iter().flat_map(|held| &held.workspaces).map(String::as_str).collect();
    if workspaces.is_empty() {
        return rebase_and_push(heads, git_directory, remote, bookmark, on_main, &reviewers);
    }
    if others.iter().all(|held| held.resting) {
        let stacked = stacked_prs(bookmark)?;
        if !stacked.is_empty() {
            return Err(refuse(format!(
                "workspaces recorded as empty stand on {bookmark} and would split it from its stacked PRs {}. The last fetched head of {bookmark} was {published}. Ask their owners to check for edits and move them before retrying: {}",
                stacked.join(", "), workspaces.join(", ")
            )));
        }
    }
    let copy = copy_branch(heads)?;
    move_bookmark(bookmark, branch, &copy)?;
    let copied = Heads { trunk: heads.trunk.clone(), operation: operation.clone(), base: base.clone(), branch: copy.clone(), published: published.clone() };
    let pushed = move_resting_workspace(branch, &copy)
        .and_then(|()| rebase_and_push(&copied, git_directory, remote, bookmark, false, &[]));
    match pushed {
        Ok(landing) => {
            for workspace in workspaces {
                println!("land-pr: {workspace}@ keeps its commits on the old branch.");
            }
            Ok(landing)
        }
        Err(failure) => {
            // A reverted rebase leaves the bookmark on the copy. A rerun needs it on the validated head.
            let restore = || -> Outcome {
                if !log(&format!("{bookmark} & {copy}"), "commit_id")?.is_empty() {
                    move_bookmark(bookmark, &copy, branch)?;
                    move_resting_workspace(&copy, branch)?;
                }
                Ok(())
            };
            if let Err(recovery) = restore() {
                eprintln!("land-pr: could not restore the original checkout of {bookmark} at {branch}: {recovery}");
            }
            Err(failure)
        }
    }
}

/// Rebase the branch onto main with everything above it, check it, push it to the branch and return its new commit.
fn rebase_and_push(heads: &Heads, git_directory: &str, remote: &str, bookmark: &str, on_main: bool, reviews: &[String]) -> Outcome<String> {
    let Heads { operation, base, branch: revision, published, .. } = heads;
    let remote_bookmark = format!("{bookmark}@{remote}");
    let rebase = Rebase::run(revision, base, on_main, reviews)?;
    let candidate = if on_main {
        Landing { operation: operation.clone(), commit: revision.clone() }
    } else {
        rebase.landing(bookmark, revision)?
    };
    let landing = candidate.commit.as_str();
    if !on_main {
        let rewrites = read(&["jj", "--at-op", &candidate.operation, "evolog", "-r", landing, "--no-graph", "-T", r#"commit.commit_id() ++ "\n""#])?;
        if rewrites.lines().filter(|line| !line.is_empty()).nth(1) != Some(revision.as_str()) {
            return Err(refuse(format!("bookmark {bookmark} moved beside the rebase; nothing pushed")));
        }
    }
    let conflicted = log(&format!("{base}..{landing}"), r#"if(conflict, commit_id.short(8) ++ " ")"#)?;
    if !conflicted.is_empty() {
        return Err(rebase.abort(&format!("conflicts in {conflicted}")));
    }
    if !reviews.is_empty() {
        let conflicts = read(&[
            "jj", "--at-op", &candidate.operation, "log", "--no-graph", "-r", &format!("({base}..{landing}):: & conflicts()"),
            "-T", r#"if(local_bookmarks || working_copies.any(|copy| !copy.current_workspace()), commit_id.short(8) ++ " ")"#,
        ])?;
        if !conflicts.is_empty() {
            return Err(rebase.abort(&format!("conflicts in review or stacked work: {conflicts}")));
        }
    }
    if commit_at(&candidate.operation, &remote_bookmark)? != *published {
        return Err(refuse(format!("remote bookmark {remote_bookmark} changed beside the rebase; nothing pushed")));
    }
    // Apply jj's publication checks to the same bookmark snapshot as the Git push.
    if quiet(&["jj", "--at-op", &candidate.operation, "--quiet", "git", "push", "--dry-run", "--remote", remote, "-b", &format!("exact:{bookmark}")]).is_err() {
        return Err(rebase.abort(&format!("jj refused to publish {bookmark}")));
    }
    let branch = format!("refs/heads/{bookmark}");
    // The lease refuses a PR branch that moved since the fetch.
    let lease = format!("--force-with-lease={branch}:{published}");
    if show(&["git", git_directory, "push", &lease, remote, &format!("{landing}:{branch}")]).is_err() {
        // Read the remote without changing the jj operation log that `Rebase::abort` checks.
        let advertised = read(&["git", git_directory, "ls-remote", "--refs", remote, &branch])
            .map_err(|_| refuse(format!("could not verify the push of {bookmark}. The local rebase remains. Check the remote branch before retrying")))?;
        if advertised != format!("{landing}\t{branch}") {
            return Err(rebase.abort(&format!("the push of {bookmark} failed. Verify the remote branch before retrying")));
        }
    }
    fetch(remote)?;
    Ok(candidate.commit)
}

/// Land `pr`. Main takes the commit its local bookmark names now, or the one the rebase rewrites directly from it. With
/// `expected_head`, that commit, the PR and the remote branch must all be the validated head.
#[allow(clippy::too_many_lines)] // one sequence of steps, read in order
pub fn main(pr: &str, expected_head: Option<&str>) -> Outcome {
    limit_silent_http()?;
    // The default workspace holds the user's uncommitted edits, and the last step below would rebase them.
    let workspace = read(&["jj", "workspace", "root"])?;
    if Path::new(&workspace).join(".jj/repo").is_dir() && !log("@ ~ empty()", "change_id")?.is_empty() {
        return Err(refuse("the default workspace holds edits; run land-pr from another workspace"));
    }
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
        return Err(refuse(format!("PR {pr} comes from {bookmark}, and a landing rewrites and deletes its branch; push {bookmark} by hand")));
    }
    let headers = field(pr, "comments", r#".comments[].body | split("\n")[0]"#)?;
    fetch(remote)?;
    let mut heads = Heads::read(pr, remote, bookmark, trunk)?;
    if let Some(expected) = expected_head
        && [&field(pr, "headRefOid", ".headRefOid")?, &heads.branch, &heads.published].iter().any(|head| *head != expected)
    {
        return Err(refuse(format!("PR {pr} or its bookmark moved after validation; expected head {expected}; nothing changed")));
    }
    check_review(pr, &headers, trunk, &heads.branch)?;
    check_holds_no_main(pr, remote, &heads)?;
    check_records(pr, &headers, &heads.branch, &heads.base)?;
    if field(pr, "mergeable", ".mergeable")? == "CONFLICTING" {
        return Err(refuse(format!("GitHub reports PR {pr} conflicts with {trunk}; nothing changed")));
    }

    let git_directory = format!("--git-dir={}", read(&["jj", "git", "root"])?);
    let branch = format!("refs/heads/{bookmark}");
    let mut races = 0;
    let landing = loop {
        let landing = push_branch(&heads, &git_directory, remote, bookmark)?;
        if push_trunk(&git_directory, remote, &landing, trunk)? {
            break landing;
        }
        let rerun = format!("Last published {landing} to the branch of PR {pr}. Check its current head before you rerun land-pr");
        let previous = std::mem::replace(&mut heads, Heads::read(pr, remote, bookmark, trunk)?);
        if commit_at(&heads.operation, &format!("{landing} & ::{}", heads.base))? == landing {
            break landing;
        }
        if heads.base == previous.base || races == MAIN_RACES {
            return Err(refuse(format!("{landing} is missing from {trunk} on {remote}. {rerun}")));
        }
        if heads.branch != landing || heads.published != landing {
            return Err(refuse(format!("another push reached {trunk} first, and {bookmark} moved too. {rerun}")));
        }
        if commit_at(&heads.operation, &format!("{} & {}::", heads.base, previous.base))? != heads.base {
            return Err(refuse(format!("{trunk} on {remote} was rewritten during the landing. {rerun}")));
        }
        check_target(pr, trunk)?;
        check_records(pr, &headers, &heads.branch, &heads.base)?;
        races += 1;
        println!("land-pr: another push reached {trunk} first; rebasing PR {pr} again");
    };
    let landing = landing.as_str();
    wait_merged(pr)?;

    // GitHub closes a PR whose base branch is deleted, so stacked PRs move to the trunk first.
    let mut stacked_heads = Vec::new();
    for stacked in stacked_prs(bookmark)? {
        quiet(&["gh", "pr", "edit", &stacked, "--base", trunk])?;
        println!("retargeted PR {stacked} to {trunk}");
        stacked_heads.push(field(&stacked, "headRefName", ".headRefName")?);
    }
    // The lease deletes only a branch still at the landed commit; the fetch then drops an unmoved local bookmark.
    let deletion = show(&["git", &git_directory, "push", &format!("--force-with-lease={branch}:{landing}"), remote, &format!(":{branch}")]);
    if deletion.is_err() {
        eprintln!("land-pr: could not confirm deletion of branch {bookmark} on {remote}");
    }
    fetch(remote)?;
    let landed: String = landing.chars().take(8).collect();
    // A stacked head that another workspace holds stayed on the commits before the landing.
    let mut kept = Vec::new();
    for head in &stacked_heads {
        if !log(&format!("present({head}) ~ {landing}::"), "commit_id")?.is_empty() {
            kept.push(head.clone());
        }
    }
    stacked_heads.retain(|head| !kept.contains(head));
    // Publish the rebased stacked heads before any local working-copy cleanup.
    let failed: Vec<&str> =
        stacked_heads.iter().map(String::as_str).filter(|head| show(&["jj", "git", "push", "--remote", remote, "-b", head]).is_err()).collect();
    let moved = move_working_copy(pr, &landed, trunk)?;
    println!("landed PR {pr} at {landed}");
    for head in &kept {
        println!("land-pr: the PR of {head} still shows the landed commits. Its owner rebases it onto {trunk} with `--skip-emptied`");
    }
    if !failed.is_empty() {
        return Err(refuse(format!("push failed for stacked heads {}; push them by hand", failed.join(" "))));
    }
    if expected_head.is_none() {
        deletion?;
    }
    if moved { Ok(()) } else { Err(Failure { code: 1, message: None }) }
}

/// Push `landing` as the trunk with Git and no force: the server refuses to drop a commit that reached the trunk after the rebase.
/// jj's push replaces it. Return whether the trunk holds `landing` now.
fn push_trunk(git_directory: &str, remote: &str, landing: &str, trunk: &str) -> Outcome<bool> {
    let pushed = show(&["git", git_directory, "push", remote, &format!("{landing}:refs/heads/{trunk}")]);
    // The fetch moves the local trunk bookmark to the pushed commit.
    fetch(remote)
        .map_err(|_| refuse(format!("could not verify {trunk} on {remote} after pushing {landing}. Check {trunk} before retrying")))?;
    if pushed.is_err() {
        let published = read(&["jj", "--ignore-working-copy", "log", "-r", &format!("{landing} & ::({trunk}@{remote})"), "--no-graph", "-T", "commit_id"])?;
        return Ok(published == landing);
    }
    Ok(true)
}

/// Wait until GitHub marks the pushed PR merged, which takes up to a minute (PR 306 took 50 s).
fn wait_merged(pr: &str) -> Outcome {
    let mut state = String::new();
    for _ in 0..MERGED_POLLS {
        state = field(pr, "state", ".state")?;
        if state == "MERGED" {
            return Ok(());
        }
        quiet(&["sleep", "5"])?;
    }
    Err(refuse(format!("PR {pr} is {state} 2 min after the push; the bookmark stays")))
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
        for verdict in ["Claude review: PASS at 4be1f00d", "Claude review: PASS (4be1f00)", "Claude review: PASS.\n\nCovers 4be1f00d4be1.", "Claude review: PASS — `4be1f00d`"] {
            assert!(passes(verdict, &head), "{verdict}");
        }
        for verdict in ["", "Claude review: PASS", "Claude review: PASS at 0000000", "Claude review: PASS at 4be1", "Claude review: PASSABLE 4be1f00d", "Claude review: CHANGES NEEDED 4be1f00d", "Claude review: NOT PASS 4be1f00d"] {
            assert!(!passes(verdict, &head), "{verdict}");
        }
    }
}
