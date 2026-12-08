mod archive;
mod auto_digest;
mod decision;
mod evidence;
mod hook;
mod import;
mod install;
mod lifecycle;
mod line_index;
mod project;
mod redact;
mod shell_write;
mod snapshot;
mod transcript;
mod turns;
mod view;
mod why;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Install the project hooks and record the initial file versions.
    Init,
    /// Receive a project hook payload on standard input.
    Hook { provider: Option<String> },
    /// List session IDs (open with show) and live snapshots.
    Log {
        #[arg(long)]
        session: Option<String>,
        /// Include individual imported records and technical metadata.
        #[arg(short, long)]
        verbose: bool,
    },
    /// List sessions, or inspect a session, turn, snapshot or imported record.
    Show {
        id: Option<String>,
        /// Include turn IDs and indexed transcript locations.
        #[arg(short, long)]
        verbose: bool,
    },
    /// Show journal counts and unfinished tool calls.
    Status,
    /// Interrupt unfinished calls from a session known to have ended.
    CloseSession {
        #[arg(value_parser = ["claude","codex"])]
        provider: String,
        session: String,
    },
    /// Install a local pre-commit hook to generate and stage decisions automatically.
    EnableDigest(auto_digest::Options),
    /// Generate and stage decisions for the current Git index (also usable in existing hooks).
    AutoDigest {
        #[command(flatten)]
        options: auto_digest::Options,
        /// Generate and scan notes without changing the index or writing notes.
        #[arg(long)]
        dry_run: bool,
    },
    /// Link a handwritten Markdown decision to selected changed lines in the Git index.
    Digest {
        #[arg(long, value_name = "MARKDOWN")]
        note: PathBuf,
        /// Additional scanner which reads the proposed note on stdin.
        #[arg(long, conflicts_with = "no_scan")]
        scanner: Option<PathBuf>,
        /// Explicitly publish the handwritten text without a secret scanner.
        #[arg(long)]
        no_scan: bool,
        /// Print the proposed note without creating it.
        #[arg(long)]
        dry_run: bool,
        /// Paths and optional 1-based ranges in the staged version.
        #[arg(required = true, value_name = "FILE[:LINE[-LINE]]")]
        targets: Vec<String>,
    },
    /// Explain the origin of a line, or list the origin ranges of a file.
    Why {
        #[arg(value_name = "FILE[:LINE]")]
        target: PathBuf,
    },
    /// Archive and index prior Claude Code and Codex sessions in the project SQLite journal.
    Import {
        /// Inspect only these JSONL transcripts (default: discover local sessions).
        files: Vec<PathBuf>,
        /// Inspect and count records without writing to the local journal.
        #[arg(long)]
        dry_run: bool,
    },
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::CloseSession { provider, session } => {
            lifecycle::close(&project::project_root()?, &provider, &session)
        }
        Command::EnableDigest(options) => auto_digest::enable(&project::project_root()?, &options),
        Command::AutoDigest { options, dry_run } => {
            auto_digest::run(&project::project_root()?, &options, dry_run)
        }
        Command::Digest {
            note,
            scanner,
            dry_run,
            targets,
            no_scan,
        } => decision::digest(
            &project::project_root()?,
            &note,
            scanner.as_deref(),
            no_scan,
            dry_run,
            &targets,
        ),
        Command::Import { files, dry_run } => import::run(files, dry_run),
        Command::Init => install::init(&project::project_root()?),
        Command::Hook { provider } => hook::run(&project::project_root()?, provider.as_deref()),
        Command::Log { session, verbose } => view::log(
            &view::reader(&project::project_root()?)?,
            session.as_deref(),
            verbose,
        ),
        Command::Show { id, verbose } => view::show(
            &view::reader(&project::project_root()?)?,
            id.as_deref(),
            verbose,
        ),
        Command::Status => view::status(&view::reader(&project::project_root()?)?),
        Command::Why { target } => why::run(&project::project_root()?, &target),
    }
}
