# Step Spec and Design-Review Stamp Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add opt-in cross-harness step specs (0–15 core + project addendum), structural/invariant checking, pre-build design-review stamps, post-build spec-review stamps, and pre-commit/verify/push enforcement to `ananas-shield`.

**Architecture:** Introduce a dedicated `src/spec.rs` module for template rendering, spec scaffolding (`spec-init`), markdown validation (`spec-check`), and design/spec-review stamping (`design-stamp`, `spec-review-stamp`), backed by `[spec]` in `src/config.rs`, new `StampKind` variants in `src/git.rs`, template + `spec_gate` hook emission in `src/sync/`, and enforcement in `src/verify.rs` and `src/hook/guards.rs`.

**Tech Stack:** Rust 2024 (`unsafe_code = "forbid"`, no `unwrap`/`expect`/`panic`/`todo`/`unimplemented`), `clap`, `serde`/`serde_json`/`toml`, `globset`, `sha2`, `regex`, `jiff`.

**Spec:** `docs/superpowers/specs/2026-12-19-step-spec-design-review-design.md`

## Global Constraints

- `SCHEMA_VERSION` stays `1`; `VerifyStamp` additions use `#[serde(default)]`.
- Deterministic LF-only output; no timestamps or host paths in synced files.
- Generated hooks stay direct exec (`ananas-shield hook <guard> --harness <name>`).
- Scratch files in `.tmp/`, never `/tmp`.
- All path inputs confined inside canonical repo root; no symlink escapes.

## Review Focus

1. Spec-only commits/turns must NOT be blocked by `spec_gate`, `verify`, or `stop_verify` before design review.
2. Editing a spec file after `design-stamp` must invalidate the stamp; `verify` and `verify_gate` must hash git blobs, not the working tree.
3. Touching an `always_require_paths` file with `mode: small` (or no spec) must be denied by `spec_gate`, `verify`, and `spec-check --changed`.
4. Spec files and `.agents/step-spec-template.md` must never trigger `prose_gate`, and `SpecReviewStamp` must never collide with `ReviewStamp`.
5. Malformed `.agents/shield.toml` must fail closed in `stop_verify` and `check_tree_stamps`, and `.tmp/` fallback must not override a readable stamp in writable primary `.git/agent-state/`.

---

### Task 1: `[spec]` Configuration and `StateStore` / `GitRepo` Primitives

**Files:**
- Modify: `src/config.rs`
- Modify: `src/git.rs`
- Test: `tests/config_and_git.rs`

**Interfaces:**
- Produces in `src/config.rs`:
  - `pub struct SpecConfig { pub enabled: bool, pub addendum_source: Option<String>, pub addendum_content: Option<String>, pub spec_paths: Vec<String>, pub always_require_paths: Vec<String>, pub test_paths: Vec<String>, pub check_invariant_tests: bool }`
  - `HooksConfig::spec_gate: Option<bool>` + `HooksConfig::effective_spec_gate(&self, spec_enabled: bool) -> bool`
  - `ShieldConfig::spec: SpecConfig`
- Produces in `src/git.rs`:
  - `StampKind::Design` (`"design"`, cap 128), `StampKind::SpecReview` (`"spec-review"`, cap 32)
  - `GitRepo::changed_files_filtered(&self, base_ref: Option<&str>, default_base: &str, diff_filter: Option<&str>) -> Result<Vec<String>>`
  - `GitRepo::staged_files(&self) -> Result<Vec<String>>`
  - `GitRepo::blob_bytes(&self, rev: &str, rel_path: &str) -> Result<Option<Vec<u8>>>`
  - `GitRepo::tracked_files(&self) -> Result<Vec<String>>`

- [ ] **Step 1:** Add failing tests in `tests/config_and_git.rs` for `[spec]` defaults/validation, `StampKind::Design` + `StampKind::SpecReview`, writable-primary precedence over `.tmp/` fallback, `changed_files_filtered`, `staged_files`, and `blob_bytes`.
- [ ] **Step 2:** Run `cargo test --test config_and_git` and confirm failure.
- [ ] **Step 3:** Implement `SpecConfig`, `HooksConfig::spec_gate`, `GitRepo` helpers, and `StateStore` updates.
- [ ] **Step 4:** Run `cargo test --test config_and_git` and confirm pass.

---

### Task 2: Step-Spec Core, `spec-init`, `spec-check`, `design-stamp`, `spec-review-stamp`

**Files:**
- Create: `src/spec.rs`
- Modify: `src/lib.rs`, `src/cli.rs`
- Test: `tests/spec_tests.rs`

**Interfaces:**
- Consumes: `ShieldConfig`, `SpecConfig`, `GitRepo`, `StateStore`, `StampKind`, `crate::path::{ensure_no_symlinks_under, resolve_path_to_repo}`.
- Produces in `src/spec.rs`:
  - `pub const STEP_SPEC_TEMPLATE_PATH: &str = ".agents/step-spec-template.md";`
  - `pub struct SpecBinding { pub path: String, pub sha256: String, pub mode: SpecMode }`
  - `pub struct DesignStamp { pub schema_version: u32, pub spec_path: String, pub spec_sha256: String, pub verdict: String, pub model: String, pub reviewer: String, pub recorded_at: String }`
  - `pub struct SpecReviewStamp { pub schema_version: u32, pub tree_sha: String, pub specs: Vec<SpecBinding>, pub verdict: String, pub reviewer: String, pub recorded_at: String }`
  - `pub fn render_step_spec_template(addendum: Option<&str>) -> String`
  - `pub fn run_spec_init(repo_root: &Path, path: &Path, small_reason: Option<&str>) -> Result<PathBuf>`
  - `pub fn check_spec_content(rel_path: &str, content: &str) -> Result<ParsedSpec>`
  - `pub fn run_spec_check(repo_root: &Path, path: &Path, verify_tests: bool) -> Result<ParsedSpec>`
  - `pub fn run_spec_check_changed(repo_root: &Path, base_override: Option<&str>, verify_tests: bool) -> Result<Vec<SpecBinding>>`
  - `pub fn run_design_stamp(repo_root: &Path, spec_path: &Path, verdict: Option<&str>, verdict_file: Option<&Path>, model: Option<&str>, reviewer: &str) -> Result<DesignStamp>`
  - `pub fn run_spec_review_stamp(repo_root: &Path, verdict: Option<&str>, verdict_file: Option<&Path>, reviewer: &str, base_override: Option<&str>) -> Result<SpecReviewStamp>`
  - `pub fn spec_sha256(bytes: &[u8]) -> String`

- [ ] **Step 1:** Write failing unit and integration tests in `tests/spec_tests.rs` covering `spec-init` (full, small, overwrite refusal, path confinement), `spec-check` (headings, code fences, HTML comment stripping, mandatory `n/a:` rejection, STRIDE check, CRLF rejection, `--verify-tests`, `--changed` stateless CI mode, `always_require_paths` forbidding `small`), `design-stamp`, and `spec-review-stamp`.
- [ ] **Step 2:** Run `cargo test --test spec_tests` and confirm failure.
- [ ] **Step 3:** Implement `src/spec.rs` and wire CLI commands in `src/cli.rs` and `src/lib.rs`.
- [ ] **Step 4:** Run `cargo test --test spec_tests` and confirm pass.

---

### Task 3: `sync` Template Rendering & `spec_gate` Hook Emission

**Files:**
- Modify: `src/sync/mod.rs`, `src/sync/render.rs`, `src/sync/merge.rs`
- Test: `tests/sync_tests.rs`

**Interfaces:**
- Consumes: `crate::spec::{STEP_SPEC_TEMPLATE_PATH, render_step_spec_template}`, `ShieldConfig::spec`, `HooksConfig::effective_spec_gate`.
- Produces: Deterministic `.agents/step-spec-template.md` generation/cleanup and `spec_gate` hook registration in Claude, Gemini, and Antigravity configs.

- [ ] **Step 1:** Add failing tests in `tests/sync_tests.rs` for rendering `.agents/step-spec-template.md` with/without addendum, deleting it when `[spec].enabled = false`, rejecting escaping `addendum_source` symlinks, and emitting `spec_gate` hook when `spec.enabled = true`.
- [ ] **Step 2:** Run `cargo test --test sync_tests` and confirm failure.
- [ ] **Step 3:** Implement `sync` template planning and `spec_gate` hook emission.
- [ ] **Step 4:** Run `cargo test --test sync_tests` and confirm pass.

---

### Task 4: `verify`, `spec_gate`, `verify_gate`, and `stop_verify` Enforcement

**Files:**
- Modify: `src/verify.rs`, `src/hook/guards.rs`
- Test: `tests/verify_tests.rs`, `tests/shell_and_guards.rs`

**Interfaces:**
- Consumes: `crate::spec::*`, `GitRepo`, `StateStore`, `ShieldConfig`.
- Produces:
  - Additive `VerifyStamp` fields (`spec_enabled`, `non_spec_changed`, `specs`).
  - `HookGuard::SpecGate` evaluation in `src/hook/guards.rs`.
  - Fail-closed config checks in `eval_stop_verify` and `check_tree_stamps`.

- [ ] **Step 1:** Add failing tests in `tests/verify_tests.rs` and `tests/shell_and_guards.rs` covering all 5 Review Focus items (spec-only commit/stop allowed, build commit blocked by `spec_gate` without `design-stamp`, post-stamp spec edit invalidates stamp, `always_require_paths` forbids `small`, prose-gate exclusion, `SpecReviewStamp` isolation, malformed `shield.toml` fails closed).
- [ ] **Step 2:** Run `cargo test --test verify_tests` and `cargo test --test shell_and_guards` and confirm failure.
- [ ] **Step 3:** Implement `verify` and `guards` enforcement.
- [ ] **Step 4:** Run full `cargo test` and confirm pass.

---

### Task 5: Docs, Full Verification, Reviews, and Push

**Files:**
- Modify: `README.md`, `.agents/governance.toml`

- [ ] **Step 1:** Document `[spec]`, `spec-init`, `spec-check`, `design-stamp`, `spec-review-stamp`, and `spec_gate` in `README.md`.
- [ ] **Step 2:** Run `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo run -- sync --check`.
- [ ] **Step 3:** Run fresh code/security/prose review agents on the branch diff and address findings.
- [ ] **Step 4:** Commit cleanly, run `cargo run -- verify` and `cargo run -- review-stamp`, bundle and push via `git-gate`.
