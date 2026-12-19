use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use crate::cli::HookGuard;
use crate::config::{GovernanceConfig, Harness, ShieldConfig};
use crate::git::{GitRepo, StampKind, StateStore};
use crate::hook::{GuardOutcome, HookInput};
use crate::shell::git_invocations;
use crate::verify::{ReviewStamp, VerifyStamp};

const COMMIT_VALUE_LONG_FLAGS: &[&str] = &[
    "--message",
    "--file",
    "--reuse-message",
    "--reedit-message",
    "--fixup",
    "--squash",
    "--author",
    "--date",
    "--cleanup",
    "--untracked-files",
    "--pathspec-from-file",
];

pub fn evaluate(guard: HookGuard, input: &HookInput) -> GuardOutcome {
    match guard {
        HookGuard::NoStash => eval_no_stash(input),
        HookGuard::NoNoverify => eval_no_noverify(input),
        HookGuard::VerifyGate => eval_verify_gate(input),
        HookGuard::StopVerify => eval_stop_verify(input),
        HookGuard::GovernedWrite => eval_governed_write(input),
        HookGuard::GovernedErr => eval_governed_err(input),
        HookGuard::SessionStart => eval_session_start(input),
    }
}

fn eval_no_stash(input: &HookInput) -> GuardOutcome {
    let Some(cmd) = input.shell_command.as_deref() else {
        return GuardOutcome::Allow;
    };

    for inv in git_invocations(cmd) {
        if inv.subcommand != "stash" {
            continue;
        }
        let action = first_stash_action(&inv.args);
        if !matches!(action, Some("list" | "drop" | "show")) {
            return GuardOutcome::Deny(
                "git stash is blocked because read-only and governed paths half-apply on stash/pop; use `git show HEAD:<path>`, `git diff`, and `git stash drop` instead."
                    .to_owned(),
            );
        }
    }

    GuardOutcome::Allow
}

fn first_stash_action(args: &[String]) -> Option<&str> {
    let mut idx = 0;
    while let Some(arg) = args.get(idx) {
        if arg == "--" {
            return None;
        }
        if matches!(arg.as_str(), "-m" | "--message" | "--pathspec-from-file") {
            idx += 2;
            continue;
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 1 {
            let mut chars = arg[1..].chars();
            let mut consumes_next = false;
            while let Some(ch) = chars.next() {
                if ch == 'm' {
                    if chars.as_str().is_empty() {
                        consumes_next = true;
                    }
                    break;
                }
            }
            idx += if consumes_next { 2 } else { 1 };
            continue;
        }
        if arg.starts_with('-') {
            idx += 1;
            continue;
        }
        return Some(arg.as_str());
    }
    None
}

fn eval_no_noverify(input: &HookInput) -> GuardOutcome {
    let Some(cmd) = input.shell_command.as_deref() else {
        return GuardOutcome::Allow;
    };

    for inv in git_invocations(cmd) {
        match inv.subcommand.as_str() {
            "commit" if commit_bypasses_verify(&inv.args) => {
                return GuardOutcome::Deny(
                    "Bypassing git verification with --no-verify or -n is blocked; local `commit-msg` and `prek` hooks must run."
                        .to_owned(),
                );
            }
            "push" if push_bypasses_verify(&inv.args) => {
                return GuardOutcome::Deny(
                    "Bypassing git verification with --no-verify is blocked; local `commit-msg` and `prek` hooks must run."
                        .to_owned(),
                );
            }
            _ => {}
        }
    }

    GuardOutcome::Allow
}

fn commit_bypasses_verify(args: &[String]) -> bool {
    let mut idx = 0;
    while let Some(arg) = args.get(idx) {
        if arg == "--" {
            break;
        }
        if arg == "--no-verify" {
            return true;
        }
        if arg.starts_with("--") && arg.contains('=') {
            idx += 1;
            continue;
        }
        if COMMIT_VALUE_LONG_FLAGS.contains(&arg.as_str()) {
            idx += 2;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            let mut chars = arg[1..].chars();
            let mut consumes_next = false;
            while let Some(ch) = chars.next() {
                if ch == 'n' {
                    return true;
                }
                if matches!(ch, 'm' | 'F' | 'C' | 'c' | 'S' | 'u') {
                    if chars.as_str().is_empty() {
                        consumes_next = true;
                    }
                    break;
                }
            }
            idx += if consumes_next { 2 } else { 1 };
            continue;
        }
        idx += 1;
    }
    false
}

fn push_bypasses_verify(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--no-verify" {
            return true;
        }
    }
    false
}

fn eval_verify_gate(input: &HookInput) -> GuardOutcome {
    let is_mcp_push = input
        .mcp_target
        .as_ref()
        .is_some_and(|(server, tool)| server == "git-gate" && tool == "push");

    let is_shell_trigger = input.shell_command.as_deref().is_some_and(|cmd| {
        git_invocations(cmd)
            .iter()
            .any(|inv| match inv.subcommand.as_str() {
                "push" => true,
                "bundle" => first_non_flag(&inv.args) == Some("create"),
                _ => false,
            })
    });

    if !is_mcp_push && !is_shell_trigger {
        return GuardOutcome::Allow;
    }

    let Ok(repo) = GitRepo::discover(&input.cwd) else {
        return GuardOutcome::Allow;
    };
    let Ok(Some(head_tree)) = repo.head_tree() else {
        return GuardOutcome::Allow;
    };

    match check_tree_stamps(&repo, &head_tree) {
        Some(reason) => GuardOutcome::Deny(reason),
        None => GuardOutcome::Allow,
    }
}

fn first_non_flag(args: &[String]) -> Option<&str> {
    args.iter()
        .map(String::as_str)
        .find(|arg| !arg.starts_with('-'))
}

fn eval_stop_verify(input: &HookInput) -> GuardOutcome {
    if input.stop_hook_active {
        return GuardOutcome::Allow;
    }
    if input.harness == Harness::Antigravity
        && let Some(reason) = input.termination_reason.as_deref()
        && reason != "NO_TOOL_CALL"
    {
        return GuardOutcome::Allow;
    }

    let Ok(repo) = GitRepo::discover(&input.cwd) else {
        return GuardOutcome::Allow;
    };
    let Ok(config) = ShieldConfig::load(&repo.toplevel) else {
        return GuardOutcome::Allow;
    };
    if config.verify.commands.is_empty() {
        return GuardOutcome::Allow;
    }

    let dirty = repo.is_dirty_tracked().unwrap_or(false);
    let ahead = repo.commits_ahead(&config.verify.base_branch).unwrap_or(0);
    let head_tree = repo.head_tree().ok().flatten();

    if !dirty && (ahead == 0 || head_tree.is_none()) {
        return GuardOutcome::Allow;
    }
    if dirty {
        return GuardOutcome::Deny(
            "Working tree has uncommitted tracked changes; commit your changes and run `ananas-shield verify` before finishing."
                .to_owned(),
        );
    }

    if let Some(tree) = head_tree
        && let Some(reason) = check_tree_stamps(&repo, &tree)
    {
        return GuardOutcome::Deny(reason);
    }

    GuardOutcome::Allow
}

fn check_tree_stamps(repo: &GitRepo, head_tree: &str) -> Option<String> {
    let store = StateStore::for_repo(repo);
    let short_sha = head_tree.get(..8).unwrap_or(head_tree);

    let stamp = match store.read_json::<VerifyStamp>(StampKind::Verify, head_tree) {
        Ok(Some(stamp)) if stamp.tree_sha == head_tree => stamp,
        _ => {
            return Some(format!(
                "Missing or stale verify stamp for tree {short_sha}; run `ananas-shield verify` first."
            ));
        }
    };

    if stamp.prose_gate_enabled && stamp.prose_changed {
        let review_ok = matches!(
            store.read_json::<ReviewStamp>(StampKind::Review, head_tree),
            Ok(Some(review)) if review.tree_sha == head_tree && review.verdict == "pass"
        );
        if !review_ok {
            let files = if stamp.prose_files.is_empty() {
                "(prose files)".to_owned()
            } else {
                stamp.prose_files.join(", ")
            };
            return Some(format!(
                "Prose review stamp missing or failing for tree {short_sha} ({files}); run a context-free review and record it with `ananas-shield review-stamp`."
            ));
        }
    }

    None
}

fn eval_governed_write(input: &HookInput) -> GuardOutcome {
    let Some(file_path) = input.file_path.as_deref() else {
        return GuardOutcome::Allow;
    };
    let Some((rel, tier_name, read_only)) = resolve_governed_tier(&input.cwd, file_path) else {
        return GuardOutcome::Allow;
    };
    GuardOutcome::Deny(format_governance_message(&rel, &tier_name, read_only))
}

fn eval_governed_err(input: &HookInput) -> GuardOutcome {
    if !input.tool_failed {
        return GuardOutcome::Allow;
    }
    let Some(file_path) = input.file_path.as_deref() else {
        return GuardOutcome::Allow;
    };
    let Some((rel, tier_name, read_only)) = resolve_governed_tier(&input.cwd, file_path) else {
        return GuardOutcome::Allow;
    };
    GuardOutcome::Context(format_governance_message(&rel, &tier_name, read_only))
}

fn format_governance_message(rel: &str, tier_name: &str, read_only: bool) -> String {
    if read_only {
        format!(
            "{rel} is read-only under governance tier \"{tier_name}\" (readable via get_file, never hand-patched)."
        )
    } else {
        format!(
            "Call get_docs(tier=\"{tier_name}\") -> get_file(path=\"{rel}\") -> patch_file(...) via the governance MCP server."
        )
    }
}

fn resolve_governed_tier(cwd: &Path, raw_file_path: &str) -> Option<(String, String, bool)> {
    let root = GitRepo::discover(cwd).map_or_else(|_| cwd.to_path_buf(), |repo| repo.toplevel);

    let gov_path = match ShieldConfig::load(&root) {
        Ok(cfg) => {
            if !cfg.governance.effective_enabled(&root) {
                return None;
            }
            root.join(&cfg.governance.config)
        }
        Err(_) => root.join(".agents").join("governance.toml"),
    };

    let gov_cfg = GovernanceConfig::load(&gov_path).ok()?;
    let target = Path::new(raw_file_path);
    let abs = if target.is_absolute() {
        target.to_path_buf()
    } else {
        cwd.join(target)
    };
    let rel = normalize_repo_rel(&root, &abs)?;
    let tier = gov_cfg.resolve_tier(&rel)?;
    Some((rel, tier.name.clone(), tier.read_only))
}

fn normalize_repo_rel(root: &Path, abs: &Path) -> Option<String> {
    let norm_root = std::fs::canonicalize(root).unwrap_or_else(|_| lexical_normalize(root));
    let norm_abs = canonicalize_longest_ancestor(&lexical_normalize(abs));

    let rel = norm_abs.strip_prefix(&norm_root).ok()?;
    let parts: Vec<String> = rel
        .components()
        .filter_map(|comp| match comp {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn canonicalize_longest_ancestor(path: &Path) -> PathBuf {
    let mut cur = path.to_path_buf();
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        if let Ok(canon) = std::fs::canonicalize(&cur) {
            let mut resolved = canon;
            for part in tail.into_iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        let Some(name) = cur.file_name() else {
            return path.to_path_buf();
        };
        tail.push(name.to_os_string());
        if !cur.pop() {
            return path.to_path_buf();
        }
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !path.is_absolute() {
                    out.push(comp);
                }
            }
            _ => out.push(comp),
        }
    }
    out
}

fn eval_session_start(input: &HookInput) -> GuardOutcome {
    let root = GitRepo::discover(&input.cwd).map_or_else(|_| input.cwd.clone(), |r| r.toplevel);
    let Ok(cfg) = ShieldConfig::load(&root) else {
        return GuardOutcome::Allow;
    };
    let Some(msg) = cfg.hooks.session_start_compact else {
        return GuardOutcome::Allow;
    };
    if msg.trim().is_empty() {
        return GuardOutcome::Allow;
    }
    GuardOutcome::Context(msg)
}
