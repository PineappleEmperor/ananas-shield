use std::path::{Path, PathBuf};

use crate::cli::HookGuard;
use crate::config::{GovernanceConfig, Harness, SCHEMA_VERSION, ShieldConfig};
use crate::git::{GitRepo, StampKind, StateStore};
use crate::hook::{GuardOutcome, HookInput};
use crate::path::{rel_posix, resolve_path_freely};
use crate::shell::{DetailedGitInvocation, detailed_git_invocations};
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
    "--pathspec-from-file",
    "--template",
    "--unified",
    "--trailer",
];

const PUSH_VALUE_LONG_FLAGS: &[&str] = &[
    "--repo",
    "--receive-pack",
    "--exec",
    "--push-option",
    "--force-with-lease",
    "--signed",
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

    for inv in detailed_git_invocations(cmd) {
        if inv.subcommand != "stash" {
            continue;
        }
        if !matches!(
            inv.args.first().map(String::as_str),
            Some("list" | "drop" | "show")
        ) {
            return GuardOutcome::Deny(
                "git stash is blocked because read-only and governed paths half-apply on stash/pop; use `git show HEAD:<path>`, `git diff`, and `git stash drop` instead."
                    .to_owned(),
            );
        }
    }

    GuardOutcome::Allow
}

fn eval_no_noverify(input: &HookInput) -> GuardOutcome {
    let Some(cmd) = input.shell_command.as_deref() else {
        return GuardOutcome::Allow;
    };

    for inv in detailed_git_invocations(cmd) {
        if matches!(inv.subcommand.as_str(), "commit" | "push" | "merge")
            && overrides_hooks_path(&inv)
        {
            return GuardOutcome::Deny(
                "Overriding core.hooksPath is blocked; local git hooks must run.".to_owned(),
            );
        }
        match inv.subcommand.as_str() {
            "commit" if commit_bypasses_verify(&inv.args) => {
                return GuardOutcome::Deny(
                    "Bypassing git verification with --no-verify or -n is blocked; local git hooks must run."
                        .to_owned(),
                );
            }
            "push" if push_or_merge_bypasses_verify(&inv.args) => {
                return GuardOutcome::Deny(
                    "Bypassing git verification with --no-verify is blocked; local git hooks must run."
                        .to_owned(),
                );
            }
            "merge" if push_or_merge_bypasses_verify(&inv.args) => {
                return GuardOutcome::Deny(
                    "Bypassing git verification with --no-verify is blocked; local git hooks must run."
                        .to_owned(),
                );
            }
            _ => {}
        }
    }

    GuardOutcome::Allow
}

fn overrides_hooks_path(inv: &DetailedGitInvocation) -> bool {
    if inv.env_hooks_override {
        return true;
    }
    inv.config_overrides
        .iter()
        .any(|(key, _)| key.eq_ignore_ascii_case("core.hookspath"))
}

fn is_no_verify_long_flag(arg: &str) -> bool {
    // Git's parse-options accepts unambiguous prefixes of --no-verify starting at --no-ver.
    arg.len() >= "--no-ver".len() && "--no-verify".starts_with(arg)
}

fn commit_bypasses_verify(args: &[String]) -> bool {
    let mut idx = 0;
    while let Some(arg) = args.get(idx) {
        if arg == "--" {
            break;
        }
        if is_no_verify_long_flag(arg) {
            return true;
        }
        if COMMIT_VALUE_LONG_FLAGS.contains(&arg.as_str()) {
            idx += 2;
            continue;
        }
        if arg.starts_with("--") {
            idx += 1;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            let mut chars = arg[1..].chars();
            let mut consumes_next = false;
            while let Some(ch) = chars.next() {
                if ch == 'n' {
                    return true;
                }
                // Optional-value short flags (-S[<keyid>], -u[<mode>]) consume the rest
                // of the same token only, never the following argv element.
                if matches!(ch, 'S' | 'u') {
                    break;
                }
                if matches!(ch, 'm' | 'F' | 'C' | 'c' | 't' | 'U') {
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

fn push_or_merge_bypasses_verify(args: &[String]) -> bool {
    let mut idx = 0;
    while let Some(arg) = args.get(idx) {
        if arg == "--" {
            break;
        }
        if is_no_verify_long_flag(arg) {
            return true;
        }
        if PUSH_VALUE_LONG_FLAGS.contains(&arg.as_str()) {
            idx += 2;
            continue;
        }
        if arg == "-o" {
            idx += 2;
            continue;
        }
        idx += 1;
    }
    false
}

fn eval_verify_gate(input: &HookInput) -> GuardOutcome {
    let is_mcp_push = input
        .mcp_target
        .as_ref()
        .is_some_and(|(server, tool)| server == "git-gate" && tool == "push");

    let base_cwd = input.tool_cwd.as_deref().unwrap_or(&input.cwd);

    if is_mcp_push {
        let start_dir = input
            .mcp_bundle_path
            .as_deref()
            .and_then(|p| resolve_existing_dir(base_cwd, Path::new(p)))
            .unwrap_or_else(|| base_cwd.to_path_buf());
        return verify_repo_refs(&start_dir, &[]);
    }

    let Some(cmd) = input.shell_command.as_deref() else {
        return GuardOutcome::Allow;
    };

    for inv in detailed_git_invocations(cmd) {
        let trigger_refs = match inv.subcommand.as_str() {
            "push" => Some(extract_push_refs(&inv.args)),
            "bundle" if first_non_flag(&inv.args) == Some("create") => {
                Some(extract_bundle_create_refs(&inv.args))
            }
            _ => None,
        };
        let Some(refs) = trigger_refs else {
            continue;
        };

        let target_dir = apply_chdirs(base_cwd, &inv.chdirs);
        if let GuardOutcome::Deny(reason) = verify_repo_refs(&target_dir, &refs) {
            return GuardOutcome::Deny(reason);
        }
    }

    GuardOutcome::Allow
}

fn apply_chdirs(base: &Path, chdirs: &[String]) -> PathBuf {
    let mut cur = base.to_path_buf();
    for dir in chdirs {
        let p = Path::new(dir);
        if p.is_absolute() {
            cur = p.to_path_buf();
        } else {
            cur = cur.join(p);
        }
    }
    cur
}

fn verify_repo_refs(start_dir: &Path, refs: &[String]) -> GuardOutcome {
    let Ok(repo) = GitRepo::discover(start_dir) else {
        return GuardOutcome::Allow;
    };

    let mut trees_to_check: Vec<String> = Vec::new();
    for rev in refs {
        if let Ok(Some(tree)) = repo.rev_tree(rev)
            && !trees_to_check.contains(&tree)
        {
            trees_to_check.push(tree);
        }
    }

    if trees_to_check.is_empty() {
        let Ok(Some(head_tree)) = repo.head_tree() else {
            return GuardOutcome::Allow;
        };
        trees_to_check.push(head_tree);
    }

    for tree in trees_to_check {
        if let Some(reason) = check_tree_stamps(&repo, &tree) {
            return GuardOutcome::Deny(reason);
        }
    }

    GuardOutcome::Allow
}

fn extract_push_refs(args: &[String]) -> Vec<String> {
    let mut positionals = Vec::new();
    let mut idx = 0;
    let mut delete_mode = false;
    while let Some(arg) = args.get(idx) {
        if arg == "--" {
            positionals.extend(args[idx + 1..].iter().cloned());
            break;
        }
        if arg == "-d" || arg == "--delete" {
            delete_mode = true;
            idx += 1;
            continue;
        }
        if PUSH_VALUE_LONG_FLAGS.contains(&arg.as_str()) || arg == "-o" {
            idx += 2;
            continue;
        }
        if arg.starts_with('-') {
            idx += 1;
            continue;
        }
        positionals.push(arg.clone());
        idx += 1;
    }

    if delete_mode || positionals.len() < 2 {
        return Vec::new();
    }

    // positionals[0] is the remote; positionals[1..] are refspecs.
    let mut refs = Vec::new();
    for refspec in &positionals[1..] {
        let trimmed = refspec.strip_prefix('+').unwrap_or(refspec);
        let src = match trimmed.split_once(':') {
            Some(("", _)) => continue, // `:dst` deletes remote ref
            Some((src, _)) => src,
            None => trimmed,
        };
        if !src.is_empty() {
            refs.push(src.to_owned());
        }
    }
    refs
}

fn extract_bundle_create_refs(args: &[String]) -> Vec<String> {
    // Expect: create [options] <file> <rev-list-args...>
    let mut idx = 0;
    let mut seen_create = false;
    let mut seen_file = false;
    let mut excluding = false;
    let mut refs = Vec::new();

    while let Some(arg) = args.get(idx) {
        if !seen_create {
            if !arg.starts_with('-') {
                if arg == "create" {
                    seen_create = true;
                } else {
                    return Vec::new();
                }
            }
            idx += 1;
            continue;
        }
        if !seen_file {
            if arg == "--version" {
                idx += 2;
                continue;
            }
            if arg.starts_with('-') {
                idx += 1;
                continue;
            }
            seen_file = true;
            idx += 1;
            continue;
        }
        if arg == "--not" {
            excluding = !excluding;
            idx += 1;
            continue;
        }
        if arg == "--" {
            break;
        }
        if arg.starts_with('-') || arg.starts_with('^') {
            idx += 1;
            continue;
        }
        if !excluding {
            // Handle A..B or A...B range syntax -> target tip is B.
            let tip = arg
                .rsplit_once("...")
                .or_else(|| arg.rsplit_once(".."))
                .map_or(arg.as_str(), |(_, rhs)| rhs);
            if !tip.is_empty() {
                refs.push(tip.to_owned());
            }
        }
        idx += 1;
    }

    refs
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
        Ok(Some(stamp))
            if stamp.schema_version == SCHEMA_VERSION && stamp.tree_sha == head_tree =>
        {
            stamp
        }
        _ => {
            return Some(format!(
                "Missing or stale verify stamp for tree {short_sha}; run `ananas-shield verify` first."
            ));
        }
    };

    if stamp.dirty {
        return Some(format!(
            "Verify stamp for tree {short_sha} was recorded on a dirty working tree; commit your changes and re-run `ananas-shield verify`."
        ));
    }

    if let Ok(Some(cfg)) = ShieldConfig::load_optional(&repo.toplevel) {
        if stamp.commands != cfg.verify.commands {
            return Some(format!(
                "Verify stamp for tree {short_sha} does not match current verify.commands; re-run `ananas-shield verify`."
            ));
        }
        if stamp.prose_gate_enabled != cfg.verify.prose_gate {
            return Some(format!(
                "Verify stamp for tree {short_sha} does not match current verify.prose_gate; re-run `ananas-shield verify`."
            ));
        }
        if let Some(stamp_base) = stamp.base_branch.as_deref()
            && stamp_base != cfg.verify.base_branch
        {
            return Some(format!(
                "Verify stamp for tree {short_sha} used base {stamp_base:?} instead of configured {:?}; re-run `ananas-shield verify`.",
                cfg.verify.base_branch
            ));
        }
    }

    if stamp.prose_gate_enabled && stamp.prose_changed {
        let review_ok = matches!(
            store.read_json::<ReviewStamp>(StampKind::Review, head_tree),
            Ok(Some(review))
                if review.schema_version == SCHEMA_VERSION
                    && review.tree_sha == head_tree
                    && review.verdict == "pass"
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

enum GovernedResolution {
    Ungoverned,
    Governed {
        rel: String,
        tier_name: String,
        read_only: bool,
    },
    ConfigError(String),
}

fn eval_governed_write(input: &HookInput) -> GuardOutcome {
    let Some(file_path) = input.file_path.as_deref() else {
        return GuardOutcome::Allow;
    };
    match resolve_governed_tier(&input.cwd, file_path) {
        GovernedResolution::Ungoverned => GuardOutcome::Allow,
        GovernedResolution::Governed {
            rel,
            tier_name,
            read_only,
        } => GuardOutcome::Deny(format_governance_message(&rel, &tier_name, read_only)),
        GovernedResolution::ConfigError(msg) => GuardOutcome::Deny(format!(
            "Governance configuration error ({msg}); refusing direct write until fixed."
        )),
    }
}

fn eval_governed_err(input: &HookInput) -> GuardOutcome {
    if !input.tool_failed {
        return GuardOutcome::Allow;
    }
    let Some(file_path) = input.file_path.as_deref() else {
        return GuardOutcome::Allow;
    };
    match resolve_governed_tier(&input.cwd, file_path) {
        GovernedResolution::Governed {
            rel,
            tier_name,
            read_only,
        } => GuardOutcome::Context(format_governance_message(&rel, &tier_name, read_only)),
        GovernedResolution::Ungoverned | GovernedResolution::ConfigError(_) => GuardOutcome::Allow,
    }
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

fn resolve_governed_tier(cwd: &Path, raw_file_path: &str) -> GovernedResolution {
    let target = Path::new(raw_file_path);
    let abs = if target.is_absolute() {
        target.to_path_buf()
    } else {
        cwd.join(target)
    };

    let Ok(resolved_abs) = resolve_path_freely(&abs) else {
        return GovernedResolution::Ungoverned;
    };

    // Discover the repository from the resolved target path first so cross-repo
    // edits, worktrees, and multi-root workspaces resolve to the right repo.
    let target_repo = existing_ancestor_dir(&resolved_abs)
        .and_then(|dir| GitRepo::discover(&dir).ok())
        .or_else(|| GitRepo::discover(cwd).ok());

    let root = target_repo.map_or_else(|| cwd.to_path_buf(), |repo| repo.toplevel);
    let Ok(canon_root) = std::fs::canonicalize(&root) else {
        return GovernedResolution::Ungoverned;
    };

    let Ok(rel) = rel_posix(&canon_root, &resolved_abs) else {
        return GovernedResolution::Ungoverned;
    };
    if rel.is_empty() {
        return GovernedResolution::Ungoverned;
    }

    let (gov_enabled, gov_path) = match ShieldConfig::load_optional(&canon_root) {
        Ok(Some(cfg)) => {
            if !cfg.governance.effective_enabled(&canon_root) {
                return GovernedResolution::Ungoverned;
            }
            match cfg.governance.resolve_config_path(&canon_root) {
                Ok(path) => (true, path),
                Err(err) => return GovernedResolution::ConfigError(err.to_string()),
            }
        }
        Ok(None) => {
            let default_path = canon_root.join(".agents").join("governance.toml");
            if !default_path.is_file() {
                return GovernedResolution::Ungoverned;
            }
            (true, default_path)
        }
        Err(err) => return GovernedResolution::ConfigError(err.to_string()),
    };

    if !gov_enabled {
        return GovernedResolution::Ungoverned;
    }

    let gov_cfg = match GovernanceConfig::load(&gov_path) {
        Ok(cfg) => cfg,
        Err(err) => return GovernedResolution::ConfigError(err.to_string()),
    };

    let Some(tier) = gov_cfg.resolve_tier(&rel) else {
        return GovernedResolution::Ungoverned;
    };
    GovernedResolution::Governed {
        rel,
        tier_name: tier.name.clone(),
        read_only: tier.read_only,
    }
}

fn existing_ancestor_dir(path: &Path) -> Option<PathBuf> {
    let mut cur = path.to_path_buf();
    loop {
        if let Ok(meta) = std::fs::metadata(&cur)
            && meta.is_dir()
        {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

fn resolve_existing_dir(base_cwd: &Path, path: &Path) -> Option<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_cwd.join(path)
    };
    let resolved = resolve_path_freely(&abs).ok()?;
    existing_ancestor_dir(&resolved)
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
