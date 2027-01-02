"""Tests for `sign-pr`, the hook that names the session at the end of a PR's description, with a stub `gh`."""

import json
import os
import subprocess
from datetime import UTC, datetime, timedelta
from pathlib import Path

import pytest
from conftest import LINKS

SESSION = "0f0f0f0f-1111-2222-3333-444444444444"
OTHER = "9f9f9f9f-1111-2222-3333-444444444444"
CREATED = "https://github.com/owner/name/pull/7\n"


class Hook:
    """The hook with a home folder that lists one session, and a `gh` that serves one PR and records each patch."""

    def __init__(self, folder: Path) -> None:
        self.folder = folder
        self.sessions = folder / ".claude/sessions"
        self.sessions.mkdir(parents=True)
        (self.sessions / "12.json").write_text(json.dumps({"pid": 12, "procStart": "1", "sessionId": SESSION, "name": "gardener"}))
        (self.sessions / "13.json").write_text("{")
        (folder / "gh").write_text(f'''#!/bin/sh
case "$2" in
  -X) printf '%s\\n' "$4" "$6" > {folder}/patch ;;
  graphql) echo look >> {folder}/reads
    if [ "$(wc -l < {folder}/reads)" -gt "$(cat {folder}/late)" ]; then cat {folder}/prs.json; else echo '[]'; fi ;;
esac
''')
        (folder / "gh").chmod(0o755)
        self.list_after(0)
        self.serve("Fix the gate.\n")

    def list_after(self, looks: int) -> None:
        """Let GitHub list the PR only after this many looks."""
        (self.folder / "late").write_text(str(looks))

    def serve(self, body: str, *, private: bool = True, age: timedelta = timedelta()) -> None:
        """List PR 7 of the branch `gate`, and an unsigned PR that another session opened a moment ago."""
        def listed(number: int, head: str, text: str, created: datetime) -> dict[str, object]:
            return {"number": number, "url": f"https://github.com/owner/name/pull/{number}", "body": text, "createdAt": created.strftime("%Y-%m-%dT%H:%M:%SZ"),
                    "headRefName": head, "baseRepository": {"nameWithOwner": "owner/name", "isPrivate": private}}
        now = datetime.now(UTC)
        (self.folder / "prs.json").write_text(json.dumps([listed(17, "gate-of-another-session", "Theirs.", now), listed(7, "gate", body, now - age)]))

    def run(self, command: str, stdout: str = CREATED, **fields: str | int) -> str | None:
        """The description that the hook writes after `command`, if any."""
        event = {"session_id": SESSION, "hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_input": {"command": command}, "tool_response": {"stdout": stdout, "stderr": ""}, **fields}
        env = {**os.environ, "HOME": str(self.folder), "PATH": f"{self.folder}:{os.environ['PATH']}"}
        kit = Path(os.environ.get("TOOLS", LINKS)) / "sign-pr"
        subprocess.run([kit], input=json.dumps(event), env=env, text=True, capture_output=True, check=True)
        patch = self.folder / "patch"
        if not patch.exists():
            return None
        path, _, body = patch.read_text().partition("\n")
        patch.unlink()
        assert path == "repos/owner/name/pulls/7"
        return body.removeprefix("body=").removesuffix("\n")


@pytest.fixture
def hook(tmp_path: Path) -> Hook:
    return Hook(tmp_path)


def test_a_new_pr_ends_with_the_session(hook: Hook) -> None:
    assert hook.run("cd project && gh pr create --draft --title x --body y 2>/dev/null") == f"Fix the gate.\n\nSession: gardener ({SESSION})"


def test_a_public_pr_shows_the_id_alone(hook: Hook) -> None:
    hook.serve("Fix the gate.", private=False)
    assert hook.run("gh pr create --fill", agent_type="planner") == f"Fix the gate.\n\nSession: {SESSION}"


def test_a_subagent_and_a_resumed_conversation_are_named(hook: Hook) -> None:
    assert hook.run("gh pr create --fill", agent_type="planner", transcript_path="/chats/first-id.jsonl") == "Fix the gate.\n\nSession: gardener (first-id), subagent planner"


def test_an_empty_description_becomes_the_line(hook: Hook) -> None:
    hook.serve("")
    assert hook.run("gh pr create --fill") == f"Session: gardener ({SESSION})"


@pytest.mark.parametrize("editor", [SESSION, OTHER])
def test_an_edit_that_dropped_the_line_gets_the_opener_s_line_back(hook: Hook, editor: str) -> None:
    hook.run("gh pr create --fill")
    hook.serve("New text.", age=timedelta(days=9))
    assert hook.run("GH_REPO=owner/name gh pr edit 7 --body-file text.md", session_id=editor) == f"New text.\n\nSession: gardener ({SESSION})"


def test_a_line_that_the_description_already_has_comes_back_after_an_edit(hook: Hook) -> None:
    hook.serve("Text.\r\n\r\nSession: other (1234)\r\n\r\nMore.", age=timedelta(days=5))
    assert hook.run("gh pr edit 7 --title x") is None
    hook.serve("New text.", age=timedelta(days=5))
    assert hook.run("gh pr edit 7 --body 'New text.'") == "New text.\n\nSession: other (1234)"


@pytest.mark.parametrize("age", [timedelta(), timedelta(days=5)])
@pytest.mark.parametrize("command", ["gh pr edit 7 --base dev", "gh pr edit 7 --add-label ci", "gh pr edit 8 --title x; gh pr view 7 --json url -q .url"])
def test_an_edit_signs_no_pr_whose_session_is_unknown(hook: Hook, command: str, age: timedelta) -> None:
    hook.serve("Another session's work.", age=age)
    assert hook.run(command) is None


@pytest.mark.parametrize("command", ["env GH_TOKEN=x gh pr create --fill", "if ! gh pr create --fill; then exit 1; fi", "timeout 60 gh pr create --fill", "url=$(gh pr create --fill); echo $url"])
def test_a_create_inside_another_command_is_signed(hook: Hook, command: str) -> None:
    assert hook.run(command) == f"Fix the gate.\n\nSession: gardener ({SESSION})"


@pytest.mark.parametrize("head", ["--head gate", "--head=gate", "-H 'gate'"])
@pytest.mark.parametrize("output", ["", "  - See `gh event listen --help` for other event types.\n"])
def test_a_create_whose_output_hides_the_address_is_signed_by_its_branch(hook: Hook, head: str, output: str) -> None:
    """Regression: 149 of 347 creates showed no address, mostly because `tail -1` kept a tip that `gh` prints after it."""
    assert hook.run(f"gh pr create --draft {head} --title x | tail -1", output) == f"Fix the gate.\n\nSession: gardener ({SESSION})"


@pytest.mark.parametrize(("text", "output", "age", "signed"), [
    ("open_pr() { gh pr create --head $1 | tail -1; }; open_pr gate", "", 20, True), ("gh pr create --fill | tail -1", "Created 1 bookmarks pointing to abc gate | Fix", 20, True),
    ("open_pr() { gh pr create --head $1 | tail -1; }; open_pr gate", "", 60, False), ("gh pr create --fill | tail -1", "gate-of-nobody other/gate", 20, False),
])
def test_a_create_that_hides_address_and_branch_signs_what_was_made_while_it_ran(hook: Hook, text: str, output: str, age: int, signed: bool) -> None:
    """Regression: a function that opened three PRs took each branch as its argument and kept the last line alone."""
    hook.serve("Fix the gate.\n", age=timedelta(seconds=age))
    assert (hook.run(text, output, duration_ms=30_000) is not None) == signed


@pytest.mark.parametrize(("looks", "signed"), [(2, True), (9, False)])
def test_a_create_waits_for_a_pr_that_github_lists_late(hook: Hook, looks: int, signed: bool) -> None:
    hook.list_after(looks)
    assert (hook.run("gh pr create --head gate") is not None) == signed
    assert (hook.folder / "reads").read_text().count("look") == 3


def test_a_create_that_names_no_listed_pr_signs_none(hook: Hook) -> None:
    assert hook.run("gh pr create --head other --body 'Stacked on gate, PR 7'", "") is None


def test_an_edit_that_hides_the_address_gets_the_line_back(hook: Hook) -> None:
    hook.run("gh pr create --head gate")
    hook.serve("New text.")
    assert hook.run("gh pr edit --repo owner/name 7 --body-file text.md >/dev/null", "") == f"New text.\n\nSession: gardener ({SESSION})"


def test_an_older_pr_in_the_output_of_a_create_stays_unsigned(hook: Hook) -> None:
    hook.serve("Another session's work.", age=timedelta(hours=2))
    assert hook.run("gh pr create --fill; gh pr view 7 --json url -q .url") is None


@pytest.mark.parametrize("command", ["gh pr view 7", "rg 'gh pr create' docs", "echo gh pr created"])
def test_other_commands_reach_no_pr(hook: Hook, command: str) -> None:
    assert hook.run(command) is None
    assert not (hook.folder / "reads").exists()
