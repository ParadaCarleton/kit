//! Child processes: every failure is a value the caller handles.
use std::fmt;
use std::process::{Command, Stdio};

/// Why a command of this tool ends: its exit code, and the line for stderr. None: the tool already printed its own.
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

/// The words of a failed command in its message; the later ones are long templates.
const SHOWN_WORDS: usize = 6;

fn command<S: AsRef<str>>(words: &[S]) -> Command {
    let mut command = Command::new(words[0].as_ref());
    command.args(words[1..].iter().map(AsRef::as_ref));
    command
}

fn finished<S: AsRef<str>>(words: &[S], result: std::io::Result<std::process::Output>) -> Outcome<std::process::Output> {
    let output = result.map_err(|error| fail(127, format!("{}: {error}", words[0].as_ref())))?;
    if output.status.success() {
        return Ok(output);
    }
    // The child's own error can be empty or lost in a filter, so name the command that ended the tool.
    let code = shell_code(output.status);
    let shown: Vec<&str> = words.iter().map(AsRef::as_ref).take(SHOWN_WORDS).collect();
    Err(fail(code, format!("kit: `{}{}` exited {code}", shown.join(" "), if words.len() > SHOWN_WORDS { " …" } else { "" })))
}

/// Run `words` and return its stdout without the final newlines. Its stderr goes to ours.
pub fn read<S: AsRef<str>>(words: &[S]) -> Outcome<String> {
    let output = finished(words, command(words).stderr(Stdio::inherit()).output())?;
    Ok(String::from_utf8_lossy(&output.stdout).trim_end_matches('\n').to_owned())
}

/// Run `words` and drop its stdout. Its stderr goes to ours.
pub fn quiet<S: AsRef<str>>(words: &[S]) -> Outcome {
    finished(words, command(words).stdout(Stdio::null()).stderr(Stdio::inherit()).output()).map(drop)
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
        let failure = quiet(&["sh", "-c", "exit 3", "a", "b", "c", "long template"]).unwrap_err();
        assert_eq!((failure.code, failure.message.as_deref()), (3, Some("kit: `sh -c exit 3 a b c …` exited 3")));
        assert_eq!(read(&["false"]).unwrap_err().message.as_deref(), Some("kit: `false` exited 1"));
    }
}
