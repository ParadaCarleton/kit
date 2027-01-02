# kit

The workflow tools of one laptop in one Rust binary. `kit --help` lists them; `kit TOOL --help` explains one.
A link named after a tool runs that tool, so callers keep the old names.

- Build and install: `cargo build --release && target/release/kit install`.
- Test: `cargo test`, then `mkdir -p target/links`, link each tool's name in it to `../release/kit`, and run
  `uv run --no-project --with pytest --with pytest-xdist python -m pytest -n 6 tests`.
- `TOOLS=DIR` runs `tests/test_cli.py` against other builds of `wait-until` and `review`.
- PRs land on the branch in jj's setting `trunk()`, or on `main` without one. `jj git clone` sets it to the remote's default
  branch. For another branch, run `jj config set --repo 'revset-aliases."trunk()"' NAME@REMOTE` in the repository.
  Every tool here then reads `main` as NAME.
- `pr-comments` tells each Claude Code session about new comments and reviews on the PRs that it opened. Run
  `kit pr-comments --fallback SESSION` once a minute from a systemd user timer. It needs the `sign-pr` hook.
  When no running session opened the PR, the session that made its branch hears (`branches.tsv`), then the only session in a
  checkout of its repository, then the fallback.
- `tell SESSION TEXT` puts any message in front of a running Claude Code session, and wakes it if it is idle.
- `land-pr` lets GitHub merge the reviewed commit with a merge commit. No commit gets a new id, so the PRs stacked on it keep
  their reviews. It rebases nothing and moves no working copy.
- `jj git push` can drop a merge that landed a moment before, when another session has just fetched it. To stop that, run
  `jj config set --repo git.executable-path ~/.claude/bin/jj-git` in the repository. Git then refuses each push that would
  drop commits from `main`, `master` or `dev`. `kit help jj-git` explains it.
