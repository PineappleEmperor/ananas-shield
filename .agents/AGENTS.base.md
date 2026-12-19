# Repository guidelines

## Build and verification

Run these checks before committing or finishing a turn:

- `cargo fmt --all --check`
- `cargo clippy --all-targets -- -D warnings`
- `cargo test`
- `cargo run -- sync --check`

Use `cargo run -- verify` to execute the checks above and record a `HEAD^{tree}`-bound verification stamp under `<git-common-dir>/agent-state/verify/` (falling back to `.tmp/agent-state/verify/` if `.git/` is read-only). When tracked prose files (`*.md`, `**/*.md`, `docs/**`) change relative to `main`, record a review stamp with `cargo run -- review-stamp --verdict pass --reviewer <name>` after a real prose review.

## Rust standards

- `Cargo.toml` enforces `unsafe_code = "forbid"` and denies `clippy::unwrap_used`, `clippy::expect_used`, `clippy::panic`, `clippy::todo`, and `clippy::unimplemented`. Propagate errors with `Result` and `ShieldError` instead of panicking.
- Keep `ananas-shield sync` output deterministic: LF line endings, single trailing newline, sorted JSON keys, and no timestamps or host paths.
- Keep generated hook commands as direct exec invocations (`ananas-shield hook <guard> --harness <name>`) without `bash -c`.

## Configuration and governance

- Edit `.agents/AGENTS.base.md` and `.agents/shield.toml`, then run `cargo run -- sync`. Do not hand-edit generated `AGENTS.md`, `CLAUDE.md`, `.claude/settings.json`, `.mcp.json`, `.agents/hooks.json`, `.agents/mcp_config.json`, or `.gemini/settings.json`.
- `.agents/governance.toml` defines read-before-edit tiers evaluated first-match-wins. For files covered by a tier, call `governance` MCP `get_docs` and `get_file`, then edit via `patch_file`. Direct writes to governed paths are blocked by the `governed_write` hook.
- `README.md` governs itself, `.agents/AGENTS.base.md` is governed by `AGENTS.md`, and generated files (`AGENTS.md`, `CLAUDE.md`, harness JSON configs) are read-only.

## Commits, worktrees, and GitHub boundary

- Enable `.githooks/commit-msg` once per clone with `git config core.hooksPath .githooks`.
- Commit messages follow Conventional Commits: `<type>(<scope>)!: <lowercase imperative>`, subject-only, at most 72 characters, no trailing period, no `and` after `:`, no editorializing words, no AI-attribution trailers, and no `BREAKING CHANGE:` footer (use `!:` instead).
- Do not run `git worktree add` or `EnterWorktree`. Baton creates and manages worktrees.
- Store shared tracked plans in `docs/plans/<slug>.md` with standard `- [ ]` checkboxes.
- Put scratch files in `.tmp/` (git-ignored), never in `/tmp` or `$TMPDIR`.
- All GitHub operations (fetch, push, PRs, issues, releases) go through `git-gate` MCP tools, not `gh` or direct `git push`/`git fetch`.
