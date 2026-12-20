#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::process::Command as ProcessCommand;
use std::time::{Duration, SystemTime};

use ananas_shield::cli::{Cli, Command, HarnessArg, HookGuard};
use ananas_shield::config::{GovernanceConfig, Harness, ShieldConfig};
use ananas_shield::git::{GitRepo, StampKind, StateStore};
use clap::Parser;
use serde::{Deserialize, Serialize};

#[test]
fn test_shield_config_defaults() {
    let raw = r#"
schema_version = 1
harnesses = ["claude"]
"#;
    let cfg = ShieldConfig::from_toml(raw).unwrap();
    assert_eq!(cfg.schema_version, 1);
    assert_eq!(cfg.harnesses, vec![Harness::Claude]);
    assert!(cfg.instructions.is_none());
    assert!(cfg.hooks.no_stash);
    assert!(cfg.hooks.no_noverify);
    assert!(cfg.hooks.verify_gate);
    assert!(cfg.hooks.stop_verify);
    assert_eq!(cfg.hooks.governed_write, None);
    assert_eq!(cfg.hooks.governed_err, None);
    assert!(!cfg.hooks.effective_governed_write(false));
    assert!(cfg.hooks.effective_governed_write(true));
    assert!(!cfg.hooks.effective_governed_err(false));
    assert!(cfg.hooks.effective_governed_err(true));
    assert_eq!(cfg.hooks.session_start_compact, None);
    assert_eq!(cfg.verify.base_branch, "main");
    assert!(cfg.verify.commands.is_empty());
    assert!(cfg.verify.prose_gate);
    assert_eq!(cfg.verify.prose_paths, vec!["*.md", "**/*.md", "docs/**"]);
    assert_eq!(cfg.governance.enabled, None);
    assert_eq!(cfg.governance.config, ".agents/governance.toml");
    assert_eq!(cfg.governance.emit_mcp_config, None);
    assert!(!cfg.governance.effective_emit_mcp_config(false));
    assert!(cfg.governance.effective_emit_mcp_config(true));
    assert!(cfg.worktree.include.is_empty());
    assert!(cfg.rules.is_empty());

    let dir = scratch_tempdir();
    assert!(!cfg.governance.effective_enabled(dir.path()));
    let gov_path = dir.path().join(".agents/governance.toml");
    std::fs::create_dir_all(gov_path.parent().unwrap()).unwrap();
    std::fs::write(&gov_path, "schema_version = 1\n").unwrap();
    assert!(cfg.governance.effective_enabled(dir.path()));

    let dedup = ShieldConfig::from_toml(
        r#"
schema_version = 1
harnesses = ["claude", "gemini", "claude", "antigravity"]
"#,
    )
    .unwrap();
    assert_eq!(
        dedup.harnesses,
        vec![Harness::Claude, Harness::Gemini, Harness::Antigravity]
    );
}

#[test]
fn test_shield_config_load_from_repo_root() {
    let dir = scratch_tempdir();
    let cfg_path = dir.path().join(".agents/shield.toml");
    std::fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    std::fs::write(
        &cfg_path,
        "schema_version = 1\nharnesses = [\"antigravity\"]\n",
    )
    .unwrap();
    let cfg = ShieldConfig::load(dir.path()).unwrap();
    assert_eq!(cfg.harnesses, vec![Harness::Antigravity]);
}

#[test]
fn test_shield_config_rejects_unknown_field() {
    let top_level = r#"
schema_version = 1
harnesses = ["claude"]
bogus_key = true
"#;
    let err = ShieldConfig::from_toml(top_level).unwrap_err();
    assert!(
        err.to_string().contains("unknown field"),
        "unexpected error: {err}"
    );

    let nested = r#"
schema_version = 1
harnesses = ["claude"]

[hooks]
unexpected_hook = true
"#;
    let err = ShieldConfig::from_toml(nested).unwrap_err();
    assert!(
        err.to_string().contains("unknown field"),
        "unexpected error: {err}"
    );

    let bad_version = r#"
schema_version = 2
harnesses = ["claude"]
"#;
    assert!(ShieldConfig::from_toml(bad_version).is_err());

    let empty_harnesses = r#"
schema_version = 1
harnesses = []
"#;
    assert!(ShieldConfig::from_toml(empty_harnesses).is_err());
}

#[test]
fn test_shield_config_instructions_validation() {
    let both = r#"
schema_version = 1
harnesses = ["claude"]

[instructions]
source = ".agents/AGENTS.base.md"
content = "inline"
"#;
    assert!(ShieldConfig::from_toml(both).is_err());

    let neither = r#"
schema_version = 1
harnesses = ["claude"]

[instructions]
claude_extra = "extra"
"#;
    assert!(ShieldConfig::from_toml(neither).is_err());

    let blank_source = r#"
schema_version = 1
harnesses = ["claude"]

[instructions]
source = "   "
"#;
    assert!(ShieldConfig::from_toml(blank_source).is_err());
}

#[test]
fn test_shield_config_rule_validation() {
    for bad_id in ["../evil", "has space", "UpperCase", "-leading", ""] {
        let raw = format!(
            r#"
schema_version = 1
harnesses = ["claude"]

[[rules]]
id = "{bad_id}"
trigger = "always_on"
content = "rule body"
"#
        );
        assert!(
            ShieldConfig::from_toml(&raw).is_err(),
            "expected bad rule id {bad_id:?} to fail"
        );
    }

    let valid_ids = r#"
schema_version = 1
harnesses = ["claude"]

[[rules]]
id = "docs_1-main"
trigger = "always_on"
content = "body"

[[rules]]
id = "0manual"
trigger = "manual"
source = ".agents/rule-sources/manual.md"
"#;
    assert!(ShieldConfig::from_toml(valid_ids).is_ok());

    let duplicate_id = r#"
schema_version = 1
harnesses = ["claude"]

[[rules]]
id = "docs"
trigger = "always_on"
content = "one"

[[rules]]
id = "docs"
trigger = "manual"
content = "two"
"#;
    assert!(ShieldConfig::from_toml(duplicate_id).is_err());

    let glob_missing_paths = r#"
schema_version = 1
harnesses = ["claude"]

[[rules]]
id = "docs"
trigger = "glob"
content = "body"
"#;
    assert!(ShieldConfig::from_toml(glob_missing_paths).is_err());

    let model_decision_missing_desc = r#"
schema_version = 1
harnesses = ["claude"]

[[rules]]
id = "db"
trigger = "model_decision"
content = "body"
"#;
    assert!(ShieldConfig::from_toml(model_decision_missing_desc).is_err());

    let both_source_and_content = r#"
schema_version = 1
harnesses = ["claude"]

[[rules]]
id = "docs"
trigger = "always_on"
source = ".agents/rule-sources/docs.md"
content = "inline"
"#;
    assert!(ShieldConfig::from_toml(both_source_and_content).is_err());

    let neither_source_nor_content = r#"
schema_version = 1
harnesses = ["claude"]

[[rules]]
id = "docs"
trigger = "always_on"
"#;
    assert!(ShieldConfig::from_toml(neither_source_nor_content).is_err());
}

#[test]
fn test_governance_config_first_match_wins() {
    let raw = r#"
schema_version = 1

[[tiers]]
name = "workflows"
patterns = [".github/workflows/**"]
docs = ["README.md"]

[[tiers]]
name = "generated"
patterns = ["docs/generated/**"]
docs = ["README.md"]
read_only = true

[[tiers]]
name = "fallback"
patterns = ["**"]
docs = ["AGENTS.md"]
"#;
    let cfg = GovernanceConfig::from_toml(raw).unwrap();
    assert_eq!(cfg.rotation_seconds, 3600);

    let wf = cfg.resolve_tier(".github/workflows/ci.yml").unwrap();
    assert_eq!(wf.name, "workflows");
    assert!(!wf.read_only);

    let wf_dot = cfg.resolve_tier("./.github/workflows/ci.yml").unwrap();
    assert_eq!(wf_dot.name, "workflows");

    let generated = cfg.resolve_tier("docs/generated/out.md").unwrap();
    assert_eq!(generated.name, "generated");
    assert!(generated.read_only);

    let other = cfg.resolve_tier("src/main.rs").unwrap();
    assert_eq!(other.name, "fallback");
    assert!(!other.read_only);

    let dir = scratch_tempdir();
    let bad_glob_path = dir.path().join("governance.toml");
    std::fs::write(
        &bad_glob_path,
        r#"
schema_version = 1

[[tiers]]
name = "broken"
patterns = ["[unclosed"]
docs = ["README.md"]
"#,
    )
    .unwrap();
    assert!(GovernanceConfig::load(&bad_glob_path).is_err());
}

#[test]
fn test_governance_config_rejects_duplicate_tier_names() {
    let dup = r#"
schema_version = 1

[[tiers]]
name = "core"
patterns = ["src/**"]
docs = ["AGENTS.md"]

[[tiers]]
name = "core"
patterns = ["tests/**"]
docs = ["README.md"]
"#;
    assert!(GovernanceConfig::from_toml(dup).is_err());

    let empty_name = r#"
schema_version = 1

[[tiers]]
name = "   "
patterns = ["src/**"]
docs = ["AGENTS.md"]
"#;
    assert!(GovernanceConfig::from_toml(empty_name).is_err());

    let zero_rotation = r#"
schema_version = 1
rotation_seconds = 0
"#;
    assert!(GovernanceConfig::from_toml(zero_rotation).is_err());

    let unknown_field = r#"
schema_version = 1
extra = true
"#;
    assert!(GovernanceConfig::from_toml(unknown_field).is_err());
}

#[test]
fn test_cli_parses_all_subcommands_and_guard_names() {
    let sync = Cli::try_parse_from(["ananas-shield", "sync", "--check", "--root", "."]).unwrap();
    assert!(matches!(sync.command, Command::Sync { check: true, .. }));

    let guards = [
        ("no_stash", HookGuard::NoStash),
        ("no_noverify", HookGuard::NoNoverify),
        ("verify_gate", HookGuard::VerifyGate),
        ("stop_verify", HookGuard::StopVerify),
        ("governed_write", HookGuard::GovernedWrite),
        ("governed_err", HookGuard::GovernedErr),
        ("session_start", HookGuard::SessionStart),
    ];
    for (name, expected) in guards {
        let cli = Cli::try_parse_from(["ananas-shield", "hook", name, "--harness", "antigravity"])
            .unwrap();
        match cli.command {
            Command::Hook { guard, harness } => {
                assert_eq!(guard, expected);
                assert_eq!(harness, Some(HarnessArg::Antigravity));
            }
            other => panic!("expected hook command, got {other:?}"),
        }
    }

    let verify =
        Cli::try_parse_from(["ananas-shield", "verify", "--base", "main", "--allow-dirty"])
            .unwrap();
    assert!(matches!(
        verify.command,
        Command::Verify {
            allow_dirty: true,
            ..
        }
    ));

    let stamp =
        Cli::try_parse_from(["ananas-shield", "review-stamp", "--verdict", "pass"]).unwrap();
    assert!(matches!(stamp.command, Command::ReviewStamp { .. }));

    let mcp = Cli::try_parse_from(["ananas-shield", "governance-mcp"]).unwrap();
    assert!(matches!(mcp.command, Command::GovernanceMcp { .. }));
}

#[test]
fn test_governance_config_literal_separator() {
    let raw = r#"
schema_version = 1

[[tiers]]
name = "docs-top"
patterns = ["docs/*.md"]
docs = ["AGENTS.md"]

[[tiers]]
name = "generated"
patterns = ["docs/generated/**"]
docs = ["README.md"]
read_only = true

[[tiers]]
name = "root-md"
patterns = ["*.md"]
docs = ["README.md"]

[[tiers]]
name = "nested-md"
patterns = ["**/*.md"]
docs = ["README.md"]
"#;
    let cfg = GovernanceConfig::from_toml(raw).unwrap();

    let docs_index = cfg.resolve_tier("docs/index.md").unwrap();
    assert_eq!(docs_index.name, "docs-top");

    let generated = cfg.resolve_tier("docs/generated/out.md").unwrap();
    assert_eq!(generated.name, "generated");
    assert!(generated.read_only);

    let root_md_tier = cfg
        .tiers
        .iter()
        .find(|tier| tier.name == "root-md")
        .unwrap();
    assert!(root_md_tier.matches("README.md"));
    assert!(!root_md_tier.matches("docs/README.md"));

    let nested_md_tier = cfg
        .tiers
        .iter()
        .find(|tier| tier.name == "nested-md")
        .unwrap();
    assert!(nested_md_tier.matches("README.md"));
    assert!(nested_md_tier.matches("docs/README.md"));
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TestStamp {
    tree_sha: String,
    ok: bool,
}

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

fn is_hex_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[test]
fn test_git_repo_discover_and_queries() {
    let scratch = scratch_tempdir();
    let repo_dir = scratch.path().join("repo");
    let nested_dir = repo_dir.join("sub/dir");
    let wt_dir = scratch.path().join("worktree");
    std::fs::create_dir_all(&nested_dir).unwrap();

    run_git(&repo_dir, &["init", "-b", "main"]);

    let repo = GitRepo::discover(&nested_dir).unwrap();
    let expected_toplevel = std::fs::canonicalize(&repo_dir).unwrap();
    let expected_common = std::fs::canonicalize(repo_dir.join(".git")).unwrap();
    assert_eq!(repo.toplevel, expected_toplevel);
    assert_eq!(repo.common_dir, expected_common);

    assert_eq!(repo.head_tree().unwrap(), None);
    assert!(repo.head_sha().is_err());
    assert!(!repo.is_dirty_tracked().unwrap());
    assert_eq!(repo.commits_ahead("main").unwrap(), 0);
    assert_eq!(
        repo.changed_files_since(None, "main").unwrap(),
        Vec::<String>::new()
    );

    std::fs::write(repo_dir.join("untracked.txt"), "temp\n").unwrap();
    assert!(!repo.is_dirty_tracked().unwrap());

    std::fs::write(repo_dir.join("a.txt"), "initial\n").unwrap();
    run_git(&repo_dir, &["add", "a.txt"]);
    run_git(&repo_dir, &["commit", "-m", "init"]);

    let first_tree = repo.head_tree().unwrap().unwrap();
    assert!(is_hex_sha(&first_tree));
    let first_sha = repo.head_sha().unwrap();
    assert!(is_hex_sha(&first_sha));

    assert!(!repo.is_dirty_tracked().unwrap());
    std::fs::write(repo_dir.join("a.txt"), "modified\n").unwrap();
    assert!(repo.is_dirty_tracked().unwrap());
    std::fs::write(repo_dir.join("a.txt"), "initial\n").unwrap();
    assert!(!repo.is_dirty_tracked().unwrap());

    // Fall back to empty tree when default base ref does not exist; explicit nonexistent --base errors.
    let changed_init = repo.changed_files_since(None, "nonexistent-base").unwrap();
    assert_eq!(changed_init, vec!["a.txt"]);
    assert!(
        repo.changed_files_since(Some("nonexistent-base"), "main")
            .is_err()
    );
    assert_eq!(repo.commits_ahead("nonexistent-base").unwrap(), 1);

    // Feature branch ahead of main.
    run_git(&repo_dir, &["checkout", "-b", "feat"]);
    std::fs::write(repo_dir.join("b.txt"), "feature\n").unwrap();
    run_git(&repo_dir, &["add", "b.txt"]);
    run_git(&repo_dir, &["commit", "-m", "add b"]);

    std::fs::write(repo_dir.join("c.txt"), "feature 2\n").unwrap();
    run_git(&repo_dir, &["add", "c.txt"]);
    run_git(&repo_dir, &["commit", "-m", "add c"]);

    let mut changed_feat = repo.changed_files_since(None, "main").unwrap();
    changed_feat.sort();
    assert_eq!(changed_feat, vec!["b.txt", "c.txt"]);
    assert_eq!(repo.commits_ahead("main").unwrap(), 2);

    // Worktree shares common_dir with main repo.
    run_git(
        &repo_dir,
        &["worktree", "add", "-b", "wt", wt_dir.to_str().unwrap()],
    );
    let wt_repo = GitRepo::discover(&wt_dir).unwrap();
    assert_eq!(wt_repo.toplevel, std::fs::canonicalize(&wt_dir).unwrap());
    assert_eq!(wt_repo.common_dir, repo.common_dir);

    // Fall back to origin/main when local main is absent.
    let main_sha = run_git(&repo_dir, &["rev-parse", "main"]);
    run_git(
        &repo_dir,
        &["update-ref", "refs/remotes/origin/main", &main_sha],
    );
    run_git(&repo_dir, &["branch", "-D", "main"]);

    let mut changed_origin = repo.changed_files_since(None, "main").unwrap();
    changed_origin.sort();
    assert_eq!(changed_origin, vec!["b.txt", "c.txt"]);
    assert_eq!(repo.commits_ahead("main").unwrap(), 2);

    // When neither main nor origin/main exists, count all commits on HEAD and diff vs empty tree.
    run_git(&repo_dir, &["update-ref", "-d", "refs/remotes/origin/main"]);
    assert_eq!(repo.commits_ahead("main").unwrap(), 3);
    let mut changed_all = repo.changed_files_since(None, "main").unwrap();
    changed_all.sort();
    assert_eq!(changed_all, vec!["a.txt", "b.txt", "c.txt"]);
}

#[test]
fn test_state_store_concurrent_tree_shas_do_not_clobber() {
    let scratch = scratch_tempdir();
    let store = StateStore::with_dirs(
        scratch.path().join("primary"),
        scratch.path().join("fallback"),
        32,
    );

    let sha_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let sha_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let stamp_a = TestStamp {
        tree_sha: sha_a.to_owned(),
        ok: true,
    };
    let stamp_b = TestStamp {
        tree_sha: sha_b.to_owned(),
        ok: false,
    };

    store
        .write_json(StampKind::Verify, sha_a, &stamp_a)
        .unwrap();
    store
        .write_json(StampKind::Verify, sha_b, &stamp_b)
        .unwrap();
    store
        .write_json(StampKind::Review, sha_a, &stamp_b)
        .unwrap();

    assert_eq!(
        store
            .read_json::<TestStamp>(StampKind::Verify, sha_a)
            .unwrap(),
        Some(stamp_a)
    );
    assert_eq!(
        store
            .read_json::<TestStamp>(StampKind::Verify, sha_b)
            .unwrap(),
        Some(stamp_b.clone())
    );
    assert_eq!(
        store
            .read_json::<TestStamp>(StampKind::Review, sha_a)
            .unwrap(),
        Some(stamp_b)
    );
    assert_eq!(
        store
            .read_json::<TestStamp>(
                StampKind::Verify,
                "cccccccccccccccccccccccccccccccccccccccc",
            )
            .unwrap(),
        None
    );
}

#[test]
fn test_state_store_falls_back_when_primary_unwritable() {
    let scratch = scratch_tempdir();
    let sha = "1111111111111111111111111111111111111111";
    let stamp = TestStamp {
        tree_sha: sha.to_owned(),
        ok: true,
    };

    // (a) Regular file placed at primary (portable even under root).
    let file_primary = scratch.path().join("primary-file");
    let fallback_a = scratch.path().join("fallback-a");
    std::fs::write(&file_primary, "collision\n").unwrap();
    let store_a = StateStore::with_dirs(file_primary, fallback_a.clone(), 32);

    let written_a = store_a.write_json(StampKind::Verify, sha, &stamp).unwrap();
    assert_eq!(
        written_a,
        fallback_a.join("verify").join(format!("{sha}.json"))
    );
    assert!(written_a.is_file());
    assert_eq!(
        store_a
            .read_json::<TestStamp>(StampKind::Verify, sha)
            .unwrap(),
        Some(stamp.clone())
    );

    // (b) Read-only parent dir (0o555 when non-root).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let ro_parent = scratch.path().join("ro-parent");
        std::fs::create_dir_all(&ro_parent).unwrap();
        std::fs::set_permissions(&ro_parent, std::fs::Permissions::from_mode(0o555)).unwrap();

        let probe = ro_parent.join(".write-probe");
        let enforced_readonly = match std::fs::write(&probe, "x") {
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => true,
            Ok(()) => {
                let _ = std::fs::remove_file(&probe);
                false
            }
            Err(_) => false,
        };

        if enforced_readonly {
            let fallback_b = scratch.path().join("fallback-b");
            let store_b =
                StateStore::with_dirs(ro_parent.join("agent-state"), fallback_b.clone(), 32);
            let written_b = store_b.write_json(StampKind::Verify, sha, &stamp).unwrap();
            assert_eq!(
                written_b,
                fallback_b.join("verify").join(format!("{sha}.json"))
            );
            assert!(written_b.is_file());
            assert_eq!(
                store_b
                    .read_json::<TestStamp>(StampKind::Verify, sha)
                    .unwrap(),
                Some(stamp)
            );
        }

        // Restore write bit so TempDir cleanup succeeds.
        std::fs::set_permissions(&ro_parent, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn test_state_store_prunes_oldest_entries_beyond_cap() {
    let scratch = scratch_tempdir();
    let primary = scratch.path().join("primary");
    let store = StateStore::with_dirs(primary.clone(), scratch.path().join("fallback"), 32);

    let base_time = SystemTime::now() - Duration::from_secs(3600);
    for i in 0..36usize {
        let sha = format!("{i:040x}");
        let stamp = TestStamp {
            tree_sha: sha.clone(),
            ok: true,
        };
        let path = store.write_json(StampKind::Verify, &sha, &stamp).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(base_time + Duration::from_secs(i as u64))
            .unwrap();
    }

    let verify_dir = primary.join("verify");
    let mut json_files: Vec<String> = std::fs::read_dir(&verify_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".json"))
        .collect();
    json_files.sort();

    assert_eq!(json_files.len(), 32);
    for old_idx in 0..4usize {
        let old_name = format!("{old_idx:040x}.json");
        assert!(
            !json_files.contains(&old_name),
            "expected oldest stamp {old_name} to be pruned"
        );
    }
    for kept_idx in 4..36usize {
        let kept_name = format!("{kept_idx:040x}.json");
        assert!(
            json_files.contains(&kept_name),
            "expected stamp {kept_name} to be retained"
        );
    }
}

#[test]
fn test_state_store_rejects_invalid_tree_sha() {
    let scratch = scratch_tempdir();
    let store = StateStore::with_dirs(
        scratch.path().join("primary"),
        scratch.path().join("fallback"),
        32,
    );
    let stamp = TestStamp {
        tree_sha: "bad".to_owned(),
        ok: true,
    };

    for bad in [
        "",
        ".",
        "..",
        "../escape",
        "a/b",
        "a\\b",
        "abc..def",
        "a\0b",
    ] {
        assert!(
            store.write_json(StampKind::Verify, bad, &stamp).is_err(),
            "expected write_json to reject {bad:?}"
        );
        assert!(
            store
                .read_json::<TestStamp>(StampKind::Verify, bad)
                .is_err(),
            "expected read_json to reject {bad:?}"
        );
    }
}

#[test]
fn test_git_repo_orphan_branch_falls_back_to_empty_tree() {
    let scratch = scratch_tempdir();
    let repo_dir = scratch.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    run_git(&repo_dir, &["init", "-b", "main"]);
    std::fs::write(repo_dir.join("main.txt"), "main\n").unwrap();
    run_git(&repo_dir, &["add", "main.txt"]);
    run_git(&repo_dir, &["commit", "-m", "main init"]);

    run_git(&repo_dir, &["checkout", "--orphan", "orphan"]);
    run_git(&repo_dir, &["rm", "-rf", "."]);
    std::fs::write(repo_dir.join("orphan.txt"), "orphan\n").unwrap();
    run_git(&repo_dir, &["add", "orphan.txt"]);
    run_git(&repo_dir, &["commit", "-m", "orphan init"]);

    let repo = GitRepo::discover(&repo_dir).unwrap();
    let changed = repo.changed_files_since(None, "main").unwrap();
    assert_eq!(changed, vec!["orphan.txt"]);
}

#[test]
fn test_shield_config_rejects_invalid_base_branch() {
    for bad in ["", "   ", "-u", "--output=evil", " -flag", "main\0x"] {
        let raw = format!(
            "schema_version = 1\nharnesses = [\"claude\"]\n\n[verify]\nbase_branch = {bad:?}\n"
        );
        assert!(
            ShieldConfig::from_toml(&raw).is_err(),
            "expected verify.base_branch {bad:?} to be rejected"
        );
    }
}

#[test]
fn test_governance_config_rejects_invalid_doc_paths() {
    for bad in [
        "",
        "   ",
        "/etc/passwd",
        "..",
        "../outside.md",
        "docs/../secret.md",
        "docs\\..\\secret.md",
        "docs/a\0b.md",
    ] {
        let raw = format!(
            r#"
schema_version = 1

[[tiers]]
name = "code"
patterns = ["src/**"]
docs = [{bad:?}]
"#
        );
        assert!(
            GovernanceConfig::from_toml(&raw).is_err(),
            "expected doc path {bad:?} to be rejected"
        );
    }

    let valid = r#"
schema_version = 1

[[tiers]]
name = "code"
patterns = ["src/**"]
docs = ["AGENTS.md", "docs/foo..bar.md"]
"#;
    assert!(GovernanceConfig::from_toml(valid).is_ok());
}

#[test]
fn test_git_repo_rejects_option_injection_and_invalid_refs() {
    let scratch = scratch_tempdir();
    let repo_dir = scratch.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    run_git(&repo_dir, &["init", "-b", "main"]);
    let repo = GitRepo::discover(&repo_dir).unwrap();

    let bad_refs = ["", "   ", "-u", "--output=evil", " -flag", "main\0x"];
    for bad in bad_refs {
        assert!(
            repo.changed_files_since(Some(bad), "main").is_err(),
            "unborn changed_files_since(Some({bad:?})) should fail"
        );
        assert!(
            repo.changed_files_since(None, bad).is_err(),
            "unborn changed_files_since(None, {bad:?}) should fail"
        );
        assert!(
            repo.commits_ahead(bad).is_err(),
            "unborn commits_ahead({bad:?}) should fail"
        );
    }

    std::fs::write(repo_dir.join("a.txt"), "initial\n").unwrap();
    run_git(&repo_dir, &["add", "a.txt"]);
    run_git(&repo_dir, &["commit", "-m", "init"]);

    for bad in bad_refs {
        assert!(
            repo.changed_files_since(Some(bad), "main").is_err(),
            "changed_files_since(Some({bad:?})) should fail"
        );
        assert!(
            repo.changed_files_since(None, bad).is_err(),
            "changed_files_since(None, {bad:?}) should fail"
        );
        assert!(
            repo.commits_ahead(bad).is_err(),
            "commits_ahead({bad:?}) should fail"
        );
    }
}

#[test]
fn test_governance_config_source_rules_default_empty() {
    let raw = r#"
schema_version = 1

[[tiers]]
name = "reference"
patterns = ["reference/**"]
docs = ["AGENTS.md"]
"#;
    let cfg = GovernanceConfig::from_toml(raw).unwrap();
    assert!(cfg.source_rules.is_empty());
}

#[test]
fn test_governance_config_source_rules_validation() {
    let valid = r#"
schema_version = 1

[[tiers]]
name = "reference"
patterns = ["reference/**"]
docs = ["AGENTS.md"]

[[source_rules]]
tiers = ["reference"]
pattern = '\b(20\d{2}\.\d{1,2})\b'
sources_dir = "docs/release/{1}"

[[source_rules]]
tiers = ["reference"]
pattern = 'api-v([0-9]+)-([a-z]+)'
sources_dir = "docs/api/{1}/{2}/"

[[source_rules]]
tiers = ["reference"]
pattern = 'DEPRECATED'
sources_dir = "docs/deprecations"
"#;
    let cfg = GovernanceConfig::from_toml(valid).unwrap();
    assert_eq!(cfg.source_rules.len(), 3);
    assert_eq!(cfg.source_rules[0].sources_dir, "docs/release/{1}");
    assert_eq!(cfg.source_rules[1].sources_dir, "docs/api/{1}/{2}");
    assert_eq!(cfg.source_rules[2].sources_dir, "docs/deprecations");

    let invalid_cases = [
        // Empty tiers list.
        r#"
tiers = []
pattern = '(a)'
sources_dir = "docs/{1}"
"#,
        // Undeclared tier.
        r#"
tiers = ["missing"]
pattern = '(a)'
sources_dir = "docs/{1}"
"#,
        // Empty pattern.
        r#"
tiers = ["reference"]
pattern = ""
sources_dir = "docs/static"
"#,
        // Whitespace-only pattern.
        r#"
tiers = ["reference"]
pattern = "   "
sources_dir = "docs/static"
"#,
        // Invalid regex.
        r#"
tiers = ["reference"]
pattern = "[unclosed"
sources_dir = "docs/static"
"#,
        // Empty sources_dir.
        r#"
tiers = ["reference"]
pattern = '(a)'
sources_dir = ""
"#,
        // Absolute sources_dir.
        r#"
tiers = ["reference"]
pattern = '(a)'
sources_dir = "/etc/{1}"
"#,
        // Traversal in sources_dir.
        r#"
tiers = ["reference"]
pattern = '(a)'
sources_dir = "docs/../outside/{1}"
"#,
        // Backslash traversal in sources_dir.
        r#"
tiers = ["reference"]
pattern = '(a)'
sources_dir = "docs\\..\\outside\\{1}"
"#,
        // Bare parent dir.
        r#"
tiers = ["reference"]
pattern = '(a)'
sources_dir = ".."
"#,
        // NUL byte in sources_dir.
        r#"
tiers = ["reference"]
pattern = '(a)'
sources_dir = "docs/a\u0000b"
"#,
        // Group index 0 is rejected ({1}..{N}).
        r#"
tiers = ["reference"]
pattern = '(a)'
sources_dir = "docs/{0}"
"#,
        // Out-of-range capture group.
        r#"
tiers = ["reference"]
pattern = '(a)'
sources_dir = "docs/{2}"
"#,
        // Non-numeric placeholder.
        r#"
tiers = ["reference"]
pattern = '(a)'
sources_dir = "docs/{name}"
"#,
        // Unclosed placeholder.
        r#"
tiers = ["reference"]
pattern = '(a)'
sources_dir = "docs/{1"
"#,
        // Unknown field.
        r#"
tiers = ["reference"]
pattern = '(a)'
sources_dir = "docs/{1}"
extra = true
"#,
    ];

    for case in invalid_cases {
        let raw = format!(
            r#"
schema_version = 1

[[tiers]]
name = "reference"
patterns = ["reference/**"]
docs = ["AGENTS.md"]

[[source_rules]]
{case}
"#
        );
        assert!(
            GovernanceConfig::from_toml(&raw).is_err(),
            "expected source_rule case to be rejected:\n{case}"
        );
    }
}

#[test]
fn test_config_rejects_bad_governance_config_sources_dir_and_control_char_globs() {
    for bad_gov in ["/etc/passwd", "../outside.toml", "a/../b.toml", "a\0b.toml"] {
        let raw = format!(
            "schema_version = 1\nharnesses = [\"claude\"]\n\n[governance]\nconfig = {bad_gov:?}\n"
        );
        assert!(
            ShieldConfig::from_toml(&raw).is_err(),
            "expected governance.config {bad_gov:?} to be rejected"
        );
    }

    let bad_glob = r#"
schema_version = 1
harnesses = ["antigravity"]

[[rules]]
id = "inject"
trigger = "glob"
paths = ["src/*.rs\ntrigger: always_on"]
content = "hi"
"#;
    assert!(ShieldConfig::from_toml(bad_glob).is_err());

    for bad_sources_dir in [".", "docs/./a", "docs//a", "{1}", "{1}/sub"] {
        let raw = format!(
            r#"
schema_version = 1

[[tiers]]
name = "reference"
patterns = ["reference/**"]
docs = ["AGENTS.md"]

[[source_rules]]
tiers = ["reference"]
pattern = '([a-z]+)'
sources_dir = {bad_sources_dir:?}
"#
        );
        assert!(
            GovernanceConfig::from_toml(&raw).is_err(),
            "expected sources_dir {bad_sources_dir:?} to be rejected"
        );
    }
}

#[test]
fn test_state_store_prefers_newer_fallback_and_rejects_symlink_dir() {
    let scratch = scratch_tempdir();
    let sha = "2222222222222222222222222222222222222222";
    let primary = scratch.path().join("primary");
    let fallback = scratch.path().join("fallback");
    let store = StateStore::with_dirs(primary.clone(), fallback.clone(), 32);

    let old_stamp = TestStamp {
        tree_sha: sha.to_owned(),
        ok: false,
    };
    let new_stamp = TestStamp {
        tree_sha: sha.to_owned(),
        ok: true,
    };

    let p_path = store
        .write_json(StampKind::Review, sha, &old_stamp)
        .unwrap();
    let old_time = SystemTime::now() - Duration::from_secs(60);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&p_path)
        .unwrap()
        .set_modified(old_time)
        .unwrap();

    // Write newer stamp directly into fallback.
    let fb_dir = fallback.join("review");
    std::fs::create_dir_all(&fb_dir).unwrap();
    let fb_path = fb_dir.join(format!("{sha}.json"));
    std::fs::write(&fb_path, serde_json::to_vec_pretty(&new_stamp).unwrap()).unwrap();

    // When primary is writable, fallback must NOT override an existing primary stamp.
    let loaded_writable = store
        .read_json::<TestStamp>(StampKind::Review, sha)
        .unwrap()
        .unwrap();
    assert!(
        !loaded_writable.ok,
        "writable primary stamp must not be overridden by newer fallback"
    );

    // When primary is read-only (e.g. sandboxed ROFS), newer fallback wins over stale primary.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let primary_review = primary.join("review");
        std::fs::set_permissions(&primary_review, std::fs::Permissions::from_mode(0o555)).unwrap();
        let ro_probe = primary_review.join(".ro-probe");
        let ro_enforced = match std::fs::write(&ro_probe, "x") {
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => true,
            Ok(()) => {
                let _ = std::fs::remove_file(&ro_probe);
                false
            }
            Err(_) => false,
        };
        if ro_enforced {
            let loaded_ro = store
                .read_json::<TestStamp>(StampKind::Review, sha)
                .unwrap()
                .unwrap();
            assert!(
                loaded_ro.ok,
                "expected newer fallback stamp to win when primary is read-only"
            );
        }
        std::fs::set_permissions(&primary_review, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Symlinked state dir must be refused.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real_outside = scratch.path().join("real-outside");
        std::fs::create_dir_all(&real_outside).unwrap();
        let sym_primary = scratch.path().join("sym-primary");
        symlink(&real_outside, &sym_primary).unwrap();
        let sym_store = StateStore::with_dirs(sym_primary, scratch.path().join("fb2"), 32);
        assert!(
            sym_store
                .write_json(StampKind::Verify, sha, &new_stamp)
                .is_err()
        );
    }
}

#[test]
fn test_git_repo_commits_directly_on_main_compare_against_origin_main() {
    let scratch = scratch_tempdir();
    let repo_dir = scratch.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();

    run_git(&repo_dir, &["init", "-b", "main"]);
    std::fs::write(repo_dir.join("README.md"), "# v1\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(&repo_dir, &["commit", "-m", "init"]);

    // Simulate origin/main pointing at initial commit, then commit directly on main.
    let base_sha = run_git(&repo_dir, &["rev-parse", "HEAD"]);
    run_git(
        &repo_dir,
        &["update-ref", "refs/remotes/origin/main", &base_sha],
    );

    std::fs::write(repo_dir.join("README.md"), "# v2\n").unwrap();
    run_git(&repo_dir, &["add", "README.md"]);
    run_git(
        &repo_dir,
        &["commit", "-m", "update readme directly on main"],
    );

    let repo = GitRepo::discover(&repo_dir).unwrap();
    assert_eq!(repo.commits_ahead("main").unwrap(), 1);
    assert_eq!(
        repo.changed_files_since(None, "main").unwrap(),
        vec!["README.md"]
    );
}
