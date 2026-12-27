"""`rebase-onto-main` in a real jj repository: it moves the named branches, and refuses to move other work."""
import shlex
import shutil
import subprocess
from pathlib import Path

import pytest
from conftest import Repository


@pytest.fixture
def shared(repository: Repository, tmp_path: Path) -> Repository:
    """The repository with a GitHub remote, whose main is one commit ahead of the branch `mine`."""
    bare = tmp_path / "remote.git"
    subprocess.run(["git", "init", "--bare", "-q", str(bare)], check=True)
    repository.jj("git", "remote", "add", "github", str(bare))
    for tool, body in {"gh": "echo owner/project", "jj": f'[ "$*" = "git remote list" ] && echo github https://github.com/owner/project.git || exec {shutil.which("jj")} "$@"'}.items():
        (repository.tools / tool).write_text(f"#!/bin/sh\n{body}\n")
        (repository.tools / tool).chmod(0o755)
    branch(repository, "mine")
    (repository.root / "main.txt").write_text("newer\n")
    repository.jj("commit", "-m", "newer main")
    repository.jj("bookmark", "set", "main", "-r", "@-")
    repository.jj("bookmark", "track", "main", "--remote", "github")
    repository.jj("git", "push", "--remote", "github", "-b", "main")
    return repository


def branch(repository: Repository, name: str, revision: str = "main", content: str | None = None) -> Path:
    """A workspace with one commit that carries the bookmark `name`."""
    folder = repository.workspace(name, revision=revision, work=f"work of {name}", content=content)
    repository.jj("bookmark", "create", name, "-r", "@-", at=folder)
    return folder


def on_main(repository: Repository, name: str) -> bool:
    return repository.commit(f"main & ::{name}") != ""


def refused(repository: Repository, *names: str, reason: str) -> None:
    before = repository.commit("all()")
    done = repository.tool("rebase-onto-main", *names, at=repository.path("mine"))
    assert done.returncode == 1 and reason in done.stderr and "nothing moved" in done.stderr, done.stdout + done.stderr
    assert repository.commit("all()") == before


def test_it_moves_the_branch_with_its_own_and_its_reviewers_workspace(shared: Repository) -> None:
    shared.workspace("review-tooling", revision="mine", work="a fix")
    other = branch(shared, "unrelated")
    unrelated = shared.commit("unrelated")
    done = shared.tool("rebase-onto-main", "mine", at=shared.path("mine"))
    assert done.returncode == 0 and "Push: jj git push --remote='github' -b 'exact:mine'" in done.stdout, done.stdout + done.stderr
    assert on_main(shared, "mine") and (shared.path("mine") / "main.txt").exists()
    assert shared.commit("unrelated") == unrelated and other.exists()


def test_it_works_from_another_workspace(shared: Repository) -> None:
    done = shared.tool("rebase-onto-main", "mine")
    assert done.returncode == 0 and on_main(shared, "mine"), done.stdout + done.stderr


def test_it_refuses_to_move_another_workspace(shared: Repository) -> None:
    shared.workspace("theirs", revision="mine")
    refused(shared, "mine", reason="is the working copy of workspace theirs")


def test_it_lists_another_workspaces_full_name(shared: Repository) -> None:
    shared.workspace("foreign session", revision="mine")
    refused(shared, "mine", reason="is the working copy of workspace foreign session")


def test_caller_and_review_workspace_can_share_a_working_copy_commit(shared: Repository) -> None:
    operator = shared.workspace("operator", revision="mine")
    reviewer = shared.workspace("review-tooling", revision="mine")
    shared.jj("edit", "operator@", at=reviewer)
    assert shared.commit("operator@") == shared.commit("review-tooling@")
    done = shared.tool("rebase-onto-main", "mine", at=operator)
    assert done.returncode == 0 and on_main(shared, "mine"), done.stdout + done.stderr


def test_it_refuses_to_move_a_branch_that_was_not_named(shared: Repository) -> None:
    branch(shared, "stacked", revision="mine")
    refused(shared, "mine", reason="carries the branch stacked")
    refused(shared, "stacked", reason="carries the branch mine")
    done = shared.tool("rebase-onto-main", "mine", "stacked", at=shared.path("mine"))
    assert done.returncode == 0 and on_main(shared, "stacked") and shared.commit("mine & ::stacked"), done.stdout + done.stderr


def test_it_refuses_to_move_a_merge_of_the_branch(shared: Repository) -> None:
    shared.jj("new", "--no-edit", "mine", "main", "-m", "a merge tree")
    refused(shared, "mine", reason="a merge tree: merges a named branch into other work")


def test_it_refuses_to_rewrite_an_unnamed_line_of_other_work(shared: Repository) -> None:
    shared.jj("new", "--no-edit", "mine", "-m", "a detached experiment")
    refused(shared, "mine", reason="a detached experiment: ends an unnamed line of work")


def test_it_moves_a_branch_that_merged_main(shared: Repository) -> None:
    folder = shared.path("mine")
    shared.jj("new", "mine", "main", "-m", "merge main", at=folder)
    shared.jj("bookmark", "set", "mine", "-r", "@", at=folder)
    shared.jj("new", at=folder)
    done = shared.tool("rebase-onto-main", "mine", at=folder)
    assert done.returncode == 0 and on_main(shared, "mine"), done.stdout + done.stderr


def test_it_names_the_conflicts_and_the_operation_to_revert(shared: Repository) -> None:
    folder = shared.path("mine")
    (folder / "main.txt").write_text("other\n")
    shared.jj("squash", at=folder)
    before = shared.commit("mine")
    done = shared.tool("rebase-onto-main", "mine", at=folder)
    assert done.returncode == 1 and "2 commits conflict" in done.stderr and "work of mine" in done.stderr, done.stdout + done.stderr
    revert = done.stderr.split("revert this rebase: ")[1].split()
    assert revert[:3] == ["jj", "op", "revert"]
    shared.jj(*revert[1:], at=folder)
    assert shared.commit("mine") == before


def test_it_reports_conflicts_in_a_working_copy_above_a_clean_branch(shared: Repository) -> None:
    folder = shared.path("mine")
    (folder / "main.txt").write_text("uncommitted edit\n")
    done = shared.tool("rebase-onto-main", "mine", at=folder)
    assert done.returncode == 1 and "1 commits conflict" in done.stderr, done.stdout + done.stderr
    assert "Push:" not in done.stdout
    assert shared.commit("mine & conflicts()") == ""
    assert shared.commit("mine@ & conflicts()")
    revert = done.stderr.split("revert this rebase: ")[1].split()
    assert len(revert[3]) == 128
    shared.jj(*revert[1:], at=folder)
    assert (folder / "main.txt").read_text() == "uncommitted edit\n"


@pytest.mark.parametrize("name", ["missing", "main"])
def test_it_refuses_a_name_that_is_no_branch(shared: Repository, name: str) -> None:
    done = shared.tool("rebase-onto-main", name)
    assert done.returncode != 0 and name in done.stderr, done.stdout + done.stderr


def test_remote_discovery_errors_name_this_command(shared: Repository) -> None:
    (shared.tools / "gh").write_text("#!/bin/sh\necho other/project\n")
    done = shared.tool("rebase-onto-main", "mine")
    assert done.returncode == 1, done.stderr
    assert done.stderr.startswith("rebase-onto-main: 0 git remotes name github.com/other/project")


def test_a_refused_rebase_preserves_work_on_the_previous_remote_main(shared: Repository, tmp_path: Path) -> None:
    folder = shared.workspace("other-work", revision="main", work="work on previous main")
    before = shared.commit("other-work@")
    bare = tmp_path / "remote.git"
    subprocess.run(["git", f"--git-dir={bare}", "update-ref", "refs/heads/main", shared.base], check=True)
    done = shared.tool("rebase-onto-main", "missing", at=shared.path("mine"))
    assert done.returncode == 1 and "missing names no single commit" in done.stderr, done.stderr
    after = shared.jj("--ignore-working-copy", "log", "--no-graph", "-r", "other-work@", "-T", "commit_id").strip()
    assert after == before
    assert (folder / "main.txt").read_text() == "newer\n"


@pytest.mark.parametrize("change", ["bookmark moves", "bookmark appears", "workspace appears"])
def test_it_rechecks_ownership_in_the_rebase_transaction(shared: Repository, change: str) -> None:
    before = shared.commit("mine")
    shared.jj("new", "--no-edit", "main-", "-m", "replacement")
    replacement = shared.commit('description(exact:"replacement\\n")')
    command = {
        "bookmark moves": f'bookmark set mine --allow-backwards -r {replacement}',
        "bookmark appears": 'bookmark create late -r mine',
        "workspace appears": f'workspace add --name late -r mine {shlex.quote(str(shared.path("late")))}',
    }[change]
    wrapper = shared.tools / "jj"
    original = wrapper.read_text()
    executable = shutil.which("jj")
    assert executable is not None
    inject = f'if [ "$1" = rebase ]; then {shlex.quote(executable)} {command} || exit; fi\n'
    wrapper.write_text(original.replace("#!/bin/sh\n", f"#!/bin/sh\n{inject}", 1))
    done = shared.tool("rebase-onto-main", "mine", at=shared.path("mine"))
    assert done.returncode == 1 and "expected 0 revisions" in done.stderr, done.stdout + done.stderr
    assert shared.commit("mine") == (replacement if change == "bookmark moves" else before)


def test_push_hint_quotes_the_bookmark_as_a_literal_shell_word(shared: Repository) -> None:
    name = "cost$USD's"
    folder = shared.workspace("odd", revision="main-", work="odd name")
    shared.jj("bookmark", "create", f'"{name}"', "-r", "@-", at=folder)
    done = shared.tool("rebase-onto-main", name, at=folder)
    assert done.returncode == 0, done.stdout + done.stderr
    command = next(line.removeprefix("Push: ") for line in done.stdout.splitlines() if line.startswith("Push: "))
    arguments = subprocess.run(["sh", "-c", f"set -- {command}\nprintf '%s\\n' \"$@\""], check=True, capture_output=True, text=True)
    assert arguments.stdout.splitlines() == ["jj", "git", "push", "--remote=github", "-b", f"exact:{name}"]
