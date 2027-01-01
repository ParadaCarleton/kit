"""The tools in a repository that sets `dev` as the branch that PRs land on, one commit ahead of main."""

import shutil
import subprocess
from pathlib import Path

import pytest
from conftest import Repository


@pytest.fixture
def ahead(repository: Repository, tmp_path: Path) -> Repository:
    """The branch `mine` starts at main; `dev` then takes one more commit."""
    bare = tmp_path / "remote.git"
    subprocess.run(["git", "init", "--bare", "-q", str(bare)], check=True)
    repository.jj("git", "remote", "add", "github", str(bare))
    repository.workspace("mine", work="work of mine")
    repository.jj("bookmark", "create", "mine", "-r", "@-", at=repository.path("mine"))
    (repository.root / "newer.md").write_text("newer\n")
    repository.jj("commit", "-m", "newer dev")
    repository.jj("bookmark", "create", "dev", "-r", "@-")
    for name in ("main", "dev"):
        repository.jj("bookmark", "track", name, "--remote", "github")
        repository.jj("git", "push", "--remote", "github", "-b", name)
    repository.jj("config", "set", "--repo", 'revset-aliases."trunk()"', "dev@github")
    return repository


def test_main_commit_pushes_to_dev_and_leaves_main(ahead: Repository) -> None:
    before = ahead.commit("main@github")
    (ahead.root / "board.md").write_text("a row\n")
    done = ahead.tool("main-commit", "Board: a row", "board.md")
    assert done.returncode == 0, done.stderr
    assert "board.md" in ahead.jj("file", "list", "-r", "dev@github") and ahead.commit("dev") == ahead.commit("dev@github")
    assert ahead.commit("main@github") == ahead.commit("main") == before


def test_a_new_branch_starts_at_dev_and_reads_empty(ahead: Repository) -> None:
    done = ahead.tool("new_branch", "feature", "--owner", "tester", "--purpose", "a purpose")
    assert done.returncode == 0, done.stderr
    assert (ahead.path("feature") / "newer.md").is_file()
    assert ahead.statuses()["feature"] == "empty"


@pytest.mark.parametrize("merge", [False, True], ids=["fast-forward", "merge commit"])
def test_a_branch_landed_on_dev_reads_landed(ahead: Repository, merge: bool) -> None:
    done = ahead.tool("new_branch", "done", "--owner", "tester", "--purpose", "a purpose")
    assert done.returncode == 0, done.stderr
    (ahead.path("done") / "done.txt").write_text("done\n")
    ahead.jj("commit", "-m", "work of done", at=ahead.path("done"))
    if merge:
        ahead.jj("new", "--no-edit", "dev", "done@-", "-m", "Merge pull request #1")
    ahead.jj("bookmark", "set", "dev", "-r", "children(done@-) & merges()" if merge else "done@-")
    ahead.pull_requests({"done": "MERGED"})
    listing = ahead.tools / "listing.json"
    listing.write_text(listing.read_text().replace('"main"', '"dev"'))
    assert ahead.statuses() == {"mine": "active", "done": "landed"}


def test_rebase_onto_main_moves_a_branch_onto_dev(ahead: Repository) -> None:
    for tool, body in {"gh": "echo owner/project", "jj": f'[ "$*" = "git remote list" ] && echo github https://github.com/owner/project.git || exec {shutil.which("jj")} "$@"'}.items():
        (ahead.tools / tool).write_text(f"#!/bin/sh\n{body}\n")
        (ahead.tools / tool).chmod(0o755)
    done = ahead.tool("rebase-onto-main", "mine", at=ahead.path("mine"))
    assert done.returncode == 0, done.stderr
    assert ahead.commit("dev & ::mine") == ahead.commit("dev")
    for name in ("dev", "main"):
        done = ahead.tool("rebase-onto-main", name)
        assert done.returncode == 1 and "name a branch other than main and dev" in done.stderr


def test_a_fresh_workspace_on_a_main_ahead_of_dev_reads_empty(ahead: Repository) -> None:
    ahead.workspace("landed-on-main", work="work on main")
    ahead.jj("bookmark", "set", "main", "-r", "landed-on-main@-")
    ahead.pull_requests({"landed-on-main": "MERGED"})
    ahead.workspace("fresh", revision="main")
    assert ahead.statuses("--prune")["fresh"] == "empty"
    assert ahead.path("fresh").is_dir()


def test_work_landed_on_dev_still_reads_landed_after_main_takes_over(ahead: Repository) -> None:
    test_a_branch_landed_on_dev_reads_landed(ahead, merge=False)
    ahead.jj("bookmark", "set", "main", "-r", "dev")
    ahead.jj("config", "set", "--repo", 'revset-aliases."trunk()"', "main@github")
    assert ahead.statuses()["done"] == "landed"


@pytest.mark.parametrize("alias", ["dev", '"dev"@github', "present(dev@github)"])
def test_an_unreadable_setting_stops_a_commit(ahead: Repository, alias: str) -> None:
    ahead.jj("config", "set", "--repo", 'revset-aliases."trunk()"', f"'{alias}'")
    (ahead.root / "board.md").write_text("a row\n")
    done = ahead.tool("main-commit", "Board: a row", "board.md")
    assert done.returncode == 1 and "it must be NAME@REMOTE" in done.stderr
    assert "board.md" not in ahead.jj("file", "list", "-r", "main@github")
