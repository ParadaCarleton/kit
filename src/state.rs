//! The JSON files in `~/.local/state/kit` that carry a tool's memory from one run to the next.
use crate::process::{Outcome, fail};
use serde::{Serialize, de::DeserializeOwned};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub fn path(home: &Path, name: &str) -> PathBuf {
    home.join(".local/state/kit").join(name)
}

/// What the last run saved, or nothing before the first one.
pub fn load<T: DeserializeOwned>(path: &Path) -> Outcome<Option<T>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(serde_json::from_str(&text).map_err(|error| fail(1, format!("kit: {}: {error}", path.display())))?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Replace the file in one step.
pub fn save<T: Serialize>(path: &Path, state: &T) -> Outcome {
    fs::create_dir_all(path.parent().expect("a file in the state folder"))?;
    let staging = path.with_extension("new");
    fs::write(&staging, serde_json::to_string(state).expect("the state has plain fields"))?;
    Ok(fs::rename(&staging, path)?)
}
