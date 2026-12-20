pub mod cli;
pub mod config;
pub mod error;
pub mod git;
pub mod governance;
pub mod hook;
pub(crate) mod path;
pub mod shell;
pub mod spec;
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
                return Err(ShieldError::SyncDrift(files));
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
        Command::GovernanceMcp { root } => governance::mcp::run_governance_mcp(root.as_deref()),
        Command::SpecInit { path, small, root } => {
            let repo_root = resolve_repo_root(root)?;
            let created = spec::run_spec_init(&repo_root, &path, small.as_deref())?;
            println!("created step spec {}", created.display());
            Ok(())
        }
        Command::SpecCheck {
            path,
            changed,
            base,
            verify_tests,
            root,
        } => {
            let repo_root = resolve_repo_root(root)?;
            if changed {
                let specs =
                    spec::run_spec_check_changed(&repo_root, base.as_deref(), verify_tests)?;
                println!("checked {} changed step spec(s)", specs.len());
            } else if let Some(spec_path) = path {
                let parsed = spec::run_spec_check(&repo_root, &spec_path, verify_tests)?;
                println!(
                    "spec ok: {} (mode: {:?}, sha256: {})",
                    parsed.path, parsed.mode, parsed.sha256
                );
            }
            Ok(())
        }
        Command::DesignStamp {
            spec: spec_path,
            verdict,
            verdict_file,
            model,
            reviewer,
            root,
        } => {
            let repo_root = resolve_repo_root(root)?;
            let stamp = spec::run_design_stamp(
                &repo_root,
                &spec_path,
                verdict.as_deref(),
                verdict_file.as_deref(),
                model.as_deref(),
                &reviewer,
            )?;
            println!(
                "recorded design-stamp {} for {} (sha256: {}, model: {}, reviewer: {})",
                stamp.verdict, stamp.spec_path, stamp.spec_sha256, stamp.model, stamp.reviewer
            );
            Ok(())
        }
        Command::SpecReviewStamp {
            verdict,
            verdict_file,
            reviewer,
            base,
            root,
        } => {
            let repo_root = resolve_repo_root(root)?;
            let stamp = spec::run_spec_review_stamp(
                &repo_root,
                verdict.as_deref(),
                verdict_file.as_deref(),
                &reviewer,
                base.as_deref(),
            )?;
            println!(
                "recorded spec-review-stamp {} for tree {} ({} spec(s), reviewer: {})",
                stamp.verdict,
                stamp.tree_sha,
                stamp.specs.len(),
                stamp.reviewer
            );
            Ok(())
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
