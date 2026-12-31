use super::*;
use std::time::{Duration, SystemTime};

fn commit(id: &str, parents: &[Place], empty: bool, description: &str) -> Commit {
    Commit { id: id.into(), change: format!("change {id}"), parents: parents.to_vec(), empty, time: 0, description: description.into() }
}

fn request(head: &str, state: PullRequestState, base: &str) -> PullRequest {
    PullRequest { head_ref_oid: head.into(), base_ref_name: base.into(), number: 1, state }
}

/// Workspace `feat` holds the commit `w1` on main's `m0`, below an empty working copy `w2` described `top`. `landed` puts `w1` on main.
fn history(requests: Vec<PullRequest>, top: &str, landed: bool) -> History {
    let commits = vec![commit("w2", &[1], true, top), commit("w1", &[2], false, "work\n"), commit("m0", &[], false, "root\n")];
    let on_main = vec![false, landed, true];
    let mut main_by_change = HashMap::from([("change m0".to_owned(), vec![2])]);
    if landed {
        main_by_change.insert("change w1".to_owned(), vec![1]);
    }
    History {
        trunk: "dev".into(),
        commits,
        heads: HashMap::from([("feat".to_owned(), 0)]),
        main_line: on_main.clone(),
        main_by_change,
        main_by_description: HashMap::new(),
        diffs: HashMap::new(),
        base_ancestors: HashMap::from([("m0".to_owned(), vec![false, false, true]), ("w1".to_owned(), vec![false, true, true])]),
        on_main,
        pull_requests: by_head(requests),
    }
}

fn status(history: &History, base: &str) -> (String, String) {
    let status = history.status("feat", base);
    (status.state.to_string(), status.commit)
}

fn expect(state: &str, commit: &str) -> (String, String) {
    (state.to_owned(), commit.to_owned())
}

#[test]
fn an_open_pull_request_at_a_commit_wins_then_the_newest() {
    use PullRequestState::{Closed, Merged, Open};
    let numbered = |head: &str, number, state, base: &str| PullRequest { number, ..request(head, state, base) };
    let found = by_head(vec![numbered("b", 12, Open, "main"), numbered("b", 15, Closed, "parent"), numbered("d", 9, Merged, "main"), numbered("d", 3, Closed, "main")]);
    assert_eq!((found["b"].number, found["d"].number), (12, 9));
}

#[test]
fn a_pull_request_that_ended_at_the_workspace_head_lands_or_closes_it() {
    // a squash merge copies no commit
    assert_eq!(status(&history(vec![request("w1", PullRequestState::Merged, "main")], "", false), "m0"), expect("landed", "w1"));
    assert_eq!(status(&history(vec![request("w1", PullRequestState::Merged, "dev")], "", false), "m0"), expect("landed", "w1"));
    assert_eq!(status(&history(vec![request("w1", PullRequestState::Closed, "parent")], "", false), "m0"), expect("closed", "w1"));
}

#[test]
fn a_label_wins_over_an_ended_pull_request() {
    assert_eq!(status(&history(vec![request("w1", PullRequestState::Closed, "main")], "REJECTED: superseded", false), "m0"), expect("REJECTED", "w1"));
    assert_eq!(status(&history(vec![request("w1", PullRequestState::Merged, "main")], "KEEP: a standing workspace", false), "m0"), expect("KEEP", "w1"));
    assert_eq!(status(&history(vec![request("w1", PullRequestState::Merged, "main")], "KEEPSAKE", false), "m0"), expect("landed", "w1"));
}

/// Workspace `feat` holds `w1`. Main holds its rebase `c1`, whose diff lacks a part that main already had.
fn rebased(edited: i64, landed: i64, requests: Vec<PullRequest>) -> History {
    let old = history(vec![], "", false);
    let copy = Commit { change: "change w1".into(), time: landed, ..commit("c1", &[3], false, "work\n") };
    let work = Commit { time: edited, ..commit("w1", &[3], false, "work\n") };
    let on_main = vec![true, false, false, true];
    History {
        commits: vec![copy, commit("w2", &[2], true, ""), work, commit("m0", &[], false, "root\n")],
        heads: HashMap::from([("feat".to_owned(), 1)]),
        main_line: on_main.clone(),
        main_by_change: HashMap::from([("change m0".to_owned(), vec![3]), ("change w1".to_owned(), vec![0])]),
        diffs: HashMap::from([(0, vec![b"+one".to_vec()]), (2, vec![b"+one".to_vec(), b"+two".to_vec()])]),
        base_ancestors: HashMap::from([("m0".to_owned(), vec![false, false, false, true])]),
        on_main,
        pull_requests: by_head(requests),
        ..old
    }
}

#[test]
fn a_merged_rebase_of_the_commit_lands_its_workspace_until_an_edit() {
    let merged = || vec![request("c1", PullRequestState::Merged, "main")];
    assert_eq!(status(&rebased(5, 9, merged()), "m0"), expect("landed", "w1"));
    assert_eq!(status(&rebased(10, 9, merged()), "m0"), expect("active", "w1"));
    assert_eq!(status(&rebased(5, 9, vec![]), "m0"), expect("active", "w1"));
}

#[test]
fn an_open_pull_request_a_later_commit_or_a_stacked_merge_keeps_the_workspace_active() {
    use PullRequestState::{Merged, Open};
    for requests in [vec![], vec![request("w1", Open, "main")], vec![request("older", Merged, "main")], vec![request("w1", Merged, "parent")]] {
        assert_eq!(status(&history(requests, "", false), "m0"), expect("active", "w1"));
    }
}

#[test]
fn a_fast_forward_landing_reads_landed_and_a_fresh_workspace_stays_empty() {
    let merged = || vec![request("w1", PullRequestState::Merged, "main")];
    assert_eq!(status(&history(merged(), "", true), "m0"), expect("landed", "w1"));
    assert_eq!(status(&history(vec![], "", true), "m0"), expect("empty", ""));
    assert_eq!(status(&history(merged(), "", true), "w1"), expect("empty", "")); // a workspace made on a landed commit is fresh
}

#[test]
fn a_copy_needs_the_same_diff_and_a_binary_change_never_counts() {
    let mut copied = history(vec![], "", false);
    copied.main_by_change.insert("change w1".into(), vec![2]);
    let line = |text: &str| vec![text.as_bytes().to_vec()];
    for (own, on_main, state) in [("+work", "+work", "landed"), ("+work", "+other", "active"), ("Binary files a and b differ", "Binary files a and b differ", "active")] {
        copied.diffs = HashMap::from([(1, line(own)), (2, line(on_main))]);
        copied.base_ancestors.insert("m0".into(), vec![false; 3]);
        assert_eq!(status(&copied, "m0"), expect(state, "w1"), "{own} against {on_main}");
    }
}

#[test]
fn a_date_without_a_time_counts_as_the_end_of_its_day() {
    let workspace = tempfile::TempDir::new().unwrap();
    fs::create_dir(workspace.path().join(".jj")).unwrap();
    fs::write(workspace.path().join(".jj/repo"), "../../repo").unwrap();
    let today = made(workspace.path()).unwrap().unwrap();
    let stamped = |created: String| Row::parse(&format!("feat\t{created}\towner\tbase\tpurpose")).unwrap().describes(workspace.path()).unwrap().unwrap();
    assert!(stamped(today.date().to_string()));
    assert!(!stamped(today.date().yesterday().unwrap().to_string()));
    assert!(stamped(today.to_string()));
    assert!(!stamped(today.checked_sub(1.second()).unwrap().to_string()));
}

#[test]
fn an_existing_ledger_row_survives_an_unknown_workspace_root() {
    let root = tempfile::TempDir::new().unwrap();
    let row = Row::parse("legacy\t2026-01-01T12:00:00\towner\tbase\tpurpose").unwrap();
    let workspace = Workspace { name: row.name.clone(), root: None, head: "head".into() };
    let nonexistent = root.path().join("nonexistent");
    assert!(unlogged(&nonexistent, vec![workspace], &[row]).unwrap().is_empty());
}

#[test]
fn worktree_discovery_visits_a_linked_container_once() {
    let root = tempfile::TempDir::new().unwrap();
    let container = root.path().join(".worktrees");
    let workspace = container.join("workspace");
    fs::create_dir_all(workspace.join(".jj")).unwrap();
    fs::write(workspace.join(".jj/repo"), "../../repo").unwrap();
    std::os::unix::fs::symlink(&container, workspace.join(".worktrees")).unwrap();
    let mut found = Vec::new();
    worktrees(root.path(), &mut found).unwrap();
    assert_eq!(found, [workspace]);
}

#[test]
fn only_caches_links_and_byte_copies_are_disposable() {
    let root = tempfile::TempDir::new().unwrap();
    let workspace = root.path().join(".worktrees/feat");
    for folder in [root.path(), &workspace] {
        fs::create_dir_all(folder.join("data")).unwrap();
    }
    let check = |path: &str| disposable(Path::new(path), &workspace, root.path()).unwrap();
    for cache in [".ruff_cache/0.15.0/123", ".pytest_cache/v/cache", ".hypothesis/constants/1a2b", "sub/.venv/bin/python", "tests/__pycache__/x.pyc", ".git"] {
        assert!(check(cache), "{cache}");
    }
    assert!(!check("notes.txt"));
    let long = "a".repeat(20_000);
    for (name, original, copy) in [("same", long.clone(), long.clone()), ("edited", "old".into(), "new".into()), ("longer", long.clone(), long + "b")] {
        for (folder, bytes) in [(root.path(), original), (&workspace, copy)] {
            let path = folder.join("data").join(name);
            fs::write(&path, bytes).unwrap();
            // the same modification time: only the bytes tell an edit
            File::open(&path).unwrap().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)).unwrap();
        }
    }
    assert!(check("data/same"));
    assert!(!check("data/edited"));
    assert!(!check("data/longer"));
    std::os::unix::fs::symlink(root.path().join("data"), workspace.join("raw")).unwrap();
    assert!(check("raw"));
    fs::remove_file(workspace.join("data/same")).unwrap();
    rustix::fs::mknodat(rustix::fs::CWD, workspace.join("data/same"), rustix::fs::FileType::Fifo, 0o600.into(), 0).unwrap();
    assert!(!check("data/same")); // a pipe has no end to read
}
