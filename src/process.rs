//! Child processes: every failure is a value the caller handles.
use std::fmt;
use std::io::{self, Read, Seek, Write};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

/// A tool failure carries its exit code and optional diagnostic.
#[derive(Debug)]
pub struct Failure {
    pub code: u8,
    pub message: Option<String>,
}

impl fmt::Display for Failure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.message.as_deref().unwrap_or("a command failed"))
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        fail(1, error.to_string())
    }
}

pub type Outcome<T = ()> = Result<T, Failure>;

pub fn fail(code: u8, message: impl Into<String>) -> Failure {
    Failure { code, message: Some(message.into()) }
}

/// The exit code of a finished child as a shell reports it: 128 + N after signal N.
pub fn shell_code(status: std::process::ExitStatus) -> u8 {
    use std::os::unix::process::ExitStatusExt;
    let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    u8::try_from(code).unwrap_or(1)
}

fn command<S: AsRef<str>>(words: &[S]) -> Command {
    let mut command = Command::new(words[0].as_ref());
    command.args(words[1..].iter().map(AsRef::as_ref));
    command
}

/// The subcommands of `jj` and `gh` that take a second one.
const GROUPS: [&str; 7] = ["bookmark", "file", "git", "op", "pr", "repo", "workspace"];

/// The program and its subcommand, such as `jj file show`. Argument values stay out: a commit message can be long or private.
fn command_name<S: AsRef<str>>(words: &[S]) -> String {
    let mut words = words.iter().map(AsRef::as_ref).peekable();
    let mut name = vec![words.next().unwrap_or_default()];
    while let Some(option) = words.next_if(|word| word.starts_with("--")) {
        if matches!(option, "--at-op" | "--repository") {
            words.next();
        }
    }
    let plain = |word: &&str| word.starts_with(|first: char| first.is_ascii_lowercase()) && word.bytes().all(|byte| matches!(byte, b'a'..=b'z' | b'-'));
    let verb = words.next_if(plain);
    let action = verb.filter(|verb| GROUPS.contains(verb)).and_then(|_| words.next_if(plain));
    name.extend(verb.into_iter().chain(action));
    name.join(" ")
}

fn finished<S: AsRef<str>>(words: &[S], result: std::io::Result<std::process::Output>) -> Outcome<std::process::Output> {
    let output = result.map_err(|error| fail(127, format!("kit: `{}`: {error}", command_name(words))))?;
    if output.status.success() {
        return Ok(output);
    }
    let code = shell_code(output.status);
    Err(fail(code, format!("kit: `{}` exited {code}", command_name(words))))
}

/// Run `words` and return its stdout without the final newlines. Its stderr goes to ours.
pub fn read<S: AsRef<str>>(words: &[S]) -> Outcome<String> {
    let stdout = read_bytes(words)?;
    Ok(String::from_utf8_lossy(&stdout).trim_end_matches('\n').to_owned())
}

/// Run `words` and return its stdout as bytes. Its stderr goes to ours.
pub fn read_bytes<S: AsRef<str>>(words: &[S]) -> Outcome<Vec<u8>> {
    finished(words, command(words).stderr(Stdio::inherit()).output()).map(|output| output.stdout)
}

/// Run `words` with `input` on its stdin, and return its stdout. Its stderr goes to ours.
pub fn read_with_input<S: AsRef<str>>(words: &[S], input: &[u8]) -> Outcome<String> {
    let mut file = tempfile::tempfile()?; // a pipe could block both sides
    file.write_all(input)?;
    file.rewind()?;
    let output = finished(words, command(words).stdin(file).stderr(Stdio::inherit()).output())?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Run `words` in `directory` and return its stdout as bytes. Its stderr goes to ours.
pub fn read_in<S: AsRef<str>>(directory: &std::path::Path, words: &[S]) -> Outcome<Vec<u8>> {
    finished(words, command(words).current_dir(directory).stderr(Stdio::inherit()).output()).map(|output| output.stdout)
}

/// Run `words` in `directory` and drop its output. Show its stderr only when it fails, for a command that warns about its normal work.
pub fn hushed_in<S: AsRef<str>>(directory: &std::path::Path, words: &[S]) -> Outcome {
    let result = command(words).current_dir(directory).output();
    if let Some(output) = result.as_ref().ok().filter(|output| !output.status.success()) {
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }
    finished(words, result).map(drop)
}

/// Run `words` and drop its stdout. Its stderr goes to ours.
pub fn quiet<S: AsRef<str>>(words: &[S]) -> Outcome {
    finished(words, command(words).stdout(Stdio::null()).stderr(Stdio::inherit()).output()).map(drop)
}

/// Forward stderr as it arrives, including prompts without a newline. Keep a copy for the retry check.
fn forward_stderr(mut source: impl Read) -> io::Result<Vec<u8>> {
    let mut captured = Vec::new();
    let mut buffer = [0; 8192];
    loop {
        match source.read(&mut buffer) {
            Ok(0) => return Ok(captured),
            Ok(size) => {
                let bytes = &buffer[..size];
                io::stderr().write_all(bytes)?;
                captured.extend_from_slice(bytes);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Run the command with no input or stdout. Wait for the child even if forwarding stderr fails.
fn quiet_capture_stderr(command: &mut Command) -> io::Result<Output> {
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
    let stderr = forward_stderr(child.stderr.take().expect("stderr is piped"));
    let status = child.wait()?;
    Ok(Output { status, stdout: Vec::new(), stderr: stderr? })
}

/// Run `words`, drop stdout and forward stderr. Retry a failure accepted by `retryable` after the next delay in `waits`.
/// The caller must permit repeating work from a partially successful attempt.
pub fn quiet_with_retries<S: AsRef<str>>(words: &[S], retryable: impl Fn(&Output) -> bool, waits: &[Duration]) -> Outcome {
    let mut waits = waits.iter();
    loop {
        let result = quiet_capture_stderr(&mut command(words));
        if result.as_ref().is_ok_and(|output| !output.status.success() && retryable(output))
            && let Some(wait) = waits.next()
        {
            std::thread::sleep(*wait);
            continue;
        }
        return finished(words, result).map(drop);
    }
}

/// Run `words` with our stdout and stderr.
pub fn show<S: AsRef<str>>(words: &[S]) -> Outcome {
    finished(words, command(words).stdout(Stdio::inherit()).stderr(Stdio::inherit()).output()).map(drop)
}

/// A token that no other run carries. `jj` records it in the operation of the command it was passed to.
pub fn token(prefix: &str) -> String {
    let nanoseconds = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |time| time.as_nanos());
    format!("{prefix}-{}-{nanoseconds}", std::process::id())
}

/// The jj template condition for an operation of the command that carried `token`. The newest such operation is the command's
/// own: when two commands end at once, the next one reconciles their operations first, under its own arguments. The condition
/// splits the token, because a search for it can be that next command and must not find itself.
pub fn carries(token: &str) -> String {
    let (head, tail) = token.split_at(token.len() / 2);
    format!(r#"!snapshot && attributes.contains("{head}" ++ "{tail}")"#)
}

/// Stop an HTTP transfer of Git after a silent minute, in this process and its children. A caller can set the interval in seconds.
pub fn limit_silent_http() -> Outcome {
    let seconds = std::env::var("GIT_HTTP_LOW_SPEED_TIME").ok().filter(|text| !text.is_empty()).unwrap_or_else(|| "60".to_owned());
    if seconds.starts_with('0') || !seconds.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(fail(64, "GIT_HTTP_LOW_SPEED_TIME must be a positive number of seconds"));
    }
    // SAFETY: called first in `main-commit` and `land-pr`, before any thread starts.
    unsafe {
        std::env::set_var("GIT_HTTP_LOW_SPEED_TIME", seconds);
        std::env::set_var("GIT_HTTP_LOW_SPEED_LIMIT", "1");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_command_is_named_with_its_exit_code() {
        let failure = quiet(&["sh", "-c", "exit 3"]).unwrap_err();
        assert_eq!((failure.code, failure.message.as_deref()), (3, Some("kit: `sh` exited 3")));
        assert_eq!(read(&["false"]).unwrap_err().message.as_deref(), Some("kit: `false` exited 1"));
    }

    #[test]
    fn command_names_omit_option_values_and_other_payloads() {
        assert_eq!(command_name(&["jj", "--ignore-working-copy", "--repository", "/private/path", "workspace", "list"]), "jj workspace list");
        assert_eq!(command_name(&["jj", "--at-op", "operation-id", "--quiet", "git", "push", "--remote", "github"]), "jj git push");
        assert_eq!(command_name(&["git", "--git-dir=/private/path", "push", "lowercase-remote"]), "git push");
        assert_eq!(command_name(&["gh", "pr", "view", "12"]), "gh pr view");
        assert_eq!(command_name(&["jj", "commit", "-m", "private words"]), "jj commit");
    }
}
