//! List each jj workspace and branch in the main checkout's `branches.tsv` ledger.
//!
//! Use the fork point from `main` as the base for unlogged workspaces.
//! Record these workspaces during `--prune` so later fast-forward landings can advance past their bases.
//! A ledger row older than the workspace describes a previous use of its name.
//!
//! `--prune` forgets and deletes clean `landed` and `closed` workspaces.
//! Preserve uncommitted edits and untracked files outside the disposable set.
//! The finished workspaces nested in one go with it. One in use keeps it.
use crate::checkout::{jj, main_checkout, stamp, trunk};
use crate::leftovers;
use crate::process::{Failure, Outcome, fail, read_in};
use crate::reminders::{Unsaved, remind};
use jiff::{SignedDuration, Timestamp, ToSpan, civil, tz::TimeZone};
use rayon::prelude::*;
use regex::Regex;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

pub const HELP: &str = "\
Status, from the workspace's latest non-empty commit:
  landed      main holds a `merge NAME:` commit, or a copy of each own commit (the same change id or
              description, and the same diff), or GitHub merged a PR with that commit, or a later rebase of it,
              at its head into main
              (with another landing branch set, `main` means that branch here)
  closed      that PR closed unmerged
  REJECTED, MEASUREMENT, ABANDONED, KEEP
              the label that starts the newest labelled commit's description; labels never prune
  edited      landed or closed, with an uncommitted edit on top
  active      unlabelled and unlanded
  empty       no commit of its own
  removed     no workspace
  superseded  a later row reuses the name

A pruned workspace may hold caches, links and byte copies of the main checkout's files. A kept one prints its reason.
Its nested workspaces go with it when they are finished: clean, without a KEEP label, an open PR, a process inside or a commit
of the last two days. Their commits stay in the repository.
A prune also deletes the folder that a forgotten workspace left, when commits hold all its files.

`--remind SESSION` tells the owner of each landed or closed workspace that holds unsaved work, through `kit tell`. SESSION hears of
those whose owner does not run. A reminder repeats after a day, then each time at double the age.";

/// The owner of a workspace that `new_branch` did not log.
const UNLOGGED: &str = "unlogged";
/// Tool cache folders, at any depth.
const CACHES: [&str; 6] = [".venv", ".pytest_cache", ".ruff_cache", ".hypothesis", "__pycache__", "__marimo__"];
/// Path prefixes of files that tools write and nobody reads again.
const DISPOSABLE: [&str; 5] = [".jj/", ".git/", ".scratch/gq-agent-notices/", ".claude/summaries/", ".codex/.hooks.json.backup-"];
static LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(REJECTED|MEASUREMENT|ABANDONED|KEEP)\b").expect("a literal pattern"));

/// A nested workspace with a newer commit counts as in use.
const NESTED_REST: SignedDuration = SignedDuration::from_hours(48);

/// Each thread waits on its own jj process.
const THREADS: usize = 8;

pub fn refuse(message: impl fmt::Display) -> Failure {
    fail(1, format!("branches: {message}"))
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

    /// Whether this row was written after `workspace` was made; None without its folder. A date-only stamp (older rows) counts
    /// as the end of its day.
    fn describes(&self, workspace: &Path) -> Outcome<Option<bool>> {
        let written = if self.created.contains('T') {
            self.created.parse::<civil::DateTime>()
        } else {
            self.created.parse::<civil::Date>().and_then(|day| day.checked_add(1.day())).map(|day| day.at(0, 0, 0, 0))
        };
        let written = written.map_err(|error| refuse(format_args!("branches.tsv: the date of {}: {error}", self.name)))?;
        Ok(made(workspace)?.map(|made| written >= made))
    }
}

/// The session that made `branch`, by the newest row of `branches.tsv` in the main checkout of `folder`.
pub fn owner(folder: &Path, branch: &str) -> Option<String> {
    let rows = fs::read_to_string(main_checkout(folder).ok()?.join("branches.tsv")).ok()?;
    let row = rows.lines().rev().filter_map(|line| Row::parse(line).ok()).find(|row| row.name == branch && row.owner != UNLOGGED)?;
    Some(row.owner)
}

/// When `jj workspace add` made `workspace`, to the second: the modification time of the `.jj/repo` pointer it writes once.
fn made(workspace: &Path) -> Outcome<Option<civil::DateTime>> {
    use std::os::unix::fs::MetadataExt;
    let Some(written) = fs::metadata(workspace.join(".jj/repo")).ok().filter(fs::Metadata::is_file) else { return Ok(None) };
    let moment = jiff::Timestamp::from_second(written.mtime()).map_err(refuse)?;
    Ok(Some(TimeZone::system().to_datetime(moment)))
}

/// The repository that the `.jj/repo` pointer of the workspace in `directory` names. The pointer is relative: after a move to
/// another depth it names nothing, or the pointer of another workspace.
pub fn store(directory: &Path) -> io::Result<PathBuf> {
    let metadata = directory.join(".jj");
    let store = metadata.join(fs::read_to_string(metadata.join("repo"))?.trim()).canonicalize()?;
    if store.is_dir() { Ok(store) } else { Err(io::ErrorKind::NotADirectory.into()) }
}

/// Collect the workspace folders in the `.worktrees` of `checkout` and, nested, in theirs. A linked `.worktrees` can lead back here.
pub fn worktrees(checkout: &Path, found: &mut Vec<PathBuf>) -> io::Result<()> {
    let folder = checkout.join(".worktrees");
    if folder.is_symlink() || !folder.is_dir() {
        return Ok(());
    }
    let named = |error: io::Error| io::Error::new(error.kind(), format!("{}: {error}", folder.display()));
    for entry in fs::read_dir(&folder).map_err(named)? {
        let entry = entry.map_err(named)?;
        if entry.file_type().map_err(named)?.is_dir() {
            worktrees(&entry.path(), found)?;
            if entry.path().join(".jj/repo").is_file() {
                found.push(entry.path());
            }
        }
    }
    Ok(())
}

/// Report each workspace without a folder at the path that jj records. jj keeps the old path of a folder that someone moves,
/// so a missing folder does not show that the workspace is unused.
fn report_missing_folders(root: &Path, workspaces: &[Workspace]) -> Outcome {
    let is_missing = |(name, path): &(&str, &Path)| path.join(".jj/repo").try_exists().map_or_else(|error| {
        eprintln!("branches: cannot look for workspace {name} in {}: {error}", path.display());
        false
    }, |exists| !exists);
    let missing: Vec<(&str, &Path)> = workspaces.iter().filter_map(|workspace| Some((workspace.name.as_str(), workspace.root.as_deref()?))).filter(is_missing).collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut folders = Vec::new();
    if let Err(error) = worktrees(root, &mut folders) {
        eprintln!("branches: cannot finish looking for moved workspaces: {error}");
    }
    folders.retain(|folder| !workspaces.iter().any(|workspace| workspace.root.as_ref() == Some(folder)));
    folders.sort();
    let main_store = root.join(".jj/repo").canonicalize()?;
    let mut moved: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for folder in folders {
        let Ok(store) = store(&folder) else {
            eprintln!("branches: jj cannot open the workspace in {}, whose `.jj/repo` names no repository: it can be one that has no folder", folder.display());
            continue;
        };
        if store == main_store {
            match current_workspace(root, &folder) {
                Ok(Some(workspace)) => {
                    moved.entry(workspace.name).or_default().push(folder);
                }
                Ok(None) => eprintln!("branches: the workspace in {} has no registered name", folder.display()),
                Err(error) => eprintln!("branches: cannot identify the workspace in {}: {error}", folder.display()),
            }
        }
    }
    for (name, recorded) in missing {
        let recorded = recorded.display();
        match moved.get(name).map(Vec::as_slice) {
            Some([folder]) => eprintln!("branches: workspace {name} is in {}, but jj records {recorded}: move the folder back, or link the old path to it", folder.display()),
            Some(folders) => {
                eprintln!("branches: several folders claim workspace {name}; jj records {recorded}:");
                for folder in folders {
                    eprintln!("  {}", folder.display());
                }
            }
            None => eprintln!("branches: workspace {name} has no folder at {recorded}: if that folder was deleted, forget the workspace"),
        }
    }
    Ok(())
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
    /// The state in which this PR leaves its branch. A merge into a stacked PR's base has not reached `trunk` or main.
    fn finished(&self, trunk: &str) -> Option<State> {
        match self.state {
            PullRequestState::Closed => Some(State::Closed),
            PullRequestState::Merged if self.base_ref_name == trunk || self.base_ref_name == "main" => Some(State::Landed),
            _ => None,
        }
    }
}

/// Index PRs by head commit. Prefer the newest open PR for each commit, then the newest PR.
fn by_head(mut listing: Vec<PullRequest>) -> HashMap<String, PullRequest> {
    listing.sort_by_key(|request| (request.state == PullRequestState::Open, request.number));
    listing.into_iter().map(|request| (request.head_ref_oid.clone(), request)).collect()
}

/// Load the repository's GitHub PRs. Report lookup failures and use local history when GitHub is unavailable.
fn pull_requests(root: &Path) -> Outcome<HashMap<String, PullRequest>> {
    let mut command = Command::new("gh");
    command.args(["pr", "list", "--state", "all", "--limit", "5000", "--json", "headRefOid,baseRefName,number,state"]).current_dir(root);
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
pub struct Workspace {
    name: String,
    root: Option<PathBuf>,
    head: String,
}

const WORKSPACE_RECORD: &str = r#"json({"name" => name, "root" => root, "head" => target.commit_id()}) ++ "\n""#;

fn parse_workspace(line: &str) -> Outcome<Workspace> {
    serde_json::from_str(line).map_err(|error| refuse(format_args!("jj workspace list: {error}")))
}

/// Read the workspace identity from the folder's own jj metadata.
/// Run the jj of the checkout `root`: a tool manager can give each folder the version that its files pin.
pub fn current_workspace(root: &Path, folder: &Path) -> Outcome<Option<Workspace>> {
    let template = format!("if(self.current_workspace(), {WORKSPACE_RECORD})");
    let folder = folder.to_str().ok_or_else(|| refuse(format_args!("{} is not UTF-8", folder.display())))?;
    let line = jj(root, &["--repository", folder, "workspace", "list", "-T", &template])?;
    if line.is_empty() { Ok(None) } else { parse_workspace(&line).map(Some) }
}

/// Read workspace names and paths without interpreting tabs or newlines as delimiters.
fn workspaces(root: &Path) -> Outcome<Vec<Workspace>> {
    let listing = jj(root, &["workspace", "list", "-T", WORKSPACE_RECORD])?;
    listing.lines().map(parse_workspace).collect()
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
    /// The branch that PRs land on; `main` in the names below.
    trunk: String,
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

/// The `jj log` template that `parse_history` reads.
fn history_template(trunk: &str) -> String {
    [
        r#"commit_id ++ "\t" ++ change_id ++ "\t" ++ parents.map(|parent| parent.commit_id()).join(" ") ++ "\t" ++ if(empty, "1", "0")"#,
        r#" ++ "\t" ++ committer.timestamp().format("%s") ++ "\t" ++ if(self.contained_in("main"), "1", "0") ++ "\t" ++ description ++ "\0""#,
    ].concat().replace(r#""main""#, &serde_json::json!(trunk).to_string())
}

/// The commits of a `jj log` with the template `history_template`, and the place of `main`.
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
    /// Load the history of each workspace head, `main`, and the supplied bases.
    /// Load candidate diffs for the named workspaces.
    fn load(root: &Path, bases: &BTreeSet<&str>, names: &[&str], pull_requests: HashMap<String, PullRequest>) -> Outcome<History> {
        let workspaces = workspaces(root)?;
        let trunk = trunk(root)?;
        // the heads listed here, so one that moves meanwhile stays in the log
        let starts: Vec<&str> = std::iter::once(trunk.as_str()).chain(bases.iter().copied()).chain(workspaces.iter().map(|workspace| workspace.head.as_str())).collect();
        let log = jj(root, &["log", "--no-graph", "-r", &format!("::({})", starts.join(" | ")), "-T", &history_template(&trunk)])?;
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
            trunk,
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

    /// The commit on which the workspace `name` stands.
    fn head(&self, name: &str) -> &str {
        &self.commits[self.heads[name]].id
    }

    /// The commits of `main` with the change id or the non-empty description of the commit at `place`.
    fn main_copies(&self, place: Place) -> Vec<Place> {
        let commit = &self.commits[place];
        let described = description_key(&commit.description).and_then(|key| self.main_by_description.get(&key));
        [self.main_by_change.get(&commit.change), described].into_iter().flatten().flatten().copied().collect()
    }

    /// Check for a matching text diff from a main commit added after `base`.
    /// Exclude binary changes because their diffs omit content.
    fn landed_copy(&self, place: Place, before_base: &[bool]) -> bool {
        let copies: Vec<Place> = self.main_copies(place).into_iter().filter(|copy| !before_base[*copy]).collect();
        if copies.is_empty() {
            return false;
        }
        let wanted = &self.diffs[&place];
        let binary = wanted.iter().any(|line| line.starts_with(b"Binary files") || line.starts_with(b"GIT binary patch"));
        !binary && copies.iter().any(|copy| self.diffs[copy] == *wanted)
    }

    /// The state in which GitHub left the PR whose head is the commit at `place`, or a later rebase of it that is on main.
    /// A landing rebases a copy when another workspace stands on the commit. An edit after the landing makes the commit newer.
    fn finished(&self, place: Place) -> Option<State> {
        let commit = &self.commits[place];
        let rebased = self.main_by_change.get(&commit.change).into_iter().flatten().filter(|copy| self.commits[**copy].time >= commit.time);
        std::iter::once(&place).chain(rebased).find_map(|head| self.pull_requests.get(&self.commits[*head].id)?.finished(&self.trunk))
    }

    fn label(&self, place: Place) -> Option<State> {
        Some(State::Labelled(LABEL.find(&self.commits[place].description)?.as_str().to_owned()))
    }

    /// The status of the workspace `name` created on the commit `base`, a key of `base_ancestors`.
    fn status(&self, name: &str, base: &str) -> Status {
        let Some(&head) = self.heads.get(name) else { return Status { state: State::Removed, commit: String::new() } };
        let status = self.status_at(name, base, head);
        let edit = &self.commits[head];
        let uncommitted = status.state == State::Active && status.commit == edit.id && edit.description.is_empty();
        match edit.parents.first() {
            Some(below) if uncommitted && self.status_at(name, base, *below).state.prunable() => Status { state: State::Edited, ..status },
            _ => status,
        }
    }

    /// The status that the line of commits up to `head` gives the workspace `name`.
    fn status_at(&self, name: &str, base: &str, head: Place) -> Status {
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
        // After a fast-forward of main onto the PR's head, only that PR tells a landed workspace from a fresh one. The tip is on
        // main here, so a merge into any base landed it.
        let ended = |tip: Place| match self.pull_requests.get(&self.commits[tip].id)?.state {
            PullRequestState::Merged => Some(State::Landed),
            PullRequestState::Closed => Some(State::Closed),
            PullRequestState::Open => None,
        };
        chain.iter().copied().find(filled).and_then(|tip| Some(at(ended(tip)?, tip))).unwrap_or(Status { state: State::Empty, commit: String::new() })
    }
}

fn marked(places: &[bool]) -> impl Iterator<Item = Place> {
    places.iter().enumerate().filter(|(_, marked)| **marked).map(|(place, _)| place)
}

/// Read each Git diff with its context and offsets in one jj process.
/// Retain the context so differences after a rebase can prevent pruning.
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
    /// Landed or closed, with an uncommitted edit on top.
    Edited,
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
        matches!(self, State::Edited | State::Active | State::Empty)
    }
}

impl fmt::Display for State {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            State::Landed => "landed",
            State::Closed => "closed",
            State::Labelled(label) => label,
            State::Edited => "edited",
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

/// Collect untracked files and links below `folder`, including ignored files.
/// Skip the workspaces in `nested`. Return an error for an unreadable folder.
pub fn untracked(workspace: &Path, folder: &Path, tracked: &HashSet<PathBuf>, nested: &HashSet<&Path>, found: &mut Vec<PathBuf>) -> io::Result<()> {
    let named = |error: io::Error| io::Error::new(error.kind(), format!("branches: {}: {error}", folder.display()));
    for entry in fs::read_dir(folder).map_err(named)? {
        let entry = entry.map_err(named)?;
        let path = entry.path();
        let relative = path.strip_prefix(workspace).expect("the walk stays in the workspace");
        if entry.file_type()?.is_dir() {
            if entry.file_name() != ".venv" && relative != Path::new(".jj") && relative != Path::new(".git") && !nested.contains(path.as_path()) {
                untracked(workspace, &path, tracked, nested, found)?;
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

/// Allow known caches, links, and byte copies of the main checkout's files. A main-checkout link into a workspace holds no second copy.
pub fn disposable(path: &Path, workspace: &Path, root: &Path) -> io::Result<bool> {
    let cached = path.parent().is_some_and(|folder| folder.iter().any(|part| CACHES.iter().any(|cache| part == *cache)));
    let (copy, original) = (workspace.join(path), root.join(path));
    let name = format!("{}/", path.display()); // `.git` can be a file
    if cached || DISPOSABLE.iter().any(|prefix| name.starts_with(prefix)) || copy.is_symlink() {
        return Ok(true);
    }
    Ok(original.is_file() && copy.is_file() && !original.canonicalize()?.starts_with(root.join(".worktrees").canonicalize()?) && same_bytes(&copy, &original)?)
}

/// Why a workspace keeps its folder.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Kept {
    /// Files or edits that no commit holds. Their owner may have forgotten them.
    Unsaved(String),
    InUse(String),
}

impl Kept {
    fn within(self, name: &str) -> Kept {
        match self {
            Kept::Unsaved(reason) => Kept::Unsaved(format!("nested {name}: {reason}")),
            Kept::InUse(reason) => Kept::InUse(format!("nested {name}: {reason}")),
        }
    }
}

impl fmt::Display for Kept {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Kept::Unsaved(reason) | Kept::InUse(reason)) = self;
        out.write_str(reason)
    }
}

/// Check the classified commit and preserve any new edits or untracked files, other than those of the workspaces in `nested`.
fn keep_reason(workspace: &Path, root: &Path, expected: &str, nested: &HashSet<&Path>) -> Outcome<Option<Kept>> {
    let working_copy = ["log", "--no-graph", "-r", "@", "-T", "commit_id"];
    let before = jj(workspace, &working_copy)?;
    if before != expected {
        return Ok(Some(Kept::InUse("the working-copy commit changed after classification".to_owned())));
    }
    read_in(workspace, &["jj", "status"])?; // takes the workspace's files into its working-copy commit
    if String::from_utf8_lossy(&read_in(workspace, &[&["jj"], &working_copy[..]].concat())?).trim() != before {
        return Ok(Some(Kept::Unsaved("an uncommitted edit".to_owned()))); // even one that moved `main` along with it
    }
    // the status already found every commit landed, @ included
    let listing = read_in(workspace, &["jj", "--ignore-working-copy", "file", "list", "-r", expected, "-T", r#"path ++ "\0""#])?;
    let tracked = String::from_utf8_lossy(&listing).split_terminator('\0').map(PathBuf::from).collect();
    let mut found = Vec::new();
    untracked(workspace, workspace, &tracked, nested, &mut found)?;
    let mut kept = Vec::new();
    for path in found {
        if !disposable(&path, workspace, root)? {
            kept.push(path);
        }
    }
    kept.sort();
    if jj(workspace, &working_copy)? != expected {
        return Ok(Some(Kept::InUse("the working-copy commit changed during the file check".to_owned())));
    }
    let more = if kept.len() > 1 { format!(" and {} more", kept.len() - 1) } else { String::new() };
    Ok(kept.first().map(|path| Kept::Unsaved(format!("untracked {}{more}", path.display()))))
}

/// A commit of a nested workspace that main and the outer workspace lack, or its working copy.
#[derive(Deserialize)]
struct OwnCommit {
    id: String,
    /// Committer time in Unix seconds.
    time: String,
    description: String,
    empty: bool,
}

/// Whether a process of this user has its working directory in `folder`.
pub fn occupied(folder: &Path) -> Outcome<bool> {
    let processes = fs::read_dir("/proc").map_err(|error| refuse(format_args!("/proc: {error}")))?;
    // a process can end during the read, and those of other users hide their folder
    Ok(processes.filter_map(|process| fs::read_link(process.ok()?.path().join("cwd")).ok()).any(|cwd| cwd.starts_with(folder)))
}

/// The threads of one `--prune`.
struct Pruner<'a> {
    root: &'a Path,
    pull_requests: &'a HashMap<String, PullRequest>,
    /// Held from a workspace's last check until jj forgot it.
    forget: Mutex<()>,
    /// The folders of forgotten workspaces that stay.
    leftovers: &'a [(PathBuf, Kept)],
    /// The folder of each workspace that holds unsaved work, and what it holds.
    unsaved: Mutex<Vec<(PathBuf, String)>>,
    /// A failure in one thread stops the prunes of the others.
    failed: AtomicBool,
}

impl Pruner<'_> {
    /// Confirm the registered workspace, its directory and its repository store before deleting files.
    fn owns_directory(&self, name: &str, directory: &Path) -> Outcome<bool> {
        if !matches!(Path::new(name).components().next(), Some(Component::Normal(component)) if component == name) {
            return Ok(false);
        }
        if directory.canonicalize()? != directory || !directory.join(".jj/repo").is_file() || store(directory)? != self.root.join(".jj/repo").canonicalize()? {
            return Ok(false);
        }
        Ok(current_workspace(self.root, directory)?.is_some_and(|workspace| workspace.name == name && workspace.root.as_deref() == Some(directory)))
    }

    /// Why the nested workspace in `directory` still needs its folder. The outer workspace stands on the commit `outer`.
    fn nested_use(&self, workspace: &Workspace, directory: &Path, outer: &str, others: &HashSet<&Path>) -> Outcome<Option<Kept>> {
        if !self.owns_directory(&workspace.name, directory)? {
            return Ok(Some(Kept::Unsaved("its folder does not match the registered workspace".to_owned())));
        }
        if occupied(directory)? {
            return Ok(Some(Kept::InUse("a process runs in it".to_owned())));
        }
        let own = format!("{0} | (::{0} ~ ::{1} ~ ::{outer})", workspace.head, trunk(self.root)?);
        let listing = jj(self.root, &["log", "--no-graph", "-r", &own, "-T", r#"json({"id" => commit_id, "time" => committer.timestamp().format("%s"), "description" => description, "empty" => empty}) ++ "\n""#])?;
        let commits: Vec<OwnCommit> = listing.lines().map(|line| serde_json::from_str(line).map_err(|error| refuse(format_args!("jj log: {error}")))).collect::<Outcome<_>>()?;
        if commits.iter().any(|commit| self.pull_requests.get(&commit.id).is_some_and(|request| matches!(request.state, PullRequestState::Open))) {
            return Ok(Some(Kept::InUse("it holds an open PR".to_owned())));
        }
        if commits.iter().any(|commit| LABEL.find(&commit.description).is_some_and(|label| label.as_str() == "KEEP")) {
            return Ok(Some(Kept::InUse("a KEEP label".to_owned())));
        }
        if commits.iter().any(|commit| commit.description.is_empty() && !commit.empty) {
            return Ok(Some(Kept::Unsaved("an uncommitted edit".to_owned())));
        }
        for commit in &commits {
            let time = Timestamp::from_second(commit.time.parse().map_err(refuse)?).map_err(refuse)?;
            if Timestamp::now().duration_since(time) < NESTED_REST {
                return Ok(Some(Kept::InUse("a commit of the last two days".to_owned())));
            }
        }
        keep_reason(directory, self.root, &workspace.head, others)
    }

    /// Why the workspace in `directory` must stay, or the names of the finished workspaces nested in it.
    fn check(&self, directory: &Path, expected: &str) -> Outcome<Result<Vec<String>, Kept>> {
        let inside = directory.join(".worktrees");
        let nested: Vec<(Workspace, PathBuf)> = workspaces(self.root)?.into_iter()
            .filter_map(|workspace| workspace.root.clone().filter(|path| path.starts_with(&inside) && path.is_dir()).map(|path| (workspace, path))).collect();
        let folders: HashSet<&Path> = nested.iter().map(|(_, path)| path.as_path()).collect();
        if let Some((leftover, _)) = self.leftovers.iter().find(|(leftover, _)| leftover.starts_with(&inside)) {
            return Ok(Err(Kept::InUse(format!("the forgotten {} stays", leftover.display()))));
        }
        if let Some(reason) = keep_reason(directory, self.root, expected, &folders)? {
            return Ok(Err(reason));
        }
        for (workspace, path) in &nested {
            // a stale or damaged nested workspace keeps its parent and leaves the other prunes alone
            let reason = self.nested_use(workspace, path, expected, &folders).unwrap_or_else(|error| Some(Kept::Unsaved(format!("its check failed: {error}"))));
            if let Some(reason) = reason {
                return Ok(Err(reason.within(&workspace.name)));
            }
        }
        Ok(Ok(nested.into_iter().map(|(workspace, _)| workspace.name).collect()))
    }

    /// Prune the workspace of `row`, which `seen` found landed or closed at the commit `head`.
    /// Report the reason when the workspace must stay.
    fn prune(&self, row: &Row, seen: &Status, head: &str) -> Outcome<(Status, Pruning)> {
        let outcome = self.checked_prune(row, seen, head);
        if outcome.is_err() {
            self.failed.store(true, Ordering::SeqCst);
        }
        outcome
    }

    fn keep(&self, row: &Row, workspace: PathBuf, reason: Kept) -> Pruning {
        eprintln!("kept {}: {reason}", row.name);
        if let Kept::Unsaved(reason) = reason {
            self.unsaved.lock().expect("no other prune panicked").push((workspace, reason));
        }
        Pruning::Kept
    }

    fn checked_prune(&self, row: &Row, seen: &Status, head: &str) -> Outcome<(Status, Pruning)> {
        let workspace = self.root.join(".worktrees").join(&row.name);
        if !workspace.is_dir() {
            return Ok((seen.clone(), Pruning::Untouched));
        }
        if !self.owns_directory(&row.name, &workspace)? {
            eprintln!("kept {}: {} does not match the registered workspace", row.name, workspace.display());
            return Ok((seen.clone(), Pruning::Kept));
        }
        if row.describes(&workspace)? != Some(true) {
            eprintln!("kept {}: its row in branches.tsv is older than the workspace", row.name);
            return Ok((seen.clone(), Pruning::Kept));
        }
        if let Err(reason) = self.check(&workspace, head)? {
            return Ok((seen.clone(), self.keep(row, workspace, reason)));
        }
        // The history takes seconds and much memory to read, so only a workspace that is about to go reads it again.
        let history = History::load(self.root, &BTreeSet::from([row.base.as_str()]), &[&row.name], self.pull_requests.clone())?;
        let status = history.status(&row.name, &row.base);
        if !status.state.prunable() {
            return Ok((status, Pruning::Untouched));
        }
        let forgetting = self.forget.lock().expect("no other prune panicked");
        if self.failed.load(Ordering::SeqCst) {
            return Ok((status, Pruning::Untouched));
        }
        let checked = if self.owns_directory(&row.name, &workspace)? {
            self.check(&workspace, history.head(&row.name))?
        } else {
            Err(Kept::InUse("the registered workspace changed directories".to_owned()))
        };
        let nested = match checked {
            Ok(nested) => nested,
            Err(reason) => return Ok((status, self.keep(row, workspace, reason))),
        };
        let names: Vec<&str> = std::iter::once(&row.name).chain(&nested).map(String::as_str).collect();
        jj(self.root, &[&["workspace", "forget"], &names[..]].concat())?;
        drop(forgetting);
        fs::remove_dir_all(&workspace).map_err(|error| refuse(format_args!("{}: {error}", workspace.display())))?;
        let with = if nested.is_empty() { String::new() } else { format!(" with nested {}", nested.join(", ")) };
        eprintln!("pruned {}{with}", row.name); // a later failure still shows what was removed
        Ok((status, Pruning::Pruned))
    }
}

/// A row for each workspace that `rows` lacks.
fn unlogged(root: &Path, workspaces: Vec<Workspace>, rows: &[Row]) -> Outcome<Vec<Row>> {
    let latest: HashMap<&str, &Row> = rows.iter().map(|row| (row.name.as_str(), row)).collect();
    let mut pending = Vec::new();
    for workspace in workspaces.into_iter().filter(|workspace| workspace.name != "default") {
        if workspace.name.contains(['\t', '\r', '\n']) {
            return Err(refuse(format_args!("workspace name {:?} cannot be recorded in branches.tsv", workspace.name)));
        }
        let recorded = match (latest.get(workspace.name.as_str()), &workspace.root) {
            (Some(row), Some(path)) => row.describes(path)?.unwrap_or(true),
            (Some(_), None) => true,
            (None, _) => false,
        };
        if !recorded {
            pending.push(workspace);
        }
    }
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    let trunk = trunk(root)?;
    let now = stamp();
    pending.into_par_iter().map(|workspace| {
        let base = jj(root, &["log", "--no-graph", "-r", &format!("latest(heads(::{} & (::{trunk} | ::present(main))))", workspace.head), "-T", "commit_id"])?;
        Ok(Row { name: workspace.name, created: now.clone(), owner: UNLOGGED.into(), base, purpose: "(not made by new_branch)".into() })
    }).collect()
}

/// The session that made the workspace in `folder`, or the nearest outer one with a logged owner.
fn maker<'a>(folder: &'a Path, root: &Path, owner: impl Fn(&str) -> Option<&'a str>) -> &'a str {
    let inside = folder.strip_prefix(root).unwrap_or(folder);
    inside.iter().rev().filter_map(|name| owner(name.to_str()?)).find(|owner| *owner != UNLOGGED).unwrap_or(UNLOGGED)
}

/// Print the table, and prune when `prune` says so.
fn list(open: bool, prune: bool, fallback: Option<&str>) -> Outcome {
    let root = main_checkout(&std::env::current_dir()?)?;
    let log = root.join("branches.tsv"); // a checkout without one has only unlogged workspaces
    let mut rows: Vec<Row> = if log.exists() { fs::read_to_string(&log)?.lines().map(Row::parse).collect::<Outcome<_>>()? } else { Vec::new() };
    let workspaces = workspaces(&root)?;
    report_missing_folders(&root, &workspaces)?;
    let folders: HashMap<String, PathBuf> = workspaces.iter().filter_map(|workspace| Some((workspace.name.clone(), workspace.root.clone()?))).collect();
    let adopted = unlogged(&root, workspaces, &rows)?;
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
        let leftovers = leftovers::clear(&root, &folders.values().map(PathBuf::as_path).collect())?;
        let pruner = Pruner { root: &root, pull_requests: &pull_requests, forget: Mutex::new(()), leftovers: &leftovers, unsaved: Mutex::new(Vec::new()), failed: AtomicBool::new(false) };
        let results: Vec<Outcome<(usize, (Status, Pruning))>> = candidates.par_iter().map(|number| {
            let row = &rows[*number];
            Ok((*number, pruner.prune(row, &statuses[number].0, history.head(&row.name))?))
        }).collect();
        statuses.extend(results.into_iter().collect::<Outcome<Vec<_>>>()?);
        if let Some(fallback) = fallback {
            let mut unsaved = pruner.unsaved.into_inner().expect("no prune panicked");
            let edited = live.iter().filter(|number| statuses[number].0.state == State::Edited);
            unsaved.extend(edited.filter_map(|number| Some((folders.get(&rows[*number].name)?.clone(), "an uncommitted edit".to_owned()))));
            unsaved.extend(leftovers.into_iter().filter_map(|(folder, kept)| match kept {
                Kept::Unsaved(reason) => Some((folder, format!("its workspace was forgotten, and {reason}"))),
                Kept::InUse(_) => None,
            }));
            let owner = |folder: &Path| maker(folder, &root, |name| Some(rows[*newest.get(name)?].owner.as_str())).to_owned();
            remind(&root, unsaved.into_iter().map(|(folder, reason)| Unsaved { owner: owner(&folder), folder, reason }).collect(), fallback)?;
        }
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

pub fn main(open: bool, prune: bool, fallback: Option<&str>) -> Outcome {
    let pool = rayon::ThreadPoolBuilder::new().num_threads(THREADS).build().map_err(refuse)?;
    pool.install(|| list(open, prune, fallback))
}

#[cfg(test)]
#[path = "branches_tests.rs"]
mod tests;
