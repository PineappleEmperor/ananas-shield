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
    /// Scaffold a new step spec file from the canonical 0-15 template.
    SpecInit {
        /// Repository-relative path for the new spec file (must not already exist).
        path: PathBuf,
        /// Initialize in small-step mode (sections 0, 1, 2, 6, 12, 14) with a reason.
        #[arg(long, value_name = "WHY")]
        small: Option<String>,
        /// Override repository root directory.
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Validate a step spec file or all changed specs on the current branch.
    SpecCheck {
        /// Path to a single spec file to validate.
        #[arg(conflicts_with = "changed", required_unless_present = "changed")]
        path: Option<PathBuf>,
        /// Validate all changed specs on the current branch (stateless CI mode).
        #[arg(long, conflicts_with = "path", required_unless_present = "path")]
        changed: bool,
        /// Override base ref when using --changed.
        #[arg(long, requires = "changed")]
        base: Option<String>,
        /// Verify that test markers declared in section 6 exist in tracked test files.
        #[arg(long)]
        verify_tests: bool,
        /// Override repository root directory.
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Record a design-review stamp bound to a step spec file's SHA-256 hash.
    DesignStamp {
        /// Path to the step spec file.
        spec: PathBuf,
        /// Verdict value ("pass" or "fail").
        #[arg(
            long,
            conflicts_with = "verdict_file",
            required_unless_present = "verdict_file"
        )]
        verdict: Option<String>,
        /// Path to a file containing VERDICT, SPEC_SHA256, and MODEL lines.
        #[arg(long, conflicts_with = "verdict", required_unless_present = "verdict")]
        verdict_file: Option<PathBuf>,
        /// Model name that performed the design review (required with --verdict).
        #[arg(long)]
        model: Option<String>,
        /// Reviewer name stored in the stamp.
        #[arg(long, default_value = "design-reviewer")]
        reviewer: String,
        /// Override repository root directory.
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Record a post-build spec-review stamp bound to HEAD^{tree} and active specs.
    SpecReviewStamp {
        /// Verdict value ("pass" or "fail").
        #[arg(
            long,
            conflicts_with = "verdict_file",
            required_unless_present = "verdict_file"
        )]
        verdict: Option<String>,
        /// Path to a file containing VERDICT and optional TREE_SHA / SPEC_SHA256 lines.
        #[arg(long, conflicts_with = "verdict", required_unless_present = "verdict")]
        verdict_file: Option<PathBuf>,
        /// Reviewer name stored in the stamp.
        #[arg(long, default_value = "spec-reviewer")]
        reviewer: String,
        /// Override base ref for active spec detection.
        #[arg(long)]
        base: Option<String>,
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
    #[value(name = "spec_gate")]
    SpecGate,
    #[value(name = "session_start")]
    SessionStart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HarnessArg {
    Claude,
    Gemini,
    Antigravity,
}
