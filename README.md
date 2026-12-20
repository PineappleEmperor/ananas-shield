# ananas-shield

Single static Rust (`x86_64-unknown-linux-musl`) binary providing cross-harness agent guardrails and read-before-edit governance for Claude Code, Gemini CLI, and Antigravity.

## Ownership boundaries

`ananas-shield` owns the repo-agnostic agent-harness layer:

- Deterministic generation and structural merge of per-harness configs, instructions, rules, hooks, and MCP configs from `.agents/shield.toml`.
- Cross-harness deterministic hook guards (`no_stash`, `no_noverify`, `spec_gate`, `verify_gate`, `stop_verify`, `governed_write`, `governed_err`, and optional `session_start`).
- `HEAD^{tree}`-bound verification, prose-review, and spec-review stamps, plus content-bound step-spec design-review stamps.
- Language-agnostic stdio MCP read-before-edit governance driven by `.agents/governance.toml`.

Sibling repositories own everything outside that layer:

- `release-flow`: `.githooks/commit-msg` and reusable PR/release workflows (`pr-checks`, `lint-pr`, `auto-draft-pr`, `release-drafter`).
- `ha-integration-ci`: Home Assistant validation/audit/release workflows, `prek` CI, and `.githooks/pre-commit`.
- `git-gate`: GitHub access boundary (`push`, `pr_write`, `pr_merge`, handover rules).
- `baton`: Dashboard, sandbox enforcement (including `sbx`), trust gate, `baton-hook`, worktree lifecycle, and plan watching (`docs/plans/**/*.md`).
- `ha-skills`: Home Assistant-specific skills, references, and rules.

Python AST function slicing (`get_function`) is out of scope for v1 so `governance-mcp` stays language-agnostic.

## Installation

Download `ananas-shield-x86_64-unknown-linux-musl` and `SHA256SUMS` from a GitHub Release, verify the checksum, and place the binary on `PATH`:

```bash
sha256sum -c SHA256SUMS
install -m 0755 ananas-shield-x86_64-unknown-linux-musl ~/.local/bin/ananas-shield
```

Or install from a local checkout:

```bash
cargo install --path . --root ~/.local --locked
```

## Subcommands

- `ananas-shield --version`: Prints the binary version.
- `ananas-shield sync [--check] [--root <dir>]`: Renders and structurally merges managed harness files from `.agents/shield.toml`. Preserves unrelated keys, hooks, and MCP servers in existing JSON files; `--check` reports drift without writing.
- `ananas-shield hook <guard> [--harness <claude|gemini|antigravity>]`: Reads hook JSON on stdin and enforces `no_stash`, `no_noverify`, `spec_gate`, `verify_gate`, `stop_verify`, `governed_write`, `governed_err`, or `session_start`. Auto-detects the harness when `--harness` is omitted.
- `ananas-shield verify [--base <ref>] [--allow-dirty] [--root <dir>]`: Runs `[verify].commands`, checks changed paths against `[verify].prose_paths`, validates step specs and design stamps when `[spec].enabled = true`, and writes `verify/<tree_sha>.json` atomically. Refuses uncommitted tracked changes unless `--allow-dirty` is passed (dirty stamps are not accepted by `verify_gate` or `stop_verify`).
- `ananas-shield review-stamp (--verdict <pass|fail> | --verdict-file <path>) [--reviewer <name>] [--root <dir>]`: Records `review/<tree_sha>.json` bound to `HEAD^{tree}` (default reviewer: `humanizer`). `--verdict-file` reads a `VERDICT: pass|fail` line and optional `TREE_SHA:` line.
- `ananas-shield spec-init <path> [--small <why>] [--root <dir>]`: Scaffolds a new step spec file with YAML frontmatter and canonical `## 0.`..`## 15.` headings (or sections `0, 1, 2, 6, 12, 14` in small mode). Refuses to overwrite existing files.
- `ananas-shield spec-check (<path> | --changed [--base <ref>]) [--verify-tests] [--root <dir>]`: Validates step-spec structure, LF endings, mandatory sections, and STRIDE coverage. `--verify-tests` checks section 6 `test:` markers against `spec.test_paths`; `--changed` runs stateless CI validation from git without reading `agent-state/`.
- `ananas-shield design-stamp <spec> (--verdict <pass|fail> --model <name> | --verdict-file <path> [--model <name>]) [--reviewer <name>] [--root <dir>]`: Runs pre-build `spec-check` and records `design/<spec_sha256>.json` bound to the spec file's SHA-256 hash (default reviewer: `design-reviewer`). `--verdict-file` requires `VERDICT:` and `SPEC_SHA256:` lines, plus `MODEL:` unless `--model` is passed.
- `ananas-shield spec-review-stamp (--verdict <pass|fail> | --verdict-file <path>) [--reviewer <name>] [--base <ref>] [--root <dir>]`: Records `spec-review/<tree_sha>.json` bound to `HEAD^{tree}` and active changed specs (default reviewer: `spec-reviewer`). `--verdict-file` reads a `VERDICT:` line and optional `TREE_SHA:` / `SPEC_SHA256:` lines.
- `ananas-shield governance-mcp [--root <dir>]`: Runs the stdio JSON-RPC 2.0 MCP server exposing `get_docs`, `get_file`, `patch_file`, `locate`, and `find_files`. Supports `GOVERNANCE_ROOT` and `GOVERNANCE_ROTATION_SECONDS` environment overrides.

## Configuration

### `.agents/shield.toml`

Requires top-level `schema_version = 1`. Unknown fields are rejected. Sections:

- `harnesses`: Non-empty subset of `["claude", "gemini", "antigravity"]`.
- `[instructions]`: Exactly one of `source` (repo-relative path) or inline `content`, emitted to `AGENTS.md` and (when `"claude"` is in `harnesses`) imported via `@AGENTS.md` in `CLAUDE.md` (with optional `claude_extra`).
- `[hooks]`: Boolean toggles `no_stash`, `no_noverify`, `verify_gate`, `stop_verify` (each defaults to `true`), `governed_write`, `governed_err` (each defaults to effective `governance.enabled`; `governed_err` is emitted for Claude and Gemini only), `spec_gate` (defaults to `spec.enabled`), plus optional `session_start_compact` (omitting it emits no `SessionStart` hook).
- `[verify]`: `base_branch` (default `"main"`), `commands`, `prose_gate` (default `true`), and `prose_paths` (default `["*.md", "**/*.md", "docs/**"]`).
- `[governance]`: `enabled` (defaults to whether `config` exists), `config` (repo-relative path, default `".agents/governance.toml"`), and `emit_mcp_config` (defaults to effective `governance.enabled`).
- `[spec]`: Opt-in step-spec enforcement (`enabled = false` by default), optional `addendum_source` or `addendum_content` (at most one, rendered into `.agents/step-spec-template.md` on `sync`), `spec_paths` (default `["docs/specs/**/*.md"]`, separate from Baton's `docs/plans/**/*.md` checkbox plans), `always_require_paths` (globs that always require a `mode: full` spec), `test_paths`, and `check_invariant_tests` (default `false`). When enabled, `spec_paths` and `.agents/step-spec-template.md` are excluded from `prose_gate`.
- `[worktree]`: Optional `include` entries emitted to `.worktreeinclude` only when non-empty.
- `[[rules]]`: Scoped rules (`id`, `trigger` in `glob | always_on | model_decision | manual`, `paths`, `description`, `source` or `content`) compiled to `.claude/rules/<id>.md` (`glob`, `always_on`) and `.agents/rules/<id>.md` (all triggers).

### `.agents/governance.toml`

Requires top-level `schema_version = 1`, with optional `rotation_seconds` (default `3600`), ordered `[[tiers]]` (`name`, `patterns`, `docs`, optional `read_only = false`), and optional `[[source_rules]]`.

- Tiers match normalized repo-relative POSIX paths using `globset` with first-match-wins precedence. Calling `get_docs` yields a rotating `ReceiptKey` for `get_file`, which yields an `EditKey` for writable tiers on `patch_file`.
- Source rules (`[[source_rules]]`) define `tiers` (non-empty list of declared tier names), `pattern` (regular expression matched against modified lines and replacement strings in `patch_file`), and `sources_dir` (repo-relative directory template starting with a literal prefix, optionally referencing regex captures `{1}..{N}`).
- Files under a matched `sources_dir` that are untiered or in a `read_only = true` tier can be read via `get_file` without a `ReceiptKey`, and are tracked by rotation bucket and content hash. `patch_file` refuses edits until all matching UTF-8 source files in the directory have been read. To block direct edits to source directories via `governed_write`, also place them in a `read_only = true` tier.

## `sbx` and gVisor compatibility

- Builds as a single static `x86_64-unknown-linux-musl` binary with no Python or external runtime dependencies.
- Generated hook entries invoke `ananas-shield hook <guard> --harness <name>` directly without `bash -c` or hardcoded host paths, so configs work unchanged in host checkouts and `/home/baton-run/chats/...` worktrees.
- Hook handlers resolve repository root from stdin `cwd` first (required by Antigravity, which launches hooks from `.agents/`).
- Verification, prose-review, spec-review, and design-review stamps write to `<git-common-dir>/agent-state/{verify,review,spec-review,design}/`, staying invisible to `git status` and safe across concurrent worktrees. If `.git/` is read-only (as in Antigravity's sandbox), storage falls back to `<worktree>/.tmp/agent-state/`. Each tree-keyed directory retains at most 32 entries, and `design/` retains at most 128 entries.
- Inside `sbx`, `governance-mcp` is an in-VM discipline guardrail against agent mistakes, not a host security boundary.

## Development

Enable the commit hook once per clone:

```bash
git config core.hooksPath .githooks
```

Run the full local suite:

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo run -- sync --check
```

`Cargo.toml` forbids `unsafe` code and denies `clippy::unwrap_used`, `clippy::expect_used`, `clippy::panic`, `clippy::todo`, and `clippy::unimplemented`.

## CI, releases, and commit vocabulary

- `.github/workflows/ci.yml` runs on all pull requests and pushes to `main` with no `paths:` filter so the required `CI` status check always reports.
- `pr-checks.yml`, `lint-pr.yml`, `auto-draft-pr.yml`, and `release-drafter.yml` call `PineappleEmperor/release-flow` pinned by commit SHA.
- `.github/workflows/release-binary.yml` runs on published releases (and supports `workflow_dispatch` with a validated `tag_name`), builds `ananas-shield-x86_64-unknown-linux-musl`, verifies static linkage (`statically linked` or `static-pie linked` with no `INTERP` program header), generates `SHA256SUMS`, and uploads both assets via `gh release upload --clobber` without modifying the release body written by `release-drafter.yml`.
- Commit subjects and PR titles follow Conventional Commits (`<type>(<scope>)!: <lowercase imperative>`, subject-only, max 72 chars, no trailing period, no `and` after `:`, no editorializing words, no AI-attribution trailers, no `BREAKING CHANGE:` footer). `.github/release-drafter.yml` maps them to release labels:
  - `!:` -> `xfeat` (major bump, Breaking Changes)
  - `feat:` -> `feature` (minor bump, Features)
  - `fix:` -> `fix` (patch bump, Fixes)
  - `chore:`, `docs:`, `refactor:`, `perf:`, `test:`, `build:`, `ci:`, `style:` -> `chore` (patch bump, Maintenance)
