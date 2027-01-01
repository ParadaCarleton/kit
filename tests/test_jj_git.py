"""`jj-git`, the git that jj runs in a repository that several sessions share, against a real remote."""

import subprocess
from pathlib import Path

import pytest
from conftest import LINKS, Repository


class Shared(Repository):
    """A repository with a bare remote `github` that holds `dev` and `topic`, each one commit past `main`."""

    def __init__(self, folder: Path, *, guarded: bool) -> None:
        super().__init__(folder)
        self.remote = folder / "remote.git"
        subprocess.run(["git", "init", "--quiet", "--bare", str(self.remote)], check=True)
        if guarded:
            self.jj("config", "set", "--repo", "git.executable-path", str(LINKS / "jj-git"))
        self.jj("git", "remote", "add", "github", str(self.remote))
        for branch in ("dev", "topic"):
            self.point(branch, self.child("main", f"{branch} on the remote"))
            self.jj("git", "push", "--remote", "github", "-b", branch)

    def child(self, parent: str, message: str) -> str:
        """A new commit on `parent`, which changes a file of its own."""
        self.jj("new", parent)
        (self.root / message).write_text(message)
        self.jj("commit", "-m", message)
        return self.commit("@-")

    def point(self, branch: str, commit: str) -> None:
        self.jj("bookmark", "set", branch, "-r", commit, "--allow-backwards")

    def push(self, *branches: str) -> subprocess.CompletedProcess[str]:
        flags = [word for branch in branches for word in ("-b", branch)]
        return subprocess.run(["jj", "git", "push", "--remote", "github", *flags], cwd=self.root, env=self.env, capture_output=True, text=True, check=False)

    def remote_commit(self, branch: str) -> str:
        return subprocess.run(["git", "--git-dir", str(self.remote), "rev-parse", "--verify", "--quiet", branch], capture_output=True, text=True, check=False).stdout.strip()


@pytest.fixture
def shared(tmp_path: Path) -> Shared:
    return Shared(tmp_path, guarded=True)


def test_plain_jj_drops_a_landed_commit(tmp_path: Path) -> None:
    """The fault that `jj-git` exists for: jj's record of the remote is current, so its push replaces the landed commit."""
    shared = Shared(tmp_path, guarded=False)
    sideways = shared.child("main", "another session's work")
    shared.point("dev", sideways)
    assert shared.push("dev").returncode == 0
    assert shared.remote_commit("dev") == sideways


def test_a_push_cannot_drop_a_landed_commit(shared: Shared) -> None:
    landed = shared.remote_commit("dev")
    shared.point("dev", shared.child("main", "another session's work"))
    push = shared.push("dev")
    assert push.returncode != 0
    assert "non-fast-forward" in push.stderr
    assert shared.remote_commit("dev") == landed


def test_a_push_adds_commits_to_a_landing_branch(shared: Shared) -> None:
    added = shared.child("dev", "more work")
    shared.point("dev", added)
    assert shared.push("dev").returncode == 0
    assert shared.remote_commit("dev") == added


def test_a_push_creates_a_landing_branch(shared: Shared) -> None:
    assert shared.push("main").returncode == 0
    assert shared.remote_commit("main") == shared.base


def test_a_push_cannot_delete_a_landing_branch(shared: Shared) -> None:
    landed = shared.remote_commit("dev")
    shared.jj("bookmark", "delete", "dev")
    push = shared.push("dev")
    assert push.returncode != 0
    assert "would delete refs/heads/dev" in push.stderr
    assert shared.remote_commit("dev") == landed


def test_other_branches_may_be_rewritten_and_deleted(shared: Shared) -> None:
    rewritten = shared.child("main", "the topic again")
    shared.point("topic", rewritten)
    assert shared.push("topic").returncode == 0
    assert shared.remote_commit("topic") == rewritten
    shared.jj("bookmark", "delete", "topic")
    assert shared.push("topic").returncode == 0
    assert shared.remote_commit("topic") == ""


def test_a_refused_branch_does_not_hold_back_another(shared: Shared) -> None:
    landed, rewritten = shared.remote_commit("dev"), shared.child("main", "the topic again")
    shared.point("dev", rewritten)
    shared.point("topic", rewritten)
    assert shared.push("dev", "topic").returncode != 0
    assert (shared.remote_commit("dev"), shared.remote_commit("topic")) == (landed, rewritten)


def test_a_fetch_passes_through(shared: Shared, tmp_path: Path) -> None:
    clone = tmp_path / "clone"
    git = ["git", "-c", "user.name=tester", "-c", "user.email=tester@example.com"]
    subprocess.run([*git, "clone", "--quiet", "--branch", "dev", str(shared.remote), str(clone)], check=True)
    subprocess.run([*git, "commit", "--quiet", "--allow-empty", "-m", "a merge lands"], cwd=clone, check=True)
    subprocess.run([*git, "push", "--quiet", "origin", "dev"], cwd=clone, check=True)
    shared.jj("git", "fetch", "--remote", "github")
    assert shared.commit("dev@github") == shared.remote_commit("dev")
