//! End a PR's description with the session that opened it: a Claude Code `PostToolUse` hook for `Bash`.
//!
//! An edit can replace the whole description, so `gh pr edit` gets the line back.
//! A public repository gets the session's ID alone, because a session's name can tell what a private project is about.
use crate::process::{Failure, Outcome, fail, quiet, read};
use jiff::{SignedDuration, Timestamp};
use regex::Regex;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;

pub const HELP: &str = "\
Reads the hook event on stdin. Add it to ~/.claude/settings.json under hooks.PostToolUse, matcher Bash.
The line is `Session: NAME (ID)`, or `Session: ID` in a public repository. A description that has one keeps it.";

/// The output beside a `gh pr create` can show the address of an older PR, which another session may own.
const NEW: SignedDuration = SignedDuration::from_mins(15);
static CALL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)(?:^|[;&|(])\s*(?:\w+=\S*\s+)*gh\s+pr\s+(create|edit)\b").expect("a literal pattern"));
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^https://github\.com/([\w.-]+/[\w.-]+)/pull/([0-9]+)\s*$").expect("a literal pattern"));
static SIGNED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^Session: \S").expect("a literal pattern"));

#[derive(Deserialize)]
struct Event {
    session_id: String,
    transcript_path: Option<String>,
    agent_type: Option<String>,
    tool_input: Input,
    #[serde(default)]
    tool_response: Response,
}

#[derive(Deserialize)]
struct Input {
    #[serde(default)]
    command: String,
}

#[derive(Deserialize, Default)]
struct Response {
    #[serde(default)]
    stdout: String,
}

#[derive(Deserialize)]
struct PullRequest {
    body: Option<String>,
    created_at: String,
    base: Base,
}

#[derive(Deserialize)]
struct Base {
    repo: Repository,
}

#[derive(Deserialize)]
struct Repository {
    private: bool,
}

/// An entry of Claude Code's registry of running sessions.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Running {
    session_id: String,
    name: Option<String>,
}

impl Event {
    /// The ID that names the conversation's transcript. A resumed session can carry another one.
    fn conversation(&self) -> &str {
        let transcript = self.transcript_path.as_deref().map(Path::new).filter(|path| path.extension().is_some_and(|extension| extension == "jsonl"));
        transcript.and_then(Path::file_stem).and_then(|stem| stem.to_str()).unwrap_or(&self.session_id)
    }

    fn signature(&self, name: Option<&str>, private: bool) -> String {
        let id = self.conversation();
        let Some(name) = name.filter(|_| private) else { return format!("Session: {id}") };
        let agent = self.agent_type.as_ref().map_or_default(|kind| format!(", subagent {kind}"));
        format!("Session: {name} ({id}){agent}")
    }
}

/// The name of the running session `id`. An entry can vanish or change during the read.
fn session_name(registry: &Path, id: &str) -> Option<String> {
    let entries = fs::read_dir(registry).ok()?.filter_map(|entry| Some(entry.ok()?.path())).filter(|path| path.extension().is_some_and(|extension| extension == "json"));
    entries.filter_map(|path| serde_json::from_str::<Running>(&fs::read_to_string(path).ok()?).ok()).find(|entry| entry.session_id == id)?.name
}

fn invalid(what: &str) -> impl Fn(serde_json::Error) -> Failure {
    move |error| fail(1, format!("kit sign-pr: {what}: {error}"))
}

fn sign(event: &Event, name: Option<&str>, repository: &str, number: &str, edited: bool) -> Outcome {
    let path = format!("repos/{repository}/pulls/{number}");
    let request: PullRequest = serde_json::from_str(&read(&["gh", "api", &path])?).map_err(invalid(&path))?;
    let created: Timestamp = request.created_at.parse().map_err(|error| fail(1, format!("kit sign-pr: {path}: {error}")))?;
    let body = request.body.unwrap_or_default();
    if SIGNED.is_match(&body) || !(edited || Timestamp::now().duration_since(created) < NEW) {
        return Ok(());
    }
    let signed = format!("{}\n\n{}", body.trim_end(), event.signature(name, request.base.repo.private));
    quiet(&["gh", "api", "-X", "PATCH", &path, "-f", &format!("body={}", signed.trim_start())])
}

pub fn main() -> Outcome {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    let event: Event = serde_json::from_str(&text).map_err(invalid("the hook event"))?;
    let calls: BTreeSet<&str> = CALL.captures_iter(&event.tool_input.command).map(|call| call.get(1).expect("the group always matches").as_str()).collect();
    if calls.is_empty() {
        return Ok(());
    }
    let home = std::env::home_dir().ok_or_else(|| fail(1, "kit sign-pr: no home directory"))?;
    let name = session_name(&home.join(".claude/sessions"), &event.session_id);
    let requests: BTreeSet<(&str, &str)> = ADDRESS.captures_iter(&event.tool_response.stdout).map(|found| found.extract().1).map(|[repository, number]| (repository, number)).collect();
    for (repository, number) in requests {
        sign(&event, name.as_deref(), repository, number, calls.contains("edit"))?;
    }
    Ok(())
}
