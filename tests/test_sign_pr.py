"""Tests for `sign-pr`, the hook that names the session at the end of a PR's description, with a stub `gh`."""

import json
import os
import subprocess
from datetime import UTC, datetime, timedelta
from pathlib import Path

import pytest
from conftest import LINKS

SESSION = "0f0f0f0f-1111-2222-3333-444444444444"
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
  *) echo "$2" >> {folder}/reads; cat {folder}/pr.json ;;
esac
''')
        (folder / "gh").chmod(0o755)
        self.serve("Fix the gate.\n")

    def serve(self, body: str | None, *, private: bool = True, age: timedelta = timedelta()) -> None:
        created = (datetime.now(UTC) - age).strftime("%Y-%m-%dT%H:%M:%SZ")
        (self.folder / "pr.json").write_text(json.dumps({"body": body, "created_at": created, "base": {"repo": {"private": private}}}))

    def run(self, command: str, stdout: str = CREATED, **fields: str) -> str | None:
        """The description that the hook writes after `command`, if any."""
        event = {"session_id": SESSION, "hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_input": {"command": command}, "tool_response": {"stdout": stdout, "stderr": ""}, **fields}
        env = {**os.environ, "HOME": str(self.folder), "PATH": f"{self.folder}:{os.environ['PATH']}"}
        kit = Path(os.environ.get("TOOLS", LINKS)) / "sign-pr"
        subprocess.run([kit], input=json.dumps(event), env=env, text=True, capture_output=True, check=True)
        patch = self.folder / "patch"
        if not patch.exists():
            return None
        path, _, body = patch.read_text().partition("\n")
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


@pytest.mark.parametrize("body", [None, ""])
def test_an_empty_description_becomes_the_line(hook: Hook, body: str | None) -> None:
    hook.serve(body)
    assert hook.run("gh pr create --fill") == f"Session: gardener ({SESSION})"


def test_an_edit_that_dropped_the_line_gets_it_back(hook: Hook) -> None:
    hook.serve("New text.", age=timedelta(days=9))
    assert hook.run("GH_REPO=owner/name gh pr edit 7 --body-file text.md") == f"New text.\n\nSession: gardener ({SESSION})"


def test_a_signed_pr_keeps_its_session(hook: Hook) -> None:
    hook.serve("Text.\n\nSession: other (1234)\n\nMore.")
    assert hook.run("gh pr edit 7 --title x") is None


def test_an_older_pr_in_the_output_of_a_create_stays_unsigned(hook: Hook) -> None:
    hook.serve("Another session's work.", age=timedelta(hours=2))
    assert hook.run("gh pr create --fill; gh pr view 7 --json url -q .url") is None


@pytest.mark.parametrize("command", ["gh pr view 7", "rg 'gh pr create' docs", "echo gh pr created"])
def test_other_commands_reach_no_pr(hook: Hook, command: str) -> None:
    assert hook.run(command) is None
    assert not (hook.folder / "reads").exists()
