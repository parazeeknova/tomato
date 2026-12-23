//! Cached git hooks and automatic base-10 commit versioning CLI for Tomato Live.

#![allow(clippy::print_stderr)]

mod cache;
mod commit_msg;
mod naming;
mod runner;
mod version;

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "repo_hooks",
    version,
    about = "Cached git hooks and auto-versioning CLI for Tomato Live"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run pre-commit checks (`snake_case`, cached fmt/clippy/tests, auto-version bump).
    PreCommit,
    /// Validate a git commit message file against `<type>[<SCOPE>]: <summary>`.
    CommitMsg {
        /// Path to the commit message file passed by Git.
        msg_file: PathBuf,
    },
    /// Manually bump the repository version across tracked files.
    Bump {
        /// Preview the next version without modifying files.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show current version, next version, and hook cache status.
    Status,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let cwd = match env::current_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("[hooks] error: failed to determine current directory: {err}");
            return ExitCode::FAILURE;
        },
    };

    let result = match cli.command {
        Command::PreCommit => runner::run_pre_commit(&cwd),
        Command::CommitMsg { msg_file } => runner::run_commit_msg(&msg_file),
        Command::Bump { dry_run } => runner::run_bump(&cwd, dry_run),
        Command::Status => runner::run_status(&cwd),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("[hooks] error: {err}");
            ExitCode::FAILURE
        },
    }
}
