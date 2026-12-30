"""Tests for `land-pr` with real jj and Git repositories, while other sessions push to main. `gh` and `jj git remote list` are stubs."""

import os
import shutil
import subprocess
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import Protocol

import pytest

LAND_PR = Path(__file__).resolve().parents[1] / "target/links/land-pr"

GH = """#!/bin/sh
case "$*" in
  *baseRefName*)
    if [ "$RETARGET" = 1 ] && [ "$(cat "$STUB/races")" = 1 ]; then echo stack-base; else echo "$BASE"; fi ;;
  *isCrossRepository*) echo false ;;
  *"view 307"*headRefName*) echo stacked ;;
  *headRefName*) echo "$HEAD_BRANCH" ;;
  *pulls*) if [ -f "$STUB/stacked-pr" ]; then echo 307; fi ;;
  *headRefOid*) "$REAL_GIT" --git-dir="$SERVER" rev-parse feature ;;
  *nameWithOwner*) echo owner/name ;;
  *mergeable*) echo MERGEABLE ;;
  *"--json state"*) echo MERGED ;;
  *"Claude review"*) printf '%s' "$VERDICT" ;;
  *"--json comments"*) echo "$HEADERS" ;;
esac
"""

JJ = """#!/bin/sh
case "$*" in
  "git remote list") echo "github https://github.com/owner/name.git"; exit 0 ;;
  "new "*) if [ -f "$STUB/refuse-move" ]; then exit 7; fi ;;
  "rebase -b "*)
    if [ -f "$STUB/late-stack" ]; then
      "$REAL_JJ" workspace add --name late -r feature "$STUB/late" || exit 9
      (cd "$STUB/late" && printf '%s\\n' late > late.md && "$REAL_JJ" status >/dev/null &&
        "$REAL_JJ" log --no-graph -r @ -T commit_id > "$STUB/late-head") || exit 9
    fi ;;
  "--ignore-working-copy op log --no-graph -n 1 -T id")
    if [ "$MERGE_ON_RECHECK" = 1 ] && [ "$(cat "$STUB/races")" = 1 ] && [ ! -e "$STUB/merged" ]; then
      touch "$STUB/merged" || exit 9
      (cd "$STUB/other" && "$REAL_GIT" fetch -q origin feature &&
        "$REAL_GIT" merge -q --no-ff -m "joined by another session" FETCH_HEAD && "$REAL_GIT" push -q origin main) || exit 9
      "$REAL_JJ" git fetch --remote github >&2 || exit 9
    fi ;;
esac
exec "$REAL_JJ" "$@"
"""

# Before each of the first $RACES pushes to main, another session's commit reaches main.
GIT = """#!/bin/sh
case "$*" in *:refs/heads/main)
  count=$(cat "$STUB/races")
  if [ "$count" -lt "$RACES" ]; then
    echo $((count + 1)) > "$STUB/races"
    (
      cd "$STUB/other" && "$REAL_GIT" pull -q || exit 9
      if [ "$REWRITE_MAIN" = 1 ]; then "$REAL_GIT" reset -q --hard HEAD^ || exit 9; fi
      printf '%s\\n' "${OTHER_CONTENT:-$count}" > "$OTHER_FILE" && "$REAL_GIT" add . && "$REAL_GIT" commit -qm "other $count" || exit 9
      if [ "$REWRITE_MAIN" = 1 ]; then "$REAL_GIT" push -q --force origin main; else "$REAL_GIT" push -q origin main; fi
    ) || exit 9
    if [ "$MOVE_FEATURE" = 1 ]; then
      (cd "$STUB/other" && "$REAL_GIT" fetch -q origin feature && "$REAL_GIT" switch -q --detach FETCH_HEAD &&
        "$REAL_GIT" commit -qm "new feature head" --allow-empty && "$REAL_GIT" push -q origin HEAD:refs/heads/feature) || exit 9
    fi
    if [ -f "$STUB/resting-on-retry" ]; then
      "$REAL_JJ" workspace add --name resting -r feature "$STUB/resting" || exit 9
    fi
  fi ;;
esac
exec "$REAL_GIT" "$@"
"""


@dataclass(frozen=True)
class Landing:
    run: subprocess.CompletedProcess[str]
    validated_head: str
    remote_head: str
    main_subjects: list[str]
    trunk_subjects: list[str]


class RunCommand(Protocol):
    def __call__(self, *command: str, folder: Path = ...) -> str: ...


def advance_main(run: RunCommand, folder: Path, filename: str) -> None:
    """Push one new commit with `filename` from the other checkout."""
    (folder / filename).write_text("other\n")
    run("git", "add", ".", folder=folder)
    run("git", "commit", "-qm", "other", folder=folder)
    run("git", "push", "-q", "origin", "main", folder=folder)


def land(
    tmp_path: Path, races: int, other_file: str, *, rewrite_main: bool = False, downgrade_julia: bool = False, move_feature: bool = False,
    merge_on_recheck: bool = False, retarget: bool = False, trunk: str = "main", base: str | None = None, headers: str = "Review: codex",
    verdict: str = "", head: str = "feature",     prepare: Callable[[RunCommand], None] | None = None,
) -> Landing:
    """Land a PR while `races` pushes of `other_file` win. `prepare` gets a function that runs a command in a folder, before the landing. A `trunk`
    other than main is a second branch at main, set as the branch that PRs land on. The PR targets `base`, by default the trunk."""
    git, server = str(shutil.which("git")), tmp_path / "server.git"
    config = tmp_path / "gitconfig"
    config.write_text('[user]\nname = Test\nemail = test@example.com\n[init]\ndefaultBranch = main\n')
    (tmp_path / "jj.toml").write_text('user.name = "Test"\nuser.email = "test@example.com"\n')
    stubs = tmp_path / "bin"
    stubs.mkdir()
    environment = os.environ | {"GIT_CONFIG_GLOBAL": str(config), "GIT_CONFIG_NOSYSTEM": "1", "JJ_CONFIG": str(tmp_path / "jj.toml"),
                                "REAL_GIT": git, "REAL_JJ": str(shutil.which("jj")), "SERVER": str(server), "STUB": str(tmp_path), "RACES": str(races),
                                "OTHER_FILE": other_file, "REWRITE_MAIN": "1" if rewrite_main else "0",
                                "OTHER_CONTENT": 'julia = "1.13"' if downgrade_julia else "", "MOVE_FEATURE": "1" if move_feature else "0",
                                "MERGE_ON_RECHECK": "1" if merge_on_recheck else "0", "RETARGET": "1" if retarget else "0",
                                "BASE": base or trunk, "HEADERS": headers, "HEAD_BRANCH": head}

    def run(*command: str, folder: Path = tmp_path) -> str:
        return subprocess.run(command, cwd=folder, env=environment, check=True, capture_output=True, text=True).stdout.strip()

    run(git, "init", "-q", "--bare", str(server))
    run(git, "clone", "-q", str(server), "other")
    (tmp_path / "other/start.md").write_text("start\n")
    if downgrade_julia:
        (tmp_path / "other/warmd.toml").write_text('julia = "1.14"\n')
    run(git, "add", ".", folder=tmp_path / "other")
    run(git, "commit", "-qm", "start", folder=tmp_path / "other")
    if rewrite_main:
        (tmp_path / "other/withdrawn.md").write_text("withdrawn\n")
        run(git, "add", "withdrawn.md", folder=tmp_path / "other")
        run(git, "commit", "-qm", "withdrawn", folder=tmp_path / "other")
    run(git, "push", "-q", "origin", "main", folder=tmp_path / "other")
    run("jj", "git", "clone", "--colocate", "--remote", "github", str(server), "main-checkout")
    if trunk != "main":
        run("jj", "bookmark", "create", trunk, "-r", "main", folder=tmp_path / "main-checkout")
        run("jj", "git", "push", "--remote", "github", "-b", trunk, folder=tmp_path / "main-checkout")
        run("jj", "config", "set", "--repo", 'revset-aliases."trunk()"', f"{trunk}@github", folder=tmp_path / "main-checkout")
    run("jj", "workspace", "add", "../work", folder=tmp_path / "main-checkout")
    work = tmp_path / "work"
    feature = work / ("Package/src/feature.jl" if downgrade_julia else "feature.md")
    feature.parent.mkdir(parents=True, exist_ok=True)
    feature.write_text("feature\n")
    run("jj", "commit", "-m", "feature", folder=work)
    run("jj", "bookmark", "create", "feature", "-r", "@-", folder=work)
    run("jj", "git", "push", "--remote", "github", "-b", "feature", folder=work)
    if prepare is not None:
        prepare(run)
    head_commit = run(git, f"--git-dir={server}", "rev-parse", "feature")
    for name, text in (("gh", GH), ("git", GIT), ("jj", JJ)):
        (stubs / name).write_text(text)
        (stubs / name).chmod(0o755)
    (tmp_path / "races").write_text("0")
    result = subprocess.run([str(LAND_PR), "306", "--expect-head", head_commit], cwd=work, capture_output=True, text=True, check=False,
                            env=environment | {"VERDICT": verdict.replace("HEAD", head_commit[:12]), "PATH": f"{stubs}:{os.environ['PATH']}"})
    remote_head = run(git, f"--git-dir={server}", "for-each-ref", "--format=%(objectname)", "refs/heads/feature")
    return Landing(run=result, validated_head=head_commit, remote_head=remote_head,
                   main_subjects=run(git, f"--git-dir={server}", "log", "--format=%s", "main").splitlines(),
                   trunk_subjects=run(git, f"--git-dir={server}", "log", "--format=%s", trunk).splitlines())


@pytest.mark.parametrize("races", [0, 1, 3])
def test_land_pr_rebases_again_when_another_push_reaches_main_first(tmp_path: Path, races: int) -> None:
    # Regression: one such push stopped the run after it had moved the PR's head, so a rerun with the old head failed too.
    landing = land(tmp_path, races, "other.md")
    assert landing.run.returncode == 0, landing.run.stderr
    assert landing.main_subjects == ["feature", *(f"other {count}" for count in reversed(range(races))), "start"]
    assert landing.remote_head == ""


def test_land_pr_stops_after_many_lost_races_and_names_the_new_head(tmp_path: Path) -> None:
    landing = land(tmp_path, 100, "other.md")
    assert landing.run.returncode == 1
    assert "feature" not in landing.main_subjects
    assert landing.main_subjects.count("start") == 1 and len(landing.main_subjects) == 7
    assert f"Last published {landing.remote_head}" in landing.run.stderr


def test_land_pr_stops_when_the_push_that_won_conflicts(tmp_path: Path) -> None:
    landing = land(tmp_path, 1, "feature.md")
    assert landing.run.returncode == 1
    assert "conflicts in" in landing.run.stderr
    assert landing.main_subjects == ["other 0", "start"]
    assert landing.remote_head


def test_land_pr_does_not_restore_commits_withdrawn_from_main(tmp_path: Path) -> None:
    landing = land(tmp_path, 1, "other.md", rewrite_main=True)
    assert landing.run.returncode == 1, landing.run.stderr
    assert "main on github was rewritten" in landing.run.stderr
    assert landing.main_subjects == ["other 0", "start"]
    assert landing.remote_head


def test_land_pr_checks_corset_when_the_push_that_won_downgrades_julia(tmp_path: Path) -> None:
    landing = land(tmp_path, 1, "warmd.toml", downgrade_julia=True)
    assert landing.run.returncode == 1, landing.run.stderr
    assert "no comment starting `Corset:`" in landing.run.stderr
    assert landing.main_subjects == ["other 0", "start"]
    assert landing.remote_head


def test_land_pr_does_not_report_a_stale_head_as_current(tmp_path: Path) -> None:
    landing = land(tmp_path, 1, "other.md", move_feature=True)
    assert landing.run.returncode == 1, landing.run.stderr
    assert landing.remote_head and landing.remote_head != landing.validated_head
    assert "feature moved too" in landing.run.stderr
    assert f"Last published {landing.validated_head}" in landing.run.stderr
    assert landing.main_subjects == ["other 0", "start"]


def test_land_pr_finishes_if_another_session_lands_the_commit_before_retry(tmp_path: Path) -> None:
    landing = land(tmp_path, 1, "other.md", merge_on_recheck=True)
    assert landing.run.returncode == 0, landing.run.stderr
    assert landing.main_subjects[0] == "joined by another session"
    assert sorted(landing.main_subjects[1:]) == ["feature", "other 0", "start"]
    assert "rebasing PR 306 again" not in landing.run.stdout
    assert landing.remote_head == ""


def test_land_pr_stops_retrying_if_the_pr_is_retargeted(tmp_path: Path) -> None:
    landing = land(tmp_path, 1, "other.md", retarget=True)
    assert landing.run.returncode == 1, landing.run.stderr
    assert "PR 306 targets stack-base; land stack-base first" in landing.run.stderr
    assert landing.main_subjects == ["other 0", "start"]
    assert landing.remote_head == landing.validated_head


def test_land_pr_checks_for_late_work_inside_the_rebase(tmp_path: Path) -> None:
    def prepare(run: RunCommand) -> None:
        advance_main(run, tmp_path / "other", "other.md")
        (tmp_path / "late-stack").touch()

    landing = land(tmp_path, 0, "unused.md", prepare=prepare)
    assert landing.run.returncode != 0 and "expected 0 revisions" in landing.run.stderr, landing.run.stderr
    assert landing.remote_head == landing.validated_head
    assert landing.main_subjects == ["other", "start"]
    head = subprocess.run(["jj", "--ignore-working-copy", "log", "-r", "@", "--no-graph", "-T", "commit_id"], cwd=tmp_path / "late",
                          env=os.environ | {"JJ_CONFIG": str(tmp_path / "jj.toml")}, check=True, capture_output=True, text=True)
    assert head.stdout == (tmp_path / "late-head").read_text()


def test_land_pr_preserves_an_edited_head_shared_by_two_workspaces(tmp_path: Path) -> None:
    work = tmp_path / "work"
    shared = tmp_path / "shared"
    revision = tmp_path / "shared-head"

    def prepare(run: RunCommand) -> None:
        (work / "edit.md").write_text("owned by both workspaces\n")
        run("jj", "status", folder=work)
        run("jj", "workspace", "add", "--name", "shared", str(shared), folder=work)
        run("jj", "edit", "work@", folder=shared)
        revision.write_text(run("jj", "log", "--no-graph", "-r", "@", "-T", "commit_id", folder=shared))
        advance_main(run, tmp_path / "other", "other.md")

    landing = land(tmp_path, 0, "unused.md", prepare=prepare)
    assert landing.run.returncode == 0, landing.run.stderr
    assert landing.main_subjects == ["feature", "other", "start"]
    for folder in (work, shared):
        head = subprocess.run(["jj", "--ignore-working-copy", "log", "-r", "@", "--no-graph", "-T", "commit_id"], cwd=folder,
                              env=os.environ | {"JJ_CONFIG": str(tmp_path / "jj.toml")}, check=True, capture_output=True, text=True)
        assert head.stdout == revision.read_text()
        assert (folder / "edit.md").read_text() == "owned by both workspaces\n"


@pytest.mark.parametrize("edit_branch", [False, True], ids=["empty child", "on branch"])
def test_land_pr_preserves_unsnapshotted_edits_in_another_workspace(tmp_path: Path, edit_branch: bool) -> None:
    stacked = tmp_path / "stacked"
    revision = tmp_path / "stacked-head"

    def prepare(run: RunCommand) -> None:
        run("jj", "workspace", "add", "--name", "stacked", "-r", "feature", str(stacked), folder=tmp_path / "work")
        if edit_branch:
            run("jj", "edit", "feature", folder=stacked)
        revision.write_text(run("jj", "log", "--no-graph", "-r", "@", "-T", "commit_id", folder=stacked))
        (stacked / "edit.md").write_text("unsnapshotted\n")
        advance_main(run, tmp_path / "other", "other.md")

    landing = land(tmp_path, 0, "unused.md", prepare=prepare)
    assert landing.run.returncode == 0, landing.run.stderr
    assert landing.main_subjects == ["feature", "other", "start"]
    assert "stacked@ keeps its commits on the old branch" in landing.run.stdout
    assert "jj rebase -s" not in landing.run.stdout
    head = subprocess.run(["jj", "--ignore-working-copy", "log", "-r", "@", "--no-graph", "-T", "commit_id"], cwd=stacked,
                          env=os.environ | {"JJ_CONFIG": str(tmp_path / "jj.toml")}, check=True, capture_output=True, text=True)
    assert head.stdout == revision.read_text()
    assert (stacked / "edit.md").read_text() == "unsnapshotted\n"


@pytest.mark.parametrize(("other_file", "move_fails", "edit"), [
    ("other.md", False, True), ("feature.md", False, True), ("other.md", True, True), ("other.md", False, False),
])
def test_land_pr_leaves_the_work_that_another_workspace_has_above_the_branch(tmp_path: Path, other_file: str, move_fails: bool, edit: bool) -> None:
    """Regression: the rebase of a landing moved the commits of 6 other workspaces, two of them into conflicts."""
    def jj(*words: str, folder: str = "stacked") -> str:
        environment = os.environ | {"JJ_CONFIG": str(tmp_path / "jj.toml")}
        return subprocess.run(["jj", *words], cwd=tmp_path / folder, env=environment, check=True, capture_output=True, text=True).stdout.strip()

    before: dict[str, str] = {}

    def prepare(run: RunCommand) -> None:
        with (tmp_path / "jj.toml").open("a") as settings:
            settings.write("\n[templates]\nduplicate_description = '\"local duplicate\"'\n")
        run("jj", "workspace", "add", "../stacked", "-r", "feature", folder=tmp_path / "work")
        (tmp_path / "stacked/stacked.md").write_text("stacked\n")
        jj("commit", "-m", "stacked")
        jj("bookmark", "create", "stacked", "-r", "@-")
        run("jj", "git", "push", "--remote", "github", "-b", "stacked", folder=tmp_path / "stacked")
        (tmp_path / "stacked-pr").touch()
        if edit:
            (tmp_path / "stacked/edit.md").write_text("edit\n")
            jj("status")
        before["stacked"] = jj("log", "--no-graph", "-r", "feature..@", "-T", 'commit_id ++ "\\n"')
        # Main moves on, so the landing must rebase; a change to the branch's own file conflicts.
        advance_main(run, tmp_path / "other", other_file)
        if move_fails:
            (tmp_path / "refuse-move").touch()

    landing = land(tmp_path, 0, "unused.md", prepare=prepare)
    after = jj("log", "--no-graph", "-r", f"{landing.validated_head}..@", "-T", 'commit_id ++ "\\n"')
    assert after == before["stacked"]
    assert jj("log", "--no-graph", "-r", "stacked", "-T", "commit_id") in after
    if move_fails:
        assert landing.run.returncode == 7 and "kit: `jj new` exited 7" in landing.run.stderr, landing.run.stderr
        assert landing.remote_head == landing.validated_head and landing.main_subjects == ["other", "start"]
        assert jj("log", "--no-graph", "-r", "feature", "-T", "commit_id") == landing.validated_head
    elif other_file == "feature.md":
        assert landing.run.returncode == 1 and "conflicts in" in landing.run.stderr and landing.main_subjects == ["other", "start"], landing.run.stderr
        assert jj("log", "--no-graph", "-r", "feature", "-T", "commit_id") == landing.validated_head
    else:
        assert landing.run.returncode == 0, landing.run.stderr
        assert landing.main_subjects == ["feature", "other", "start"]
        assert "stacked@ keeps its commits on the old branch" in landing.run.stdout
        assert "the PR of stacked still shows the landed commits" in landing.run.stdout
        # The landing's own workspace holds nothing unlanded.
        assert jj("log", "--no-graph", "-r", "main..@-", "-T", "commit_id", folder="work") == ""
        jj("rebase", "--skip-emptied", "-b", "@", "-d", "main")
        assert jj("log", "--no-graph", "-r", "main..@", "-T", 'description.first_line() ++ if(conflict, " conflict") ++ "\\n"') == "stacked"


@pytest.mark.parametrize("workspace", ["review-feature", "resting", "shared", "resting-higher"])
def test_land_pr_keeps_a_stack_on_the_landed_commits(tmp_path: Path, workspace: str) -> None:
    """Regression: empty workspaces above a branch made the landing push a copy, and the next PR of the stack conflicted with main."""
    def prepare(run: RunCommand) -> None:
        work = tmp_path / "work"
        name = "review-feature" if workspace == "shared" else workspace
        if workspace != "resting-higher":
            run("jj", "workspace", "add", "--name", name, "-r", "feature", str(tmp_path / "beside"), folder=work)
        if workspace == "shared":
            run("jj", "workspace", "add", "--name", "resting", "-r", "feature", str(tmp_path / "shared"), folder=work)
            run("jj", "edit", "review-feature@", folder=tmp_path / "shared")
        if workspace in ("resting", "shared"):
            (tmp_path / "beside/edit.md").write_text("unsnapshotted edit\n")
        run("jj", "new", "feature", folder=work)
        (work / "stacked.md").write_text("stacked\n")
        run("jj", "commit", "-m", "stacked", folder=work)
        run("jj", "bookmark", "create", "stacked", "-r", "@-", folder=work)
        run("jj", "git", "push", "--remote", "github", "-b", "stacked", folder=work)
        (tmp_path / "stacked-pr").touch()
        if workspace == "resting-higher":
            run("jj", "workspace", "add", "--name", workspace, "-r", "stacked", str(tmp_path / "beside"), folder=work)
            (tmp_path / "beside/edit.md").write_text("unsnapshotted edit\n")
        advance_main(run, tmp_path / "other", "other.md")

    landing = land(tmp_path, 0, "unused.md", prepare=prepare)
    if workspace != "review-feature":
        assert landing.run.returncode == 1, landing.run.stdout
        assert "would split it from its stacked PRs 307" in landing.run.stderr and "resting" in landing.run.stderr
        assert "check for edits" in landing.run.stderr and "forget" not in landing.run.stderr
        assert (tmp_path / "beside/edit.md").read_text() == "unsnapshotted edit\n"
        assert landing.main_subjects == ["other", "start"] and landing.remote_head == landing.validated_head
    else:
        assert landing.run.returncode == 0, landing.run.stderr
        assert landing.main_subjects == ["feature", "other", "start"]
        assert "still shows the landed commits" not in landing.run.stdout
        unlanded = subprocess.run(["jj", "log", "--no-graph", "-r", "main..stacked", "-T", "description"], cwd=tmp_path / "work",
                                  env=os.environ | {"JJ_CONFIG": str(tmp_path / "jj.toml")}, check=True, capture_output=True, text=True)
        assert unlanded.stdout == "stacked\n"
        published = subprocess.run(["git", f"--git-dir={tmp_path / 'server.git'}", "log", "--format=%s", "main..stacked"],
                                   check=True, capture_output=True, text=True)
        assert published.stdout == "stacked\n"


def test_landing_preserves_a_reviewer_on_a_sibling_line(tmp_path: Path) -> None:
    reviewer = tmp_path / "beside"
    original = tmp_path / "reviewer-head"

    def prepare(run: RunCommand) -> None:
        work = tmp_path / "work"
        run("jj", "workspace", "add", "--name", "review-sibling", "-r", "feature", str(reviewer), folder=work)
        (reviewer / "review.md").write_text("sibling work\n")
        original.write_text(run("jj", "log", "--no-graph", "-r", "@", "-T", "commit_id", folder=reviewer))
        (work / "second.md").write_text("more feature work\n")
        run("jj", "commit", "-m", "second feature commit", folder=work)
        run("jj", "bookmark", "set", "feature", "-r", "@-", folder=work)
        run("jj", "git", "push", "--remote", "github", "-b", "feature", folder=work)
        advance_main(run, tmp_path / "other", "other.md")

    landing = land(tmp_path, 0, "unused.md", prepare=prepare)
    assert landing.run.returncode == 0, landing.run.stderr
    assert landing.main_subjects == ["second feature commit", "feature", "other", "start"]
    current = subprocess.run(["jj", "--ignore-working-copy", "log", "-r", "@", "--no-graph", "-T", "commit_id"], cwd=reviewer,
                             env=os.environ | {"JJ_CONFIG": str(tmp_path / "jj.toml")}, check=True, capture_output=True, text=True)
    assert current.stdout == original.read_text()


def test_landing_refuses_a_rebase_that_conflicts_in_the_reviewer_checkout(tmp_path: Path) -> None:
    reviewer = tmp_path / "beside"
    original = tmp_path / "reviewer-head"

    def prepare(run: RunCommand) -> None:
        run("jj", "workspace", "add", "--name", "review-feature", "-r", "feature", str(reviewer), folder=tmp_path / "work")
        (reviewer / "review-note.md").write_text("reviewer's edit\n")
        original.write_text(run("jj", "log", "--no-graph", "-r", "@", "-T", "commit_id", folder=reviewer))
        advance_main(run, tmp_path / "other", "review-note.md")

    landing = land(tmp_path, 0, "unused.md", prepare=prepare)
    assert landing.run.returncode == 1 and "conflicts in review or stacked work" in landing.run.stderr, landing.run.stderr
    assert landing.main_subjects == ["other", "start"] and landing.remote_head == landing.validated_head
    current = subprocess.run(["jj", "--ignore-working-copy", "log", "-r", "@", "--no-graph", "-T", "commit_id"], cwd=reviewer,
                             env=os.environ | {"JJ_CONFIG": str(tmp_path / "jj.toml")}, check=True, capture_output=True, text=True)
    assert current.stdout == original.read_text()


def test_resting_workspace_refusal_on_retry_names_the_already_published_head(tmp_path: Path) -> None:
    def prepare(run: RunCommand) -> None:
        work = tmp_path / "work"
        (work / "stacked.md").write_text("stacked\n")
        run("jj", "commit", "-m", "stacked", folder=work)
        run("jj", "bookmark", "create", "stacked", "-r", "@-", folder=work)
        run("jj", "git", "push", "--remote", "github", "-b", "stacked", folder=work)
        (tmp_path / "stacked-pr").touch()
        (tmp_path / "resting-on-retry").touch()
        advance_main(run, tmp_path / "other", "first.md")

    landing = land(tmp_path, 1, "second.md", prepare=prepare)
    assert landing.run.returncode == 1 and "would split it from its stacked PRs 307" in landing.run.stderr, landing.run.stderr
    assert landing.remote_head and landing.remote_head != landing.validated_head
    assert f"The last fetched head of feature was {landing.remote_head}" in landing.run.stderr
    assert "nothing pushed" not in landing.run.stderr


def test_land_pr_lands_on_the_trunk_that_the_repository_sets(tmp_path: Path) -> None:
    landing = land(tmp_path, 0, "other.md", trunk="dev", headers="a remark", verdict="Claude review: PASS at HEAD")
    assert landing.run.returncode == 0, landing.run.stderr
    assert landing.trunk_subjects == ["feature", "start"] and landing.main_subjects == ["start"]
    assert landing.remote_head == ""


@pytest.mark.parametrize(("options", "reason"), [
    ({"base": "main"}, "PRs land on dev now; run: gh pr edit 306 --base dev"),
    ({"verdict": "Claude review: CHANGES NEEDED at HEAD"}, "does not say PASS"),
    ({"verdict": "Claude review: PASS at 0000000000"}, "does not say PASS"),
    ({"headers": "a remark"}, "no comment starting `Review:`"),
    ({"head": "main"}, "PR 306 comes from main"),
    ({"head": "dev"}, "PR 306 comes from dev"),
])
def test_land_pr_refuses_a_wrong_branch_or_a_missing_pass(tmp_path: Path, options: dict[str, str], reason: str) -> None:
    landing = land(tmp_path, 0, "other.md", trunk="dev", **options)
    assert landing.run.returncode == 1 and reason in landing.run.stderr, landing.run.stderr
    assert landing.trunk_subjects == landing.main_subjects == ["start"] and landing.remote_head


def test_land_pr_refuses_a_branch_with_commits_of_main_that_the_trunk_lacks(tmp_path: Path) -> None:
    def main_moves_below_the_feature(run: RunCommand) -> None:
        advance_main(run, tmp_path / "other", "note.md")
        run("jj", "git", "fetch", "--remote", "github", folder=tmp_path / "work")
        run("jj", "rebase", "-b", "feature", "-d", "main@github", folder=tmp_path / "work")
        run("jj", "git", "push", "--remote", "github", "-b", "feature", folder=tmp_path / "work")

    landing = land(tmp_path, 0, "other.md", trunk="dev", prepare=main_moves_below_the_feature)
    assert landing.run.returncode == 1 and "holds commits of main that dev lacks" in landing.run.stderr, landing.run.stderr
    assert landing.trunk_subjects == ["start"] and landing.main_subjects == ["other", "start"]


def test_land_pr_on_main_ignores_a_claude_review(tmp_path: Path) -> None:
    landing = land(tmp_path, 0, "other.md", headers="a remark", verdict="Claude review: PASS at HEAD")
    assert landing.run.returncode == 1 and "no comment starting `Review:`" in landing.run.stderr
