#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

use ananas_shield::cli::{HarnessArg, HookGuard};
use ananas_shield::git::{GitRepo, StampKind, StateStore};
use ananas_shield::hook::handle_hook_str;
use ananas_shield::shell::{GitInvocation, git_invocations};
use ananas_shield::verify::{ReviewStamp, VerifyStamp};
use serde_json::{Value, json};

fn scratch_tempdir() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join(".tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::TempDir::new_in(base).unwrap()
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = ProcessCommand::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn init_repo(shield_toml: &str, governance_toml: Option<&str>) -> (tempfile::TempDir, PathBuf) {
    let scratch = scratch_tempdir();
    let repo_dir = scratch.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    run_git(&repo_dir, &["init", "-b", "main"]);
    write_file(&repo_dir.join(".agents/shield.toml"), shield_toml);
    if let Some(gov) = governance_toml {
        write_file(&repo_dir.join(".agents/governance.toml"), gov);
    }
    write_file(&repo_dir.join("README.md"), "# initial\n");
    write_file(&repo_dir.join("src/app.txt"), "v1\n");
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "init"]);

    let canonical = std::fs::canonicalize(&repo_dir).unwrap();
    (scratch, canonical)
}

fn default_shield_toml() -> &'static str {
    r#"
schema_version = 1
harnesses = ["claude", "gemini", "antigravity"]

[verify]
base_branch = "main"
commands = ["true"]
"#
}

fn default_governance_toml() -> &'static str {
    r#"
schema_version = 1

[[tiers]]
name = "docs-tier"
patterns = ["docs/**", "notes.ipynb"]
docs = ["README.md"]

[[tiers]]
name = "generated-tier"
patterns = ["generated/**"]
docs = ["README.md"]
read_only = true
"#
}

fn claude_bash(command: &str, cwd: &Path) -> String {
    json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": { "command": command },
        "cwd": cwd
    })
    .to_string()
}

fn gemini_shell(command: &str, cwd: &Path) -> String {
    json!({
        "hook_event_name": "BeforeTool",
        "tool_name": "run_shell_command",
        "tool_input": { "command": command },
        "cwd": cwd
    })
    .to_string()
}

fn antigravity_cmd(command: &str, cwd: &Path) -> String {
    json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-1",
        "cwd": cwd,
        "workspacePaths": [cwd],
        "toolCall": {
            "id": "call-1",
            "name": "run_command",
            "args": { "CommandLine": command }
        }
    })
    .to_string()
}

fn write_verify_stamp(repo: &GitRepo, tree_sha: &str, prose_changed: bool, prose_files: &[&str]) {
    let head_sha = repo.head_sha().unwrap();
    let stamp = VerifyStamp {
        schema_version: 1,
        tree_sha: tree_sha.to_owned(),
        head_sha,
        verified_at: "2026-12-19T00:00:00Z".to_owned(),
        prose_gate_enabled: true,
        prose_changed,
        prose_files: prose_files.iter().map(|s| (*s).to_owned()).collect(),
        commands: vec!["true".to_owned()],
        base_branch: Some("main".to_owned()),
        dirty: false,
        spec_enabled: false,
        non_spec_changed: false,
        specs: vec![],
    };
    StateStore::for_repo(repo)
        .write_json(StampKind::Verify, tree_sha, &stamp)
        .unwrap();
}

fn write_review_stamp(repo: &GitRepo, tree_sha: &str, verdict: &str) {
    let stamp = ReviewStamp {
        schema_version: 1,
        tree_sha: tree_sha.to_owned(),
        verdict: verdict.to_owned(),
        recorded_at: "2026-12-19T00:01:00Z".to_owned(),
        reviewer: "humanizer".to_owned(),
    };
    StateStore::for_repo(repo)
        .write_json(StampKind::Review, tree_sha, &stamp)
        .unwrap();
}

fn parse_json(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|err| panic!("invalid json {s:?}: {err}"))
}

#[test]
fn test_git_invocations_tokenizer_and_heredoc() {
    assert_eq!(
        git_invocations(
            "git -C /repo --no-pager -c foo=bar --git-dir=.git --exec-path=/bin --namespace=ns --work-tree=/wt stash push -m wip"
        ),
        vec![GitInvocation {
            subcommand: "stash".to_owned(),
            args: vec!["push".to_owned(), "-m".to_owned(), "wip".to_owned()],
        }]
    );

    assert_eq!(
        git_invocations("echo $(/usr/bin/git stash) && git status # git commit"),
        vec![
            GitInvocation {
                subcommand: "stash".to_owned(),
                args: vec![],
            },
            GitInvocation {
                subcommand: "status".to_owned(),
                args: vec![],
            },
        ]
    );

    assert_eq!(
        git_invocations("git commit -m \"\" -n"),
        vec![GitInvocation {
            subcommand: "commit".to_owned(),
            args: vec!["-m".to_owned(), "".to_owned(), "-n".to_owned()],
        }]
    );

    assert_eq!(
        git_invocations("cat <<'EOF'\nprint('git stash')\nEOF\ngit status"),
        vec![GitInvocation {
            subcommand: "status".to_owned(),
            args: vec![],
        }]
    );

    assert_eq!(
        git_invocations("cat <<-EOF\n\tgit stash\n\tEOF\ngit stash push"),
        vec![GitInvocation {
            subcommand: "stash".to_owned(),
            args: vec!["push".to_owned()],
        }]
    );
}

#[test]
fn test_no_stash_parity() {
    let cwd = Path::new("/tmp");
    let blocked = [
        "git stash",
        "git stash pop",
        "git stash push -m wip",
        "git stash apply stash@{0}",
        "git -C /home/x/repo stash",
        "git --git-dir=.git stash save",
        "cd repo && git stash -q && pytest",
        "sudo git stash",
        "/usr/bin/git stash",
        "git stash -m list",
        "git stash -mfoo list",
        "git stash --message=wip list",
        "git stash --pathspec-from-file=paths list",
        "git stash -u list",
        "git stash -qm list",
        "git stash -- list",
        "git stash clear",
        "git stash branch new-branch",
        "echo \"<<EOF\" && git stash",
        "git commit -m \"first line\ndocs mention <<EOF\"\ngit stash",
        "git commit -m \"first\nsecond\" && echo \"<<EOF\"\ngit stash",
        "cat <<< \"hello\" && git stash",
        "git stash \"unclosed",
    ];
    for cmd in blocked {
        let out = handle_hook_str(HookGuard::NoStash, None, &claude_bash(cmd, cwd), cwd);
        let parsed = parse_json(&out);
        let hook_out = &parsed["hookSpecificOutput"];
        assert_eq!(hook_out["hookEventName"], "PreToolUse", "cmd: {cmd}");
        assert_eq!(hook_out["permissionDecision"], "deny", "cmd: {cmd}");
        let reason = hook_out["permissionDecisionReason"].as_str().unwrap();
        assert!(reason.contains("git show HEAD:<path>"), "cmd: {cmd}");
        assert!(reason.contains("git diff"), "cmd: {cmd}");
        assert!(reason.contains("git stash drop"), "cmd: {cmd}");
    }

    let allowed = [
        "git status",
        "git stash list",
        "git stash drop",
        "git stash show -p stash@{0}",
        "git commit -m 'stash the old notes'",
        "echo 'never git stash here'",
        "echo \"<<EOF && git stash\"",
        "git show HEAD:scripts/x.py > .tmp/x.py",
        "cat <<'EOF'\nprint('git stash')\nEOF",
        "cat <<-EOF\n\tgit stash\n\tEOF",
    ];
    for cmd in allowed {
        let out = handle_hook_str(HookGuard::NoStash, None, &claude_bash(cmd, cwd), cwd);
        assert!(out.is_empty(), "expected allow for {cmd:?}, got {out:?}");
    }

    let anti_allow = handle_hook_str(
        HookGuard::NoStash,
        None,
        &antigravity_cmd("git status", cwd),
        cwd,
    );
    assert_eq!(parse_json(&anti_allow), json!({"decision": "allow"}));

    let gem_allow = handle_hook_str(
        HookGuard::NoStash,
        None,
        &gemini_shell("git status", cwd),
        cwd,
    );
    assert_eq!(parse_json(&gem_allow), json!({"decision": "allow"}));
}

#[test]
fn test_no_noverify_bundled_flags_and_allow_cases() {
    let cwd = Path::new("/tmp");
    let blocked = [
        "git commit --no-verify",
        "git commit -n -m x",
        "git commit -an -m x",
        "git commit -nm x",
        "git commit -m \"\" -n",
        "git commit --unknown-m --no-verify",
        "git push --no-verify",
        "git push origin feat --no-verify",
    ];
    for cmd in blocked {
        let out = handle_hook_str(HookGuard::NoNoverify, None, &claude_bash(cmd, cwd), cwd);
        let parsed = parse_json(&out);
        assert_eq!(
            parsed["hookSpecificOutput"]["permissionDecision"], "deny",
            "expected deny for {cmd:?}"
        );
        let reason = parsed["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap();
        assert!(
            reason.contains("local git hooks must run"),
            "unexpected reason for {cmd:?}: {reason}"
        );
    }

    let allowed = [
        "git commit -mnew",
        "git commit --message=-n",
        "git commit --message=foo -m bar",
        "git commit -- -n",
        "git commit -m \"do not pass --no-verify or -n\"",
        "git commit -am \"fix\"",
        "git commit -am --no-verify",
        "git commit --signoff -m \"fix\"",
        "git commit --amend --no-edit",
        "git commit --dry-run",
        "git push -n origin feat",
        "git push origin feat",
    ];
    for cmd in allowed {
        let out = handle_hook_str(HookGuard::NoNoverify, None, &claude_bash(cmd, cwd), cwd);
        assert!(out.is_empty(), "expected allow for {cmd:?}, got {out:?}");
    }
}

#[test]
fn test_verify_gate_blocks_and_allows_across_harnesses_and_fallback() {
    let (_scratch, repo_dir) = init_repo(default_shield_toml(), None);
    let agents_dir = repo_dir.join(".agents");
    let repo = GitRepo::discover(&repo_dir).unwrap();
    let head_tree = repo.head_tree().unwrap().unwrap();
    let short_sha = &head_tree[..8];

    // Missing verify stamp blocks shell push, bundle create, and all 3 MCP push shapes.
    let claude_push = handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash("git push origin main", &repo_dir),
        &agents_dir,
    );
    let claude_push_json = parse_json(&claude_push);
    assert_eq!(
        claude_push_json["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );
    let reason = claude_push_json["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap();
    assert!(
        reason.contains("ananas-shield verify") && reason.contains(short_sha),
        "reason: {reason}"
    );

    let bundle_create = handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash("git bundle create .tmp/push.bundle main", &repo_dir),
        &agents_dir,
    );
    assert_eq!(
        parse_json(&bundle_create)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    let claude_mcp = json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "mcp__git-gate__push",
        "tool_input": { "repo": "o/r", "branch": "feat" },
        "cwd": repo_dir
    })
    .to_string();
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::VerifyGate,
            None,
            &claude_mcp,
            &agents_dir
        ))["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    let gemini_mcp = json!({
        "hook_event_name": "BeforeTool",
        "tool_name": "mcp_git-gate_push",
        "tool_input": { "repo": "o/r", "branch": "feat" },
        "cwd": repo_dir
    })
    .to_string();
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::VerifyGate,
            None,
            &gemini_mcp,
            &agents_dir
        ))["decision"],
        "deny"
    );

    let antigravity_mcp = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-1",
        "workspacePaths": [repo_dir],
        "toolCall": {
            "id": "call-2",
            "name": "call_mcp_tool",
            "args": { "ServerName": "git-gate", "ToolName": "push" }
        }
    })
    .to_string();
    let anti_deny = parse_json(&handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &antigravity_mcp,
        &agents_dir,
    ));
    assert_eq!(anti_deny["decision"], "deny");
    assert!(anti_deny.get("additionalContext").is_none());

    // Bundle verify and list-heads are always allowed even without stamps.
    for safe in [
        "git bundle verify .tmp/push.bundle",
        "git bundle list-heads .tmp/push.bundle",
    ] {
        let out = handle_hook_str(
            HookGuard::VerifyGate,
            None,
            &claude_bash(safe, &repo_dir),
            &agents_dir,
        );
        assert!(out.is_empty(), "expected allow for {safe:?}, got {out:?}");
    }

    // Stale verify stamp (wrong tree_sha inside file at current tree path) still denies.
    let stale_stamp = VerifyStamp {
        schema_version: 1,
        tree_sha: "0000000000000000000000000000000000000000".to_owned(),
        head_sha: repo.head_sha().unwrap(),
        verified_at: "2026-12-19T00:00:00Z".to_owned(),
        prose_gate_enabled: true,
        prose_changed: false,
        prose_files: vec![],
        commands: vec!["true".to_owned()],
        base_branch: Some("main".to_owned()),
        dirty: false,
        spec_enabled: false,
        non_spec_changed: false,
        specs: vec![],
    };
    StateStore::for_repo(&repo)
        .write_json(StampKind::Verify, &head_tree, &stale_stamp)
        .unwrap();
    let stale_out = handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash("git push", &repo_dir),
        &agents_dir,
    );
    assert_eq!(
        parse_json(&stale_out)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // Malformed verify stamp JSON denies.
    let bad_path = repo
        .common_dir
        .join("agent-state/verify")
        .join(format!("{head_tree}.json"));
    write_file(&bad_path, "{not valid json");
    let bad_out = handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash("git push", &repo_dir),
        &agents_dir,
    );
    assert_eq!(
        parse_json(&bad_out)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // Valid verify stamp with prose_changed=true blocks when review stamp missing.
    write_verify_stamp(&repo, &head_tree, true, &["README.md", "docs/guide.md"]);
    let no_review = parse_json(&handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash("git push", &repo_dir),
        &agents_dir,
    ));
    let no_review_reason = no_review["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap();
    assert!(
        no_review_reason.contains("README.md")
            && no_review_reason.contains("docs/guide.md")
            && no_review_reason.contains("ananas-shield review-stamp"),
        "reason: {no_review_reason}"
    );

    // review verdict == "fail" still blocks.
    write_review_stamp(&repo, &head_tree, "fail");
    let fail_review = parse_json(&handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash("git push", &repo_dir),
        &agents_dir,
    ));
    assert_eq!(
        fail_review["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // review verdict == "pass" allows all harnesses.
    write_review_stamp(&repo, &head_tree, "pass");
    assert!(
        handle_hook_str(HookGuard::VerifyGate, None, &claude_mcp, &agents_dir).is_empty(),
        "expected claude allow"
    );
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::VerifyGate,
            None,
            &gemini_mcp,
            &agents_dir
        )),
        json!({"decision": "allow"})
    );
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::VerifyGate,
            None,
            &antigravity_mcp,
            &agents_dir
        )),
        json!({"decision": "allow"})
    );

    // Fallback .tmp/agent-state/ also satisfies verify_gate when common_dir stamps are absent.
    std::fs::remove_dir_all(repo.common_dir.join("agent-state")).unwrap();
    write_file(&repo.common_dir.join("agent-state"), "readonly-collision\n");
    write_verify_stamp(&repo, &head_tree, true, &["README.md"]);
    write_review_stamp(&repo, &head_tree, "pass");
    assert!(
        repo.toplevel
            .join(".tmp/agent-state/verify")
            .join(format!("{head_tree}.json"))
            .is_file()
    );
    assert!(handle_hook_str(HookGuard::VerifyGate, None, &claude_mcp, &agents_dir).is_empty());
}

#[test]
fn test_verify_gate_allows_outside_git_repo_and_unborn_head() {
    // Use filesystem root because scratch_tempdir() lives inside this git repo's .tmp/.
    let outside_dir = Path::new("/");
    assert!(
        handle_hook_str(
            HookGuard::VerifyGate,
            None,
            &claude_bash("git push", outside_dir),
            outside_dir
        )
        .is_empty()
    );

    let scratch = scratch_tempdir();
    let unborn_dir = scratch.path().join("unborn");
    std::fs::create_dir_all(&unborn_dir).unwrap();
    run_git(&unborn_dir, &["init", "-b", "main"]);
    assert!(
        handle_hook_str(
            HookGuard::VerifyGate,
            None,
            &claude_bash("git push", &unborn_dir),
            &unborn_dir
        )
        .is_empty()
    );
}

#[test]
fn test_stop_verify_loop_guards_clean_dirty_and_stamps() {
    let (_scratch, repo_dir) = init_repo(default_shield_toml(), None);
    let agents_dir = repo_dir.join(".agents");

    // Loop guards allow immediately even with dirty tree.
    write_file(&repo_dir.join("src/app.txt"), "dirty\n");
    let claude_loop = json!({
        "hook_event_name": "Stop",
        "stop_hook_active": true,
        "cwd": repo_dir
    })
    .to_string();
    assert!(handle_hook_str(HookGuard::StopVerify, None, &claude_loop, &agents_dir).is_empty());

    let gemini_loop = json!({
        "hook_event_name": "AfterAgent",
        "stop_hook_active": true,
        "cwd": repo_dir
    })
    .to_string();
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::StopVerify,
            None,
            &gemini_loop,
            &agents_dir
        )),
        json!({})
    );

    let anti_cont = json!({
        "hookEventName": "Stop",
        "continuationActive": true,
        "terminationReason": "NO_TOOL_CALL",
        "cwd": repo_dir
    })
    .to_string();
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::StopVerify,
            None,
            &anti_cont,
            &agents_dir
        )),
        json!({"decision": "allow"})
    );

    let anti_cancel = json!({
        "hookEventName": "Stop",
        "continuationActive": false,
        "terminationReason": "USER_CANCELED",
        "cwd": repo_dir
    })
    .to_string();
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::StopVerify,
            None,
            &anti_cancel,
            &agents_dir
        )),
        json!({"decision": "allow"})
    );

    // Dirty tracked tree blocks once with exact per-harness payloads.
    let claude_stop = json!({
        "hook_event_name": "Stop",
        "stop_hook_active": false,
        "cwd": repo_dir
    })
    .to_string();
    let claude_dirty = parse_json(&handle_hook_str(
        HookGuard::StopVerify,
        None,
        &claude_stop,
        &agents_dir,
    ));
    assert_eq!(claude_dirty["decision"], "block");
    assert!(
        claude_dirty["reason"]
            .as_str()
            .unwrap()
            .contains("ananas-shield verify")
    );

    let gemini_stop = json!({
        "hook_event_name": "AfterAgent",
        "stop_hook_active": false,
        "cwd": repo_dir
    })
    .to_string();
    let gemini_dirty = parse_json(&handle_hook_str(
        HookGuard::StopVerify,
        None,
        &gemini_stop,
        &agents_dir,
    ));
    assert_eq!(gemini_dirty["decision"], "deny");

    let anti_stop = json!({
        "hookEventName": "Stop",
        "continuationActive": false,
        "terminationReason": "NO_TOOL_CALL",
        "cwd": repo_dir
    })
    .to_string();
    let anti_dirty = parse_json(&handle_hook_str(
        HookGuard::StopVerify,
        None,
        &anti_stop,
        &agents_dir,
    ));
    assert_eq!(anti_dirty["decision"], "continue");

    // Clean Q&A turn (0 commits ahead of main) allows across all 3 harnesses.
    run_git(&repo_dir, &["checkout", "--", "src/app.txt"]);
    assert!(handle_hook_str(HookGuard::StopVerify, None, &claude_stop, &agents_dir).is_empty());
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::StopVerify,
            None,
            &gemini_stop,
            &agents_dir
        )),
        json!({})
    );
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::StopVerify,
            None,
            &anti_stop,
            &agents_dir
        )),
        json!({"decision": "allow"})
    );

    // Commit ahead of main without verify stamp blocks.
    run_git(&repo_dir, &["checkout", "-b", "feat"]);
    write_file(&repo_dir.join("README.md"), "# changed\n");
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "update readme"]);
    let repo = GitRepo::discover(&repo_dir).unwrap();
    let head_tree = repo.head_tree().unwrap().unwrap();

    let missing_stamp = parse_json(&handle_hook_str(
        HookGuard::StopVerify,
        None,
        &claude_stop,
        &agents_dir,
    ));
    assert_eq!(missing_stamp["decision"], "block");
    assert!(
        missing_stamp["reason"]
            .as_str()
            .unwrap()
            .contains("ananas-shield verify")
    );

    // Verify stamp with prose_changed and review fail blocks naming review-stamp.
    write_verify_stamp(&repo, &head_tree, true, &["README.md"]);
    write_review_stamp(&repo, &head_tree, "fail");
    let fail_review = parse_json(&handle_hook_str(
        HookGuard::StopVerify,
        None,
        &anti_stop,
        &agents_dir,
    ));
    assert_eq!(fail_review["decision"], "continue");
    assert!(
        fail_review["reason"]
            .as_str()
            .unwrap()
            .contains("ananas-shield review-stamp")
    );

    // Review pass allows.
    write_review_stamp(&repo, &head_tree, "pass");
    assert!(handle_hook_str(HookGuard::StopVerify, None, &claude_stop, &agents_dir).is_empty());
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::StopVerify,
            None,
            &gemini_stop,
            &agents_dir
        )),
        json!({})
    );
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::StopVerify,
            None,
            &anti_stop,
            &agents_dir
        )),
        json!({"decision": "allow"})
    );

    // Empty verify.commands allows even on a dirty tree.
    let (_scratch_empty, empty_repo) =
        init_repo("schema_version = 1\nharnesses = [\"claude\"]\n", None);
    write_file(&empty_repo.join("src/app.txt"), "dirty\n");
    let empty_stop = json!({
        "hook_event_name": "Stop",
        "stop_hook_active": false,
        "cwd": empty_repo
    })
    .to_string();
    assert!(
        handle_hook_str(
            HookGuard::StopVerify,
            None,
            &empty_stop,
            &empty_repo.join(".agents")
        )
        .is_empty()
    );

    // Unborn HEAD with clean tree allows.
    let scratch_unborn = scratch_tempdir();
    let unborn_repo = scratch_unborn.path().join("unborn");
    std::fs::create_dir_all(&unborn_repo).unwrap();
    run_git(&unborn_repo, &["init", "-b", "main"]);
    write_file(
        &unborn_repo.join(".agents/shield.toml"),
        default_shield_toml(),
    );
    let unborn_stop = json!({
        "hook_event_name": "Stop",
        "stop_hook_active": false,
        "cwd": unborn_repo
    })
    .to_string();
    assert!(
        handle_hook_str(
            HookGuard::StopVerify,
            None,
            &unborn_stop,
            &unborn_repo.join(".agents")
        )
        .is_empty()
    );
}

#[test]
fn test_governed_write_uses_stdin_cwd_across_all_harnesses() {
    let (_scratch, repo_dir) = init_repo(default_shield_toml(), Some(default_governance_toml()));
    let agents_dir = repo_dir.join(".agents");

    // Claude tools including NotebookEdit (notebook_path).
    for (tool, key, path) in [
        ("Edit", "file_path", "docs/spec.md"),
        ("Write", "file_path", "docs/new.md"),
        ("MultiEdit", "file_path", "docs/spec.md"),
        ("NotebookEdit", "notebook_path", "notes.ipynb"),
    ] {
        let payload = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
            "tool_input": { key: path },
            "cwd": repo_dir
        })
        .to_string();
        let parsed = parse_json(&handle_hook_str(
            HookGuard::GovernedWrite,
            None,
            &payload,
            &agents_dir,
        ));
        assert_eq!(
            parsed["hookSpecificOutput"]["permissionDecision"], "deny",
            "tool: {tool}"
        );
        let reason = parsed["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap();
        assert_eq!(
            reason,
            format!(
                "Call get_docs(tier=\"docs-tier\") -> get_file(path=\"{path}\") -> patch_file(...) via the governance MCP server."
            )
        );
    }

    // Gemini write_file / replace.
    for tool in ["write_file", "replace"] {
        let payload = json!({
            "hook_event_name": "BeforeTool",
            "tool_name": tool,
            "tool_input": { "file_path": "docs/guide.md" },
            "cwd": repo_dir
        })
        .to_string();
        let parsed = parse_json(&handle_hook_str(
            HookGuard::GovernedWrite,
            None,
            &payload,
            &agents_dir,
        ));
        assert_eq!(parsed["decision"], "deny");
        assert!(parsed["reason"].as_str().unwrap().contains("docs-tier"));
    }

    // Antigravity edit/write tools with relative Path & TargetFile resolved against stdin cwd (not .agents).
    for (tool, key) in [
        ("edit_file", "Path"),
        ("write_file", "Path"),
        ("write_to_file", "TargetFile"),
        ("replace_file_content", "TargetFile"),
        ("multi_replace_file_content", "TargetFile"),
    ] {
        let payload = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-1",
            "cwd": repo_dir,
            "toolCall": {
                "id": "c1",
                "name": tool,
                "args": { key: "docs/arch.md" }
            }
        })
        .to_string();
        let parsed = parse_json(&handle_hook_str(
            HookGuard::GovernedWrite,
            None,
            &payload,
            &agents_dir,
        ));
        assert_eq!(parsed["decision"], "deny", "tool: {tool}");
        assert!(parsed.get("additionalContext").is_none());
        let obj = parsed.as_object().unwrap();
        assert!(
            obj.keys().all(|k| k == "decision" || k == "reason"),
            "unexpected keys in {obj:?}"
        );
        assert_eq!(
            parsed["reason"],
            "Call get_docs(tier=\"docs-tier\") -> get_file(path=\"docs/arch.md\") -> patch_file(...) via the governance MCP server."
        );
    }

    // read_only tier message.
    let ro_payload = json!({
        "hookEventName": "PreToolUse",
        "cwd": repo_dir,
        "toolCall": {
            "id": "c2",
            "name": "edit_file",
            "args": { "Path": repo_dir.join("generated/out.txt") }
        }
    })
    .to_string();
    let ro_parsed = parse_json(&handle_hook_str(
        HookGuard::GovernedWrite,
        None,
        &ro_payload,
        &agents_dir,
    ));
    assert_eq!(ro_parsed["decision"], "deny");
    let ro_reason = ro_parsed["reason"].as_str().unwrap();
    assert!(
        ro_reason.contains("generated/out.txt")
            && ro_reason.contains("generated-tier")
            && ro_reason.contains("read-only")
            && ro_reason.contains("get_file"),
        "reason: {ro_reason}"
    );

    // Ungoverned path is allowed across all harnesses.
    let ungoverned_claude = json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Edit",
        "tool_input": { "file_path": "src/app.txt" },
        "cwd": repo_dir
    })
    .to_string();
    assert!(
        handle_hook_str(
            HookGuard::GovernedWrite,
            None,
            &ungoverned_claude,
            &agents_dir
        )
        .is_empty()
    );

    let ungoverned_anti = json!({
        "hookEventName": "PreToolUse",
        "cwd": repo_dir,
        "toolCall": {
            "id": "c3",
            "name": "edit_file",
            "args": { "Path": "src/app.txt" }
        }
    })
    .to_string();
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::GovernedWrite,
            None,
            &ungoverned_anti,
            &agents_dir
        )),
        json!({"decision": "allow"})
    );

    // Missing governance.toml and governance.enabled = false both allow.
    let (_scratch_no_gov, no_gov_repo) = init_repo(default_shield_toml(), None);
    let no_gov_payload = json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Edit",
        "tool_input": { "file_path": "docs/spec.md" },
        "cwd": no_gov_repo
    })
    .to_string();
    assert!(
        handle_hook_str(
            HookGuard::GovernedWrite,
            None,
            &no_gov_payload,
            &no_gov_repo.join(".agents")
        )
        .is_empty()
    );

    let disabled_shield = r#"
schema_version = 1
harnesses = ["claude"]

[governance]
enabled = false
"#;
    let (_scratch_dis, dis_repo) = init_repo(disabled_shield, Some(default_governance_toml()));
    let dis_payload = json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Edit",
        "tool_input": { "file_path": "docs/spec.md" },
        "cwd": dis_repo
    })
    .to_string();
    assert!(
        handle_hook_str(
            HookGuard::GovernedWrite,
            None,
            &dis_payload,
            &dis_repo.join(".agents")
        )
        .is_empty()
    );
}

#[test]
fn test_governed_err_claude_and_gemini() {
    let (_scratch, repo_dir) = init_repo(default_shield_toml(), Some(default_governance_toml()));
    let agents_dir = repo_dir.join(".agents");

    let claude_fail = json!({
        "hook_event_name": "PostToolUseFailure",
        "tool_name": "Edit",
        "tool_input": { "file_path": "docs/spec.md" },
        "error": "Read-only file system",
        "cwd": repo_dir
    })
    .to_string();
    let claude_out = parse_json(&handle_hook_str(
        HookGuard::GovernedErr,
        None,
        &claude_fail,
        &agents_dir,
    ));
    assert_eq!(
        claude_out["hookSpecificOutput"]["hookEventName"],
        "PostToolUseFailure"
    );
    assert!(
        claude_out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("docs-tier")
    );

    // Claude ungoverned stays silent.
    let claude_ungov = json!({
        "hook_event_name": "PostToolUseFailure",
        "tool_name": "Edit",
        "tool_input": { "file_path": "src/app.txt" },
        "error": "Read-only file system",
        "cwd": repo_dir
    })
    .to_string();
    assert!(handle_hook_str(HookGuard::GovernedErr, None, &claude_ungov, &agents_dir).is_empty());

    // Gemini AfterTool with error in tool_response.error.
    let gemini_fail = json!({
        "hook_event_name": "AfterTool",
        "tool_name": "write_file",
        "tool_input": { "file_path": "docs/spec.md" },
        "tool_response": { "error": "EROFS: read-only file system" },
        "cwd": repo_dir
    })
    .to_string();
    let gemini_out = parse_json(&handle_hook_str(
        HookGuard::GovernedErr,
        None,
        &gemini_fail,
        &agents_dir,
    ));
    assert!(
        gemini_out["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("get_docs(tier=\"docs-tier\")")
    );

    // Gemini AfterTool with stderr permission marker.
    let gemini_stderr = json!({
        "hook_event_name": "AfterTool",
        "tool_name": "replace",
        "tool_input": { "file_path": "docs/spec.md" },
        "tool_response": { "stderr": "open docs/spec.md: Permission denied" },
        "cwd": repo_dir
    })
    .to_string();
    assert!(
        parse_json(&handle_hook_str(
            HookGuard::GovernedErr,
            None,
            &gemini_stderr,
            &agents_dir
        ))["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .is_some()
    );

    // Gemini AfterTool success emits {}.
    let gemini_ok = json!({
        "hook_event_name": "AfterTool",
        "tool_name": "write_file",
        "tool_input": { "file_path": "docs/spec.md" },
        "tool_response": { "success": true, "output": "ok" },
        "cwd": repo_dir
    })
    .to_string();
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::GovernedErr,
            None,
            &gemini_ok,
            &agents_dir
        )),
        json!({})
    );

    // Gemini AfterTool failure on ungoverned path emits {}.
    let gemini_ungov = json!({
        "hook_event_name": "AfterTool",
        "tool_name": "write_file",
        "tool_input": { "file_path": "src/app.txt" },
        "tool_response": { "error": "Permission denied" },
        "cwd": repo_dir
    })
    .to_string();
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::GovernedErr,
            None,
            &gemini_ungov,
            &agents_dir
        )),
        json!({})
    );
}

#[test]
fn test_session_start_across_harnesses_and_unset_noop() {
    let shield_with_compact = r#"
schema_version = 1
harnesses = ["claude", "gemini", "antigravity"]

[hooks]
session_start_compact = "Re-read docs/plans/current.md after compaction."
"#;
    let (_scratch, repo_dir) = init_repo(shield_with_compact, None);
    let agents_dir = repo_dir.join(".agents");

    let claude_in = json!({
        "hook_event_name": "SessionStart",
        "cwd": repo_dir
    })
    .to_string();
    let claude_out = parse_json(&handle_hook_str(
        HookGuard::SessionStart,
        None,
        &claude_in,
        &agents_dir,
    ));
    assert_eq!(
        claude_out,
        json!({
            "hookSpecificOutput": {
                "hookEventName": "SessionStart",
                "additionalContext": "Re-read docs/plans/current.md after compaction."
            }
        })
    );

    let gemini_out = parse_json(&handle_hook_str(
        HookGuard::SessionStart,
        Some(HarnessArg::Gemini),
        &claude_in,
        &agents_dir,
    ));
    assert_eq!(
        gemini_out,
        json!({
            "hookSpecificOutput": {
                "additionalContext": "Re-read docs/plans/current.md after compaction."
            }
        })
    );

    let anti_in = json!({
        "hookEventName": "SessionStart",
        "conversationId": "conv-1",
        "workspacePaths": [repo_dir]
    })
    .to_string();
    let anti_out = parse_json(&handle_hook_str(
        HookGuard::SessionStart,
        None,
        &anti_in,
        &agents_dir,
    ));
    assert_eq!(
        anti_out,
        json!({
            "injectSteps": [{
                "systemMessage": {
                    "systemMessage": "Re-read docs/plans/current.md after compaction."
                }
            }]
        })
    );

    // Unset session_start_compact -> no-op across all 3 harnesses.
    let (_scratch2, repo_dir2) = init_repo(default_shield_toml(), None);
    let agents_dir2 = repo_dir2.join(".agents");
    let claude_in2 = json!({ "hook_event_name": "SessionStart", "cwd": repo_dir2 }).to_string();
    assert!(handle_hook_str(HookGuard::SessionStart, None, &claude_in2, &agents_dir2).is_empty());
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::SessionStart,
            Some(HarnessArg::Gemini),
            &claude_in2,
            &agents_dir2
        )),
        json!({})
    );
    let anti_in2 = json!({
        "hookEventName": "SessionStart",
        "cwd": repo_dir2
    })
    .to_string();
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::SessionStart,
            None,
            &anti_in2,
            &agents_dir2
        )),
        json!({})
    );
}

#[test]
fn test_malformed_json_fails_open_and_override_works() {
    let cwd = Path::new("/tmp");
    for bad in ["", "   ", "{broken", "[]", "\"str\"", "42"] {
        assert!(handle_hook_str(HookGuard::NoStash, None, bad, cwd).is_empty());
        assert!(handle_hook_str(HookGuard::VerifyGate, None, bad, cwd).is_empty());
        assert!(handle_hook_str(HookGuard::StopVerify, None, bad, cwd).is_empty());
    }

    // Explicit harness override wins over auto-detection.
    let payload = json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": { "command": "git status" },
        "cwd": cwd
    })
    .to_string();
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::NoStash,
            Some(HarnessArg::Gemini),
            &payload,
            cwd
        )),
        json!({"decision": "allow"})
    );
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::NoStash,
            Some(HarnessArg::Antigravity),
            &payload,
            cwd
        )),
        json!({"decision": "allow"})
    );
}

#[test]
fn test_backtick_command_substitution_blocked_by_guards() {
    let (_scratch, repo_dir) = init_repo(default_shield_toml(), None);
    let agents_dir = repo_dir.join(".agents");

    assert_eq!(
        git_invocations("echo `git stash`"),
        vec![GitInvocation {
            subcommand: "stash".to_owned(),
            args: vec![],
        }]
    );

    let stash_out = handle_hook_str(
        HookGuard::NoStash,
        None,
        &claude_bash("echo `git stash`", &repo_dir),
        &agents_dir,
    );
    assert_eq!(
        parse_json(&stash_out)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    let noverify_out = handle_hook_str(
        HookGuard::NoNoverify,
        None,
        &claude_bash("echo `git commit --no-verify`", &repo_dir),
        &agents_dir,
    );
    assert_eq!(
        parse_json(&noverify_out)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    let push_out = handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash("echo `git push`", &repo_dir),
        &agents_dir,
    );
    assert_eq!(
        parse_json(&push_out)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // Unclosed quote falls back to fallback_tokenize, which also splits on backticks.
    let fallback_out = handle_hook_str(
        HookGuard::NoStash,
        None,
        &claude_bash("echo \"`git stash`", &repo_dir),
        &agents_dir,
    );
    assert_eq!(
        parse_json(&fallback_out)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // Single-quoted backticks are literal text and stay allowed.
    let single_quoted = handle_hook_str(
        HookGuard::NoStash,
        None,
        &claude_bash("echo '`git stash`'", &repo_dir),
        &agents_dir,
    );
    assert!(
        single_quoted.is_empty(),
        "expected allow for single-quoted backticks, got {single_quoted:?}"
    );
}

#[test]
fn test_shell_hardening_redirections_wrappers_aliases_subst_and_heredocs() {
    let cwd = Path::new("/tmp");

    // Non-git commands mentioning git must NOT false-positive.
    for safe in [
        "echo git stash",
        "rg -n git push src/",
        "printf '%s %s' git stash",
        "cat <<'EOF'\n  EOF\ngit stash\nEOF",
    ] {
        assert!(
            git_invocations(safe).is_empty(),
            "expected no git invocations for {safe:?}, got {:?}",
            git_invocations(safe)
        );
    }

    // Shell bypasses that MUST be caught by no_stash.
    for stash_cmd in [
        "FOO=/git git stash",
        "env X=/git git stash",
        "sudo -u git git stash",
        "git 2>&1 stash",
        "git>/dev/null stash",
        "git --attr-source HEAD stash",
        "git --config-env a.b=HOME stash",
        "git -c alias.s=stash s",
        "echo \"$(git stash)\"",
        "echo \"`git stash`\"",
        "sh -c 'git stash'",
        "eval 'git stash'",
        ": $((1 << EOF))\ngit stash",
        "cat <<'E'OF\nignored\nEOF\ngit stash",
        "cat <<-'COMMIT-MSG'\n\tignored\n\tCOMMIT-MSG\ngit stash",
    ] {
        let out = handle_hook_str(HookGuard::NoStash, None, &claude_bash(stash_cmd, cwd), cwd);
        assert_eq!(
            parse_json(&out)["hookSpecificOutput"]["permissionDecision"],
            "deny",
            "expected no_stash deny for {stash_cmd:?}"
        );
    }

    // no_noverify bypasses (optional-value flags -S/-u/--untracked-files, prefixes, -c hooksPath, alias, merge).
    for noverify_cmd in [
        "git commit -S -n -m x",
        "git commit -S --no-verify -m x",
        "git commit -u -n -m x",
        "git commit --untracked-files --no-verify -m x",
        "git commit 2>&1 --no-verify -m x",
        "git commit --no-ver -m x",
        "git push --no-veri origin main",
        "git merge --no-verify feat",
        "git -c core.hooksPath=/dev/null commit -m x",
        "GIT_CONFIG_PARAMETERS=\"'core.hooksPath=/dev/null'\" git commit -m x",
        "git -c alias.c='commit --no-verify' c -m x",
        "bash -lc 'git commit -n -m x'",
    ] {
        let out = handle_hook_str(
            HookGuard::NoNoverify,
            None,
            &claude_bash(noverify_cmd, cwd),
            cwd,
        );
        assert_eq!(
            parse_json(&out)["hookSpecificOutput"]["permissionDecision"],
            "deny",
            "expected no_noverify deny for {noverify_cmd:?}"
        );
    }
}

#[test]
fn test_governed_write_symlink_parent_cross_repo_malformed_and_gemini_success() {
    let (_scratch, repo_dir) = init_repo(default_shield_toml(), Some(default_governance_toml()));
    let agents_dir = repo_dir.join(".agents");
    write_file(&repo_dir.join("docs/sub/nested.md"), "# n\n");
    write_file(&repo_dir.join("docs/guide.md"), "# guide\n");

    // Symlink + `..` traversal must resolve symlink BEFORE applying `..`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        std::fs::create_dir_all(repo_dir.join(".tmp")).unwrap();
        symlink(repo_dir.join("docs/sub"), repo_dir.join(".tmp/link")).unwrap();
        let sym_payload = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "Write",
            "tool_input": { "file_path": ".tmp/link/../guide.md" },
            "cwd": repo_dir
        })
        .to_string();
        let out = handle_hook_str(HookGuard::GovernedWrite, None, &sym_payload, &agents_dir);
        assert_eq!(
            parse_json(&out)["hookSpecificOutput"]["permissionDecision"],
            "deny",
            "symlink/../guide.md must not bypass governed_write"
        );
    }

    // Cross-repo / external-CWD absolute path to governed file must still be denied.
    let cross_payload = json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Edit",
        "tool_input": { "file_path": repo_dir.join("docs/guide.md") },
        "cwd": "/"
    })
    .to_string();
    let cross_out = handle_hook_str(
        HookGuard::GovernedWrite,
        None,
        &cross_payload,
        Path::new("/"),
    );
    assert_eq!(
        parse_json(&cross_out)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // Gemini AfterTool with success=true and "Permission denied" in output must NOT trigger governed_err.
    let gem_ok = json!({
        "hook_event_name": "AfterTool",
        "tool_name": "replace",
        "tool_input": { "file_path": "docs/guide.md" },
        "tool_response": { "success": true, "output": "diff contains Permission denied text" },
        "cwd": repo_dir
    })
    .to_string();
    assert_eq!(
        parse_json(&handle_hook_str(
            HookGuard::GovernedErr,
            None,
            &gem_ok,
            &agents_dir
        )),
        json!({})
    );

    // Malformed governance.toml fails closed on governed_write.
    write_file(&repo_dir.join(".agents/governance.toml"), "not = [valid\n");
    let bad_cfg_payload = json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Edit",
        "tool_input": { "file_path": "docs/guide.md" },
        "cwd": repo_dir
    })
    .to_string();
    let bad_out = handle_hook_str(
        HookGuard::GovernedWrite,
        None,
        &bad_cfg_payload,
        &agents_dir,
    );
    assert_eq!(
        parse_json(&bad_out)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );
}

#[test]
fn test_verify_gate_chdir_non_head_ref_dirty_and_base_mismatch() {
    let (_scratch, repo_dir) = init_repo(default_shield_toml(), None);
    let repo = GitRepo::discover(&repo_dir).unwrap();
    let main_tree = repo.head_tree().unwrap().unwrap();
    write_verify_stamp(&repo, &main_tree, false, &[]);

    // Create an unverified branch, then switch back to verified `main`.
    run_git(&repo_dir, &["checkout", "-b", "unverified-feat"]);
    write_file(&repo_dir.join("src/new.txt"), "unverified\n");
    run_git(&repo_dir, &["add", "src/new.txt"]);
    run_git(&repo_dir, &["commit", "-m", "unverified commit"]);
    run_git(&repo_dir, &["checkout", "main"]);

    // Pushing unverified-feat while HEAD is verified main must be denied.
    let push_unverified = handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash("git push origin unverified-feat", &repo_dir),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&push_unverified)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // Bundling unverified-feat while HEAD is verified main must be denied.
    let bundle_unverified = handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash(
            "git bundle create .tmp/push.bundle unverified-feat --not main",
            &repo_dir,
        ),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&bundle_unverified)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // `git -C <unverified_repo> push` from outside repo must discover <unverified_repo> and deny.
    let (_scratch2, other_repo) = init_repo(default_shield_toml(), None);
    let chdir_push = handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash(
            &format!("git -C {} push", other_repo.display()),
            Path::new("/"),
        ),
        Path::new("/"),
    );
    assert_eq!(
        parse_json(&chdir_push)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // Dirty stamp must be rejected by verify_gate.
    let dirty_stamp = VerifyStamp {
        schema_version: 1,
        tree_sha: main_tree.clone(),
        head_sha: repo.head_sha().unwrap(),
        verified_at: "2026-12-19T00:00:00Z".to_owned(),
        prose_gate_enabled: true,
        prose_changed: false,
        prose_files: vec![],
        commands: vec!["true".to_owned()],
        base_branch: Some("main".to_owned()),
        dirty: true,
        spec_enabled: false,
        non_spec_changed: false,
        specs: vec![],
    };
    StateStore::for_repo(&repo)
        .write_json(StampKind::Verify, &main_tree, &dirty_stamp)
        .unwrap();
    let dirty_out = handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash("git push", &repo_dir),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&dirty_out)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // Stamp recorded with --base HEAD instead of configured main must be rejected.
    let wrong_base_stamp = VerifyStamp {
        dirty: false,
        base_branch: Some("HEAD".to_owned()),
        ..dirty_stamp
    };
    StateStore::for_repo(&repo)
        .write_json(StampKind::Verify, &main_tree, &wrong_base_stamp)
        .unwrap();
    let wrong_base_out = handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash("git push", &repo_dir),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&wrong_base_out)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );
}
