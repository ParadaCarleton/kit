"""`main-commit`: it commits and pushes the named Markdown files only, and refuses code, unchanged paths and no paths."""
import errno
import fcntl
import http.server
import os
import shlex
import shutil
import signal
import subprocess
import threading
import time
from collections.abc import Iterator
from contextlib import ExitStack, contextmanager, suppress
from pathlib import Path
from typing import NamedTuple

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "target/links/main-commit"


def run(command: list[str], cwd: Path, env: dict[str, str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(command, cwd=cwd, env=env, capture_output=True, text=True, check=False)


class Workspace(NamedTuple):
    repo: Path
    env: dict[str, str]


@pytest.fixture
def workspace(tmp_path: Path) -> Workspace:
    """A jj repo whose main holds base.md, pushed to a bare remote named github, with a private jj config."""
    config = tmp_path / "jj.toml"
    config.write_text('user.name = "Test"\nuser.email = "test@example.com"\n')
    env = {**os.environ, "JJ_CONFIG": str(config)}
    subprocess.run(["git", "init", "--bare", "-q", str(tmp_path / "remote.git")], check=True)
    repo = tmp_path / "repo"
    for command in (["jj", "git", "init", str(repo)],):
        subprocess.run(command, env=env, check=True, capture_output=True)
    (repo / "base.md").write_text("base\n")
    for command in (
        ["jj", "git", "remote", "add", "github", str(tmp_path / "remote.git")],
        ["jj", "commit", "-m", "base"],
        ["jj", "bookmark", "create", "main", "-r", "@-"],
        ["jj", "bookmark", "track", "main", "--remote", "github"],
        ["jj", "git", "push", "--remote", "github", "-b", "main"],
    ):
        assert run(command, repo, env).returncode == 0
    return Workspace(repo=repo, env=env)


def wrap(tool: str, body: str, folder: Path, env: dict[str, str]) -> dict[str, str]:
    """An environment whose `tool` runs the shell `body`; the body calls the real tool as `$TOOL`."""
    executable = shutil.which(tool, path=env["PATH"])
    assert executable is not None
    folder.mkdir(exist_ok=True)
    (folder / tool).write_text(f"#!/bin/sh\nTOOL={shlex.quote(executable)}\n{body}\n")
    (folder / tool).chmod(0o755)
    return {**env, "PATH": f"{folder}{os.pathsep}{env['PATH']}"}


def main_files(repo: Path, env: dict[str, str]) -> set[str]:
    return set(run(["jj", "file", "list", "-r", "main@github"], repo, env).stdout.splitlines())


def test_it_pushes_the_named_file_and_leaves_another_sessions_edit_uncommitted(workspace: tuple[Path, dict[str, str]]) -> None:
    """Regression: two sessions shared one workspace, and one session's commit carried the other's plan edit."""
    repo, env = workspace
    (repo / "board.md").write_text("mine\n")
    (repo / "plan.md").write_text("another session's\n")
    done = run([str(SCRIPT), "board: mine", "board.md"], repo, env)
    assert done.returncode == 0, done.stderr
    assert main_files(repo, env) == {"base.md", "board.md"}
    assert run(["jj", "diff", "--name-only"], repo, env).stdout.split() == ["plan.md"]
    assert run(["jj", "log", "-r", "@", "--no-graph", "-T", "description"], repo, env).stdout.startswith("KEEP:")


def test_git_records_the_pushed_commit_as_the_remotes_main(workspace: tuple[Path, dict[str, str]]) -> None:
    """Regression: Git kept the old `github/main`; a fetch in another workspace imported it and moved main back."""
    repo, env = workspace
    (repo / "board.md").write_text("mine\n")
    done = run([str(SCRIPT), "board: mine", "board.md"], repo, env)
    assert done.returncode == 0, done.stderr
    pushed = run(["git", "--git-dir", str(repo.parent / "remote.git"), "rev-parse", "main"], repo, env).stdout
    git_directory = run(["jj", "--ignore-working-copy", "git", "root"], repo, env).stdout.strip()
    assert run(["git", "--git-dir", git_directory, "rev-parse", "refs/remotes/github/main"], repo, env).stdout == pushed


@pytest.mark.parametrize(("arguments", "code", "message"), [
    (["only a message"], 64, "usage"),
    (["code", "script.py"], 1, "must land through a PR"),
    (["unchanged", "base.md"], 1, "no named file has a change"),
])
def test_it_refuses_and_pushes_nothing(workspace: tuple[Path, dict[str, str]], arguments: list[str], code: int, message: str) -> None:
    repo, env = workspace
    (repo / "script.py").write_text("print()\n")
    done = run([str(SCRIPT), *arguments], repo, env)
    assert (done.returncode, message in done.stderr) == (code, True), done.stderr
    assert main_files(repo, env) == {"base.md"}


def test_it_commits_the_changed_files_when_another_commit_took_one_edit(workspace: tuple[Path, dict[str, str]]) -> None:
    """Regression: another session's commit carried the board edit, and the handoff edit then stayed uncommitted."""
    repo, env = workspace
    (repo / "handoff.md").write_text("mine\n")
    done = run([str(SCRIPT), "board and handoff", "base.md", "handoff.md"], repo, env)
    assert done.returncode == 0 and "base.md has no change; skipped" in done.stderr, done.stderr
    assert main_files(repo, env) == {"base.md", "handoff.md"}


def test_it_commits_the_changed_files_when_another_commit_took_one_deletion(workspace: tuple[Path, dict[str, str]]) -> None:
    repo, env = workspace
    (repo / "base.md").unlink()
    assert run([str(SCRIPT), "delete", "base.md"], repo, env).returncode == 0
    (repo / "handoff.md").write_text("mine\n")
    done = run([str(SCRIPT), "deletion and handoff", "base.md", "handoff.md"], repo, env)
    assert done.returncode == 0 and "base.md has no change; skipped" in done.stderr, done.stderr
    assert main_files(repo, env) == {"handoff.md"}


def test_it_refuses_a_misspelled_path_beside_a_changed_file(workspace: tuple[Path, dict[str, str]]) -> None:
    repo, env = workspace
    (repo / "handoff.md").write_text("mine\n")
    done = run([str(SCRIPT), "board and handoff", "handoff.md", "baze.md"], repo, env)
    assert done.returncode == 1 and "baze.md has no change, and no commit holds it" in done.stderr, done.stderr
    assert main_files(repo, env) == {"base.md"}


def test_it_refuses_an_emptied_file(workspace: tuple[Path, dict[str, str]]) -> None:
    repo, env = workspace
    (repo / "base.md").write_text("")
    done = run([str(SCRIPT), "empty", "base.md"], repo, env)
    assert done.returncode == 1 and "base.md is empty" in done.stderr, done.stderr
    for revision in ("main", "main@github"):
        assert run(["jj", "file", "show", "-r", revision, "base.md"], repo, env).stdout == "base\n"


def test_it_refuses_a_file_emptied_during_commit(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path,
) -> None:
    repo, env = workspace
    (repo / "base.md").write_text("edited\n")
    jj = shutil.which("jj", path=env["PATH"])
    assert jj is not None
    wrapper = tmp_path / "jj"
    wrapper.write_text(
        '#!/bin/sh\n'
        'if [ "$1" = commit ]; then : > base.md; fi\n'
        f'exec {shlex.quote(jj)} "$@"\n'
    )
    wrapper.chmod(0o755)
    done = run([str(SCRIPT), "edit", "base.md"], repo, {**env, "PATH": f"{tmp_path}:{env['PATH']}"})
    assert done.returncode == 1 and "base.md is empty in local commit" in done.stderr, done.stderr
    for revision in ("main", "main@github"):
        assert run(["jj", "file", "show", "-r", revision, "base.md"], repo, env).stdout == "base\n"


def test_it_allows_deleting_a_markdown_file(workspace: tuple[Path, dict[str, str]]) -> None:
    repo, env = workspace
    (repo / "base.md").unlink()
    done = run([str(SCRIPT), "delete", "base.md"], repo, env)
    assert done.returncode == 0, done.stderr
    assert main_files(repo, env) == set()


@pytest.mark.parametrize("argument", ["glob:*.md", "notes.md"])
def test_it_requires_exact_file_paths(workspace: tuple[Path, dict[str, str]], argument: str) -> None:
    repo, env = workspace
    (repo / "base.md").write_text("")
    (repo / "notes.md").mkdir()
    (repo / "notes.md" / "nested.md").write_text("nested\n")
    done = run([str(SCRIPT), "edit", argument], repo, env)
    assert done.returncode == 1 and f"{argument} has no change" in done.stderr, done.stderr
    assert main_files(repo, env) == {"base.md"}
    assert run(["jj", "file", "show", "-r", "main@github", "base.md"], repo, env).stdout == "base\n"


def test_it_accepts_a_literal_path_with_fileset_syntax(workspace: tuple[Path, dict[str, str]]) -> None:
    repo, env = workspace
    filename = 'notes ("draft").md'
    (repo / filename).write_text("notes\n")
    done = run([str(SCRIPT), "edit", filename], repo, env)
    assert done.returncode == 0, done.stderr
    assert main_files(repo, env) == {"base.md", filename}


def test_a_markdown_symlink_is_independent_of_uncommitted_target_edits(workspace: tuple[Path, dict[str, str]]) -> None:
    repo, env = workspace
    (repo / "base.md").write_text("")
    (repo / "link.md").symlink_to("base.md")
    done = run([str(SCRIPT), "add link", "link.md"], repo, env)
    assert done.returncode == 0, done.stderr
    assert main_files(repo, env) == {"base.md", "link.md"}
    assert run(["jj", "file", "show", "-r", "main@github", "base.md"], repo, env).stdout == "base\n"
    assert (repo / "base.md").read_text() == ""


def test_jjs_main_never_leads_gits(workspace: tuple[Path, dict[str, str]], tmp_path: Path) -> None:
    """Regression: jj's `main@github` led Git's `github/main` for seconds. A jj command in another workspace imported the old
    ref, dropped the pushed commit and rewrote the shared checkout, and the next command there lost the edits on disk."""
    repo, env = workspace
    git_directory = run(["jj", "--ignore-working-copy", "git", "root"], repo, env).stdout.strip()
    jj, git = (shutil.which(tool, path=env["PATH"]) for tool in ("jj", "git"))
    assert jj is not None and git is not None
    records = tmp_path / "records"
    of_jj, of_git = ("main@github", "main"), ("refs/remotes/github/main", "refs/heads/main")
    query_jj = f"{shlex.quote(jj)} -R {shlex.quote(str(repo))} --ignore-working-copy log --no-graph -T commit_id -r"
    query_git = f"{shlex.quote(git)} --git-dir {shlex.quote(git_directory)} rev-parse"
    record = (
        'if [ -n "$NESTED" ]; then exec "$TOOL" "$@"; fi\n'
        "export NESTED=1\n"
        '"$TOOL" "$@"\n'
        "code=$?\n"
        + "".join(
            f'echo "{in_jj} $({query_jj} {in_jj}) $({query_git} {in_git})" >>{shlex.quote(str(records))}\n'
            for in_jj, in_git in zip(of_jj, of_git, strict=True)
        ) +
        "exit $code"
    )
    raced = wrap("git", record, tmp_path / "steps", wrap("jj", record, tmp_path / "steps", env))
    (repo / "added.md").write_text("edit\n")
    done = run([str(SCRIPT), "edit", "added.md"], repo, raced)
    assert done.returncode == 0, done.stderr
    steps = [line.split() for line in records.read_text().splitlines()]
    for name in of_jj:
        pairs = [(in_jj, in_git) for ref, in_jj, in_git in steps if ref == name]
        assert len({in_git for _, in_git in pairs}) == 2
        for in_jj, in_git in pairs:
            assert run(["git", "--git-dir", git_directory, "merge-base", "--is-ancestor", in_jj, in_git], repo, env).returncode == 0
        assert pairs[-1][0] == pairs[-1][1]


@pytest.mark.parametrize("ownership", ["orphan", "bookmarked", "bookmarked during cleanup", "abandoned during cleanup", "immutable leftover", "cleanup fails"])
def test_it_recovers_an_edit_only_from_an_unowned_divergent_copy(
    workspace: Workspace, tmp_path: Path, ownership: str,
) -> None:
    """Regression: another workspace rewrote the checkout's commit, and jj moved the edits on disk to a divergent copy."""
    repo = workspace.repo
    env = workspace.env
    other = tmp_path / "other"
    assert run(["jj", "workspace", "add", "--name", "other", "-r", "main", str(other)], repo, env).returncode == 0
    checkout = run(["jj", "log", "-r", "@", "--no-graph", "-T", "change_id"], repo, env).stdout
    (repo / "board.md").write_text("mine\n")
    (repo / "plan.md").write_text("another session's\n")
    assert run(["jj", "describe", "-r", checkout, "-m", "rewritten"], other, env).returncode == 0
    run(["jj", "workspace", "update-stale"], repo, env)
    assert not (repo / "board.md").exists()
    if ownership == "bookmarked":
        copy = f"exactly(change_id({checkout}) ~ @, 1)"
        assert run(["jj", "bookmark", "create", "keep-copy", "-r", copy], repo, env).returncode == 0
    if ownership == "immutable leftover":
        with Path(env["JJ_CONFIG"]).open("a") as config:
            config.write('\n[revset-aliases]\n"immutable_heads()" = \'builtin_immutable_heads() | (files("plan.md") ~ files("board.md"))\'\n')
    tool_env = env
    if ownership.endswith("during cleanup"):
        leftover = shlex.quote(f"exactly(change_id({checkout}) ~ ::main, 1)")
        command = "bookmark create keep-copy" if ownership.startswith("bookmarked") else "abandon"
        race = f'if [ "$2" = metaedit ]; then "$TOOL" --ignore-working-copy {command} -r {leftover} || exit; fi\nexec "$TOOL" "$@"'
        tool_env = wrap("jj", race, tmp_path / "race", env)
    if ownership == "cleanup fails":
        fail_metaedit = 'if [ "$2" = metaedit ]; then exit 7; fi\nexec "$TOOL" "$@"'
        tool_env = wrap("jj", fail_metaedit, tmp_path / "failing", env)
    done = run([str(SCRIPT), "board: mine", "board.md"], repo, tool_env)
    if ownership == "bookmarked":
        assert done.returncode == 1, done.stderr
        assert "Could not recover edits" in done.stderr.splitlines()[-1]
        assert run(["jj", "file", "show", "-r", "keep-copy", "board.md"], repo, env).stdout == "mine\n"
        assert main_files(repo, env) == {"base.md"}
        return
    assert main_files(repo, env) == {"base.md", "board.md"}
    if ownership == "cleanup fails":
        landed = run(["jj", "log", "-r", "main@github", "--no-graph", "-T", "commit_id"], repo, env)
        landed.check_returncode()
        assert done.returncode == 7 and "kit: `jj metaedit` exited 7" in done.stderr, done.stderr
        last_line = done.stderr.splitlines()[-1]
        assert f"Commit {landed.stdout} reached main" in last_line
        assert "jj log -r 'divergent()'" in last_line
        return
    if ownership.endswith("during cleanup"):
        assert done.returncode != 0 and "reached main" in done.stderr.splitlines()[-1], done.stderr
        assert "under a new change id" not in done.stderr
        if ownership.startswith("bookmarked"):
            assert run(["jj", "log", "-r", "keep-copy", "--no-graph", "-T", "change_id"], repo, env).stdout == checkout
            assert run(["jj", "file", "show", "-r", "keep-copy", "plan.md"], repo, env).stdout == "another session's\n"
        else:
            assert not run(["jj", "log", "-r", 'files("plan.md")', "--no-graph", "-T", "commit_id"], repo, env).stdout
        return
    assert done.returncode == 0, done.stderr
    assert "recovering edits from" in done.stderr
    if ownership == "immutable leftover":
        copy = f"exactly(change_id({checkout}) ~ ::main, 1)"
        assert run(["jj", "file", "show", "-r", copy, "plan.md"], repo, env).stdout == "another session's\n"
        assert "under a new change id" not in done.stderr
        return
    divergent = run(["jj", "log", "-r", "divergent()", "--no-graph", "-T", "commit_id"], repo, env)
    assert divergent.returncode == 0 and divergent.stdout == "", divergent.stderr
    leftover = run(["jj", "log", "-r", 'exactly(files("plan.md"), 1)', "--no-graph", "-T", "change_id"], repo, env)
    leftover.check_returncode()
    assert leftover.stdout and leftover.stdout != checkout
    changes = run(["jj", "diff", "--name-only", "-r", leftover.stdout], repo, env)
    assert changes.returncode == 0 and changes.stdout.splitlines() == ["plan.md"], changes.stderr
    plan = run(["jj", "file", "show", "-r", leftover.stdout, "plan.md"], repo, env)
    assert plan.returncode == 0 and plan.stdout == "another session's\n", plan.stderr


def test_it_asks_which_edits_to_recover_from_two_divergent_copies(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path,
) -> None:
    repo, env = workspace
    other = tmp_path / "other"
    assert run(["jj", "workspace", "add", "--name", "other", "-r", "main", str(other)], repo, env).returncode == 0
    for edit in ("first", "second"):
        checkout = run(["jj", "log", "-r", "@", "--no-graph", "-T", "commit_id"], repo, env).stdout
        (repo / "board.md").write_text(f"{edit}\n")
        assert run(["jj", "describe", "-r", checkout, "-m", f"rewritten before {edit}"], other, env).returncode == 0
        run(["jj", "workspace", "update-stale"], repo, env)
        assert not (repo / "board.md").exists()
    done = run([str(SCRIPT), "board", "board.md"], repo, env)
    assert done.returncode == 1, done.stderr
    assert "Choose which edits to recover" in done.stderr
    assert main_files(repo, env) == {"base.md"}


def test_it_refuses_a_rebase_that_leaves_a_conflict(workspace: tuple[Path, dict[str, str]], tmp_path: Path) -> None:
    """Regression: another session edited the board's lines on main, and main-commit pushed conflict markers."""
    repo, env = workspace
    other = tmp_path / "other"
    assert run(["jj", "workspace", "add", "--name", "other", "-r", "main", str(other)], repo, env).returncode == 0
    (other / "base.md").write_text("theirs\n")
    for command in (["jj", "commit", "-m", "theirs"], ["jj", "bookmark", "set", "main", "-r", "@-"], ["jj", "git", "push", "--remote", "github", "-b", "main"]):
        assert run(command, other, env).returncode == 0
    (repo / "base.md").write_text("mine\n")
    done = run([str(SCRIPT), "board: mine", "base.md"], repo, env)
    assert (done.returncode, "left a conflict in" in done.stderr) == (1, True), done.stderr
    assert run(["jj", "file", "show", "-r", "main@github", "base.md"], repo, env).stdout == "theirs\n"


def kill_running_group(process: subprocess.Popen[str]) -> None:
    """End a stuck command and its children before Popen waits for it."""
    if process.poll() is None:
        with suppress(ProcessLookupError):
            os.killpg(process.pid, signal.SIGKILL)


def test_two_runs_in_one_workspace_both_land(workspace: tuple[Path, dict[str, str]], tmp_path: Path) -> None:
    """Regression: a second run rebased the shared working copy while the first had not yet moved main, and lost a commit."""
    repo, env = workspace
    (repo / "first.md").write_text("first\n")
    (repo / "second.md").write_text("second\n")
    paused, release = tmp_path / "paused", tmp_path / "release"
    pause = (
        'case " $* " in *" push "*)\n'
        f"    : > {shlex.quote(str(paused))}\n"
        f"    until [ -e {shlex.quote(str(release))} ]; do sleep 0.05; done ;;\n"
        "esac\n"
        'exec "$TOOL" "$@"'
    )
    slow_env = wrap("git", pause, tmp_path / "slow", env)
    with ExitStack() as cleanup:
        first = cleanup.enter_context(subprocess.Popen(
            [str(SCRIPT), "first", "first.md"], cwd=repo, env=slow_env,
            stderr=subprocess.PIPE, text=True, process_group=0,
        ))
        cleanup.callback(kill_running_group, first)
        deadline = time.monotonic() + 60
        while not paused.exists():
            assert first.poll() is None and time.monotonic() < deadline
            time.sleep(0.05)
        git_root = run(["jj", "--ignore-working-copy", "git", "root"], repo, env)
        assert git_root.returncode == 0, git_root.stderr
        with (Path(git_root.stdout.strip()) / "main-commit.lock").open("a") as lock:
            with pytest.raises(OSError) as busy:
                fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            assert busy.value.errno in (errno.EACCES, errno.EAGAIN)
        second = cleanup.enter_context(subprocess.Popen(
            [str(SCRIPT), "second", "second.md"], cwd=repo, env=env,
            stderr=subprocess.PIPE, text=True, process_group=0,
        ))
        cleanup.callback(kill_running_group, second)
        release.touch()
        _, first_errors = first.communicate(timeout=60)
        _, second_errors = second.communicate(timeout=60)
    assert (first.returncode, second.returncode) == (0, 0), first_errors + second_errors
    assert main_files(repo, env) == {"base.md", "first.md", "second.md"}


def test_a_failed_step_ends_with_a_line_that_says_so(workspace: tuple[Path, dict[str, str]], tmp_path: Path) -> None:
    repo, env = workspace
    (repo / "base.md").write_text("edited\n")
    message = "draft commit subject\nprivate draft body"
    done = run([str(SCRIPT), message, "base.md"], repo, wrap("jj", 'if [ "$1" = commit ]; then exit 3; fi\nexec "$TOOL" "$@"', tmp_path / "failing", env))
    assert done.returncode == 3, done.stderr
    assert done.stderr.splitlines()[-2:] == ["kit: `jj commit` exited 3", "main-commit: FAILED with exit 3."]
    assert all(part not in done.stderr for part in message.splitlines())


def test_a_silent_file_show_failure_names_the_command(workspace: tuple[Path, dict[str, str]], tmp_path: Path) -> None:
    repo, env = workspace
    (repo / "base.md").write_text("edited\n")
    reject_show = 'case "$*" in "--ignore-working-copy file show "*) exit 7 ;; esac\nexec "$TOOL" "$@"'
    done = run([str(SCRIPT), "edit", "base.md"], repo, wrap("jj", reject_show, tmp_path / "failing", env))
    assert done.returncode == 7, done.stderr
    assert "kit: `jj file show` exited 7" in done.stderr.splitlines()
    assert done.stderr.splitlines()[-1].startswith("main-commit: FAILED with exit 7.")
    assert run(["jj", "file", "show", "-r", "main@github", "base.md"], repo, env).stdout == "base\n"


def test_lock_timeout_names_the_lock_in_the_last_line(workspace: tuple[Path, dict[str, str]]) -> None:
    repo, env = workspace
    (repo / "added.md").write_text("edit\n")
    git_root = run(["jj", "--ignore-working-copy", "git", "root"], repo, env)
    assert git_root.returncode == 0, git_root.stderr
    lock = Path(git_root.stdout.strip()) / "main-commit.lock"
    with lock.open("a") as held:
        fcntl.lockf(held, fcntl.LOCK_EX)
        done = run([str(SCRIPT), "edit", "added.md"], repo, {**env, "MAIN_COMMIT_LOCK_SECONDS": "1"})
    assert done.returncode == 2, done.stderr
    assert done.stderr.splitlines()[-1] == f"main-commit: FAILED with exit 2. Could not acquire the repository lock at {lock}."
    assert main_files(repo, env) == {"base.md"}


def test_a_rejected_push_recovers_the_edits_under_the_repository_lock(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path,
) -> None:
    repo, env = workspace
    git_root = run(["jj", "--ignore-working-copy", "git", "root"], repo, env)
    assert git_root.returncode == 0, git_root.stderr
    lock_path = Path(git_root.stdout.strip()) / "main-commit.lock"
    probe = """import errno, fcntl, sys
with open(sys.argv[1], 'a') as lock:
    try:
        fcntl.lockf(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError as error:
        if error.errno not in (errno.EACCES, errno.EAGAIN):
            raise
    else:
        sys.exit('main-commit released the lock before recovery')
"""
    verify_lock = (
        f'if [ "$1" = squash ]; then python3 -c {shlex.quote(probe)} {shlex.quote(str(lock_path))} || exit; fi\n'
        'exec "$TOOL" "$@"'
    )
    reject_push = 'if [ "$2" = push ]; then exit 1; fi\nexec "$TOOL" "$@"'
    wrapped = wrap("git", reject_push, tmp_path / "git-wrapper", env)
    wrapped = wrap("jj", verify_lock, tmp_path / "jj-wrapper", wrapped)
    (repo / "added.md").write_text("edit\n")
    done = run([str(SCRIPT), "edit", "added.md"], repo, wrapped)
    assert done.returncode == 1, done.stderr
    assert "The edits are back in the working copy; rerun." in done.stderr
    assert run(["jj", "diff", "--name-only"], repo, env).stdout.split() == ["added.md"]


@pytest.mark.parametrize("fetch_fails", [False, True], ids=["verified", "unknown"])
def test_a_push_that_lands_before_its_connection_breaks_keeps_its_commit(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path, fetch_fails: bool,
) -> None:
    repo, env = workspace
    (repo / "added.md").write_text("edit\n")
    git_directory = run(["jj", "--ignore-working-copy", "git", "root"], repo, env).stdout.strip()
    reject_fetch = (
        'case " $* " in *" fetch "*"+refs/heads/main:refs/remotes/github/main "*) exit 128 ;; esac\n'
        if fetch_fails else ""
    )
    # The remote takes the commit, and this repository's record of the remote stays old.
    land = (
        reject_fetch +
        'case " $* " in *" push "*)\n'
        '    for refspec in "$@"; do :; done\n'
        f'    "$TOOL" --git-dir {shlex.quote(str(repo.parent / "remote.git"))} fetch -q {shlex.quote(git_directory)} "$refspec"\n'
        "    exit 128 ;;\n"
        "esac\n"
        'exec "$TOOL" "$@"'
    )
    broken = wrap("git", land, tmp_path / "broken", env)
    done = run([str(SCRIPT), "edit", "added.md"], repo, broken)
    if fetch_fails:
        assert done.returncode == 128, done.stderr
        remote_head = run(["git", "--git-dir", str(repo.parent / "remote.git"), "rev-parse", "main"], repo, env).stdout.strip()
        assert f"check commit {remote_head} before retrying" in done.stderr.splitlines()[-1]
        assert run(["jj", "log", "-r", "@-", "--no-graph", "-T", "commit_id"], repo, env).stdout == remote_head
    else:
        assert done.returncode == 0, done.stderr
        assert main_files(repo, env) == {"base.md", "added.md"}


def test_a_refused_push_returns_the_edit_to_the_working_copy_and_a_rerun_lands_it(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path,
) -> None:
    """Regression: a PR that merged between the fetch and the push left local main conflicted and the edit in a stray commit."""
    repo, env = workspace
    remote, clone = repo.parent / "remote.git", tmp_path / "clone"
    author = ["-c", "user.name=Test", "-c", "user.email=test@example.com"]
    for command in (
        ["git", "clone", "-q", "-b", "main", str(remote), str(clone)],
        ["git", "-C", str(clone), *author, "commit", "-q", "--allow-empty", "-m", "merged PR"],
    ):
        assert run(command, tmp_path, env).returncode == 0
    (repo / "added.md").write_text("edit\n")
    merge = f'case " $* " in *" push "*) "$TOOL" -C {shlex.quote(str(clone))} push -q origin main ;; esac\nexec "$TOOL" "$@"'
    done = run([str(SCRIPT), "edit", "added.md"], repo, wrap("git", merge, tmp_path / "merged", env))
    assert done.returncode == 1, done.stderr
    assert "kit: `git push` exited 1" in done.stderr.splitlines()
    assert "kit: `git merge-base` exited 1" not in done.stderr.splitlines()
    assert done.stderr.splitlines()[-1] == (
        "main-commit: FAILED with exit 1. The push of main failed. The edits are back in the working copy; rerun."
    )
    assert (repo / "added.md").read_text() == "edit\n"
    assert run(["jj", "diff", "--name-only"], repo, env).stdout.split() == ["added.md"]
    assert run(["jj", "log", "-r", "bookmarks(main)", "--no-graph", "-T", 'if(conflict, "conflict")'], repo, env).stdout == ""
    done = run([str(SCRIPT), "edit", "added.md"], repo, env)
    assert done.returncode == 0, done.stderr
    assert main_files(repo, env) == {"base.md", "added.md"}


def test_push_sends_only_the_verified_commit_if_another_writer_moves_main(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path,
) -> None:
    repo, env = workspace
    (repo / "added.md").write_text("edit\n")
    jj = shutil.which("jj", path=env["PATH"])
    assert jj is not None
    executable, other = shlex.quote(jj), shlex.quote(str(tmp_path / "other"))
    race = (
        'case " $* " in *" push "*)\n'
        f"    {executable} workspace add --name other -r main {other}\n"
        f"    printf 'unpublished\\n' > {other}/racer.py\n"
        f"    {executable} -R {other} commit -m unreviewed\n"
        f"    {executable} -R {other} bookmark set main -r @- ;;\n"
        "esac\n"
        'exec "$TOOL" "$@"'
    )
    done = run([str(SCRIPT), "edit", "added.md"], repo, wrap("git", race, tmp_path / "race", env))
    assert done.returncode == 1, done.stderr
    assert done.stderr.splitlines()[-1] == (
        "main-commit: FAILED with exit 1. main is pushed. Local main holds a commit that GitHub lacks."
    )
    assert run(["git", "ls-tree", "--name-only", "main"], repo.parent / "remote.git", env).stdout.split() == ["added.md", "base.md"]


def test_it_keeps_a_local_main_that_moves_between_the_check_and_the_update(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path,
) -> None:
    repo, env = workspace
    (repo / "added.md").write_text("edit\n")
    git_directory = run(["jj", "--ignore-working-copy", "git", "root"], repo, env).stdout.strip()
    base = run(["git", "--git-dir", git_directory, "rev-parse", "refs/heads/main"], repo, env).stdout.strip()
    author = "-c user.name=Test -c user.email=test@example.com"
    in_repository = f'"$TOOL" --git-dir {shlex.quote(git_directory)}'
    race = (
        'case " $* " in *" update-ref "*)\n'
        f"    racer=$({in_repository} {author} commit-tree -p {base} -m racer {base}^{{tree}})\n"
        f'    echo "$racer" >{shlex.quote(str(tmp_path / "racer"))}\n'
        f'    {in_repository} update-ref refs/heads/main "$racer" ;;\n'
        "esac\n"
        'exec "$TOOL" "$@"'
    )
    done = run([str(SCRIPT), "edit", "added.md"], repo, wrap("git", race, tmp_path / "race", env))
    assert done.returncode == 1, done.stderr
    assert done.stderr.splitlines()[-1] == (
        "main-commit: FAILED with exit 1. main is pushed. Another command moved local main during the run."
    )
    moved = run(["git", "--git-dir", git_directory, "rev-parse", "refs/heads/main"], repo, env).stdout
    assert moved == (tmp_path / "racer").read_text()


def test_a_refused_push_does_not_restore_edits_into_a_replacement_checkout(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path,
) -> None:
    repo, env = workspace
    (repo / "added.md").write_text("edit\n")
    target_file = shlex.quote(str(tmp_path / "target"))
    race = (
        'case " $* " in *" push "*)\n'
        '    for refspec in "$@"; do :; done\n'
        f'    printf "%s\\n" "${{refspec%%:*}}" > {target_file}\n'
        '    jj new main -m replacement || exit\n'
        '    exit 3 ;;\n'
        'esac\n'
        'exec "$TOOL" "$@"'
    )
    done = run([str(SCRIPT), "edit", "added.md"], repo, wrap("git", race, tmp_path / "race", env))
    assert done.returncode == 1, done.stderr
    target = (tmp_path / "target").read_text().strip()
    assert f"The edits are in commit {target}." in done.stderr.splitlines()[-1]
    assert not (repo / "added.md").exists()
    assert run(["jj", "file", "show", "-r", target, "added.md"], repo, env).stdout == "edit\n"


def test_an_extra_commit_in_the_workspace_cannot_replace_the_docs_commit(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path,
) -> None:
    repo, env = workspace
    (repo / "added.md").write_text("edit\n")
    jj = shutil.which("jj", path=env["PATH"])
    assert jj is not None
    executable = shlex.quote(jj)
    wrapper = tmp_path / "jj"
    wrapper.write_text(
        "#!/bin/sh\n"
        "set -eu\n"
        'if [ "$1" = describe ]; then\n'
        "    printf 'unpublished\\n' > racer.py\n"
        f"    {executable} commit -m unreviewed\n"
        "fi\n"
        f'exec {executable} "$@"\n'
    )
    wrapper.chmod(0o755)
    done = run([str(SCRIPT), "edit", "added.md"], repo, {**env, "PATH": f"{tmp_path}{os.pathsep}{env['PATH']}"})
    assert done.returncode == 0, done.stderr
    assert run(["jj", "file", "show", "-r", "@-", "racer.py"], repo, env).stdout == "unpublished\n"
    assert main_files(repo, env) == {"base.md", "added.md"}


def test_a_concurrent_commit_cannot_land_as_the_docs_commits_parent(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path,
) -> None:
    repo, env = workspace
    (repo / "added.md").write_text("edit\n")
    race = (
        'if [ "$1" = commit ]; then\n'
        '    printf "unreviewed\\n" > racer.py\n'
        '    "$TOOL" commit -m unreviewed -- racer.py || exit\n'
        'fi\n'
        'exec "$TOOL" "$@"'
    )
    done = run([str(SCRIPT), "edit", "added.md"], repo, wrap("jj", race, tmp_path / "race", env))
    assert done.returncode == 1, done.stderr
    assert "is not a direct child of fetched main" in done.stderr
    assert main_files(repo, env) == {"base.md"}
    assert run(["jj", "file", "show", "-r", "@-", "racer.py"], repo, env).stdout == "unreviewed\n"
    assert (repo / "added.md").read_text() == "edit\n"


def test_it_refuses_a_conflict_snapshotted_after_the_rebase_check(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path,
) -> None:
    repo, env = workspace
    for side in ("left", "right"):
        assert run(["jj", "new", "main"], repo, env).returncode == 0
        (repo / "base.md").write_text(f"{side}\n")
        assert run(["jj", "commit", "-m", side], repo, env).returncode == 0
        assert run(["jj", "bookmark", "create", side, "-r", "@-"], repo, env).returncode == 0
    assert run(["jj", "new", "left", "right"], repo, env).returncode == 0
    assert run(["jj", "bookmark", "create", "conflict-fixture", "-r", "@"], repo, env).returncode == 0
    assert run(["jj", "new", "main"], repo, env).returncode == 0
    (repo / "base.md").write_text("edit\n")
    race = (
        'if [ "$1" = commit ]; then "$TOOL" restore --from conflict-fixture -- base.md || exit; fi\n'
        'exec "$TOOL" "$@"'
    )
    done = run([str(SCRIPT), "edit", "base.md"], repo, wrap("jj", race, tmp_path / "race", env))
    assert done.returncode == 1, done.stderr
    assert "has conflicts" in done.stderr
    assert run(["jj", "file", "show", "-r", "main@github", "base.md"], repo, env).stdout == "base\n"


@pytest.mark.parametrize("past_limit", [False, True], ids=["recent", "past-limit"])
def test_another_workspaces_operation_after_the_commit_does_not_stop_the_push(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path, past_limit: bool,
) -> None:
    repo, env = workspace
    (repo / "added.md").write_text("edit\n")
    jj = shutil.which("jj", path=env["PATH"])
    assert jj is not None
    executable = shlex.quote(jj)
    wrapper = tmp_path / "jj"
    hide_from_recent_log = (
        'case " $* " in\n'
        '    *" op log "*" -n "*"attributes.contains("*) exit 0 ;;\n'
        "esac\n"
    ) if past_limit else ""
    wrapper.write_text(
        "#!/bin/sh\n"
        "set -eu\n"
        'if [ "$1" = commit ]; then\n'
        f'    {executable} "$@"\n'
        f"    {executable} workspace add --name other {shlex.quote(str(tmp_path / 'other'))}\n"
        "    exit 0\n"
        "fi\n"
        f"{hide_from_recent_log}"
        f'exec {executable} "$@"\n'
    )
    wrapper.chmod(0o755)
    done = run([str(SCRIPT), "edit", "added.md"], repo, {**env, "PATH": f"{tmp_path}{os.pathsep}{env['PATH']}"})
    assert done.returncode == 0, done.stderr
    assert main_files(repo, env) == {"base.md", "added.md"}


@pytest.mark.parametrize("split", ["before-the-commit", "after-the-commit"])
def test_it_lands_beside_a_command_that_ends_at_the_same_time(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path, split: str,
) -> None:
    """Regression: jj reconciled the two operations under the arguments of the search for the commit, so the search found itself."""
    repo, env = workspace
    (repo / "added.md").write_text("edit\n")
    beside = '"$TOOL" --at-op "$OPERATION" bookmark create beside -r main || exit\n'
    steps = f'"$TOOL" bookmark create first -r main || exit\n{beside}"$TOOL" "$@"' if split == "before-the-commit" else f'"$TOOL" "$@" || exit\n{beside}'
    race = (
        'if [ "$1" = commit ]; then\n'
        '    OPERATION=$("$TOOL" op log --no-graph -n 1 -T id) || exit\n'
        f"{steps}\n"
        "    exit\n"
        "fi\n"
        'exec "$TOOL" "$@"'
    )
    done = run([str(SCRIPT), "edit", "added.md"], repo, wrap("jj", race, tmp_path / "race", env))
    assert done.returncode == 0, done.stderr
    operations = run(["jj", "op", "log", "--no-graph", "-T", 'if(parents.len() > 1, "reconciled\n")'], repo, env).stdout
    assert operations == "reconciled\n"
    assert main_files(repo, env) == {"base.md", "added.md"}
    assert (repo / "added.md").read_text() == "edit\n"


def test_a_commit_it_cannot_identify_is_shown_by_the_command_in_the_last_line(
    workspace: tuple[Path, dict[str, str]], tmp_path: Path,
) -> None:
    """Regression: the edits left the disk at the next run, and the failure did not say where they were."""
    repo, env = workspace
    (repo / "added.md").write_text("edit\n")
    others_run_beside_it = (
        'if [ "$1" = commit ]; then\n'
        '    echo racer > racer.py && "$TOOL" commit -m racer -- racer.py || exit\n'
        '    "$TOOL" "$@" || exit\n'
        '    exec "$TOOL" new main\n'
        "fi\n"
        'case " $* " in *" op log "*"attributes.contains("*) exit 0 ;; esac\n'
        'exec "$TOOL" "$@"'
    )
    done = run([str(SCRIPT), "edit", "added.md"], repo, wrap("jj", others_run_beside_it, tmp_path / "race", env))
    assert done.returncode == 1, done.stderr
    assert not (repo / "added.md").exists()
    shown = run(["sh", "-c", done.stderr.splitlines()[-1].split("show it with: ")[1]], repo, env)
    assert shown.returncode == 0, shown.stderr
    assert "    edit\n" in shown.stdout and "added.md" in shown.stdout and "racer" not in shown.stdout
    assert main_files(repo, env) == {"base.md"}


@contextmanager
def http_remote(root: Path, silent: str, reply_withheld: threading.Event) -> Iterator[str]:
    """Serve the bare repositories in `root` over HTTP. The server runs each request, and never answers a path that ends in `silent`."""
    closing = threading.Event()

    class Handler(http.server.BaseHTTPRequestHandler):
        def answer(self) -> None:
            path, _, query = self.path.partition("?")
            environment = {**os.environ, "GIT_PROJECT_ROOT": str(root), "GIT_HTTP_EXPORT_ALL": "1", "REMOTE_USER": "test",
                           "REQUEST_METHOD": self.command, "PATH_INFO": path, "QUERY_STRING": query,
                           "CONTENT_TYPE": self.headers.get("Content-Type", ""),
                           "HTTP_CONTENT_ENCODING": self.headers.get("Content-Encoding", ""),
                           "HTTP_GIT_PROTOCOL": self.headers.get("Git-Protocol", "")}
            body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            done = subprocess.run(["git", "http-backend"], input=body, env=environment, capture_output=True, check=True)
            if self.path.endswith(silent):
                reply_withheld.set()
                closing.wait()
                return
            head, _, content = done.stdout.partition(b"\r\n\r\n")
            headers = dict(line.split(": ", 1) for line in head.decode().split("\r\n"))
            self.send_response(int(headers.pop("Status", "200").split()[0]))
            for name, text in headers.items():
                self.send_header(name, text)
            self.end_headers()
            self.wfile.write(content)

        do_GET = do_POST = answer

        def log_message(self, format: str, *args: object) -> None:
            """Keep the test's output free of request lines."""

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield f"http://127.0.0.1:{server.server_port}"
    finally:
        closing.set()
        server.shutdown()
        server.server_close()


@pytest.mark.parametrize("ref_change", [
    "remote main before fetch", "remote feature before fetch", "local feature before import", "local feature before recovery",
])
def test_ref_sync_keeps_the_commits_another_session_pushed(workspace: Workspace, ref_change: str) -> None:
    """Regression: a fetch that read GitHub from before a push abandoned the pushed commit and moved the work above it."""
    repo = workspace.repo
    env = workspace.env
    other = repo.parent / "other"
    bookmark = "main" if ref_change == "remote main before fetch" else "feature"

    def jj(folder: Path, *words: str) -> str:
        done = run(["jj", *words], folder, env)
        assert done.returncode == 0, done.stderr
        return done.stdout

    base = jj(repo, "log", "--no-graph", "-r", "main", "-T", "commit_id")
    jj(repo, "workspace", "add", str(other), "-r", base)
    (other / "code.txt").write_text("old\n")
    jj(other, "describe", "-m", "work from another workspace")
    jj(other, "bookmark", "set" if bookmark == "main" else "create", bookmark, "-r", "@")
    jj(other, "git", "push", "--remote", "github", "-b", bookmark)
    remote = ["git", "--git-dir", str(repo.parent / "remote.git")]
    head = run([*remote, "rev-parse", bookmark], repo, env)
    head.check_returncode()
    before_push = head.stdout.strip()
    if bookmark == "main":
        jj(other, "new", base, "-m", "replacement main")
    (other / "code.txt").write_text("new\n")
    if bookmark == "main":
        jj(other, "commit", "-m", "replacement main")
        jj(other, "bookmark", "set", "main", "--allow-backwards", "-r", "@-")
    jj(other, "git", "push", "--remote", "github", "-b", bookmark)
    jj(other, "new", bookmark, "-m", "work on top")
    work = jj(other, "log", "--no-graph", "-r", "@ | @-", "-T", 'commit_id ++ "\\n"')
    pushed = jj(other, "log", "--no-graph", "-r", f"exactly({bookmark} & {bookmark}@github, 1)", "-T", "commit_id")
    assert pushed != before_push
    command_env = env
    if ref_change.startswith("remote "):
        assert run([*remote, "update-ref", f"refs/heads/{bookmark}", before_push], repo, env).returncode == 0
    else:
        close_push = "exit 1\n" if ref_change.endswith("recovery") else ""
        rewind = (
            f'if [ "$2" = push ]; then\n"$TOOL" "$1" update-ref refs/remotes/github/feature {shlex.quote(before_push)} || exit\n'
            f'{close_push}fi\nexec "$TOOL" "$@"'
        )
        command_env = wrap("git", rewind, repo.parent / "late-ref", env)
    if bookmark != "main":
        (repo / "added.md").write_text("edit\n")
    done = run([str(SCRIPT), "edit", "added.md"], repo, command_env)
    if bookmark == "main":
        assert done.returncode == 1 and "added.md has no change" in done.stderr, done.stderr
    elif ref_change.endswith("recovery"):
        assert done.returncode == 1 and "The edits are back in the working copy" in done.stderr, done.stderr
    else:
        assert done.returncode == 0, done.stderr
    assert jj(other, "log", "--no-graph", "-r", "@ | @-", "-T", 'commit_id ++ "\\n"') == work
    if ref_change == "remote feature before fetch":
        assert jj(other, "log", "--no-graph", "-r", "exactly(feature & feature@github, 1)", "-T", "commit_id") == pushed


@pytest.mark.parametrize(("silent", "lands"), [
    ("/git-receive-pack", True),
    ("/git-upload-pack", False),
], ids=["push", "fetch"])
def test_a_server_that_never_answers_does_not_hold_the_lock(
    workspace: tuple[Path, dict[str, str]], silent: str, lands: bool,
) -> None:
    """Regression: GitHub took a push and never answered, and every session's commit waited for 8 minutes."""
    repo, env = workspace
    remote = repo.parent / "remote.git"
    # A commit that this repository lacks makes the fetch ask for a pack.
    other = {**env, "GIT_AUTHOR_NAME": "Test", "GIT_AUTHOR_EMAIL": "test@example.com",
             "GIT_COMMITTER_NAME": "Test", "GIT_COMMITTER_EMAIL": "test@example.com"}
    newer = run(["git", "--git-dir", str(remote), "commit-tree", "main^{tree}", "-p", "main", "-m", "newer"], repo, other).stdout.strip()
    assert run(["git", "--git-dir", str(remote), "update-ref", "refs/heads/main", newer], repo, env).returncode == 0
    (repo / "added.md").write_text("edit\n")
    reply_withheld = threading.Event()
    with http_remote(repo.parent, silent, reply_withheld) as address:
        assert run(["jj", "git", "remote", "set-url", "github", f"{address}/remote.git"], repo, env).returncode == 0
        done = subprocess.run([str(SCRIPT), "edit", "added.md"], cwd=repo, env={**env, "GIT_HTTP_LOW_SPEED_TIME": "1"},
                              capture_output=True, text=True, check=False, timeout=60)
    assert reply_withheld.is_set(), done.stderr
    assert "Operation too slow" in done.stderr
    assert (done.returncode == 0) == lands, done.stderr
    assert set(run(["git", "--git-dir", str(remote), "ls-tree", "--name-only", "main"], repo, env).stdout.split()) == {"base.md"} | ({"added.md"} if lands else set())


FETCH_FAILURES = """case "$1 $2" in
"git fetch")
    echo try >> {log}
    if [ "$(wc -l < {log})" -le {failures} ]; then
        printf '%s\\n' {diagnostic} >&2
        exit {status}
    fi ;;
esac
exec "$TOOL" "$@"
"""

REJECTED_MAIN_REF = "Failed to update refs: refs/jj/remote-bookmarks/github/main"


class FetchCase(NamedTuple):
    diagnostic: str
    failures: int
    tries: int
    lands: bool
    failure_status: int = 1


@pytest.mark.parametrize(
    "scenario",
    [
        pytest.param(FetchCase(diagnostic=f"Error: {REJECTED_MAIN_REF}", failures=2, tries=3, lands=True), id="recovers"),
        pytest.param(FetchCase(diagnostic=f"Error: {REJECTED_MAIN_REF}", failures=99, tries=5, lands=False), id="exhausted"),
        pytest.param(FetchCase(diagnostic=f"\x1b[1m\x1b[38;5;1mError: \x1b[39m{REJECTED_MAIN_REF}\x1b[0m",
                               failures=1, tries=2, lands=True), id="colored"),
        pytest.param(FetchCase(diagnostic="Error: Could not connect to the remote", failures=1, tries=1, lands=False), id="connection"),
        pytest.param(FetchCase(diagnostic="remote: Failed to update refs: see service status\nError: Could not connect to the remote",
                               failures=1, tries=1, lands=False), id="remote-message"),
        pytest.param(FetchCase(diagnostic=f"Error: {REJECTED_MAIN_REF}", failures=1, tries=1, lands=False, failure_status=7), id="other-status"),
    ],
)
def test_fetch_retries_only_ref_rejections(workspace: Workspace, tmp_path: Path, scenario: FetchCase) -> None:
    repo = workspace.repo
    env = workspace.env
    (repo / "board.md").write_text("mine\n")
    log = tmp_path / "fetches"
    fetch = FETCH_FAILURES.format(log=shlex.quote(str(log)), failures=scenario.failures,
                                  diagnostic=shlex.quote(scenario.diagnostic), status=scenario.failure_status)
    wrapped = wrap("jj", fetch, tmp_path / "jj-wrapper", env)
    done = run([str(SCRIPT), "board", "board.md"], repo, wrapped)
    assert len(log.read_text().splitlines()) == scenario.tries
    assert done.returncode == (0 if scenario.lands else scenario.failure_status), done.stderr
    assert ("board.md" in main_files(repo, env)) == scenario.lands
    assert done.stderr.count(scenario.diagnostic) == min(scenario.failures, scenario.tries)


def test_fetch_retries_after_a_real_ref_lock_is_released(workspace: Workspace, tmp_path: Path) -> None:
    repo = workspace.repo
    env = workspace.env
    remote = ["git", "--git-dir", str(tmp_path / "remote.git")]
    author = env | {"GIT_AUTHOR_NAME": "Other", "GIT_AUTHOR_EMAIL": "other@example.com",
                    "GIT_COMMITTER_NAME": "Other", "GIT_COMMITTER_EMAIL": "other@example.com"}
    winner = subprocess.run([*remote, "commit-tree", "main^{tree}", "-p", "main", "-m", "other session"],
                            cwd=repo, env=author, check=True, capture_output=True, text=True).stdout.strip()
    subprocess.run([*remote, "update-ref", "refs/heads/main", winner], cwd=repo, env=env, check=True)
    git_directory = Path(run(["jj", "git", "root"], repo, env).stdout.strip())
    lock = git_directory / "refs/jj/remote-bookmarks/github/main.lock"
    lock.parent.mkdir(parents=True, exist_ok=True)
    lock.touch()
    marker = tmp_path / "released-lock"
    quoted_lock = shlex.quote(str(lock))
    release_after_fetch = f"""if [ "$1 $2" = "git fetch" ] && [ -f {quoted_lock} ]; then
    "$TOOL" "$@"
    fetch_status=$?
    mv {quoted_lock} {shlex.quote(str(marker))} || exit 9
    exit "$fetch_status"
fi
exec "$TOOL" "$@"
"""
    wrapped = wrap("jj", release_after_fetch, tmp_path / "jj-wrapper", env)
    (repo / "board.md").write_text("mine\n")
    done = run([str(SCRIPT), "board", "board.md"], repo, wrapped)
    assert done.returncode == 0, done.stderr
    assert marker.exists() and REJECTED_MAIN_REF in done.stderr
    assert run([*remote, "rev-parse", "main^"], repo, env).stdout.strip() == winner
    assert "board.md" in main_files(repo, env)


def test_fetch_passes_on_a_prompt_before_it_exits(workspace: Workspace, tmp_path: Path) -> None:
    repo = workspace.repo
    env = workspace.env
    (repo / "board.md").write_text("mine\n")
    diagnostics = tmp_path / "stderr"
    wait_for_prompt = f"""if [ "$1 $2" = "git fetch" ]; then
    printf '%s' 'Fetch prompt' >&2
    for attempt in 1 2 3 4 5; do
        case "$(cat {shlex.quote(str(diagnostics))})" in
            *"Fetch prompt"*) exec "$TOOL" "$@" ;;
        esac
        sleep 1
    done
    exit 9
fi
exec "$TOOL" "$@"
"""
    wrapped = wrap("jj", wait_for_prompt, tmp_path / "jj-wrapper", env)
    with diagnostics.open("w") as stderr:
        done = subprocess.run([str(SCRIPT), "board", "board.md"], cwd=repo, env=wrapped,
                              stdout=subprocess.PIPE, stderr=stderr, text=True, timeout=30, check=False)
    assert done.returncode == 0, diagnostics.read_text()
    assert "board.md" in main_files(repo, env)
