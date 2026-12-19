#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ananas_shield::cli::{Cli, Command, HarnessArg, HookGuard};
use ananas_shield::config::{GovernanceConfig, Harness, ShieldConfig};
use clap::Parser;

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

    let dir = tempfile::tempdir().unwrap();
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
    let dir = tempfile::tempdir().unwrap();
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

    let dir = tempfile::tempdir().unwrap();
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
