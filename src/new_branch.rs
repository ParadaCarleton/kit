//! Create a branch workspace `.worktrees/NAME` and log it, or an experiment's workspace inside another one.
//!
//! The workspace's files are reflinks (copy-on-write) of another checkout's files, so a new workspace costs almost no disk.
//! jj adds it with no files, the tracked files whose content matches the revision are copied, and `jj sparse reset` checks
//! out the rest. A file that differs from the revision is never copied, so an interrupted run leaves no stale edit.
//! Copy selected ignored files from the main checkout. Read the patterns from its `.worktreeinclude`.
use crate::checkout::{jj, main_checkout, stamp, trunk};
use crate::process::{Failure, Outcome, fail, hushed_in, read_in, shell_code};
use clap::Args;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const HELP: &str = "\
The branch gets a row in the main checkout's branches.tsv: name, date, owner, base commit, purpose.
`branches` prints every row with its status.

List extra files to copy in the main checkout's `.worktreeinclude`. Use .gitignore pattern syntax.
Both checkouts must ignore these extra files.

--inside makes .worktrees/NAME in the folder of the workspace WORK. It takes no owner and no purpose, because
WORK's row covers it. --rev is then read in WORK's folder, so `@` is WORK's working copy.

The last output line is the workspace's path. Join the next command with `&&`, so a failure here stops it too:
  workspace=$(new_branch NAME --inside WORK --rev REV) && cd \"$workspace\" && COMMAND";

/// Few enough paths that an argument list stays far under the kernel's limit.
const BATCH: usize = 1000;

#[derive(Args)]
pub struct Arguments {
    /// Letters, digits, `.`, `_` and `-`: it names a folder, a jj workspace and a row
    #[arg(value_parser = workspace_name)]
    name: String,
    /// Make an experiment's workspace inside this one
    #[arg(long, value_name = "WORK", requires = "rev", conflicts_with_all = ["owner", "purpose"])]
    inside: Option<String>,
    /// Who works on the branch
    #[arg(long, value_parser = one_field, required_unless_present = "inside")]
    owner: Option<String>,
    /// One line on what the branch is for
    #[arg(long, value_parser = one_field, required_unless_present = "inside")]
    purpose: Option<String>,
    /// The commit to start from; without it, a branch starts from the branch that PRs land on
    #[arg(long)]
    rev: Option<String>,
    /// Copy matching files from this checkout; without it, from the workspace that will hold the new one
    #[arg(long, value_name = "DIR")]
    from: Option<PathBuf>,
}

fn workspace_name(text: &str) -> Result<String, String> {
    let plain = text.starts_with(|first: char| first.is_ascii_alphanumeric()) && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte));
    if plain { Ok(text.to_owned()) } else { Err("NAME takes letters, digits, `.`, `_` and `-`".to_owned()) }
}

/// A field of a tab-separated row.
fn one_field(text: &str) -> Result<String, String> {
    if text.contains(['\t', '\n', '\r']) { Err("give one line without tabs".to_owned()) } else { Ok(text.to_owned()) }
}

fn refuse(message: impl fmt::Display) -> Failure {
    fail(1, format!("new_branch: {message}"))
}

/// A regular file of a commit.
struct Tracked<'a> {
    path: &'a Path,
    blob: &'a [u8],
    executable: bool,
}

/// The regular files in `git ls-tree -r -z` output, "mode type blob<TAB>path" each. `--format` would quote odd names.
fn regular_files(listing: &[u8]) -> Option<Vec<Tracked<'_>>> {
    let entries = listing.split(|byte| *byte == 0).filter(|entry| entry.starts_with(b"100"));
    entries.map(|entry| {
        let tab = entry.iter().position(|byte| *byte == b'\t')?;
        let blob = entry[..tab].rsplit(|byte| *byte == b' ').next()?;
        Some(Tracked { path: Path::new(OsStr::from_bytes(&entry[tab + 1..])), blob, executable: entry.starts_with(b"100755") })
    }).collect()
}

/// The files whose regular file in `source` has the same git blob id and executable bit.
fn matching<'a>(files: Vec<Tracked<'a>>, source: &Path) -> Outcome<Vec<&'a Path>> {
    let present: Vec<Tracked> = files.into_iter().filter(|file| {
        fs::symlink_metadata(source.join(file.path)).is_ok_and(|found| found.is_file() && (found.permissions().mode() & 0o100 != 0) == file.executable)
    }).collect();
    let mut same = Vec::new();
    for batch in present.chunks(BATCH) {
        let done = Command::new("git").args(["hash-object", "--no-filters", "--"]).args(batch.iter().map(|file| file.path)).current_dir(source).output()?;
        let digests: Vec<&[u8]> = done.stdout.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()).collect();
        if !done.status.success() || digests.len() != batch.len() {
            return Err(refuse(format_args!("git hash-object in {}: {}", source.display(), String::from_utf8_lossy(&done.stderr).trim())));
        }
        same.extend(batch.iter().zip(digests).filter(|(file, digest)| file.blob == *digest).map(|(file, _)| file.path));
    }
    Ok(same)
}

/// List the main checkout's ignored files that `.worktreeinclude` selects.
fn included(root: &Path, store: &str) -> Outcome<Vec<PathBuf>> {
    let patterns = root.join(".worktreeinclude");
    let inspect_error = |error: io::Error| refuse(format_args!("cannot inspect {}: {error}", patterns.display()));
    match patterns.symlink_metadata() {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(inspect_error(error)),
    }
    if !patterns.metadata().map_err(inspect_error)?.is_file() {
        return Err(refuse(format_args!("{} is not a file", patterns.display())));
    }
    // Every branch's checkout lies in .worktrees, and a search of them all takes seconds.
    let exclude = format!("--exclude-from={}", patterns.display());
    let listed = read_in(root, &[
        "git", store, "--work-tree=.", "ls-files", "--others", "--ignored", &exclude, "-z", "--", ".",
        ":(top,exclude).worktrees", ":(top,exclude).jj", ":(top,exclude).git",
    ])?;
    let mut extras = ignored(root, store, &listed)?;
    if !extras.is_empty() {
        // An internal Git store has no index of the main checkout's tracked files.
        let listing = read_in(root, &["jj", "--ignore-working-copy", "file", "list", "-r", "@", "-T", r#"path ++ "\0""#])?;
        let tracked: HashSet<&Path> = listing.split(|byte| *byte == 0).filter(|name| !name.is_empty()).map(|name| Path::new(OsStr::from_bytes(name))).collect();
        extras.retain(|path| !tracked.contains(path.as_path()));
    }
    Ok(extras)
}

/// Select the paths that Git ignores in this checkout.
fn ignored(checkout: &Path, store: &str, paths: &[u8]) -> Outcome<Vec<PathBuf>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    // The list goes through a file: a pipe that both sides fill would block.
    let mut names: File = tempfile::tempfile()?;
    {
        let mut input = BufWriter::new(&mut names);
        for path in paths.split_inclusive(|byte| *byte == 0) {
            // Keep a leading colon in a filename from becoming Git pathspec syntax.
            input.write_all(b"./")?;
            input.write_all(path)?;
        }
        input.flush()?;
    }
    names.rewind()?;
    let done = Command::new("git").args([store, "--work-tree=.", "check-ignore", "--no-index", "-z", "--stdin"]).current_dir(checkout).stdin(names).stderr(Stdio::inherit()).output()?;
    let code = shell_code(done.status);
    if code > 1 { // 1 says that no file is ignored
        return Err(refuse(format_args!("`git check-ignore` exited {code}")));
    }
    let ignored = done.stdout.split(|byte| *byte == 0)
        .filter(|name| !name.is_empty() && !name.ends_with(b"/"))
        .map(|name| Path::new(OsStr::from_bytes(name.strip_prefix(b"./").unwrap_or(name))));
    Ok(ignored.map(Path::to_owned).collect())
}

/// Allow an extra file at a vacant path reached through real directories.
fn vacant(workspace: &Path, relative: &Path) -> Outcome<bool> {
    let mut path = workspace.to_path_buf();
    let mut parts = relative.iter().peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        match path.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() && parts.peek().is_some() => {}
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(refuse(format_args!("cannot inspect {}: {error}", path.display()))),
        }
    }
    Ok(false)
}

/// Copy `files` from `source` into `workspace`, as reflinks where the filesystem has them. Return the problem that stopped it.
fn copy(files: &[impl AsRef<OsStr>], source: &Path, workspace: &Path) -> Result<(), String> {
    for batch in files.chunks(BATCH) {
        let copied = Command::new("cp").args(["--no-dereference", "--preserve=all", "--reflink=auto", "--parents", "-t"])
            .arg(workspace).arg("--").args(batch).current_dir(source).status();
        let problem = match copied {
            Ok(status) if status.success() => continue,
            Ok(status) => status.to_string(),
            Err(error) => error.to_string(),
        };
        return Err(problem);
    }
    Ok(())
}

pub fn main(arguments: &Arguments) -> Outcome {
    let Arguments { name, inside, owner, purpose, rev, from } = arguments;
    let root = main_checkout(&std::env::current_dir()?)?;
    let listing = jj(&root, &["workspace", "list", "-T", r#"name ++ "\n""#])?;
    let exists = |name: &str| listing.lines().any(|line| line == name);
    if let Some(work) = inside.as_ref().filter(|work| !exists(work)) {
        return Err(refuse(format_args!("no workspace {work}: --inside takes a name of `jj workspace list`")));
    }
    if exists(name) {
        return Err(refuse(format_args!("a workspace {name} exists: pick a new name")));
    }
    let parent = match inside {
        None => root.clone(),
        Some(work) => PathBuf::from(jj(&root, &["workspace", "root", "--name", work])?),
    };
    if inside.is_some() && parent == root {
        return Err(refuse("--inside names the main checkout: a branch there needs a row, so pass --owner and --purpose"));
    }
    if Path::new(&jj(&parent, &["root"])?) != parent {
        return Err(refuse(format_args!("{} lost its .jj folder, so --rev would name commits of another workspace", parent.display())));
    }
    let workspace = parent.join(".worktrees").join(name);
    if fs::symlink_metadata(&workspace).is_ok() {
        return Err(refuse(format_args!("{} exists", workspace.display())));
    }
    // a reused name would inherit its predecessor's `merge NAME:` commits, which `branches --prune` reads as landed
    let log = root.join("branches.tsv"); // the first branch of a fresh checkout creates it
    if log.exists() && fs::read_to_string(&log)?.lines().any(|line| line.split('\t').next() == Some(name)) {
        return Err(refuse(format_args!("branches.tsv already logs a branch {name}: pick a new name")));
    }
    // a revset of several commits would make the workspace a merge of them. This call takes a snapshot, so `@` holds the latest edits.
    let revision = match rev {
        Some(revision) => revision.clone(),
        None => trunk(&root)?,
    };
    let found = read_in(&parent, &["jj", "log", "--no-graph", "-r", &revision, "-T", r#"commit_id ++ "\n""#])?;
    let found = String::from_utf8_lossy(&found);
    let commits: Vec<&str> = found.split_whitespace().collect();
    let [base] = commits[..] else {
        return Err(refuse(format_args!("--rev {revision} names {} commits; name exactly one", commits.len())));
    };
    let source = from.as_ref().unwrap_or(&parent);
    if !source.is_dir() {
        return Err(refuse(format_args!("--from {} is not a directory", source.display())));
    }
    let source = source.canonicalize()?;
    let store = format!("--git-dir={}", jj(&root, &["git", "root"])?); // the main checkout may have no `.git`
    let tree = read_in(&root, &["git", &store, "ls-tree", "-r", "-z", base])?;
    let tracked = regular_files(&tree).ok_or_else(|| refuse("git ls-tree printed an unexpected line"))?;
    let extra = included(&root, &store)?;
    let files = matching(tracked, &source)?;
    let path = workspace.to_str().ok_or_else(|| refuse(format_args!("{} is not UTF-8", workspace.display())))?;
    fs::create_dir_all(parent.join(".worktrees"))?; // `jj workspace add` makes no parent folder
    read_in(&root, &["jj", "--quiet", "workspace", "add", "--sparse-patterns", "empty", "--name", name, "-r", base, path])?;
    if let Err(problem) = copy(&files, &source, &workspace) {
        eprintln!("new_branch: the copy failed ({problem}); checking out files through jj");
    }
    hushed_in(&workspace, &["jj", "--quiet", "sparse", "reset"])?; // it warns that it skipped each copied file
    let changes = || read_in(&workspace, &["jj", "diff", "--summary"]);
    if !changes()?.is_empty() {
        read_in(&workspace, &["jj", "--quiet", "restore"])?; // a source file edited between its hash and its copy arrives stale
    }
    let check_clean = || -> Outcome {
        let leftover = changes()?;
        if !leftover.is_empty() {
            return Err(refuse(format_args!("{path} starts with edits it should not have:\n{}", String::from_utf8_lossy(&leftover).trim())));
        }
        Ok(())
    };
    check_clean()?;
    let mut vacant_paths = Vec::new();
    for relative in &extra {
        if vacant(&workspace, relative)? {
            vacant_paths.extend_from_slice(relative.as_os_str().as_bytes());
            vacant_paths.push(0);
        }
    }
    let workspace_extras = ignored(&workspace, &store, &vacant_paths)?;
    if !workspace_extras.is_empty() {
        copy(&workspace_extras, &root, &workspace)
            .map_err(|problem| refuse(format_args!("could not finish copying files listed by .worktreeinclude into {path}: {problem}")))?;
        check_clean()?;
    }
    fs::create_dir_all(workspace.join(".scratch"))?; // untracked, so a fresh workspace lacks it and a redirect into it fails
    if let (Some(owner), Some(purpose)) = (owner, purpose) {
        // after `workspace add`, so `branches` reads the row as this workspace's
        let row = format!("{name}\t{}\t{owner}\t{}\t{purpose}\n", stamp(), &base[..12]);
        OpenOptions::new().append(true).create(true).open(&log)?.write_all(row.as_bytes())?;
    }
    println!("{path}");
    Ok(())
}
