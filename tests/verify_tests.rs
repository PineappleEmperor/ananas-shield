#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::process::Command as ProcessCommand;

use ananas_shield::git::GitRepo;
use ananas_shield::verify::{ReviewStamp, VerifyStamp, run_review_stamp, run_verify};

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

fn init_repo_with_shield(shield_toml: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let scratch = scratch_tempdir();
    let repo_dir = scratch.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    run_git(&repo_dir, &["init", "-b", "main"]);
    write_file(&repo_dir.join(".agents/shield.toml"), shield_toml);
    write_file(&repo_dir.join("README.md"), "# initial\n");
    write_file(&repo_dir.join("src/app.txt"), "v1\n");
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "init"]);

    (scratch, repo_dir)
}

#[test]
fn test_verify_refuses_dirty_tracked_tree_unless_allow_dirty() {
    let shield_toml = r#"
schema_version = 1
harnesses = ["claude"]

[verify]
commands = ["touch sentinel.txt"]
"#;
    let (_scratch, repo_dir) = init_repo_with_shield(shield_toml);
    let repo = GitRepo::discover(&repo_dir).unwrap();
    let head_tree = repo.head_tree().unwrap().unwrap();
    let stamp_path = repo
        .common_dir
        .join("agent-state/verify")
        .join(format!("{head_tree}.json"));

    write_file(&repo_dir.join("src/app.txt"), "dirty\n");

    let err = run_verify(&repo_dir, None, false).unwrap_err();
    assert!(
        err.to_string().contains("command failed"),
        "unexpected error: {err}"
    );
    assert!(!repo_dir.join("sentinel.txt").exists());
    assert!(!stamp_path.exists());

    let stamp = run_verify(&repo_dir, None, true).unwrap();
    assert_eq!(stamp.tree_sha, head_tree);
    assert!(repo_dir.join("sentinel.txt").exists());
    assert!(stamp_path.is_file());
}

#[test]
fn test_verify_runs_commands_and_writes_tree_sha_stamp() {
    let shield_toml = r#"
schema_version = 1
harnesses = ["claude"]

[verify]
base_branch = "main"
commands = ["true", "test -f README.md"]
"#;
    let (_scratch, repo_dir) = init_repo_with_shield(shield_toml);

    run_git(&repo_dir, &["checkout", "-b", "feat"]);
    write_file(&repo_dir.join("README.md"), "# updated\n");
    write_file(&repo_dir.join("src/app.txt"), "v2\n");
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "update readme and app"]);

    let repo = GitRepo::discover(&repo_dir).unwrap();
    let head_tree = repo.head_tree().unwrap().unwrap();
    let head_sha = repo.head_sha().unwrap();
    let stamp_path = repo
        .common_dir
        .join("agent-state/verify")
        .join(format!("{head_tree}.json"));

    let stamp = run_verify(&repo_dir, None, false).unwrap();
    assert_eq!(stamp.schema_version, 1);
    assert_eq!(stamp.tree_sha, head_tree);
    assert_eq!(stamp.head_sha, head_sha);
    assert!(stamp.verified_at.parse::<jiff::Timestamp>().is_ok());
    assert!(stamp.prose_gate_enabled);
    assert!(stamp.prose_changed);
    assert_eq!(stamp.prose_files, vec!["README.md"]);
    assert_eq!(stamp.commands, vec!["true", "test -f README.md"]);

    assert!(stamp_path.is_file());
    let raw = std::fs::read_to_string(&stamp_path).unwrap();
    let disk_stamp: VerifyStamp = serde_json::from_str(&raw).unwrap();
    assert_eq!(disk_stamp, stamp);
}

#[test]
fn test_verify_aborts_without_stamp_on_command_failure() {
    let shield_toml = r#"
schema_version = 1
harnesses = ["claude"]

[verify]
commands = ["false", "touch should-not-run.txt"]
"#;
    let (_scratch, repo_dir) = init_repo_with_shield(shield_toml);
    let repo = GitRepo::discover(&repo_dir).unwrap();
    let head_tree = repo.head_tree().unwrap().unwrap();
    let stamp_path = repo
        .common_dir
        .join("agent-state/verify")
        .join(format!("{head_tree}.json"));

    let err = run_verify(&repo_dir, None, false).unwrap_err();
    assert!(
        err.to_string().contains("command failed"),
        "unexpected error: {err}"
    );
    assert!(!repo_dir.join("should-not-run.txt").exists());
    assert!(!stamp_path.exists());
}

#[test]
fn test_verify_prose_gate_opt_out() {
    let shield_toml = r#"
schema_version = 1
harnesses = ["claude"]

[verify]
prose_gate = false
commands = ["true"]
"#;
    let (_scratch, repo_dir) = init_repo_with_shield(shield_toml);
    run_git(&repo_dir, &["checkout", "-b", "feat"]);
    write_file(&repo_dir.join("README.md"), "# updated\n");
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "edit readme"]);

    let stamp = run_verify(&repo_dir, None, false).unwrap();
    assert!(!stamp.prose_gate_enabled);
    assert!(stamp.prose_changed);
    assert_eq!(stamp.prose_files, vec!["README.md"]);
}

#[test]
fn test_verify_prose_paths_literal_separator() {
    let shield_toml = r#"
schema_version = 1
harnesses = ["claude"]

[verify]
prose_paths = ["*.md"]
commands = ["true"]
"#;
    let (_scratch, repo_dir) = init_repo_with_shield(shield_toml);
    run_git(&repo_dir, &["checkout", "-b", "feat"]);
    write_file(&repo_dir.join("docs/guide.md"), "# nested\n");
    run_git(&repo_dir, &["add", "docs/guide.md"]);
    run_git(&repo_dir, &["commit", "-m", "add nested doc"]);

    let nested_only = run_verify(&repo_dir, None, false).unwrap();
    assert!(!nested_only.prose_changed);
    assert!(nested_only.prose_files.is_empty());

    write_file(&repo_dir.join("NOTES.md"), "# root\n");
    write_file(&repo_dir.join("CHANGELOG.md"), "# log\n");
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "add root docs"]);

    let with_root = run_verify(&repo_dir, None, false).unwrap();
    assert!(with_root.prose_changed);
    assert_eq!(with_root.prose_files, vec!["CHANGELOG.md", "NOTES.md"]);
}

#[test]
fn test_verify_refuses_unborn_head() {
    let scratch = scratch_tempdir();
    let repo_dir = scratch.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"]);
    write_file(
        &repo_dir.join(".agents/shield.toml"),
        "schema_version = 1\nharnesses = [\"claude\"]\n",
    );

    let err = run_verify(&repo_dir, None, false).unwrap_err();
    assert!(
        err.to_string().contains("no commits"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_review_stamp_direct_and_verdict_file() {
    let shield_toml = r#"
schema_version = 1
harnesses = ["claude"]
"#;
    let (scratch, repo_dir) = init_repo_with_shield(shield_toml);
    let repo = GitRepo::discover(&repo_dir).unwrap();
    let head_tree = repo.head_tree().unwrap().unwrap();
    let review_path = repo
        .common_dir
        .join("agent-state/review")
        .join(format!("{head_tree}.json"));

    let pass = run_review_stamp(&repo_dir, Some("pass"), None, "humanizer").unwrap();
    assert_eq!(pass.schema_version, 1);
    assert_eq!(pass.tree_sha, head_tree);
    assert_eq!(pass.verdict, "pass");
    assert_eq!(pass.reviewer, "humanizer");
    assert!(pass.recorded_at.parse::<jiff::Timestamp>().is_ok());
    let disk: ReviewStamp =
        serde_json::from_str(&std::fs::read_to_string(&review_path).unwrap()).unwrap();
    assert_eq!(disk, pass);

    let fail = run_review_stamp(&repo_dir, Some("fail"), None, "reviewer-a").unwrap();
    assert_eq!(fail.verdict, "fail");
    assert_eq!(fail.reviewer, "reviewer-a");

    let upper = run_review_stamp(&repo_dir, Some("PASS"), None, "humanizer").unwrap();
    assert_eq!(upper.verdict, "pass");

    assert!(run_review_stamp(&repo_dir, None, None, "humanizer").is_err());

    assert!(run_review_stamp(&repo_dir, Some("maybe"), None, "humanizer").is_err());
    assert!(run_review_stamp(&repo_dir, Some("pass"), None, "   ").is_err());

    let verdict_ok = scratch.path().join("verdict-ok.txt");
    write_file(
        &verdict_ok,
        &format!(
            "Looks good.\nVERDICT: pass\nTREE_SHA: {}\n",
            head_tree.to_ascii_uppercase()
        ),
    );
    let from_file = run_review_stamp(&repo_dir, None, Some(&verdict_ok), "humanizer").unwrap();
    assert_eq!(from_file.verdict, "pass");
    assert_eq!(from_file.tree_sha, head_tree);

    let both_err =
        run_review_stamp(&repo_dir, Some("pass"), Some(&verdict_ok), "humanizer").unwrap_err();
    assert!(
        both_err.to_string().contains("invalid argument"),
        "unexpected error: {both_err}"
    );

    let verdict_mismatch = scratch.path().join("verdict-mismatch.txt");
    write_file(
        &verdict_mismatch,
        "VERDICT: pass\nTREE_SHA: 0000000000000000000000000000000000000000\n",
    );
    let mismatch_err =
        run_review_stamp(&repo_dir, None, Some(&verdict_mismatch), "humanizer").unwrap_err();
    assert!(
        mismatch_err.to_string().contains("mismatch"),
        "unexpected error: {mismatch_err}"
    );

    let verdict_missing = scratch.path().join("verdict-missing.txt");
    write_file(&verdict_missing, "No verdict header here.\n");
    assert!(run_review_stamp(&repo_dir, None, Some(&verdict_missing), "humanizer").is_err());
}

#[test]
fn test_review_stamp_rejects_multiline_and_duplicate_verdict_fields() {
    let shield_toml = r#"
schema_version = 1
harnesses = ["claude"]
"#;
    let (scratch, repo_dir) = init_repo_with_shield(shield_toml);
    let repo = GitRepo::discover(&repo_dir).unwrap();
    let head_tree = repo.head_tree().unwrap().unwrap();
    let other_sha = "0000000000000000000000000000000000000000";

    let invalid_cases = [
        ("newline-after-colon", "VERDICT:\npass\n".to_owned()),
        (
            "conflicting-verdicts",
            "VERDICT: pass\nVERDICT: fail\n".to_owned(),
        ),
        (
            "duplicate-verdicts",
            "VERDICT: pass\nVERDICT: pass\n".to_owned(),
        ),
        (
            "duplicate-tree-sha",
            format!("VERDICT: pass\nTREE_SHA: {head_tree}\nTREE_SHA: {head_tree}\n"),
        ),
        (
            "conflicting-tree-sha-valid-first",
            format!("VERDICT: pass\nTREE_SHA: {head_tree}\nTREE_SHA: {other_sha}\n"),
        ),
        (
            "conflicting-tree-sha-invalid-first",
            format!("VERDICT: pass\nTREE_SHA: {other_sha}\nTREE_SHA: {head_tree}\n"),
        ),
    ];

    for (name, body) in invalid_cases {
        let path = scratch.path().join(format!("verdict-{name}.txt"));
        write_file(&path, &body);
        let err = run_review_stamp(&repo_dir, None, Some(&path), "humanizer").unwrap_err();
        assert!(
            err.to_string().contains("invalid argument"),
            "case {name}: expected InvalidArg error, got: {err}"
        );
    }

    let crlf_path = scratch.path().join("verdict-crlf.txt");
    write_file(
        &crlf_path,
        &format!("VERDICT: pass\r\nTREE_SHA: {head_tree}\r\n"),
    );
    let crlf_stamp = run_review_stamp(&repo_dir, None, Some(&crlf_path), "humanizer").unwrap();
    assert_eq!(crlf_stamp.verdict, "pass");
    assert_eq!(crlf_stamp.tree_sha, head_tree);
}

#[test]
fn test_verify_and_review_stamp_fallback_on_unwritable_git_state() {
    let shield_toml = r#"
schema_version = 1
harnesses = ["claude"]

[verify]
commands = ["true"]
"#;
    let (_scratch, repo_dir) = init_repo_with_shield(shield_toml);
    let repo = GitRepo::discover(&repo_dir).unwrap();
    let head_tree = repo.head_tree().unwrap().unwrap();

    // Regular file collision at <common_dir>/agent-state triggers fallback even under root.
    write_file(&repo.common_dir.join("agent-state"), "collision\n");

    let verify_stamp = run_verify(&repo_dir, None, false).unwrap();
    let fallback_verify = repo
        .toplevel
        .join(".tmp/agent-state/verify")
        .join(format!("{head_tree}.json"));
    assert!(fallback_verify.is_file());
    let disk_verify: VerifyStamp =
        serde_json::from_str(&std::fs::read_to_string(&fallback_verify).unwrap()).unwrap();
    assert_eq!(disk_verify, verify_stamp);

    let review_stamp = run_review_stamp(&repo_dir, Some("pass"), None, "humanizer").unwrap();
    let fallback_review = repo
        .toplevel
        .join(".tmp/agent-state/review")
        .join(format!("{head_tree}.json"));
    assert!(fallback_review.is_file());
    let disk_review: ReviewStamp =
        serde_json::from_str(&std::fs::read_to_string(&fallback_review).unwrap()).unwrap();
    assert_eq!(disk_review, review_stamp);
}

#[test]
fn test_verify_post_command_dirty_malformed_verdict_and_cli_binary() {
    let shield_toml = r#"
schema_version = 1
harnesses = ["claude"]

[verify]
commands = ["echo dirtied >> src/app.txt"]
"#;
    let (scratch, repo_dir) = init_repo_with_shield(shield_toml);

    // Verify command that dirties a tracked file must fail when !allow_dirty.
    let err = run_verify(&repo_dir, None, false).unwrap_err();
    assert!(
        err.to_string().contains("dirty"),
        "expected post-command dirty error, got: {err}"
    );
    run_git(&repo_dir, &["checkout", "--", "src/app.txt"]);

    // Malformed TREE_SHA (truncated) and malformed VERDICT lines must be rejected.
    let bad_tree = scratch.path().join("bad-tree.txt");
    write_file(&bad_tree, "VERDICT: pass\nTREE_SHA: deadbeef\n");
    assert!(run_review_stamp(&repo_dir, None, Some(&bad_tree), "humanizer").is_err());

    let bad_verdict = scratch.path().join("bad-verdict.txt");
    write_file(&bad_verdict, "VERDICT: maybe\n");
    assert!(run_review_stamp(&repo_dir, None, Some(&bad_verdict), "humanizer").is_err());

    // End-to-end binary CLI checks: --version succeeds, review-stamp without verdict fails.
    let bin = env!("CARGO_BIN_EXE_ananas-shield");
    let ver_out = ProcessCommand::new(bin).arg("--version").output().unwrap();
    assert!(ver_out.status.success());
    let ver_str = String::from_utf8(ver_out.stdout).unwrap();
    assert!(ver_str.contains("ananas-shield"));

    let missing_verdict = ProcessCommand::new(bin)
        .args(["review-stamp", "--root"])
        .arg(&repo_dir)
        .output()
        .unwrap();
    assert!(!missing_verdict.status.success());
}
