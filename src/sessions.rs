//! Claude Code's running sessions, and messages to them.
//!
//! Each session listens on an inbox socket (<https://code.claude.com/docs/en/cross-session-messaging>), which wakes an idle one.
//! Anthropic documents the socket without the format of a message: this is the form that Claude Code 2.1.358 reads.
use crate::process::{Outcome, fail};
use rustix::process::{Pid, test_kill_process};
use serde::Deserialize;
use std::fs;
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// An entry of Claude Code's registry of running sessions. A session without cross-session messages has no socket.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Running {
    pub pid: i32,
    pub session_id: String,
    pub name: Option<String>,
    messaging_socket_path: Option<PathBuf>,
    pub cwd: Option<PathBuf>,
}

/// The session in the registry's file `path`. Claude Code rewrites it at each change of the session's status, so a read can meet half of it.
fn entry(path: &Path) -> Option<Running> {
    for _ in 0..5 {
        if let Ok(session) = serde_json::from_str(&fs::read_to_string(path).ok()?) {
            return Some(session);
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    None
}

/// The sessions in the registry of `home`, which keeps the entry of a session that crashed.
pub fn registered(home: &Path) -> Vec<Running> {
    let Ok(entries) = fs::read_dir(home.join(".claude/sessions")) else { return Vec::new() };
    let paths = entries.filter_map(|entry| Some(entry.ok()?.path())).filter(|path| path.extension().is_some_and(|extension| extension == "json"));
    paths.filter_map(|path| entry(&path)).collect()
}

/// The sessions of `home` whose process runs.
pub fn running(home: &Path) -> Vec<Running> {
    registered(home).into_iter().filter(|session| Pid::from_raw(session.pid).is_some_and(|pid| test_kill_process(pid).is_ok())).collect()
}

impl Running {
    pub fn is(&self, name_or_id: &str) -> bool {
        self.session_id == name_or_id || self.name.as_deref() == Some(name_or_id)
    }

    /// Whether the session's folder is a checkout of the GitHub repository `name`, such as `owner/garden`.
    fn works_on(&self, name: &str) -> bool {
        let Some(folder) = &self.cwd else { return false };
        let Ok(remotes) = Command::new("git").arg("-C").arg(folder).args(["config", "--get-regexp", r"^remote\..*\.url$"]).output() else { return false };
        String::from_utf8_lossy(&remotes.stdout).lines().any(|remote| {
            let address = remote.trim_end_matches('/').trim_end_matches(".git").to_lowercase();
            address.strip_suffix(&name.to_lowercase()).is_some_and(|host| host.ends_with(['/', ':']))
        })
    }

    /// Put `text` in front of the session, in the tag by which Claude Code shows who sent a message. Without it the text looks like the user's own.
    pub fn tell(&self, text: &str) -> io::Result<()> {
        let path = self.messaging_socket_path.as_ref().ok_or_else(|| io::Error::other("the session takes no messages"))?;
        let mut inbox = UnixStream::connect(path)?;
        inbox.set_write_timeout(Some(Duration::from_secs(10)))?;
        writeln!(inbox, "{}", serde_json::json!({"type": "user", "message": {"role": "user", "content": format!("<cross-session-message from-name=\"kit\">\n{text}\n</cross-session-message>")}}))?;
        inbox.shutdown(Shutdown::Write)
    }
}

/// The first of `names_or_ids` that runs.
pub fn find<'a, 'b>(sessions: &'a [Running], names_or_ids: impl IntoIterator<Item = &'b str>) -> Option<&'a Running> {
    names_or_ids.into_iter().find_map(|name| sessions.iter().find(|session| session.is(name)))
}

/// The sessions that work in a checkout of the GitHub repository `name`.
pub fn on<'a>(sessions: &'a [Running], name: &str) -> Vec<&'a Running> {
    sessions.iter().filter(|session| session.works_on(name)).collect()
}

pub fn main(name_or_id: &str, text: &str) -> Outcome {
    let home = std::env::home_dir().ok_or_else(|| fail(1, "kit tell: no home directory"))?;
    let sessions = running(&home);
    let found: Vec<&Running> = sessions.iter().filter(|session| session.is(name_or_id)).collect();
    let [session] = found[..] else { return Err(fail(1, format!("kit tell: {} running sessions are called {name_or_id}", found.len()))) };
    session.tell(text).map_err(|error| fail(1, format!("kit tell: {name_or_id}: {error}")))
}
