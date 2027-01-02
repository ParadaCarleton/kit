//! Tell sessions about unsaved work in the folders of their finished workspaces.
use crate::process::{Outcome, fail};
use crate::sessions::{Running, find, running};
use crate::state;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A finished workspace that holds unsaved work, and the name of the session that made it.
pub struct Unsaved {
    pub owner: String,
    pub folder: PathBuf,
    pub reason: String,
}

/// The first and the last reminder of one folder.
#[derive(Serialize, Deserialize)]
struct Told {
    first: Timestamp,
    last: Timestamp,
}

impl Told {
    /// A reminder repeats after a day, then each time at double the age.
    fn repeats(&self, now: Timestamp) -> bool {
        now.duration_since(self.last) >= self.last.duration_since(self.first).max(SignedDuration::from_hours(24))
    }
}

fn message(unsaved: &[&Unsaved]) -> String {
    let lines: Vec<String> = unsaved.iter().map(|one| format!("- {} (made by {}): {}", one.folder.display(), one.owner, one.reason)).collect();
    format!("Unsaved work in folders whose PR landed or closed (from `kit branches --prune`). Commit or move what is worth keeping, then delete the folder. \
Files that jj ignores are in no commit.\n{}", lines.join("\n"))
}

/// Tell each owner, or `fallback` when the owner does not run. A folder waits for the next run while neither does.
pub fn remind(root: &Path, mut unsaved: Vec<Unsaved>, fallback: &str) -> Outcome {
    unsaved.sort_by(|left, right| left.folder.cmp(&right.folder));
    let home = std::env::home_dir().ok_or_else(|| fail(1, "kit branches: no home directory"))?;
    let path = state::path(&home, "reminders.json");
    let mut told: BTreeMap<PathBuf, Told> = state::load(&path)?.unwrap_or_default();
    told.retain(|folder, _| !folder.starts_with(root) || unsaved.iter().any(|one| one.folder == *folder));
    let sessions = running(&home);
    let now = Timestamp::now();
    let mut heard: BTreeMap<&str, (&Running, Vec<&Unsaved>)> = BTreeMap::new();
    for one in unsaved.iter().filter(|one| told.get(&one.folder).is_none_or(|told| told.repeats(now))) {
        if let Some(session) = find(&sessions, [one.owner.as_str(), fallback]) {
            heard.entry(&session.session_id).or_insert((session, Vec::new())).1.push(one);
        }
    }
    for (session, unsaved) in heard.into_values() {
        match session.tell(&message(&unsaved)) {
            Ok(()) => for one in unsaved {
                told.entry(one.folder.clone()).or_insert(Told { first: now, last: now }).last = now;
            },
            Err(error) => eprintln!("kit branches: session {}: {error}", session.session_id),
        }
    }
    state::save(&path, &told)
}
