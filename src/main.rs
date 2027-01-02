//! `kit`: the workflow tools of one laptop in one binary. A link named after a command runs that command, so
//! `wait-until -i 60 -- CHECK` and `kit wait-until -i 60 -- CHECK` are the same call.
mod branches;
mod checkout;
mod find_macdev;
mod github;
mod install;
mod jj_git;
mod land_pr;
mod leftovers;
mod main_commit;
mod new_branch;
mod pr_comments;
mod process;
mod rebase_onto_main;
mod reminders;
mod review;
mod sessions;
mod sign_pr;
mod state;
mod transcripts;
mod wait_until;

use clap::{CommandFactory, Parser, Subcommand};
use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "kit", version, about = "Workflow tools: landing, reviews, transcripts, waiting")]
struct Kit {
    #[command(subcommand)]
    tool: Tool,
}

#[derive(Subcommand)]
enum Tool {
    /// Run a check every few seconds until it exits 0, then print its output
    WaitUntil(wait_until::Arguments),
    /// Search past agent conversations, newest first
    Transcripts(transcripts::Arguments),
    /// Adversarial review of a change by its slice's persistent Codex session
    #[command(after_help = review::HELP)]
    Review {
        /// SLICE REVSET, or `show`, `reset`, `audit` or `reply` with their arguments
        #[arg(required = true, num_args = 1..)]
        words: Vec<String>,
    },
    /// Find the Mac behind `macdev` and `lima-dev` by its SSH host key
    FindMacdev {
        /// Open a TCP stream to this port of the Mac, as an ssh `ProxyCommand`
        #[arg(long, value_name = "PORT")]
        connect: Option<u16>,
    },
    /// List every jj workspace and logged branch with its status, and delete the landed ones
    #[command(after_help = branches::HELP)]
    Branches {
        /// Only the `active` and `empty` rows
        #[arg(long)]
        open: bool,
        /// Forget and delete each `landed` or `closed` workspace that holds nothing worth keeping
        #[arg(long)]
        prune: bool,
        /// Tell the owner of each landed or closed workspace that holds unsaved work, or this session when the owner does not run
        #[arg(long, value_name = "SESSION", requires = "prune")]
        remind: Option<String>,
    },
    /// Create a jj workspace for a branch and log it, or one for an experiment inside another workspace
    #[command(name = "new_branch", after_help = new_branch::HELP)]
    NewBranch(new_branch::Arguments),
    /// Install this binary as `~/.local/bin/kit`, with a link for each tool that sessions call by name
    Install,
    /// Run git for jj, without force for the branches that PRs land on
    #[command(after_help = jj_git::HELP, disable_help_flag = true)]
    JjGit {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        words: Vec<OsString>,
    },
    /// Commit the named Markdown files straight onto main and push them
    MainCommit { message: String, files: Vec<String> },
    /// Merge one reviewed PR into main at its reviewed commit, retarget its stacked PRs and delete its branch
    LandPr {
        #[arg(value_parser = clap::value_parser!(u32))]
        pr: u32,
        /// Land only this validated head
        #[arg(long, value_name = "COMMIT", value_parser = commit_id)]
        expect_head: Option<String>,
    },
    /// End a PR's description with the session that opened it (a Claude Code hook)
    #[command(after_help = sign_pr::HELP)]
    SignPr,
    /// Put a message in front of a running Claude Code session on this machine, and wake it if it is idle
    Tell {
        /// The session's name or ID
        session: String,
        text: String,
    },
    /// Tell each Claude Code session about new comments and reviews on the PRs that it opened
    #[command(after_help = pr_comments::HELP)]
    PrComments {
        /// The session that hears of a PR whose own session is unknown or does not run
        #[arg(long, value_name = "SESSION")]
        fallback: Option<String>,
    },
    /// Rebase your branches onto main; refuse when that would move another session's work
    #[command(after_help = rebase_onto_main::HELP)]
    RebaseOntoMain(rebase_onto_main::Arguments),
}

/// A full commit id.
fn commit_id(text: &str) -> Result<String, String> {
    let full = text.len() == 40 && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if full { Ok(text.to_owned()) } else { Err("give the full 40-digit commit id".to_owned()) }
}

/// The command line with the tool's name in front when the binary runs through a link named after a tool.
fn arguments(mut words: Vec<OsString>) -> Vec<OsString> {
    let name = words.first().and_then(|word| Path::new(word).file_name()).map_or_default(|name| name.to_string_lossy().into_owned());
    if Kit::command().find_subcommand(&name).is_some() {
        words.splice(0..1, ["kit".into(), name.into()]);
    }
    words
}

fn main() -> ExitCode {
    let kit = Kit::try_parse_from(arguments(std::env::args_os().collect())).unwrap_or_else(|error| {
        let code = if error.use_stderr() { usage_code(&error) } else { 0 };
        let _ = error.print();
        std::process::exit(code)
    });
    let outcome = match kit.tool {
        Tool::WaitUntil(arguments) => wait_until::main(&arguments),
        Tool::Transcripts(arguments) => transcripts::main(&arguments),
        Tool::Review { words } => review::main(&words),
        Tool::FindMacdev { connect } => find_macdev::main(connect),
        Tool::Branches { open, prune, remind } => branches::main(open, prune, remind.as_deref()),
        Tool::NewBranch(arguments) => new_branch::main(&arguments),
        Tool::Install => install::main(),
        Tool::JjGit { words } => jj_git::main(words),
        Tool::MainCommit { message, files } => main_commit::main(&message, &files),
        Tool::LandPr { pr, expect_head } => land_pr::main(&pr.to_string(), expect_head.as_deref()),
        Tool::SignPr => sign_pr::main(),
        Tool::Tell { session, text } => sessions::main(&session, &text),
        Tool::PrComments { fallback } => pr_comments::main(fallback.as_deref()),
        Tool::RebaseOntoMain(arguments) => rebase_onto_main::main(&arguments),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            if let Some(message) = failure.message {
                eprintln!("{message}");
            }
            ExitCode::from(failure.code)
        }
    }
}

/// The exit code for a wrong command line: 64 for the landing tools, 2 for the others.
fn usage_code(_: &clap::Error) -> i32 {
    let words: Vec<String> = arguments(std::env::args_os().collect()).iter().map(|word| word.to_string_lossy().into_owned()).collect();
    if matches!(words.get(1).map(String::as_str), Some("main-commit" | "land-pr")) { 64 } else { 2 }
}
