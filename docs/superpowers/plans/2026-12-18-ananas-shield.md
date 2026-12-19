# `ananas-shield` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build `ananas-shield` as a single static Rust (`x86_64-unknown-linux-musl`) binary providing cross-harness config sync, zero-token deterministic hooks, `HEAD^{tree}`-bound verify/prose stamps, and a language-agnostic `governance` stdio MCP server, then bootstrap its CI/release pipeline via `release-flow` and `git-gate`.

**Architecture:** One Rust 2024 binary crate (`ananas-shield`) with five subcommands (`sync`, `hook`, `verify`, `review-stamp`, `governance-mcp`) and zero async runtime overhead so `PreToolUse`/`BeforeTool` hooks start in <5ms under gVisor. All JSON config emission uses deterministic sorted-key structural merging, all runtime stamps are keyed by `tree_sha` with primary/fallback state dirs, and `governance-mcp` speaks newline-delimited JSON-RPC 2.0 over stdio.

**Tech Stack:** Rust 1.100+ (edition 2024), pinned crates (`clap`, `serde`, `serde_json`, `toml`, `globset`, `hmac`, `sha2`, `getrandom`, `regex`, `similar`, `jiff` with `default-features = false, features = ["std"]`, `thiserror`), `release-flow` `v1.2.1` (`5adc8b70597709d59e388266c2b9023b8e421d18`), `git-gate` `repo_setup`.

**Spec:** [docs/superpowers/specs/2026-12-18-ananas-shield-design.md](../specs/2026-12-18-ananas-shield-design.md)

---

## Global Constraints

- Target repository path: `/home/juicebox/git/ananas-shield`.
- Rust edition `2024`, `rust-version = "1.100"`, `publish = false`; exact pinned versions (`=`) in `Cargo.toml`.
- `[lints.rust] unsafe_code = "forbid"`; `[lints.clippy] unwrap_used = "deny"`, `expect_used = "deny"`, `panic = "deny"` (tests allowed via `clippy.toml` AND `#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]` at the top of every `tests/*.rs` file so non-`#[test]` helpers pass clippy). Never use `todo!()` or `unimplemented!()` in library/binary code.
- Every generated hook command is a direct exec `ananas-shield hook <guard> --harness <claude|gemini|antigravity>` — never `bash -c`, never hardcoded host paths.
- Never emit `sandbox.filesystem` or `permissions.deny` in `.claude/settings.json`; all JSON output uses `BTreeMap` sorted keys, 2-space indent, LF endings, single trailing newline.
- Never instruct agents to run `git worktree add` or `EnterWorktree` (Baton R8).
- Stamps live in `<git-common-dir>/agent-state/{verify,review}/<tree_sha>.json`, falling back to `<worktree>/.tmp/agent-state/{verify,review}/<tree_sha>.json` on `EROFS`/`EACCES`/`EPERM`/regular-file collision; keep newest 32 `.json` files per directory.
- Conventional Commits enforced by `.githooks/commit-msg`: subject-only, `<=72` chars, lowercase imperative, no trailing period, no `and` after `:`, no editorialising words, no AI trailers, `!` only for breaking changes.
- Scratch files and bundles go under `.tmp/` (git-ignored), never `/tmp` or `$TMPDIR`.
- Read/edit files with built-in file tools (`read_file`, `edit_file`, `write_file`); use terminal only for running programs (`cargo`, `git`, `grep`), one command per call.

## Review Focus

1. **Antigravity hook CWD = `.agents/` while stdin `cwd` = workspace root:** `verify_gate`, `stop_verify`, `governed_write`, and `session_start` must resolve repo root and relative `file_path` from stdin `cwd` (never process CWD). -> Tested in Task 5.
2. **Read-only `.git/` fallback & lookup order:** Writing stamps when `<git-common-dir>` is read-only (`EACCES`/`EPERM`/`EROFS`) or blocked by a regular file at primary must transparently write `<worktree>/.tmp/agent-state/`, and readers must find the fallback stamp even when `<git-common-dir>/agent-state/` is absent or lacks `<tree_sha>.json`. -> Tested in Task 2 and Task 4.
3. **`no_noverify` bundled short flags vs message prose:** `git commit -an -m "msg"` and `git commit -nm "msg"` must be blocked while `git commit -mnew`, `git commit --message=-n`, `git commit -- -n`, and `git commit -m "avoid --no-verify and -n"` pass. -> Tested in Task 5.
4. **Dangling-symlink & non-existent `..` traversal escape in `governance-mcp`:** `safe_relpath` must canonicalize `self.repo` at init, probe ancestors via `std::fs::symlink_metadata` + `read_link` (never `Path::exists()`), and resolve/reject `Component::ParentDir` in non-existent tails so creating `a/b/new.rs` succeeds while `src/dangling_link -> /outside/new.txt` or `missing/../../escape` is refused fail-closed. -> Tested in Task 6.
5. **Structural JSON merge sharing an event/matcher with unrelated repo hooks:** Replacing `ananas-shield` hooks on `Bash` or `SessionStart` must leave coexisting hooks (e.g. `ha-skill-reinvoke.sh`, `baton-hook`) intact, strip empty `"hooks": {}` / `"mcpServers": {}` wrappers, handle Gemini `context.fileName` as string or array, and preserve unrelated MCP servers (`git-gate`, `ha-mcp`). -> Tested in Task 3.

---

## File Structure

- `Cargo.toml`, `clippy.toml`, `.gitignore`, `.githooks/commit-msg` — crate manifest, strict lint config, ignore rules, verbatim `release-flow` commit hook.
- `src/main.rs`, `src/lib.rs`, `src/cli.rs`, `src/error.rs` — CLI entrypoint, `clap` subcommands, `ShieldError`.
- `src/config.rs` — strict serde schemas + validation for `.agents/shield.toml` and `.agents/governance.toml`.
- `src/git.rs` — git subprocess queries + `StateStore` (primary/fallback state dirs, atomic write, 32-entry pruning).
- `src/sync/{mod.rs,render.rs,merge.rs}` — Markdown/rule rendering (including Antigravity `globs:` normalization), deterministic sorted-key JSON merge/pruning, `--check`.
- `src/verify.rs` — `verify` and `review-stamp` commands and JSON stamp structs.
- `src/shell.rs` — line-by-line heredoc stripper, POSIX shell tokenizer + git subcommand/flag extractor.
- `src/hook/{mod.rs,guards.rs}` — harness detection, stdin normalization (all Claude/Gemini/Antigravity tool names & PascalCase args), all 7 deterministic guards, strict per-harness JSON outputters.
- `src/governance/{mod.rs,gate.rs,mcp.rs}` — HMAC read-before-edit gate engine and stdio JSON-RPC 2.0 MCP server.
- `tests/{config_and_git.rs,sync_tests.rs,verify_tests.rs,shell_and_guards.rs,governance_tests.rs}` — integration/unit test suites.
- `.github/{dependabot.yml,release-drafter.yml,workflows/{pr-checks,lint-pr,auto-draft-pr,release-drafter,ci,release-binary}.yml}` — CI and release plumbing.
- `.agents/{shield.toml,governance.toml,AGENTS.base.md}` + generated harness files + `README.md` — self-dogfooding and docs.

---

### Task 1: Project Scaffold, Error Types, and Strict Manifest Config Parsing

**Files:**
- Create: `.gitignore`, `.githooks/commit-msg`, `clippy.toml`, `Cargo.toml`
- Create: `src/error.rs`, `src/config.rs`, `src/cli.rs`, `src/lib.rs`, `src/main.rs`
- Test: `tests/config_and_git.rs`

**Interfaces:**
- Produces:
  - `ananas_shield::error::{ShieldError, Result<T>}`
  - `ananas_shield::config::{Harness, RuleTrigger, ShieldConfig, InstructionsConfig, HooksConfig, VerifyConfig, GovernanceSection, WorktreeConfig, RuleConfig, GovernanceConfig, TierConfig}`
  - `ShieldConfig::load(repo_root: &Path) -> Result<Self>` and `ShieldConfig::from_toml(text: &str) -> Result<Self>`
  - `GovernanceConfig::load(path: &Path) -> Result<Self>`, `GovernanceConfig::from_toml(text: &str) -> Result<Self>`, `GovernanceConfig::resolve_tier(&self, rel_posix: &str) -> Option<&TierConfig>`
  - `ananas_shield::cli::{Cli, Command, HookGuard, HarnessArg}`

- [ ] **Step 1: Initialize git repo at `/home/juicebox/git/ananas-shield`, hook, ignore rules, and Rust crate scaffold**

In `/home/juicebox/git/ananas-shield`:
- Run `git init -b main`.
- Copy verbatim `.githooks/commit-msg` from `PineappleEmperor/release-flow`, `chmod +x .githooks/commit-msg`, run `git config core.hooksPath .githooks`.
- Create `.gitignore` ignoring `/target` and `/.tmp/`.
- Create `clippy.toml` (`allow-unwrap-in-tests = true`, `allow-expect-in-tests = true`, `allow-panic-in-tests = true`).
- Create `Cargo.toml` (edition `2024`, `rust-version = "1.100"`, `unsafe_code = "forbid"`, `unwrap_used`/`expect_used`/`panic = "deny"`, exact pinned versions for `clap`, `serde`, `serde_json`, `toml`, `globset`, `hmac`, `sha2`, `getrandom`, `regex`, `similar`, `jiff` with `default-features = false, features = ["std"]`, `thiserror`, dev-dep `tempfile`).
- Create stub `src/main.rs`, `src/lib.rs`, `src/cli.rs`, `src/error.rs`, `src/config.rs`. Stubbed CLI arms MUST return `Err(ShieldError::NotImplemented(...))` — never `todo!()` or `unimplemented!()`.
- Run `cargo fetch` once (outside sandbox if offline) to generate `Cargo.lock` so all subsequent tasks build and test offline.

- [ ] **Step 2: Write failing tests for config parsing and tier resolution in `tests/config_and_git.rs`**

Add `#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]` at top of file. Write tests asserting:
- `test_shield_config_defaults`: minimal `schema_version = 1` + `harnesses = ["claude"]` defaults `no_stash=true`, `no_noverify=true`, `verify_gate=true`, `stop_verify=true`, `prose_gate=true`, `base_branch="main"`, `prose_paths=["*.md", "**/*.md", "docs/**"]`, `governance.config=".agents/governance.toml"`.
- `test_shield_config_rejects_unknown_field`: unknown key fails with deserialization error (`deny_unknown_fields`).
- `test_shield_config_rule_validation`: `RuleConfig.id` must match slug `^[a-z0-9][a-z0-9_-]*$` (rejecting `../evil`, spaces, uppercase); `trigger = "glob"` without `paths` fails; `trigger = "model_decision"` without `description` fails; setting both `source` and `content` fails; setting neither fails.
- `test_governance_config_first_match_wins`: ordered `[[tiers]]` with specific `.github/workflows/**` before `**` resolves the specific tier; `read_only` defaults to `false`; invalid glob fails on load.
- `test_governance_config_rejects_duplicate_tier_names`: duplicate `name` in `[[tiers]]` fails validation.

- [ ] **Step 3: Run test to verify it fails**

Run: `cargo test --test config_and_git`
Expected: FAIL (stub `from_toml` / `resolve_tier` returns `Err(NotImplemented)`).

- [ ] **Step 4: Implement `src/error.rs`, `src/config.rs`, `src/cli.rs`, `src/lib.rs`, `src/main.rs`**

Implement:
- `ShieldError` variants (`Io`, `Config`, `Git`, `CommandFailed`, `Gate`, `Json`, `InvalidArg`, `NotImplemented`).
- Strict `#[serde(deny_unknown_fields)]` structs for `ShieldConfig` and `GovernanceConfig`, validating `schema_version == 1`, unique slug `RuleConfig.id` (`^[a-z0-9][a-z0-9_-]*$`), rule trigger invariants, unique non-empty tier names, and pre-compiled `globset::GlobSet` per tier.
- `HooksConfig::effective_governed_write(gov_enabled: bool) -> bool` and `effective_governed_err(gov_enabled: bool) -> bool` defaulting to `gov_enabled` when unset.
- Complete `clap` CLI definition for `sync [--check] [--root]`, `hook <guard> [--harness]`, `verify [--base] [--allow-dirty] [--root]`, `review-stamp [--verdict] [--verdict-file] [--reviewer] [--root]`, `governance-mcp [--root]`.

- [ ] **Step 5: Run tests and lint checks**

Run: `cargo test --test config_and_git` and `cargo clippy --all-targets -- -D warnings`
Expected: PASS with 0 warnings.

- [ ] **Step 6: Commit**

Verify `docs/superpowers/specs/2026-12-18-ananas-shield-design.md` and `docs/superpowers/plans/2026-12-18-ananas-shield.md` exist in the repo, then commit:
```bash
git add .gitignore .githooks/commit-msg clippy.toml Cargo.toml Cargo.lock src/ tests/config_and_git.rs docs/superpowers/specs/2026-12-18-ananas-shield-design.md docs/superpowers/plans/2026-12-18-ananas-shield.md
git commit -m "feat: scaffold crate with strict manifest config parsing"
```

---

### Task 2: Git Inspection and Atomic Tree-SHA State Store

**Files:**
- Create: `src/git.rs`
- Modify: `src/lib.rs` (export `pub mod git;`)
- Modify: `tests/config_and_git.rs`

**Interfaces:**
- Consumes: `crate::error::{ShieldError, Result}`
- Produces:
  - `pub struct GitRepo { pub toplevel: PathBuf, pub common_dir: PathBuf }`
  - `GitRepo::discover(start: &Path) -> Result<Self>` (runs `git -C <start> rev-parse --show-toplevel`, then `git -C <toplevel> rev-parse --git-common-dir` resolved relative to `toplevel` if relative)
  - `GitRepo::head_tree(&self) -> Result<Option<String>>` (`Ok(None)` on unborn HEAD; `Ok(Some(sha))` otherwise)
  - `GitRepo::head_sha(&self) -> Result<String>` (`git rev-parse HEAD`)
  - `GitRepo::is_dirty_tracked(&self) -> Result<bool>` (`git status --porcelain --untracked-files=no`)
  - `GitRepo::changed_files_since(&self, base_ref: Option<&str>, default_base: &str) -> Result<Vec<String>>` (3-dot merge-base diff `<base>...HEAD`, falling back to `origin/<base>`, then empty tree `4b825dc642cb6eb9a060e54bf8d69288fbee4904`)
  - `GitRepo::commits_ahead(&self, default_base: &str) -> Result<usize>` (returns `0` on unborn HEAD; tries `<default_base>`, then `origin/<default_base>`, else counts all commits on `HEAD`)
  - `pub enum StampKind { Verify, Review }`
  - `pub struct StateStore { primary: PathBuf, fallback: PathBuf, max_entries: usize }`
  - `StateStore::for_repo(repo: &GitRepo) -> Self` (primary = `<common_dir>/agent-state`, fallback = `<toplevel>/.tmp/agent-state`, `max_entries = 32`)
  - `StateStore::with_dirs(primary: PathBuf, fallback: PathBuf, max_entries: usize) -> Self`
  - `StateStore::write_json<T: Serialize>(&self, kind: StampKind, tree_sha: &str, value: &T) -> Result<PathBuf>`
  - `StateStore::read_json<T: DeserializeOwned>(&self, kind: StampKind, tree_sha: &str) -> Result<Option<T>>`

- [ ] **Step 1: Write failing tests in `tests/config_and_git.rs`**

Add tests:
- `test_git_repo_discover_and_queries`: create temp git repo + worktree, verify `toplevel`, shared `common_dir`, `head_tree` (`None` on unborn HEAD, `Some(40 hex)` after first commit), `is_dirty_tracked` (false when only untracked file exists, true when tracked file modified), `changed_files_since` on initial commit (empty-tree fallback) and feature branch ahead of `main`, and `commits_ahead` (including `origin/main` fallback when local `main` is absent, and `0` on unborn HEAD).
- `test_state_store_concurrent_tree_shas_do_not_clobber`: write two distinct `tree_sha` values to `StampKind::Verify`, read both back independently.
- `test_state_store_falls_back_when_primary_unwritable` *(Review Focus #2)*: test BOTH (a) a regular file placed at `primary` (portable even under root!) and (b) a read-only parent dir (`0o555` when non-root); assert stamp lands in `<fallback>/verify/<sha>.json` and `read_json` finds it transparently.
- `test_state_store_prunes_oldest_entries_beyond_cap`: configure `max_entries = 32`, write 36 distinct `tree_sha` stamps with advancing mtimes, assert exactly 32 `.json` files remain and the 4 oldest were pruned.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test config_and_git`
Expected: FAIL (`git` module missing).

- [ ] **Step 3: Implement `src/git.rs`**

Implement git command runner (`Command::new("git").arg("-C")...`) running `--git-common-dir` against `toplevel`, handling unborn HEAD cleanly, and checking `<default_base>` then `origin/<default_base>` in both `changed_files_since` and `commits_ahead`. In `StateStore::write_json`:
- Create dir with `0o700` on Unix.
- Write `<tree_sha>.json.tmp.<pid>.<nonce>`, call `sync_all()`, atomically `rename()` to `<tree_sha>.json`.
- If dir creation or temp-file creation fails (read-only/permission/not-a-directory error), retry against `fallback`.
- Prune oldest `.json` files in that subdir by mtime when count > `max_entries` (never deleting the just-written file).
- In `read_json`, check `<primary>/<subdir>/<tree_sha>.json` first, then `<fallback>/<subdir>/<tree_sha>.json`.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test --test config_and_git` and `cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/git.rs src/lib.rs tests/config_and_git.rs
git commit -m "feat(git): add repo queries with tree-sha state store"
```

---

### Task 3: Deterministic Config Sync and Structural JSON Merger

**Files:**
- Create: `src/sync/merge.rs`, `src/sync/render.rs`, `src/sync/mod.rs`
- Modify: `src/lib.rs` (export `pub mod sync;`, wire `Command::Sync`)
- Test: `tests/sync_tests.rs`

**Interfaces:**
- Consumes: `crate::config::*`, `crate::error::Result`
- Produces:
  - `pub struct SyncReport { pub written: Vec<PathBuf>, pub deleted: Vec<PathBuf>, pub drifted: Vec<PathBuf> }`
  - `ananas_shield::sync::run_sync(repo_root: &Path, check_only: bool) -> Result<SyncReport>`
  - `ananas_shield::sync::render::normalize_antigravity_globs(paths: &[String]) -> Vec<String>`
  - `ananas_shield::sync::merge::{merge_claude_settings, merge_gemini_settings, merge_antigravity_hooks, merge_mcp_config}` (all returning `Option<String>` — `None` means delete file because pruning left `{}`)

- [ ] **Step 1: Write failing tests in `tests/sync_tests.rs`**

Add `#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]`. Write tests asserting:
- `test_sync_generates_all_three_harnesses_deterministically`: full `.agents/shield.toml` (all 3 harnesses, `[instructions]`, `[governance].enabled = true`, `[hooks].session_start_compact = "Re-read plan"`, 3 rules: `glob` with `["*.md", "docs/**", "src/**/*.{ts,tsx}"]`, `always_on`, `model_decision`, `[worktree].include = [".env.local"]`):
  - Emits `AGENTS.md`, `CLAUDE.md` (`@AGENTS.md`), `.claude/settings.json` (`PreToolUse` `Bash`, `mcp__git-gate__push`, `Edit|Write|MultiEdit|NotebookEdit`; `PostToolUseFailure` `Edit|Write|MultiEdit|NotebookEdit`; `Stop`; `SessionStart` `matcher: "compact"`), `.claude/rules/docs.md` (`paths:` YAML list), `.claude/rules/core.md` (no frontmatter), omits `model_decision` from `.claude/rules/`, emits `.mcp.json`.
  - Emits `.agents/hooks.json` under `"ananas-shield"` (`PreToolUse` `run_command` for `no_stash`/`no_noverify`, `run_command|call_mcp_tool` for `verify_gate`, `edit_file|write_file|write_to_file|replace_file_content|multi_replace_file_content` for `governed_write`; flat `Stop`; flat `SessionStart`; no `governed_err`), `.agents/rules/{docs,core,db}.md` where `docs.md` has `globs: "*.md, **/docs/**, **/src/**/*.ts, **/src/**/*.tsx"` (workspace-relative prefixed with `**/`, braces expanded, bare `*.md` kept as-is), and `.agents/mcp_config.json`.
  - Emits `.gemini/settings.json` (`context.fileName`, `BeforeTool` `run_shell_command`/`mcp_git-gate_push`/`write_file|replace`, `AfterTool` `write_file|replace`, `AfterAgent`, `SessionStart`, `mcpServers.governance`).
  - Emits `.worktreeinclude`.
  - Assert zero `sandbox`, zero `permissions`, zero `bash -c`, zero hardcoded `/home/` paths in all generated files.
  - Assert re-running `run_sync(root, false)` produces byte-identical output and `run_sync(root, true)` reports empty `drifted`.
- `test_sync_structural_merge_preserves_unrelated_hooks_and_mcps` *(Review Focus #5)*: pre-seed `.claude/settings.json` with a custom `Bash` hook (`ha-skill-reinvoke.sh`) and top-level `env`, `.agents/hooks.json` with `"custom-lint"` hook, `.mcp.json` with `"git-gate"` and `"ha-mcp"` servers, `.gemini/settings.json` with string `"context": {"fileName": "CUSTOM.md"}` and `"git-gate"` MCP server. Run `sync` twice; assert all custom hooks, env, servers, and `"CUSTOM.md"` (promoted to `["CUSTOM.md", "AGENTS.md", "GEMINI.md"]`) survive untouched alongside `ananas-shield` entries with sorted keys.
- `test_sync_prunes_disabled_targets_non_destructively`: disable `governance`, `session_start_compact`, and remove a rule; assert `mcpServers.governance` is removed while `.mcp.json` keeps `"git-gate"`, empty `"hooks": {}` / `"mcpServers": {}` wrappers are stripped, `.agents/mcp_config.json` (which had ONLY `governance`) is deleted, stale generated rule with marker is deleted, hand-authored rule without marker in `.claude/rules/` is preserved.
- `test_sync_check_detects_drift_without_writing`: modify `.claude/settings.json`, run `run_sync(root, true)`, assert `drifted` contains `.claude/settings.json` and file on disk is unchanged.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test sync_tests`
Expected: FAIL (`sync` module missing).

- [ ] **Step 3: Implement `src/sync/merge.rs`, `src/sync/render.rs`, `src/sync/mod.rs`**

Implement:
- `merge.rs`: canonical recursive JSON value sorter (`BTreeMap<String, Value>`), managed-command predicate `cmd.starts_with("ananas-shield hook ")`, hook event array merger (strips managed handlers inside existing matcher groups, drops empty groups, appends freshly generated managed groups in stable order, omits empty event arrays and strips empty `"hooks": {}` / `"mcpServers": {}` wrappers), Antigravity top-level `"ananas-shield"` key replace/remove, Gemini `context.fileName` merge accepting string or array and ensuring `"AGENTS.md"` and `"GEMINI.md"`, `mcpServers.governance` replace/remove. Return `None` when final root object is empty.
- `render.rs`: Markdown/frontmatter renderers with generated marker `<!-- Generated by ananas-shield sync. Edit .agents/shield.toml instead. -->` (and `# Generated by ananas-shield sync. Edit .agents/shield.toml instead.` for `.worktreeinclude`), quoting YAML glob strings starting with `*` or `{`, `normalize_antigravity_globs` (expand single-level `{a,b}` braces, prefix patterns containing `/` and not starting with `**/` or `/` with `**/`, keep bare filename globs as-is), direct exec hook commands `ananas-shield hook <guard> --harness <harness>`. Emit `SessionStart` hooks only when `session_start_compact` is non-empty.
- `mod.rs`: plan desired writes + deletions (including scanning `.claude/rules/` and `.agents/rules/` for stale marker-bearing files and checking `.worktreeinclude`), apply or compare for `--check`.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test --test sync_tests` and `cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/sync/ src/lib.rs tests/sync_tests.rs
git commit -m "feat: add deterministic config sync with structural json merge"
```

---

### Task 4: Tree-SHA Verify Moment and Prose/Humanizer Stamp

**Files:**
- Create: `src/verify.rs`
- Modify: `src/lib.rs` (export `pub mod verify;`, wire `Command::Verify` and `Command::ReviewStamp`)
- Test: `tests/verify_tests.rs`

**Interfaces:**
- Consumes: `crate::config::ShieldConfig`, `crate::git::{GitRepo, StateStore, StampKind}`, `crate::error::{ShieldError, Result}`
- Produces:
  - `pub struct VerifyStamp { pub schema_version: u32, pub tree_sha: String, pub head_sha: String, pub verified_at: String, pub prose_gate_enabled: bool, pub prose_changed: bool, pub prose_files: Vec<String>, pub commands: Vec<String> }`
  - `pub struct ReviewStamp { pub schema_version: u32, pub tree_sha: String, pub verdict: String, pub recorded_at: String, pub reviewer: String }`
  - `ananas_shield::verify::run_verify(repo_root: &Path, base_override: Option<&str>, allow_dirty: bool) -> Result<VerifyStamp>`
  - `ananas_shield::verify::run_review_stamp(repo_root: &Path, verdict: Option<&str>, verdict_file: Option<&Path>, reviewer: &str) -> Result<ReviewStamp>`

- [ ] **Step 1: Write failing tests in `tests/verify_tests.rs`**

Add `#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]`. Write tests asserting:
- `test_verify_refuses_dirty_tracked_tree_unless_allow_dirty`: modify tracked file without committing; assert `run_verify(..., false)` returns `Err`, no stamp written; with `allow_dirty = true` stamp is written.
- `test_verify_runs_commands_and_writes_tree_sha_stamp`: configure two passing commands (`true`, `test -f README.md`) and a `README.md` change on a branch ahead of `main`; assert `VerifyStamp` written to `<common_dir>/agent-state/verify/<head_tree>.json` with `prose_gate_enabled == true`, `prose_changed == true`, `prose_files == ["README.md"]`.
- `test_verify_aborts_without_stamp_on_command_failure`: failing command returns `Err` and writes no stamp.
- `test_verify_prose_gate_opt_out`: `prose_gate = false` in `shield.toml` records `prose_gate_enabled == false`.
- `test_review_stamp_direct_and_verdict_file`: direct `--verdict pass` and `--verdict fail` write `review/<head_tree>.json`; verdict file containing `VERDICT: pass` + matching `TREE_SHA: <head_tree>` passes; mismatched `TREE_SHA` refuses; missing `VERDICT:` line refuses.
- `test_verify_and_review_stamp_fallback_on_unwritable_git_state` *(Review Focus #2)*: create a regular file at `<common_dir>/agent-state` (portable even under root), run `run_verify` and `run_review_stamp`, assert both write to `<worktree>/.tmp/agent-state/{verify,review}/<head_tree>.json`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test verify_tests`
Expected: FAIL (`verify` module missing).

- [ ] **Step 3: Implement `src/verify.rs`**

Implement `run_verify` (dirty check, sequential `sh -c <cmd>` with inherited stdio, `head_tree`/`head_sha` refusing unborn HEAD, `changed_files_since`, `globset` match against `prose_paths`, `jiff::Timestamp::now().to_string()`, `StateStore::write_json`) and `run_review_stamp` (regex parsing `(?im)^VERDICT:\s*(pass|fail)\s*$` and optional `(?im)^TREE_SHA:\s*([0-9a-f]{40})\s*$`, writing `ReviewStamp`).

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test --test verify_tests` and `cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/verify.rs src/lib.rs tests/verify_tests.rs
git commit -m "feat(verify): add tree-sha verify with review-stamp"
```

---

### Task 5: Shell Tokenizer and Cross-Harness Hook Adapter

**Files:**
- Create: `src/shell.rs`, `src/hook/guards.rs`, `src/hook/mod.rs`
- Modify: `src/lib.rs` (export `pub mod shell; pub mod hook;`, wire `Command::Hook`)
- Test: `tests/shell_and_guards.rs`

**Interfaces:**
- Consumes: `crate::config::{ShieldConfig, GovernanceConfig}`, `crate::git::{GitRepo, StateStore, StampKind}`, `crate::verify::{VerifyStamp, ReviewStamp}`, `crate::cli::{HookGuard, HarnessArg}`
- Produces:
  - `pub struct GitInvocation { pub subcommand: String, pub args: Vec<String> }`
  - `ananas_shield::shell::git_invocations(command: &str) -> Vec<GitInvocation>`
  - `ananas_shield::hook::handle_hook_str(guard: HookGuard, harness_override: Option<HarnessArg>, stdin_json: &str, process_cwd: &Path) -> String` (never panics; malformed JSON returns empty string)
  - `ananas_shield::hook::run_hook(guard: HookGuard, harness_override: Option<HarnessArg>) -> Result<()>`

- [ ] **Step 1: Write failing tests in `tests/shell_and_guards.rs`**

Add `#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]`. Write tests covering:
- **Ported `ha-skills/tests/test_no_git_stash.py` parity:** all 9 blocked forms (`git stash`, `git stash pop`, `git stash push -m wip`, `git stash apply stash@{0}`, `git -C /home/x/repo stash`, `git --git-dir=.git stash save`, `cd repo && git stash -q && pytest`, `sudo git stash`, `/usr/bin/git stash`) and all 8 allowed forms (`git status`, `git stash list`, `git stash drop`, `git stash show -p stash@{0}`, `git commit -m 'stash the old notes'`, `echo 'never git stash here'`, `git show HEAD:scripts/x.py > .tmp/x.py`, heredoc `<<'EOF'\nprint('git stash')\nEOF`, and `<<-EOF` with tab-indented closing tag).
- **`no_noverify` *(Review Focus #3)*:** blocks `git commit --no-verify`, `git commit -n -m x`, `git commit -an -m x`, `git commit -nm x`, `git push --no-verify`; allows `git commit -mnew`, `git commit --message=-n`, `git commit --message=foo -m bar`, `git commit -- -n`, `git commit -m "do not pass --no-verify or -n"`, `git commit -am "fix"`, `git push origin feat`.
- **`verify_gate`:** blocks `git push`, `git bundle create .tmp/push.bundle main`, Claude `mcp__git-gate__push`, Gemini `mcp_git-gate_push`, Antigravity `call_mcp_tool` (`ServerName: "git-gate"`, `ToolName: "push"`) when verify stamp missing or stale; allows `git bundle verify .tmp/push.bundle` and `git bundle list-heads .tmp/push.bundle`; blocks when `prose_changed == true` and review stamp is missing OR has `verdict == "fail"`; allows once both verify stamp and `review.verdict == "pass"` match `HEAD^{tree}` (including from fallback `.tmp/agent-state/`).
- **`stop_verify`:** allows immediately when `stop_hook_active == true` (Claude/Gemini) or `continuationActive == true` or `terminationReason != "NO_TOOL_CALL"` (Antigravity); allows on clean Q&A turn with 0 commits ahead of `main` (or unborn HEAD); blocks once when dirty tracked files exist, branch ahead of `main` lacks verify stamp, or prose review has `verdict == "fail"`; emits exact harness stop payload (`{"decision":"block"}` Claude, `{"decision":"deny"}` Gemini, `{"decision":"continue"}` Antigravity; allow emits empty on Claude, `{}` on Gemini, `{"decision":"allow"}` on Antigravity).
- **`governed_write` *(Review Focus #1)*:** runs with `process_cwd = repo/.agents` and stdin `cwd = repo` (simulating Antigravity!), denies native `Edit`/`Write`/`MultiEdit`/`NotebookEdit` (`notebook_path`) on Claude, `write_file`/`replace` on Gemini, `edit_file`/`write_file`/`write_to_file`/`replace_file_content`/`multi_replace_file_content` (`Path` & `TargetFile`) on Antigravity for governed paths with exact `get_docs(tier=...) -> get_file -> patch_file` hint (and read-only notice on `read_only = true` tiers); allows ungoverned paths.
- **`governed_err`:** Claude `PostToolUseFailure` and Gemini `AfterTool` (with error / read-only permission failure in `error`/`tool_response.error`) emit `hookSpecificOutput.additionalContext` for governed paths and stay silent on ungoverned paths or successful Gemini `AfterTool` (emitting `{}` on Gemini no-op).
- **`session_start`:** with `session_start_compact` configured and `process_cwd = repo/.agents`, stdin `cwd = repo`: Claude emits `hookSpecificOutput.additionalContext`, Gemini emits `hookSpecificOutput.additionalContext`, Antigravity emits strict protojson `{"injectSteps":[{"systemMessage":{"systemMessage":"..."}}]}`; when unset, emits empty/no-op `{}`.
- **Strict per-harness output & fail-open:** invalid JSON stdin returns empty output; Antigravity `PreToolUse` output contains ONLY `decision`/`reason` (never `additionalContext`) and emits `{"decision":"allow"}` on allow; Gemini `BeforeTool` allow emits `{"decision":"allow"}` and `AfterTool`/`AfterAgent` allow emits `{}`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test shell_and_guards`
Expected: FAIL (`shell` and `hook` modules missing).

- [ ] **Step 3: Implement `src/shell.rs`, `src/hook/guards.rs`, `src/hook/mod.rs`**

Implement:
- `shell.rs`: **linear line-by-line heredoc stripper** (no regex `\1` backreferences! Detects `<<` / `<<-`, optional whitespace, optional `'`/`"` around identifier tag, skips lines until a line matching `tag` with optional leading tabs for `<<-` or optional leading whitespace), POSIX quote/escape tokenizer (fallback to whitespace split on unbalanced quotes), splitting on shell separators (`&&`, `||`, `;`, `|`), matching `git` by last `/` segment, skipping global git flags (`-C`, `-c`, `--git-dir`, `--work-tree`, `--namespace`, `--exec-path` + arg, and `-*`), returning `GitInvocation`.
- In `guards.rs` for `no_noverify`: stop flag parsing after `--`; skip `--opt=val` without consuming next token; track value-taking flags (`-m`, `-F`, `-C`, `-c`, `-S`, `-u`, `--message`, `--file`, `--reuse-message`, `--reedit-message`, `--fixup`, `--squash`, `--author`, `--date`, `--cleanup`, `--untracked-files`, `--pathspec-from-file`); when scanning bundled short flags (`-an`, `-nm`, `-mnew`), stop immediately at the first value-taking char (`m`, `F`, `C`, `c`, `S`, `u`) so `-mnew` does not trigger on `n` while `-nm` triggers before `m`.
- In `guards.rs` for `verify_gate`: only match `git push` or `git bundle create` (not `git bundle verify`/`list-heads`), or MCP `("git-gate", "push")`; require `review_stamp.verdict == "pass"`.
- In `hook/mod.rs`: normalize all tool path/command keys (`command`/`CommandLine`, `file_path`/`path`/`notebook_path`/`Path`/`TargetFile`), detect harness (`--harness` > Antigravity camelCase `hookEventName`/`toolCall`/`conversationId` > Gemini `BeforeTool`/`AfterTool`/`AfterAgent` or `run_shell_command`/`mcp_*` single-underscore > Claude), resolve `cwd` from stdin `cwd` > `workspacePaths[0]` > `process_cwd`, emit exact per-harness JSON (`{"decision":"allow"}` on Antigravity `PreToolUse`/`Stop` allow and Gemini `BeforeTool` allow; `{}` on Gemini `AfterTool`/`AfterAgent`/`SessionStart` no-op; empty stdout on Claude allow).

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test --test shell_and_guards` and `cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/shell.rs src/hook/ src/lib.rs tests/shell_and_guards.rs
git commit -m "feat(hook): add cross-harness guard adapter"
```

---

### Task 6: Generalized Read-Before-Edit Governance Engine

**Files:**
- Create: `src/governance/gate.rs`, `src/governance/mod.rs`
- Modify: `src/lib.rs` (export `pub mod governance;`)
- Test: `tests/governance_tests.rs`

**Interfaces:**
- Consumes: `crate::config::{GovernanceConfig, TierConfig}`, `crate::error::{ShieldError, Result}`
- Produces:
  - `pub struct GovernanceGate`
  - `GovernanceGate::new(repo: PathBuf, config: GovernanceConfig, rotation_override: Option<u64>) -> Result<Self>`
  - `GovernanceGate::with_identity(repo: PathBuf, config: GovernanceConfig, salt: String, gate_id: String, rotation_seconds: u64) -> Result<Self>` (for deterministic unit tests)
  - `GovernanceGate::gate_id(&self) -> &str`
  - `GovernanceGate::get_docs(&self, tier: &str, now: Option<u64>) -> Result<String>`
  - `GovernanceGate::get_file(&self, path: &str, receipt_key: Option<&str>, now: Option<u64>) -> Result<String>`
  - `GovernanceGate::patch_file(&self, path: &str, old_string: &str, new_string: &str, edit_key: Option<&str>, now: Option<u64>) -> Result<String>`
  - `GovernanceGate::locate(&self, pattern: &str, under: &str) -> Result<Vec<String>>`
  - `GovernanceGate::find_files(&self, glob: &str) -> Result<Vec<String>>`

- [ ] **Step 1: Write failing tests in `tests/governance_tests.rs`**

Add `#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]`. Port all applicable invariants from `ha-skills/tests/test_governance_gate.py`:
- `test_key_rotation_and_previous_window_grace`: stable within bucket, rotates on next bucket, previous bucket accepted as grace (using `bucket.saturating_sub(1)`), bucket-2 rejected.
- `test_editing_governing_doc_invalidates_keys`: modifying a governing doc immediately kills outstanding `ReceiptKey` and `EditKey`.
- `test_receipt_and_edit_keys_not_interchangeable`: passing `ReceiptKey` to `patch_file` or `EditKey` to `get_file` fails.
- `test_get_file_and_patch_file_workflow_with_rolling_key`: `get_docs` -> `get_file` -> `patch_file` returns unified diff (`@@`, `+`, `-`) plus next `EditKey` valid for a second patch; external modification kills `EditKey`; key for file A does not unlock file B.
- `test_patch_file_exact_match_and_creation_rules`: absent `old_string` refused, ambiguous `old_string` (>1 match) refused, empty `old_string` on non-empty file refused, empty `old_string` creates new file and creates missing parent directories.
- `test_read_only_tier_allows_get_file_and_refuses_patch_file`: `read_only = true` serves `get_file` but refuses `patch_file`.
- `test_refusal_never_leaks_any_valid_key`: assert neither `I-HAVE-READ-THE-GOVERNING-DOCS` nor `I-HAVE-READ-THE-WHOLE-FILE` valid keys appear in any error message.
- `test_gate_id_diagnostics_distinguish_restart_from_stale_content`: key from gate B refused by gate A mentions restart (`minted by gate ...; this is gate ...`); stale key from gate A states process has not restarted and content moved; missing key still names `GATE_ID`.
- `test_unreadable_governing_doc_fails_open`: missing governing doc causes `get_docs` and `patch_file` to fail open with explicit warning.
- `test_safe_relpath_blocks_traversal_symlinks_and_dangling_symlinks` *(Review Focus #4)*: `../outside`, `/etc/passwd`, `missing/../../escape`, symlink to existing outside file, AND **dangling symlink** (`src/link -> <outside_dir>/new.txt`) are ALL refused on `get_file`, `patch_file`, `locate`, and `find_files`; creating `new_dir/new_file.txt` inside repo succeeds.
- `test_locate_paths_only_and_skips_ignored_dirs_and_dir_symlinks`: returns paths only (never matching lines), skips `.git`, `.tmp`, `__pycache__`, `.venv`, `node_modules`, `.pytest_cache`, `target`, does not follow directory symlinks, enforces 200-file cap, respects `under`.
- `test_find_files_matches_glob_and_blocks_escapes`: matches globs, skips ignored dirs and directory symlinks, refuses `..` and absolute globs.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test governance_tests`
Expected: FAIL (`governance` module missing).

- [ ] **Step 3: Implement `src/governance/gate.rs` and `src/governance/mod.rs`**

Implement `GovernanceGate`:
- Canonicalize `repo` in `new`/`with_identity`.
- Exact `ha-skills` prefixes (`I-HAVE-READ-THE-GOVERNING-DOCS-{GATE_ID}-{hmac[:8]}`, `I-HAVE-READ-THE-WHOLE-FILE-{GATE_ID}-{hmac[:8]}`), OS CSPRNG via `getrandom`, `hmac`/`sha2`, `bucket.saturating_sub(1)` for grace window.
- **`safe_relpath` (dangling-symlink & `..`-safe):**
  - Join relative path onto `self.repo`, lexically normalize `CurDir` and `ParentDir` (refusing if normalization climbs above root), then walk component-by-component from `self.repo` checking `std::fs::symlink_metadata`:
    - If a component is a symlink (even dangling!), resolve via `read_link` (bounded hop limit, e.g. 40) and re-validate that the target resolves inside `self.repo` before continuing.
    - If a component does not exist (`ErrorKind::NotFound`), verify all remaining tail components are strictly `Component::Normal` (no `ParentDir`, no `RootDir`, no `Prefix`) and append them to the canonicalized prefix, then verify final path `starts_with(&self.repo)`.
- `similar::TextDiff::from_lines` for 3-line unified diff.
- Directory walker in `locate` and `find_files` uses `symlink_metadata` / `file_type().is_symlink()` and never recurses into directory symlinks; skips `{".git", ".tmp", "__pycache__", ".venv", "node_modules", ".pytest_cache", "target"}`.

- [ ] **Step 4: Run tests and clippy**

Run: `cargo test --test governance_tests` and `cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/governance/ src/lib.rs tests/governance_tests.rs
git commit -m "feat: add generalized read-before-edit governance gate"
```

---

### Task 7: Stdio JSON-RPC 2.0 Governance MCP Server

**Files:**
- Create: `src/governance/mcp.rs`
- Modify: `src/governance/mod.rs` (export `pub mod mcp;`)
- Modify: `src/lib.rs` (wire `Command::GovernanceMcp`)
- Modify: `tests/governance_tests.rs`

**Interfaces:**
- Consumes: `crate::governance::gate::GovernanceGate`, `crate::config::GovernanceConfig`, `crate::git::GitRepo`, `crate::error::Result`
- Produces:
  - `ananas_shield::governance::mcp::serve_stdio<R: BufRead, W: Write>(gate: &GovernanceGate, reader: R, writer: W) -> Result<()>`
  - `ananas_shield::governance::mcp::run_governance_mcp(root_override: Option<&Path>) -> Result<()>`

- [ ] **Step 1: Write failing MCP stdio integration tests in `tests/governance_tests.rs`**

Write tests feeding newline-delimited JSON-RPC 2.0 requests into `serve_stdio`:
- `test_mcp_initialize_and_tools_list`: `initialize` returns protocol version, server info (`name: "governance"`), and `capabilities.tools`; `notifications/initialized` and any other notification without `id` emit no response; blank lines are ignored without error; `ping` returns `{}` preserving string or integer `id`; `tools/list` returns exactly 5 tools with exact parameter names: `get_docs(tier)`, `get_file(path, ReceiptKey?)`, `patch_file(path, old_string, new_string, EditKey?)`, `locate(pattern, under?)`, `find_files(glob)`.
- `test_mcp_full_governed_edit_roundtrip`: `tools/call` `get_docs` -> extract `ReceiptKey` -> `get_file` -> extract `EditKey` -> `patch_file` -> verify file modified and diff returned; `locate` and `find_files` return path lists.
- `test_mcp_gate_error_returns_refused_without_crashing`: calling `patch_file` without key returns `isError: true` + `REFUSED: ...` and server stays alive for subsequent requests; invalid JSON returns JSON-RPC `-32700` parse error; unknown method returns `-32601`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test governance_tests`
Expected: FAIL (`mcp` module missing).

- [ ] **Step 3: Implement `src/governance/mcp.rs` and wire `Command::GovernanceMcp`**

Implement synchronous newline-delimited JSON-RPC 2.0 loop:
- Ignore blank/whitespace-only lines.
- Parse request; keep `id` as `Option<serde_json::Value>`. Ignore ALL notifications (`id.is_none()`).
- Handle `initialize` (echoing client `protocolVersion` or `"2025-03-26"`), `ping`, `tools/list`, `tools/call`.
- Explicitly call `writer.flush()?` after EVERY JSON-RPC response line (Rust piped stdout is block-buffered).
- Format `ShieldError::Gate` as `{"content":[{"type":"text","text":"REFUSED: ..."}],"isError":true}`.
- In `run_governance_mcp`: resolve root from `--root` > `GOVERNANCE_ROOT` env > `GitRepo::discover(cwd).map(|r| r.toplevel)` > `cwd`, and rotation from `GOVERNANCE_ROTATION_SECONDS` env > `governance.toml` > `3600`.

- [ ] **Step 4: Run full Rust test suite and clippy**

Run: `cargo test` and `cargo clippy --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/governance/mcp.rs src/governance/mod.rs src/lib.rs tests/governance_tests.rs
git commit -m "feat: add stdio json-rpc governance mcp server"
```

---

### Task 8: CI/Release Plumbing, Self-Dogfooding, and GitHub Bootstrap

**Files:**
- Create: `.github/dependabot.yml`, `.github/release-drafter.yml`
- Create: `.github/workflows/pr-checks.yml`, `.github/workflows/lint-pr.yml`, `.github/workflows/auto-draft-pr.yml`, `.github/workflows/release-drafter.yml`, `.github/workflows/ci.yml`, `.github/workflows/release-binary.yml`
- Create: `.agents/shield.toml`, `.agents/governance.toml`, `.agents/AGENTS.base.md`, `README.md`
- Generated by `sync`: `AGENTS.md`, `CLAUDE.md`, `.claude/settings.json`, `.mcp.json`, `.agents/hooks.json`, `.agents/mcp_config.json`, `.gemini/settings.json`
- Scratch for `git-gate`: `.tmp/ruleset.json`, `.tmp/actions-policy.json`, `.tmp/main.bundle`

**Interfaces:**
- Consumes: `ananas-shield` binary (`sync`, `sync --check`, `verify`), `PineappleEmperor/release-flow` `v1.2.1` (`5adc8b70597709d59e388266c2b9023b8e421d18`), `git-gate` `repo_setup`

- [ ] **Step 1: Add `release-flow` consumer files, `ci.yml`, and `release-binary.yml`**

Create:
- 4 caller workflows pinned to `PineappleEmperor/release-flow/.github/workflows/<name>.yml@5adc8b70597709d59e388266c2b9023b8e421d18 # v1.2.1` (exact caller shapes from `release-flow/README.md`).
- `.github/release-drafter.yml` copied verbatim from `release-flow`.
- `.github/dependabot.yml` with `github-actions` (cooldown excluding `PineappleEmperor/*`) and `cargo` ecosystems, `commit-message: { prefix: chore }`.
- `.github/workflows/ci.yml`: triggers on `pull_request:` and `push: { branches: [main] }` with **no `paths:` filter** (so required check `CI` always reports), job `name: CI`, `actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1` (`persist-credentials: false`), `rustup` minimal stable (`rustfmt`, `clippy`), `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo run -- sync --check`.
- `.github/workflows/release-binary.yml`: triggered on `release: [published]`, `permissions: { contents: write }`, checkout pinned `actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1` (`persist-credentials: false`, `ref: ${{ github.event.release.tag_name }}`), installs `musl-tools` + `x86_64-unknown-linux-musl`, builds `--release --target x86_64-unknown-linux-musl`, copies to `ananas-shield-x86_64-unknown-linux-musl`, verifies static linkage via `file ananas-shield-x86_64-unknown-linux-musl | grep -q "statically linked"` (NOT `ldd`, which exits 1 on static binaries), writes `SHA256SUMS` via `sha256sum`, and uploads both via `gh release upload "${{ github.event.release.tag_name }}" ananas-shield-x86_64-unknown-linux-musl SHA256SUMS --clobber` with `GH_TOKEN: ${{ github.token }}` (leaving release body untouched for `release-drafter.yml`).

- [ ] **Step 2: Add self-dogfooding manifests, `README.md`, and run `sync`**

Create:
- `.agents/shield.toml` (all 3 harnesses, `[instructions]` pointing to `.agents/AGENTS.base.md`, `[verify]` running `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo run -- sync --check`, `[governance].enabled = true`).
- `.agents/governance.toml` where governing docs govern themselves (e.g. `AGENTS.md` / `.agents/AGENTS.base.md` and `README.md` governed by themselves; `.agents/governance.toml` and `.agents/shield.toml` governed by `AGENTS.md`; `.github/workflows/**` governed by `README.md`; `src/**` governed by `AGENTS.md`).
- `.agents/AGENTS.base.md` (concise project rules; never instructing `git worktree add` or `EnterWorktree`) and concise `README.md`.
Run: `cargo run -- sync`
Expected: generates `AGENTS.md`, `CLAUDE.md`, `.claude/settings.json`, `.mcp.json`, `.agents/hooks.json`, `.agents/mcp_config.json`, `.gemini/settings.json`.

- [ ] **Step 3: Run full verification suite**

Run sequentially:
- `cargo fmt --all --check`
- `cargo clippy --all-targets -- -D warnings`
- `cargo test`
- `cargo run -- sync --check`
Expected: all pass with 0 errors and 0 warnings.

- [ ] **Step 4: Commit and run `ananas-shield verify`**

Split CI plumbing and self-dogfooding into separate subject-only commits (satisfying `.githooks/commit-msg`):
```bash
git add .github/
git commit -m "ci: add release-flow callers with static musl release"
git add .agents/ AGENTS.md CLAUDE.md .claude/settings.json .mcp.json .gemini/settings.json README.md
git commit -m "chore: configure self-dogfooding harness files"
```
Run: `cargo run -- verify`
Expected: all configured verify commands pass and stamp is written (note prose changed; review `README.md` / docs and record `cargo run -- review-stamp --verdict pass --reviewer humanizer`).

- [ ] **Step 5: Prepare `git-gate` `repo_setup` bundle, ruleset, and Actions policy (main session)**

Write:
- `/home/juicebox/git/ananas-shield/.tmp/ruleset.json` (`Protect main`, `~DEFAULT_BRANCH`, `deletion`, `non_fast_forward`, `required_status_checks`: `pr / CC labelling`, `pr / CC label validation`, `lint / CC title validation`, `CI`, `bypass_actors: []`, `enforcement: "active"`).
- `/home/juicebox/git/ananas-shield/.tmp/actions-policy.json` (`enforcement: "active"`, `conditions.workflow_path.include: [".github/workflows/pr-checks.yml", ".github/workflows/lint-pr.yml"]`, `exclude: []`, `rules: [{"type": "restrict_action_events", "parameters": {"allowed_events": ["pull_request_target"]}}]`).
Run: `git bundle create /home/juicebox/git/ananas-shield/.tmp/main.bundle main`
Call `git-gate` `repo_setup` with `repo: "PineappleEmperor/ananas-shield"`, description, topics, `ruleset_file`, `policy_file`, `bundle`, `secrets: ["RELEASE_TOKEN"]`, and hand the returned `gitgatesetup <id>` command to the user.
