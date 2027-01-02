"""A real jj repository with a stub `gh`, for the tools that read and make workspaces."""

import json
import os
import re
import socket
import subprocess
import tempfile
from collections.abc import Iterator
from pathlib import Path

import pytest

LINKS = Path(__file__).resolve().parents[1] / "target/links"
IGNORED = ".worktrees/\n.venv\nbuild/\n.claude/chats\n.codex/.hooks.json.backup-*\n"


class Repository:
    """A jj repository with `main` on one commit, and workspaces in `.worktrees/`."""

    def __init__(self, folder: Path, *, colocate: bool = True) -> None:
        self.root = folder / "repository"
        self.tools = folder / "tools"
        self.settings = folder / "jj.toml"
        for path in (self.root / ".worktrees", self.tools):
            path.mkdir(parents=True)
        self.settings.write_text("")
        self.env = {**os.environ, "PATH": f"{self.tools}:{os.environ['PATH']}", "JJ_USER": "tester", "JJ_EMAIL": "tester@example.com", "JJ_CONFIG": str(self.settings)}
        self.pull_requests({})
        self.jj("git", "init", "--colocate" if colocate else "--no-colocate")
        (self.root / ".gitignore").write_text(IGNORED)
        self.jj("commit", "-m", "base")
        self.jj("bookmark", "create", "main", "-r", "@-")
        self.base = self.commit("main")

    def jj(self, *words: str, at: Path | None = None) -> str:
        return subprocess.run(["jj", *words], cwd=at or self.root, env=self.env, capture_output=True, text=True, check=True).stdout

    def commit(self, revision: str) -> str:
        return self.jj("log", "--no-graph", "-r", revision, "-T", "commit_id").strip()

    def path(self, name: str) -> Path:
        return self.root / ".worktrees" / name

    def workspace(self, name: str, *, revision: str = "main", work: str | None = None, content: str | None = None) -> Path:
        """A workspace on `revision`, with one commit described `work` when given."""
        self.jj("workspace", "add", "--name", name, "-r", revision, str(self.path(name)))
        if work is not None:
            (self.path(name) / f"{name}.txt").write_text(content or f"{name}\n")
            self.jj("commit", "-m", work, at=self.path(name))
        return self.path(name)

    def pull_requests(self, states: dict[str, str]) -> None:
        """Let `gh` list a PR to main at the head of each workspace, in this state."""
        listing = [{"headRefOid": self.commit(f'"{name}"@-'), "baseRefName": "main", "number": number, "state": state} for number, (name, state) in enumerate(states.items())]
        (self.tools / "listing.json").write_text(json.dumps(listing))
        (self.tools / "gh").write_text(f"#!/bin/sh\ncat {self.tools}/listing.json\n")
        (self.tools / "gh").chmod(0o755)

    def tool(self, name: str, *words: str, at: Path | None = None) -> subprocess.CompletedProcess[str]:
        """Run a tool of kit; `TOOLS` names another folder of tools to test."""
        return subprocess.run([Path(os.environ.get("TOOLS", LINKS)) / name, *words], cwd=at or self.root, env=self.env, capture_output=True, text=True, check=False)

    def run(self, *options: str, at: Path | None = None) -> subprocess.CompletedProcess[str]:
        return self.tool("branches", *options, at=at)

    def statuses(self, *options: str) -> dict[str, str]:
        """The status that a run prints for each name; the last row of a name wins."""
        done = self.run(*options)
        assert done.returncode == 0, done.stderr
        return {fields[1]: fields[5] for fields in (re.split(r" ?\| ?", line) for line in done.stdout.splitlines()[2:])}

    def logged(self) -> list[list[str]]:
        return [line.split("\t") for line in (self.root / "branches.tsv").read_text().splitlines()]


@pytest.fixture
def repository(tmp_path: Path) -> Repository:
    return Repository(tmp_path)


class Inboxes:
    """A home folder whose Claude Code sessions each listen on a real inbox socket."""

    def __init__(self, folder: Path) -> None:
        self.folder = folder
        self.inboxes: dict[str, socket.socket] = {}
        (folder / ".claude/sessions").mkdir(parents=True)

    def start(self, name: str, session: str, *, pid: int | None = None, folder: Path | None = None) -> None:
        """Register a session of the process `pid`, or of this one, that works in `folder`, and listen on its inbox."""
        path = self.folder / f"{name}.sock"
        self.inboxes[name] = socket.socket(socket.AF_UNIX)
        self.inboxes[name].bind(str(path))
        self.inboxes[name].listen()
        self.inboxes[name].setblocking(False)
        entry = {"pid": pid or os.getpid(), "sessionId": session, "name": name, "messagingSocketPath": str(path), "cwd": str(folder or self.folder)}
        (self.folder / f".claude/sessions/{name}.json").write_text(json.dumps(entry))

    def heard(self, name: str) -> list[str]:
        """The messages that wait in the inbox of `name`, each of which must name its sender."""
        messages = []
        while True:
            try:
                connection, _ = self.inboxes[name].accept()
            except BlockingIOError:
                return messages
            with connection, connection.makefile() as lines:
                for line in lines:
                    opening, *text, closing = json.loads(line)["message"]["content"].split("\n")
                    assert (opening, closing) == ('<cross-session-message from-name="kit">', "</cross-session-message>")
                    messages.append("\n".join(text))

    def close(self) -> None:
        for inbox in self.inboxes.values():
            inbox.close()


@pytest.fixture
def home() -> Iterator[Path]:
    """A home folder with a short path: the path of a socket may have at most 107 bytes."""
    with tempfile.TemporaryDirectory() as folder:
        yield Path(folder)
