"""Exercise the shell prefix through its installed tool name."""

import os
import subprocess
from pathlib import Path

COMMAND_SCOPE = Path(__file__).resolve().parents[1] / "target/links/command-scope"


def test_command_scope_runs_the_original_command_bytes_once(tmp_path: Path) -> None:
    timeout = tmp_path / "timeout"
    timeout.write_text("#!/bin/sh\nexit 1\n")
    timeout.chmod(0o755)
    environment = {**os.environ, "PATH": f"{tmp_path}{os.pathsep}{os.environ['PATH']}"}
    done = subprocess.run(
        [COMMAND_SCOPE, b"printf '%s' '\xff' >> calls; exit 37"],
        cwd=tmp_path, env=environment, capture_output=True, check=False,
    )
    assert done.returncode == 37, done.stderr
    assert (tmp_path / "calls").read_bytes() == b"\xff"


def test_command_scope_accepts_an_omitted_command() -> None:
    done = subprocess.run([COMMAND_SCOPE], capture_output=True, check=False)
    assert (done.returncode, done.stdout, done.stderr) == (0, b"", b"")
