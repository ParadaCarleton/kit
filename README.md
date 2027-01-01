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
- `land-pr` lets GitHub merge the reviewed commit with a merge commit. No commit gets a new id, so the PRs stacked on it keep
  their reviews. It rebases nothing and moves no working copy.
