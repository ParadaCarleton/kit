//! End a PR's description with the session that opened it: a Claude Code `PostToolUse` hook for `Bash`.
//!
//! A command often hides the output of `gh`, so the hook reads the account's newest PRs from GitHub and finds the command's own.
//! An edit can replace the whole description, so each PR's line is kept in a file, and `gh pr edit` gets that line back.
//! An edit adds no new line: the session that edits a PR may not be the one that opened it.
//! A public repository gets the session's ID alone, because a session's name can tell what a private project is about.
use crate::process::{Failure, Outcome, fail, quiet, read};
use jiff::{SignedDuration, Timestamp};
use regex::Regex;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

pub const HELP: &str = "\
Reads the hook event on stdin. Add it to ~/.claude/settings.json under hooks.PostToolUse, matcher Bash.
The line is `Session: NAME (ID)`, or `Session: ID` in a public repository. A description that has one keeps it.
~/.local/state/kit/sessions/OWNER/NAME/NUMBER keeps the line of each PR, for an edit that drops it.";

/// The output beside a `gh pr create` can show the address of an older PR, which another session may own.
const NEW: SignedDuration = SignedDuration::from_mins(15);

/// The PRs of this account that changed last, in every repository.
const NEWEST: &str = "{viewer{pullRequests(first:20,orderBy:{field:UPDATED_AT,direction:DESC}){nodes{number url body createdAt headRefName baseRepository{nameWithOwner isPrivate}}}}}";

/// The waits before each new look for a PR that `gh pr create` opened: GitHub can list it late.
const WAITS: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(1)];

static CALL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)(?:^|[\s;&|(`])gh\s+pr\s+(create|edit)\b").expect("a literal pattern"));
static HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:--head|-H)[=\s]+["']?([\w./-]+)"#).expect("a literal pattern"));
static SIGNED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^Session: \S.*$").expect("a literal pattern"));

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
#[serde(rename_all = "camelCase")]
struct PullRequest {
    number: u32,
    url: String,
    body: String,
    created_at: Timestamp,
    head_ref_name: String,
    base_repository: Repository,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Repository {
    name_with_owner: String,
    is_private: bool,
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

/// Whether `word` stands alone somewhere in `text`.
fn names(text: &str, word: &str) -> bool {
    text.split(|mark: char| !mark.is_ascii_alphanumeric()).any(|found| found == word)
}

/// Whether the command opened `request` a moment ago. Its output shows the address, or its `--head` names the branch.
fn opened(event: &Event, request: &PullRequest) -> bool {
    let shown = event.tool_response.stdout.lines().any(|line| line.trim_end() == request.url);
    let named = || HEAD.captures_iter(&event.tool_input.command).any(|head| head[1] == request.head_ref_name);
    Timestamp::now().duration_since(request.created_at) < NEW && (shown || named())
}

/// Give a PR of the command its line back, or its first line when the command opened it. `kept` is the file of the PR's line.
fn sign(event: &Event, name: Option<&str>, request: &PullRequest, new: bool, kept: &Path) -> Outcome {
    if let Some(line) = SIGNED.find(&request.body) {
        return keep(kept, line.as_str().trim_end());
    }
    let line = match fs::read_to_string(kept) {
        Ok(line) => line,
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error.into()),
        Err(_) if new => event.signature(name, request.base_repository.is_private),
        Err(_) => return Ok(()),
    };
    keep(kept, &line)?;
    let path = format!("repos/{}/pulls/{}", request.base_repository.name_with_owner, request.number);
    let signed = format!("{}\n\n{line}", request.body.trim_end());
    quiet(&["gh", "api", "-X", "PATCH", &path, "-f", &format!("body={}", signed.trim_start())])
}

fn newest() -> Outcome<Vec<PullRequest>> {
    let listing = read(&["gh", "api", "graphql", "-f", &format!("query={NEWEST}"), "--jq", ".data.viewer.pullRequests.nodes"])?;
    serde_json::from_str(&listing).map_err(invalid("the newest PRs"))
}

fn keep(kept: &Path, line: &str) -> Outcome {
    fs::create_dir_all(kept.parent().expect("a file in the state folder"))?;
    Ok(fs::write(kept, line)?)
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
    let sign_all = || -> Outcome<bool> {
        let mut found = false;
        for request in newest()? {
            let new = calls.contains("create") && opened(&event, &request);
            let edited = calls.contains("edit") && (names(&event.tool_input.command, &request.number.to_string()) || event.tool_response.stdout.contains(&request.url));
            if new || edited {
                let kept = home.join(".local/state/kit/sessions").join(&request.base_repository.name_with_owner).join(request.number.to_string());
                sign(&event, name.as_deref(), &request, new, &kept)?;
            }
            found |= new;
        }
        Ok(found)
    };
    let mut waits = WAITS.iter();
    while !sign_all()? && calls.contains("create") {
        let Some(wait) = waits.next() else { break };
        std::thread::sleep(*wait);
    }
    Ok(())
}
