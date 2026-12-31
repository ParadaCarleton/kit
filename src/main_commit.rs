//! Commit the named Markdown files of this workspace (board, plan, memory) straight onto main, or the
//! branch that `checkout::trunk` names, and push them.
//!
//! Edits to other files stay uncommitted, so another session's edits stay out. Code lands through a PR: this refuses
//! any path but `.md`, and a run without a change. It rebases onto main first: `land-pr` in another workspace may
//! have moved main under it.
use crate::checkout::{fetch_preserving_commits, jj_preserving_commits, trunk};
use crate::process::{Failure, Outcome, carries, fail, limit_silent_http, quiet, read, read_bytes, token};
use rustix::fs::{FlockOperation, fcntl_lock};
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::time::{Duration, Instant};

const LOCK_SECONDS: u64 = 300;
const USAGE: &str = "usage: main-commit MESSAGE PATH...";
const UNOWNED_HEADS: &str = "visible_heads() ~ (bookmarks() | remote_bookmarks() | tags() | working_copies())";

/// What the last line of a failed run must say.
#[derive(Default)]
struct Progress {
    hint: String,
    /// The local commit that holds the edits while main lacks it.
    unpushed: Option<String>,
}

pub fn main(message: &str, files: &[String]) -> Outcome {
    if files.is_empty() {
        return Err(fail(64, USAGE));
    }
    limit_silent_http()?;
    let code: Vec<&str> = files.iter().map(String::as_str).filter(|file| !file.ends_with(".md")).collect();
    if !code.is_empty() {
        return Err(fail(1, format!("main-commit: {} must land through a PR; nothing pushed", code.join(" "))));
    }
    let lock_path = read(&["jj", "--ignore-working-copy", "git", "root"])
        .map(|directory| format!("{directory}/main-commit.lock"))
        .map_err(|failure| report(&failure, Progress::default()))?;
    let _lock = lock_repository(&lock_path).map_err(|failure| {
        report(&failure, Progress { hint: format!(" Could not acquire the repository lock at {lock_path}."), unpushed: None })
    })?;
    let mut progress = Progress::default();
    commit(message, files, &mut progress).map_err(|failure| report(&failure, progress))
}

/// End a failed transaction with one line that holds its exit status. A caller may keep only the last line.
fn report(failure: &Failure, mut progress: Progress) -> Failure {
    if let Some(message) = &failure.message {
        eprintln!("{message}");
    }
    // A later run rebases this checkout onto main, which would take a stranded commit's edits off the disk.
    // Return the edits only while the commit is this checkout's own parent and nobody else holds or builds on it.
    if let Some(commit) = &progress.unpushed {
        let source = format!(
            "exactly({commit} & @- ~ ::(bookmarks() | remote_bookmarks() | tags() | (working_copies() ~ @)) ~ parents(children({commit}) ~ @), 1)"
        );
        let returned = jj_preserving_commits(&["squash", "--from", &source, "--into", "@", "--use-destination-message"]).is_ok();
        let place = if returned { "back in the working copy; rerun".to_owned() } else { format!("in commit {commit}") };
        progress.hint = format!("{} The edits are {place}.", progress.hint);
    }
    fail(failure.code, format!("main-commit: FAILED with exit {}.{}", failure.code, progress.hint))
}

/// Hold the repository: two runs in one workspace interleave their jj steps and lose a commit. The lock ends with the process.
fn lock_repository(path: &str) -> Outcome<File> {
    let lock = OpenOptions::new().append(true).create(true).open(path)?;
    let seconds = std::env::var("MAIN_COMMIT_LOCK_SECONDS").ok().and_then(|text| text.parse().ok()).unwrap_or(LOCK_SECONDS);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while fcntl_lock(&lock, FlockOperation::NonBlockingLockExclusive).is_err() {
        if Instant::now() >= deadline {
            return Err(Failure { code: 2, message: None });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(lock)
}

/// A named file with the jj fileset that matches exactly it.
struct Named<'a> {
    path: &'a str,
    fileset: String,
}

fn with_filesets<'a>(words: &[&'a str], files: &'a [Named<'a>]) -> Vec<&'a str> {
    words.iter().copied().chain(["--"]).chain(files.iter().map(|file| file.fileset.as_str())).collect()
}

/// Bring back the named files' edits from a divergent copy of this checkout's commit. When a jj command in another
/// workspace rewrites the commit, the next command here moves the edits on disk to such a copy and restores the files.
fn recover_edits(files: &[Named], progress: &mut Progress) -> Outcome {
    let change = read(&["jj", "log", "-r", "@", "--no-graph", "-T", "change_id"])?;
    let copies = read(&["jj", "log", "-r", &format!("change_id({change}) ~ @"), "--no-graph", "-T", r#"commit_id ++ "\n""#])?;
    let mut recovery: Option<&str> = None;
    for copy in copies.lines().filter(|line| !line.is_empty()) {
        if read(&with_filesets(&["jj", "diff", "--name-only", "-r", copy], files))?.is_empty() {
            continue;
        }
        if let Some(first) = recovery {
            return Err(fail(1, format!("main-commit: both {first} and {copy} contain edits to the requested paths. Choose which edits to recover.")));
        }
        recovery = Some(copy);
    }
    let Some(copy) = recovery else { return Ok(()) };
    eprintln!("main-commit: recovering edits from {copy}, a divergent copy of this checkout's commit");
    let source = format!("exactly({copy} & ({UNOWNED_HEADS}), 1)");
    quiet(&with_filesets(&["jj", "squash", "--from", &source, "--into", "@", "--use-destination-message"], files)).map_err(|_| {
        progress.hint = format!(" Could not recover edits from {copy}. Inspect that commit before retrying.");
        Failure { code: 1, message: None }
    })
}

/// Return the named files that have a change. Refuse a file that is empty on disk, an unknown path, or a run without a change.
///
/// Sessions share a checkout, so another session's commit may already hold the edit or deletion of a file: skip that file.
/// A path that no commit below ever held is a misspelled one.
fn changed_files(files: Vec<Named>) -> Outcome<Vec<Named>> {
    let mut changed = Vec::new();
    for file in files {
        let empty = Path::new(file.path).symlink_metadata().is_ok_and(|data| data.is_file() && data.len() == 0);
        if empty {
            return Err(fail(1, format!("main-commit: {} is empty; delete it or restore it; nothing pushed", file.path)));
        }
        if !read(&["jj", "diff", "--name-only", "-r", "@", "--", &file.fileset])?.is_empty() {
            changed.push(file);
            continue;
        }
        let holders = format!("latest(::@ & files({}))", file.fileset);
        if read(&["jj", "--ignore-working-copy", "log", "--no-graph", "-r", &holders, "-T", "commit_id"])?.is_empty() {
            return Err(fail(1, format!("main-commit: {} has no change, and no commit holds it; nothing pushed", file.path)));
        }
        eprintln!("main-commit: {} has no change; skipped", file.path);
    }
    if changed.is_empty() {
        return Err(fail(1, "main-commit: no named file has a change; nothing pushed"));
    }
    Ok(changed)
}

/// Commit the files and return the commit's id, read at the commit's own operation: other workspaces run jj at any time,
/// so that operation need not be the newest one.
fn commit_files(message: &str, files: &[Named], progress: &mut Progress) -> Outcome<String> {
    let token = token("main-commit");
    let setting = format!("main-commit.token='{token}'");
    quiet(&with_filesets(&["jj", "commit", "-m", message, "--config", &setting], files))?;
    let lookup = format!(r#"if({}, id ++ "\n")"#, carries(&token));
    // The next run, in any session, rebases this checkout onto main and takes the committed edits off the disk.
    progress.hint = format!(
        " Nothing was pushed. The edits are in a local commit; show it with: jj --at-op $(jj --ignore-working-copy op log --no-graph -T '{lookup}' | head -n 1) show @-"
    );
    let mut operations = read(&["jj", "--ignore-working-copy", "op", "log", "--no-graph", "-n", "1000", "-T", &lookup])?;
    if operations.is_empty() {
        // Search older operations if a delay pushed the commit out of the recent log.
        operations = read(&["jj", "--ignore-working-copy", "op", "log", "--no-graph", "-T", &lookup])?;
    }
    let Some(operation) = operations.lines().next() else {
        return Err(fail(1, "main-commit: found no operation for the commit. Inspect the operation log before retrying."));
    };
    let commit = read(&["jj", "--at-op", operation, "log", "-r", "exactly(@-, 1)", "--no-graph", "-T", "commit_id"])?;
    progress.hint.clear();
    Ok(commit)
}

/// Refuse a commit that jj changed between the checks on disk and the commit: a moved parent, a conflict or an emptied file.
fn check_commit(target: &str, base: &str, trunk: &str, files: &[Named]) -> Outcome {
    let parent = read(&["jj", "--ignore-working-copy", "log", "-r", &format!("exactly(parents({target}), 1)"), "--no-graph", "-T", "commit_id"])?;
    if parent != base {
        return Err(fail(1, format!("main-commit: {target} is not a direct child of fetched {trunk} {base}. Nothing pushed.")));
    }
    if !read(&["jj", "--ignore-working-copy", "log", "-r", &format!("{target} & conflicts()"), "--no-graph", "-T", "commit_id"])?.is_empty() {
        return Err(fail(1, format!("main-commit: commit {target} has conflicts. Resolve them, then rerun. Nothing pushed.")));
    }
    // A workspace on main reads `landed` once a merged PR head is its newest commit; the label keeps `branches --prune` off it.
    quiet(&["jj", "describe", "-m", "KEEP: main-commit workspace"])?;
    for file in files {
        let kind_template = "if(target.normal_value(), target.file_type())";
        let kind = read(&["jj", "--ignore-working-copy", "diff", "-r", target, "-T", kind_template, "--", &file.fileset])?;
        if kind != "file" {
            continue;
        }
        let contents = read_bytes(&["jj", "--ignore-working-copy", "file", "show", "-r", target, "-T", r#""""#, "--", &file.fileset])?;
        if contents.is_empty() {
            return Err(fail(1, format!("main-commit: {} is empty in local commit {target}. Nothing pushed.", file.path)));
        }
    }
    Ok(())
}

/// Push `target` as `trunk`. Git's refs move first and jj imports them, so jj's `main` never leads Git's: a push by jj left
/// Git's `github/main` behind for seconds, and a jj command in another workspace then moved main back to it.
fn push(target: &str, trunk: &str, progress: &mut Progress) -> Outcome {
    let git_directory = format!("--git-dir={}", read(&["jj", "--ignore-working-copy", "git", "root"])?);
    let git = |words: &[&str]| quiet(&[&["git", git_directory.as_str()], words].concat());
    let revision = |name: &str| read(&["git", &git_directory, "rev-parse", name]);
    let (local, published) = (format!("refs/heads/{trunk}"), format!("refs/remotes/github/{trunk}"));
    progress.unpushed = None;
    progress.hint = format!(" Could not verify whether {trunk} was pushed. Fetch github and check commit {target} before retrying.");
    if let Err(push_failure) = git(&["push", "--quiet", "github", &format!("{target}:refs/heads/{trunk}")]) {
        // A connection can break after the remote took the push.
        git(&["fetch", "--quiet", "github", &format!("+refs/heads/{trunk}:{published}")])?;
        if let Err(failure) = git(&["merge-base", "--is-ancestor", target, &published]) {
            if failure.code == 1 {
                progress.unpushed = Some(target.to_owned());
                progress.hint = format!(" The push of {trunk} failed.");
                return Err(Failure { code: failure.code, ..push_failure });
            }
            return Err(failure);
        }
    }
    progress.hint = format!(" {trunk} is pushed.");
    let landed = revision(&published)?;
    let local_main = revision(&local)?;
    if git(&["merge-base", "--is-ancestor", &local_main, &landed]).is_err() {
        progress.hint = format!(" {trunk} is pushed. Local {trunk} holds a commit that GitHub lacks.");
        return Err(Failure { code: 1, message: None });
    }
    // Git refuses the update if another workspace moved local main after the check.
    if git(&["update-ref", &local, &landed, &local_main]).is_err() {
        progress.hint = format!(" {trunk} is pushed. Another command moved local {trunk} during the run.");
        return Err(Failure { code: 1, message: None });
    }
    jj_preserving_commits(&["--ignore-working-copy", "git", "import"])
}

/// Give each leftover divergent copy of the landed commit its own change id. Such a copy holds edits to files that this run
/// did not name. With a shared id, main holds a divergent change, and a tool that reads change ids refuses it.
fn separate_copies(target: &str) -> Outcome {
    let change = read(&["jj", "--ignore-working-copy", "log", "-r", target, "--no-graph", "-T", "change_id"])?;
    let unowned = format!("(change_id({change}) ~ {target}) & ({UNOWNED_HEADS}) & mutable()");
    let copies = read(&["jj", "--ignore-working-copy", "log", "-r", &unowned, "--no-graph", "-T", r#"commit_id ++ "\n""#])?;
    for copy in copies.lines().filter(|line| !line.is_empty()) {
        let revision = format!("exactly({copy} & ({unowned}), 1)");
        quiet(&["jj", "--ignore-working-copy", "metaedit", "--update-change-id", &revision])?;
        eprintln!("main-commit: {copy} keeps other files' edits under a new change id");
    }
    Ok(())
}

fn commit(message: &str, paths: &[String], progress: &mut Progress) -> Outcome {
    let trunk = trunk(Path::new("."))?;
    fetch_preserving_commits(&["--remote", "github", "--branch", &trunk])?;
    let base = read(&["jj", "--ignore-working-copy", "log", "-r", &format!("exactly({trunk}@github, 1)"), "--no-graph", "-T", "commit_id"])?;
    let files: Vec<Named> = paths
        .iter()
        .map(|path| Named { path, fileset: format!(r#"file:"{}""#, path.replace('\\', r"\\").replace('"', r#"\""#)) })
        .collect();
    recover_edits(&files, progress)?;
    quiet(&["jj", "rebase", "-r", "@", "-d", &base])?;
    // Another session may have edited the same lines on main; jj then commits conflict markers without complaint.
    if !read(&["jj", "log", "-r", "@", "--no-graph", "-T", r#"if(conflict, "conflict")"#])?.is_empty() {
        let conflicted = read(&["jj", "resolve", "--list"])?.replace('\n', " ");
        return Err(fail(1, format!("main-commit: rebasing onto {trunk} left a conflict in {conflicted}; resolve it, then rerun; nothing pushed")));
    }
    let files = changed_files(files)?;
    let target = commit_files(message, &files, progress)?;
    progress.unpushed = Some(target.clone());
    check_commit(&target, &base, &trunk, &files)?;
    push(&target, &trunk, progress)?;
    progress.hint = format!(" Commit {target} reached {trunk}. Could not finish separating leftover copies. Inspect them with `jj log -r 'divergent()'`.");
    separate_copies(&target)
}
