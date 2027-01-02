"""Tests for `branches` against real jj repositories. A prune deletes workspaces, so each case checks what is left."""

import json
import os
import re
import shutil
import subprocess
import time
from collections.abc import Callable, Iterator
from datetime import UTC, datetime, timedelta
from pathlib import Path

import pytest
from conftest import Inboxes, Repository


def test_statuses_come_from_copies_named_merges_and_labels(repository: Repository) -> None:
    r = repository
    r.workspace("copied", work="fix: a copied fix")
    r.workspace("lookalike", work="fix: a copied fix", content="different work\n")
    r.workspace("active", work="feature: unlanded work")
    r.workspace("parked", work="REJECTED: waits on a decision")
    r.workspace("binary", work="data: a copied binary", content="binary\0\n")
    r.workspace("merged", work="feature: landed by a named merge")
    r.workspace("fresh")
    late = r.workspace("late")
    r.jj("describe", "-m", "KEEP: an empty commit that names a plan", at=r.workspace("labelled"))
    r.jj("duplicate", "-r", "copied@- | binary@-", "-d", "main")
    copies = [r.commit(f'description(exact:"{text}\\n") ~ ::({heads})') for text, heads in (("fix: a copied fix", "copied@ | lookalike@"), ("data: a copied binary", "binary@"))]
    r.jj("new", *copies, "-m", "merge")
    r.jj("bookmark", "set", "main", "-r", "@")
    r.jj("new", "main", "merged@-", "-m", "merge merged: a branch landed by its named merge")
    r.jj("bookmark", "set", "main", "-r", "@")
    r.jj("new", "main", at=late)
    written = time.strftime("%Y-%m-%dT%H:%M:%S")
    names = ["copied", "lookalike", "active", "parked", "binary", "merged", "fresh", "late", "labelled", "absent"]
    (r.root / "branches.tsv").write_text("".join(f"{name}\t{written}\towner\t{r.base}\tpurpose\n" for name in names))
    expected = {"copied": "landed", "lookalike": "active", "active": "active", "parked": "REJECTED", "binary": "active", "merged": "landed",
                "fresh": "empty", "late": "empty", "labelled": "KEEP", "absent": "removed"}
    assert r.statuses() == expected
    assert r.statuses("--open") == {name: status for name, status in expected.items() if status in ("active", "empty")}
    assert r.statuses("--prune") == expected | {"copied": "landed, pruned", "merged": "landed, pruned"}
    assert {path.name for path in (r.root / ".worktrees").iterdir()} == set(names) - {"absent", "copied", "merged"}


def write(path: str, text: str = "text\n") -> Callable[[Repository, Path], None]:
    def leave(_: Repository, workspace: Path) -> None:
        (workspace / path).parent.mkdir(parents=True, exist_ok=True)
        (workspace / path).write_text(text)
    return leave


def link_to_a_folder(repository: Repository, workspace: Path) -> None:
    outside = repository.root.parent / "outside"
    outside.mkdir()
    (outside / "session.jsonl").write_text("{}\n")
    (workspace / ".claude").mkdir()
    (workspace / ".claude/chats").symlink_to(outside)


def copy_of_main(text: str) -> Callable[[Repository, Path], None]:
    def leave(repository: Repository, workspace: Path) -> None:
        for folder, content in ((repository.root, "the main checkout's ignored file\n"), (workspace, text)):
            write("build/output.txt", content)(repository, folder)
    return leave


def only_copy_linked_from_main(repository: Repository, workspace: Path) -> None:
    write("build/output.txt")(repository, workspace)
    (repository.root / "build").symlink_to(workspace / "build")


def equal_files_linked_from_main(repository: Repository, workspace: Path) -> None:
    (repository.root / "build").mkdir()
    for name, other in (("one", "two"), ("two", "one")):
        write(f"build/{name}")(repository, workspace)
        (repository.root / "build" / name).symlink_to(workspace / "build" / other)


def copy_of_a_linked_data_disk(repository: Repository, workspace: Path) -> None:
    disk = repository.root.parent / "disk"
    write("output.txt")(repository, disk)
    (repository.root / "build").symlink_to(disk)
    write("build/output.txt")(repository, workspace)


def file_too_large_to_snapshot(repository: Repository, workspace: Path) -> None:
    repository.settings.write_text("snapshot.max-new-file-size = 64\n")
    (workspace / "large.txt").write_text("over the size limit\n" * 8)


def no_git_folder(_: Repository, workspace: Path) -> None:
    git = workspace / ".git"
    if git.is_dir():
        shutil.rmtree(git)
    else:
        git.unlink(missing_ok=True)


LEFTOVERS: dict[str, tuple[Callable[[Repository, Path], None], str | None]] = {
    "nothing": (lambda *_: None, None),
    "a cache below a subproject": (write("sub/.venv/pyvenv.cfg"), None),
    "the cache of a notebook": (write("build/__marimo__/session/plot.py.json"), None),
    "a cache with its own ignore file": (write(".pytest_cache/.gitignore", "*\n"), None),
    "a hook backup": (write(".codex/.hooks.json.backup-20261030"), None),
    "an ignored link": (link_to_a_folder, None),
    "a copy of an ignored file": (copy_of_main("the main checkout's ignored file\n"), None),
    "no git folder": (no_git_folder, None),
    "an edited copy": (copy_of_main("an edited copy\n"), "untracked build/output.txt"),
    "the only copy reached through a main-checkout link": (only_copy_linked_from_main, "untracked build/output.txt"),
    "equal files that main links to": (equal_files_linked_from_main, "untracked build/one and 1 more"),
    "a copy of a file behind a link of main": (copy_of_a_linked_data_disk, None),
    "an ignored note": (write("build/notes.txt"), "untracked build/notes.txt"),
    "a note where a link belongs": (write(".claude/chats/notes.md"), "untracked .claude/chats/notes.md"),
    "a nested workspace's file": (write(".worktrees/inner/work.txt"), "untracked .worktrees/inner/work.txt"),
    "a new file": (write("edit.txt"), "an uncommitted edit"),
    "an edit to a tracked file": (write(".gitignore", "edited\n"), "an uncommitted edit"),
    "a file too large to snapshot": (file_too_large_to_snapshot, "untracked large.txt"),
}


@pytest.mark.parametrize("leftover", LEFTOVERS)
def test_a_prune_deletes_only_a_workspace_with_nothing_to_keep(repository: Repository, leftover: str) -> None:
    leave, reason = LEFTOVERS[leftover]
    workspace = repository.workspace("done", work="work")
    repository.pull_requests({"done": "CLOSED"})
    leave(repository, workspace)
    done = repository.run("--prune")
    assert done.returncode == 0, done.stderr
    if reason is None:
        assert "pruned done\n" in done.stderr and "| closed, pruned |" in done.stdout
        assert not workspace.exists() and "done" not in repository.jj("workspace", "list")
    else:
        assert f"kept done: {reason}\n" in done.stderr and "| closed, kept |" in done.stdout
        assert workspace.is_dir() and "done" in repository.jj("workspace", "list")
    outside = repository.root.parent / "outside"
    assert not outside.exists() or (outside / "session.jsonl").is_file()


OLD = ("--config", "debug.commit-timestamp='2026-01-02T03:04:05+00:00'")


def nest(r: Repository, outer: str, name: str, *, work: str = "an experiment", when: tuple[str, ...] = OLD) -> Path:
    """A workspace inside that of `outer`, on its last commit, with one commit of its own."""
    folder = r.path(outer) / ".worktrees" / name
    folder.parent.mkdir(parents=True, exist_ok=True)
    r.jj("workspace", "add", "--name", name, "-r", f'"{outer}"@-', str(folder), *when)
    (folder / f"{name}.txt").write_text(f"{name}\n")
    r.jj("commit", "-m", work, *when, at=folder)
    return folder


def test_a_prune_takes_finished_nested_workspaces_along(repository: Repository) -> None:
    r = repository
    workspace = r.workspace("done", work="work")
    first = nest(r, "done", "first")
    write("sub/.venv/pyvenv.cfg")(r, first)
    deeper = first / ".worktrees/deeper"
    deeper.parent.mkdir()
    r.jj("workspace", "add", "--name", "deeper", "-r", "first@-", str(deeper), *OLD)
    experiment = r.commit("first@-")
    r.pull_requests({"done": "CLOSED"})
    done = r.run("--prune")
    assert done.returncode == 0, done.stderr
    assert re.search(r"^pruned done with nested (first, deeper|deeper, first)$", done.stderr, re.MULTILINE)
    assert not workspace.exists()
    assert r.jj("workspace", "list", "-T", 'name ++ "\\n"').split() == ["default"]
    assert r.commit(f'{experiment} & visible_heads()') == experiment, "the experiment's commit stays in the repository"


def nested_edit(_: Repository, folder: Path) -> None:
    (folder / "first.txt").write_text("an edit\n")


def nested_stale(r: Repository, folder: Path) -> None:
    r.jj("restore", "--from", "main", "--to", "first@-", *OLD)
    assert (folder / "first.txt").is_file()


NESTED_USES: dict[str, tuple[Callable[[Repository, Path], None], str]] = {
    "an untracked file": (write("build/notes.txt"), "untracked build/notes.txt"),
    "an uncommitted edit": (nested_edit, "an uncommitted edit"),
    "a stale working copy": (nested_stale, "its check failed: "),
    "an open PR": (lambda r, _: r.pull_requests({"done": "CLOSED", "first": "OPEN", "other": "CLOSED"}), "it holds an open PR"),
    "a label": (lambda r, folder: r.jj("commit", "-m", "KEEP: a plan", *OLD, at=folder) and None, "a KEEP label"),
    "a fresh commit": (lambda r, folder: r.jj("commit", "-m", "more work", at=folder) and None, "a commit of the last two days"),
}


@pytest.mark.parametrize("use", NESTED_USES)
def test_a_nested_workspace_in_use_keeps_its_parent(repository: Repository, use: str) -> None:
    r, (leave, reason) = repository, NESTED_USES[use]
    workspace = r.workspace("done", work="work")
    first = nest(r, "done", "first")
    nest(r, "done", "second")
    r.workspace("other", work="other work")
    r.pull_requests({"done": "CLOSED", "other": "CLOSED"})
    leave(r, first)
    done = r.run("--prune")
    assert done.returncode == 0, done.stderr
    assert f"kept done: nested first: {reason}" in done.stderr and "pruned other\n" in done.stderr
    assert (first / "first.txt").is_file() and (workspace / ".worktrees/second/second.txt").is_file()
    assert {"done", "first", "second"} <= set(r.jj("workspace", "list", "-T", 'name ++ "\\n"').split())


def test_a_process_in_a_nested_workspace_keeps_its_parent(repository: Repository) -> None:
    r = repository
    r.workspace("done", work="work")
    first = nest(r, "done", "first")
    r.pull_requests({"done": "CLOSED"})
    process = subprocess.Popen(["sleep", "600"], cwd=first)
    try:
        assert "kept done: nested first: a process runs in it\n" in r.run("--prune").stderr
    finally:
        process.kill()
        process.wait()
    assert "pruned done with nested first\n" in r.run("--prune").stderr


@pytest.fixture
def sessions(home: Path, repository: Repository) -> Iterator[Inboxes]:
    """The sessions `gardener` and `keeper` on the laptop of the repository."""
    repository.env["HOME"] = str(home)
    sessions = Inboxes(home)
    for name in ("gardener", "keeper"):
        sessions.start(name, f"{name}-id")
    yield sessions
    sessions.close()


def log_owners(r: Repository, **owners: str) -> None:
    """Log the workspaces that `new_branch` made."""
    written = time.strftime("%Y-%m-%dT%H:%M:%S")
    (r.root / "branches.tsv").write_text("".join(f"{name}\t{written}\t{owner}\t{r.base}\tpurpose\n" for name, owner in owners.items()))


def reminded(r: Repository, sessions: Inboxes, *names: str) -> dict[str, list[str]]:
    """The lines that each session hears from one prune."""
    done = r.run("--prune", "--remind", "keeper")
    assert done.returncode == 0, done.stderr
    return {name: [line for message in sessions.heard(name) for line in message.splitlines()[1:]] for name in names or sessions.inboxes}


def test_each_owner_hears_of_its_finished_workspaces_with_unsaved_work(repository: Repository, sessions: Inboxes) -> None:
    r = repository
    for name in ("clean", "noted", "edited", "outer", "busy", "unlanded"):
        r.workspace(name, work=f"{name} work")
    log_owners(r, noted="gardener", outer="gardener", edited="smith")
    r.pull_requests(dict.fromkeys(("clean", "noted", "edited", "outer", "busy"), "CLOSED"))
    write("build/notes.txt")(r, r.path("noted"))
    for name in ("edited", "unlanded"):
        (r.path(name) / "late.txt").write_text("late\n")
        r.jj("status", at=r.path(name))  # any jj command takes the edit into the working-copy commit
    nested = nest(r, "outer", "inner")
    (nested / "late.txt").write_text("late\n")
    r.jj("status", at=nested)
    nest(r, "busy", "fresh", when=())
    assert reminded(r, sessions) == {
        "gardener": [f"- {r.path('noted')} (made by gardener): untracked build/notes.txt", f"- {r.path('outer')} (made by gardener): nested inner: an uncommitted edit"],
        "keeper": [f"- {r.path('edited')} (made by smith): an uncommitted edit"],
    }
    assert not r.path("clean").exists()
    assert r.run("--remind", "keeper").returncode == 2


def test_a_nested_workspace_counts_as_its_outer_ones_owners(repository: Repository, sessions: Inboxes) -> None:
    r = repository
    for name in ("outer", "other"):
        r.workspace(name, work=f"{name} work")
    log_owners(r, outer="gardener")
    folders = [nest(r, "outer", "inner"), nest(r, "other", "stray")]
    r.pull_requests({"inner": "CLOSED", "stray": "CLOSED"})
    for folder in folders:
        (folder / "late.txt").write_text("late\n")
        r.jj("status", at=folder)
    assert reminded(r, sessions) == {"gardener": [f"- {folders[0]} (made by gardener): an uncommitted edit"], "keeper": [f"- {folders[1]} (made by unlogged): an uncommitted edit"]}


def unsaved(r: Repository, name: str) -> Path:
    """A landed workspace with a note that no commit holds."""
    r.workspace(name, work=f"{name} work")
    write("build/notes.txt")(r, r.path(name))
    return r.path(name)


def test_a_reminder_repeats_after_a_day_then_at_double_the_age(repository: Repository, sessions: Inboxes) -> None:
    r = repository
    unsaved(r, "roses")
    r.pull_requests({"roses": "CLOSED"})
    log_owners(r, roses="gardener")
    memory = sessions.folder / ".local/state/kit/reminders.json"

    def hears_after(first: float, last: float) -> bool:
        """Whether the owner hears again when its first and last reminders came these days ago."""
        times = {key: (datetime.now(UTC) - timedelta(days=age)).isoformat() for key, age in (("first", first), ("last", last))}
        memory.write_text(json.dumps({str(r.path("roses")): times, "/elsewhere/lilies": times}))
        return bool(reminded(r, sessions)["gardener"])

    assert reminded(r, sessions)["gardener"] and not reminded(r, sessions)["gardener"]
    assert [hears_after(*days) for days in ((0.9, 0.9), (1.1, 1.1), (4.9, 2.9), (4.1, 2.1), (3.9, 1.9))] == [False, True, True, True, False]
    unsaved(r, "tulips")
    log_owners(r, roses="gardener", tulips="gardener")
    r.pull_requests({"roses": "CLOSED", "tulips": "CLOSED"})
    assert reminded(r, sessions)["gardener"] == [f"- {r.path('tulips')} (made by gardener): untracked build/notes.txt"]
    for name in ("roses", "tulips"):
        (r.path(name) / "build/notes.txt").unlink()
    assert not reminded(r, sessions)["gardener"]
    assert list(json.loads(memory.read_text())) == ["/elsewhere/lilies"], "only another repository's folder stays in the memory"


def test_a_folder_waits_while_no_session_can_hear_of_it(repository: Repository, sessions: Inboxes) -> None:
    r = repository
    unsaved(r, "roses")
    r.pull_requests({"roses": "CLOSED"})
    (sessions.folder / ".claude/sessions/gardener.json").unlink()
    sessions.inboxes["keeper"].close()
    assert reminded(r, sessions, "gardener") == {"gardener": []}
    sessions.start("baker", "baker-id")
    log_owners(r, roses="baker")
    assert len(reminded(r, sessions, "baker")["baker"]) == 1


def test_a_folder_beside_the_nested_workspaces_keeps_their_parent(repository: Repository) -> None:
    r = repository
    r.workspace("done", work="work")
    nest(r, "done", "first")
    write(".worktrees/loose/notes.txt")(r, r.path("done"))
    r.pull_requests({"done": "CLOSED"})
    assert "kept done: untracked .worktrees/loose/notes.txt\n" in r.run("--prune").stderr


def test_a_kept_workspace_says_how_many_files_it_holds(repository: Repository) -> None:
    workspace = repository.workspace("done", work="work")
    repository.pull_requests({"done": "MERGED"})
    for name in ("one", "two", "three"):
        write(f"build/{name}")(repository, workspace)
    assert re.search(r"kept done: untracked build/(one|two|three) and 2 more\n", repository.run("--prune").stderr)


def test_a_prune_needs_no_new_jj_in_the_worktrees(repository: Repository) -> None:
    """Regression: a tool manager gave each worktree the older jj that its files pinned, which has no `current_workspace`, and every prune failed."""
    repository.workspace("done", work="work")
    repository.pull_requests({"done": "CLOSED"})
    real = shutil.which("jj")
    (repository.tools / "jj").write_text(f'#!/bin/sh\ncase "$PWD" in */.worktrees/*) case "$*" in *current_workspace*) echo "no such method" >&2; exit 1;; esac;; esac\nexec {real} "$@"\n')
    (repository.tools / "jj").chmod(0o755)
    assert repository.statuses("--prune") == {"done": "closed, pruned"}


def test_a_prune_preserves_a_different_repository_at_the_conventional_path(repository: Repository) -> None:
    r = repository
    registered = r.root.parent / "other-location"
    r.jj("workspace", "add", "--name", "done", "-r", "main", str(registered))
    (registered / "done.txt").write_text("work\n")
    r.jj("commit", "-m", "work", at=registered)
    r.pull_requests({"done": "CLOSED"})
    stale = r.path("done")
    stale.mkdir()
    r.jj("git", "init", at=stale)
    (stale / "private.txt").write_text("work from a different repository\n")
    r.jj("commit", "-m", "private work", at=stale)

    result = r.run("--prune")
    assert result.returncode == 0, result.stderr
    assert "does not match the registered workspace" in result.stderr
    assert "| closed, kept |" in result.stdout
    assert registered.is_dir() and "done" in r.jj("workspace", "list")
    assert (stale / "private.txt").read_text() == "work from a different repository\n"


def test_a_prune_preserves_work_committed_after_classification(repository: Repository) -> None:
    r = repository
    workspace = r.workspace("done", work="old work")
    r.pull_requests({"done": "CLOSED"})
    jj_binary = shutil.which("jj")
    assert jj_binary is not None
    r.env.update({"REAL_JJ": jj_binary, "RACING_WORKSPACE": str(workspace)})
    wrapper = r.tools / "jj"
    wrapper.write_text(
        '#!/bin/sh\nset -e\n'
        'if [ "$PWD" = "$RACING_WORKSPACE" ] && [ ! -e new-work.txt ]; then\n'
        '    case "$*" in\n'
        '        "--ignore-working-copy log --no-graph -r @ -T commit_id")\n'
        '            printf "new work\\n" > new-work.txt\n'
        '            "$REAL_JJ" commit -m "new work" ;;\n'
        '    esac\n'
        'fi\n'
        'exec "$REAL_JJ" "$@"\n'
    )
    wrapper.chmod(0o755)

    done = r.run("--prune")
    assert done.returncode == 0, done.stderr
    assert "working-copy commit changed after classification" in done.stderr
    assert "done" in r.jj("workspace", "list")
    assert (workspace / "new-work.txt").read_text() == "new work\n"


def test_folders_that_stay_or_are_gone_cost_no_read_of_the_history(repository: Repository) -> None:
    r = repository
    jj_binary, reads = shutil.which("jj"), r.path("reads")
    assert jj_binary is not None
    r.env.update({"REAL_JJ": jj_binary, "READS": str(reads)})
    wrapper = r.tools / "jj"
    wrapper.write_text('#!/bin/sh\ncase "$*" in *"-r ::("*) echo read >> "$READS" ;; esac\nexec "$REAL_JJ" "$@"\n')
    wrapper.chmod(0o755)

    def reads_of_a_prune() -> int:
        reads.write_text("")
        r.run("--prune")
        return len(reads.read_text().splitlines())

    alone = reads_of_a_prune()
    for name in ("kept", "gone"):
        r.workspace(name, work=name)
    write("build/notes")(r, r.root / ".worktrees/kept")
    r.pull_requests({"kept": "CLOSED", "gone": "CLOSED"})
    shutil.rmtree(r.root / ".worktrees/gone")
    assert reads_of_a_prune() == alone > 0
    (r.root / ".worktrees/kept/build/notes").unlink()
    assert reads_of_a_prune() > alone and not (r.root / ".worktrees/kept").exists()


@pytest.mark.skipif(os.geteuid() == 0, reason="root reads a mode-0 folder")
def test_a_folder_it_cannot_read_stops_the_prune(repository: Repository) -> None:
    workspace = repository.workspace("done", work="work")
    repository.pull_requests({"done": "CLOSED"})
    closed = workspace / "build/closed"
    closed.mkdir(parents=True)
    closed.chmod(0)
    try:
        assert repository.run("--prune").returncode != 0
        assert workspace.is_dir() and "done" in repository.jj("workspace", "list")
    finally:
        closed.chmod(0o700)


def test_a_prune_finds_unlogged_workspaces_by_their_pull_requests_and_logs_them(repository: Repository) -> None:
    r = repository
    for name in ("closed-probe", "landed-probe", "open-probe"):
        r.workspace(name, work=name)
    r.pull_requests({"closed-probe": "CLOSED", "landed-probe": "OPEN", "open-probe": "OPEN"})
    assert r.statuses() == {"closed-probe": "closed", "landed-probe": "active", "open-probe": "active"}
    assert not (r.root / "branches.tsv").exists(), "only a prune logs"
    assert r.statuses("--prune") == {"closed-probe": "closed, pruned", "landed-probe": "active", "open-probe": "active"}
    assert [[row[0], row[2], row[3], row[4]] for row in r.logged()] == [[name, "unlogged", r.base, "(not made by new_branch)"] for name in ("closed-probe", "landed-probe", "open-probe")]
    r.jj("bookmark", "set", "main", "-r", '"landed-probe"@-')  # a landing moves main onto the PR's head
    r.pull_requests({"landed-probe": "MERGED", "open-probe": "OPEN"})
    assert r.statuses("--prune") == {"closed-probe": "removed", "landed-probe": "landed, pruned", "open-probe": "active"}
    assert [path.name for path in (r.root / ".worktrees").iterdir()] == ["open-probe"]


def test_an_older_row_of_a_reused_name_never_prunes_the_new_workspace(repository: Repository) -> None:
    r = repository
    r.jj("new", "main", "-m", "merge reused: the older branch of this name")
    r.jj("bookmark", "set", "main", "-r", "@")
    r.jj("new")
    (r.root / "branches.tsv").write_text(f"reused\t2026-11-01\towner\t{r.base}\tthe older branch\n")
    workspace = r.workspace("reused")
    done = r.run("--prune")
    assert workspace.is_dir(), done.stderr
    assert "| superseded |" in done.stdout and "| unlogged |" in done.stdout and "| empty |" in done.stdout
    assert [row[2] for row in r.logged()] == ["owner", "unlogged"]


def test_an_unlogged_workspace_name_can_contain_a_quote(repository: Repository) -> None:
    name = 'quoted"branch'
    repository.workspace(name)
    assert repository.statuses("--prune") == {name: "empty"}
    assert repository.logged()[0][0] == name


@pytest.mark.parametrize("logged", [False, True])
@pytest.mark.parametrize("state", ["OPEN", "MERGED"])
def test_a_missing_folder_hides_no_branch_and_keeps_its_workspace(repository: Repository, logged: bool, state: str) -> None:
    """Regression: one renamed folder stopped the whole list, and the advice was to forget a workspace in use."""
    r = repository
    names = ["renamed", "deeper", "deleted", "other", "nested"]
    folders = {name: r.workspace(name, work=name) for name in names[:-1]}
    folders["nested"] = folders["renamed"] / ".worktrees/nested"
    folders["nested"].parent.mkdir()
    r.jj("workspace", "add", "--name", "nested", "-r", '"other"@-', str(folders["nested"]))
    r.pull_requests({"renamed": state, "deeper": state, "deleted": state, "other": "OPEN"})
    if logged:
        (r.root / "branches.tsv").write_text("".join(f"{name}\t2099-01-01T00:00:00\towner\t{r.base}\tpurpose\n" for name in names))
    moved = {"renamed": r.path("new-name"), "nested": r.path("new-name") / ".worktrees/nested"}
    folders["renamed"].rename(moved["renamed"])
    deeper = folders["other"] / ".worktrees/deeper"
    deeper.parent.mkdir()
    folders["deeper"].rename(deeper)
    shutil.rmtree(folders["deleted"])
    status = {"OPEN": "active", "MERGED": "landed"}[state]
    for options in ((), ("--prune",)):
        done = r.run(*options)
        assert done.returncode == 0, done.stderr
        assert r.statuses(*options) == {"renamed": status, "deeper": status, "deleted": status, "other": "active", "nested": "active"}
        assert set(done.stderr.splitlines()) == {
            *(f"branches: workspace {name} is in {folder}, but jj records {folders[name]}: move the folder back, or link the old path to it" for name, folder in moved.items()),
            *(f"branches: workspace {name} has no folder at {folders[name]}: if that folder was deleted, forget the workspace" for name in ("deeper", "deleted")),
            f"branches: jj cannot open the workspace in {deeper}, whose `.jj/repo` names no repository: it can be one that has no folder",
        }
        assert (moved["renamed"] / "renamed.txt").exists() and (deeper / "deeper.txt").exists() and moved["nested"].is_dir()
        assert all(name in r.jj("workspace", "list") for name in names)
    folders["renamed"].symlink_to(moved["renamed"])
    assert not any(f"workspace {name}" in r.run().stderr for name in moved)


def test_a_folder_it_cannot_read_is_not_called_missing(repository: Repository) -> None:
    r = repository
    closed = r.workspace("closed")
    r.workspace("open")
    closed.chmod(0o000)
    try:
        done = r.run()
    finally:
        closed.chmod(0o700)
    assert done.returncode == 0 and "| open |" in done.stdout and "| closed |" in done.stdout, done.stderr
    assert done.stderr == f"branches: cannot look for workspace closed in {closed}: Permission denied (os error 13)\n"


def test_moved_workspaces_can_share_a_working_copy_commit(repository: Repository) -> None:
    r = repository
    left = r.workspace("left")
    right = r.workspace("right")
    r.jj("edit", "left@", at=right)
    assert r.commit("left@") == r.commit("right@")
    left_moved = left.rename(r.path("left-moved"))
    right_moved = right.rename(r.path("right-moved"))
    done = r.run()
    assert done.returncode == 0, done.stderr
    assert f"workspace left is in {left_moved}, but jj records {left}:" in done.stderr
    assert f"workspace right is in {right_moved}, but jj records {right}:" in done.stderr


def test_moved_workspace_with_a_copy_reports_both_folders(repository: Repository) -> None:
    r = repository
    recorded = r.workspace("feature")
    backup = r.path("backup")
    moved = recorded.rename(r.path("feature-moved"))
    shutil.copytree(moved, backup, symlinks=True)
    done = r.run()
    assert done.returncode == 0, done.stderr
    assert f"several folders claim workspace feature; jj records {recorded}:\n  {backup}\n  {moved}\n" in done.stderr
    assert "move the folder back" not in done.stderr


def test_cannot_open_one_moved_folder_but_still_lists_all_workspaces(repository: Repository) -> None:
    r = repository
    broken = r.workspace("broken").rename(r.path("broken-moved"))
    healthy = r.workspace("healthy")
    moved = healthy.rename(r.path("healthy-moved"))
    jj_binary = shutil.which("jj", path=r.env["PATH"])
    assert jj_binary is not None
    r.env.update({"REAL_JJ": jj_binary, "BROKEN_WORKSPACE": str(broken)})
    wrapper = r.tools / "jj"
    wrapper.write_text(
        '#!/bin/sh\n'
        'if [ "$2 $3 $4 $5" = "--repository $BROKEN_WORKSPACE workspace list" ]; then exit 17; fi\n'
        'exec "$REAL_JJ" "$@"\n'
    )
    wrapper.chmod(0o755)
    done = r.run()
    assert done.returncode == 0, done.stderr
    assert f"cannot identify the workspace in {broken}: kit: `jj workspace list` exited 17" in done.stderr
    assert f"workspace healthy is in {moved}, but jj records {healthy}:" in done.stderr
    assert r.statuses() == {"broken": "empty", "healthy": "empty"}


def test_a_workspace_replaced_during_the_run_stays(repository: Repository) -> None:
    r = repository
    workspace = r.workspace("done", work="work")
    r.pull_requests({"done": "CLOSED"})
    gh = (r.tools / "gh").read_text()
    (r.tools / "gh").write_text(gh.replace("#!/bin/sh\n", f"#!/bin/sh\ntouch -m -d 2100-01-01 '{workspace}/.jj/repo'\n"))
    assert "kept done: its row in branches.tsv is older than the workspace\n" in r.run("--prune").stderr
    assert workspace.is_dir() and "done" in r.jj("workspace", "list")


def test_prune_keeps_swapped_workspace_folders_even_with_the_same_head(repository: Repository) -> None:
    r = repository
    left = r.workspace("left", work="work")
    right = r.workspace("right")
    r.jj("edit", "left@", at=right)
    assert r.commit("left@") == r.commit("right@")
    r.pull_requests({"left": "CLOSED"})
    temporary = left.rename(r.path("temporary"))
    right.rename(left)
    temporary.rename(right)
    assert r.statuses("--prune") == {"left": "closed, kept", "right": "closed, kept"}
    assert left.is_dir() and right.is_dir()
    assert all(name in r.jj("workspace", "list") for name in ("left", "right"))


def test_a_landed_workspace_that_edits_mains_own_commit_stays(repository: Repository) -> None:
    r = repository
    workspace = r.workspace("in-place", work="work")
    r.pull_requests({"in-place": "MERGED"})
    r.jj("bookmark", "set", "main", "-r", '"in-place"@-')
    (r.root / "branches.tsv").write_text(f"in-place\t{time.strftime('%Y-%m-%dT%H:%M:%S')}\towner\t{r.base}\tpurpose\n")
    r.jj("edit", "main", at=workspace)
    (workspace / "in-place.txt").write_text("an edit to a tracked file on main\n")
    assert "kept in-place: an uncommitted edit\n" in r.run("--prune").stderr
    assert workspace.is_dir()


def test_without_github_statuses_come_from_history(repository: Repository) -> None:
    r = repository
    r.workspace("feature", work="work")
    (r.tools / "gh").write_text("#!/bin/sh\necho 'not logged in' >&2\nexit 4\n")
    done = r.run("--prune")
    assert done.returncode == 0 and "not logged in" in done.stderr and "| active |" in done.stdout


def test_a_run_inside_a_workspace_lists_the_whole_repository(repository: Repository) -> None:
    inside = repository.workspace("inside")
    repository.workspace("other", work="work")
    # an unlogged workspace is listed with the time of the run, so two runs could differ
    (repository.root / "branches.tsv").write_text("".join(f"{name}\t2099-01-01T00:00:00\towner\t{repository.base}\tpurpose\n" for name in ("inside", "other")))
    assert repository.run(at=inside).stdout == repository.run().stdout
    assert set(repository.statuses()) == {"inside", "other"}


def forgotten(r: Repository, folder: Path, name: str) -> Path:
    """Forget the workspace `name` and leave its folder."""
    r.jj("workspace", "forget", name)
    assert folder.is_dir()
    return folder


def test_a_prune_deletes_a_forgotten_folder_whose_files_are_all_in_commits(repository: Repository, sessions: Inboxes) -> None:
    r = repository
    r.workspace("outer", work="outer work")
    r.pull_requests({"outer": "CLOSED"})
    write(".venv/pyvenv.cfg")(r, r.workspace("alone", work="alone work"))
    forgotten(r, r.path("alone"), "alone")
    inner = forgotten(r, nest(r, "outer", "inner"), "inner")
    done = r.run("--prune", "--remind", "keeper")
    assert done.returncode == 0, done.stderr
    assert not r.path("alone").exists() and not inner.exists() and not r.path("outer").exists()
    assert sessions.heard("gardener") == sessions.heard("keeper") == []


def test_a_forgotten_folder_with_content_in_no_commit_stays_and_its_owner_hears(repository: Repository, sessions: Inboxes) -> None:
    r = repository
    r.workspace("outer", work="outer work")
    log_owners(r, outer="gardener")
    r.pull_requests({"outer": "CLOSED"})
    inner = nest(r, "outer", "inner")
    write("build/notes.txt")(r, inner)
    write("build/other.txt")(r, inner)
    forgotten(r, inner, "inner")
    assert reminded(r, sessions) == {"gardener": [f"- {inner} (made by gardener): its workspace was forgotten, and no commit holds build/notes.txt and 1 more"], "keeper": []}
    assert (inner / "build/notes.txt").is_file() and r.path("outer").is_dir()


def test_a_hidden_commit_saves_no_file_of_a_forgotten_folder(repository: Repository, sessions: Inboxes) -> None:
    """jj's cleanup can delete the files of an abandoned commit."""
    r = repository
    folder = r.workspace("dropped", work="dropped work")
    dropped = r.commit("dropped@-")
    forgotten(r, folder, "dropped")
    r.jj("abandon", dropped)
    assert reminded(r, sessions)["keeper"] == [f"- {folder} (made by unlogged): its workspace was forgotten, and no commit holds dropped.txt"]


def test_a_forgotten_folder_in_use_stays(repository: Repository, sessions: Inboxes) -> None:
    r = repository
    outer = r.workspace("outer", work="outer work")
    inner = nest(r, "outer", "inner", when=())
    forgotten(r, outer, "outer")
    busy = forgotten(r, r.workspace("busy", work="busy work"), "busy")
    with subprocess.Popen(["sleep", "60"], cwd=busy) as process:
        done = r.run("--prune", "--remind", "keeper")
        process.kill()
    assert f"kept {busy}, whose workspace was forgotten: a process runs in it\n" in done.stderr
    assert f"kept {outer}, whose workspace was forgotten: it holds another workspace's folder\n" in done.stderr
    assert inner.is_dir() and busy.is_dir() and sessions.heard("keeper") == []


def test_a_prune_leaves_another_repositorys_folder_alone(repository: Repository, sessions: Inboxes) -> None:
    r = repository
    r.jj("git", "init", str(r.path("clone")))
    forgotten(r, r.workspace("alone", work="alone work"), "alone")
    assert reminded(r, sessions)["keeper"] == []
    assert r.path("clone").is_dir() and not r.path("alone").exists()
