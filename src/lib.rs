pub mod cli;
pub mod config;
pub mod error;
pub mod git;
pub mod governance;
pub mod hook;
pub mod shell;
pub mod sync;
pub mod verify;

use std::path::PathBuf;

use cli::{Cli, Command};
use error::{Result, ShieldError};
use git::GitRepo;

pub fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Sync { check, root } => {
            let repo_root = resolve_repo_root(root)?;
            let report = sync::run_sync(&repo_root, check)?;
            if check && !report.drifted.is_empty() {
                let files = report
                    .drifted
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(ShieldError::CommandFailed(format!(
                    "sync drift detected: {files}"
                )));
            }
            Ok(())
        }
        Command::Hook { guard, harness } => hook::run_hook(guard, harness),
        Command::Verify {
            base,
            allow_dirty,
            root,
        } => {
            let repo_root = resolve_repo_root(root)?;
            let stamp = verify::run_verify(&repo_root, base.as_deref(), allow_dirty)?;
            if stamp.prose_gate_enabled && stamp.prose_changed {
                println!(
                    "verified tree {} (review-stamp required for {} prose file(s): {})",
                    stamp.tree_sha,
                    stamp.prose_files.len(),
                    stamp.prose_files.join(", ")
                );
            } else {
                println!(
                    "verified tree {} (review-stamp not required)",
                    stamp.tree_sha
                );
            }
            Ok(())
        }
        Command::ReviewStamp {
            verdict,
            verdict_file,
            reviewer,
            root,
        } => {
            let repo_root = resolve_repo_root(root)?;
            let stamp = verify::run_review_stamp(
                &repo_root,
                verdict.as_deref(),
                verdict_file.as_deref(),
                &reviewer,
            )?;
            println!(
                "recorded review-stamp {} for tree {} (reviewer: {})",
                stamp.verdict, stamp.tree_sha, stamp.reviewer
            );
            Ok(())
        }
        Command::GovernanceMcp { .. } => {
            Err(ShieldError::NotImplemented("governance-mcp".to_owned()))
        }
    }
}

fn resolve_repo_root(root: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = root {
        return Ok(path);
    }
    let cwd = std::env::current_dir()?;
    Ok(GitRepo::discover(&cwd).map_or(cwd, |repo| repo.toplevel))
}
