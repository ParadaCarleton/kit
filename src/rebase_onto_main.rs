//! Rebase the named branches onto GitHub's main, or onto the branch that `checkout::trunk` names, and refuse when that would move another session's work.
//!
//! `jj rebase` takes every descendant along: other workspaces' working copies, other branches and merges that stand on the
//! branch. This tool lists them and changes nothing instead.
use crate::checkout::{fetch_preserving_commits, is_review, trunk};
use crate::github::github_remote;
use crate::process::{Failure, Outcome, carries, fail, limit_silent_http, read, show, token};
use clap::Args;
use serde::Deserialize;
use std::path::Path;

pub const HELP: &str = "\
Run it in any workspace of the repository. It fetches main first.

It refuses when a commit that would move
- is the working copy of another workspace, unless a named branch or `review-*` has that workspace's name;
- carries a bookmark you did not name;
- merges a named branch into other work;
- ends an unnamed line of work outside the named branches and workspaces.
Name every branch of your own stack to move them together.

Exit 1 with conflicts leaves the rebase in place, and prints the command that reverts it.";

#[derive(Args)]
pub struct Arguments {
    /// The branches to move; a stack needs each of its bookmarks here
    #[arg(required = true, value_name = "BRANCH", value_parser = bookmark_name)]
    branches: Vec<String>,
}

/// A bookmark that fits between the quotes of a revset.
fn bookmark_name(text: &str) -> Result<String, String> {
    if text.is_empty() || text.contains(['"', '\\', '\n']) { Err("this names no branch".to_owned()) } else { Ok(text.to_owned()) }
}

fn refuse(message: impl AsRef<str>) -> Failure {
    fail(1, format!("rebase-onto-main: {}", message.as_ref()))
}

/// Quote one word for a pasted shell command.
fn shell_word(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Read one line for each commit in `revset` at `operation`.
fn lines(operation: &str, revset: &str, template: &str) -> Outcome<Vec<String>> {
    let text = read(&["jj", "--at-op", operation, "log", "--no-graph", "-r", revset, "-T", &format!(r#"{template} ++ "\n""#)])?;
    Ok(text.lines().map(str::to_owned).collect())
}

fn latest_operation() -> Outcome<String> {
    read(&["jj", "--ignore-working-copy", "op", "log", "--no-graph", "-n", "1", "-T", "id"])
}

/// Find this rebase's operation. A no-op can leave the operation log unchanged.
fn rebase_operation(token: &str, before: &str) -> Outcome<Option<String>> {
    let template = format!(r#"if({} && description.starts_with("rebase"), id ++ "\n")"#, carries(token));
    let operations = read(&["jj", "--ignore-working-copy", "op", "log", "--no-graph", "-n", "1000", "-T", &template])?;
    if let Some(operation) = operations.lines().next() {
        return Ok(Some(operation.to_owned()));
    }
    if latest_operation()? == before {
        return Ok(None);
    }
    Err(refuse("could not identify the rebase operation; inspect the operation log before pushing"))
}

/// Read the target of a single, unambiguous bookmark.
fn bookmark_target(operation: &str, revset: &str, name: &str) -> Outcome<String> {
    let commits = lines(operation, revset, "commit_id")?;
    let [commit] = commits.as_slice() else {
        return Err(refuse(format!("{name} names no single commit; nothing moved")));
    };
    Ok(commit.clone())
}

const NAMED: &str = r#"commit_id.short() ++ " " ++ description.first_line()"#;

#[derive(Deserialize)]
struct Owners {
    commit: String,
    workspaces: Vec<String>,
    bookmarks: Vec<String>,
}

/// Why each commit that the rebase would move belongs to somebody else.
fn others_work(operation: &str, own: &str, branches: &[String]) -> Outcome<Vec<String>> {
    let template = concat!(
        r#"json({"commit" => commit_id.short(), "workspaces" => working_copies.filter(|copy| !copy.current_workspace()).map(|copy| copy.name()),"#,
        r#" "bookmarks" => local_bookmarks.map(|mark| mark.name())})"#,
    );
    let mut found = Vec::new();
    for line in lines(operation, &format!("({own})::"), template)? {
        let Owners { commit, workspaces, bookmarks } = serde_json::from_str(&line)
            .map_err(|error| refuse(format!("could not read commit ownership from jj: {error}")))?;
        let mine = |name: &String| branches.contains(name);
        let foreign = workspaces.iter().filter(|name| !is_review(name) && !mine(name));
        found.extend(foreign.map(|name| format!("{commit} is the working copy of workspace {name}")));
        found.extend(bookmarks.iter().filter(|name| !mine(name)).map(|name| format!("{commit} carries the branch {name}")));
    }
    let merges = lines(operation, &format!("(({own}):: ~ ({own})) & merges()"), NAMED)?;
    found.extend(merges.into_iter().map(|commit| format!("{commit}: merges a named branch into other work")));
    let detached = format!(r#"((({own}):: ~ ({own})) & visible_heads()) ~ (working_copies() | bookmarks() | merges() | (empty() & description(exact:"")))"#);
    found.extend(lines(operation, &detached, NAMED)?.into_iter().map(|commit| format!("{commit}: ends an unnamed line of work")));
    Ok(found)
}

pub fn main(arguments: &Arguments) -> Outcome {
    limit_silent_http()?;
    let branches = &arguments.branches;
    let trunk = trunk(Path::new("."))?;
    if branches.iter().any(|branch| *branch == trunk || branch == "main") {
        return Err(refuse(format!("name a branch other than main and {trunk}; nothing moved")));
    }
    let remote = github_remote("rebase-onto-main")?;
    fetch_preserving_commits(&["--ignore-working-copy", "--remote", &remote, "--branch", &trunk])?;
    read(&["jj", "log", "--no-graph", "-r", "@", "-T", "commit_id"])?;
    let operation = latest_operation()?;
    let main = format!("remote_bookmarks(exact:{}, remote=exact:{})", serde_json::json!(trunk), serde_json::json!(remote));
    let onto = bookmark_target(&operation, &main, &format!("{trunk}@{remote}"))?;
    let patterns: Vec<String> = branches.iter().map(|branch| format!("exact:{}", serde_json::json!(branch))).collect();
    let mut pinned = vec![format!("exactly(exactly({main}, 1) ~ {onto}, 0)")];
    let mut heads = Vec::new();
    for (branch, pattern) in branches.iter().zip(&patterns) {
        let mark = format!("bookmarks({pattern})");
        let head = bookmark_target(&operation, &mark, branch)?;
        pinned.push(format!("exactly(exactly({mark}, 1) ~ {head}, 0)"));
        heads.push(head);
    }
    let own = format!("{onto}..({})", heads.join(" | "));
    let others = others_work(&operation, &own, branches)?;
    if !others.is_empty() {
        return Err(refuse(format!("the rebase would move other work; nothing moved:\n  {}", others.join("\n  "))));
    }
    let scope = format!("({own})::");
    let foreign_marks = format!("bookmarks(~({}))", patterns.join(" | "));
    // Recheck the plan as part of the rebase, after jj loads its transaction and snapshots this workspace.
    pinned.push(format!("exactly(({scope}) ~ at_operation({operation}, {scope}), 0)"));
    pinned.push(format!("exactly((({scope}) & working_copies()) ~ at_operation({operation}, working_copies()), 0)"));
    pinned.push(format!("exactly(({scope}) & {foreign_marks}, 0)"));
    let source = format!("roots({own}) | {}", pinned.join(" | "));
    let run = token("rebase-onto-main");
    show(&["jj", "rebase", "-s", &source, "-d", &onto, "--config", &format!("rebase-onto-main.token='{run}'")])?;
    let rebased = rebase_operation(&run, &operation)?;
    let current = rebased.as_deref().unwrap_or(&operation);
    let marks = patterns.iter().map(|pattern| format!("bookmarks({pattern})")).collect::<Vec<_>>().join(" | ");
    let affected = format!("({onto}..({marks}))::");
    let checked = if rebased.is_some() { format!("({affected}) | (all() ~ at_operation(@-, all()))") } else { affected };
    let conflicts = lines(current, &format!("({checked}) & conflicts()"), NAMED)?;
    if !conflicts.is_empty() {
        let revert = rebased.map_or_else(|| "\nResolve the existing conflicts before pushing.".to_owned(), |operation| {
            format!("\nResolve them, or revert this rebase: jj op revert {operation}")
        });
        return Err(refuse(format!("{} commits conflict:\n  {}{revert}", conflicts.len(), conflicts.join("\n  "))));
    }
    let flags: Vec<String> = branches.iter().map(|branch| format!("-b {}", shell_word(&format!("exact:{branch}")))).collect();
    println!("Push: jj git push --remote={} {}", shell_word(&remote), flags.join(" "));
    Ok(())
}
