//! Rebase the named branches onto GitHub's main, and refuse when that would move another session's work.
//!
//! `jj rebase` takes every descendant along: other workspaces' working copies, other branches and merges that stand on the
//! branch. This tool lists them and changes nothing instead.
use crate::github::github_remote;
use crate::process::{Failure, Outcome, carries, fail, limit_silent_http, quiet, read, show, token};
use clap::Args;
use serde::Deserialize;

pub const HELP: &str = "\
Run it in any workspace of the repository. It fetches main first.

It refuses when a commit that would move
- is the working copy of another workspace, unless a named branch or `review-*` has that workspace's name;
- carries a bookmark you did not name;
- merges a named branch into other work.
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
    if text.is_empty() || text == "main" || text.contains(['"', '\\', '\n']) { Err("name a branch other than main".to_owned()) } else { Ok(text.to_owned()) }
}

fn refuse(message: impl AsRef<str>) -> Failure {
    fail(1, format!("rebase-onto-main: {}", message.as_ref()))
}

/// One line of `template` for each commit of `revset`.
fn lines(revset: &str, template: &str) -> Outcome<Vec<String>> {
    let text = read(&["jj", "--ignore-working-copy", "log", "--no-graph", "-r", revset, "-T", &format!(r#"{template} ++ "\n""#)])?;
    Ok(text.lines().map(str::to_owned).collect())
}

const NAMED: &str = r#"commit_id.short() ++ " " ++ description.first_line()"#;

#[derive(Deserialize)]
struct Owners {
    commit: String,
    workspaces: Vec<String>,
    bookmarks: Vec<String>,
}

/// Why each commit that the rebase would move belongs to somebody else.
fn others_work(own: &str, branches: &[String]) -> Outcome<Vec<String>> {
    let template = concat!(
        r#"json({"commit" => commit_id.short(), "workspaces" => working_copies.filter(|copy| !copy.current_workspace()).map(|copy| copy.name()),"#,
        r#" "bookmarks" => local_bookmarks.map(|mark| mark.name())})"#,
    );
    let mut found = Vec::new();
    for line in lines(&format!("({own})::"), template)? {
        let Owners { commit, workspaces, bookmarks } = serde_json::from_str(&line)
            .map_err(|error| refuse(format!("could not read commit ownership from jj: {error}")))?;
        let mine = |name: &String| branches.contains(name);
        let foreign = workspaces.iter().filter(|name| !name.starts_with("review-") && !mine(name));
        found.extend(foreign.map(|name| format!("{commit} is the working copy of workspace {name}")));
        found.extend(bookmarks.iter().filter(|name| !mine(name)).map(|name| format!("{commit} carries the branch {name}")));
    }
    let merges = lines(&format!("(({own}):: ~ ({own})) & merges()"), NAMED)?;
    found.extend(merges.into_iter().map(|commit| format!("{commit}: merges a named branch into other work")));
    Ok(found)
}

pub fn main(arguments: &Arguments) -> Outcome {
    limit_silent_http()?;
    let branches = &arguments.branches;
    let remote = github_remote("rebase-onto-main")?;
    quiet(&["jj", "--ignore-working-copy", "git", "fetch", "--remote", &remote, "--branch", "main",
        "--config", "git.abandon-unreachable-commits=false",
    ])?;
    let onto = format!("main@{remote}");
    let marks: Vec<String> = branches.iter().map(|branch| format!(r#"bookmarks(exact:"{branch}")"#)).collect();
    for (branch, mark) in branches.iter().zip(&marks) {
        if lines(mark, "commit_id")?.len() != 1 {
            return Err(refuse(format!("{branch} names no single commit; nothing moved")));
        }
    }
    let own = format!("{onto}..({})", marks.join(" | "));
    let others = others_work(&own, branches)?;
    if !others.is_empty() {
        return Err(refuse(format!("the rebase would move other work; nothing moved:\n  {}", others.join("\n  "))));
    }
    let run = token("rebase-onto-main");
    show(&["jj", "rebase", "-s", &format!("roots({own})"), "-d", &onto, "--config", &format!("rebase-onto-main.token='{run}'")])?;
    let conflicts = lines(&format!("({own}) & conflicts()"), NAMED)?;
    if !conflicts.is_empty() {
        let template = format!(r#"if({}, id.short() ++ "\n")"#, carries(&run));
        let operations = read(&["jj", "--ignore-working-copy", "op", "log", "--no-graph", "-n", "1000", "-T", &template])?;
        let revert = operations.lines().next().map_or_else(String::new, |operation| format!("\nResolve them, or revert this rebase: jj op revert {operation}"));
        return Err(refuse(format!("{} commits conflict:\n  {}{revert}", conflicts.len(), conflicts.join("\n  "))));
    }
    let flags: Vec<String> = branches.iter().map(|branch| format!("-b {branch}")).collect();
    println!("Push: jj git push --remote {remote} {}", flags.join(" "));
    Ok(())
}
