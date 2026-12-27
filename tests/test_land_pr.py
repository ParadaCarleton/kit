"""Tests for `land-pr` against stub `gh`, `jj` and `sleep` commands."""

import os
import subprocess
from pathlib import Path
from typing import NamedTuple

import pytest

ROOT = Path(__file__).resolve().parents[1]

GH = """#!/bin/sh
case "$*" in
  *baseRefName*) echo main ;;
  *isCrossRepository*) echo "$CROSS_REPOSITORY" ;;
  *"pr view 307"*headRefName*) echo stacked ;;
  *"pr view 306"*headRefName*) echo feature ;;
  *headRefName*) echo "stacked-$3" ;;
  *headRefOid*) echo "$LIVE_HEAD" ;;
  *nameWithOwner*) echo "$REPOSITORY" ;;
  *mergeable*) echo "$MERGEABLE" ;;
  *"--json state"*)
    count=$(($(cat "$STUB/polls") + 1)); echo $count > "$STUB/polls"
    if [ $count -ge "$MERGED_AT" ]; then echo MERGED; else echo OPEN; fi ;;
  *"--json comments"*) if [ -n "$COMMENTS_FAIL" ]; then exit 1; fi; printf '%b' "$COMMENTS" ;;
  "api --method GET --paginate repos/{owner}/{repo}/pulls -f base=feature -f state=open -q .[].number") echo "$STACKED" ;;
  "pr list"*) printf '%s\n' "$STACKED" | head -n 30 ;;
esac
"""

STALL_GUARD = """# Git ends a stalled connection only when both limits are positive.
case "$*" in *"git fetch"*|*push*)
  [ "${GIT_HTTP_LOW_SPEED_LIMIT:-0}" -gt 0 ] && [ "${GIT_HTTP_LOW_SPEED_TIME:-0}" -gt 0 ] || { echo "no stall limit" >&2; exit 1; } ;;
esac
"""

JJ = """#!/bin/sh
echo "$*" >> "$STUB/jj.log"
case "$*" in
  "git root") echo /repo/.git ;;
  "git remote list") printf '%s' "$REMOTES" ;;
  "workspace root") echo "$WORKSPACE_ROOT" ;;
  "log -r @ ~ empty()"*) if [ -n "$EDITED" ]; then echo wxyz; fi ;;
  "log -r @ --no-graph -T commit_id") echo "$WORKSPACE_HEAD" ;;
  "log -r main --no-graph"*) echo abcd1234 ;;
  "--at-op op-checked log -r main & main@"*) if [ -z "$LOCAL_MAIN_DIFFERS" ]; then echo abcd1234; fi ;;
  "log -r abcd1234.."*" --no-graph -T if(conflict,"*) if [ -n "$CONFLICTED" ]; then echo "c0ffee12 "; fi ;;
  "op log --no-graph -n 1 -T id") echo op-before ;;
  "--ignore-working-copy op log --no-graph -n 1 -T id") echo op-checked ;;
  "op log --no-graph -n 1 -T id ++"*) echo "$REBASE_OPERATION $REBASE_PARENT" ;;
  "--ignore-working-copy op log --no-graph -n 1 -T id ++"*) echo "$REBASE_OPERATION $REBASE_PARENT $REBASE_OWNER" ;;
  "--ignore-working-copy op log --no-graph -n 1000 -T if(!snapshot"*) echo "op-rebase $REBASE_PARENT" ;;
  "--at-op op-rebase log -r feature --no-graph -T commit_id") echo rebased ;;
  "--at-op op-checked log -r feature --no-graph -T commit_id") echo "$LOCAL_HEAD" ;;
  "--at-op "*" log -r feature --no-graph -T commit_id") echo "$REBASE_PARENT_HEAD" ;;
  "--at-op "*" --quiet git push --dry-run --remote "*" -b exact:feature")
    if [ -n "$PUBLISH_CHECK_FAIL" ]; then echo "Refusing to push a private commit" >&2; exit 1; fi ;;
  "file show -r abcd1234 warmd.toml") [ -n "$WARMD_TOML" ] || exit 1; printf '%s\n' "$WARMD_TOML" ;;
  "log -r (main..@-) | "*)
    printf '%s' "$BELOW"
    if [ -n "$ANCHOR" ]; then case "$*" in *"$ANCHOR"*) printf '%s' "anchor" ;; esac; fi ;;
  "log -r @ ~ ::main ~ empty()"*) if [ -n "$OFF_MAIN_FAIL" ]; then exit 1; fi; if [ -n "$EDITED" ]; then echo wxyz; fi ;;
  "log -r @ ~ ::main --no-graph"*) if [ -n "$OFF_MAIN_FAIL" ]; then exit 1; fi; printf '%s' "$LABEL" ;;
  "new exactly("*|"rebase -r @ -d exactly("*)
    if [ -n "$WORKSPACE_MOVED" ]; then
      case "$*" in *"(@ ~ $WORKSPACE_HEAD ~ ::main)"*) echo "expected exactly one destination" >&2; exit 1 ;; esac
    fi ;;
  "log -r "*" & abcd1234::"*) printf '%s' "$ON_MAIN" ;;
  "--at-op "*" evolog -r "*) printf '%s\n%s\n' rebased "$PREDECESSOR" ;;
  "--at-op "*" log -r feature@"*" --no-graph -T commit_id") echo "$FETCHED_HEAD" ;;
  "--ignore-working-copy log -r rebased & ::(main@github)"*) if [ "$MAIN_PUSH_ACCEPTED" = 1 ]; then printf rebased; fi ;;
  "diff --from"*) if [ -n "$DIFF_FAIL" ]; then exit 1; fi; printf '%b' "$PATHS" ;;
  "git push --remote github -b $PUSH_FAIL") exit 1 ;;
  "git push"*) echo "Nothing changed." ;;
esac
"""


GIT = """#!/bin/sh
echo "git-direct $*" >> "$STUB/jj.log"
case "$*" in *" ls-remote "*)
    case "$BRANCH_PUSH_STATE" in
        accepted) printf 'rebased\\trefs/heads/feature\\n' ;;
        unknown) exit 128 ;;
    esac
    exit 0 ;;
esac
for argument; do refspec=$argument; done
case "$refspec" in ?*":refs/heads/$PUSH_FAIL") exit 1 ;; esac
case "$*" in *" :refs/heads/"*) if [ -n "$DELETE_FAIL" ]; then exit 1; fi ;; esac
"""


def guarded(stub: str) -> str:
    """The stub, refusing a fetch or push that has no stall limit."""
    return stub.replace("#!/bin/sh\n", f"#!/bin/sh\n{STALL_GUARD}", 1)


# Git without force, so the server refuses to drop a commit from main.
KEEP = "--config git.abandon-unreachable-commits=false"
MAIN_PUSH = "git-direct --git-dir=/repo/.git push github rebased:refs/heads/main"
# The lease keeps a branch that another session moved after the landing.
BRANCH_DELETE = "git-direct --git-dir=/repo/.git push --force-with-lease=refs/heads/feature:rebased github :refs/heads/feature"


@pytest.mark.parametrize("script, arguments", [("land-pr", ["306"]), ("main-commit", ["edit", "added.md"])])
@pytest.mark.parametrize("stall_time", ["0", "-1", "never"])
def test_landing_scripts_refuse_an_unusable_http_stall_time(
    tmp_path: Path, script: str, arguments: list[str], stall_time: str,
) -> None:
    result = subprocess.run(
        [str(ROOT / "target/links" / script), *arguments], capture_output=True, text=True,
        env={**os.environ, "GIT_HTTP_LOW_SPEED_TIME": stall_time}, check=False, cwd=tmp_path,
    )
    assert result.returncode == 64, result.stderr
    assert "GIT_HTTP_LOW_SPEED_TIME must be a positive number of seconds" in result.stderr

# A repository's remotes: GitHub and two mirrors.
PROJECT_REMOTES = ("mirror box:/mirrors/project\ngithub https://github.com/ParadaCarleton/project.git\n"
               "second ssh://box/project.git\n")


class Landing(NamedTuple):
    run: subprocess.CompletedProcess[str]
    calls: list[str]
    polls: int


def land(tmp_path: Path, merged_at: int, edited: bool, repository: str = "ParadaCarleton/project", remotes: str = PROJECT_REMOTES,
         mergeable: str = "MERGEABLE", conflicted: bool = False,
         rebase_parent: str = "op-before", cwd: Path | None = None, stacked: str = "",
         default_workspace: bool = False, comments: str = "Review: codex\\n", paths: str = "docs/a.md\\ndocs/a.md\\n",
         comments_fail: bool = False, diff_fail: bool = False, push_fail: str = "",
         off_main_fail: bool = False, label: str = "", expected_head: str = "",
         live_head: str = "a" * 40, local_head: str = "a" * 40, fetched_head: str = "a" * 40,
         predecessor: str = "a" * 40, on_main: str = "", delete_fail: bool = False,
         warmd_toml: str = 'julia = "1.13"', rebase_owner: str = "owned",
         rebase_operation: str = "op-rebase", below: str = "", anchor: str = "",
         workspace_moved: bool = False, main_push_accepted: bool = False,
         branch_push_state: str = "rejected", local_main_differs: bool = False,
         rebase_parent_head: str | None = None, publish_check_fail: bool = False,
         cross_repository: bool = False) -> Landing:
    """
    Run land-pr in `cwd` (`tmp_path` when None) with GitHub reporting MERGED at poll `merged_at`, and the working-copy
    commit holding edits when `edited`. The PR lives in `repository`; `jj git remote list` prints `remotes`. GitHub reports `mergeable`;
    the rebased branch holds a conflict when `conflicted`, and the newest operation's parent is `rebase_parent`.
    `stacked` lists PRs based on the landed branch; PR 307's head is `stacked`. `default_workspace` runs it in the
    repository's default workspace, whose `.jj/repo` is a folder; another workspace's is a file.
    `comments` holds the comments' first lines, with `\\n` escapes. `paths` holds the bookmark's changed paths, both sides
    of each rename. `comments_fail` and `diff_fail` make those reads fail. `push_fail` names a bookmark whose push fails;
    `off_main_fail` makes the working-copy lookups fail. `label` is the first line of a working copy off main.
    `anchor` names the revset term that finds a bookmark or child of the working-copy commit.
    `workspace_moved` makes the destination guard fail when cleanup uses the original working-copy ID.
    Return the run, jj's calls and the poll count.
    """
    for name, text in (("gh", GH), ("jj", guarded(JJ)), ("git", guarded(GIT)), ("sleep", "#!/bin/sh\n")):
        (tmp_path / name).write_text(text)
        (tmp_path / name).chmod(0o755)
    (tmp_path / "polls").write_text("0")
    (tmp_path / "jj.log").write_text("")
    workspace = tmp_path / "workspace"
    (workspace / ".jj").mkdir(parents=True, exist_ok=True)
    (workspace / ".jj" / "repo").mkdir(exist_ok=True) if default_workspace else (workspace / ".jj" / "repo").write_text("../repo")
    environment = os.environ | {"PATH": f"{tmp_path}:{os.environ['PATH']}", "STUB": str(tmp_path), "MERGED_AT": str(merged_at),
                                "EDITED": "1" if edited else "", "REPOSITORY": repository, "REMOTES": remotes,
                                "MERGEABLE": mergeable,
                                "CONFLICTED": "1" if conflicted else "", "REBASE_PARENT": rebase_parent, "STACKED": stacked,
                                "WORKSPACE_ROOT": str(workspace), "COMMENTS": comments, "PATHS": paths,
                                "COMMENTS_FAIL": "1" if comments_fail else "", "DIFF_FAIL": "1" if diff_fail else "",
                                "PUSH_FAIL": push_fail, "OFF_MAIN_FAIL": "1" if off_main_fail else "", "LABEL": label,
                                "LIVE_HEAD": live_head, "LOCAL_HEAD": local_head, "FETCHED_HEAD": fetched_head, "PREDECESSOR": predecessor, "ON_MAIN": on_main, "DELETE_FAIL": "1" if delete_fail else "",
                                "BELOW": below, "ANCHOR": anchor, "WORKSPACE_HEAD": "f" * 40,
                                "WORKSPACE_MOVED": "1" if workspace_moved else "", "MAIN_PUSH_ACCEPTED": "1" if main_push_accepted else "",
                                "BRANCH_PUSH_STATE": branch_push_state, "LOCAL_MAIN_DIFFERS": "1" if local_main_differs else "",
                                "WARMD_TOML": warmd_toml, "REBASE_OWNER": rebase_owner, "REBASE_OPERATION": rebase_operation,
                                "REBASE_PARENT_HEAD": local_head if rebase_parent_head is None else rebase_parent_head,
                                "PUBLISH_CHECK_FAIL": "1" if publish_check_fail else "", "CROSS_REPOSITORY": str(cross_repository).lower()}
    args = ["--expect-head", expected_head] if expected_head else []
    result = subprocess.run([str(ROOT / "target/links" / "land-pr"), "306", *args], capture_output=True, text=True, env=environment, check=False,
                            cwd=cwd or tmp_path)
    calls = (tmp_path / "jj.log").read_text().splitlines()
    return Landing(run=result, calls=calls, polls=int((tmp_path / "polls").read_text()))


def test_land_pr_waits_for_a_slow_merged_state(tmp_path: Path) -> None:
    # Regression: PR 306 read OPEN 3 s after its push and MERGED at 50 s, so land-pr kept its bookmark.
    result, calls, polls = land(tmp_path, merged_at=10, edited=False)
    assert result.returncode == 0, result.stderr
    assert polls == 10
    assert any(call.startswith(f"rebase -b {'a' * 40} | exactly(") and " -d abcd1234 --config " in call for call in calls)
    assert BRANCH_DELETE in calls
    assert any(call.startswith("new exactly(main ") for call in calls)
    assert not any(call.startswith("rebase -r @") for call in calls)
    assert "landed PR 306 at rebased" in result.stdout


def test_land_pr_pushes_each_stacked_head_after_retargeting_it(tmp_path: Path) -> None:
    # Regression: PR 464 read CONFLICTING after PR 463 landed, since its rebased head stayed local.
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, stacked="307")
    assert result.returncode == 0, result.stderr
    assert "retargeted PR 307 to main" in result.stdout
    assert calls.index("git push --remote github -b stacked") > calls.index(BRANCH_DELETE)
    # The landed line comes last, after jj's own output from the stacked pushes, and names the PR's head over main's tip.
    assert result.stdout.splitlines()[-1] == "landed PR 306 at rebased"


def test_land_pr_retargets_stacked_prs_beyond_the_default_list_limit(tmp_path: Path) -> None:
    stacked = "\n".join(str(number) for number in range(307, 338))
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, stacked=stacked)
    assert result.returncode == 0, result.stderr
    assert "retargeted PR 337 to main" in result.stdout
    assert "git push --remote github -b stacked-337" in calls


def test_land_pr_moves_working_copy_edits_onto_main(tmp_path: Path) -> None:
    # Regression: after PR 312, `jj new main` left a memory note in the old working-copy commit and removed it from disk.
    result, calls, _ = land(tmp_path, merged_at=1, edited=True)
    assert result.returncode == 0, result.stderr
    assert any(call.startswith("rebase -r @ -d exactly(main ") for call in calls)
    assert not any(call.startswith("new") for call in calls)


@pytest.mark.parametrize(("edited", "label"), [(True, ""), (False, ""), (False, "KEEP: notes")])
def test_land_pr_leaves_a_working_copy_that_sits_on_unlanded_commits(tmp_path: Path, edited: bool, label: str) -> None:
    """Regression: landing from a workspace whose `@` sat on another branch rebased `@` alone off it, which conflicted."""
    result, calls, _ = land(tmp_path, merged_at=1, edited=edited, label=label, below="qrst")
    assert result.returncode == 0, result.stderr
    assert not any(call.startswith(("new", "rebase -r @")) for call in calls)
    assert "left the working copy where it is" in result.stdout


@pytest.mark.parametrize("anchor", ["(bookmarks() |", "| remote_bookmarks()", "parents(children(@))"])
def test_land_pr_leaves_a_working_copy_that_anchors_unlanded_work(tmp_path: Path, anchor: str) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=True, anchor=anchor)
    assert result.returncode == 0, result.stderr
    assert not any(call.startswith(("new ", "rebase -r @")) for call in calls)
    assert "left the working copy where it is" in result.stdout


def test_land_pr_skips_edit_lookups_for_a_protected_working_copy(tmp_path: Path) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=True, below="qrst", off_main_fail=True, stacked="307")
    assert result.returncode == 0, result.stderr
    assert "git push --remote github -b stacked" in calls
    assert not any(call.startswith("log -r @ ~ ::main") for call in calls)


@pytest.mark.parametrize("edited", [False, True])
def test_land_pr_refuses_to_move_a_working_copy_that_changed_during_cleanup(tmp_path: Path, edited: bool) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=edited, workspace_moved=True, stacked="307")
    assert result.returncode == 1, result.stderr
    assert "PR 306 landed at rebased. Could not move the working copy" in result.stderr
    assert "git push --remote github -b stacked" in calls


def test_land_pr_refuses_the_default_workspace_while_it_holds_edits(tmp_path: Path) -> None:
    # Regression: landing PR 531 from the default workspace rebased the user's uncommitted edits onto main.
    result, calls, _ = land(tmp_path, merged_at=1, edited=True, default_workspace=True)
    assert result.returncode == 1
    assert "the default workspace holds edits" in result.stderr
    assert not any(call.startswith(("rebase", "git push", "bookmark", "new")) for call in calls)
    clean, _, _ = land(tmp_path, merged_at=1, edited=False, default_workspace=True)
    assert clean.returncode == 0, clean.stderr


def test_land_pr_refuses_a_pr_github_reports_conflicting_before_any_rebase(tmp_path: Path) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, mergeable="CONFLICTING")
    assert result.returncode == 1
    assert "GitHub reports PR 306 conflicts with main" in result.stderr
    assert not any(call.startswith(("rebase", "git push", "bookmark")) for call in calls)


def test_land_pr_refuses_to_publish_to_a_same_named_branch_for_a_fork_pr(tmp_path: Path) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, cross_repository=True)
    assert result.returncode == 1 and "PR 306 comes from a fork" in result.stderr
    assert not any(call.startswith(("git fetch", "rebase", "git-direct")) for call in calls)


def test_land_pr_refuses_to_publish_an_unpushed_local_main_commit(tmp_path: Path) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, local_main_differs=True)
    assert result.returncode == 1, result.stderr
    assert "local main differs from main on github" in result.stderr
    assert not any(call.startswith(("rebase", "git push", "git-direct")) for call in calls)


def test_land_pr_reverts_its_rebase_when_the_rebased_branch_conflicts(tmp_path: Path) -> None:
    # Regression: PR 328's failed landing left the local bookmark on a conflicted rebase; abandoning it deleted the bookmark.
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, conflicted=True)
    assert result.returncode == 1
    assert "op revert op-rebase" in calls and "Local rebase reverted" in result.stderr
    assert not any(call.startswith(("git push", "bookmark")) for call in calls)


def test_land_pr_leaves_the_revert_to_hand_when_another_operation_ran_beside_its_rebase(tmp_path: Path) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, conflicted=True, rebase_parent="op-other")
    assert result.returncode == 1
    assert "inspect the operation log before reverting" in result.stderr
    assert not any(call.startswith(("op revert", "git push", "bookmark")) for call in calls)


@pytest.mark.parametrize("expected", [False, True])
def test_land_pr_reverts_its_rebase_when_the_branch_push_fails(tmp_path: Path, expected: bool) -> None:
    # Regression: a server error on PR 748's push left the bookmark rebased, so every retry refused the moved head.
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, push_fail="feature", expected_head="a" * 40 if expected else "")
    assert result.returncode == 1
    assert "the push of feature failed" in result.stderr
    assert "Verify the remote branch before retrying" in result.stderr
    assert "Local rebase reverted" in result.stderr
    assert "op revert op-rebase" in calls
    assert not any(call.startswith("bookmark") or call.endswith(":refs/heads/main") for call in calls)


@pytest.mark.parametrize("push_fail", ["", "main"])
def test_land_pr_never_drops_a_commit_that_reached_main_during_the_run(tmp_path: Path, push_fail: str) -> None:
    # Regression: another session pushed to main between the rebase and the push, and jj's push replaced its commit.
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, push_fail=push_fail)
    assert [call for call in calls if call.endswith(("refs/heads/main", "-b main"))] == [MAIN_PUSH]
    assert result.returncode == (1 if push_fail else 0), result.stderr
    assert ("rerun land-pr" in result.stderr) == bool(push_fail)
    assert (BRANCH_DELETE in calls) != bool(push_fail)


@pytest.mark.parametrize("branch_push_state", ["accepted", "unknown"])
def test_land_pr_keeps_the_rebase_when_the_branch_push_loses_its_response(tmp_path: Path, branch_push_state: str) -> None:
    expected = "a" * 40
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, push_fail="feature", branch_push_state=branch_push_state,
                            expected_head=expected, live_head=expected, local_head=expected, fetched_head=expected)
    assert "op revert op-rebase" not in calls
    if branch_push_state == "accepted":
        assert result.returncode == 0, result.stderr
        assert MAIN_PUSH in calls
    else:
        assert result.returncode == 1, result.stderr
        assert MAIN_PUSH not in calls
        assert "could not verify the push of feature" in result.stderr


def test_land_pr_finishes_when_main_takes_the_push_but_the_connection_breaks(tmp_path: Path) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, push_fail="main", main_push_accepted=True, stacked="307")
    assert result.returncode == 0, result.stderr
    assert "retargeted PR 307 to main" in result.stdout
    assert BRANCH_DELETE in calls
    fetched = calls.index(f"git fetch --remote github {KEEP}", calls.index(MAIN_PUSH))
    assert calls[fetched - 1] == f"git import {KEEP}"
    assert fetched < calls.index(BRANCH_DELETE)


def test_land_pr_never_reverts_another_sessions_operation_after_a_noop_rebase(tmp_path: Path) -> None:
    expected = "a" * 40
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, push_fail="feature", rebase_owner="other",
                            expected_head=expected, live_head=expected, local_head=expected, fetched_head=expected,
                            on_main=expected)
    assert result.returncode == 1 and "inspect the operation log before reverting" in result.stderr
    assert not any(call.startswith(("op revert", "bookmark")) or call.endswith(":refs/heads/main") for call in calls)


def test_land_pr_reports_a_failed_push_with_no_rebase_to_revert(tmp_path: Path) -> None:
    head = "a" * 40
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, push_fail="feature", rebase_operation="op-before",
                            expected_head=head, live_head=head, local_head=head, fetched_head=head, on_main=head)
    assert result.returncode == 1
    assert "No local rebase to revert" in result.stderr
    assert not any(call.startswith("rebase -b") for call in calls)
    assert not any(call.startswith(("op revert", "bookmark")) or call.endswith(":refs/heads/main") for call in calls)


@pytest.mark.parametrize("merged_at", [25, 1000])
def test_land_pr_keeps_the_bookmark_when_github_never_reports_merged(tmp_path: Path, merged_at: int) -> None:
    result, calls, polls = land(tmp_path, merged_at, edited=False)
    assert result.returncode == 1
    assert polls == 24
    assert "PR 306 is OPEN 2 min after the push" in result.stderr
    assert BRANCH_DELETE not in calls


@pytest.mark.parametrize(("repository", "remotes", "remote"), [
    ("ParadaCarleton/project", PROJECT_REMOTES, "github"),
    ("ParadaCarleton/WarmDaemon.jl", "origin https://github.com/ParadaCarleton/WarmDaemon.jl\n", "origin"),
    ("ParadaCarleton/WarmDaemon.jl", "mirror ssh://box/WarmDaemon.jl\nupstream git@github.com:paradacarleton/warmdaemon.jl.git\n", "upstream"),
])
def test_land_pr_pushes_to_the_remote_that_names_the_pr_repository(tmp_path: Path, repository: str, remotes: str, remote: str) -> None:
    # Regression: land-pr pushed to `github` alone, so it could not land a WarmDaemon PR, whose remote is `origin`.
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, repository=repository, remotes=remotes, warmd_toml="")
    assert result.returncode == 0, result.stderr
    assert "file show -r abcd1234 warmd.toml" not in calls
    assert {call for call in calls if call.startswith("git ")} == {f"git fetch --remote {remote} {KEEP}", f"git import {KEEP}", "git remote list", "git root"}
    assert f"git-direct --git-dir=/repo/.git push --force-with-lease=refs/heads/feature:{'a' * 40} {remote} rebased:refs/heads/feature" in calls
    assert f"git-direct --git-dir=/repo/.git push {remote} rebased:refs/heads/main" in calls


@pytest.mark.parametrize("remotes", ["mirror ssh://box/project\n",
                                     PROJECT_REMOTES + "fork https://github.com/ParadaCarleton/project\n"])
def test_land_pr_refuses_a_repository_whose_remotes_name_its_github_repository_never_or_twice(tmp_path: Path, remotes: str) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, remotes=remotes)
    assert result.returncode == 1
    assert "git remotes name github.com/paradacarleton/project" in result.stderr
    assert not [call for call in calls if call.startswith(("git fetch", "git push", "rebase"))]


def test_land_pr_takes_only_a_pr_number(tmp_path: Path) -> None:
    # Workspace deletion belongs to `scripts/branches --prune`, which checks the workspace landed first.
    result = subprocess.run([str(ROOT / "target/links" / "land-pr"), "306", "feature-workspace"], capture_output=True, text=True, check=False, cwd=tmp_path)
    assert result.returncode == 64
    assert "Usage: kit land-pr [OPTIONS] <PR>" in result.stderr


@pytest.mark.parametrize("moved", ["live_head", "local_head", "fetched_head"])
def test_land_pr_refuses_a_head_that_moved_after_validation(tmp_path: Path, moved: str) -> None:
    expected = "a" * 40
    heads = dict.fromkeys(("live_head", "local_head", "fetched_head"), expected)
    heads[moved] = "b" * 40
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, expected_head=expected, **heads)
    assert result.returncode == 1
    assert "moved after validation" in result.stderr
    assert not any(call.startswith(("rebase", "git push", "bookmark")) for call in calls)


def test_land_pr_rebases_the_validated_commit(tmp_path: Path) -> None:
    expected = "a" * 40
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, expected_head=expected,
                            live_head=expected, local_head=expected, fetched_head=expected)
    assert result.returncode == 0, result.stderr
    assert any(call.startswith(f"rebase -b {expected} | exactly(") and " -d abcd1234 --config land-pr.rebase-token=" in call for call in calls)
    assert MAIN_PUSH in calls
    assert f"git-direct --git-dir=/repo/.git push --force-with-lease=refs/heads/feature:{expected} github rebased:refs/heads/feature" in calls
    assert "git push --remote github -b feature" not in calls[: calls.index(MAIN_PUSH)]


def test_land_pr_without_a_validated_head_pins_the_commits_it_checked(tmp_path: Path) -> None:
    """Regression: a bookmark that moved during the run put one commit on the PR branch and another on main."""
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, local_head="b" * 40, predecessor="b" * 40)
    assert result.returncode == 0, result.stderr
    assert any(call.startswith(f"rebase -b {'b' * 40} ") for call in calls)
    assert f"git-direct --git-dir=/repo/.git push --force-with-lease=refs/heads/feature:{'a' * 40} github rebased:refs/heads/feature" in calls
    moved, calls, _ = land(tmp_path, merged_at=1, edited=False, local_head="b" * 40, predecessor="c" * 40)
    assert moved.returncode == 1 and "moved beside the rebase" in moved.stderr
    assert not any(" push " in call for call in calls)


def test_land_pr_refuses_a_bookmark_amended_before_its_rebase(tmp_path: Path) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, rebase_parent_head="b" * 40)
    assert result.returncode == 1 and "moved before the rebase" in result.stderr
    assert not any(" push " in call for call in calls)


def test_land_pr_checks_conflicts_on_the_exact_commit_it_would_publish(tmp_path: Path) -> None:
    head = "a" * 40
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, on_main=head, conflicted=True)
    assert result.returncode == 1 and "conflicts in c0ffee12" in result.stderr
    assert any(call.startswith(f"log -r abcd1234..{head} ") for call in calls)
    assert not any(" push " in call for call in calls)


def test_land_pr_honors_jjs_private_commit_check_before_using_git(tmp_path: Path) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, publish_check_fail=True)
    assert result.returncode == 1 and "Refusing to push a private commit" in result.stderr
    assert "--at-op op-rebase --quiet git push --dry-run --remote github -b exact:feature" in calls
    assert not any(call.startswith("git-direct") for call in calls)


def test_land_pr_pushes_nothing_when_the_bookmark_is_not_its_rebase_of_the_validated_commit(tmp_path: Path) -> None:
    expected = "a" * 40
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, expected_head=expected, predecessor="b" * 40,
                            live_head=expected, local_head=expected, fetched_head=expected)
    assert result.returncode == 1
    assert "moved beside the rebase" in result.stderr
    assert not any(call.startswith("git push") for call in calls)


def test_land_pr_lands_the_validated_commit_itself_when_it_already_sits_on_main(tmp_path: Path) -> None:
    # A concurrent amend beside a no-op rebase must not reach main.
    expected = "a" * 40
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, expected_head=expected, on_main=expected,
                            live_head=expected, local_head=expected, fetched_head=expected)
    assert result.returncode == 0, result.stderr
    assert f"git-direct --git-dir=/repo/.git push github {expected}:refs/heads/main" in calls


@pytest.mark.parametrize("delete_fail", [False, True])
def test_land_pr_deletes_the_branch_only_under_a_lease_on_the_landed_commit(tmp_path: Path, delete_fail: bool) -> None:
    expected = "a" * 40
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, expected_head=expected, delete_fail=delete_fail,
                            live_head=expected, local_head=expected, fetched_head=expected)
    assert result.returncode == 0, result.stderr
    assert "git-direct --git-dir=/repo/.git push --force-with-lease=refs/heads/feature:rebased github :refs/heads/feature" in calls
    assert "bookmark delete feature" not in calls
    assert ("could not confirm deletion of branch feature on github" in result.stderr) == delete_fail
    assert "landed PR 306 at rebased" in result.stdout


def test_land_pr_without_a_validated_head_fails_when_deletion_is_refused(tmp_path: Path) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, delete_fail=True, stacked="307")
    assert result.returncode == 1, result.stderr
    assert "could not confirm deletion of branch feature on github" in result.stderr
    assert "landed PR 306 at rebased" in result.stdout
    assert BRANCH_DELETE in calls
    assert "git push --remote github -b stacked" in calls


@pytest.mark.parametrize(("comments", "paths", "landed"), [
    ("Review: codex\\n", "docs/a.md\\ndocs/a.md\\n", True),
    ("Review: codex\\n", "Package/src/a.jl\\nPackage/src/a.jl\\n", False),
    ("Review: codex\\nCorset:\\n", "Package/ext/a.jl\\nPackage/ext/a.jl\\n", False),
    ("Review: codex\\nCorset: job 8433, 0 errors\\n", "Package/src/a.jl\\nPackage/src/a.jl\\n", True),
    # A rename out of src names src on its source side only.
    ("Review: codex\\n", "Package/src/a.jl\\ndocs/a.jl\\n", False),
    ("Review:\\n", "docs/a.md\\ndocs/a.md\\n", False),
    ("Review:  codex\\nCorset:\\tjob 8433\\n", "Package/src/a.jl\\nPackage/src/a.jl\\n", True),
])
def test_land_pr_requires_a_named_corset_check_for_changes_to_package_src_or_ext(tmp_path: Path, comments: str, paths: str,
                                                                                  landed: bool) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, comments=comments, paths=paths)
    assert (result.returncode == 0) == landed, result.stderr
    assert landed or not any(call.startswith("git push") for call in calls)


@pytest.mark.parametrize(("warmd_toml", "skip_corset"), [
    ('julia = "1.14"', True),
    ("julia='1.14.2' # pinned patch", True),
    ('julia = "2.0"', True),
    ('julia = "1.13.4"', False),
    ('julia = "fork"', True),
    ('julia = "release"', False),
    ('name = "project"', False),
])
def test_land_pr_waives_corset_only_for_newer_julia_versions_and_the_fork(
    tmp_path: Path, warmd_toml: str, skip_corset: bool,
) -> None:
    landing = land(tmp_path, merged_at=1, edited=False, paths="Package/src/a.jl\n", warmd_toml=warmd_toml)
    assert (landing.run.returncode == 0) == skip_corset, landing.run.stderr
    assert (MAIN_PUSH in landing.calls) == skip_corset
    if not skip_corset:
        assert "no comment starting `Corset:`" in landing.run.stderr
        assert not any(call.startswith(("git push", "git-direct")) for call in landing.calls)
        checked = land(tmp_path, merged_at=1, edited=False, paths="Package/src/a.jl\n",
                       comments="Review: codex\\nCorset: 8433\\n", warmd_toml=warmd_toml)
        assert checked.run.returncode == 0, checked.run.stderr


def test_land_pr_rejects_a_nonstring_julia_channel(tmp_path: Path) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, paths="Package/src/a.jl\n",
                            warmd_toml="julia = 1.14")
    assert result.returncode != 0
    assert "must be a channel string" in result.stderr
    assert not any(call.startswith("git push") for call in calls)


@pytest.mark.parametrize("failing", ["comments", "diff"])
def test_land_pr_stops_when_it_cannot_read_the_comments_or_the_changed_paths(tmp_path: Path, failing: str) -> None:
    # Regression: a failed `gh pr diff` skipped the Corset gate and went on to push.
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, paths="Package/src/a.jl\\nPackage/src/a.jl\\n",
                            comments_fail=failing == "comments", diff_fail=failing == "diff")
    assert result.returncode != 0
    assert not any(call.startswith("git push") for call in calls)


def test_land_pr_reports_the_landed_pr_and_fails_when_a_stacked_push_fails(tmp_path: Path) -> None:
    result, _, _ = land(tmp_path, merged_at=1, edited=False, stacked="307", push_fail="stacked")
    assert result.returncode == 1
    assert "landed PR 306 at rebased" in result.stdout
    assert "push failed for stacked heads stacked" in result.stderr


def test_land_pr_stops_when_it_cannot_tell_whether_the_working_copy_is_on_main(tmp_path: Path) -> None:
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, off_main_fail=True, stacked="307")
    assert result.returncode != 0
    assert not any(call.startswith(("new", "rebase -r @")) for call in calls)
    assert "git push --remote github -b stacked" in calls


@pytest.mark.parametrize(("label", "rebased"), [
    ("KEEP: main-commit workspace", True), ("KEEP: automatic PR landing", True), ("draft notes", False), ("", False),
])
def test_land_pr_moves_a_clean_working_copy_only_when_it_carries_a_keep_label(tmp_path: Path, label: str, rebased: bool) -> None:
    # Regression: a bare `jj new main` replaced main-docs' `KEEP:` commit, and `branches --prune` deleted main-docs.
    # A clean unlabeled copy gets `jj new main`: rebasing it would rewrite any children it has.
    result, calls, _ = land(tmp_path, merged_at=1, edited=False, label=label)
    assert result.returncode == 0, result.stderr
    assert any(call.startswith("rebase -r @ -d exactly(main ") for call in calls) == rebased
    assert any(call.startswith("new exactly(main ") for call in calls) != rebased
