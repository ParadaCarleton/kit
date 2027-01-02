//! Install this binary and the links that keep each tool's own name working.
use crate::process::{Outcome, fail};
use std::fs;
use std::path::Path;

/// The tools that sessions, ssh and jj call by path in `~/.claude/bin`. `command-scope` stays a script of its own there: every
/// Claude Code command runs through it, so a bad build of `kit` must not reach it.
const LINKS: [&str; 5] = ["find-macdev", "jj-git", "review", "transcripts", "wait-until"];

/// Put a new file at `path` in one step: other sessions call these tools at any moment.
fn replace(path: &Path, make: impl FnOnce(&Path) -> std::io::Result<()>) -> std::io::Result<()> {
    let staging = tempfile::tempdir_in(path.parent().expect("install paths have a parent directory"))?;
    let new = staging.path().join("replacement");
    make(&new)?;
    fs::rename(&new, path)
}

fn install(source: &Path, home: &Path) -> std::io::Result<()> {
    let executables = home.join(".local/bin");
    let links = home.join(".claude/bin");
    fs::create_dir_all(&executables)?;
    fs::create_dir_all(&links)?;
    let binary = executables.join("kit");
    replace(&binary, |new| fs::copy(source, new).map(drop))?;
    for name in LINKS {
        replace(&links.join(name), |new| std::os::unix::fs::symlink(&binary, new))?;
    }
    Ok(())
}

pub fn main() -> Outcome {
    let home = std::env::home_dir().ok_or_else(|| fail(1, "kit install: no home directory"))?;
    Ok(install(&std::env::current_exe()?, &home)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_creates_the_directories_and_replaces_existing_tools() {
        let home = tempfile::TempDir::new().unwrap();
        let source = home.path().join("built");
        for content in ["one", "two"] {
            fs::write(&source, content).unwrap();
            install(&source, home.path()).unwrap();
            for name in LINKS {
                assert_eq!(fs::read_to_string(home.path().join(".claude/bin").join(name)).unwrap(), content);
            }
        }
        assert_eq!(fs::read_dir(home.path().join(".claude/bin")).unwrap().count(), LINKS.len());
    }

    #[test]
    fn overlapping_replacements_use_distinct_staging_paths() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("kit");
        replace(&path, |first| {
            fs::write(first, "first")?;
            replace(&path, |second| fs::write(second, "second"))?;
            assert_eq!(fs::read_to_string(&path)?, "second");
            Ok(())
        }).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first");
    }
}
