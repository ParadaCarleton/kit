//! End a PR's description with the session that opened it: a Claude Code `PostToolUse` hook for `Bash`.
//!
//! A command often hides the output of `gh`, so the hook reads the account's newest PRs from GitHub and finds the command's own.
//! An edit can replace the whole description, so each PR's line is kept in a file, and `gh pr edit` gets that line back.
//! An edit adds no new line: the session that edits a PR may not be the one that opened it.
//! A public repository gets the session's ID alone, because a session's name can tell what a private project is about.
//! The hook also notes when a session ran a command that comments, so `kit pr-comments` tells no session of its own comment.
use crate::process::{Failure, Outcome, fail, quiet, read};
use crate::sessions::registered;
use jiff::{SignedDuration, Timestamp};
use regex::Regex;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

pub const HELP: &str = "\
Reads the hook event on stdin. Add it to ~/.claude/settings.json under hooks.PostToolUse, matcher Bash.
The line is `Session: NAME (ID)`, or `Session: ID` in a public repository. A description that has one keeps it.
~/.local/state/kit/sessions/OWNER/NAME/NUMBER keeps the line of each PR, for an edit that drops it.
~/.local/state/kit/commented/ID/ keeps the times of the session's `gh pr comment` and `gh pr review` commands for a day.";

/// The output beside a `gh pr create` can show the address of an older PR, which another session may own.
const NEW: SignedDuration = SignedDuration::from_mins(15);

/// How far GitHub's clock, which gives whole seconds, can be from ours.
const CLOCKS: SignedDuration = SignedDuration::from_secs(3);

/// The PRs of this account that changed last, in every repository.
const NEWEST: &str = "{viewer{pullRequests(first:20,orderBy:{field:UPDATED_AT,direction:DESC}){nodes{number url body createdAt headRefName baseRepository{nameWithOwner isPrivate}}}}}";

/// The waits before each new look for a PR that `gh pr create` opened: GitHub can list it late.
const WAITS: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(1)];

static CALL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)(?:^|[\s;&|(`])gh\s+pr\s+(create|edit)\b").expect("a literal pattern"));
static HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:--head|-H)[=\s]+["']?([\w./-]+)"#).expect("a literal pattern"));
static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)(?:^|[\s;&|(`])gh\s+pr\s+(comment|review)\b").expect("a literal pattern"));
static SIGNED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^Session: \S.*$").expect("a literal pattern"));

#[derive(Deserialize)]
struct Event {
    session_id: String,
    transcript_path: Option<String>,
    agent_type: Option<String>,
    #[serde(default)]
    duration_ms: i64,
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

/// The name and ID in the `Session:` line of a description, or the ID alone. A description without the line names nobody.
pub fn signed_by(body: &str) -> Vec<String> {
    let Some(line) = SIGNED.find(body) else { return Vec::new() };
    let signer = line.as_str().trim_start_matches("Session: ").trim_end();
    let Some((name, rest)) = signer.rsplit_once(" (") else { return vec![signer.to_owned()] };
    vec![name.to_owned(), rest.split(')').next().unwrap_or(rest).to_owned()]
}

fn commands(home: &Path, session: &str) -> PathBuf {
    home.join(".local/state/kit/commented").join(session)
}

/// Note the time span of a command that comments: one empty file, since parallel commands end at once. Drop the notes of older days.
fn note_comment(event: &Event, home: &Path) -> Outcome {
    let folder = commands(home, &event.session_id);
    fs::create_dir_all(&folder)?;
    let now = Timestamp::now();
    for (path, span) in spans(&folder)? {
        if now.duration_since(span.1) > SignedDuration::from_hours(24) {
            fs::remove_file(path)?;
        }
    }
    let start = now - SignedDuration::from_millis(event.duration_ms);
    Ok(fs::write(folder.join(format!("{}-{}", start.as_millisecond(), now.as_millisecond())), "")?)
}

/// The notes in `folder`: each file with the start and end in its name.
fn spans(folder: &Path) -> Outcome<Vec<(PathBuf, (Timestamp, Timestamp))>> {
    let entries = match fs::read_dir(folder) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let time = |text: &str| Timestamp::from_millisecond(text.parse().ok()?).ok();
    let paths = entries.filter_map(|entry| Some(entry.ok()?.path()));
    Ok(paths.filter_map(|path| {
        let span = path.file_name()?.to_str()?.split_once('-').and_then(|(start, end)| Some((time(start)?, time(end)?)))?;
        Some((path, span))
    }).collect())
}

/// Whether the session ran a command that comments at the time `at`, which GitHub's clock gives in whole seconds.
pub fn commented(home: &Path, session: &str, at: Timestamp) -> Outcome<bool> {
    Ok(spans(&commands(home, session))?.iter().any(|(_, (start, end))| (*start - CLOCKS..=*end + CLOCKS).contains(&at)))
}

/// Whether a command that comments runs below the process `session` now. Its comment is known once it has ended.
pub fn commenting(session: i32) -> bool {
    let Ok(processes) = fs::read_dir("/proc") else { return false };
    let numbers = processes.filter_map(|process| process.ok()?.file_name().to_str()?.parse().ok());
    numbers.filter(|number| {
        let words = fs::read_to_string(format!("/proc/{number}/cmdline")).unwrap_or_default();
        COMMENT.is_match(&words.replace(['\0', '\'', '"'], " "))
    }).any(|number: i32| std::iter::successors(Some(number), |number| parent(*number)).any(|number| number == session))
}

fn parent(process: i32) -> Option<i32> {
    let status = fs::read_to_string(format!("/proc/{process}/status")).ok()?;
    status.lines().find_map(|line| line.strip_prefix("PPid:"))?.trim().parse().ok().filter(|parent| *parent > 0)
}

fn invalid(what: &str) -> impl Fn(serde_json::Error) -> Failure {
    move |error| fail(1, format!("kit sign-pr: {what}: {error}"))
}

/// Whether `word` stands alone somewhere in `text`.
fn names(text: &str, word: &str) -> bool {
    text.split(|mark: char| !mark.is_ascii_alphanumeric()).any(|found| found == word)
}

/// Whether `branch` stands alone somewhere in `text`, and not inside a longer name of a branch or a path.
fn mentions(text: &str, branch: &str) -> bool {
    text.split(|mark: char| !(mark.is_ascii_alphanumeric() || "-_./".contains(mark))).any(|found| found.trim_end_matches('.') == branch)
}

/// Whether the command opened `request` a moment ago. Its output shows the address, or its `--head` names the branch.
/// A script can hide both, with a variable as its `--head`. Then GitHub made the PR while the command ran, and the command or its output mentions the branch.
fn opened(event: &Event, request: &PullRequest) -> bool {
    let (command, output) = (&event.tool_input.command, &event.tool_response.stdout);
    let age = Timestamp::now().duration_since(request.created_at);
    let shown = output.lines().any(|line| line.trim_end() == request.url);
    let mut heads = HEAD.captures_iter(command).map(|head| head[1] == request.head_ref_name).peekable();
    let during = || age <= SignedDuration::from_millis(event.duration_ms) + CLOCKS && [command, output].iter().any(|text| mentions(text, &request.head_ref_name));
    age < NEW && (shown || if heads.peek().is_some() { heads.any(|named| named) } else { during() })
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
    let comments = COMMENT.is_match(&event.tool_input.command);
    if calls.is_empty() && !comments {
        return Ok(());
    }
    let home = std::env::home_dir().ok_or_else(|| fail(1, "kit sign-pr: no home directory"))?;
    if comments {
        note_comment(&event, &home)?;
    }
    if calls.is_empty() {
        return Ok(());
    }
    let name = registered(&home).into_iter().find(|session| session.session_id == event.session_id).and_then(|session| session.name);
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
