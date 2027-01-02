//! Folders of forgotten workspaces. `jj workspace forget` leaves the folder, and jj then no longer knows what it holds.
use crate::branches::{Kept, current_workspace, disposable, occupied, refuse, store, untracked, worktrees};
use crate::checkout::jj;
use crate::process::{Outcome, read_with_input};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// The IDs of every file in the commits that jj shows. git can delete the files of a hidden commit.
fn saved(root: &Path, git: &str) -> Outcome<HashSet<String>> {
    let heads = jj(root, &["log", "--no-graph", "-r", "visible_heads()", "-T", r#"commit_id ++ "\n""#])?;
    let objects = read_with_input(&["git", git, "rev-list", "--objects", "--no-object-names", "--stdin"], heads.as_bytes())?;
    Ok(objects.lines().map(str::to_owned).collect())
}

/// The files in `folder` whose content is in no commit, apart from those that a prune may delete.
fn unsaved(folder: &Path, root: &Path, git: &str, saved: &HashSet<String>) -> Outcome<Vec<PathBuf>> {
    let mut files = Vec::new();
    untracked(folder, folder, &HashSet::new(), &HashSet::new(), &mut files)?;
    let mut kept = Vec::new();
    for file in files {
        if !disposable(&file, folder, root)? {
            kept.push(file);
        }
    }
    kept.sort();
    let paths: Vec<String> = kept.iter().map(|file| folder.join(file).to_str().map(str::to_owned).ok_or_else(|| refuse(format_args!("{} is not UTF-8", file.display())))).collect::<Outcome<_>>()?;
    let ids = read_with_input(&["git", git, "hash-object", "--no-filters", "--stdin-paths"], paths.join("\n").as_bytes())?;
    let ids: Vec<&str> = ids.lines().collect();
    if ids.len() != kept.len() {
        return Err(refuse(format_args!("git named {} of {} files in {}", ids.len(), kept.len(), folder.display())));
    }
    Ok(kept.into_iter().zip(ids).filter(|(_, id)| !saved.contains(*id)).map(|(file, _)| file).collect())
}

/// Delete each forgotten folder whose files are all in commits. Return the others, with the reason.
pub fn clear(root: &Path, registered: &HashSet<&Path>) -> Outcome<Vec<(PathBuf, Kept)>> {
    let mut folders = Vec::new();
    worktrees(root, &mut folders)?; // a nested folder comes before its outer one
    let main_store = root.join(".jj/repo").canonicalize()?;
    folders.retain(|folder| {
        let ours = !registered.contains(folder.as_path()) && store(folder).is_ok_and(|store| store == main_store);
        ours && current_workspace(root, folder).is_ok_and(|workspace| workspace.is_none())
    });
    if folders.is_empty() {
        return Ok(Vec::new());
    }
    let git = format!("--git-dir={}", jj(root, &["git", "root"])?);
    let saved = saved(root, &git)?;
    let mut kept: Vec<(PathBuf, Kept)> = Vec::new();
    for folder in folders {
        let reason = if registered.iter().copied().chain(kept.iter().map(|(other, _)| other.as_path())).any(|other| other.starts_with(&folder)) {
            Kept::InUse("it holds another workspace's folder".to_owned())
        } else if occupied(&folder)? {
            Kept::InUse("a process runs in it".to_owned())
        } else {
            match unsaved(&folder, root, &git, &saved).as_deref() {
                Ok([]) => {
                    fs::remove_dir_all(&folder).map_err(|error| refuse(format_args!("{}: {error}", folder.display())))?;
                    eprintln!("deleted {}, whose workspace was forgotten", folder.display());
                    continue;
                }
                Ok([only]) => Kept::Unsaved(format!("no commit holds {}", only.display())),
                Ok([first, more @ ..]) => Kept::Unsaved(format!("no commit holds {} and {} more", first.display(), more.len())),
                Err(error) => Kept::Unsaved(format!("its check failed: {error}")),
            }
        };
        eprintln!("kept {}, whose workspace was forgotten: {reason}", folder.display());
        kept.push((folder, reason));
    }
    Ok(kept)
}
