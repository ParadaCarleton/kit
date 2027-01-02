"""`wait-until` and `review` as sessions call them, `review` with a fake `codex` that logs each call."""
import json
import os
import shlex
import shutil
import subprocess
from pathlib import Path

import pytest

LINKS = Path(os.environ.get("TOOLS", Path(__file__).resolve().parents[1] / "target/links"))

CODEX = r"""#!/usr/bin/env python3
import json, os, pathlib, subprocess, sys
arguments = sys.argv[1:]
with open(os.environ["CALLS"], "a") as log:
    log.write(json.dumps({"cwd": os.getcwd(), "arguments": arguments}) + "\n")
count = len(open(os.environ["CALLS"]).readlines())
if os.environ.get("BROKEN"):
    sys.exit("no quota")
if "--json" in arguments:
    print('{"type":"thread.started","thread_id":"thread-1"}')
if count == 2 and os.environ.get("NO_OUTPUT_ONCE"):
    sys.exit(0)
if count == 2 and (author_path := os.environ.get("REBASE_REVIEWED_CHANGE")):
    author = pathlib.Path(author_path)
    def jj(*arguments, cwd=None):
        return subprocess.run(["jj", *arguments], cwd=cwd, check=True, text=True, stdout=subprocess.PIPE).stdout
    reviewed = jj("log", "--no-graph", "-r", "@", "-T", "commit_id", cwd=author)
    pathlib.Path("fix.py").write_text("fixed = True\n")
    jj("commit", "-m", "review(demo): fix")
    jj("new", "@-", cwd=author)
    (author / "main.py").write_text("new_main = True\n")
    jj("commit", "-m", "advanced main", cwd=author)
    jj("rebase", "-b", reviewed, "-d", "@-", cwd=author)
silent = count == 2 and os.environ.get("SILENT_ONCE")
pathlib.Path(arguments[arguments.index("-o") + 1]).write_text("" if silent else f"answer {count}")
"""


def wait(*arguments: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run([LINKS / "wait-until", *arguments], capture_output=True, text=True, timeout=20, check=False)


@pytest.mark.parametrize(("arguments", "code", "output"), [
    (["-i", "1", "--", "echo", "hi there"], 0, "hi there\n"),
    (["-i1", "--", "echo out; echo err >&2"], 0, "out\nerr\n"),
    (["-i1", "-t1", "--", "echo last; false | true"], 124, "wait-until: timed out after 1s; last output:\nlast\n"),
    (["--", "test", "-d", "/"], 0, "\n"),
])
def test_wait_until_prints_the_output_of_the_check_that_ended_it(arguments: list[str], code: int, output: str) -> None:
    done = wait(*arguments)
    assert (done.returncode, done.stdout) == (code, output), done.stderr


@pytest.mark.parametrize("interval", ["1", "0.05"])
def test_wait_until_repeats_a_failing_check(tmp_path: Path, interval: str) -> None:
    done = wait("-i", interval, "--", f"echo x >> {tmp_path}/tries; test $(wc -l < {tmp_path}/tries) = 2; echo passed")
    assert (done.returncode, done.stdout) == (0, "passed\n")


def test_wait_until_stops_at_a_check_that_cannot_run() -> None:
    assert wait("--", "no-such-command").returncode == 127


@pytest.mark.parametrize("arguments", [["! false"], ["false; code=$?"], ["bash", "-c", "true"], ["pgrep", "-f", "x"], []])
def test_wait_until_refuses_a_check_that_would_pass_at_once_or_never(arguments: list[str]) -> None:
    assert wait("--", *arguments).returncode == 2


@pytest.fixture
def repo(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    """A jj repository with one change on top of the slice `demo`, and a fake `codex` on PATH."""
    (tmp_path / "bin").mkdir()
    (tmp_path / "bin/codex").write_text(CODEX)
    (tmp_path / "bin/codex").chmod(0o755)
    (tmp_path / "jj.toml").write_text('user.name = "Test"\nuser.email = "test@example.com"\n')
    for name, value in {"HOME": tmp_path, "JJ_CONFIG": tmp_path / "jj.toml", "CALLS": tmp_path / "calls",
                        "PATH": f"{tmp_path}/bin:{os.environ['PATH']}"}.items():
        monkeypatch.setenv(name, str(value))
    repo = tmp_path / "repo"
    subprocess.run(["jj", "git", "init", str(repo)], check=True, capture_output=True)
    (repo / ".gitignore").write_text(".worktrees\n")
    (repo / ".claude/agents").mkdir(parents=True)
    (repo / ".claude/agents/demo.md").write_text("---\nname: demo\nreviewer: codex\nreviewer_model: big\n---\nOwns {everything}.\n")
    subprocess.run(["jj", "commit", "-m", "base"], cwd=repo, check=True, capture_output=True)
    (repo / "code.py").write_text("x = 1\n")
    return repo


def review(repo: Path, *arguments: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run([LINKS / "review", *arguments], cwd=repo, capture_output=True, text=True, check=False)


def calls(tmp_path: Path) -> list[dict]:
    return [json.loads(line) for line in (tmp_path / "calls").read_text().splitlines()]


def test_a_review_primes_a_session_then_asks_in_a_fix_workspace(repo: Path, tmp_path: Path) -> None:
    done = review(repo, "demo", "@")
    assert done.returncode == 0, done.stderr
    findings = Path(done.stdout.strip())
    primer, request = calls(tmp_path)
    assert primer["cwd"] == str(repo) and 'sandbox_mode="read-only"' in primer["arguments"]
    assert "Owns {everything}." in primer["arguments"][-1]
    fixes = repo / ".worktrees/review-demo"
    assert request["cwd"] == str(fixes) and request["arguments"][:2] == ["exec", "resume"] and request["arguments"][-2] == "thread-1"
    roots = next(each for each in request["arguments"] if each.startswith("sandbox_workspace_write"))
    assert json.loads(roots.split("=", 1)[1])[:2] == [str(fixes), str(repo / ".jj")]
    prompt = request["arguments"][-1]
    assert str(findings.with_suffix(".diff")) in prompt and "`::Vector{Int}`" in prompt and "review(demo): FINDING" in prompt
    assert "answer 2" in findings.read_text() and "Fix commits on" in findings.read_text() and "(none)" in findings.read_text()
    assert "+x = 1" in findings.with_suffix(".diff").read_text()
    review(repo, "demo", "@")
    assert len(calls(tmp_path)) == 3  # the session is kept, so no second primer


def test_a_git_review_reads_a_plain_diff_whatever_the_user_configured(tmp_path: Path, repo: Path) -> None:
    clone = tmp_path / "clone"
    (tmp_path / "bin/fancy").write_text("#!/bin/sh\necho side by side\n")
    (tmp_path / "bin/fancy").chmod(0o755)
    (tmp_path / ".gitconfig").write_text('[user]\nname = Test\nemail = test@example.com\n[diff]\nexternal = fancy\n[color]\ndiff = always\n')
    shutil.copytree(repo / ".claude", clone / ".claude")
    for command in (["init", "-q"], ["add", "."], ["commit", "-qm", "base"]):
        subprocess.run(["git", *command], cwd=clone, check=True, capture_output=True)
    (clone / "code.py").write_text("x = 1\n")
    for command in (["add", "."], ["commit", "-qm", "change"]):
        subprocess.run(["git", *command], cwd=clone, check=True, capture_output=True)
    done = review(clone, "demo", "HEAD~1..HEAD")
    assert done.returncode == 0, done.stderr
    assert "\n+x = 1\n" in Path(done.stdout.strip()).with_suffix(".diff").read_text()


def test_review_lists_only_its_fixes_when_the_reviewed_change_rebases(repo: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    subprocess.run(["jj", "describe", "-m", "reviewed change"], cwd=repo, check=True, capture_output=True)
    monkeypatch.setenv("REBASE_REVIEWED_CHANGE", str(repo))
    done = review(repo, "demo", "@")
    assert done.returncode == 0, done.stderr
    fixes = repo / ".worktrees/review-demo"
    ancestry = subprocess.run(["jj", "log", "--no-graph", "-r", "@- | @--", "-T", 'commit_id.short(12) ++ " " ++ description'],
                              cwd=fixes, check=True, capture_output=True, text=True)
    fix, reviewed = ancestry.stdout.splitlines()
    footer = Path(done.stdout.strip()).read_text().split("Fix commits on ", 1)[1]
    assert footer.startswith(reviewed.split()[0] + " ")
    assert footer.splitlines()[2:4] == [fix, ""]


@pytest.mark.parametrize("silent_mode", ["SILENT_ONCE", "NO_OUTPUT_ONCE"])
def test_an_empty_reply_is_asked_once_more(repo: Path, monkeypatch: pytest.MonkeyPatch, tmp_path: Path, silent_mode: str) -> None:
    monkeypatch.setenv(silent_mode, "1")
    done = review(repo, "demo", "@")
    assert done.returncode == 0 and "answer 3" in Path(done.stdout.strip()).read_text()
    assert "ended without a verdict" in calls(tmp_path)[2]["arguments"][-1]


def test_the_fix_workspace_uses_the_diff_snapshot(repo: Path, tmp_path: Path) -> None:
    jj = shutil.which("jj")
    assert jj is not None
    executable = shlex.quote(jj)
    wrapper = tmp_path / "bin/jj"
    wrapper.write_text(
        "#!/bin/sh\nset -e\n"
        'case " $* " in\n'
        '  *" diff --git "*)\n'
        f'    {executable} "$@"\n'
        '    printf "x = 2\\n" > code.py\n'
        f'    {executable} status >/dev/null\n'
        '    exit 0 ;;\n'
        'esac\n'
        f'exec {executable} "$@"\n'
    )
    wrapper.chmod(0o755)
    done = review(repo, "demo", "@")
    assert done.returncode == 0, done.stderr
    diff = Path(done.stdout.strip()).with_suffix(".diff").read_text()
    assert "+x = 1" in diff
    assert (repo / "code.py").read_text() == "x = 2\n"
    assert (repo / ".worktrees/review-demo/code.py").read_text() == "x = 1\n"


def test_a_reply_is_logged_and_show_and_reset_read_the_session(repo: Path) -> None:
    assert review(repo, "reply", "demo", "no").returncode == 2
    assert review(repo, "audit", "demo").returncode == 0
    assert review(repo, "reply", "demo", "wrong: {diff}").stdout == "answer 3\n"
    shown = review(repo, "show", "demo").stdout
    state, _, files = shown.partition("\n}\n")
    assert json.loads(state + "}") == {"reviewer": "codex", "model": "big", "session": "thread-1"}
    replies = next(Path(line) for line in files.splitlines() if line.endswith("replies.md"))
    assert "Author:\nwrong: {diff}\n\nReviewer:\nanswer 3\n" in replies.read_text()
    assert review(repo, "reset", "demo").returncode == 0
    assert review(repo, "show", "demo").stdout.startswith("{}\n")


def test_review_failures_have_their_own_exit_codes(repo: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    assert review(repo, "missing", "@").returncode == 2
    assert "empty diff" in review(repo, "demo", "root()").stderr
    assert review(repo, "demo").returncode == 2
    monkeypatch.setenv("BROKEN", "1")
    broken = review(repo, "demo", "@")
    assert broken.returncode == 3 and "no quota" in broken.stderr


def test_review_reports_a_state_file_read_error(repo: Path) -> None:
    audit = review(repo, "audit", "demo")
    assert audit.returncode == 0, audit.stderr
    state = Path(audit.stdout.strip()).with_name("session.json")
    state.unlink()
    state.mkdir()
    done = review(repo, "show", "demo")
    assert done.returncode == 2 and str(state) in done.stderr
    assert done.stdout == ""


def test_review_refuses_a_slice_outside_the_state_directory(repo: Path, tmp_path: Path) -> None:
    outside = tmp_path / "outside-state"
    done = review(repo, "show", str(outside))
    assert done.returncode == 2 and "one path component" in done.stderr
    assert not outside.exists()
