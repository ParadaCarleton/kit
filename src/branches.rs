//! Print every jj workspace and every branch that `new_branch` logged (`branches.tsv` of the main checkout) with its status.
//!
//! A workspace the log lacks gets a row with its fork point from `main` as its base; `--prune` logs that row, so a later
//! fast-forward landing moves the workspace past its base. A row written before `jj workspace add` made its workspace
//! belongs to an older branch of that name: the log lacks the workspace.
//!
//! `--prune` forgets each `landed` or `closed` workspace (never an `empty` one, which a new agent may be using) and deletes
//! its directory, once a snapshot shows no uncommitted edit and every file jj does not track is disposable.
use crate::process::{Failure, Outcome, fail, read_in};
use jiff::{ToSpan, civil, tz::TimeZone};
use rayon::prelude::*;
use regex::Regex;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

pub const HELP: &str = "\
Status, from the workspace's latest non-empty commit:
  landed      main holds a `merge NAME:` commit, or a copy of each own commit (the same change id or
              description, and the same diff), or GitHub merged a PR with that commit at its head into main
  closed      that PR closed unmerged
  REJECTED, MEASUREMENT, ABANDONED, KEEP
              the label that starts the newest labelled commit's description; labels never prune
  active      unlabelled and unlanded
  empty       no commit of its own
  removed     no workspace
  superseded  a later row reuses the name

A pruned workspace may hold caches, links and byte copies of the main checkout's files. A kept one prints its reason.";

/// Tool cache folders, at any depth.
const CACHES: [&str; 5] = [".venv", ".pytest_cache", ".ruff_cache", ".hypothesis", "__pycache__"];
/// Path prefixes of files that tools write and nobody reads again.
const DISPOSABLE: [&str; 5] = [".jj/", ".git/", ".scratch/gq-agent-notices/", ".claude/summaries/", ".codex/.hooks.json.backup-"];
static LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(REJECTED|MEASUREMENT|ABANDONED|KEEP)\b").expect("a literal pattern"));

/// Each thread waits on its own jj process.
const THREADS: usize = 8;
const PULL_REQUEST_FIELDS: &str = "headRefOid,baseRefName,number,state";

fn refuse(message: impl fmt::Display) -> Failure {
    fail(1, format!("branches: {message}"))
}

/// Run jj in `directory` without a snapshot of its working copy: one per call costs about 40 ms.
fn jj(directory: &Path, words: &[&str]) -> Outcome<String> {
    Ok(String::from_utf8_lossy(&read_in(directory, &[&["jj", "--ignore-working-copy"], words].concat())?).trim().to_owned())
}

/// The main checkout of the repository around `start`: the directory whose `.jj/repo` is a directory.
fn main_checkout(start: &Path) -> Outcome<PathBuf> {
    let here = PathBuf::from(jj(start, &["root"])?);
    let store = here.join(".jj");
    let pointer = store.join("repo");
    if pointer.is_dir() {
        return Ok(here);
    }
    let repo = store.join(fs::read_to_string(&pointer)?.trim()).canonicalize()?;
    repo.ancestors().nth(2).map(Path::to_owned).ok_or_else(|| refuse(format_args!("{} names no checkout", pointer.display())))
}

/// One line of `branches.tsv`.
#[derive(Clone)]
struct Row {
    name: String,
    created: String,
    owner: String,
    base: String,
    purpose: String,
}

impl Row {
    fn parse(line: &str) -> Outcome<Row> {
        let fields: Vec<&str> = line.split('\t').collect();
        let [name, created, owner, base, purpose] = fields[..] else {
            return Err(refuse(format_args!("branches.tsv: {} fields in place of 5: {line}", fields.len())));
        };
        Ok(Row { name: name.into(), created: created.into(), owner: owner.into(), base: base.into(), purpose: purpose.into() })
    }

    /// Whether this row was written after `workspace` was made. A date-only stamp (older rows) counts as the end of its day.
    fn describes(&self, workspace: &Path) -> Outcome<bool> {
        let written = if self.created.contains('T') {
            self.created.parse::<civil::DateTime>()
        } else {
            self.created.parse::<civil::Date>().and_then(|day| day.checked_add(1.day())).map(|day| day.at(0, 0, 0, 0))
        };
        let written = written.map_err(|error| refuse(format_args!("branches.tsv: the date of {}: {error}", self.name)))?;
        Ok(written >= made(&self.name, workspace)?)
    }
}

/// When `jj workspace add` made `workspace`, to the second: the modification time of the `.jj/repo` pointer it writes once.
fn made(name: &str, workspace: &Path) -> Outcome<civil::DateTime> {
    use std::os::unix::fs::MetadataExt;
    let pointer = workspace.join(".jj/repo");
    let Some(written) = fs::metadata(&pointer).ok().filter(fs::Metadata::is_file) else {
        return Err(refuse(format_args!("workspace {name} has no {}: run `jj workspace forget {name}`", pointer.display())));
    };
    let moment = jiff::Timestamp::from_second(written.mtime()).map_err(refuse)?;
    Ok(TimeZone::system().to_datetime(moment))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum PullRequestState {
    Open,
    Closed,
    Merged,
}

/// The GitHub PR that decides the status of the branch at its head commit.
#[derive(Clone, PartialEq, Eq, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequest {
    head_ref_oid: String,
    base_ref_name: String,
    number: u64,
    state: PullRequestState,
}

impl PullRequest {
    /// The state in which this PR leaves its branch. A merge into a stacked PR's base has not reached main.
    fn finished(&self) -> Option<State> {
        match self.state {
            PullRequestState::Closed => Some(State::Closed),
            PullRequestState::Merged if self.base_ref_name == "main" => Some(State::Landed),
            _ => None,
        }
    }
}

/// Each head commit's PR: its newest open PR, else its newest. Keyed by commit, so a workspace finds its PR whatever its
/// bookmark is named.
fn by_head(mut listing: Vec<PullRequest>) -> HashMap<String, PullRequest> {
    listing.sort_by_key(|request| (request.state == PullRequestState::Open, request.number));
    listing.into_iter().map(|request| (request.head_ref_oid.clone(), request)).collect()
}

/// The repository's GitHub PRs. Without GitHub (offline, logged out) none, with a line on stderr: statuses then come from
/// history alone, and no workspace prunes on a PR state.
fn pull_requests(root: &Path) -> Outcome<HashMap<String, PullRequest>> {
    let mut command = Command::new("gh");
    command.args(["pr", "list", "--state", "all", "--limit", "5000", "--json", PULL_REQUEST_FIELDS]).current_dir(root);
    let reason = match command.output() {
        Ok(done) if done.status.success() => return serde_json::from_slice(&done.stdout).map(by_head).map_err(|error| refuse(format_args!("gh pr list: {error}"))),
        Ok(done) if done.stderr.is_empty() => format!("gh {}", done.status),
        Ok(done) => String::from_utf8_lossy(&done.stderr).trim().to_owned(),
        Err(error) => format!("gh: {error}"),
    };
    eprintln!("branches: no PR states ({reason}); statuses come from history alone");
    Ok(HashMap::new())
}

/// A commit's place in `History::commits`, newest first.
type Place = usize;
/// One flag for each commit of a history.
type Places = Vec<bool>;

#[derive(Deserialize)]
struct Workspace {
    name: String,
    root: Option<PathBuf>,
    head: String,
}

/// Read workspace names and paths without interpreting tabs or newlines as delimiters.
fn workspaces(root: &Path) -> Outcome<Vec<Workspace>> {
    let template = r#"json({"name" => name, "root" => root, "head" => target.commit_id()}) ++ "\n""#;
    let listing = jj(root, &["workspace", "list", "-T", template])?;
    listing.lines().map(|line| serde_json::from_str(line).map_err(|error| refuse(format_args!("jj workspace list: {error}")))).collect()
}

struct Commit {
    id: String,
    change: String,
    /// First parent first.
    parents: Vec<Place>,
    empty: bool,
    /// Committer time in Unix seconds.
    time: i64,
    description: String,
}

/// What `status` reads.
struct History {
    commits: Vec<Commit>,
    /// Each workspace's working-copy commit.
    heads: HashMap<String, Place>,
    /// `::main`.
    on_main: Places,
    /// `first_ancestors(main)`.
    main_line: Places,
    /// Commits of `::main` by change id: an unlanded commit that shares one is a reworked twin.
    main_by_change: HashMap<String, Vec<Place>>,
    /// Commits of `::main` by full description.
    main_by_description: HashMap<String, Vec<Place>>,
    /// The diff of each commit that `landed_copy` may compare.
    diffs: HashMap<Place, Diff>,
    /// `::base` of each base as `branches.tsv` writes it.
    base_ancestors: HashMap<String, Places>,
    pull_requests: HashMap<String, PullRequest>,
}

/// The lines of a git diff without its blob hashes, which a rebase moves.
type Diff = Vec<Vec<u8>>;

/// The commits reachable from `start` through parents without entering `excluded`.
fn ancestors(commits: &[Commit], start: Place, excluded: &[bool]) -> Places {
    let mut found = vec![false; commits.len()];
    let mut pending = vec![start];
    while let Some(place) = pending.pop() {
        if !excluded[place] && !std::mem::replace(&mut found[place], true) {
            pending.extend(&commits[place].parents);
        }
    }
    found
}

/// `start` and its first-parent ancestors, up to the first commit in `excluded`.
fn first_parent_chain(commits: &[Commit], start: Place, excluded: &[bool]) -> Vec<Place> {
    std::iter::successors(Some(start), |place| commits[*place].parents.first().copied()).take_while(|place| !excluded[*place]).collect()
}

/// The commit of a `branches.tsv` base: `root()` or the start of a commit id.
fn resolve_base(commits: &[Commit], base: &str) -> Outcome<Place> {
    let is_base = |commit: &Commit| if base == "root()" { commit.parents.is_empty() } else { commit.id.starts_with(base) };
    let matches: Vec<Place> = (0..commits.len()).filter(|place| is_base(&commits[*place])).collect();
    match matches[..] {
        [place] => Ok(place),
        _ => Err(refuse(format_args!("base {base:?} matches {} commits", matches.len()))),
    }
}

/// The key under which `main_by_description` holds copies of a commit with this description; None for an empty one.
fn description_key(description: &str) -> Option<String> {
    let text = description.trim();
    (!text.is_empty()).then(|| format!("{text}\n"))
}

const HISTORY: &str = concat!(
    r#"commit_id ++ "\t" ++ change_id ++ "\t" ++ parents.map(|parent| parent.commit_id()).join(" ") ++ "\t" ++ if(empty, "1", "0")"#,
    r#" ++ "\t" ++ committer.timestamp().format("%s") ++ "\t" ++ if(self.contained_in("main"), "1", "0") ++ "\t" ++ description ++ "\0""#
);

/// The commits of a `jj log` with the template `HISTORY`, and the place of `main`.
fn parse_history(log: &str) -> Option<(Vec<Commit>, Place)> {
    let entries: Vec<Vec<&str>> = log.split_terminator('\0').map(|entry| entry.splitn(7, '\t').collect()).collect();
    let places: HashMap<&str, Place> = entries.iter().enumerate().map(|(place, fields)| (fields[0], place)).collect();
    let mut main = None;
    let mut commits = Vec::with_capacity(entries.len());
    for (place, fields) in entries.iter().enumerate() {
        let &[id, change, parents, empty, time, is_main, description] = &fields[..] else { return None };
        if is_main == "1" {
            main = Some(place);
        }
        commits.push(Commit {
            id: id.to_owned(),
            change: change.to_owned(),
            parents: parents.split_whitespace().map(|parent| places.get(parent).copied()).collect::<Option<_>>()?,
            empty: empty == "1",
            time: time.parse().ok()?,
            description: description.to_owned(),
        });
    }
    Some((commits, main?))
}

impl History {
    /// The history of every workspace head, of `main` and of each base in `bases`, from three jj processes. `diffs` covers
    /// the unlanded commits of the workspaces `names` that a commit on `main` may copy.
    fn load(root: &Path, bases: &BTreeSet<&str>, names: &[&str], pull_requests: HashMap<String, PullRequest>) -> Outcome<History> {
        let workspaces = workspaces(root)?;
        // the heads listed here, so one that moves meanwhile stays in the log
        let starts: Vec<&str> = std::iter::once("main").chain(bases.iter().copied()).chain(workspaces.iter().map(|workspace| workspace.head.as_str())).collect();
        let log = jj(root, &["log", "--no-graph", "-r", &format!("::({})", starts.join(" | ")), "-T", HISTORY])?;
        let (commits, main) = parse_history(&log).ok_or_else(|| refuse("jj log printed an unexpected history"))?;
        let nothing = vec![false; commits.len()];
        let on_main = ancestors(&commits, main, &nothing);
        let mut main_line = nothing.clone();
        for place in first_parent_chain(&commits, main, &nothing) {
            main_line[place] = true;
        }
        let heads = workspaces.into_iter().map(|workspace| {
            let place = commits.iter().position(|commit| commit.id == workspace.head)
                .ok_or_else(|| refuse(format_args!("jj log omitted the head of {}", workspace.name)))?;
            Ok((workspace.name, place))
        }).collect::<Outcome<_>>()?;
        let mut history = History {
            heads,
            main_by_change: HashMap::new(),
            main_by_description: HashMap::new(),
            diffs: HashMap::new(),
            base_ancestors: bases.iter().map(|base| Ok(((*base).to_owned(), ancestors(&commits, resolve_base(&commits, base)?, &nothing)))).collect::<Outcome<_>>()?,
            commits,
            on_main,
            main_line,
            pull_requests,
        };
        for (place, commit) in history.commits.iter().enumerate().filter(|(place, _)| history.on_main[*place]) {
            history.main_by_change.entry(commit.change.clone()).or_default().push(place);
            history.main_by_description.entry(commit.description.clone()).or_default().push(place);
        }
        let mut compared = BTreeSet::new();
        for head in names.iter().filter_map(|name| history.heads.get(*name)) {
            for place in marked(&ancestors(&history.commits, *head, &history.on_main)).filter(|place| !history.commits[*place].empty) {
                let copies = history.main_copies(place);
                if !copies.is_empty() {
                    compared.insert(place);
                    compared.extend(copies);
                }
            }
        }
        history.diffs = diffs(root, &history.commits, &compared)?;
        Ok(history)
    }

    /// The commits of `main` with the change id or the non-empty description of the commit at `place`.
    fn main_copies(&self, place: Place) -> Vec<Place> {
        let commit = &self.commits[place];
        let described = description_key(&commit.description).and_then(|key| self.main_by_description.get(&key));
        [self.main_by_change.get(&commit.change), described].into_iter().flatten().flatten().copied().collect()
    }

    /// Whether a commit that `main` gained after `base` copies the one at `place`, with the same text diff. A binary change
    /// never counts as copied, since its diff names no content.
    fn landed_copy(&self, place: Place, before_base: &[bool]) -> bool {
        let copies: Vec<Place> = self.main_copies(place).into_iter().filter(|copy| !before_base[*copy]).collect();
        if copies.is_empty() {
            return false;
        }
        let wanted = &self.diffs[&place];
        let binary = wanted.iter().any(|line| line.starts_with(b"Binary files") || line.starts_with(b"GIT binary patch"));
        !binary && copies.iter().any(|copy| self.diffs[copy] == *wanted)
    }

    /// The state in which GitHub left the PR whose head is the commit at `place`.
    fn finished(&self, place: Place) -> Option<State> {
        self.pull_requests.get(&self.commits[place].id)?.finished()
    }

    fn label(&self, place: Place) -> Option<State> {
        Some(State::Labelled(LABEL.find(&self.commits[place].description)?.as_str().to_owned()))
    }

    /// The status of the workspace `name` created on the commit `base`, a key of `base_ancestors`.
    fn status(&self, name: &str, base: &str) -> Status {
        let Some(&head) = self.heads.get(name) else { return Status { state: State::Removed, commit: String::new() } };
        let at = |state: State, place: Place| Status { state, commit: self.commits[place].id.clone() };
        let before_base = &self.base_ancestors[base];
        let excluded: Places = self.on_main.iter().zip(before_base).map(|(main, before)| main | before).collect();
        let own: Vec<Place> = marked(&ancestors(&self.commits, head, &excluded)).collect(); // base..name@ ~ ::main
        let filled = |place: &Place| !self.commits[*place].empty;
        // The newest labelled commit names the state, so an empty `jj new -m "REJECTED: …"` on top labels the workspace.
        let label = own.iter().find_map(|place| Some((self.label(*place)?, *place)));
        if let Some(unlanded) = own.iter().copied().find(|place| filled(place) && !self.landed_copy(*place, before_base)) {
            // a squash merge copies no commit
            let state = label.map(|(state, _)| state).or_else(|| self.finished(unlanded)).unwrap_or(State::Active);
            return at(state, unlanded);
        }
        if let Some((state, labelled)) = label {
            return at(state, labelled);
        }
        // `base..name@` also holds what main gained after `base`; the workspace's own line is its first-parent chain off main's
        let chain = first_parent_chain(&self.commits, head, before_base);
        let merge = format!("merge {name}:");
        let merged = |place: &&Place| (!self.main_line[**place] && filled(place)) || (self.on_main[**place] && self.commits[**place].description.starts_with(&merge));
        if let Some(newest) = chain.iter().rev().filter(merged).max_by_key(|place| self.commits[**place].time) {
            return at(State::Landed, *newest);
        }
        if let Some(copied) = own.iter().copied().find(filled) {
            return at(State::Landed, copied);
        }
        // `land-pr` fast-forwards main onto the PR's head, so only that PR tells a landed workspace from a fresh one
        chain.iter().copied().find(filled).and_then(|tip| Some(at(self.finished(tip)?, tip))).unwrap_or(Status { state: State::Empty, commit: String::new() })
    }
}

fn marked(places: &[bool]) -> impl Iterator<Item = Place> {
    places.iter().enumerate().filter(|(_, marked)| **marked).map(|(place, _)| place)
}

/// Each commit's git diff with its context and offsets, from one jj process. A copy rebased past nearby edits differs and
/// stays unlanded: a missed prune, never a wrong one.
fn diffs(root: &Path, commits: &[Commit], places: &BTreeSet<Place>) -> Outcome<HashMap<Place, Diff>> {
    if places.is_empty() {
        return Ok(HashMap::new());
    }
    let revisions: Vec<&str> = places.iter().map(|place| commits[*place].id.as_str()).collect();
    let words = ["jj", "--ignore-working-copy", "log", "--no-graph", "--git", "-p", "-r", &revisions.join(" | "), "-T", r#""\0" ++ commit_id ++ "\n""#];
    let shown = read_in(root, &words)?;
    let found: HashMap<&[u8], Diff> = shown.split(|byte| *byte == 0).skip(1).map(|entry| {
        let mut lines = entry.split(|byte| *byte == b'\n');
        let commit = lines.next().unwrap_or_default();
        (commit, lines.filter(|line| !line.starts_with(b"index ")).map(<[u8]>::to_vec).collect())
    }).collect();
    places.iter().map(|place| {
        let diff = found.get(commits[*place].id.as_bytes()).ok_or_else(|| refuse(format_args!("jj printed no diff of {}", commits[*place].id)))?;
        Ok((*place, diff.clone()))
    }).collect()
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum State {
    Landed,
    Closed,
    Labelled(String),
    Active,
    Empty,
    Removed,
    Superseded,
}

impl State {
    fn prunable(&self) -> bool {
        matches!(self, State::Landed | State::Closed)
    }

    /// Work in flight. A label or a landing takes a row off the `--open` list.
    fn open(&self) -> bool {
        matches!(self, State::Active | State::Empty)
    }
}

impl fmt::Display for State {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            State::Landed => "landed",
            State::Closed => "closed",
            State::Labelled(label) => label,
            State::Active => "active",
            State::Empty => "empty",
            State::Removed => "removed",
            State::Superseded => "superseded",
        })
    }
}

/// A workspace's state and the commit that decided it.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Status {
    state: State,
    commit: String,
}

/// What `--prune` did with a workspace.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pruning {
    /// No prune was due.
    Untouched,
    Kept,
    Pruned,
}

impl fmt::Display for Pruning {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Pruning::Untouched => "",
            Pruning::Kept => ", kept",
            Pruning::Pruned => ", pruned",
        })
    }
}

/// Add to `found` each file and link below `folder` of `workspace` that jj does not track, ignored ones included. An
/// unreadable folder is an error, so unread files never count as absent.
fn untracked(workspace: &Path, folder: &Path, tracked: &HashSet<PathBuf>, found: &mut Vec<PathBuf>) -> io::Result<()> {
    let named = |error: io::Error| io::Error::new(error.kind(), format!("branches: {}: {error}", folder.display()));
    for entry in fs::read_dir(folder).map_err(named)? {
        let entry = entry.map_err(named)?;
        let path = entry.path();
        let relative = path.strip_prefix(workspace).expect("the walk stays in the workspace");
        if entry.file_type()?.is_dir() {
            if entry.file_name() != ".venv" && relative != Path::new(".jj") && relative != Path::new(".git") {
                untracked(workspace, &path, tracked, found)?;
            }
        } else if !tracked.contains(relative) {
            found.push(relative.to_owned());
        }
    }
    Ok(())
}

fn same_bytes(left: &Path, right: &Path) -> io::Result<bool> {
    let (mut left, mut right) = (BufReader::new(File::open(left)?), BufReader::new(File::open(right)?));
    loop {
        let (one, other) = (left.fill_buf()?, right.fill_buf()?);
        let shared = one.len().min(other.len());
        if shared == 0 {
            return Ok(one.len() == other.len());
        }
        if one[..shared] != other[..shared] {
            return Ok(false);
        }
        left.consume(shared);
        right.consume(shared);
    }
}

/// Whether the untracked `path` in `workspace` (`ROOT/.worktrees/NAME`) holds nothing worth keeping: a cache, a link (its
/// removal leaves the target) or a byte copy of the main checkout's file at the same path.
fn disposable(path: &Path, workspace: &Path, root: &Path) -> io::Result<bool> {
    let cached = path.parent().is_some_and(|folder| folder.iter().any(|part| CACHES.iter().any(|cache| part == *cache)));
    let (copy, original) = (workspace.join(path), root.join(path));
    let name = format!("{}/", path.display()); // `.git` can be a file
    if cached || DISPOSABLE.iter().any(|prefix| name.starts_with(prefix)) || copy.is_symlink() {
        return Ok(true);
    }
    Ok(original.is_file() && copy.is_file() && original.canonicalize()? == original && same_bytes(&copy, &original)?)
}

/// Check the classified commit and preserve any new edits or untracked files.
fn keep_reason(workspace: &Path, root: &Path, expected: &str) -> Outcome<Option<String>> {
    let working_copy = ["log", "--no-graph", "-r", "@", "-T", "commit_id"];
    let before = jj(workspace, &working_copy)?;
    if before != expected {
        return Ok(Some("the working-copy commit changed after classification".to_owned()));
    }
    read_in(workspace, &["jj", "status"])?; // takes the workspace's files into its working-copy commit
    if String::from_utf8_lossy(&read_in(workspace, &[&["jj"], &working_copy[..]].concat())?).trim() != before {
        return Ok(Some("an uncommitted edit".to_owned())); // even one that moved `main` along with it
    }
    // the status already found every commit landed, @ included
    let listing = read_in(workspace, &["jj", "--ignore-working-copy", "file", "list", "-r", expected, "-T", r#"path ++ "\0""#])?;
    let tracked = String::from_utf8_lossy(&listing).split_terminator('\0').map(PathBuf::from).collect();
    let mut found = Vec::new();
    untracked(workspace, workspace, &tracked, &mut found)?;
    let mut kept = Vec::new();
    for path in found {
        if !disposable(&path, workspace, root)? {
            kept.push(path);
        }
    }
    kept.sort();
    if jj(workspace, &working_copy)? != expected {
        return Ok(Some("the working-copy commit changed during the file check".to_owned()));
    }
    let more = if kept.len() > 1 { format!(" and {} more", kept.len() - 1) } else { String::new() };
    Ok(kept.first().map(|path| format!("untracked {}{more}", path.display())))
}

/// The threads of one `--prune`.
struct Pruner<'a> {
    root: &'a Path,
    pull_requests: &'a HashMap<String, PullRequest>,
    /// Held from a workspace's last check until jj forgot it.
    forget: Mutex<()>,
    /// A failure in one thread stops the prunes of the others.
    failed: AtomicBool,
}

impl Pruner<'_> {
    /// Preserve a closed branch if GitHub can no longer confirm its closure at this commit.
    fn closed_reason(&self, commit: &str) -> Option<String> {
        let request = &self.pull_requests[commit];
        let number = request.number.to_string();
        let refreshed = read_in(self.root, &["gh", "pr", "view", &number, "--json", PULL_REQUEST_FIELDS])
            .and_then(|bytes| serde_json::from_slice::<PullRequest>(&bytes).map_err(|error| refuse(format_args!("gh pr view {number}: {error}"))));
        match refreshed {
            Ok(current) if current.head_ref_oid == commit && current.state == PullRequestState::Closed => None,
            Ok(_) => Some(format!("PR {number} changed since classification")),
            Err(failure) => Some(format!("could not recheck PR {number}: {failure}")),
        }
    }

    /// Confirm the registered workspace, its directory and its repository store before deleting files.
    fn owns_directory(&self, name: &str, directory: &Path) -> Outcome<bool> {
        if !matches!(Path::new(name).components().next(), Some(Component::Normal(component)) if component == name) {
            return Ok(false);
        }
        let registered = read_in(self.root, &["jj", "--ignore-working-copy", "workspace", "root", "--name", name])?;
        if registered.strip_suffix(b"\n").unwrap_or(&registered) != directory.as_os_str().as_bytes() || directory.canonicalize()? != directory {
            return Ok(false);
        }
        let metadata = directory.join(".jj");
        let pointer = metadata.join("repo");
        if !pointer.is_file() {
            return Ok(false);
        }
        let store = metadata.join(fs::read_to_string(pointer)?.trim()).canonicalize()?;
        Ok(store == self.root.join(".jj/repo").canonicalize()?)
    }

    /// Read the status of a landed or closed row again, since the branch may have gained a commit, then prune its workspace
    /// right after the check or say on stderr what it must keep.
    fn prune(&self, row: &Row) -> Outcome<(Status, Pruning)> {
        let outcome = self.checked_prune(row);
        if outcome.is_err() {
            self.failed.store(true, Ordering::SeqCst);
        }
        outcome
    }

    fn checked_prune(&self, row: &Row) -> Outcome<(Status, Pruning)> {
        let history = History::load(self.root, &BTreeSet::from([row.base.as_str()]), &[&row.name], self.pull_requests.clone())?;
        let status = history.status(&row.name, &row.base);
        let workspace = self.root.join(".worktrees").join(&row.name);
        if !status.state.prunable() || !workspace.is_dir() {
            return Ok((status, Pruning::Untouched));
        }
        if !self.owns_directory(&row.name, &workspace)? {
            eprintln!("kept {}: {} does not match the registered workspace", row.name, workspace.display());
            return Ok((status, Pruning::Kept));
        }
        if !row.describes(&workspace)? {
            eprintln!("kept {}: its ledger row predates the workspace", row.name);
            return Ok((status, Pruning::Kept));
        }
        let expected = &history.commits[history.heads[&row.name]].id;
        let mut reason = keep_reason(&workspace, self.root, expected)?;
        let forgetting = self.forget.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.failed.load(Ordering::SeqCst) {
            return Ok((status, Pruning::Untouched));
        }
        if reason.is_none() && status.state == State::Closed {
            reason = self.closed_reason(&status.commit);
        }
        if reason.is_none() {
            reason = if !self.owns_directory(&row.name, &workspace)? {
                Some("the registered workspace changed directories".to_owned())
            } else if !row.describes(&workspace)? {
                Some("its ledger row predates the workspace".to_owned())
            } else {
                keep_reason(&workspace, self.root, expected)?
            };
        }
        if let Some(reason) = reason {
            eprintln!("kept {}: {reason}", row.name);
            return Ok((status, Pruning::Kept));
        }
        jj(self.root, &["workspace", "forget", &row.name])?;
        drop(forgetting);
        fs::remove_dir_all(&workspace).map_err(|error| refuse(format_args!("{}: {error}", workspace.display())))?;
        eprintln!("pruned {}", row.name); // a later failure still shows what was removed
        Ok((status, Pruning::Pruned))
    }
}

/// A row for each workspace that `rows` lacks.
fn unlogged(root: &Path, rows: &[Row]) -> Outcome<Vec<Row>> {
    let latest: HashMap<&str, &Row> = rows.iter().map(|row| (row.name.as_str(), row)).collect();
    let mut pending = Vec::new();
    for workspace in workspaces(root)?.into_iter().filter(|workspace| workspace.name != "default") {
        if workspace.name.contains(['\t', '\r', '\n']) {
            return Err(refuse(format_args!("workspace name {:?} cannot be recorded in branches.tsv", workspace.name)));
        }
        let recorded = match (latest.get(workspace.name.as_str()), &workspace.root) {
            (Some(row), Some(path)) => row.describes(path)?,
            _ => false,
        };
        if !recorded {
            pending.push(workspace);
        }
    }
    let now = TimeZone::system().to_datetime(jiff::Timestamp::now()).strftime("%Y-%m-%dT%H:%M:%S").to_string();
    pending.into_par_iter().map(|workspace| {
        let base = jj(root, &["log", "--no-graph", "-r", &format!("latest(fork_point({} | main))", workspace.head), "-T", "commit_id"])?;
        Ok(Row { name: workspace.name, created: now.clone(), owner: "unlogged".into(), base, purpose: "(not made by new_branch)".into() })
    }).collect()
}

/// Print the table, and prune when `prune` says so.
fn list(open: bool, prune: bool) -> Outcome {
    let root = main_checkout(&std::env::current_dir()?)?;
    let log = root.join("branches.tsv"); // a checkout without one has only unlogged workspaces
    let mut rows: Vec<Row> = if log.exists() { fs::read_to_string(&log)?.lines().map(Row::parse).collect::<Outcome<_>>()? } else { Vec::new() };
    let adopted = unlogged(&root, &rows)?;
    if prune && !adopted.is_empty() {
        let lines: Vec<String> = adopted.iter().map(|row| [&row.name, &row.created, &row.owner, &row.base, &row.purpose].map(String::as_str).join("\t") + "\n").collect();
        OpenOptions::new().append(true).create(true).open(&log)?.write_all(lines.concat().as_bytes())?;
    }
    rows.extend(adopted);
    // a reused name's live workspace is its newest row
    let newest: HashMap<&str, usize> = rows.iter().enumerate().map(|(number, row)| (row.name.as_str(), number)).collect();
    let live: Vec<usize> = (0..rows.len()).filter(|number| newest[rows[*number].name.as_str()] == *number).collect();
    let pull_requests = pull_requests(&root)?;
    let bases = live.iter().map(|number| rows[*number].base.as_str()).collect();
    let names: Vec<&str> = live.iter().map(|number| rows[*number].name.as_str()).collect();
    let history = History::load(&root, &bases, &names, pull_requests.clone())?;
    let mut statuses: HashMap<usize, (Status, Pruning)> =
        live.par_iter().map(|number| (*number, (history.status(&rows[*number].name, &rows[*number].base), Pruning::Untouched))).collect();
    if prune {
        let candidates: Vec<usize> = live.iter().copied().filter(|number| statuses[number].0.state.prunable()).collect();
        let pruner = Pruner { root: &root, pull_requests: &pull_requests, forget: Mutex::new(()), failed: AtomicBool::new(false) };
        let results: Vec<Outcome<(usize, (Status, Pruning))>> = candidates.par_iter().map(|number| Ok((*number, pruner.prune(&rows[*number])?))).collect();
        statuses.extend(results.into_iter().collect::<Outcome<Vec<_>>>()?);
    }
    let mut table = vec!["| branch | created | owner | base | status | head | purpose |\n|---|---|---|---|---|---|---|\n".to_owned()];
    let superseded = (Status { state: State::Superseded, commit: String::new() }, Pruning::Untouched);
    for (number, row) in rows.iter().enumerate() {
        let (Status { state, commit }, pruning) = statuses.get(&number).unwrap_or(&superseded);
        let head: String = commit.chars().take(8).collect();
        if !open || (state.open() && *pruning == Pruning::Untouched) {
            table.push(format!("| {} | {} | {} | {} | {state}{pruning} | {head} | {} |\n", row.name, row.created, row.owner, row.base, row.purpose));
        }
    }
    match io::stdout().write_all(table.concat().as_bytes()) {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()), // `branches | head`
        written => Ok(written?),
    }
}

pub fn main(open: bool, prune: bool) -> Outcome {
    let pool = rayon::ThreadPoolBuilder::new().num_threads(THREADS).build().map_err(refuse)?;
    pool.install(|| list(open, prune))
}

#[cfg(test)]
#[path = "branches_tests.rs"]
mod tests;
