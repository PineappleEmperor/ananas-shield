use std::path::Path;
use std::process::Command;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::config::{SCHEMA_VERSION, ShieldConfig};
use crate::error::{Result, ShieldError};
use crate::git::{GitRepo, StampKind, StateStore};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyStamp {
    pub schema_version: u32,
    pub tree_sha: String,
    pub head_sha: String,
    pub verified_at: String,
    pub prose_gate_enabled: bool,
    pub prose_changed: bool,
    pub prose_files: Vec<String>,
    pub commands: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewStamp {
    pub schema_version: u32,
    pub tree_sha: String,
    pub verdict: String,
    pub recorded_at: String,
    pub reviewer: String,
}

pub fn run_verify(
    repo_root: &Path,
    base_override: Option<&str>,
    allow_dirty: bool,
) -> Result<VerifyStamp> {
    let repo = GitRepo::discover(repo_root)?;
    let config = ShieldConfig::load(&repo.toplevel)?;

    if repo.is_dirty_tracked()? && !allow_dirty {
        return Err(ShieldError::CommandFailed(
            "working tree has uncommitted tracked changes (pass --allow-dirty to override)"
                .to_owned(),
        ));
    }

    let tree_sha = repo
        .head_tree()?
        .ok_or_else(|| ShieldError::Git("HEAD has no commits yet".to_owned()))?;
    let head_sha = repo.head_sha()?;

    for cmd in &config.verify.commands {
        let status = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(&repo.toplevel)
            .status()?;
        if !status.success() {
            let code = status
                .code()
                .map_or_else(|| "signal".to_owned(), |c| c.to_string());
            return Err(ShieldError::CommandFailed(format!(
                "verify command exited with {code}: {cmd}"
            )));
        }
    }

    let current_tree = repo
        .head_tree()?
        .ok_or_else(|| ShieldError::Git("HEAD has no commits yet".to_owned()))?;
    if current_tree != tree_sha {
        return Err(ShieldError::CommandFailed(format!(
            "HEAD^{{tree}} changed during verification ({tree_sha} -> {current_tree})"
        )));
    }

    let changed = repo.changed_files_since(base_override, &config.verify.base_branch)?;
    let matcher = build_prose_matcher(&config.verify.prose_paths)?;
    let mut prose_files: Vec<String> = changed
        .into_iter()
        .filter(|path| matcher.is_match(path))
        .collect();
    prose_files.sort();
    prose_files.dedup();

    let prose_changed = !prose_files.is_empty();
    let prose_gate_enabled = config.verify.prose_gate;
    let verified_at = jiff::Timestamp::now().to_string();

    let stamp = VerifyStamp {
        schema_version: SCHEMA_VERSION,
        tree_sha: tree_sha.clone(),
        head_sha,
        verified_at,
        prose_gate_enabled,
        prose_changed,
        prose_files,
        commands: config.verify.commands,
    };

    StateStore::for_repo(&repo).write_json(StampKind::Verify, &tree_sha, &stamp)?;
    Ok(stamp)
}

pub fn run_review_stamp(
    repo_root: &Path,
    verdict: Option<&str>,
    verdict_file: Option<&Path>,
    reviewer: &str,
) -> Result<ReviewStamp> {
    if verdict.is_some() && verdict_file.is_some() {
        return Err(ShieldError::InvalidArg(
            "pass either --verdict or --verdict-file, not both".to_owned(),
        ));
    }
    if reviewer.trim().is_empty() {
        return Err(ShieldError::InvalidArg(
            "reviewer must not be empty".to_owned(),
        ));
    }

    let repo = GitRepo::discover(repo_root)?;
    let tree_sha = repo
        .head_tree()?
        .ok_or_else(|| ShieldError::Git("HEAD has no commits yet".to_owned()))?;

    let resolved_verdict = if let Some(path) = verdict_file {
        let text = std::fs::read_to_string(path)?;
        parse_verdict_file(&text, &tree_sha)?
    } else if let Some(raw) = verdict {
        normalize_verdict(raw)?
    } else {
        "pass".to_owned()
    };

    let recorded_at = jiff::Timestamp::now().to_string();
    let stamp = ReviewStamp {
        schema_version: SCHEMA_VERSION,
        tree_sha: tree_sha.clone(),
        verdict: resolved_verdict,
        recorded_at,
        reviewer: reviewer.to_owned(),
    };

    StateStore::for_repo(&repo).write_json(StampKind::Review, &tree_sha, &stamp)?;
    Ok(stamp)
}

fn build_prose_matcher(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|err| {
                ShieldError::Config(format!(
                    "verify.prose_paths: invalid glob {pattern:?}: {err}"
                ))
            })?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|err| ShieldError::Config(format!("failed to compile prose_paths globset: {err}")))
}

fn normalize_verdict(raw: &str) -> Result<String> {
    match raw.to_ascii_lowercase().as_str() {
        "pass" => Ok("pass".to_owned()),
        "fail" => Ok("fail".to_owned()),
        _ => Err(ShieldError::InvalidArg(format!(
            "invalid verdict {raw:?}: expected \"pass\" or \"fail\""
        ))),
    }
}

fn parse_verdict_file(text: &str, expected_tree_sha: &str) -> Result<String> {
    let verdict_re = Regex::new(r"(?im)^VERDICT:[ \t]*(pass|fail)[ \t]*\r?$").map_err(|err| {
        ShieldError::InvalidArg(format!("failed to compile verdict regex: {err}"))
    })?;
    let tree_re = Regex::new(r"(?im)^TREE_SHA:[ \t]*([0-9a-f]{40})[ \t]*\r?$").map_err(|err| {
        ShieldError::InvalidArg(format!("failed to compile tree_sha regex: {err}"))
    })?;

    let mut seen_tree_sha = false;
    for caps in tree_re.captures_iter(text) {
        if seen_tree_sha {
            return Err(ShieldError::InvalidArg(
                "verdict file must not contain duplicate TREE_SHA lines".to_owned(),
            ));
        }
        seen_tree_sha = true;
        if let Some(matched) = caps.get(1) {
            let file_sha = matched.as_str().to_ascii_lowercase();
            if file_sha != expected_tree_sha {
                return Err(ShieldError::InvalidArg(format!(
                    "verdict file TREE_SHA mismatch: expected {expected_tree_sha}, got {file_sha}"
                )));
            }
        }
    }

    let mut verdict: Option<String> = None;
    for caps in verdict_re.captures_iter(text) {
        if verdict.is_some() {
            return Err(ShieldError::InvalidArg(
                "verdict file must not contain duplicate VERDICT lines".to_owned(),
            ));
        }
        verdict = caps.get(1).map(|m| m.as_str().to_ascii_lowercase());
    }

    verdict.ok_or_else(|| {
        ShieldError::InvalidArg("verdict file must contain a 'VERDICT: pass|fail' line".to_owned())
    })
}
