//! Adversarial review of a change by its slice's persistent Codex reviewer session.
//!
//! The slice is `.claude/agents/SLICE.md` in the repository. Its frontmatter names the reviewer, `reviewer: codex`
//! (optional `reviewer_model:`). Sessions live in `~/.local/state/claude-review/<repository>/` and survive Claude sessions.
use crate::process::{Failure, Outcome, fail};
use regex::Regex;
use rustix::fs::{FlockOperation, flock};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

const REVIEW_SECONDS: &str = "3600";
const REVIEWER: &str = "codex";
const PRIMER: &str = include_str!("review/primer.txt");
const REQUEST: &str = include_str!("review/request.txt");
const FIXES: &str = include_str!("review/fixes.txt");
const AUDIT: &str = include_str!("review/audit.txt");
const NUDGE: &str = include_str!("review/nudge.txt");

pub const HELP: &str = "\
Run from inside a repository or one of its jj workspaces:
  review SLICE REVSET       review the diff of REVSET (jj revset, or git range); print the findings file. In a jj repository
                            the reviewer also commits its fixes on top of REVSET in `.worktrees/review-SLICE`, one per finding
  review show SLICE         print the slice's reviewer, session and past findings
  review reset SLICE        forget the session; the next review primes a new one
  review audit SLICE        review the slice's whole current code for architecture and the user's rules; print the findings file
  review reply SLICE TEXT   send a rebuttal or a ruling to the session, so it stops raising a settled finding; print its answer
                            and append both to replies.md
The author keeps a fix commit by building on it, or undoes it with `jj revert -r COMMIT`. Replies and audits edit nothing.
Exit codes: 0 review written, 2 usage or setup error, 3 reviewer failed.";

fn refuse(message: impl AsRef<str>) -> Failure {
    fail(2, format!("review: {}", message.as_ref()))
}

fn broken(message: impl AsRef<str>) -> Failure {
    fail(3, format!("review: {}", message.as_ref()))
}

/// Replace each `{name}` of `template` in one pass, so a filled-in text is never read as a template.
fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let names = Regex::new(r"\{([a-z_]+)\}").expect("a literal pattern");
    let value = |found: &regex::Captures| {
        values.iter().find(|(name, _)| *name == &found[1]).map_or_else(|| found[0].to_owned(), |(_, value)| (*value).to_owned())
    };
    names.replace_all(template, value).into_owned()
}

/// Run `words` in `folder`; return its stdout. The end of its stderr goes into the failure.
fn run(words: &[&str], folder: &Path) -> Outcome<String> {
    // codex exec appends a piped stdin to its prompt and waits for EOF; a caller's open socket hung it forever.
    let done = Command::new("timeout").arg(REVIEW_SECONDS).args(words).current_dir(folder).stdin(Stdio::null()).output()?;
    if done.status.success() {
        return Ok(String::from_utf8_lossy(&done.stdout).into_owned());
    }
    let errors = String::from_utf8_lossy(&done.stderr);
    let tail: String = errors.trim().chars().rev().take(2000).collect::<Vec<_>>().into_iter().rev().collect();
    Err(broken(format!("{} exited {}: {tail}", words[0], crate::process::shell_code(done.status))))
}

/// Where a review runs: the repository's root, the workspace's root and whether jj manages them.
struct Place {
    repo: PathBuf,
    workspace: PathBuf,
    jj: bool,
}

fn place(folder: &Path) -> Outcome<Place> {
    for workspace in folder.ancestors() {
        let store = workspace.join(".jj/repo");
        if store.is_dir() {
            return Ok(Place { repo: workspace.into(), workspace: workspace.into(), jj: true });
        }
        if store.is_file() {
            // A secondary jj workspace points at the main repository's store.
            let main = workspace.join(".jj").join(fs::read_to_string(&store)?.trim()).canonicalize()?;
            let repo = main.ancestors().nth(2).ok_or_else(|| refuse(format!("{} has no repository above it", main.display())))?;
            return Ok(Place { repo: repo.into(), workspace: workspace.into(), jj: true });
        }
        if workspace.join(".git").exists() {
            let common = run(&["git", "rev-parse", "--path-format=absolute", "--git-common-dir"], workspace)?;
            let repo = Path::new(common.trim()).parent().unwrap_or(workspace);
            return Ok(Place { repo: repo.into(), workspace: workspace.into(), jj: false });
        }
    }
    Err(refuse(format!("{} is in no jj or git repository", folder.display())))
}

/// A slice's reviewer model and the full text of its definition.
struct Slice {
    model: Option<String>,
    text: String,
}

fn definition(repo: &Path, name: &str) -> Outcome<Slice> {
    let path = repo.join(format!(".claude/agents/{name}.md"));
    let text = fs::read_to_string(&path).map_err(|_| refuse(format!("no slice definition {}", path.display())))?;
    let front = text.strip_prefix("---\n").and_then(|rest| rest.split_once("\n---\n")).map_or("", |(front, _)| front);
    let setting = |key: &str| front.lines().find_map(|line| Some(line.strip_prefix(key)?.strip_prefix(':')?.trim().to_owned()));
    if setting("reviewer").as_deref() != Some(REVIEWER) {
        return Err(refuse(format!("{} must set `reviewer:` to {REVIEWER}", path.display())));
    }
    Ok(Slice { model: setting("reviewer_model"), text })
}

/// The slice's reviewer session, one request at a time.
struct Session<'a> {
    folder: &'a Path,
    model: Option<String>,
}

impl Session<'_> {
    /// Send `prompt` to `thread` (a new thread when None), run in `workspace`; return the thread and the reply.
    /// The reviewer may write only the `writable` folders; none means read-only.
    fn ask(&self, thread: Option<&str>, workspace: &Path, prompt: &str, writable: &[PathBuf]) -> Outcome<(String, String)> {
        let reply = tempfile::NamedTempFile::new_in(self.folder)?;
        let reply_path = reply.path().to_string_lossy();
        let roots = format!("sandbox_workspace_write.writable_roots={}", json!(writable));
        let mut options = vec!["--skip-git-repo-check", "-c"];
        if writable.is_empty() {
            options.push(r#"sandbox_mode="read-only""#);
        } else {
            options.extend([r#"sandbox_mode="workspace-write""#, "-c", &roots]);
        }
        if let Some(model) = &self.model {
            options.extend(["-m", model]);
        }
        options.extend(["-o", &reply_path]);
        let thread = if let Some(thread) = thread {
            run(&[&["codex", "exec", "resume"], &options[..], &[thread, prompt]].concat(), workspace)?;
            thread.to_owned()
        } else {
            let output = run(&[&["codex", "exec", "--json"], &options[..], &[prompt]].concat(), workspace)?;
            let found = Regex::new(r#""thread_id":"([^"]+)""#).expect("a literal pattern").captures(&output).map(|found| found[1].to_owned());
            found.ok_or_else(|| broken("codex printed no thread_id"))?
        };
        Ok((thread, fs::read_to_string(reply.path())?))
    }
}

/// The workspace where the reviewer commits its fixes, and the change ID they build on.
struct Fixes {
    workspace: PathBuf,
    change: String,
}

impl Fixes {
    /// The slice's review workspace, its @ a new empty commit on the head of `revset`. `revset` resolves in the author's
    /// workspace, where `@` means the author's working copy.
    fn prepare(place: &Place, slice: &str, revset: &str, operation: &str) -> Outcome<Self> {
        let heads = run(&["jj", "--at-op", operation, "log", "--no-graph", "-r", &format!("heads({revset})"), "-T", r#"commit_id ++ "\n""#], &place.workspace)?;
        let heads: Vec<&str> = heads.split_whitespace().collect();
        let [head] = heads[..] else {
            return Err(refuse(format!("revset {revset} has {} heads; the fixes need one change to build on", heads.len())));
        };
        let change = run(&["jj", "--at-op", operation, "log", "--no-graph", "-r", head, "-T", "change_id"], &place.workspace)?;
        let workspace = place.repo.join(format!(".worktrees/review-{slice}"));
        if !workspace.exists() {
            fs::create_dir_all(place.repo.join(".worktrees"))?;
            // No Git worktree: the Codex sandbox keeps `.git` read-only, so a colocated workspace cannot commit.
            let name = format!("review-{slice}");
            run(&["jj", "workspace", "add", "--no-colocate", "--name", &name, "-r", head, &workspace.to_string_lossy()], &place.repo)?;
        }
        run(&["jj", "workspace", "update-stale"], &workspace)?;
        run(&["jj", "new", head], &workspace)?;
        Ok(Self { workspace, change })
    }

    /// The folders the reviewer may write. The fix commits live in the repository's store, outside the workspace.
    fn writable(&self, repo: &Path) -> Vec<PathBuf> {
        let git = repo.join(".git");
        [self.workspace.clone(), repo.join(".jj")].into_iter().chain(git.exists().then_some(git)).collect()
    }

    /// The part of the findings file that lists the reviewer's fix commits.
    fn landing(&self) -> Outcome<String> {
        // The reviewer's commits from inside its sandbox can leave the workspace stale.
        run(&["jj", "workspace", "update-stale"], &self.workspace)?;
        let operation = run(&["jj", "--ignore-working-copy", "op", "log", "--no-graph", "-n", "1", "-T", "id"], &self.workspace)?;
        let history = ["jj", "--at-op", &operation, "log", "--no-graph"];
        let reviewed = format!("exactly(change_id({}) & ::@, 1)", self.change);
        let base = run(&[&history[..], &["-r", &reviewed, "-T", "commit_id.short(12)"]].concat(), &self.workspace)?;
        let own = format!("{reviewed}..@ ~ empty()");
        let template = r#"commit_id.short(12) ++ " " ++ description.first_line() ++ "\n""#;
        let commits = run(&[&history[..], &["-r", &own, "-T", template]].concat(), &self.workspace)?;
        Ok(format!(
            "Fix commits on {} in {} (keep: build on the last; undo one: `jj revert -r COMMIT`):\n\n{}\n",
            base, self.workspace.display(), if commits.is_empty() { "(none)" } else { &commits }
        ))
    }
}

/// One request to the reviewer: what to send, and how the findings file names it.
struct Request {
    label: String,
    title: String,
    subject: String,
    prompt: String,
    fixes: Option<Fixes>,
}

fn audit_request(workspace: &Path) -> Request {
    Request {
        label: format!("audit-{}", jiff::ZonedDateTime::now().strftime("%Y%m%dT%H%M%S")),
        title: "audit of the whole slice".to_owned(),
        subject: "the slice audit".to_owned(),
        prompt: fill(AUDIT, &[("workspace", &workspace.to_string_lossy())]),
        fixes: None,
    }
}

fn review_request(place: &Place, folder: &Path, slice: &str, revset: &str) -> Outcome<Request> {
    let operation = if place.jj {
        run(&["jj", "status"], &place.workspace)?;
        Some(run(&["jj", "--ignore-working-copy", "op", "log", "--no-graph", "-n", "1", "-T", "id"], &place.workspace)?)
    } else {
        None
    };
    let diff = if let Some(operation) = &operation {
        run(&["jj", "--at-op", operation, "diff", "--git", "-r", revset], &place.workspace)?
    } else {
        run(&["git", "diff", "--no-ext-diff", "--no-color", revset], &place.workspace)?
    };
    if diff.trim().is_empty() {
        return Err(refuse(format!("revset {revset} has an empty diff")));
    }
    let digest = Sha256::digest(diff.as_bytes());
    let label = format!("{:012x}", digest.iter().take(6).fold(0_u64, |number, byte| number << 8 | u64::from(*byte)));
    let diff_file = folder.join(format!("{label}.diff"));
    fs::write(&diff_file, &diff)?;
    let fixes = operation.as_deref().map(|operation| Fixes::prepare(place, slice, revset, operation)).transpose()?;
    let fix_text = fixes.as_ref().map_or_default(|fixes| fill(FIXES, &[("fix_workspace", &fixes.workspace.to_string_lossy()), ("slice", slice)]));
    let subject = diff_file.to_string_lossy().into_owned();
    let prompt = fill(REQUEST, &[("diff", &subject), ("revset", revset), ("workspace", &place.workspace.to_string_lossy()), ("fixes", &fix_text)]);
    Ok(Request { label, title: format!("review of `{revset}`"), subject, prompt, fixes })
}

/// `value` as JSON with one space of indent.
fn pretty(value: &Value) -> String {
    let mut text = Vec::new();
    let mut writer = serde_json::Serializer::with_formatter(&mut text, serde_json::ser::PrettyFormatter::with_indent(b" "));
    serde::Serialize::serialize(value, &mut writer).expect("a JSON value always serializes");
    String::from_utf8(text).expect("JSON is UTF-8")
}

fn show(folder: &Path, state: &Value) -> Outcome {
    println!("{}", pretty(state));
    let mut files: Vec<PathBuf> = fs::read_dir(folder)?.filter_map(|entry| Some(entry.ok()?.path())).filter(|path| path.extension().is_some_and(|kind| kind == "md")).collect();
    files.sort();
    for file in files {
        println!("{}", file.display());
    }
    Ok(())
}

pub fn main(words: &[String]) -> Outcome {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let (command, slice, text) = match words[..] {
        [command @ ("show" | "reset" | "audit"), slice] => (command, slice, ""),
        ["reply", slice, text] => ("reply", slice, text),
        ["show" | "reset" | "audit" | "reply", ..] => return Err(refuse(format!("wrong arguments\n{HELP}"))),
        [slice, revset] => ("review", slice, revset),
        _ => return Err(refuse(format!("wrong arguments\n{HELP}"))),
    };
    if !matches!(Path::new(slice).components().next(), Some(Component::Normal(name)) if name == slice) {
        return Err(refuse("the slice name must be one path component"));
    }
    let place = place(&std::env::current_dir()?)?;
    let home = std::env::home_dir().ok_or_else(|| refuse("no home directory"))?;
    let repository = place.repo.to_string_lossy().trim_matches('/').replace('/', "-");
    let folder = home.join(".local/state/claude-review").join(repository).join(slice);
    let folder = folder.as_path();
    fs::create_dir_all(folder)?;
    let lock = File::create(folder.join("lock"))?;
    flock(&lock, FlockOperation::LockExclusive).map_err(std::io::Error::from)?; // one session serves one request at a time
    let state_file = folder.join("session.json");
    let state: Value = match fs::read_to_string(&state_file) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| refuse(format!("{}: {error}", state_file.display())))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(error) => return Err(refuse(format!("{}: {error}", state_file.display()))),
    };
    let known = |key: &str| state[key].as_str().map(str::to_owned);
    match command {
        "show" => return show(folder, &state),
        "reset" => {
            if state_file.exists() {
                fs::remove_file(&state_file)?;
            }
            println!("review: {slice} session forgotten");
            return Ok(());
        }
        "reply" => {
            let thread = known("session").ok_or_else(|| refuse(format!("{slice} has no session yet")))?;
            let prompt = format!("The author answers your findings. Weigh the answer against the code; keep it for later reviews. Reply briefly.\n\n{text}");
            let (_, answer) = Session { folder, model: known("model") }.ask(Some(&thread), &place.workspace, &prompt, &[])?;
            // A reply settles a finding without a findings file; log it so the merger can check it.
            let mut log = File::options().append(true).create(true).open(folder.join("replies.md"))?;
            let now = jiff::ZonedDateTime::now().strftime("%Y-%m-%dT%H:%M:%S").to_string();
            write!(log, "\n## {now} workspace {}\n\nAuthor:\n{text}\n\nReviewer:\n{answer}\n", place.workspace.display())?;
            println!("{answer}");
            return Ok(());
        }
        _ => {}
    }
    let definition = definition(&place.repo, slice)?;
    let session = Session { folder, model: definition.model };
    let request = if command == "audit" { audit_request(&place.workspace) } else { review_request(&place, folder, slice, text)? };
    let thread = if let Some(thread) = known("session") {
        thread
    } else {
        let primer = fill(PRIMER, &[("slice", slice), ("repo", &place.repo.to_string_lossy()), ("definition", &definition.text)]);
        let (thread, _) = session.ask(None, &place.workspace, &primer, &[])?;
        fs::write(&state_file, json!({"reviewer": REVIEWER, "model": session.model, "session": thread}).to_string())?;
        thread
    };
    let workspace = request.fixes.as_ref().map_or(&place.workspace, |fixes| &fixes.workspace);
    let writable = request.fixes.as_ref().map_or_default(|fixes| fixes.writable(&place.repo));
    let (_, mut reply) = session.ask(Some(&thread), workspace, &request.prompt, &writable)?;
    if reply.trim().is_empty() {
        // A reviewer can end a turn mid-review with no answer; ask once for the verdict.
        reply = session.ask(Some(&thread), workspace, &fill(NUDGE, &[("diff", &request.subject)]), &writable)?.1;
    }
    if reply.trim().is_empty() {
        return Err(broken(format!("{REVIEWER} gave an empty reply twice; no findings file written (session {thread})")));
    }
    let landing = request.fixes.as_ref().map(Fixes::landing).transpose()?.unwrap_or_default();
    let findings = folder.join(format!("{}.md", request.label));
    let header = format!("Reviewer {REVIEWER}, session {thread}, workspace {}.", place.workspace.display());
    fs::write(&findings, format!("# {slice} {}\n\n{header}\n\n{landing}\n{reply}\n", request.title))?;
    println!("{}", findings.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_filled_in_text_is_never_read_as_a_template() {
        assert_eq!(fill("{diff} {other} ::Vector{Int}", &[("diff", "{revset}"), ("revset", "no")]), "{revset} {other} ::Vector{Int}");
    }

    #[test]
    fn every_placeholder_of_the_prompts_has_a_value() {
        let names = |text: &str| -> Vec<String> { Regex::new(r"\{([a-z_]+)\}").unwrap().captures_iter(text).map(|found| found[1].to_owned()).collect() };
        assert_eq!(names(PRIMER), ["slice", "repo", "definition"]);
        assert_eq!(names(REQUEST), ["diff", "revset", "workspace", "fixes"]);
        assert_eq!(names(FIXES), ["fix_workspace", "slice"]);
        assert_eq!(names(AUDIT), ["workspace"]);
        assert_eq!(names(NUDGE), ["diff"]);
    }
}
