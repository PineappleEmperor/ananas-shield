#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;

use ananas_shield::cli::HookGuard;
use ananas_shield::config::ShieldConfig;
use ananas_shield::git::{GitRepo, StampKind, StateStore};
use ananas_shield::hook::handle_hook_str;
use ananas_shield::spec::{
    DesignStamp, STEP_SPEC_TEMPLATE_PATH, SpecMode, check_spec_content, run_design_stamp,
    run_spec_check, run_spec_check_changed, run_spec_init, run_spec_review_stamp,
};
use ananas_shield::sync::run_sync;
use ananas_shield::verify::{run_review_stamp, run_verify};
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

fn valid_full_spec(extra_test: Option<&str>) -> String {
    let test_marker = extra_test
        .map(|name| format!(" (test: `{name}`)"))
        .unwrap_or_default();
    format!(
        r#"---
mode: full
---

## 0. Purpose

Operators need verified peer checks on the control socket.

## 1. Goal

Enforce peer UID verification; `cargo test peer_uid` passes.

## 2. Scope

Touches `src/security/auth.rs` and caller `src/cli.rs`. Out of scope: LAN tokens.

## 3. Interfaces

Consumes socket peer credentials; produces structured audit event v1.

## 4. Inherited wiring

n/a: greenfield module with no inherited wiring.

## 5. Trust boundaries

Control socket boundary:
- Spoofing: verify peer UID via SO_PEERCRED.
- Tampering: reject non-owner writes via 0600 mode.
- Repudiation: log every refused connect.
- Information disclosure: return generic error without leaking paths.
- Denial of service: enforce 5s read timeout.
- Elevation of privilege: never fall back to host shell.

## 6. Invariants

- MUST NEVER accept a peer with non-matching UID{test_marker}.

## 7. Abuse cases

Foreign UID connect, replayed token, oversized frame.

## 8. Fail-closed order

Validate peer UID before reading payload; close socket immediately on refusal.

## 9. Lifecycle

n/a: stateless request/response handler with 5s timeout owned by listener.

## 10. Version skew

n/a: no wire version change in this step.

## 11. What shows

Audit line on refusal and clear user-facing error.

## 12. Tests first

Unit test for UID check and end-to-end socket seam test, both failing before code.

## 13. Decisions

Use SO_PEERCRED rather than bearer file tokens for zero-secret auth.

## 14. Budget

120 non-test lines; stop if crossing 160.

## 15. Review focus

Check invariants 6-8: peer UID verified before any side effect.
"#
    )
}

fn valid_small_spec() -> String {
    r#"---
mode: small
small_reason: "CLI copy tweak with no trust boundary or state"
---

## 0. Purpose

Clarify error text for missing flag.

## 1. Goal

Update CLI message; `cargo test cli_help` passes.

## 2. Scope

Only `src/ui.rs`. Out of scope: auth logic.

## 6. Invariants

- MUST ALWAYS preserve exit code 2 (test: `test_exit_code`).

## 12. Tests first

Add failing unit test for new message text.

## 14. Budget

15 non-test lines; stop if touching other modules.
"#
    .to_owned()
}

fn spec_shield_toml() -> &'static str {
    r#"schema_version = 1
harnesses = ["claude", "gemini", "antigravity"]

[verify]
base_branch = "main"
commands = ["true"]
prose_gate = true

[spec]
enabled = true
addendum_content = "- Standing invariant: always verify peer UID."
spec_paths = ["docs/specs/**/*.md"]
always_require_paths = ["src/security/**"]
test_paths = ["tests/**/*.rs"]
check_invariant_tests = true
"#
}

fn init_spec_repo() -> (tempfile::TempDir, PathBuf) {
    let scratch = scratch_tempdir();
    let repo_dir = scratch.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    run_git(&repo_dir, &["init", "-b", "main"]);
    write_file(&repo_dir.join(".agents/shield.toml"), spec_shield_toml());
    write_file(&repo_dir.join("README.md"), "# demo\n");
    write_file(&repo_dir.join("src/ui.rs"), "pub fn msg() {}\n");
    write_file(&repo_dir.join("src/security/auth.rs"), "pub fn auth() {}\n");
    write_file(&repo_dir.join("tests/auth_test.rs"), "// tests\n");
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "init"]);

    (scratch, repo_dir)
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

fn parse_json(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|err| panic!("invalid json {s:?}: {err}"))
}

#[test]
fn test_spec_config_validation() {
    let valid = ShieldConfig::from_toml(spec_shield_toml()).unwrap();
    assert!(valid.spec.enabled);
    assert!(valid.hooks.effective_spec_gate(valid.spec.enabled));

    // Both addendum_source and addendum_content rejected.
    let both = r#"
schema_version = 1
harnesses = ["claude"]

[spec]
enabled = true
addendum_source = ".agents/add.md"
addendum_content = "inline"
"#;
    assert!(ShieldConfig::from_toml(both).is_err());

    // Escaping addendum_source rejected.
    let escape = r#"
schema_version = 1
harnesses = ["claude"]

[spec]
enabled = true
addendum_source = "../outside.md"
"#;
    assert!(ShieldConfig::from_toml(escape).is_err());

    // Empty spec_paths when enabled rejected.
    let empty_paths = r#"
schema_version = 1
harnesses = ["claude"]

[spec]
enabled = true
spec_paths = []
"#;
    assert!(ShieldConfig::from_toml(empty_paths).is_err());
}

#[test]
fn test_spec_init_and_check_rules() {
    let (_scratch, repo_dir) = init_spec_repo();

    // Path outside spec_paths rejected when spec.enabled = true.
    assert!(run_spec_init(&repo_dir, Path::new("docs/plans/wrong.md"), None).is_err());

    // Scaffold full spec, then refuse overwrite.
    let created = run_spec_init(&repo_dir, Path::new("docs/specs/step-1.md"), None).unwrap();
    assert_eq!(created, PathBuf::from("docs/specs/step-1.md"));
    assert!(run_spec_init(&repo_dir, Path::new("docs/specs/step-1.md"), None).is_err());

    // Untouched scaffold (only HTML comments) must FAIL spec-check.
    assert!(run_spec_check(&repo_dir, Path::new("docs/specs/step-1.md"), false).is_err());

    // Small spec scaffold with empty reason rejected.
    assert!(run_spec_init(&repo_dir, Path::new("docs/specs/s.md"), Some("   ")).is_err());

    // Valid full spec passes.
    let parsed_full =
        check_spec_content("docs/specs/a.md", &valid_full_spec(Some("test_uid"))).unwrap();
    assert_eq!(parsed_full.mode, SpecMode::Full);
    assert_eq!(parsed_full.invariant_tests, vec!["test_uid"]);

    // Valid small spec passes.
    let parsed_small = check_spec_content("docs/specs/s.md", &valid_small_spec()).unwrap();
    assert_eq!(parsed_small.mode, SpecMode::Small);

    // CRLF rejected.
    let crlf = valid_small_spec().replace('\n', "\r\n");
    assert!(check_spec_content("docs/specs/crlf.md", &crlf).is_err());

    // Mandatory section cannot be n/a:.
    let bad_na = valid_small_spec().replace("Clarify error text for missing flag.", "n/a: none");
    assert!(check_spec_content("docs/specs/na.md", &bad_na).is_err());

    // Optional section with bare n/a (missing : reason) rejected.
    let bare_na =
        valid_full_spec(None).replace("n/a: greenfield module with no inherited wiring.", "n/a");
    assert!(check_spec_content("docs/specs/bare.md", &bare_na).is_err());

    // Section 5 missing a STRIDE term rejected.
    let missing_stride =
        valid_full_spec(None).replace("- Repudiation: log every refused connect.\n", "");
    assert!(check_spec_content("docs/specs/stride.md", &missing_stride).is_err());

    // Headings inside fenced code blocks do not count as real sections or duplicates.
    let with_fence = valid_small_spec().replace(
        "Clarify error text for missing flag.",
        "Clarify text.\n\n```markdown\n## 0. Fake heading\n## 1. Fake\n```",
    );
    assert!(check_spec_content("docs/specs/fence.md", &with_fence).is_ok());
}

#[test]
fn test_sync_renders_and_cleans_step_spec_template_and_spec_gate_hook() {
    let (_scratch, repo_dir) = init_spec_repo();
    run_sync(&repo_dir, false).unwrap();

    let tmpl = std::fs::read_to_string(repo_dir.join(STEP_SPEC_TEMPLATE_PATH)).unwrap();
    assert!(tmpl.contains("<!-- Generated by ananas-shield sync."));
    assert!(tmpl.contains("## Project addendum"));
    assert!(tmpl.contains("Standing invariant: always verify peer UID."));

    let claude_settings = std::fs::read_to_string(repo_dir.join(".claude/settings.json")).unwrap();
    assert!(claude_settings.contains("ananas-shield hook spec_gate --harness claude"));
    let gemini_settings = std::fs::read_to_string(repo_dir.join(".gemini/settings.json")).unwrap();
    assert!(gemini_settings.contains("ananas-shield hook spec_gate --harness gemini"));
    let agy_hooks = std::fs::read_to_string(repo_dir.join(".agents/hooks.json")).unwrap();
    assert!(agy_hooks.contains("ananas-shield hook spec_gate --harness antigravity"));

    // Disabling [spec] deletes generated template and removes spec_gate hook.
    write_file(
        &repo_dir.join(".agents/shield.toml"),
        "schema_version = 1\nharnesses = [\"claude\"]\n",
    );
    let report = run_sync(&repo_dir, false).unwrap();
    assert!(
        report
            .deleted
            .contains(&PathBuf::from(STEP_SPEC_TEMPLATE_PATH))
    );
    assert!(!repo_dir.join(STEP_SPEC_TEMPLATE_PATH).exists());
    let updated_claude = std::fs::read_to_string(repo_dir.join(".claude/settings.json")).unwrap();
    assert!(!updated_claude.contains("spec_gate"));
}

#[test]
fn test_end_to_end_spec_lifecycle_stamps_gates_and_ci_mode() {
    let (scratch, repo_dir) = init_spec_repo();
    run_git(&repo_dir, &["checkout", "-b", "feat/peer-uid"]);

    // 1. Spec-only commit is ALLOWED by spec_gate and stop_verify without a design-stamp yet!
    let spec_rel = "docs/specs/step-peer-uid.md";
    write_file(
        &repo_dir.join(spec_rel),
        &valid_full_spec(Some("test_rejects_foreign_uid")),
    );
    run_git(&repo_dir, &["add", spec_rel]);
    let spec_only_commit = handle_hook_str(
        HookGuard::SpecGate,
        None,
        &claude_bash("git commit -m 'docs: add peer uid spec'", &repo_dir),
        &repo_dir,
    );
    assert!(
        spec_only_commit.is_empty(),
        "spec-only commit must be allowed before design-stamp, got: {spec_only_commit}"
    );
    run_git(&repo_dir, &["commit", "-m", "docs: add peer uid spec"]);

    // verify on spec-only commit succeeds, excludes spec from prose_files, and stop_verify allows!
    let spec_verify = run_verify(&repo_dir, None, false).unwrap();
    assert!(spec_verify.spec_enabled);
    assert!(!spec_verify.non_spec_changed);
    assert!(
        !spec_verify.prose_changed,
        "spec files must not trigger prose_gate"
    );
    assert_eq!(spec_verify.specs.len(), 1);
    let stop_payload = json!({
        "hook_event_name": "Stop",
        "stop_hook_active": false,
        "cwd": repo_dir
    })
    .to_string();
    assert!(
        handle_hook_str(HookGuard::StopVerify, None, &stop_payload, &repo_dir).is_empty(),
        "stop_verify must not deadlock spec-only turn before design review"
    );

    // 2. Trying to commit production code BEFORE design-stamp is DENIED by spec_gate!
    write_file(
        &repo_dir.join("src/security/auth.rs"),
        "pub fn auth() { /* uid check */ }\n",
    );
    run_git(&repo_dir, &["add", "src/security/auth.rs"]);
    let blocked_build = handle_hook_str(
        HookGuard::SpecGate,
        None,
        &claude_bash("git commit -m 'feat: enforce peer uid'", &repo_dir),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&blocked_build)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // 3. Record design-stamp via verdict-file (requiring matching SPEC_SHA256 and MODEL).
    let expected_sha = spec_verify.specs[0].sha256.clone();
    let bad_vf = scratch.path().join("bad-design.txt");
    write_file(&bad_vf, "VERDICT: pass\nMODEL: opus\n"); // missing SPEC_SHA256
    assert!(
        run_design_stamp(
            &repo_dir,
            Path::new(spec_rel),
            None,
            Some(&bad_vf),
            None,
            "opus-rev"
        )
        .is_err()
    );

    let ok_vf = scratch.path().join("ok-design.txt");
    write_file(
        &ok_vf,
        &format!("VERDICT: pass\nSPEC_SHA256: {expected_sha}\nMODEL: opus\n"),
    );
    let design = run_design_stamp(
        &repo_dir,
        Path::new(spec_rel),
        None,
        Some(&ok_vf),
        None,
        "opus-rev",
    )
    .unwrap();
    assert_eq!(design.verdict, "pass");
    assert_eq!(design.model, "opus");

    // 4. Now build commit is ALLOWED by spec_gate!
    let allowed_build = handle_hook_str(
        HookGuard::SpecGate,
        None,
        &claude_bash("git commit -m 'feat: enforce peer uid'", &repo_dir),
        &repo_dir,
    );
    assert!(
        allowed_build.is_empty(),
        "expected allow, got: {allowed_build}"
    );
    run_git(&repo_dir, &["commit", "-m", "feat: enforce peer uid"]);

    // 5. verify fails because check_invariant_tests = true and `test_rejects_foreign_uid` is not in tests/ yet.
    assert!(run_verify(&repo_dir, None, false).is_err());

    // Add the named invariant test and commit.
    write_file(
        &repo_dir.join("tests/auth_test.rs"),
        "#[test]\nfn test_rejects_foreign_uid() {}\n",
    );
    run_git(&repo_dir, &["add", "tests/auth_test.rs"]);
    run_git(&repo_dir, &["commit", "-m", "test: add foreign uid test"]);

    // 6. verify now passes, and stateless CI `spec-check --changed --verify-tests` passes without agent-state!
    let build_verify = run_verify(&repo_dir, None, false).unwrap();
    assert!(build_verify.non_spec_changed);
    assert_eq!(build_verify.specs.len(), 1);
    let ci_specs = run_spec_check_changed(&repo_dir, Some("main"), true).unwrap();
    assert_eq!(ci_specs.len(), 1);

    // 7. verify_gate blocks push until spec-review-stamp is recorded; prose review-stamp does NOT satisfy it!
    let push_blocked = handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash("git push origin feat/peer-uid", &repo_dir),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&push_blocked)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // Writing a prose review-stamp must NOT satisfy spec-review-stamp (separate StampKind).
    run_review_stamp(&repo_dir, Some("pass"), None, "humanizer").unwrap();
    let still_blocked = handle_hook_str(
        HookGuard::VerifyGate,
        None,
        &claude_bash("git push origin feat/peer-uid", &repo_dir),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&still_blocked)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // Recording spec-review-stamp unblocks verify_gate and stop_verify!
    let spec_rev =
        run_spec_review_stamp(&repo_dir, Some("pass"), None, "opus-reviewer", None).unwrap();
    assert_eq!(spec_rev.verdict, "pass");
    assert!(
        handle_hook_str(
            HookGuard::VerifyGate,
            None,
            &claude_bash("git push origin feat/peer-uid", &repo_dir),
            &repo_dir,
        )
        .is_empty()
    );
    assert!(handle_hook_str(HookGuard::StopVerify, None, &stop_payload, &repo_dir).is_empty());

    // 8. Editing the spec after design-stamp invalidates the stamp!
    write_file(
        &repo_dir.join(spec_rel),
        &format!(
            "{}\n<!-- edited -->\n",
            valid_full_spec(Some("test_rejects_foreign_uid"))
        ),
    );
    run_git(&repo_dir, &["add", spec_rel]);
    run_git(&repo_dir, &["commit", "-m", "docs: tweak spec after stamp"]);
    assert!(
        run_verify(&repo_dir, None, false).is_err(),
        "mutating spec must invalidate design-stamp"
    );
}

#[test]
fn test_always_require_paths_forbids_small_mode_and_malformed_config_fails_closed() {
    let (_scratch, repo_dir) = init_spec_repo();
    run_git(&repo_dir, &["checkout", "-b", "feat/small-bypass"]);

    // Touch always_require_paths (`src/security/auth.rs`) with a mode: small spec -> DENIED!
    let spec_rel = "docs/specs/small-bypass.md";
    write_file(&repo_dir.join(spec_rel), &valid_small_spec());
    run_design_stamp(
        &repo_dir,
        Path::new(spec_rel),
        Some("pass"),
        None,
        Some("opus"),
        "rev",
    )
    .unwrap();
    write_file(
        &repo_dir.join("src/security/auth.rs"),
        "pub fn auth() { /* changed */ }\n",
    );
    run_git(&repo_dir, &["add", spec_rel, "src/security/auth.rs"]);

    // spec_gate denies commit.
    let commit_denied = handle_hook_str(
        HookGuard::SpecGate,
        None,
        &claude_bash("git commit -m 'fix: bypass'", &repo_dir),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&commit_denied)["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // Even if committed directly, both `verify` and stateless CI `spec-check --changed` reject it.
    run_git(&repo_dir, &["commit", "-m", "fix: bypass"]);
    assert!(run_verify(&repo_dir, None, false).is_err());
    assert!(run_spec_check_changed(&repo_dir, Some("main"), false).is_err());

    // Malformed shield.toml fails CLOSED in stop_verify and verify_gate (never fail-open).
    write_file(&repo_dir.join(".agents/shield.toml"), "not = [valid\n");
    let stop_payload = json!({
        "hook_event_name": "Stop",
        "stop_hook_active": false,
        "cwd": repo_dir
    })
    .to_string();
    let stop_out = handle_hook_str(HookGuard::StopVerify, None, &stop_payload, &repo_dir);
    assert_eq!(parse_json(&stop_out)["decision"], "block");

    // Verify DesignStamp retention cap works with StateStore::for_repo.
    let repo = GitRepo::discover(&repo_dir).unwrap();
    let store = StateStore::for_repo(&repo);
    let sample_sha = "a".repeat(64);
    let sample = DesignStamp {
        schema_version: 1,
        spec_path: spec_rel.to_owned(),
        spec_sha256: sample_sha.clone(),
        verdict: "pass".to_owned(),
        model: "opus".to_owned(),
        reviewer: "rev".to_owned(),
        recorded_at: "2026-12-19T00:00:00Z".to_owned(),
    };
    store
        .write_json(StampKind::Design, &sample_sha, &sample)
        .unwrap();
    assert_eq!(
        store
            .read_json::<DesignStamp>(StampKind::Design, &sample_sha)
            .unwrap(),
        Some(sample)
    );
}

#[test]
fn test_spec_gate_closes_index_deletion_symlink_pathspec_and_chain_bypasses() {
    let (_scratch, repo_dir) = init_spec_repo();
    run_git(&repo_dir, &["checkout", "-b", "feat/hardening"]);

    let stamped_full = valid_full_spec(None);

    // 1. Index vs working-tree TOCTOU: stage unstamped/small spec, overwrite working tree
    //    with stamped full spec without re-staging -> spec_gate MUST DENY.
    let spec_rel = "docs/specs/toctou.md";
    write_file(&repo_dir.join(spec_rel), &valid_small_spec());
    write_file(
        &repo_dir.join("src/security/auth.rs"),
        "pub fn auth() { /* toctou */ }\n",
    );
    run_git(&repo_dir, &["add", spec_rel, "src/security/auth.rs"]);
    write_file(&repo_dir.join(spec_rel), &stamped_full);
    run_design_stamp(
        &repo_dir,
        Path::new(spec_rel),
        Some("pass"),
        None,
        Some("opus"),
        "rev",
    )
    .unwrap();
    let toctou_out = handle_hook_str(
        HookGuard::SpecGate,
        None,
        &claude_bash("git commit -m 'feat: toctou'", &repo_dir),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&toctou_out)["hookSpecificOutput"]["permissionDecision"],
        "deny",
        "index vs worktree mismatch must be denied"
    );

    // Commit the valid stamped spec cleanly for subsequent checks.
    run_git(&repo_dir, &["reset", "HEAD", "src/security/auth.rs"]);
    run_git(&repo_dir, &["checkout", "--", "src/security/auth.rs"]);
    run_git(&repo_dir, &["add", spec_rel]);
    run_git(&repo_dir, &["commit", "-m", "docs: add valid spec"]);

    // 2. Staged deletion (`git rm --cached`): spec remains on disk, removed from index,
    //    while touching always_require_paths -> spec_gate MUST DENY.
    run_git(&repo_dir, &["rm", "--cached", spec_rel]);
    write_file(
        &repo_dir.join("src/security/auth.rs"),
        "pub fn auth() { /* after rm */ }\n",
    );
    run_git(&repo_dir, &["add", "src/security/auth.rs"]);
    let rm_out = handle_hook_str(
        HookGuard::SpecGate,
        None,
        &claude_bash("git commit -m 'feat: delete spec'", &repo_dir),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&rm_out)["hookSpecificOutput"]["permissionDecision"],
        "deny",
        "staged deletion of spec must not satisfy always_require_paths"
    );

    // Restore clean branch off main without any spec.
    run_git(&repo_dir, &["reset", "--hard", "main"]);
    run_git(&repo_dir, &["checkout", "-b", "feat/pathspec-and-chain"]);

    // 3. `git commit -m "fix" src/security/auth.rs` (pathspec without staging) -> DENY.
    write_file(
        &repo_dir.join("src/security/auth.rs"),
        "pub fn auth() { /* pathspec */ }\n",
    );
    let pathspec_out = handle_hook_str(
        HookGuard::SpecGate,
        None,
        &claude_bash(
            "git commit -m 'fix: pathspec' src/security/auth.rs",
            &repo_dir,
        ),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&pathspec_out)["hookSpecificOutput"]["permissionDecision"],
        "deny",
        "pathspec commit must not bypass spec_gate"
    );

    // 4. `git commit -i -m "fix" src/security/auth.rs` -> DENY.
    let include_out = handle_hook_str(
        HookGuard::SpecGate,
        None,
        &claude_bash(
            "git commit -i -m 'fix: include' src/security/auth.rs",
            &repo_dir,
        ),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&include_out)["hookSpecificOutput"]["permissionDecision"],
        "deny",
        "git commit -i must not bypass spec_gate"
    );

    // 5. Chained `git add ... && git commit ...` -> DENY.
    let chain_out = handle_hook_str(
        HookGuard::SpecGate,
        None,
        &claude_bash(
            "git add src/security/auth.rs && git commit -m 'fix: chained'",
            &repo_dir,
        ),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&chain_out)["hookSpecificOutput"]["permissionDecision"],
        "deny",
        "chained git add && git commit must be denied"
    );

    // 6. Rename bypass (`git mv src/security/auth.rs src/moved.rs`) -> DENY in spec_gate and CI.
    run_git(&repo_dir, &["checkout", "--", "src/security/auth.rs"]);
    run_git(&repo_dir, &["mv", "src/security/auth.rs", "src/moved.rs"]);
    let mv_out = handle_hook_str(
        HookGuard::SpecGate,
        None,
        &claude_bash("git commit -m 'refactor: move auth'", &repo_dir),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&mv_out)["hookSpecificOutput"]["permissionDecision"],
        "deny",
        "renaming file out of always_require_paths must be caught"
    );
    run_git(&repo_dir, &["commit", "-m", "refactor: move auth"]);
    assert!(
        run_spec_check_changed(&repo_dir, Some("main"), false).is_err(),
        "stateless CI spec-check --changed must catch renames out of always_require_paths"
    );

    // 7. Intra-repo symlink bypass -> rejected by run_spec_check, spec_gate, and spec-check --changed.
    #[cfg(unix)]
    {
        run_git(&repo_dir, &["checkout", "-b", "feat/symlink", "main"]);
        let target_rel = "docs/specs/real.md";
        write_file(&repo_dir.join(target_rel), &stamped_full);
        run_git(&repo_dir, &["add", target_rel]);
        run_git(
            &repo_dir,
            &["commit", "-m", "docs: add real spec on main-like base"],
        );
        run_git(&repo_dir, &["branch", "base-with-real"]);

        let link_rel = "docs/specs/link.md";
        std::os::unix::fs::symlink("real.md", repo_dir.join(link_rel)).unwrap();
        assert!(
            run_spec_check(&repo_dir, Path::new(link_rel), false).is_err(),
            "run_spec_check must reject intra-repo symlinks"
        );
        write_file(
            &repo_dir.join("src/security/auth.rs"),
            "pub fn auth() { /* symlink */ }\n",
        );
        run_git(&repo_dir, &["add", link_rel, "src/security/auth.rs"]);
        let sym_out = handle_hook_str(
            HookGuard::SpecGate,
            None,
            &claude_bash("git commit -m 'feat: symlink spec'", &repo_dir),
            &repo_dir,
        );
        assert_eq!(
            parse_json(&sym_out)["hookSpecificOutput"]["permissionDecision"],
            "deny",
            "spec_gate must reject staged symlink specs"
        );
        run_git(&repo_dir, &["commit", "-m", "feat: symlink spec"]);
        assert!(
            run_spec_check_changed(&repo_dir, Some("base-with-real"), false).is_err(),
            "spec-check --changed must reject committed 120000 symlink specs"
        );
    }

    // 8. Working-tree-dirty spec NOT in pathspecs must not satisfy `git commit <pathspec>`.
    run_git(&repo_dir, &["checkout", "main"]);
    let existing_spec = "docs/specs/existing.md";
    write_file(&repo_dir.join(existing_spec), &stamped_full);
    run_git(&repo_dir, &["add", existing_spec]);
    run_git(&repo_dir, &["commit", "-m", "docs: baseline spec on main"]);
    run_git(&repo_dir, &["checkout", "-b", "feat/wt-pathspec-child"]);
    // Touch existing spec only in working tree (and stamp it), edit auth.rs, and commit only auth.rs.
    let updated_spec = format!("{stamped_full}\n<!-- touched -->\n");
    write_file(&repo_dir.join(existing_spec), &updated_spec);
    run_design_stamp(
        &repo_dir,
        Path::new(existing_spec),
        Some("pass"),
        None,
        Some("opus"),
        "rev",
    )
    .unwrap();
    write_file(
        &repo_dir.join("src/security/auth.rs"),
        "pub fn auth() { /* wt bypass */ }\n",
    );
    let wt_only_out = handle_hook_str(
        HookGuard::SpecGate,
        None,
        &claude_bash(
            "git commit -m 'fix: only auth' src/security/auth.rs",
            &repo_dir,
        ),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&wt_only_out)["hookSpecificOutput"]["permissionDecision"],
        "deny",
        "dirty worktree spec outside pathspecs must not satisfy always_require_paths"
    );

    // 9. Subdirectory `.` pathspec (`cd src/security && git commit -m '...' .`) must NOT
    //    treat `.` as covering a staged spec outside `src/security/`.
    run_git(
        &repo_dir,
        &["checkout", "-f", "-b", "feat/subdir-dot", "main"],
    );
    let staged_spec = "docs/specs/subdir-dot.md";
    write_file(&repo_dir.join(staged_spec), &stamped_full);
    run_design_stamp(
        &repo_dir,
        Path::new(staged_spec),
        Some("pass"),
        None,
        Some("opus"),
        "rev",
    )
    .unwrap();
    run_git(&repo_dir, &["add", staged_spec]);
    write_file(
        &repo_dir.join("src/security/auth.rs"),
        "pub fn auth() { /* subdir dot */ }\n",
    );
    let subdir_dot_out = handle_hook_str(
        HookGuard::SpecGate,
        None,
        &claude_bash(
            "cd src/security && git commit -m 'fix: subdir dot' .",
            &repo_dir,
        ),
        &repo_dir,
    );
    assert_eq!(
        parse_json(&subdir_dot_out)["hookSpecificOutput"]["permissionDecision"],
        "deny",
        "subdirectory `.` pathspec must not cover staged spec outside that subdirectory"
    );
}

#[test]
fn test_shallow_no_merge_base_head_tests_and_markdown_edge_cases() {
    let (_scratch, repo_dir) = init_spec_repo();

    // 1. Oversized spec (> 1 MiB) is rejected by check_spec_content directly.
    let huge = format!("{}\n{}", valid_small_spec(), "x".repeat(1024 * 1024 + 16));
    assert!(check_spec_content("docs/specs/huge.md", &huge).is_err());

    // 2. Markdown parser edge cases:
    //    - Inline triple-backtick span at start of line must not open an unclosed fence.
    //    - Inline `<!--` in ## 6. must not truncate subsequent `test:` markers.
    //    - Fenced code block containing `<!--` must not truncate content.
    let md_edge = r#"---
mode: small
small_reason: "markdown edge case regression"
---

## 0. Purpose
```foo``` is an inline triple-backtick span, not a code fence.

## 1. Goal & check
Keep parsing sections cleanly.

## 2. Scope & decision makers
Only src/spec.rs.

## 6. Invariants & negative tests
- Reject raw `<!--` HTML comments outside code spans; test: `test_strips_comments`
- Preserve fenced markers:
```markdown
<!-- example marker -->
```
- Second invariant; test: `test_after_fence_and_inline_comment`

## 12. Tests first
Add unit tests.

## 14. Budget
Small patch.
"#;
    let parsed_md = check_spec_content("docs/specs/md-edge.md", md_edge).unwrap();
    assert_eq!(
        parsed_md.invariant_tests,
        vec![
            "test_after_fence_and_inline_comment".to_owned(),
            "test_strips_comments".to_owned(),
        ]
    );

    // 3. Uncommitted working-tree test file must NOT satisfy HEAD-based `spec-check --changed --verify-tests`.
    run_git(&repo_dir, &["checkout", "-b", "feat/head-tests"]);
    let spec_rel = "docs/specs/head-tests.md";
    write_file(
        &repo_dir.join(spec_rel),
        &valid_full_spec(Some("test_committed_only")),
    );
    run_git(&repo_dir, &["add", spec_rel]);
    run_git(&repo_dir, &["commit", "-m", "docs: add head test spec"]);
    // Track a test file with empty content in HEAD, then add the test only in working tree.
    write_file(&repo_dir.join("tests/head_only.rs"), "// empty in HEAD\n");
    run_git(&repo_dir, &["add", "tests/head_only.rs"]);
    run_git(&repo_dir, &["commit", "-m", "test: add empty test file"]);
    write_file(
        &repo_dir.join("tests/head_only.rs"),
        "#[test]\nfn test_committed_only() {}\n",
    );
    assert!(
        run_spec_check_changed(&repo_dir, Some("main"), true).is_err(),
        "uncommitted working-tree edits must not satisfy HEAD-based --verify-tests"
    );
    run_git(&repo_dir, &["add", "tests/head_only.rs"]);
    run_git(&repo_dir, &["commit", "-m", "test: commit invariant test"]);
    assert!(run_spec_check_changed(&repo_dir, Some("main"), true).is_ok());

    // 4. Disconnected history (no merge-base between --base and HEAD) must fail closed,
    //    never falling back to EMPTY_TREE.
    run_git(&repo_dir, &["checkout", "--orphan", "orphan-shallow"]);
    run_git(&repo_dir, &["rm", "-rf", "."]);
    write_file(
        &repo_dir.join(".agents/shield.toml"),
        "schema_version = 1\nharnesses = [\"claude\"]\n[instructions]\ncontent = \"hi\"\n[spec]\nenabled = true\nalways_require_paths = [\"src/security/**\"]\n",
    );
    write_file(
        &repo_dir.join("src/security/auth.rs"),
        "pub fn auth() { /* orphan */ }\n",
    );
    run_git(
        &repo_dir,
        &["add", ".agents/shield.toml", "src/security/auth.rs"],
    );
    run_git(&repo_dir, &["commit", "-m", "chore: orphan commit"]);
    let err = run_spec_check_changed(&repo_dir, Some("main"), false).unwrap_err();
    assert!(
        err.to_string().contains("no merge-base"),
        "expected no merge-base error, got: {err}"
    );
}
