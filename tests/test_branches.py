"""Tests for `branches` against real jj repositories and a stub `gh`. A prune deletes workspaces, so each case checks what is left."""

import json
import os
import re
import shutil
import subprocess
import time
from collections.abc import Callable
from pathlib import Path

import pytest

SCRIPT = Path(os.environ.get("BRANCHES", Path(__file__).resolve().parents[1] / "target/links/branches"))
IGNORED = ".worktrees/\n.venv\nbuild/\n.claude/chats\n.codex/.hooks.json.backup-*\n"


class Repository:
    """A jj repository with `main` on one commit, and workspaces in `.worktrees/`."""

    def __init__(self, folder: Path) -> None:
        self.root = folder / "repository"
        self.tools = folder / "tools"
        self.settings = folder / "jj.toml"
        for path in (self.root / ".worktrees", self.tools):
            path.mkdir(parents=True)
        self.settings.write_text("")
        self.env = {**os.environ, "PATH": f"{self.tools}:{os.environ['PATH']}", "JJ_USER": "tester", "JJ_EMAIL": "tester@example.com", "JJ_CONFIG": str(self.settings)}
        self.pull_requests({})
        self.jj("git", "init")
        (self.root / ".gitignore").write_text(IGNORED)
        self.jj("commit", "-m", "base")
        self.jj("bookmark", "create", "main", "-r", "@-")
        self.base = self.commit("main")

    def jj(self, *words: str, at: Path | None = None) -> str:
        return subprocess.run(["jj", *words], cwd=at or self.root, env=self.env, capture_output=True, text=True, check=True).stdout

    def commit(self, revision: str) -> str:
        return self.jj("log", "--no-graph", "-r", revision, "-T", "commit_id").strip()

    def path(self, name: str) -> Path:
        return self.root / ".worktrees" / name

    def workspace(self, name: str, *, revision: str = "main", work: str | None = None, content: str | None = None) -> Path:
        """A workspace on `revision`, with one commit described `work` when given."""
        self.jj("workspace", "add", "--name", name, "-r", revision, str(self.path(name)))
        if work is not None:
            (self.path(name) / f"{name}.txt").write_text(content or f"{name}\n")
            self.jj("commit", "-m", work, at=self.path(name))
        return self.path(name)

    def pull_requests(self, states: dict[str, str]) -> None:
        """Let `gh` list a PR to main at the head of each workspace, in this state."""
        listing = [{"headRefOid": self.commit(f'"{name}"@-'), "baseRefName": "main", "number": number, "state": state} for number, (name, state) in enumerate(states.items())]
        (self.tools / "listing.json").write_text(json.dumps(listing))
        for request in listing:
            (self.tools / f"pr-{request['number']}.json").write_text(json.dumps(request))
        (self.tools / "gh").write_text(
            '#!/bin/sh\n'
            'case "$2" in\n'
            '    view) exec cat "$(dirname "$0")/pr-$3.json" ;;\n'
            '    list) exec cat "$(dirname "$0")/listing.json" ;;\n'
            'esac\n'
        )
        (self.tools / "gh").chmod(0o755)

    def run(self, *options: str, at: Path | None = None) -> subprocess.CompletedProcess[str]:
        return subprocess.run([SCRIPT, *options], cwd=at or self.root, env=self.env, capture_output=True, text=True, check=False)

    def statuses(self, *options: str) -> dict[str, str]:
        """The status that a run prints for each name; the last row of a name wins."""
        done = self.run(*options)
        assert done.returncode == 0, done.stderr
        return {fields[1]: fields[5] for fields in (re.split(r" ?\| ?", line) for line in done.stdout.splitlines()[2:])}

    def logged(self) -> list[list[str]]:
        return [line.split("\t") for line in (self.root / "branches.tsv").read_text().splitlines()]


@pytest.fixture
def repository(tmp_path: Path) -> Repository:
    return Repository(tmp_path)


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
    "a cache with its own ignore file": (write(".pytest_cache/.gitignore", "*\n"), None),
    "a hook backup": (write(".codex/.hooks.json.backup-20261030"), None),
    "an ignored link": (link_to_a_folder, None),
    "a copy of an ignored file": (copy_of_main("the main checkout's ignored file\n"), None),
    "no git folder": (no_git_folder, None),
    "an edited copy": (copy_of_main("an edited copy\n"), "untracked build/output.txt"),
    "the only copy reached through a main-checkout link": (only_copy_linked_from_main, "untracked build/output.txt"),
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


def test_a_kept_workspace_says_how_many_files_it_holds(repository: Repository) -> None:
    workspace = repository.workspace("done", work="work")
    repository.pull_requests({"done": "MERGED"})
    for name in ("one", "two", "three"):
        write(f"build/{name}")(repository, workspace)
    assert re.search(r"kept done: untracked build/(one|two|three) and 2 more\n", repository.run("--prune").stderr)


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


def test_a_prune_preserves_a_reopened_pull_request(repository: Repository) -> None:
    r = repository
    workspace = r.workspace("done", work="work")
    r.pull_requests({"done": "CLOSED"})
    view = r.tools / "pr-0.json"
    request = json.loads(view.read_text())
    request["state"] = "OPEN"
    view.write_text(json.dumps(request))

    done = r.run("--prune")
    assert done.returncode == 0, done.stderr
    assert "kept done: PR 0 changed since classification" in done.stderr
    assert workspace.is_dir() and "done" in r.jj("workspace", "list")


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


def test_a_prune_rechecks_the_workspace_creation_time_against_its_row(repository: Repository) -> None:
    r = repository
    workspace = r.workspace("done", work="old workspace")
    r.pull_requests({"done": "CLOSED"})
    r.env["RACING_POINTER"] = str(workspace / ".jj/repo")
    gh = r.tools / "gh"
    gh.write_text(gh.read_text().replace(
        "#!/bin/sh\n",
        '#!/bin/sh\nif [ "$2" = list ]; then touch -m -d 2100-01-01 "$RACING_POINTER" || exit; fi\n',
        1,
    ))

    result = r.run("--prune")
    assert result.returncode == 0, result.stderr
    assert "kept done: its ledger row predates the workspace" in result.stderr
    assert workspace.is_dir() and "done" in r.jj("workspace", "list")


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
    assert repository.run(at=inside).stdout == repository.run().stdout
    assert set(repository.statuses()) == {"inside", "other"}
