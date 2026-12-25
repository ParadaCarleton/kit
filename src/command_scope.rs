//! Run one Claude Code command in its own systemd scope, beside the caller's unit in the same slice.
//!
//! systemd-oomd kills whole units: a command that eats the memory then dies alone, and the Claude session stays.
//! The command always runs once, in the caller's unit when systemd does not answer.
use crate::process::{Failure, fail, token};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

const MANAGER: [&str; 3] = ["org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager"];

fn cgroup() -> Option<String> {
    std::fs::read_to_string("/proc/self/cgroup").ok()
}

/// The innermost slice of a cgroup path.
fn slice_of(cgroup: &str) -> Option<&str> {
    cgroup.trim_end().rsplit('/').skip(1).find(|part| part.ends_with(".slice"))
}

/// Ask systemd for a scope that holds this process, and wait for the move: a child started before it would stay behind.
fn enter_scope() -> Option<()> {
    let before = cgroup()?;
    let slice = slice_of(&before)?;
    let (unit, pid) = (format!("{}.scope", token("claude-command")), std::process::id().to_string());
    let mut call = Command::new("timeout");
    call.args(["5", "busctl", "--user", "--quiet", "call"]).args(MANAGER).args(["StartTransientUnit", "ssa(sv)a(sa(sv))", &unit, "fail", "4"]);
    call.args(["Description", "s", "Claude Code command", "PIDs", "au", "1", &pid, "Slice", "s", slice, "CollectMode", "s", "inactive-or-failed", "0"]);
    let answered = call.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().ok()?.success();
    if answered {
        for _ in 0..500 {
            if cgroup()? != before {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    Some(())
}

/// Replace this process with a shell that runs `command`. Return only the failure to start it.
pub fn main(command: &OsStr) -> Failure {
    let _ = enter_scope();
    // Claude Code writes a Bash-tool command for the shell of the snapshot it sources; hooks and MCP servers are for bash.
    let shell = if memchr::memmem::find(command.as_bytes(), b"/shell-snapshots/snapshot-zsh-").is_some() { "zsh" } else { "bash" };
    fail(127, format!("command-scope: {shell}: {}", Command::new(shell).arg("-c").arg(command).exec()))
}

#[cfg(test)]
mod tests {
    use super::slice_of;

    #[test]
    fn the_innermost_slice_holds_the_new_scope() {
        assert_eq!(slice_of("0::/user.slice/user-1000.slice/user@1000.service/app.slice/term.scope\n"), Some("app.slice"));
        assert_eq!(slice_of("0::/user.slice/user@1000.service/background.slice/warmd.service/child\n"), Some("background.slice"));
        assert_eq!(slice_of("0::/\n"), None);
    }
}
