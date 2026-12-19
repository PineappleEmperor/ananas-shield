use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "ananas-shield",
    version,
    about = "Cross-harness agent guardrails and governance"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Generate and structurally merge per-harness configuration from .agents/shield.toml.
    Sync {
        /// Check for drift without writing files.
        #[arg(long)]
        check: bool,
        /// Override repository root directory.
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Run a deterministic cross-harness hook guard reading JSON on stdin.
    Hook {
        /// Guard to execute.
        #[arg(value_enum)]
        guard: HookGuard,
        /// Explicitly select the calling harness instead of auto-detecting from stdin.
        #[arg(long, value_enum)]
        harness: Option<HarnessArg>,
    },
    /// Run repository verification commands and record a HEAD^{tree}-bound stamp.
    Verify {
        /// Override base ref for changed-file and prose detection.
        #[arg(long)]
        base: Option<String>,
        /// Allow verifying with uncommitted tracked changes.
        #[arg(long)]
        allow_dirty: bool,
        /// Override repository root directory.
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Record a prose/review verdict stamp bound to HEAD^{tree}.
    ReviewStamp {
        /// Verdict value ("pass" or "fail").
        #[arg(
            long,
            conflicts_with = "verdict_file",
            required_unless_present = "verdict_file"
        )]
        verdict: Option<String>,
        /// Path to a file containing VERDICT: pass|fail and optional TREE_SHA: <sha>.
        #[arg(long, conflicts_with = "verdict", required_unless_present = "verdict")]
        verdict_file: Option<PathBuf>,
        /// Reviewer name stored in the stamp.
        #[arg(long, default_value = "humanizer")]
        reviewer: String,
        /// Override repository root directory.
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Run the stdio JSON-RPC 2.0 read-before-edit governance MCP server.
    GovernanceMcp {
        /// Override repository root directory.
        #[arg(long)]
        root: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HookGuard {
    #[value(name = "no_stash")]
    NoStash,
    #[value(name = "no_noverify")]
    NoNoverify,
    #[value(name = "verify_gate")]
    VerifyGate,
    #[value(name = "stop_verify")]
    StopVerify,
    #[value(name = "governed_write")]
    GovernedWrite,
    #[value(name = "governed_err")]
    GovernedErr,
    #[value(name = "session_start")]
    SessionStart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HarnessArg {
    Claude,
    Gemini,
    Antigravity,
}
