# Step Spec and Design-Review Stamp Design

Date: 2026-12-19
Repository: `PineappleEmperor/ananas-shield`

## Purpose

Catch security, trust-boundary, and lifecycle faults before build code is written across Claude Code, Gemini CLI, Antigravity, and CI. Projects opt in via `.agents/shield.toml`, combine the shared 0–15 step-spec core with a project-specific addendum, validate specs deterministically, require a pre-build design-review stamp before build commits, and require a post-build spec-review stamp before push/merge.

## Goals, Non-Goals, Anti-Goals

- **Goals:**
  - Embed the canonical 0–15 step-spec core (with small-step mode) in `ananas-shield`, paired with an optional per-project addendum declared in `.agents/shield.toml`.
  - Render `.agents/step-spec-template.md` deterministically via `ananas-shield sync` (deleted when `[spec].enabled = false`).
  - Provide `spec-init`, `spec-check` (pre-build, post-build `--verify-tests`, and stateless CI `--changed --base`), `design-stamp`, and `spec-review-stamp`.
  - Enforce `design-stamp` before build commits via a `spec_gate` PreToolUse hook and in `verify`, and enforce `design-stamp` + `spec-review-stamp` in `verify_gate` and `stop_verify`.
  - Exclude specs and `.agents/step-spec-template.md` from `prose_gate` so `humanizer` never rewrites specs or invalidates `spec_sha256`.
  - Keep `SCHEMA_VERSION = 1` across `ShieldConfig`, `VerifyStamp`, and `ReviewStamp` via additive `#[serde(default)]` fields.
- **Non-Goals (deferred to v2):**
  - Language-specific "non-test lines changed" heuristics (`require_above_lines`) — inline Rust `#[cfg(test)]` breaks path-based line counts and LOC misses 1-line security regressions.
  - Exposing the template via `governance-mcp` MCP resources (`.agents/step-spec-template.md` works even when `[governance]` is disabled and across all harnesses).
  - Multi-step specs embedded inside Baton's checkbox plans (`docs/plans/**/*.md`).
- **Anti-Goals:**
  - Never deadlock spec-only commits/turns before design review (`stop_verify` and `spec_gate` allow spec-only work).
  - Never collide with `prose_gate`'s `review/<tree_sha>.json` or Baton's `docs/plans/**/*.md` checkbox watcher.
  - Never fail open in `stop_verify` or `check_tree_stamps` when `.agents/shield.toml` is malformed.

## Approaches Considered

1. **Advisory template + manual check:** Simple, zero friction, but violates "enforced, never advised" and fails under context pressure.
2. **Git `pre-commit` hook blocking commits:** Conflicts with `release-flow` owning `.githooks/` and behaves differently across harnesses and CI.
3. **Opt-in `[spec]` config + `sync` template + separate stamps + `spec_gate`/`verify`/`verify_gate`/`stop_verify` + stateless CI `spec-check --changed` (Chosen):** Uses `ananas-shield`'s existing cross-harness hook, `StateStore`, and `verify` architecture; works in CI without untracked `agent-state/`; avoids deadlocks on spec-only turns and prose-gate collisions.

## Design Summary

### 1. Configuration (`.agents/shield.toml`)

```toml
[spec]
enabled = false                         # opt-in per repo
addendum_source = ".agents/spec-addendum.md"  # optional; mutually exclusive with addendum_content
# addendum_content = "..."
spec_paths = ["docs/specs/**/*.md"]     # separate from Baton's docs/plans/**/*.md
always_require_paths = []               # globs that always require a full spec (forbids mode: small)
test_paths = []                         # globs scanned by --verify-tests
check_invariant_tests = false           # post-build check in verify

[hooks]
spec_gate = true                        # defaults to spec.enabled
```

- Validate that `addendum_source` and `addendum_content` are mutually exclusive (at most one); `addendum_source` is validated with `validate_relative_path` + repo-confined symlink check.
- Validate all globs in `spec_paths`, `always_require_paths`, and `test_paths` with `validate_glob`.

### 2. Canonical Spec Format & `spec-init` / `spec-check`

- `ananas-shield sync` renders core (sections 0–15) + optional project addendum to `.agents/step-spec-template.md` with `MARKDOWN_MARKER` when `spec.enabled = true`, and removes it via `plan_delete_if_marked` when `false`.
- `ananas-shield spec-init <path> [--small "<why>"] [--root <dir>]`:
  - Repo-confined, refuses symlinks, refuses to overwrite (`create_new(true)`), validates `<path>` matches `spec_paths` when `[spec].enabled = true`.
  - Writes YAML frontmatter (`mode: full` or `mode: small` + `small_reason: "..."`) and ATX headings `## 0. Purpose` .. `## 15. Review focus` (or `0, 1, 2, 6, 12, 14` for `small`) with HTML comment prompts (`<!-- ... -->`).
- `ananas-shield spec-check <path> [--verify-tests] [--root <dir>]` and `ananas-shield spec-check --changed [--base <ref>] [--verify-tests] [--root <dir>]`:
  - Rejects CRLF (LF-only) and files > 1 MiB.
  - Parses YAML frontmatter (`mode: full | small`; `small` requires non-empty `small_reason`).
  - Parses `## N.` headings with a fenced-code-block-aware scanner (` ``` ` / `~~~`), stripping HTML comments before emptiness checks.
  - Mandatory sections (`0, 1, 2, 6, 12, 14`) must be present, non-empty, and must NOT be `n/a:`.
  - In `full` mode, remaining sections (`3, 4, 5, 7, 8, 9, 10, 11, 13, 15`) must be present and either non-empty or `n/a: <non-empty reason>`.
  - When `## 5.` is not `n/a:`, checks all 6 STRIDE keywords (`spoofing`, `tampering`, `repudiation`, `information disclosure`, `denial of service`, `elevation of privilege`, case-insensitive).
  - Section 15 holds review focus only (sign-off metadata lives in `design-stamp` JSON so stamping never mutates `spec_sha256`).
  - `--verify-tests` (post-build only): extracts ``test: `<pattern>` `` markers from `## 6.` and verifies each pattern appears in at least one tracked file matching `test_paths` (excluding spec files).
  - `--changed`: stateless CI check — requires base ref to resolve (fails closed on shallow clones without base ref), checks all added/modified/copied/renamed specs (`--diff-filter=AMCR`), and fails if any changed file matches `always_require_paths` without a `mode: full` spec.

### 3. Stamps & `StateStore` Hardening

- `StampKind::Design` (`agent-state/design/<spec_sha256>.json`, retention 128):
  - Written by `ananas-shield design-stamp <spec> (--verdict <pass|fail> --model <name> | --verdict-file <path> [--model <name>]) [--reviewer <name>] [--root <dir>]`.
  - Runs pre-build `spec-check` first (fail-closed).
  - `--verdict-file` requires `VERDICT: pass|fail`, `SPEC_SHA256: <64-hex>` matching the file, and `MODEL: <non-empty>` (unless `--model` is supplied; rejects conflicts/duplicates).
- `StampKind::SpecReview` (`agent-state/spec-review/<tree_sha>.json`, retention 32):
  - Written by `ananas-shield spec-review-stamp (--verdict <pass|fail> | --verdict-file <path>) [--reviewer <name>] [--base <ref>] [--root <dir>]`.
  - Bound to `(tree_sha, specs: Vec<SpecBinding>)` hashed from `HEAD` git blobs (`git cat-file blob HEAD:<path>`).
  - Completely separate from `StampKind::Review` (`review/<tree_sha>.json`).
- `StateStore::read_json` fix: when the primary directory is writable and already holds a readable stamp, do not let `.tmp/` override it by mtime; `.tmp/` fallback wins by mtime only when primary is read-only/unwritable or missing.

### 4. Enforcement (`spec_gate`, `verify`, `verify_gate`, `stop_verify`)

- **`spec_gate` (PreToolUse hook on shell tools when `spec.enabled`):**
  - Triggers on `git commit` (using `detailed_git_invocations`).
  - Inspects staged files (`git diff --cached --name-only`) combined with branch changes (`<base>...HEAD`).
  - If only spec files are staged/changed: **Allow** (lets spec commits land before design review).
  - If non-spec files are staged/changed AND (at least one spec is touched OR any file matches `always_require_paths`):
    - Requires a valid spec (and `mode: full` if `always_require_paths` matched) with a passing `DesignStamp` for its current SHA-256; otherwise **Deny**.
- **`verify`:**
  - Excludes `.agents/step-spec-template.md` and `spec_paths` from `prose_files` when `spec.enabled = true`.
  - Resolves touched specs (`--diff-filter=AMCR`) from `HEAD` git blobs and records `spec_enabled`, `non_spec_changed`, and `specs: Vec<SpecBinding>` in `VerifyStamp`.
  - Runs pre-build `spec-check` on touched specs. When `non_spec_changed` is true and (specs exist OR `always_require_paths` matched): requires `mode: full` if `always_require_paths` matched, runs `--verify-tests` if `check_invariant_tests = true`, and requires passing `DesignStamp` for every spec.
- **`verify_gate` & `stop_verify`:**
  - Fail closed when `.agents/shield.toml` exists but fails to parse.
  - When `cfg.spec.enabled`: require `stamp.spec_enabled == true`; if `stamp.non_spec_changed && !stamp.specs.is_empty()`, require both passing `DesignStamp` for each spec blob AND a passing `SpecReviewStamp` matching `(tree_sha, stamp.specs)`.
  - Spec-only commits (`!stamp.non_spec_changed`) do not require `design-stamp` or `spec-review-stamp` to stop or verify.
