pub mod cli;
pub mod config;
pub mod error;
pub mod git;
pub mod sync;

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
        Command::Hook { .. } => Err(ShieldError::NotImplemented("hook".to_owned())),
        Command::Verify { .. } => Err(ShieldError::NotImplemented("verify".to_owned())),
        Command::ReviewStamp { .. } => Err(ShieldError::NotImplemented("review-stamp".to_owned())),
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
