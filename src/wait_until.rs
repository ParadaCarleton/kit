//! Run a check every few seconds until it exits 0, then print its output.
use crate::process::{Failure, Outcome, fail, shell_code};
use clap::Args;
use regex::Regex;
use std::io::Read;
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

/// A single COMMAND word runs as a bash snippet under `set -e -o pipefail`: it passes only when every command in it passes.
/// A check that exits 126 or 127 (cannot run, or not found) stops the wait at once with its output.
/// Start it with the Bash tool's `run_in_background`; its exit notifies the session.
#[derive(Args)]
pub struct Arguments {
    /// Seconds between checks
    #[arg(short, value_name = "SECONDS", default_value = "60", value_parser = interval)]
    interval: Duration,
    /// Give up after this many seconds and exit 124 (0: never)
    #[arg(short = 't', value_name = "SECONDS", default_value_t = 0)]
    limit: u64,
    /// COMMAND ARG..., or one shell snippet
    #[arg(required = true, trailing_var_arg = true)]
    command: Vec<String>,
}

/// Parse the delay between checks in seconds, including fractional seconds.
fn interval(text: &str) -> Result<Duration, String> {
    let seconds = text.parse::<f64>().map_err(|error| error.to_string())?;
    Duration::try_from_secs_f64(seconds).map_err(|error| error.to_string())
}

/// Why `command` would wait forever or pass at once, or None.
fn trap_in(command: &[String]) -> Option<&'static str> {
    let matches = |pattern: &str, text: &str| Regex::new(pattern).expect("a literal pattern").is_match(text);
    if matches(r"pgrep -[a-z]*f", &command.join(" ")) {
        return Some(
            "pgrep -f matches this waiter's own command line, so the wait never ends.\n\
             Wait on a PID with 'kill -0 PID', or run the watched command itself with run_in_background.",
        );
    }
    match command {
        [shell, flag, ..] if flag == "-c" && matches(r"(^|/)(sh|bash|zsh|dash)$", shell) => {
            Some("pass the snippet as one argument instead of SHELL -c; it then runs under set -e -o pipefail.")
        }
        [snippet] if matches(r"(^|[;&|(\n])\s*!\s", snippet) => Some(
            "set -e ignores '! COMMAND', so the snippet passes at once. Write 'if COMMAND; then exit 1; fi' or 'test ! -e PATH'.",
        ),
        [snippet] if matches(r#"[;\n]\s*[A-Za-z_]+=["]?[$][?]"#, snippet) => Some(
            "set -e ends the snippet when a command fails, so '; code=$?' never sees a failure and the wait never ends. Write 'COMMAND || code=$?'.",
        ),
        _ => None,
    }
}

/// Run the check once; return its status with its stdout and stderr in the order written.
fn check(command: &[String]) -> std::io::Result<(ExitStatus, String)> {
    let (mut reader, writer) = std::io::pipe()?;
    let mut bash = Command::new("bash");
    match command {
        [snippet] => bash.args(["-e", "-o", "pipefail", "-c", snippet]),
        words => bash.args(["-c", r#""$@""#, "wait-until"]).args(words), // bash also finds builtins such as `test`
    };
    let mut child = bash.stdout(writer.try_clone()?).stderr(writer).spawn()?;
    drop(bash); // closes our copies of the pipe's write end
    let mut output = Vec::new();
    reader.read_to_end(&mut output)?;
    Ok((child.wait()?, String::from_utf8_lossy(&output).trim_end_matches('\n').to_owned()))
}

pub fn main(arguments: &Arguments) -> Outcome {
    if let Some(trap) = trap_in(&arguments.command) {
        return Err(fail(2, format!("wait-until: {trap}")));
    }
    let start = Instant::now();
    loop {
        let (status, output) = check(&arguments.command)?;
        let code = shell_code(status);
        if status.success() {
            println!("{output}");
            return Ok(());
        }
        if matches!(code, 126 | 127) {
            println!("wait-until: the check cannot run (exit {code}); output:\n{output}");
            return Err(Failure { code, message: None });
        }
        if arguments.limit > 0 && start.elapsed().as_secs() >= arguments.limit {
            println!("wait-until: timed out after {}s; last output:\n{output}", arguments.limit);
            return Err(Failure { code: 124, message: None });
        }
        std::thread::sleep(arguments.interval);
    }
}
