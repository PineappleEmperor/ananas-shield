pub mod merge;
pub mod render;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};

use crate::config::{Harness, ShieldConfig};
use crate::error::{Result, ShieldError};
use crate::path::{ensure_no_symlinks_under, resolve_path_to_repo};

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncReport {
    pub written: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
    pub drifted: Vec<PathBuf>,
}

enum PlannedAction {
    Write(String),
    Delete,
}

pub fn run_sync(repo_root: &Path, check_only: bool) -> Result<SyncReport> {
    let canon_root = std::fs::canonicalize(repo_root)?;
    let repo_root = canon_root.as_path();
    let cfg = ShieldConfig::load(repo_root)?;
    let gov_enabled = cfg.governance.effective_enabled(repo_root);
    let emit_mcp = gov_enabled && cfg.governance.effective_emit_mcp_config(gov_enabled);
    let has_claude = cfg.harnesses.contains(&Harness::Claude);
    let has_gemini = cfg.harnesses.contains(&Harness::Gemini);
    let has_antigravity = cfg.harnesses.contains(&Harness::Antigravity);

    let mut plan: BTreeMap<PathBuf, PlannedAction> = BTreeMap::new();

    // Shared instructions: AGENTS.md (and CLAUDE.md when Claude harness is enabled)
    if let Some(instructions) = &cfg.instructions {
        let body = load_source_or_content(
            repo_root,
            "instructions",
            instructions.source.as_deref(),
            instructions.content.as_deref(),
        )?;
        plan.insert(
            PathBuf::from("AGENTS.md"),
            PlannedAction::Write(render::render_agents_md(&body)),
        );
        if has_claude {
            plan.insert(
                PathBuf::from("CLAUDE.md"),
                PlannedAction::Write(render::render_claude_md(
                    instructions.claude_extra.as_deref(),
                )),
            );
        } else {
            plan_delete_if_marked(
                repo_root,
                PathBuf::from("CLAUDE.md"),
                render::has_markdown_marker,
                &mut plan,
            )?;
        }
    } else {
        plan_delete_if_marked(
            repo_root,
            PathBuf::from("AGENTS.md"),
            render::has_markdown_marker,
            &mut plan,
        )?;
        plan_delete_if_marked(
            repo_root,
            PathBuf::from("CLAUDE.md"),
            render::has_markdown_marker,
            &mut plan,
        )?;
    }

    // .worktreeinclude
    if let Some(worktree_content) = render::render_worktree_include(&cfg.worktree.include) {
        plan.insert(
            PathBuf::from(".worktreeinclude"),
            PlannedAction::Write(worktree_content),
        );
    } else {
        plan_delete_if_marked(
            repo_root,
            PathBuf::from(".worktreeinclude"),
            render::has_worktree_marker,
            &mut plan,
        )?;
    }

    // .agents/step-spec-template.md
    if cfg.spec.enabled {
        let addendum = if cfg.spec.addendum_source.is_some() || cfg.spec.addendum_content.is_some()
        {
            Some(load_source_or_content(
                repo_root,
                "spec addendum",
                cfg.spec.addendum_source.as_deref(),
                cfg.spec.addendum_content.as_deref(),
            )?)
        } else {
            None
        };
        plan.insert(
            PathBuf::from(crate::spec::STEP_SPEC_TEMPLATE_PATH),
            PlannedAction::Write(crate::spec::render_step_spec_template(addendum.as_deref())),
        );
    } else {
        plan_delete_if_marked(
            repo_root,
            PathBuf::from(crate::spec::STEP_SPEC_TEMPLATE_PATH),
            render::has_markdown_marker,
            &mut plan,
        )?;
    }

    // Rules for Claude and Antigravity
    let mut claude_rules_keep = BTreeSet::new();
    let mut antigravity_rules_keep = BTreeSet::new();
    for rule in &cfg.rules {
        let body = load_source_or_content(
            repo_root,
            &format!("rule {:?}", rule.id),
            rule.source.as_deref(),
            rule.content.as_deref(),
        )?;
        if has_claude && let Some(rendered) = render::render_claude_rule(rule, &body) {
            let rel = PathBuf::from(format!(".claude/rules/{}.md", rule.id));
            claude_rules_keep.insert(rel.clone());
            plan.insert(rel, PlannedAction::Write(rendered));
        }
        if has_antigravity {
            let rel = PathBuf::from(format!(".agents/rules/{}.md", rule.id));
            antigravity_rules_keep.insert(rel.clone());
            plan.insert(
                rel,
                PlannedAction::Write(render::render_antigravity_rule(rule, &body)),
            );
        }
    }
    plan_stale_marked_rules(repo_root, ".claude/rules", &claude_rules_keep, &mut plan)?;
    plan_stale_marked_rules(
        repo_root,
        ".agents/rules",
        &antigravity_rules_keep,
        &mut plan,
    )?;

    // Claude .claude/settings.json and .mcp.json
    plan_json_target(
        repo_root,
        PathBuf::from(".claude/settings.json"),
        has_claude,
        merge::has_managed_claude_hooks,
        |existing| merge::merge_claude_settings(existing, &cfg, gov_enabled),
        &mut plan,
    )?;
    plan_json_target(
        repo_root,
        PathBuf::from(".mcp.json"),
        has_claude && emit_mcp,
        merge::has_managed_mcp_entry,
        |existing| merge::merge_mcp_config(existing, has_claude && emit_mcp),
        &mut plan,
    )?;

    // Gemini .gemini/settings.json
    plan_json_target(
        repo_root,
        PathBuf::from(".gemini/settings.json"),
        has_gemini,
        merge::has_managed_gemini_entries,
        |existing| merge::merge_gemini_settings(existing, &cfg, gov_enabled),
        &mut plan,
    )?;

    // Antigravity .agents/hooks.json and .agents/mcp_config.json
    plan_json_target(
        repo_root,
        PathBuf::from(".agents/hooks.json"),
        has_antigravity,
        merge::has_managed_antigravity_hooks,
        |existing| merge::merge_antigravity_hooks(existing, &cfg, gov_enabled),
        &mut plan,
    )?;
    plan_json_target(
        repo_root,
        PathBuf::from(".agents/mcp_config.json"),
        has_antigravity && emit_mcp,
        merge::has_managed_mcp_entry,
        |existing| merge::merge_mcp_config(existing, has_antigravity && emit_mcp),
        &mut plan,
    )?;

    apply_plan(repo_root, plan, check_only)
}

fn plan_json_target<H, M>(
    repo_root: &Path,
    rel: PathBuf,
    enabled: bool,
    has_managed: H,
    merge_fn: M,
    plan: &mut BTreeMap<PathBuf, PlannedAction>,
) -> Result<()>
where
    H: FnOnce(&str) -> Result<bool>,
    M: FnOnce(Option<&str>) -> Result<Option<String>>,
{
    let full = ensure_no_symlinks_under(repo_root, &rel)?;
    let existing = read_optional_utf8(&full)?;

    if !enabled {
        let Some(raw) = existing.as_deref() else {
            return Ok(());
        };
        if !has_managed(raw)? {
            return Ok(());
        }
    }

    match merge_fn(existing.as_deref())? {
        Some(content) => {
            plan.insert(rel, PlannedAction::Write(content));
        }
        None => {
            if existing.is_some() {
                plan.insert(rel, PlannedAction::Delete);
            }
        }
    }
    Ok(())
}

fn plan_delete_if_marked<F>(
    repo_root: &Path,
    rel: PathBuf,
    has_marker: F,
    plan: &mut BTreeMap<PathBuf, PlannedAction>,
) -> Result<()>
where
    F: FnOnce(&str) -> bool,
{
    let full = ensure_no_symlinks_under(repo_root, &rel)?;
    let Ok(meta) = std::fs::symlink_metadata(&full) else {
        return Ok(());
    };
    if !meta.file_type().is_file() {
        return Ok(());
    }
    let bytes = std::fs::read(&full)?;
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(());
    };
    if has_marker(text) {
        plan.insert(rel, PlannedAction::Delete);
    }
    Ok(())
}

fn plan_stale_marked_rules(
    repo_root: &Path,
    dir_rel: &str,
    keep: &BTreeSet<PathBuf>,
    plan: &mut BTreeMap<PathBuf, PlannedAction>,
) -> Result<()> {
    let dir = ensure_no_symlinks_under(repo_root, Path::new(dir_rel))?;
    let Ok(meta) = std::fs::symlink_metadata(&dir) else {
        return Ok(());
    };
    if !meta.file_type().is_dir() {
        return Ok(());
    }
    for entry_res in std::fs::read_dir(&dir)? {
        let entry = entry_res?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension() != Some(OsStr::new("md")) {
            continue;
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        let rel = PathBuf::from(dir_rel).join(name);
        if keep.contains(&rel) {
            continue;
        }
        let bytes = std::fs::read(&path)?;
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        if render::has_markdown_marker(text) {
            plan.insert(rel, PlannedAction::Delete);
        }
    }
    Ok(())
}

fn apply_plan(
    repo_root: &Path,
    plan: BTreeMap<PathBuf, PlannedAction>,
    check_only: bool,
) -> Result<SyncReport> {
    let mut report = SyncReport::default();

    for (rel, action) in plan {
        let full = ensure_no_symlinks_under(repo_root, &rel)?;
        match action {
            PlannedAction::Write(desired) => {
                let current = read_optional_bytes(&full)?;
                if current.as_deref() == Some(desired.as_bytes()) {
                    continue;
                }
                if check_only {
                    report.drifted.push(rel);
                } else {
                    if let Some(parent) = full.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    // Re-check right before writing so no parent or target became a symlink.
                    let verified = ensure_no_symlinks_under(repo_root, &rel)?;
                    write_file_atomic(&verified, desired.as_bytes())?;
                    report.written.push(rel);
                }
            }
            PlannedAction::Delete => {
                match std::fs::symlink_metadata(&full) {
                    Ok(meta) if meta.file_type().is_file() => {}
                    Ok(_) => continue,
                    Err(err) if err.kind() == ErrorKind::NotFound => continue,
                    Err(err) => return Err(err.into()),
                }
                if check_only {
                    report.drifted.push(rel);
                } else {
                    std::fs::remove_file(&full)?;
                    report.deleted.push(rel);
                }
            }
        }
    }

    Ok(report)
}

fn load_source_or_content(
    repo_root: &Path,
    label: &str,
    source: Option<&str>,
    content: Option<&str>,
) -> Result<String> {
    if let Some(inline) = content {
        return Ok(inline.to_owned());
    }
    let Some(src) = source else {
        return Err(ShieldError::Config(format!(
            "{label}: missing both source and content"
        )));
    };
    let rel = validate_relative_source_path(label, src)?;
    let (resolved, _) = resolve_path_to_repo(repo_root, &rel).map_err(|err| {
        ShieldError::Config(format!(
            "{label}: source path {src:?} cannot escape repository: {err}"
        ))
    })?;
    let meta = std::fs::symlink_metadata(&resolved).map_err(|err| {
        ShieldError::Config(format!("failed to inspect {label} source {src:?}: {err}"))
    })?;
    if !meta.file_type().is_file() {
        return Err(ShieldError::Config(format!(
            "{label}: source path {src:?} must be a regular file"
        )));
    }
    std::fs::read_to_string(&resolved)
        .map_err(|err| ShieldError::Config(format!("failed to read {label} source {src:?}: {err}")))
}

fn write_file_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target.parent().ok_or_else(|| {
        ShieldError::Io(std::io::Error::new(
            ErrorKind::InvalidInput,
            "target path has no parent directory",
        ))
    })?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sync");
    let mut nonce_bytes = [0u8; 8];
    getrandom::fill(&mut nonce_bytes)
        .map_err(|err| ShieldError::Io(std::io::Error::other(err.to_string())))?;
    let mut nonce = String::with_capacity(16);
    for b in nonce_bytes {
        let _ = write!(&mut nonce, "{b:02x}");
    }
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{nonce}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)?;
    let write_res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    if let Err(err) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

fn validate_relative_source_path(label: &str, src: &str) -> Result<PathBuf> {
    let path = Path::new(src);
    if path.is_absolute() {
        return Err(ShieldError::Config(format!(
            "{label}: source path {src:?} must be repo-relative"
        )));
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ShieldError::Config(format!(
                    "{label}: source path {src:?} must not escape repository root"
                )));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(ShieldError::Config(format!(
            "{label}: source path {src:?} must not be empty"
        )));
    }
    Ok(clean)
}

fn read_optional_utf8(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn read_optional_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}
