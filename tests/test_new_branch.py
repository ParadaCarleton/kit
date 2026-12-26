"""Tests for `new_branch` against real jj repositories."""

import os
import shutil
from pathlib import Path

import pytest
from conftest import Repository

ROW = ("--owner", "tester", "--purpose", "a purpose")


def made(repository: Repository, *words: str, at: Path | None = None) -> Path:
    done = repository.tool("new_branch", *words, at=at)
    assert done.returncode == 0 and done.stderr == "", done.stderr
    return Path(done.stdout.splitlines()[-1])


def workspaces(repository: Repository) -> set[str]:
    return set(repository.jj("workspace", "list", "-T", 'name ++ "\\n"').splitlines())


def files(folder: Path) -> dict[str, tuple[str, bool]]:
    """The text and the executable bit of each file, without the version control folders."""
    paths = [path for path in folder.rglob("*") if path.is_file() and not {".jj", ".git"} & set(path.relative_to(folder).parts)]
    return {str(path.relative_to(folder)): (path.read_text(), os.access(path, os.X_OK)) for path in paths}


def test_a_branch_starts_from_the_commit_and_never_from_an_edit(repository: Repository) -> None:
    r = repository
    names = ("current.txt", "stale.txt", "missing.txt", "with space.txt", "mode.sh", "new\nline.txt", '"quoted.txt', "folder/deep.txt")
    (r.root / "folder").mkdir()
    for name in names:
        (r.root / name).write_text(f"{name} at the commit\n")
    r.jj("commit", "-m", "files")
    r.jj("bookmark", "set", "main", "-r", "@-")
    os.utime(r.root / "current.txt", (1_700_000_000, 1_700_000_000))
    (r.root / "stale.txt").write_text("edited after the commit\n")
    (r.root / "missing.txt").unlink()
    (r.root / "mode.sh").chmod(0o755)
    (r.root / "untracked.txt").write_text("never committed\n")
    workspace = made(r, "feature", *ROW)
    assert workspace == r.path("feature")
    assert files(workspace) == {name: (f"{name} at the commit\n", False) for name in names} | {".gitignore": ((r.root / ".gitignore").read_text(), False)}
    assert (workspace / "current.txt").stat().st_mtime == 1_700_000_000, "a matching file is a copy"
    assert r.jj("diff", "--summary", at=workspace) == "" and (workspace / ".scratch").is_dir()
    [[name, created, owner, base, purpose]] = r.logged()
    assert (name, owner, base, purpose) == ("feature", "tester", r.commit("main")[:12], "a purpose") and "T" in created
    assert r.statuses() == {"feature": "empty"}


def test_a_failed_copy_falls_back_to_a_checkout(repository: Repository) -> None:
    (repository.tools / "cp").write_text("#!/bin/sh\nexit 1\n")
    (repository.tools / "cp").chmod(0o755)
    done = repository.tool("new_branch", "feature", *ROW)
    assert done.returncode == 0 and "checking out files through jj" in done.stderr
    assert (repository.path("feature") / ".gitignore").is_file()


def test_a_branch_uses_jjs_git_store_without_colocation(tmp_path: Path) -> None:
    r = Repository(tmp_path, colocate=False)
    assert not (r.root / ".git").exists()
    workspace = made(r, "feature", *ROW)
    assert (workspace / ".gitignore").read_bytes() == (r.root / ".gitignore").read_bytes()
    assert r.jj("diff", "--summary", at=workspace) == ""


def test_git_clean_filters_do_not_make_changed_source_bytes_eligible_for_copy(repository: Repository) -> None:
    r = repository
    (r.root / ".gitattributes").write_text("note.txt text\n")
    note = r.root / "note.txt"
    note.write_bytes(b"committed\n")
    r.jj("commit", "-m", "add text file")
    r.jj("bookmark", "set", "main", "-r", "@-")
    note.write_bytes(b"committed\r\n")

    cp_binary = shutil.which("cp")
    assert cp_binary is not None
    cp_log = r.tools / "cp-arguments"
    r.env.update({"REAL_CP": cp_binary, "CP_LOG": str(cp_log)})
    wrapper = r.tools / "cp"
    wrapper.write_text('#!/bin/sh\nprintf "%s\\n" "$@" >> "$CP_LOG"\nexec "$REAL_CP" "$@"\n')
    wrapper.chmod(0o755)

    workspace = made(r, "feature", *ROW)
    assert "note.txt" not in cp_log.read_text().splitlines()
    assert (workspace / "note.txt").read_bytes() == b"committed\n"


def test_an_experiment_lies_inside_its_work_and_gets_no_row(repository: Repository) -> None:
    r = repository
    work = made(r, "work", *ROW)
    logged = r.logged()
    (work / "edit.txt").write_text("an edit that no jj command has seen\n")
    trial = made(r, "trial", "--inside", "work", "--rev", "@")
    assert trial == work / ".worktrees/trial"
    assert (trial / "edit.txt").read_text() == "an edit that no jj command has seen\n"
    deeper = made(r, "deeper", "--inside", "trial", "--rev", "work@", at=trial)
    assert deeper == trial / ".worktrees/deeper"
    assert r.logged() == logged and workspaces(r) == {"default", "work", "trial", "deeper"}


def test_a_failed_checkout_shows_the_words_of_jj(repository: Repository) -> None:
    real = shutil.which("jj")
    (repository.tools / "jj").write_text(f'#!/bin/sh\n[ "$2" = sparse ] && {{ echo "the disk is full" >&2; exit 3; }}\nexec {real} "$@"\n')
    (repository.tools / "jj").chmod(0o755)
    done = repository.tool("new_branch", "feature", *ROW)
    assert done.returncode == 3 and done.stdout == ""
    assert "the disk is full" in done.stderr and "kit: `jj sparse` exited 3" in done.stderr


def test_an_experiment_needs_the_checkout_of_its_work(repository: Repository) -> None:
    r = repository
    work = made(r, "work", *ROW)
    shutil.rmtree(work / ".jj")
    done = r.tool("new_branch", "trial", "--inside", "work", "--rev", "@")
    assert done.returncode != 0 and "lost its .jj folder" in done.stderr
    assert "trial" not in workspaces(r) and not (work / ".worktrees").exists()


REFUSED = {
    "a name in use": (("work", *ROW), "a workspace work exists"),
    "a name in the log": (("taken", *ROW), "already logs a branch taken"),
    "a folder in the way": (("folder", *ROW), "exists"),
    "a revset of two commits": (("other", *ROW, "--rev", "main | work@"), "names 2 commits"),
    "an unknown revision": (("other", *ROW, "--rev", "nonsense"), "Revision `nonsense` doesn't exist"),
    "an empty revision": (("other", "--inside", "work", "--rev", ""), ""),
    "no row and no work": (("other",), "--owner"),
    "no purpose": (("other", "--owner", "tester"), "--purpose"),
    "a purpose of two lines": (("other", "--owner", "tester", "--purpose", "one\ntwo"), "one line without tabs"),
    "a purpose with a tab": (("other", "--owner", "tester", "--purpose", "one\ttwo"), "one line without tabs"),
    "an unknown work": (("other", "--inside", "missing", "--rev", "@"), "no workspace missing"),
    "the main checkout as work": (("other", "--inside", "default", "--rev", "@"), "names the main checkout"),
    "an experiment without a commit": (("other", "--inside", "work"), "--rev"),
    "an experiment with a row": (("other", "--inside", "work", "--rev", "@", *ROW), "cannot be used with"),
    "a source that is a file": (("other", *ROW, "--from", ".gitignore"), "is not a directory"),
    "a name with a folder": (("work/other", *ROW), "NAME takes letters"),
    "a name with a space": (("two words", *ROW), "NAME takes letters"),
    "a name that climbs": (("../other", *ROW), "NAME takes letters"),
}


@pytest.mark.parametrize("case", REFUSED)
def test_a_refused_call_makes_nothing(repository: Repository, case: str) -> None:
    words, reason = REFUSED[case]
    r = repository
    made(r, "work", *ROW)
    r.path("folder").mkdir()
    with (r.root / "branches.tsv").open("a") as log:
        log.write(f"taken\t2026-10-29\ttester\t{r.base}\tan earlier branch\n")
    before = r.logged(), workspaces(r), {str(path) for path in (r.root / ".worktrees").glob("**/other")}
    done = r.tool("new_branch", *words)
    assert done.returncode != 0 and done.stdout == "" and reason in done.stderr, done.stderr
    assert (r.logged(), workspaces(r), {str(path) for path in (r.root / ".worktrees").glob("**/other")}) == before


@pytest.mark.parametrize("colocate", [True, False])
def test_a_workspace_copies_listed_files_ignored_in_both_checkouts(tmp_path: Path, colocate: bool) -> None:
    r = Repository(tmp_path, colocate=colocate)
    (r.root / ".gitignore").write_text(".worktrees/\n.scratch/\ndownloads/\n")
    (r.root / ".worktreeinclude").write_text("/downloads/*\n!/downloads/scraped/\n/plain.txt\n")
    r.jj("commit", "-m", "lists")
    r.jj("bookmark", "set", "main", "-r", "@-")
    (r.root / "downloads/scraped").mkdir(parents=True)
    (r.root / "downloads/deep").mkdir()
    for name in ("downloads/with space.csv", "downloads/deep/new\nline.csv", "downloads/scraped/page.html", "plain.txt"):
        (r.root / name).write_text(name)
    work = made(r, "work", *ROW)
    experiment = made(r, "trial", "--inside", "work", "--rev", "@", at=work)
    listed = {".gitignore", ".worktreeinclude", "downloads/with space.csv", "downloads/deep/new\nline.csv"}
    for workspace in (work, experiment):
        assert set(files(workspace)) - {str(path.relative_to(work)) for path in experiment.rglob("*")} == listed, "neither the page nor the file that nothing ignores"
        assert r.jj("diff", "--summary", at=workspace) == ""
    (work / "downloads/with space.csv").write_text("an edit in the workspace")
    assert (r.root / "downloads/with space.csv").read_text() == "downloads/with space.csv"


def test_a_failed_copy_of_listed_files_refuses_to_publish_the_workspace(repository: Repository) -> None:
    (repository.root / ".worktreeinclude").write_text("/build/*\n")
    (repository.root / "build").mkdir()
    (repository.root / "build/output").write_text("ignored\n")
    (repository.tools / "cp").write_text("#!/bin/sh\nexit 1\n")
    (repository.tools / "cp").chmod(0o755)
    done = repository.tool("new_branch", "feature", *ROW)
    assert done.returncode != 0 and done.stdout == ""
    assert "could not finish copying files listed by .worktreeinclude" in done.stderr
    assert not (repository.root / "branches.tsv").exists()


def test_a_broad_include_keeps_workspace_metadata_separate(repository: Repository) -> None:
    r = repository
    ignore = r.root / ".gitignore"
    ignore.write_text(ignore.read_text() + "/.jj/\n")
    (r.root / ".worktreeinclude").write_text("*\n")
    r.jj("commit", "-m", "lists")
    r.jj("bookmark", "set", "main", "-r", "@-")
    marker = r.root / ".jj/only-in-main"
    marker.write_text("main metadata\n")
    workspace = made(r, "feature", *ROW)
    assert not (workspace / ".jj/only-in-main").exists()
    assert (workspace / ".jj/repo").is_file()
    assert Path(r.jj("root", at=workspace).strip()) == workspace


def test_ignored_copy_does_not_follow_a_symlink_in_the_requested_revision(repository: Repository) -> None:
    r = repository
    shared = r.root.parent / "shared"
    shared.mkdir()
    shared_file = shared / "data.csv"
    shared_file.write_text("shared\n")
    downloads = r.root / "downloads"
    downloads.symlink_to(shared)
    r.jj("commit", "-m", "shared downloads")
    old = r.commit("@-")
    downloads.unlink()
    ignore = r.root / ".gitignore"
    ignore.write_text(ignore.read_text() + "/downloads/\n")
    (r.root / ".worktreeinclude").write_text("/downloads/\n")
    r.jj("commit", "-m", "use local downloads")
    r.jj("bookmark", "set", "main", "-r", "@-")
    downloads.mkdir()
    (downloads / "data.csv").write_text("local\n")
    workspace = made(r, "feature", *ROW, "--rev", old)
    assert (workspace / "downloads").readlink() == shared
    assert shared_file.read_text() == "shared\n"
    assert r.jj("diff", "--summary", at=workspace) == ""


def test_ignored_copy_stays_ignored_in_the_requested_revision(repository: Repository) -> None:
    r = repository
    ignore = r.root / ".gitignore"
    ignore.write_text(ignore.read_text() + "/downloads/kept.csv\n")
    r.jj("commit", "-m", "ignore one download")
    old = r.commit("@-")
    ignore.write_text(ignore.read_text() + "/downloads/\n")
    (r.root / ".worktreeinclude").write_text("/downloads/\n")
    r.jj("commit", "-m", "ignore all downloads")
    r.jj("bookmark", "set", "main", "-r", "@-")
    downloads = r.root / "downloads"
    downloads.mkdir()
    (downloads / "kept.csv").write_text("already ignored\n")
    (downloads / "new.csv").write_text("ignored on main\n")
    workspace = made(r, "feature", *ROW, "--rev", old)
    assert (workspace / "downloads/kept.csv").read_text() == "already ignored\n"
    assert not (workspace / "downloads/new.csv").exists()
    assert r.jj("diff", "--summary", at=workspace) == ""


@pytest.mark.parametrize("dangling", [False, True])
def test_bad_include_file_is_reported_before_workspace_creation(repository: Repository, dangling: bool) -> None:
    include = repository.root / ".worktreeinclude"
    if dangling:
        include.symlink_to("absent-patterns")
    else:
        include.mkdir()
    done = repository.tool("new_branch", "feature", *ROW)
    assert done.returncode != 0 and done.stdout == ""
    assert str(include) in done.stderr
    assert not repository.path("feature").exists()
    assert "feature" not in workspaces(repository)


def test_a_listed_directory_does_not_copy_an_embedded_repository(repository: Repository) -> None:
    r = repository
    (r.root / ".worktreeinclude").write_text("/build/\n")
    build = r.root / "build"
    build.mkdir()
    embedded = build / "vendor"
    r.jj("git", "init", "--colocate", str(embedded))
    (embedded / "source.txt").write_text("vendored repository\n")
    (build / "output.txt").write_text("ordinary ignored file\n")
    workspace = made(r, "feature", *ROW)
    assert not (workspace / "build/vendor").exists()
    assert (workspace / "build/output.txt").read_text() == "ordinary ignored file\n"


def test_ignored_copy_excludes_files_tracked_by_noncolocated_main(tmp_path: Path) -> None:
    r = Repository(tmp_path, colocate=False)
    ignore = r.root / ".gitignore"
    ignored = ignore.read_text()
    ignore.write_text(ignored.replace("build/\n", ""))
    build = r.root / "build"
    build.mkdir()
    (build / "tracked.csv").write_text("tracked on main\n")
    r.jj("commit", "-m", "track a file in build")
    ignore.write_text(ignored)
    (r.root / ".worktreeinclude").write_text("/build/\n")
    r.jj("commit", "-m", "ignore new build files")
    r.jj("bookmark", "set", "main", "-r", "@-")
    (build / "ignored.csv").write_text("ignored in both revisions\n")
    workspace = made(r, "feature", *ROW, "--rev", r.base)
    assert not (workspace / "build/tracked.csv").exists()
    assert (workspace / "build/ignored.csv").read_text() == "ignored in both revisions\n"


def test_an_ignored_filename_can_start_with_git_pathspec_syntax(repository: Repository) -> None:
    r = repository
    name = ":(glob)prices.csv"
    ignore = r.root / ".gitignore"
    ignore.write_text(ignore.read_text() + "/:*.csv\n")
    (r.root / ".worktreeinclude").write_text("/:*.csv\n")
    r.jj("commit", "-m", "lists")
    r.jj("bookmark", "set", "main", "-r", "@-")
    (r.root / name).write_text("literal filename\n")
    workspace = made(r, "feature", *ROW)
    assert (workspace / name).read_text() == "literal filename\n"
    assert r.jj("diff", "--summary", at=workspace) == ""
