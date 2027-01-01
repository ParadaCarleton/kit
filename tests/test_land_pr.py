"""Tests for `land-pr` with real jj and Git repositories. The stub `gh` merges on the server as GitHub does."""

import os
import shutil
import subprocess
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path

import pytest

LINKS = Path(__file__).resolve().parents[1] / "target/links"
RACE = "GraphQL: Base branch was modified. Review and try the merge again. (mergePullRequest)"

GH = r"""#!/bin/sh
echo "$*" >> "$STUB/gh.log"
merge() {
  cd "$STUB/other" && "$REAL_GIT" fetch -q origin && "$REAL_GIT" switch -q -C landing "origin/$BASE" &&
    "$REAL_GIT" merge -q --no-ff -m "Merge pull request #306" "$1" && "$REAL_GIT" push -q origin "HEAD:refs/heads/$BASE"
}
case "$*" in
  "pr merge 306 --merge --match-head-commit "*)
    if [ "$(wc -l < "$STUB/lost")" -lt "$RACES" ]; then echo lost >> "$STUB/lost"; echo "$RACE" >&2; exit 1; fi
    [ "$REFUSE_MERGE" = 1 ] && { echo "GraphQL: Pull Request is still a draft" >&2; exit 1; }
    echo MERGED > "$STUB/state"
    if [ "$LATE" = 1 ]; then echo "$6" > "$STUB/pending"; else merge "$6" || exit 9; fi
    [ "$LOSE_REPLY" = 1 ] && { echo "connection reset" >&2; exit 1; } ;;
  "pr edit "*" --base "*) ;;
  *baseRefName*) echo "$TARGET" ;;
  *isCrossRepository*) echo "$CROSS_REPOSITORY" ;;
  *headRefName*) echo "$HEAD_BRANCH" ;;
  *headRefOid*) cat "$STUB/live" ;;
  *nameWithOwner*) echo Owner/name ;;
  *mergeable*)
    if [ -s "$STUB/unknown" ]; then : > "$STUB/unknown"; echo UNKNOWN; else echo "$MERGEABLE"; fi ;;
  *"--json state"*) cat "$STUB/state" ;;
  *"Claude review"*) printf '%s' "$VERDICT" ;;
  *"--json comments"*) [ "$COMMENTS_FAIL" = 1 ] && exit 1; printf '%b' "$HEADERS" ;;
  "api --method GET --paginate repos/{owner}/{repo}/pulls -f base=feature -f state=open -q .[].number") echo "$STACKED" ;;
  *) echo "unexpected: gh $*" >&2; exit 9 ;;
esac
"""

# Git ends a stalled connection only when both limits are positive.
STALL_GUARD = """case "$*" in *"git fetch"*|*push*)
  [ "${GIT_HTTP_LOW_SPEED_LIMIT:-0}" -gt 0 ] && [ "${GIT_HTTP_LOW_SPEED_TIME:-0}" -gt 0 ] || { echo "no stall limit" >&2; exit 1; } ;;
esac
"""

JJ = f"""#!/bin/sh
{STALL_GUARD}
[ "$*" = "git remote list" ] && {{ printf '%b' "$REMOTES"; exit 0; }}
exec "$REAL_JJ" "$@"
"""

GIT = f"""#!/bin/sh
{STALL_GUARD}
case "$*" in *" :refs/heads/feature")
  if [ "$PUSH_AFTER_MERGE" = 1 ]; then
    (cd "$STUB/other" && "$REAL_GIT" switch -q --detach origin/feature && "$REAL_GIT" commit -qm "late work" --allow-empty &&
      "$REAL_GIT" push -q origin HEAD:refs/heads/feature) || exit 9
  fi ;;
esac
exec "$REAL_GIT" "$@"
"""

# A late merge reaches the server while land-pr waits.
SLEEP = GH[:GH.index("case")].replace('echo "$*" >> "$STUB/gh.log"\n', "") + """
[ -f "$STUB/pending" ] && { merge "$(cat "$STUB/pending")" || exit 9; rm "$STUB/pending"; }
exit 0
"""


@dataclass
class Project:
    """A server, the checkout `other` of another session, and the jj workspace `work`, whose branch `feature` is PR 306."""

    folder: Path
    remote: str = "github"
    trunk: str = "main"
    environment: dict[str, str] = field(default_factory=dict)

    def run(self, *command: str, at: str = ".") -> str:
        return subprocess.run(command, cwd=self.folder / at, env=self.environment, check=True, capture_output=True, text=True).stdout.strip()

    def jj(self, *words: str, at: str = "work") -> str:
        return self.run("jj", *words, at=at)

    def commit(self, revision: str, at: str = "work") -> str:
        """The commit at `revision`, read without a snapshot of the working copy."""
        return self.jj("--ignore-working-copy", "log", "--no-graph", "-r", revision, "-T", "commit_id", at=at)

    def server(self, *words: str) -> str:
        return self.run("git", f"--git-dir={self.folder / 'server.git'}", *words)

    def subjects(self, branch: str = "main") -> list[str]:
        return self.server("log", "--format=%s", "--topo-order", branch).splitlines()

    def publish(self, name: str, files: dict[str, str], *, at: str = "work") -> str:
        """Commit `files` in the workspace `at` as the branch `name`, push it and return its commit."""
        for path, text in files.items():
            (self.folder / at / path).parent.mkdir(parents=True, exist_ok=True)
            (self.folder / at / path).write_text(text)
        self.jj("commit", "-m", name, at=at)
        self.jj("bookmark", "set", name, "-r", "@-", at=at)
        self.jj("git", "push", "--remote", self.remote, "-b", name, at=at)
        return self.commit(name)

    def advance(self, path: str = "other.md", branch: str = "main") -> None:
        """Push one new commit of another session with `path`."""
        self.run("git", "fetch", "-q", "origin", at="other")
        self.run("git", "switch", "-q", "-C", "advance", f"origin/{branch}", at="other")
        (self.folder / "other" / path).write_text("other\n")
        self.run("git", "add", ".", at="other")
        self.run("git", "commit", "-qm", "other", at="other")
        self.run("git", "push", "-q", "origin", f"HEAD:refs/heads/{branch}", at="other")

    def land(self, *options: str, at: str = "work", **settings: str) -> subprocess.CompletedProcess[str]:
        """Land PR 306. `settings` change what the stubs do and say."""
        stubs = self.folder / "bin"
        stubs.mkdir()
        for name, text in {"gh": GH, "jj": JJ, "git": GIT, "sleep": SLEEP}.items():
            (stubs / name).write_text(text)
            (stubs / name).chmod(0o755)
        head = self.server("rev-parse", "feature")
        for name, text in {"state": "OPEN", "lost": "", "unknown": settings.pop("UNKNOWN", ""), "live": settings.pop("LIVE", head)}.items():
            (self.folder / name).write_text(text)
        defaults = {"RACES": "0", "RACE": RACE, "TARGET": self.trunk, "BASE": self.trunk, "CROSS_REPOSITORY": "false", "HEAD_BRANCH": "feature",
                    "MERGEABLE": "MERGEABLE", "HEADERS": "Review: codex\\n", "REMOTES": f"{self.remote} https://github.com/owner/name.git\\n"}
        settings = {name: text.replace("HEAD", head[:12]) for name, text in settings.items()}
        return subprocess.run([LINKS / "land-pr", "306", *options], cwd=self.folder / at, capture_output=True, text=True, check=False,
                              env=self.environment | defaults | settings | {"PATH": f"{stubs}:{os.environ['PATH']}"})

    def asked(self, words: str) -> int:
        """How many calls of `gh` start with `words`."""
        return sum(call.startswith(words) for call in (self.folder / "gh.log").read_text().splitlines())


Start = Callable[..., Project]


@pytest.fixture
def start(tmp_path: Path) -> Start:
    def project(files: dict[str, str] | None = None, *, below: dict[str, str] | None = None, remote: str = "github", trunk: str = "main") -> Project:
        """A project whose main holds `below`, with `files` on the branch `feature`."""
        (tmp_path / "gitconfig").write_text("[user]\nname = Test\nemail = test@example.com\n[init]\ndefaultBranch = main\n")
        (tmp_path / "jj.toml").write_text('user.name = "Test"\nuser.email = "test@example.com"\n')
        environment = os.environ | {"GIT_CONFIG_GLOBAL": str(tmp_path / "gitconfig"), "GIT_CONFIG_NOSYSTEM": "1", "JJ_CONFIG": str(tmp_path / "jj.toml"),
                                    "REAL_GIT": str(shutil.which("git")), "REAL_JJ": str(shutil.which("jj")), "STUB": str(tmp_path)}
        made = Project(tmp_path, remote, trunk, environment)
        made.run("git", "init", "-q", "--bare", "server.git")
        made.run("git", "clone", "-q", "server.git", "other")
        for path, text in {"start.md": "start\n", **(below or {})}.items():
            (tmp_path / "other" / path).parent.mkdir(parents=True, exist_ok=True)
            (tmp_path / "other" / path).write_text(text)
        made.run("git", "add", ".", at="other")
        made.run("git", "commit", "-qm", "start", at="other")
        made.run("git", "push", "-q", "origin", "main", at="other")
        made.run("jj", "git", "clone", "--colocate", "--remote", remote, "server.git", "checkout")
        if trunk != "main":
            made.jj("bookmark", "create", trunk, "-r", "main", at="checkout")
            made.jj("git", "push", "--remote", remote, "-b", trunk, at="checkout")
            made.jj("config", "set", "--repo", 'revset-aliases."trunk()"', f"{trunk}@{remote}", at="checkout")
        made.jj("workspace", "add", "../work", at="checkout")
        made.publish("feature", files or {"feature.md": "feature\n"})
        return made

    return project


@pytest.mark.parametrize("trunk", ["main", "dev"])
def test_github_merges_the_reviewed_commit_itself(start: Start, trunk: str) -> None:
    project = start(trunk=trunk)
    head = project.commit("feature")
    project.advance(branch=trunk)
    done = project.land("--expect-head", head, HEADERS="a remark\\nReview: codex\\n")
    assert done.returncode == 0, done.stderr
    assert f"landed PR 306 at {head[:8]}" in done.stdout
    assert project.server("rev-parse", f"{trunk}^2") == head
    assert project.subjects(trunk) == ["Merge pull request #306", "feature", "other", "start"]
    assert trunk == "main" or project.subjects("main") == ["start"]
    assert project.server("for-each-ref", "refs/heads/feature") == "" and project.commit("present(feature)") == ""
    assert project.commit(trunk) == project.server("rev-parse", trunk)


@pytest.mark.parametrize("edit", [False, True])
def test_a_landing_rewrites_no_commit_and_moves_no_workspace(start: Start, edit: bool) -> None:
    """Regression: a landing rebased the PR, so each stacked PR conflicted with main and lost the review of its commits."""
    project = start()
    project.jj("workspace", "add", "../stacked", "-r", "feature")
    stacked = project.publish("stacked", {"stacked.md": "stacked\n"}, at="stacked")
    project.jj("workspace", "add", "../beside", "-r", "feature")
    project.advance()
    if edit:
        for name in ("work", "stacked", "beside"):
            (project.folder / name / "edit.md").write_text(f"an edit in {name}\n")
    before = {name: project.commit("@", at=name) for name in ("stacked", "beside")}
    done = project.land(STACKED="307")
    assert done.returncode == 0, done.stderr
    assert "retargeted PR 307 to main" in done.stdout and project.asked("pr edit 307 --base main") == 1
    assert project.server("rev-parse", "stacked") == project.commit("stacked") == stacked
    assert project.server("log", "--format=%s", "main..stacked") == "stacked"
    assert {name: project.commit("@", at=name) for name in before} == before
    assert project.jj("log", "--no-graph", "-r", "@-", "-T", "description") == "feature"
    assert not edit or all((project.folder / name / "edit.md").read_text() == f"an edit in {name}\n" for name in ("work", *before))


def test_a_landing_from_the_default_workspace_leaves_its_edits(start: Start) -> None:
    """Regression: a landing from the default workspace rebased the user's uncommitted edits onto main."""
    project = start()
    (project.folder / "checkout/edit.md").write_text("an edit\n")
    project.jj("status", at="checkout")
    before = project.commit("@", at="checkout")
    done = project.land(at="checkout")
    assert done.returncode == 0, done.stderr
    assert project.commit("@", at="checkout") == before and (project.folder / "checkout/edit.md").read_text() == "an edit\n"


def test_every_stacked_pr_is_retargeted(start: Start) -> None:
    project = start()
    done = project.land(STACKED="\n".join(map(str, range(307, 347))))
    assert done.returncode == 0, done.stderr
    assert project.asked("pr edit ") == 40


@pytest.mark.parametrize("races", [1, 3])
def test_a_merge_that_lost_a_race_is_tried_again(start: Start, races: int) -> None:
    project = start()
    done = project.land(RACES=str(races))
    assert done.returncode == 0, done.stderr
    assert project.asked("pr merge") == races + 1 and project.subjects()[0] == "Merge pull request #306"


@pytest.mark.parametrize(("settings", "tries"), [({"RACES": "100"}, 5), ({"REFUSE_MERGE": "1"}, 1)])
def test_a_refused_merge_changes_nothing(start: Start, settings: dict[str, str], tries: int) -> None:
    project = start()
    done = project.land(STACKED="307", **settings)
    assert done.returncode == 1 and "GitHub did not merge PR 306; nothing changed" in done.stderr
    assert project.asked("pr merge") == tries and project.asked("pr edit") == 0
    assert project.subjects() == ["start"] and project.server("for-each-ref", "refs/heads/feature")


def test_a_lost_reply_and_a_late_merge_still_land(start: Start) -> None:
    project = start()
    done = project.land(LOSE_REPLY="1", LATE="1", UNKNOWN="1")
    assert done.returncode == 0, done.stderr
    assert project.asked("pr view 306 --json mergeable") == 2
    assert project.subjects() == ["Merge pull request #306", "feature", "start"] and project.server("for-each-ref", "refs/heads/feature") == ""


def test_a_branch_that_moved_after_the_merge_is_kept(start: Start) -> None:
    project = start()
    done = project.land(PUSH_AFTER_MERGE="1")
    assert done.returncode == 1 and "PR 306 landed, but the branch feature on github is not deleted" in done.stderr
    assert project.subjects("feature")[0] == "late work" and "landed PR 306" in done.stdout


@pytest.mark.parametrize("moved", ["pull request", "branch", "bookmark"])
@pytest.mark.parametrize("validated", [False, True])
def test_a_head_that_moved_is_refused(start: Start, moved: str, validated: bool) -> None:
    project = start()
    head = project.commit("feature")
    if moved == "branch":
        project.run("git", "fetch", "-q", at="other")
        project.run("git", "switch", "-q", "--detach", "origin/feature", at="other")
        project.run("git", "commit", "-qm", "newer", "--allow-empty", at="other")
        project.run("git", "push", "-q", "origin", "HEAD:refs/heads/feature", at="other")
    if moved == "bookmark":
        project.jj("commit", "-m", "newer")
        project.jj("bookmark", "set", "feature", "-r", "@-")
    done = project.land(*(["--expect-head", head] if validated else []), LIVE="a" * 40 if moved == "pull request" else head)
    assert done.returncode == 1 and "PR 306 or its bookmark moved" in done.stderr, done.stderr
    assert project.asked("pr merge") == 0 and project.subjects() == ["start"]


@pytest.mark.parametrize(("settings", "reason"), [
    ({"MERGEABLE": "CONFLICTING"}, "GitHub reports PR 306 conflicts with dev"),
    ({"CROSS_REPOSITORY": "true"}, "PR 306 comes from a fork"),
    ({"TARGET": "main"}, "PRs land on dev now; run: gh pr edit 306 --base dev"),
    ({"TARGET": "stack-base"}, "PR 306 targets stack-base; land stack-base first"),
    ({"HEAD_BRANCH": "main"}, "PR 306 comes from main"),
    ({"HEAD_BRANCH": "dev"}, "PR 306 comes from dev"),
    ({"VERDICT": "Claude review: CHANGES NEEDED at HEAD"}, "does not say PASS"),
    ({"VERDICT": "Claude review: PASS at 0000000000"}, "does not say PASS"),
    ({"HEADERS": "a remark\\n"}, "no comment starting `Review:`"),
    ({"HEADERS": "Review:\\n"}, "no comment starting `Review:`"),
    ({"COMMENTS_FAIL": "1"}, "`gh pr view` exited 1"),
])
def test_a_failed_check_stops_before_the_merge(start: Start, settings: dict[str, str], reason: str) -> None:
    project = start(trunk="dev")
    done = project.land(**settings)
    assert done.returncode == 1 and reason in done.stderr, done.stderr
    assert project.asked("pr merge") == 0 and project.server("for-each-ref", "refs/heads/feature")


@pytest.mark.parametrize(("trunk", "landed"), [("dev", True), ("main", False)])
def test_a_claude_review_counts_on_another_trunk_than_main(start: Start, trunk: str, landed: bool) -> None:
    project = start(trunk=trunk)
    done = project.land(HEADERS="a remark\\n", VERDICT="Claude review: PASS at HEAD")
    assert (done.returncode == 0) == landed, done.stderr
    assert landed or "no comment starting `Review:`" in done.stderr


@pytest.mark.parametrize(("path", "headers", "settings", "landed"), [
    ("docs/a.md", "", 'julia = "1.13"', True),
    ("Package/src/a.jl", "", 'julia = "1.13"', False),
    ("Package/ext/a.jl", "Corset:\\n", 'julia = "1.13"', False),
    ("Package/ext/a.jl", "Corset: job 8433, 0 errors\\n", 'julia = "1.13"', True),
    ("Package/src/a.jl", "", "julia='1.14.2' # pinned patch", True),
    ("Package/src/a.jl", "", 'julia = "fork"', True),
    ("Package/src/a.jl", "", 'name = "project"', False),
])
def test_a_change_to_package_code_needs_a_corset_record_on_an_older_julia(start: Start, path: str, headers: str, settings: str, landed: bool) -> None:
    project = start({path: "changed\n"}, below={"warmd.toml": settings})
    done = project.land(HEADERS=f"Review: codex\\n{headers}")
    assert (done.returncode == 0) == landed, done.stderr
    assert landed or "no comment starting `Corset:`" in done.stderr and project.asked("pr merge") == 0


def test_a_rename_out_of_package_code_needs_a_corset_record(start: Start) -> None:
    project = start(below={"warmd.toml": 'julia = "1.13"', "Package/src/a.jl": "code\n" * 20})
    (project.folder / "work/docs").mkdir()
    (project.folder / "work/Package/src/a.jl").rename(project.folder / "work/docs/a.jl")
    project.publish("feature", {})
    done = project.land()
    assert done.returncode == 1 and "no comment starting `Corset:`" in done.stderr


def test_a_nonstring_julia_channel_is_refused(start: Start) -> None:
    done = start({"Package/src/a.jl": "changed\n"}, below={"warmd.toml": "julia = 1.14"}).land()
    assert done.returncode == 1 and "must be a channel string" in done.stderr


@pytest.mark.parametrize("url", ["https://github.com/owner/name", "git@github.com:Owner/Name.git"])
def test_a_landing_uses_the_remote_that_names_the_repository(start: Start, url: str) -> None:
    project = start(remote="origin")
    done = project.land(REMOTES=f"mirror ssh://box/name.git\\norigin {url}\\n")
    assert done.returncode == 0, done.stderr
    assert project.server("for-each-ref", "refs/heads/feature") == ""


@pytest.mark.parametrize("remotes", ["mirror ssh://box/name\\n", "github https://github.com/owner/name\\nfork git@github.com:owner/name.git\\n"])
def test_a_repository_with_no_or_two_remotes_for_github_is_refused(start: Start, remotes: str) -> None:
    project = start()
    done = project.land(REMOTES=remotes)
    assert done.returncode == 1 and "git remotes name github.com/owner/name" in done.stderr
    assert project.asked("pr") == 0


def test_land_pr_takes_only_a_pr_number(tmp_path: Path) -> None:
    done = subprocess.run([LINKS / "land-pr", "306", "feature-workspace"], capture_output=True, text=True, check=False, cwd=tmp_path)
    assert done.returncode == 64 and "Usage: kit land-pr [OPTIONS] <PR>" in done.stderr


@pytest.mark.parametrize("tool, arguments", [("land-pr", ["306"]), ("main-commit", ["edit", "added.md"])])
@pytest.mark.parametrize("stall_time", ["0", "-1", "never"])
def test_an_unusable_http_stall_time_is_refused(tmp_path: Path, tool: str, arguments: list[str], stall_time: str) -> None:
    done = subprocess.run([LINKS / tool, *arguments], capture_output=True, text=True, check=False, cwd=tmp_path,
                          env={**os.environ, "GIT_HTTP_LOW_SPEED_TIME": stall_time})
    assert done.returncode == 64 and "GIT_HTTP_LOW_SPEED_TIME must be a positive number of seconds" in done.stderr
