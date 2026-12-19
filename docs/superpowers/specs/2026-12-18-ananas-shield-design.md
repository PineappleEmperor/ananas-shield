# `ananas-shield` Design Specification

Date: 2026-12-18
Repository: `PineappleEmperor/ananas-shield`

---

## 1. Intent and Why

`ananas-shield` is the single-source, cross-harness agent guardrails and governance repository supporting **Claude Code**, **Gemini CLI**, and **Antigravity**.

It exists to solve two recurring failures across multi-repo agentic work:
1. **Per-turn token burn and config drift:** repeating rules in `UserPromptSubmit` hooks burns tokens on every turn, while maintaining separate hand-edited configs across Claude Code, Gemini CLI, and Antigravity drifts quickly across repositories.
2. **Advised rules fail under context pressure:** following `PineappleEmperor/baton`'s core principle — **enforced, never advised** — deterministic checks must run outside the LLM at 0 token cost, firing reminders only at the action boundary or lazily by file path.

Everything agents invoke must work identically both on host checkouts (`/home/juicebox/git/...`) and inside **Baton's `sbx`/gVisor VMs** (`/home/baton-run/chats/...`), where host mounts, host MCP bridges, and host Unix sockets (`--host-uds=none`) are forbidden (`baton/docs/sandbox-design.md` §5.2) and chat tools are baked into Baton's Step E VM image. Note that Baton's `sbx` work is still in progress, so `ananas-shield` must remain clean across both host/L1 workspaces and `sbx` VMs.

---

## 2. Goals, Non-Goals, and Anti-Goals

### Goals
- Ship **one single static Rust (`x86_64-unknown-linux-musl`) binary**, `ananas-shield`, placed on `PATH` (e.g. `/usr/local/bin/ananas-shield`) with zero runtime dependencies and sub-5ms hook startup under gVisor.
- Provide five subcommands in that one binary:
  1. `ananas-shield sync [--check]` — deterministic generator & structural merger from `.agents/shield.toml` to per-harness configs, rules, hooks, and MCP configs.
  2. `ananas-shield hook <guard>` — cross-harness stdin/stdout adapter running deterministic guards (`no_stash`, `no_noverify`, `verify_gate`, `stop_verify`, `governed_write`, `governed_err`, and optional `session_start`).
  3. `ananas-shield verify` — runs repo-configured deterministic checks, detects prose changes, and writes an atomic `HEAD^{tree}`-bound stamp to `<git-common-dir>/agent-state/verify/<tree_sha>.json` (falling back to `<worktree>/.tmp/agent-state/verify/<tree_sha>.json` when `.git/` is read-only, e.g. in Antigravity's sandbox), pruning old stamps beyond 32 entries.
  4. `ananas-shield review-stamp` — records a context-free humanizer/review verdict bound to `HEAD^{tree}` into the same state directory (`review/<tree_sha>.json`), with bounded pruning.
  5. `ananas-shield governance-mcp` — language-agnostic stdio MCP server implementing read-before-edit governance (`get_docs`, `get_file`, `patch_file`, `locate`, `find_files`) driven by `.agents/governance.toml`. In `sbx` VMs this acts as an **in-VM discipline guardrail (anti-mistake T1)** rather than a host L4 security boundary.
- Keep generated `.claude/settings.json` minimal, structurally merged, byte-stable, and free of `sandbox.filesystem.allowWrite` widening or `permissions.deny` churn so Baton's trust gate stays quiet (`baton/docs/checks.md` §8).
- Emit direct exec commands (`ananas-shield hook <guard> --harness <name>`) in every generated hook config — never `bash -c` and never hardcoded host paths — so hooks work identically at `/home/juicebox/git/...` and `/home/baton-run/chats/...` and stay compatible with `claude-bash-policy`.
- Prefer `<git-common-dir>/agent-state/{verify,review}/<tree_sha>.json` (resolving to `/home/baton-run/repo.git/agent-state/...` inside `sbx`, safe for concurrent worktrees on different branches and invisible to `git status` and `batond sbx check-work`), falling back transparently to `<worktree>/.tmp/agent-state/` if `.git/` is read-only (as in Antigravity's sandbox).
- Consume `PineappleEmperor/release-flow` for `ananas-shield`'s own PR/release pipeline and dogfood `ananas-shield` on itself.

### Non-Goals (Strict Repo Ownership Boundaries — Zero Duplication)
`ananas-shield` owns **only** the repo-agnostic agent-harness layer. It must never duplicate what sibling repos own:
- **`release-flow`**: `.githooks/commit-msg` (copied verbatim into consumers) and reusable PR/release workflows (`pr-checks`, `lint-pr`, `auto-draft-pr`, `release-drafter`, `testbed-coverage`).
- **`ha-integration-ci`**: HA validation/audit/release workflows, `prek` CI execution of `.pre-commit-config.yaml`, and `.githooks/pre-commit`.
- **`git-gate`**: the unbypassable GitHub boundary (`push`, `pr_write`, `pr_merge`, per-repo `rules.toml`, default handover paths `.githooks/**`, `.claude/**`, `.agents/**`, `.gemini/**`).
- **`baton`**: dashboard, sandbox enforcement (Claude Code + Antigravity + `sbx`), trust gate, `baton-hook` (async, exit 0), worktree creation/cleanup (`EnterWorktree` / `isolation:worktree` denied in `sbx`), and watching `docs/plans/**/*.md` + `~/.claude/tasks/`.
- **`ha-skills`**: HA-only skills, HA references, HA-specific `SessionStart` + `custom_components/**` rules, and HA release-claim `unread_sources` verification.
- **Python AST function slicing (`get_function`)**: explicitly deferred past v1 so `governance-mcp` remains language-agnostic (Rust, TS, YAML, Markdown, Python) without pulling in a Python parser crate.

### Anti-Goals (Failures Even If Technically Functional)
- Any per-turn `UserPromptSubmit` or unconditional `PreInvocation` token burn.
- Churning `.claude/settings.json` (timestamps, unsorted JSON keys, unnecessary `allowWrite`) and repeatedly triggering Baton's trust gate.
- Banning `Grep`/`Glob` for discovery or forcing whole-repo reads; enforce the funnel pattern (search to locate, read target files in full before editing, verify deterministically).
- Storing runtime stamps inside the working tree or `.tmp/` when `<git-common-dir>` is writable (falling back to `<worktree>/.tmp/agent-state/` ONLY when `<git-common-dir>` is read-only, e.g. Antigravity's sandbox).
- Wrapping generated hook commands in `bash -c` or embedding hardcoded host paths (`/home/...`).
- Instructing agents to run `git worktree add` or `EnterWorktree` (Baton R8 owns worktree creation and management).
- Emitting stray non-JSON text to stdout in hook responses (breaks Gemini CLI and Antigravity strict protojson parsers).
- Failing closed on malformed hook stdin or unreadable governing docs where fail-open is required (bricking the agent), or failing open on path escapes, unknown tiers, or ambiguous patches in `governance-mcp`.

---

## 3. Constraints & Verified Harness Contracts

All harness formats below were verified against official documentation and local Antigravity skills (`agy-customizations/docs/hooks.md`, `rules.md`, `mcp_servers.md`, `antigravity.google/docs/rules`, `code.claude.com`, `geminicli.com`):

### 3.1 Claude Code
- **Settings:** `.claude/settings.json` — `hooks.PreToolUse` (entries have `matcher`, optional `if`, and `hooks: [{type: "command", command: "..."}]`), `hooks.PostToolUseFailure`, `hooks.Stop` (loop-guarded via stdin `stop_hook_active: bool`), `hooks.SessionStart` (`matcher: "compact"`). Never emit `sandbox.filesystem`.
- **Instructions & lazy rules:** `CLAUDE.md` imports `@AGENTS.md` (+ optional repo-specific lines). `.claude/rules/<id>.md` uses YAML frontmatter with `paths:` as a YAML list of globs (quoted when starting with `*` or `{`).
- **MCP config:** `.mcp.json` at repo root (`{"mcpServers": {"governance": {"command": "ananas-shield", "args": ["governance-mcp"]}}}`).
- **Hook stdin:** snake_case JSON (`hook_event_name`, `tool_name`, `tool_input`, `cwd`, `stop_hook_active` on `Stop`, plus `error` on `PostToolUseFailure`). Tool names: `Bash`, `Edit`, `Write`, `MultiEdit`, `NotebookEdit` (`file_path` / `notebook_path`), `mcp__<server>__<tool>` (double underscore).
- **Hook stdout:**
  - Allow: exit 0 with empty stdout (silent).
  - `PreToolUse` deny: exit 0 with `{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":"..."}}`.
  - `Stop` block: exit 0 with `{"decision":"block","reason":"..."}` (only when `stop_hook_active` is `false`).
  - `PostToolUseFailure` / `SessionStart` context: exit 0 with `{"hookSpecificOutput":{"hookEventName":"<Event>","additionalContext":"..."}}`.

### 3.2 Gemini CLI
- **Settings:** `.gemini/settings.json` — `context.fileName: ["AGENTS.md", "GEMINI.md"]`, `hooks` (`BeforeTool`, `AfterTool`, `AfterAgent`, `SessionStart`), and optional `mcpServers`.
- **Hook stdin:** snake_case JSON (`hook_event_name`, `tool_name`, `tool_input`, `cwd`, `session_id`, `timestamp`, `stop_hook_active` on `AfterAgent`, plus tool result/error payload on `AfterTool`). Tool names: `run_shell_command`, `write_file`, `replace`, `mcp_<server>_<tool>` (single underscore).
- **Hook stdout:** Strict JSON only on stdout (logs to stderr only):
  - `BeforeTool` allow: exit 0 with `{"decision":"allow"}`.
  - `BeforeTool` deny: exit 0 with `{"decision":"deny","reason":"..."}`.
  - `AfterAgent` allow: exit 0 with `{}`.
  - `AfterAgent` retry/block: exit 0 with `{"decision":"deny","reason":"..."}` (only when `stop_hook_active` is `false`).
  - `AfterTool` / `SessionStart` context: exit 0 with `{"hookSpecificOutput":{"additionalContext":"..."}}` (or `{}` when silent).

### 3.3 Antigravity
- **Hooks:** `.agents/hooks.json` — top-level JSON object keyed by hook name (e.g. `{"ananas-shield": {...}}`). `PreToolUse` and `PostToolUse` are grouped (`[{"matcher": "...", "hooks": [{"type": "command", "command": "..."}]}]`). `SessionStart` and `Stop` are **flat** lists of handler objects (`[{"type": "command", "command": "..."}]`), not wrapped in `matcher`/`hooks`.
- **Important CWD behavior:** Antigravity spawns hook commands with process CWD set to the directory containing `hooks.json` (`.agents/`), while passing the agent's workspace directory in stdin `cwd` and `workspacePaths`. All hooks MUST resolve the repository root from stdin `cwd` first, falling back to process CWD only if stdin omits `cwd`.
- **Rules:** `AGENTS.md` is native (always on). `.agents/rules/<id>.md` requires YAML frontmatter:
  - `trigger: glob` with `globs: "pattern1, pattern2"` (comma-separated string, quoted when starting with `*`) and optional `description:`.
  - `trigger: always_on`
  - `trigger: model_decision` with required `description:`.
  - `trigger: manual`
- **MCP config:** `.agents/mcp_config.json` (`{"mcpServers": {"governance": {"command": "ananas-shield", "args": ["governance-mcp"]}}}`).
- **Hook stdin:** strict camelCase protojson (`hookEventName`, `conversationId`, `cwd`, `workspacePaths`, `toolCall: {"id", "name", "args"}`; on `Stop`: `continuationActive`, `terminationReason`, `fullyIdle`, `executionNum`). Shell commands arrive as `name: "run_command"` with `args.CommandLine`; file edits arrive as `edit_file|write_file|write_to_file|replace_file_content|multi_replace_file_content` with PascalCase `args.Path` / `args.TargetFile`; MCP calls arrive as `name: "call_mcp_tool"` with `args.ServerName` and `args.ToolName` (and fallback direct tool names if ever emitted).
- **Hook stdout (strict protojson — unknown keys cause deserialization failure / fail open):**
  - `PreToolUse` allow: exit 0 with `{"decision":"allow"}`.
  - `PreToolUse` deny: exit 0 with `{"decision":"deny","reason":"..."}`. Never emit `additionalContext` on `PreToolUse`.
  - `Stop` allow: exit 0 with `{"decision":"allow"}`.
  - `Stop` continue/block: exit 0 with `{"decision":"continue","reason":"..."}` (only when `continuationActive` is `false` and `terminationReason == "NO_TOOL_CALL"`).
  - `SessionStart` context: exit 0 with `{"injectSteps":[{"systemMessage":{"systemMessage":"..."}}]}` (or `{}` when silent).
  - `PostToolUseFailure` does not exist in Antigravity (`PostToolUse` only supports `overwriteResult`, which replaces the entire tool output rather than appending context); therefore `governed_err` is not wired into Antigravity `hooks.json`, while `governed_write` (`PreToolUse` on `edit_file|write_file|write_to_file|replace_file_content|multi_replace_file_content`) gives Antigravity full T1 enforcement.

### 3.4 Baton `sbx` & Git Invariants
- Single static `musl` binary baked into Baton's Step E VM image; zero Python/venv runtime inside the VM.
- Inside `sbx`, `/home/baton-run/repo.git` is the shared bare git common dir and worktrees live under `/home/baton-run/chats/<chat>`. `<git-common-dir>/agent-state/` resolves cleanly across all worktrees without touching any working tree or `.tmp/` (so `batond sbx check-work` stays clean). When `.git/` is read-only (as in Antigravity's sandbox), `ananas-shield` falls back to `<worktree>/.tmp/agent-state/`.
- Agents inside `sbx` never call `git push` or `mcp__git-gate__push` (code leaves via host `batond sbx export`), so a loop-guarded `Stop` / `AfterAgent` hook (`stop_verify`) enforces verify + prose review before finishing a turn, alongside `verify_gate` at the push/bundle boundary for host/L1 chats.
- **Worktrees (Baton R8):** Never instruct agents to run `git worktree add` or `EnterWorktree` — Baton creates and manages worktrees itself (`<project>/.tmp/worktrees/<name>` on L1, `/home/baton-run/chats/<chat>` in `sbx`). Shared tracked plans live in `docs/plans/<slug>.md` with standard `- [ ]` checkboxes (watched natively by Baton and transferred cleanly across `sbx seed`/`export`). `.worktreeinclude` is emitted only when explicitly configured in `.agents/shield.toml`.
- **Direct exec hooks:** Never emit `bash -c` or hardcoded host paths in generated hook configs so hooks work identically at `/home/juicebox/git/...` and `/home/baton-run/chats/...` and stay compatible with `claude-bash-policy`.
- **Governance threat model:** `governance-mcp` runs inside the VM as an **in-VM discipline guardrail (anti-mistake T1)**, not a host L4 security boundary.

---

## 4. Approaches Considered

Three architectures were evaluated:

1. **Split: Static Rust CLI + Host-side Python `governance-mcp`**
   - *Shape:* Rust binary in the VM for `hook`/`sync`/`verify`/`review-stamp`; generalized `ha-skills` Python `governance_gate.py` + `governance_server.py` running as a host-side L4 MCP server bridged into the VM.
   - *Trade-off:* Reuses `ha-skills`'s Python AST `get_function` and test suite directly, but **ruled out** by `baton/docs/sandbox-design.md` §5.2: `sbx` VMs forbid host mounts, host MCP bridges, and host Unix sockets (`--host-uds=none`). Only git bundles cross the VM boundary.

2. **Pure Python: Stdlib-only zipapp + Host-side Python `governance-mcp`**
   - *Shape:* One Python 3.14 package; CLI packed into a single-file zipapp; `governance-mcp` on host.
   - *Trade-off:* Single Python toolchain, but ruled out for the same host-MCP reason plus Python cold-start latency (~30–80ms+) under gVisor on every `PreToolUse` hook and a Python runtime dependency in the `sbx` image.

3. **Pure Rust: Single static `musl` binary (`ananas-shield`) — PICKED**
   - *Shape:* One Rust crate compiling to one static binary with all five subcommands (`sync`, `hook`, `verify`, `review-stamp`, `governance-mcp`). v1 of `governance-mcp` implements the language-agnostic tools (`get_docs`, `get_file`, `patch_file`, `locate`, `find_files`) and defers Python-only `get_function` AST slicing.
   - *Why picked:* Fits Baton's Step E VM image with one binary and zero Python/venv runtime, delivers sub-5ms hook startup under gVisor, keeps the entire repository in one language/toolchain, and works across Rust, TypeScript, YAML, Markdown, and Python repos alike.

---

## 5. Detailed Design

### 5.1 Manifest Schemas

#### `.agents/shield.toml`
Single source of truth for a consumer repository.

```toml
schema_version = 1
harnesses = ["claude", "gemini", "antigravity"]

[instructions]
# Canonical project rules emitted to AGENTS.md (and imported by CLAUDE.md via @AGENTS.md).
# Exactly one of `source` (repo-relative path) or inline `content` may be set;
# if [instructions] is omitted, sync does not manage AGENTS.md / CLAUDE.md.
source = ".agents/AGENTS.base.md"
claude_extra = "" # Optional extra lines appended to CLAUDE.md after @AGENTS.md

[hooks]
no_stash = true       # Default: true
no_noverify = true    # Default: true
verify_gate = true    # Default: true (push/bundle boundary for host/L1 chats)
stop_verify = true    # Default: true (loop-guarded Stop/AfterAgent verify gate for sbx & host chats)
governed_write = true # Default: follows [governance].enabled (PreToolUse/BeforeTool write block across all 3 harnesses)
governed_err = true   # Default: follows [governance].enabled (PostToolUseFailure/AfterTool OS/sandbox failure hint on claude + gemini)
# Optional compact/session-start context (omitted = no SessionStart hook emitted, 0 tokens).
# session_start_compact = "Re-read docs/plans/<slug>.md after compaction."

[verify]
base_branch = "main"  # Default: "main" (falls back to origin/<base_branch> if local ref absent)
commands = [
  "cargo fmt --check",
  "cargo clippy --all-targets -- -D warnings",
  "cargo test",
]
prose_gate = true     # Default: true (explicit opt-out per repo via prose_gate = false)
prose_paths = ["*.md", "**/*.md", "docs/**"] # Default when omitted

[governance]
enabled = true                        # Default: false unless .agents/governance.toml exists or set true
config = ".agents/governance.toml"    # Default: ".agents/governance.toml"
emit_mcp_config = true                # Default: true when enabled = true

[worktree]
# Optional; .worktreeinclude is emitted only when non-empty.
include = []

# Lazy / scoped rules compiled to both .claude/rules/<id>.md and .agents/rules/<id>.md.
[[rules]]
id = "docs"                           # Slug matching ^[a-z0-9][a-z0-9_-]*$
trigger = "glob"                      # "glob" | "always_on" | "model_decision" | "manual"
paths = ["*.md", "docs/**"]           # Required when trigger = "glob"
description = "Documentation and prose standards."
source = ".agents/rule-sources/docs.md" # Or inline `content = "..."`
```

**Rule mapping across harnesses:**
- **Antigravity (`.agents/rules/<id>.md`):** Supports all four triggers (`glob` with `globs: "<comma-separated>"`, `always_on`, `model_decision` with `description`, `manual`). Because Antigravity matches globs against absolute paths and filenames, workspace-relative paths containing `/` (like `docs/**`) are prefixed with `**/` (`**/docs/**`), brace expressions (`**/*.{ts,tsx}`) are expanded (`**/*.ts, **/*.tsx`), and bare filename globs (`*.md`) stay as-is.
- **Claude Code (`.claude/rules/<id>.md`):**
  - `trigger = "glob"` -> YAML frontmatter with `paths:` list.
  - `trigger = "always_on"` -> plain Markdown file with no frontmatter (loaded unconditionally).
  - `trigger = "model_decision"` or `"manual"` -> not emitted to `.claude/rules/` (Claude Code has no `model_decision` / `@manual` frontmatter equivalent and emitting without `paths:` would silently turn them into always-on token burn).
- **Gemini CLI:** Reads `AGENTS.md` / `GEMINI.md` via `context.fileName`; no per-glob rule directory is generated.

#### `.agents/governance.toml`
Replaces `ha-skills`'s hardcoded `SKILL_TIERS` / `CI_TIERS` with declarative per-repo tiers. Evaluated **in order (first match wins)** so specific paths precede general ones.

```toml
schema_version = 1
rotation_seconds = 3600 # Optional; overridden by GOVERNANCE_ROTATION_SECONDS env var

[[tiers]]
name = "governance-config"
patterns = [".agents/governance.toml", ".agents/shield.toml"]
docs = ["AGENTS.md"]

[[tiers]]
name = "workflows"
patterns = [".github/workflows/**"]
docs = ["README.md"]

[[tiers]]
name = "generated-example"
patterns = ["docs/generated/**"]
docs = ["README.md"]
read_only = true # Optional (default: false); get_file works, patch_file refuses
```

Pattern matching uses `globset` against normalized repo-relative POSIX paths (no leading `./`).

---

### 5.2 `ananas-shield sync [--check] [--root <dir>]`

- Resolves repo root (`--root` or git toplevel or CWD), loads `.agents/shield.toml`.
- Validates manifest schema strictly (unknown fields rejected via `#[serde(deny_unknown_fields)]`, slug rule IDs, invalid rule triggers / missing required `paths` or `description` / conflicting `source`+`content` fail with clear error messages).
- Renders every managed target file in memory with:
  - LF (`\n`) line endings and single trailing newline.
  - Deterministic sorted-key JSON with 2-space indentation (`BTreeMap` ordering) so repeated runs are byte-identical and Baton's trust gate stays quiet.
  - Stable generated marker comments in Markdown (`<!-- Generated by ananas-shield sync. Edit .agents/shield.toml instead. -->`) and `.worktreeinclude` (`# Generated by ananas-shield sync. Edit .agents/shield.toml instead.`). No timestamps, versions, or machine paths.
- **Structural JSON merge (preserving unrelated repo config):**
  - `sync` **never** overwrites `.claude/settings.json`, `.gemini/settings.json`, `.agents/hooks.json`, `.mcp.json`, or `.agents/mcp_config.json` wholesale when they already exist; it parses existing JSON, updates only `ananas-shield`-owned slices, and re-serializes with sorted keys:
    - **Claude `.claude/settings.json` & Gemini `.gemini/settings.json` hooks:** `sync` identifies managed handler entries by command prefix `"ananas-shield hook "`, replaces only those managed entries (dropping empty matcher groups, empty event arrays, and empty `"hooks": {}` wrappers), and preserves all unrelated hooks (e.g. `ha-skill-reinvoke.sh`, `baton-hook`) and all unrelated top-level keys. Never adds `sandbox.filesystem` or `permissions.deny`.
    - **Antigravity `.agents/hooks.json`:** `sync` owns ONLY the top-level `"ananas-shield"` key, preserving all other named hook entries untouched.
    - **Gemini `context.fileName`:** Accepts string or array and ensures `"AGENTS.md"` and `"GEMINI.md"` are present without dropping custom entries.
    - **MCP configs (`.mcp.json`, `.agents/mcp_config.json`, `.gemini/settings.json` `mcpServers`):** `sync` owns ONLY `mcpServers.governance`, stripping empty `"mcpServers": {}` wrappers while preserving all other servers (e.g. `git-gate`, `ha-mcp`).
  - **Pruning when disabled:** Disabling a hook, harness, or `[governance]` prunes only `ananas-shield`-owned entries from the corresponding JSON file, deleting the JSON file only if pruning leaves an empty `{}` object (never deleting files that still contain unrelated keys). Within `.claude/rules/` and `.agents/rules/`, any Markdown file carrying the `ananas-shield sync` generated marker that is no longer declared in `shield.toml` is deleted (hand-authored files without the marker are left untouched). Likewise, `.worktreeinclude` is removed if `[worktree].include` is emptied and the on-disk file carries the generated marker.
- **Managed target set (for enabled harnesses):**
  - Shared: `AGENTS.md` (when `[instructions]` is set), `.worktreeinclude` (when `[worktree].include` is non-empty).
  - `claude`: `CLAUDE.md` (when `[instructions]` is set), `.claude/settings.json` (merged hooks), `.claude/rules/<id>.md` (for `glob` and `always_on` rules), `.mcp.json` (merged `mcpServers.governance` when `[governance].enabled && emit_mcp_config`).
  - `antigravity`: `.agents/hooks.json` (merged `"ananas-shield"` key), `.agents/rules/<id>.md`, `.agents/mcp_config.json` (merged `mcpServers.governance` when `[governance].enabled && emit_mcp_config`).
  - `gemini`: `.gemini/settings.json` (merged `context.fileName`, hooks, and `mcpServers.governance` when `[governance].enabled && emit_mcp_config`).
- **Hook commands emitted by `sync`:** Every hook command is a direct exec invocation `ananas-shield hook <guard> --harness <claude|gemini|antigravity>` (e.g. `ananas-shield hook no_stash --harness claude`) — never wrapped in `bash -c` and never using hardcoded host paths — so hooks work identically at `/home/juicebox/git/...` and `/home/baton-run/chats/...` and stay compatible with `claude-bash-policy`. `hook` still supports auto-detection when `--harness` is omitted.
  - Claude `.claude/settings.json` hooks:
    - `PreToolUse` `matcher: "Bash"` for `no_stash`, `no_noverify`, `verify_gate` (no narrow `if` filter so buried commands like `cd foo && git stash` cannot bypass).
    - `PreToolUse` `matcher: "mcp__git-gate__push"` for MCP `verify_gate`.
    - `PreToolUse` `matcher: "Edit|Write|MultiEdit|NotebookEdit"` for `governed_write`.
    - `PostToolUseFailure` `matcher: "Edit|Write|MultiEdit|NotebookEdit"` for `governed_err`.
    - `Stop` (flat matcher-less entry) for `stop_verify`.
    - `SessionStart` (`matcher: "compact"`) for `session_start` (only when `session_start_compact` is set).
  - Gemini `.gemini/settings.json` hooks:
    - `BeforeTool` `matcher: "run_shell_command"` for `no_stash`, `no_noverify`, `verify_gate`.
    - `BeforeTool` `matcher: "mcp_git-gate_push"` for MCP `verify_gate`.
    - `BeforeTool` `matcher: "write_file|replace"` for `governed_write`.
    - `AfterTool` `matcher: "write_file|replace"` for `governed_err`.
    - `AfterAgent` for `stop_verify`.
    - `SessionStart` for `session_start` (only when `session_start_compact` is set).
  - Antigravity `.agents/hooks.json` hooks:
    - `PreToolUse` `matcher: "run_command"` for `no_stash`, `no_noverify`.
    - `PreToolUse` `matcher: "run_command|call_mcp_tool"` for `verify_gate`.
    - `PreToolUse` `matcher: "edit_file|write_file|write_to_file|replace_file_content|multi_replace_file_content"` for `governed_write`.
    - `Stop` (flat handler list) for `stop_verify`.
    - `SessionStart` (flat handler list) for `session_start` (only when `session_start_compact` is set).
- **`--check` mode:** Performs the exact same in-memory render & structural merge with zero writes; reports missing, drifted, or stale managed files and exits `1` if any differ, `0` if clean.

---

### 5.3 Cross-Harness Hook Adapter (`ananas-shield hook <guard> [--harness <name>]`)

#### Input Normalization
1. Read stdin to UTF-8 string. If empty or invalid JSON, exit `0` silently (fail open — malformed harness payload must not brick tool calls).
2. Determine harness:
   - Explicit `--harness` flag if passed.
   - Otherwise auto-detect:
     - `antigravity` if `hookEventName`, `toolCall`, or `conversationId` is present.
     - `gemini` if `hook_event_name` is `"BeforeTool"`, `"AfterTool"`, or `"AfterAgent"`, or `tool_name` is `"run_shell_command"` / starts with `"mcp_"` (single underscore, not `"mcp__"`).
     - `claude` otherwise.
3. Extract normalized event struct:
   - `cwd`: from stdin `cwd` (or first entry of `workspacePaths`), falling back to process CWD.
   - `tool_name`: Claude/Gemini `tool_name`, Antigravity `toolCall.name`.
   - `shell_command`: Claude `tool_input.command`, Gemini `tool_input.command`, Antigravity `toolCall.args.CommandLine`.
   - `file_path`: Claude `tool_input.file_path` / `notebook_path` / `path`, Gemini `tool_input.file_path` / `path`, Antigravity `toolCall.args.Path` / `TargetFile`.
   - `mcp_target`: normalized `(server, tool)` pair:
     - Claude `mcp__<server>__<tool>` -> `(<server>, <tool>)`
     - Gemini `mcp_<server>_<tool>` -> `(<server>, <tool>)`
     - Antigravity `toolCall.name == "call_mcp_tool"` -> `(args.ServerName, args.ToolName)`
   - `tool_failed`: Claude `hook_event_name == "PostToolUseFailure"` (always true); Gemini `AfterTool` inspecting error/failure indicator in `error` / `tool_response.error` / read-only permission error markers.

#### Shared Shell Tokenizer
Ported from `ha-skills/scripts/no_git_stash.py` (with full parity on its test cases):
- Strips heredoc bodies (`<<EOF ... EOF`, `<<- 'EOF' ... EOF`) via a linear line-by-line scanner (no regex backreferences) before tokenizing so prose inside heredocs never triggers false positives.
- Shell-tokenizes quotes and comments (falling back to whitespace splitting on unbalanced quotes so malformed commands don't silently bypass).
- Walks tokens across command separators (`&&`, `||`, `;`, `|`, `$(`, etc.); whenever a token's basename (last `/` segment) is `git`, skips global git options (`-C`, `-c`, `--git-dir`, `--work-tree`, `--namespace`, `--exec-path` plus their argument, and single-token flags `-*`) to find the git subcommand and its subsequent arguments up to the next shell separator.

#### Guards
1. **`no_stash`:** Denies any `git stash` invocation whose sub-action is not in `{"list", "drop", "show"}` (bare `git stash`, `push`, `save`, `pop`, `apply`, `branch`, `clear`, etc.). Reason explains why (governed/read-only paths half-apply) and names `git show HEAD:<path>`, `git diff`, and `git stash drop`.
2. **`no_noverify`:** Denies:
   - `git commit` carrying `--no-verify`, `-n`, or a bundled short flag containing `n` before any value-taking short flag (`m`, `F`, `C`, `c`, `S`, `u`) and before `--` (ignoring `--opt=val` values and option arguments).
   - `git push` carrying `--no-verify`.
   Reason explains that local `commit-msg` and `prek` hooks must run rather than being bypassed.
3. **`verify_gate`:** Fires when either:
   - Shell command runs `git push` or `git bundle create` (not `verify`/`list-heads`), OR
   - MCP call targets `("git-gate", "push")`.
   Checks state rooted at `cwd`:
   - Resolves `toplevel = git -C <cwd> rev-parse --show-toplevel`, `common_dir = git -C <toplevel> rev-parse --git-common-dir` (resolved relative to `toplevel` if relative), and `head_tree = git -C <toplevel> rev-parse HEAD^{tree}`. If not inside a git repo or `HEAD` is unborn, allows cleanly.
   - Looks up `verify/<head_tree>.json` in `<common_dir>/agent-state/` first, falling back to `<toplevel>/.tmp/agent-state/` if absent (so stamps written under Antigravity's read-only `.git/` sandbox are found). If missing, invalid JSON, or `tree_sha != head_tree`, **denies** with reason naming `ananas-shield verify` (and showing the current short tree SHA).
   - If the verify stamp has `prose_gate_enabled == true` and `prose_changed == true`: looks up `review/<head_tree>.json` using the same primary/fallback order. If missing, invalid JSON, `tree_sha != head_tree`, or `verdict != "pass"`, **denies** listing the changed prose files and instructing to run a context-free humanizer/review pass and record it via `ananas-shield review-stamp`.
4. **`stop_verify`:** Fires on end-of-turn (`Stop` on Claude Code & Antigravity, `AfterAgent` on Gemini CLI) so `sbx` chats (which never push or call `git-gate` directly) still enforce verify + prose review before ending a turn:
   - **Loop guard (always checked first):** Allows immediately if `stop_hook_active == true` (Claude/Gemini), or if `continuationActive == true` or `terminationReason != "NO_TOOL_CALL"` (Antigravity).
   - **No-op on clean/Q&A turns:** Resolves repo root at `cwd`. If not a git repo, or `[verify].commands` is empty, or there are neither uncommitted tracked edits (`git status --porcelain --untracked-files=no` empty) nor commits ahead of `<base>` (`commits_ahead == 0` / unborn HEAD), allows immediately with 0 friction.
   - **Stamp check:** If uncommitted tracked changes exist, blocks once asking to commit and run `ananas-shield verify`. Otherwise checks `verify/<head_tree>.json` (and `review/<head_tree>.json` with `verdict == "pass"` when `prose_gate_enabled && prose_changed`) using the same primary/fallback state lookup against `HEAD^{tree}`; if missing or invalid, blocks once naming `ananas-shield verify` or `ananas-shield review-stamp`.
5. **`governed_write`:** Fires on `PreToolUse` / `BeforeTool` for native edit/write tools across all three harnesses (Claude `Edit|Write|MultiEdit|NotebookEdit`, Gemini `write_file|replace`, Antigravity `edit_file|write_file|write_to_file|replace_file_content|multi_replace_file_content`). Loads `<repo_root>/.agents/governance.toml` (if absent, allows). Resolves `file_path` relative to repo root; if it matches a tier:
   - If `read_only = true`: denies stating the file is read-only under tier `<name>` (readable via `get_file`, never hand-patched).
   - Otherwise: denies with exact instructions to call `get_docs(tier="<name>")` -> `get_file(path="<rel>")` -> `patch_file(...)` via the `governance` MCP server.
   - Ungoverned paths pass silently.
6. **`governed_err`:** Complementary post-failure hint on failed write/edit tools (Claude `PostToolUseFailure`, Gemini `AfterTool` with failure) for OS/sandbox read-only filesystem errors. Loads `<repo_root>/.agents/governance.toml` (if absent, silent). Resolves `file_path` relative to repo root; if it matches a tier, emits `additionalContext` naming the exact tier and workflow (`get_docs(tier="<name>")` -> `get_file` -> `patch_file`). Silent for ungoverned paths or non-failed calls.
7. **`session_start`:** Reads `.agents/shield.toml` `[hooks].session_start_compact`; if non-empty, emits harness-appropriate context injection (`additionalContext` on Claude/Gemini, `injectSteps` on Antigravity); otherwise silent.

#### Output Formatting
- **Claude Code:** Silent (empty stdout, exit 0) on allow; `hookSpecificOutput` JSON on `PreToolUse` deny or `PostToolUseFailure`/`SessionStart` context; `{"decision":"block","reason":"..."}` on `Stop` block.
- **Gemini CLI:** `{"decision":"allow"}` on `BeforeTool` allow, `{}` on `AfterTool`/`AfterAgent`/`SessionStart` no-op; `{"decision":"deny","reason":"..."}` on `BeforeTool` deny or `AfterAgent` retry; `{"hookSpecificOutput":{"additionalContext":"..."}}` on context injection. Never prints non-JSON to stdout.
- **Antigravity:** `{"decision":"allow"}` on `PreToolUse`/`Stop` allow, `{}` on `SessionStart` no-op; `{"decision":"deny","reason":"..."}` on `PreToolUse` deny; `{"decision":"continue","reason":"..."}` on `Stop` continue; `{"injectSteps":[{"systemMessage":{"systemMessage":"..."}}]}` on `SessionStart` context. Strictly protojson-compliant keys only.

---

### 5.4 Verify Moment & Prose/Humanizer Gate (`verify` & `review-stamp`)

#### Shared Runtime State, Concurrency & Fallback
- Primary paths: `<git_common_dir>/agent-state/verify/<tree_sha>.json` and `<git_common_dir>/agent-state/review/<tree_sha>.json` (shared across worktrees, invisible to `git status` and `batond sbx check-work`, and safe under concurrent `sbx` chats on different branches without clobbering).
- Fallback paths: `<worktree>/.tmp/agent-state/verify/<tree_sha>.json` and `<worktree>/.tmp/agent-state/review/<tree_sha>.json`, used automatically if creating or writing inside `<git_common_dir>/agent-state/` fails with read-only / permission / non-directory errors (`EROFS`, `EACCES`, `EPERM`, `ENOTDIR` — e.g. Antigravity's read-only `.git/` sandbox).
- Directories created with `0700` permissions on Unix.
- Writes are atomic: write to sibling temp file `<tree_sha>.json.tmp.<pid>.<nonce>`, `sync_all()`, atomic `rename()`.
- **Bounded pruning:** After each successful write, prune the oldest `.json` files (by modification time) in that `verify/` or `review/` directory whenever the count exceeds **32** *(builder/author call: 32-entry cap per directory)*.
- Readers (`verify_gate`, `stop_verify`) inspect `<git_common_dir>/agent-state/{verify,review}/<head_tree>.json` first and fall back to `<worktree>/.tmp/agent-state/{verify,review}/<head_tree>.json` if absent.

#### `ananas-shield verify [--base <ref>] [--allow-dirty] [--root <dir>]`
1. Resolves repo root, git common dir, and loads `.agents/shield.toml`.
2. Checks working tree cleanliness for tracked files (`git status --porcelain --untracked-files=no`): if dirty and `--allow-dirty` is not set, refuses with an explicit message (stamping `HEAD^{tree}` while testing uncommitted edits would lie about what `HEAD^{tree}` passed).
3. Runs each command in `[verify].commands` in order via `sh -c <cmd>` with repo root as CWD, streaming stdout/stderr. Aborts non-zero on the first failing command without writing a stamp.
4. Computes `tree_sha = git rev-parse HEAD^{tree}` and `head_sha = git rev-parse HEAD`.
5. Computes changed files:
   - Resolves base ref: `--base` flag > `[verify].base_branch` (default `"main"`) > `origin/<base_branch>`.
   - Runs `git diff --name-only <base>...HEAD` (merge-base three-dot diff). If no base ref exists (e.g. initial repo commit), diffs against git's empty tree (`4b825dc642cb6eb9a060e54bf8d69288fbee4904`).
   - Matches changed paths against `[verify].prose_paths` (default `["*.md", "**/*.md", "docs/**"]`).
6. Atomically writes `verify/<tree_sha>.json` (and prunes oldest stamps beyond 32):
   ```json
   {
     "schema_version": 1,
     "tree_sha": "<40-char-hex>",
     "head_sha": "<40-char-hex>",
     "verified_at": "2026-12-18T19:00:00Z",
     "prose_gate_enabled": true,
     "prose_changed": true,
     "prose_files": ["README.md"],
     "commands": ["cargo fmt --check", "cargo test"]
   }
   ```
7. Prints a concise summary (including whether prose review is required before push).

#### `ananas-shield review-stamp [--verdict pass|fail] [--verdict-file <path>] [--reviewer <name>] [--root <dir>]`
1. Resolves repo root, git common dir, and `tree_sha = git rev-parse HEAD^{tree}`.
2. Determines verdict:
   - If `--verdict-file <path>` is passed: reads file, parses `VERDICT:\s*(pass|fail)` (case-insensitive). If the file also carries a `TREE_SHA:\s*([0-9a-f]{40})` line, verifies it equals current `HEAD^{tree}` (refusing if mismatched).
   - Otherwise uses `--verdict` (defaults to `"pass"`).
3. Atomically writes `review/<tree_sha>.json` (and prunes oldest stamps beyond 32):
   ```json
   {
     "schema_version": 1,
     "tree_sha": "<40-char-hex>",
     "verdict": "pass",
     "recorded_at": "2026-12-18T19:05:00Z",
     "reviewer": "humanizer"
   }
   ```
4. Any subsequent commit or edit changes `HEAD^{tree}`, automatically invalidating both the verify and review stamps.

---

### 5.5 Generalized `governance` MCP Server (`ananas-shield governance-mcp [--root <dir>]`)

Ported from `ha-skills/scripts/governance_gate.py` + `governance_server.py` into Rust, driven by `.agents/governance.toml`, keeping all security invariants intact:

- **Root & config:** `--root <dir>` > `GOVERNANCE_ROOT` env > `GitRepo::discover(cwd).toplevel` > CWD. Loads `<root>/.agents/governance.toml`. Canonicalizes `REPO` at startup. Fails loudly at startup if config is invalid or missing.
- **Process-bound cryptography:**
  - Generates random 8-byte hex `_SALT` and random 2-byte hex `GATE_ID` (4 hex chars) at process startup using OS CSPRNG.
  - `ROTATION_SECONDS` from `GOVERNANCE_ROTATION_SECONDS` env > `governance.toml` `rotation_seconds` > `3600`.
  - `ReceiptKey`: `I-HAVE-READ-THE-GOVERNING-DOCS-{GATE_ID}-{hmac_sha256[:8]}` over `"{bucket}:{tier}:{docs_sha256}"`.
  - `EditKey`: `I-HAVE-READ-THE-WHOLE-FILE-{GATE_ID}-{hmac_sha256[:8]}` over `"{bucket}:{tier}:{docs_sha256}:{rel}:{file_sha256}"`.
  - Grace window: validates against both `current_bucket` and `current_bucket.saturating_sub(1)`.
  - Key-refusal diagnostics (`_cause`): inspects the 4-hex `GATE_ID` segment to tell the caller whether the server restarted (`minted != GATE_ID`), the bound content changed (`minted == GATE_ID`), or no valid key was supplied — **never** leaking any valid key in a refusal.
- **Path safety (fail closed):** `safe_relpath` probes components using `symlink_metadata` + `read_link` (handling dangling symlinks and non-existent nested tails without `Path::exists()` gaps, and refusing `..` in non-existent tails or any target escaping canonical `REPO`).
- **Unreadable governing docs (fail open):** If any governing doc for a tier cannot be read, `get_docs` and `patch_file` fail OPEN with an explicit warning so a broken doc cannot brick editing.
- **MCP tools (v1):**
  1. `get_docs(tier: string)` -> `ReceiptKey` header + full contents of every governing doc in `tier`. Unknown tier refused (listing known tiers).
  2. `get_file(path: string, ReceiptKey?: string)` -> validates path is governed and `ReceiptKey` is valid for its tier; reads file (missing file treated as `""` so new governed files can be created); returns `EditKey` + full file content with line count.
  3. `patch_file(path: string, old_string: string, new_string: string, EditKey?: string)` -> refuses ungoverned paths and `read_only = true` tiers; validates `EditKey` (unless tier is fail-open); requires exact unique match of `old_string` (empty `old_string` allowed ONLY on empty/non-existent file); creates parent directories if needed; writes file; returns full unified diff (3 context lines, never truncated) + rolling next `EditKey`.
  4. `locate(pattern: string, under?: string)` -> regex search returning repo-relative file paths ONLY (never matching lines), skipping `.git`, `.tmp`, `__pycache__`, `.venv`, `node_modules`, `.pytest_cache`, `target` and never following directory symlinks; capped at 200 matches. Refuses `under` escaping repo or invalid regex.
  5. `find_files(glob: string)` -> glob match returning repo-relative paths, skipping the same ignored dirs and directory symlinks; refuses absolute globs, `..`, and symlinks resolving outside repo.
- **Transport:** Synchronous MCP JSON-RPC 2.0 over stdio (`initialize`, `ping`, `tools/list`, `tools/call`; ignoring all notifications without `id` and blank lines; preserving `id` as `serde_json::Value`; flushing stdout after every line), returning `REFUSED: <reason>` with `isError: true` on `GateError` without crashing the server.

---

### 5.6 Repository Setup, CI, and Release Pipeline

- **Package layout:** Single Rust crate at repo root (`Cargo.toml`, `Cargo.lock`, `src/`, `tests/`).
- **`release-flow` adoption** (pinned to latest full release tag + SHA of `PineappleEmperor/release-flow`):
  - 4 caller workflows: `.github/workflows/pr-checks.yml`, `.github/workflows/lint-pr.yml`, `.github/workflows/auto-draft-pr.yml`, `.github/workflows/release-drafter.yml`.
  - `.github/release-drafter.yml` (copied verbatim).
  - `.github/dependabot.yml` (`github-actions` + `cargo` ecosystems).
  - `.githooks/commit-msg` (copied verbatim; enabled locally via `git config core.hooksPath .githooks`).
- **Own CI & static release workflow:**
  - `.github/workflows/ci.yml`: runs on `pull_request` and `push` to `main` (no `paths:` filter) with `cargo fmt --all --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, and `cargo run -- sync --check` (dogfooding).
  - `.github/workflows/release-binary.yml`: on `release: published`, builds the static `x86_64-unknown-linux-musl` binary, verifies static linkage via `file ... | grep -q "statically linked"`, and attaches the raw executable `ananas-shield-x86_64-unknown-linux-musl` plus `SHA256SUMS` (standard `sha256sum` format) to the GitHub release so Baton's Step E image builder can fetch and verify a pinned release binary cleanly *(builder/author call — adjustable if Step E adopts a different convention)*.
- **Self-dogfooding:** Repo carries `.agents/shield.toml`, `.agents/governance.toml` (with governing docs governing themselves), and generated harness configs verified by `ananas-shield sync --check`.
- **GitHub bootstrap:** Initial commit(s) follow Conventional Commits (subject-only, no AI trailers); initial push and repo setup go through `git-gate` `repo_setup` (`main.bundle`, `ruleset.json` requiring `pr / CC labelling`, `pr / CC label validation`, `lint / CC title validation`, and `CI`, `actions-policy.json` allowing `pull_request_target` on `.github/workflows/pr-checks.yml` and `.github/workflows/lint-pr.yml`, with `secrets=["RELEASE_TOKEN"]`).

---

## 6. What's Left to the Builder

- Exact Rust crate selection (pinned versions in `Cargo.toml`): e.g. `clap`, `serde`, `serde_json`, `toml`, `globset`, `hmac`, `sha2`, `getrandom`, `regex`, `similar`, `jiff`, `thiserror`, and a lean synchronous JSON-RPC 2.0 stdio loop for `governance-mcp` (zero async runtime, minimal musl binary size, sub-5ms hook startup).
- Internal module layout under `src/` and error handling types.
- Exact `musl` cross-build mechanism in `.github/workflows/release-binary.yml` (`musl-tools` + `x86_64-unknown-linux-musl` target on `ubuntu-latest`).
- Full unit & integration test suite structure porting all applicable `ha-skills` `test_no_git_stash.py` and `test_governance_gate.py` invariants plus cross-harness adapter, `sync --check`, and `verify`/`review-stamp` tests.
