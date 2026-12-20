use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{SCHEMA_VERSION, ShieldConfig, SpecConfig, compile_globset};
use crate::error::{Result, ShieldError};
use crate::git::{GitRepo, StampKind, StateStore};
use crate::path::{ensure_no_symlinks_under, rel_posix};
use crate::sync::render::{MARKDOWN_MARKER, normalize_newlines, yaml_quote};

pub const STEP_SPEC_TEMPLATE_PATH: &str = ".agents/step-spec-template.md";
pub(crate) const MAX_SPEC_BYTES: u64 = 1024 * 1024;
const MAX_TEST_FILE_BYTES: u64 = 4 * 1024 * 1024;

const MANDATORY_SECTIONS: &[u8] = &[0, 1, 2, 6, 12, 14];
const FULL_ONLY_SECTIONS: &[u8] = &[3, 4, 5, 7, 8, 9, 10, 11, 13, 15];
const STRIDE_TERMS: &[&str] = &[
    "spoofing",
    "tampering",
    "repudiation",
    "information disclosure",
    "denial of service",
    "elevation of privilege",
];

const SECTION_META: &[(u8, &str, &str)] = &[
    (
        0,
        "Purpose",
        "Who needs this and why; the problem it removes; what they can do afterwards. A constraint that defeats the purpose is a blocker to raise, never a reason to shrink it.",
    ),
    (
        1,
        "Goal",
        "One sentence, plus one runnable check (command and the output that means done).",
    ),
    (
        2,
        "Scope",
        "Every component and file touched, including whoever DECIDES what the change does (caller, client, UI), not only where it runs. Out of scope, said plainly.",
    ),
    (
        3,
        "Interfaces",
        "Consumes / produces, exact names and messages. A wire or file format change carries a version or capability field (or `n/a: <why>`).",
    ),
    (
        4,
        "Inherited wiring",
        "What earlier steps left for this one, listed and counted in the budget (or `n/a: <why>`).",
    ),
    (
        5,
        "Trust boundaries",
        "Per boundary crossed, one line each for: spoofing, tampering, repudiation, information disclosure, denial of service, elevation of privilege (or `n/a: <why>`).",
    ),
    (
        6,
        "Invariants",
        "MUST NEVER / MUST ALWAYS lines, each naming its negative test using `test: `<name>``.",
    ),
    (
        7,
        "Abuse cases",
        "Foreign caller, forged or replayed message, stale or older peer, hostile input, exhaustion (or `n/a: <why>`).",
    ),
    (
        8,
        "Fail-closed order",
        "Cheap refusals before side effects; cleanup after a late refusal; never fall back to a weaker path (or `n/a: <why>`).",
    ),
    (
        9,
        "Lifecycle",
        "Table of states x events (start, stop, restart, crash, sleep/end, switch-off, id change, nobody listening). Every wait has an owner and a timeout (or `n/a: <why>`).",
    ),
    (
        10,
        "Version skew",
        "Old client + new server and the reverse; each outcome; unknown means refuse (or `n/a: <why>`).",
    ),
    (
        11,
        "What shows",
        "Audit lines, alarms, errors the user sees (copy reviewed) (or `n/a: <why>`).",
    ),
    (
        12,
        "Tests first",
        "By level: unit; one seam test end-to-end across the components in 2; negatives from 6-10. Each fails before the code exists.",
    ),
    (
        13,
        "Decisions",
        "Options, choice, consequence (short ADR); open questions for the owner with a recommendation (or `n/a: <why>`).",
    ),
    (
        14,
        "Budget",
        "Non-test lines including section 4; stop rule.",
    ),
    (
        15,
        "Review focus",
        "Key invariants and failure modes from 6-10 copied for the reviewer. Design-review sign-off is recorded out-of-band via `ananas-shield design-stamp` so stamping never mutates the spec hash.",
    ),
];

const STEP_SPEC_CORE_TEMPLATE: &str = r#"# Step spec template

Filled in before any build commit for each plan step and stamped with `ananas-shield design-stamp` after design review.

- **Full step:** `mode: full` in YAML frontmatter; fill all sections `## 0.` through `## 15.` (optional sections may say `n/a: <why>`).
- **Small step** (crosses no trust boundary, adds no state or wait, touches no `always_require_paths`): `mode: small` with `small_reason: "<why>"` in YAML frontmatter; fill sections `0, 1, 2, 6, 12, 14`.
- **Mandatory sections** (`0, 1, 2, 6, 12, 14`) may never be `n/a:`.
- **Design-review sign-off** is stored in `agent-state/design/<spec_sha256>.json` via `ananas-shield design-stamp` (never edited into the spec after stamping).

## Sections

- `## 0. Purpose`: Who needs this and why; the problem it removes; what they can do afterwards. Every later line is judged against it: a constraint that defeats the purpose is a blocker to raise, never a reason to shrink it.
- `## 1. Goal`: One sentence, plus one runnable check (command and the output that means done).
- `## 2. Scope`: Every component and file touched, including whoever DECIDES what the change does (caller, client, UI), not only where it runs. Out of scope, said plainly.
- `## 3. Interfaces`: Consumes / produces, exact names and messages. A wire or file format change carries a version or capability field.
- `## 4. Inherited wiring`: What earlier steps left for this one, listed and counted in the budget.
- `## 5. Trust boundaries`: Per boundary crossed, one line each for spoofing, tampering, repudiation, information disclosure, denial of service, elevation of privilege.
- `## 6. Invariants`: MUST NEVER / MUST ALWAYS lines, each naming its negative test with ``test: `<pattern>` ``.
- `## 7. Abuse cases`: Foreign caller, forged or replayed message, stale or older peer, hostile input, exhaustion.
- `## 8. Fail-closed order`: Cheap refusals before side effects; cleanup after a late refusal; never fall back to a weaker path.
- `## 9. Lifecycle`: Table of states x events (start, stop, restart, crash, sleep/end, switch-off, id change, nobody listening). Each cell gives outcome and test. Every wait has an owner and a timeout, or "none, because".
- `## 10. Version skew`: Old client + new server and the reverse; each outcome; unknown means refuse.
- `## 11. What shows`: Audit lines, alarms, errors the user sees (copy reviewed).
- `## 12. Tests first`: By level: unit; one seam test end-to-end across the components in 2; negatives from 6-10. Each fails before the code exists.
- `## 13. Decisions`: Options, choice, consequence (short ADR); open questions for the owner with a recommendation.
- `## 14. Budget`: Non-test lines including 4; stop rule.
- `## 15. Review focus`: 6-10 copied for the reviewer.

## Process

spec -> design review (strongest model) -> `ananas-shield design-stamp` -> build, tests first -> review against the spec -> `ananas-shield spec-review-stamp` -> fix -> re-review scoped to the fix diff -> project fault list updated."#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpecMode {
    Full,
    Small,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SpecBinding {
    pub path: String,
    pub sha256: String,
    pub mode: SpecMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesignStamp {
    pub schema_version: u32,
    pub spec_path: String,
    pub spec_sha256: String,
    pub verdict: String,
    pub model: String,
    pub reviewer: String,
    pub recorded_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecReviewStamp {
    pub schema_version: u32,
    pub tree_sha: String,
    pub specs: Vec<SpecBinding>,
    pub verdict: String,
    pub reviewer: String,
    pub recorded_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSpec {
    pub path: String,
    pub mode: SpecMode,
    pub small_reason: Option<String>,
    pub sha256: String,
    pub invariant_tests: Vec<String>,
}

pub fn render_step_spec_template(addendum: Option<&str>) -> String {
    let mut out = String::from(MARKDOWN_MARKER);
    out.push_str("\n\n");
    out.push_str(STEP_SPEC_CORE_TEMPLATE);
    out.push('\n');
    if let Some(extra) = addendum {
        let normalized = normalize_newlines(extra);
        let trimmed = normalized.trim_matches('\n');
        if !trimmed.is_empty() {
            out.push_str("\n## Project addendum\n\n");
            out.push_str(trimmed);
            out.push('\n');
        }
    }
    out
}

pub fn spec_sha256(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
}

pub fn run_spec_init(repo_root: &Path, path: &Path, small_reason: Option<&str>) -> Result<PathBuf> {
    if let Some(reason) = small_reason
        && reason.trim().is_empty()
    {
        return Err(ShieldError::InvalidArg(
            "--small reason must not be empty".to_owned(),
        ));
    }

    let canon_root = std::fs::canonicalize(repo_root)?;
    let rel_input = if path.is_absolute() {
        path.strip_prefix(&canon_root)
            .or_else(|_| path.strip_prefix(repo_root))
            .map_err(|_| {
                ShieldError::InvalidArg(format!(
                    "spec path {} must be inside repository root",
                    path.display()
                ))
            })?
    } else {
        path
    };

    let full = ensure_no_symlinks_under(&canon_root, rel_input)?;
    let rel_posix = rel_posix(&canon_root, &full)?;
    if rel_posix.is_empty() {
        return Err(ShieldError::InvalidArg(
            "spec path must not be repository root".to_owned(),
        ));
    }

    if let Some(cfg) = ShieldConfig::load_optional(&canon_root)?
        && cfg.spec.enabled
    {
        let matcher = compile_globset("spec.spec_paths", &cfg.spec.spec_paths)?;
        if !matcher.is_match(&rel_posix) {
            return Err(ShieldError::InvalidArg(format!(
                "spec path {rel_posix:?} does not match configured spec.spec_paths {:?}",
                cfg.spec.spec_paths
            )));
        }
    }

    let rendered = render_spec_scaffold(small_reason);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let verified = ensure_no_symlinks_under(&canon_root, Path::new(&rel_posix))?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&verified)
        .map_err(|err| {
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                ShieldError::InvalidArg(format!(
                    "spec file {rel_posix:?} already exists; refusing to overwrite"
                ))
            } else {
                err.into()
            }
        })?;
    file.write_all(rendered.as_bytes())?;
    file.sync_all()?;
    Ok(PathBuf::from(rel_posix))
}

fn render_spec_scaffold(small_reason: Option<&str>) -> String {
    let mut out = String::from("---\n");
    let sections: &[u8] = if let Some(reason) = small_reason {
        out.push_str("mode: small\n");
        out.push_str("small_reason: ");
        out.push_str(&yaml_quote(reason.trim()));
        out.push('\n');
        MANDATORY_SECTIONS
    } else {
        out.push_str("mode: full\n");
        &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15]
    };
    out.push_str("---\n");

    for &num in sections {
        if let Some((_, title, prompt)) = SECTION_META.iter().find(|(n, _, _)| *n == num) {
            out.push_str(&format!("\n## {num}. {title}\n\n<!-- {prompt} -->\n"));
        }
    }
    out
}

pub fn check_spec_content(rel_path: &str, content: &str) -> Result<ParsedSpec> {
    if content.len() as u64 > MAX_SPEC_BYTES {
        return Err(ShieldError::Config(format!(
            "{rel_path}: spec exceeds maximum readable size ({MAX_SPEC_BYTES} bytes)"
        )));
    }
    if content.contains('\r') {
        return Err(ShieldError::Config(format!(
            "{rel_path}: spec must use LF line endings (CRLF found)"
        )));
    }

    let (mode, small_reason, body) = parse_frontmatter(rel_path, content)?;
    let sections = parse_sections(rel_path, body)?;

    let required: Vec<u8> = match mode {
        SpecMode::Small => MANDATORY_SECTIONS.to_vec(),
        SpecMode::Full => {
            let mut all = MANDATORY_SECTIONS.to_vec();
            all.extend_from_slice(FULL_ONLY_SECTIONS);
            all.sort_unstable();
            all
        }
    };

    for num in required {
        let Some(raw_body) = sections.get(&num) else {
            return Err(ShieldError::Config(format!(
                "{rel_path}: missing required section `## {num}.`"
            )));
        };
        let cleaned = strip_html_comments(raw_body);
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            return Err(ShieldError::Config(format!(
                "{rel_path}: section `## {num}.` must not be empty"
            )));
        }

        let is_mandatory = MANDATORY_SECTIONS.contains(&num);
        if let Some(na_rest) = strip_na_prefix(trimmed) {
            if is_mandatory {
                return Err(ShieldError::Config(format!(
                    "{rel_path}: mandatory section `## {num}.` cannot be marked n/a"
                )));
            }
            if !has_na_reason(na_rest) {
                return Err(ShieldError::Config(format!(
                    "{rel_path}: section `## {num}.` uses n/a without `: <why>` reason"
                )));
            }
        } else if num == 5 {
            let lower = trimmed.to_ascii_lowercase();
            let missing: Vec<&str> = STRIDE_TERMS
                .iter()
                .copied()
                .filter(|term| !lower.contains(term))
                .collect();
            if !missing.is_empty() {
                return Err(ShieldError::Config(format!(
                    "{rel_path}: section `## 5.` must cover all STRIDE threats (missing: {}) or say `n/a: <why>`",
                    missing.join(", ")
                )));
            }
        }
    }

    let invariant_tests = sections
        .get(&6)
        .map(|raw| extract_invariant_test_markers(&strip_html_comments(raw)))
        .unwrap_or_default();

    Ok(ParsedSpec {
        path: rel_path.to_owned(),
        mode,
        small_reason,
        sha256: spec_sha256(content.as_bytes()),
        invariant_tests,
    })
}

pub fn run_spec_check(repo_root: &Path, path: &Path, verify_tests: bool) -> Result<ParsedSpec> {
    let canon_root = std::fs::canonicalize(repo_root)?;
    let rel_input = if path.is_absolute() {
        path.strip_prefix(&canon_root)
            .or_else(|_| path.strip_prefix(repo_root))
            .map_err(|_| {
                ShieldError::InvalidArg(format!(
                    "spec path {} must be inside repository root",
                    path.display()
                ))
            })?
    } else {
        path
    };
    let resolved = ensure_no_symlinks_under(&canon_root, rel_input)?;
    let rel_posix = rel_posix(&canon_root, &resolved)?;
    if rel_posix.is_empty() {
        return Err(ShieldError::InvalidArg(
            "spec path must not be repository root".to_owned(),
        ));
    }
    let content = read_bounded_utf8(&resolved, &rel_posix, MAX_SPEC_BYTES)?;
    let parsed = check_spec_content(&rel_posix, &content)?;

    if verify_tests {
        let repo = GitRepo::discover(&canon_root)?;
        let cfg = ShieldConfig::load(&repo.toplevel)?;
        verify_invariant_tests(&repo, &cfg.spec, &parsed)?;
    }

    Ok(parsed)
}

pub fn run_spec_check_changed(
    repo_root: &Path,
    base_override: Option<&str>,
    verify_tests: bool,
) -> Result<Vec<SpecBinding>> {
    let repo = GitRepo::discover(repo_root)?;
    let cfg = ShieldConfig::load(&repo.toplevel)?;
    let base_ref = base_override.unwrap_or(&cfg.verify.base_branch);
    // Pass explicit Some(base_ref) so stateless CI fails closed if base_ref is missing.
    let changed_all = repo.changed_files_filtered(Some(base_ref), &cfg.verify.base_branch, None)?;
    let changed_amcr =
        repo.changed_files_filtered(Some(base_ref), &cfg.verify.base_branch, Some("AMCR"))?;

    let spec_matcher = compile_globset("spec.spec_paths", &cfg.spec.spec_paths)?;
    let always_matcher =
        compile_globset("spec.always_require_paths", &cfg.spec.always_require_paths)?;

    let bindings = collect_head_spec_bindings(&repo, &cfg.spec, &changed_amcr, verify_tests)?;

    let non_spec_changed: Vec<&String> = changed_all
        .iter()
        .filter(|p| !spec_matcher.is_match(p.as_str()) && p.as_str() != STEP_SPEC_TEMPLATE_PATH)
        .collect();
    let always_hits: Vec<&str> = non_spec_changed
        .iter()
        .map(|p| p.as_str())
        .filter(|p| always_matcher.is_match(p))
        .collect();

    if !always_hits.is_empty() && !bindings.iter().any(|b| b.mode == SpecMode::Full) {
        return Err(ShieldError::Config(format!(
            "changed file(s) matching spec.always_require_paths ({}) require a mode: full step spec under {:?}",
            always_hits.join(", "),
            cfg.spec.spec_paths
        )));
    }

    Ok(bindings)
}

pub fn collect_head_spec_bindings(
    repo: &GitRepo,
    spec_cfg: &SpecConfig,
    changed_amcr: &[String],
    verify_tests: bool,
) -> Result<Vec<SpecBinding>> {
    let spec_matcher = compile_globset("spec.spec_paths", &spec_cfg.spec_paths)?;
    let mut bindings = Vec::new();
    for rel in changed_amcr {
        if !spec_matcher.is_match(rel) {
            continue;
        }
        let Some(bytes) = repo.regular_tree_blob("HEAD", rel, MAX_SPEC_BYTES)? else {
            return Err(ShieldError::Git(format!(
                "{rel}: changed spec path is missing from HEAD tree"
            )));
        };
        let content = String::from_utf8(bytes)
            .map_err(|err| ShieldError::Config(format!("{rel}: spec is not valid UTF-8: {err}")))?;
        let parsed = check_spec_content(rel, &content)?;
        if verify_tests {
            verify_invariant_tests_in_head(repo, spec_cfg, &parsed)?;
        }
        bindings.push(SpecBinding {
            path: parsed.path,
            sha256: parsed.sha256,
            mode: parsed.mode,
        });
    }
    bindings.sort();
    bindings.dedup();
    Ok(bindings)
}

pub fn run_design_stamp(
    repo_root: &Path,
    spec_path: &Path,
    verdict: Option<&str>,
    verdict_file: Option<&Path>,
    model: Option<&str>,
    reviewer: &str,
) -> Result<DesignStamp> {
    if verdict.is_some() && verdict_file.is_some() {
        return Err(ShieldError::InvalidArg(
            "pass either --verdict or --verdict-file, not both".to_owned(),
        ));
    }
    if reviewer.trim().is_empty() {
        return Err(ShieldError::InvalidArg(
            "reviewer must not be empty".to_owned(),
        ));
    }

    let repo = GitRepo::discover(repo_root)?;
    // Always run pre-build structural spec-check (fail-closed) before stamping.
    let parsed = run_spec_check(&repo.toplevel, spec_path, false)?;

    let (resolved_verdict, resolved_model) = if let Some(vf_path) = verdict_file {
        let text = std::fs::read_to_string(vf_path)?;
        parse_design_verdict_file(&text, &parsed.sha256, model)?
    } else if let Some(raw_verdict) = verdict {
        let v = normalize_verdict(raw_verdict)?;
        let m = model
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ShieldError::InvalidArg(
                    "--model <name> is required when using --verdict".to_owned(),
                )
            })?
            .to_owned();
        (v, m)
    } else {
        return Err(ShieldError::InvalidArg(
            "pass either --verdict <pass|fail> or --verdict-file <path>".to_owned(),
        ));
    };

    let stamp = DesignStamp {
        schema_version: SCHEMA_VERSION,
        spec_path: parsed.path,
        spec_sha256: parsed.sha256.clone(),
        verdict: resolved_verdict,
        model: resolved_model,
        reviewer: reviewer.to_owned(),
        recorded_at: jiff::Timestamp::now().to_string(),
    };

    StateStore::for_repo(&repo).write_json(StampKind::Design, &parsed.sha256, &stamp)?;
    Ok(stamp)
}

pub fn run_spec_review_stamp(
    repo_root: &Path,
    verdict: Option<&str>,
    verdict_file: Option<&Path>,
    reviewer: &str,
    base_override: Option<&str>,
) -> Result<SpecReviewStamp> {
    if verdict.is_some() && verdict_file.is_some() {
        return Err(ShieldError::InvalidArg(
            "pass either --verdict or --verdict-file, not both".to_owned(),
        ));
    }
    if reviewer.trim().is_empty() {
        return Err(ShieldError::InvalidArg(
            "reviewer must not be empty".to_owned(),
        ));
    }

    let repo = GitRepo::discover(repo_root)?;
    let cfg = ShieldConfig::load(&repo.toplevel)?;
    let tree_sha = repo
        .head_tree()?
        .ok_or_else(|| ShieldError::Git("HEAD has no commits yet".to_owned()))?;

    let changed_amcr =
        repo.changed_files_filtered(base_override, &cfg.verify.base_branch, Some("AMCR"))?;
    let specs = collect_head_spec_bindings(&repo, &cfg.spec, &changed_amcr, false)?;
    if specs.is_empty() {
        return Err(ShieldError::InvalidArg(format!(
            "no changed step specs found under {:?}",
            cfg.spec.spec_paths
        )));
    }

    let resolved_verdict = if let Some(vf_path) = verdict_file {
        let text = std::fs::read_to_string(vf_path)?;
        parse_spec_review_verdict_file(&text, &tree_sha, &specs)?
    } else if let Some(raw) = verdict {
        normalize_verdict(raw)?
    } else {
        return Err(ShieldError::InvalidArg(
            "pass either --verdict <pass|fail> or --verdict-file <path>".to_owned(),
        ));
    };

    let stamp = SpecReviewStamp {
        schema_version: SCHEMA_VERSION,
        tree_sha: tree_sha.clone(),
        specs,
        verdict: resolved_verdict,
        reviewer: reviewer.to_owned(),
        recorded_at: jiff::Timestamp::now().to_string(),
    };

    StateStore::for_repo(&repo).write_json(StampKind::SpecReview, &tree_sha, &stamp)?;
    Ok(stamp)
}

pub fn verify_invariant_tests(
    repo: &GitRepo,
    spec_cfg: &SpecConfig,
    parsed: &ParsedSpec,
) -> Result<()> {
    if parsed.invariant_tests.is_empty() {
        return Ok(());
    }
    if spec_cfg.test_paths.is_empty() {
        return Err(ShieldError::Config(
            "spec.check_invariant_tests requires non-empty spec.test_paths".to_owned(),
        ));
    }

    let canon_root = std::fs::canonicalize(&repo.toplevel)?;
    let test_matcher = compile_globset("spec.test_paths", &spec_cfg.test_paths)?;
    let spec_matcher = compile_globset("spec.spec_paths", &spec_cfg.spec_paths)?;
    let tracked = repo.tracked_files()?;

    let mut remaining: BTreeSet<&str> = parsed.invariant_tests.iter().map(String::as_str).collect();

    for rel in tracked {
        if remaining.is_empty() {
            break;
        }
        if !test_matcher.is_match(&rel) || spec_matcher.is_match(&rel) {
            continue;
        }
        let Ok(abs) = ensure_no_symlinks_under(&canon_root, Path::new(&rel)) else {
            continue;
        };
        let Ok(text) = read_bounded_utf8(&abs, &rel, MAX_TEST_FILE_BYTES) else {
            continue;
        };
        remaining.retain(|pattern| !text.contains(*pattern));
    }

    if !remaining.is_empty() {
        let missing: Vec<&str> = remaining.into_iter().collect();
        return Err(ShieldError::Config(format!(
            "{}: invariant test(s) not found in files matching spec.test_paths: {}",
            parsed.path,
            missing.join(", ")
        )));
    }
    Ok(())
}

pub fn verify_invariant_tests_in_head(
    repo: &GitRepo,
    spec_cfg: &SpecConfig,
    parsed: &ParsedSpec,
) -> Result<()> {
    if parsed.invariant_tests.is_empty() {
        return Ok(());
    }
    if spec_cfg.test_paths.is_empty() {
        return Err(ShieldError::Config(
            "spec.check_invariant_tests requires non-empty spec.test_paths".to_owned(),
        ));
    }

    let test_matcher = compile_globset("spec.test_paths", &spec_cfg.test_paths)?;
    let spec_matcher = compile_globset("spec.spec_paths", &spec_cfg.spec_paths)?;
    let entries = repo.head_tree_entries()?;

    let mut remaining: BTreeSet<&str> = parsed.invariant_tests.iter().map(String::as_str).collect();

    for entry in entries {
        if remaining.is_empty() {
            break;
        }
        if entry.kind != "blob" || (entry.mode != "100644" && entry.mode != "100755") {
            continue;
        }
        if entry.size.is_none_or(|size| size > MAX_TEST_FILE_BYTES) {
            continue;
        }
        if !test_matcher.is_match(&entry.path) || spec_matcher.is_match(&entry.path) {
            continue;
        }
        let Ok(bytes) = repo.object_bytes(&entry.object) else {
            continue;
        };
        if bytes.len() as u64 > MAX_TEST_FILE_BYTES {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        remaining.retain(|pattern| !text.contains(*pattern));
    }

    if !remaining.is_empty() {
        let missing: Vec<&str> = remaining.into_iter().collect();
        return Err(ShieldError::Config(format!(
            "{}: invariant test(s) not found in HEAD files matching spec.test_paths: {}",
            parsed.path,
            missing.join(", ")
        )));
    }
    Ok(())
}

fn parse_frontmatter<'a>(
    rel_path: &str,
    content: &'a str,
) -> Result<(SpecMode, Option<String>, &'a str)> {
    let mut lines = content.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return Err(ShieldError::Config(format!(
            "{rel_path}: spec file is empty"
        )));
    };
    if first.trim_end_matches('\n') != "---" {
        return Err(ShieldError::Config(format!(
            "{rel_path}: spec must begin with YAML frontmatter (`---`)"
        )));
    }

    let mut mode: Option<SpecMode> = None;
    let mut small_reason: Option<String> = None;
    let mut offset = first.len();
    let mut closed = false;

    for line in lines {
        offset += line.len();
        let trimmed = line.trim_end_matches('\n').trim();
        if trimmed == "---" {
            closed = true;
            break;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, raw_val)) = trimmed.split_once(':') else {
            return Err(ShieldError::Config(format!(
                "{rel_path}: invalid frontmatter line {trimmed:?}"
            )));
        };
        let key = key.trim();
        let val = unquote_yaml_scalar(raw_val.trim());
        match key {
            "mode" => {
                if mode.is_some() {
                    return Err(ShieldError::Config(format!(
                        "{rel_path}: duplicate frontmatter key `mode`"
                    )));
                }
                mode = Some(match val.as_str() {
                    "full" => SpecMode::Full,
                    "small" => SpecMode::Small,
                    other => {
                        return Err(ShieldError::Config(format!(
                            "{rel_path}: invalid frontmatter mode {other:?} (expected \"full\" or \"small\")"
                        )));
                    }
                });
            }
            "small_reason" => {
                if small_reason.is_some() {
                    return Err(ShieldError::Config(format!(
                        "{rel_path}: duplicate frontmatter key `small_reason`"
                    )));
                }
                small_reason = Some(val);
            }
            other => {
                return Err(ShieldError::Config(format!(
                    "{rel_path}: unknown frontmatter key {other:?}"
                )));
            }
        }
    }

    if !closed {
        return Err(ShieldError::Config(format!(
            "{rel_path}: unclosed YAML frontmatter (missing closing `---`)"
        )));
    }

    let mode = mode.ok_or_else(|| {
        ShieldError::Config(format!(
            "{rel_path}: frontmatter missing required `mode: full|small`"
        ))
    })?;
    if mode == SpecMode::Small
        && small_reason
            .as_deref()
            .is_none_or(|reason| reason.trim().is_empty())
    {
        return Err(ShieldError::Config(format!(
            "{rel_path}: mode: small requires a non-empty `small_reason`"
        )));
    }

    Ok((mode, small_reason, &content[offset..]))
}

fn unquote_yaml_scalar(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return raw[1..raw.len() - 1].replace("''", "'");
    }
    raw.to_owned()
}

fn parse_sections(rel_path: &str, body: &str) -> Result<BTreeMap<u8, String>> {
    let mut sections: BTreeMap<u8, String> = BTreeMap::new();
    let mut current: Option<u8> = None;
    let mut active_fence: Option<(char, usize)> = None;

    for line in body.split('\n') {
        let trimmed = line.trim_start();
        if let Some((fence_ch, fence_len)) = active_fence {
            if is_closing_fence(trimmed, fence_ch, fence_len) {
                active_fence = None;
            }
            if let Some(num) = current
                && let Some(buf) = sections.get_mut(&num)
            {
                buf.push_str(line);
                buf.push('\n');
            }
            continue;
        }

        if let Some(fence) = parse_opening_fence(trimmed) {
            active_fence = Some(fence);
            if let Some(num) = current
                && let Some(buf) = sections.get_mut(&num)
            {
                buf.push_str(line);
                buf.push('\n');
            }
            continue;
        }

        if let Some(num) = parse_section_heading(line) {
            if sections.contains_key(&num) {
                return Err(ShieldError::Config(format!(
                    "{rel_path}: duplicate section heading `## {num}.`"
                )));
            }
            sections.insert(num, String::new());
            current = Some(num);
            continue;
        }

        if let Some(num) = current
            && let Some(buf) = sections.get_mut(&num)
        {
            buf.push_str(line);
            buf.push('\n');
        }
    }

    Ok(sections)
}

fn parse_opening_fence(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    // CommonMark §4.5: backtick code fence info strings cannot contain backticks.
    if first == '`' && trimmed[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_closing_fence(trimmed: &str, fence_ch: char, min_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == fence_ch).count();
    count >= min_len && trimmed[count..].trim().is_empty()
}

fn parse_section_heading(line: &str) -> Option<u8> {
    let rest = line.strip_prefix("## ")?;
    let (digits, after_dot) = rest.split_once('.')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if !after_dot.is_empty() && !after_dot.starts_with(' ') {
        return None;
    }
    let num: u8 = digits.parse().ok()?;
    if num <= 15 { Some(num) } else { None }
}

fn strip_html_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_fence: Option<(char, usize)> = None;
    let mut in_comment = false;

    for raw_line in input.split_inclusive('\n') {
        let (line, newline) = match raw_line.strip_suffix('\n') {
            Some(stripped) => (stripped, "\n"),
            None => (raw_line, ""),
        };

        if let Some((fence_ch, fence_len)) = in_fence {
            out.push_str(raw_line);
            if is_closing_fence(line.trim_start(), fence_ch, fence_len) {
                in_fence = None;
            }
            continue;
        }

        if !in_comment && let Some(fence) = parse_opening_fence(line.trim_start()) {
            in_fence = Some(fence);
            out.push_str(raw_line);
            continue;
        }

        let bytes = line.as_bytes();
        let mut idx = 0;
        while idx < bytes.len() {
            if in_comment {
                if let Some(end_rel) = line[idx..].find("-->") {
                    idx += end_rel + 3;
                    in_comment = false;
                } else {
                    idx = bytes.len();
                }
            } else if bytes[idx] == b'`' {
                let mut run = 0;
                while idx + run < bytes.len() && bytes[idx + run] == b'`' {
                    run += 1;
                }
                if let Some(close_rel) = find_closing_backticks(&line[idx + run..], run) {
                    let end = idx + run + close_rel + run;
                    out.push_str(&line[idx..end]);
                    idx = end;
                } else {
                    out.push_str(&line[idx..idx + run]);
                    idx += run;
                }
            } else if line[idx..].starts_with("<!--") {
                idx += 4;
                in_comment = true;
            } else if let Some(ch) = line[idx..].chars().next() {
                out.push(ch);
                idx += ch.len_utf8();
            } else {
                break;
            }
        }

        if !in_comment {
            out.push_str(newline);
        }
    }

    out
}

fn find_closing_backticks(s: &str, count: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            if i - start == count {
                return Some(start);
            }
        } else {
            i += 1;
        }
    }
    None
}

fn strip_na_prefix(trimmed: &str) -> Option<&str> {
    let head = trimmed.get(..3)?;
    if !head.eq_ignore_ascii_case("n/a") {
        return None;
    }
    let rest = &trimmed[3..];
    if rest.is_empty()
        || rest.starts_with(':')
        || rest.starts_with(' ')
        || rest.starts_with('\t')
        || rest.starts_with('\n')
    {
        Some(rest)
    } else {
        None
    }
}

fn has_na_reason(na_rest: &str) -> bool {
    let Some(after_colon) = na_rest.trim_start().strip_prefix(':') else {
        return false;
    };
    !after_colon.trim().is_empty()
}

fn extract_invariant_test_markers(section_body: &str) -> Vec<String> {
    static TEST_MARKER_RE: LazyLock<std::result::Result<Regex, regex::Error>> =
        LazyLock::new(|| Regex::new(r"(?i)\btest:[ \t]*`([^`\n]+)`"));
    let Ok(re) = TEST_MARKER_RE.as_ref() else {
        return Vec::new();
    };
    let mut tests = BTreeSet::new();
    for caps in re.captures_iter(section_body) {
        if let Some(m) = caps.get(1) {
            let trimmed = m.as_str().trim();
            if !trimmed.is_empty() {
                tests.insert(trimmed.to_owned());
            }
        }
    }
    tests.into_iter().collect()
}

fn normalize_verdict(raw: &str) -> Result<String> {
    match raw.to_ascii_lowercase().as_str() {
        "pass" => Ok("pass".to_owned()),
        "fail" => Ok("fail".to_owned()),
        _ => Err(ShieldError::InvalidArg(format!(
            "invalid verdict {raw:?}: expected \"pass\" or \"fail\""
        ))),
    }
}

fn parse_design_verdict_file(
    text: &str,
    expected_sha256: &str,
    model_arg: Option<&str>,
) -> Result<(String, String)> {
    static VERDICT_RE: LazyLock<std::result::Result<Regex, regex::Error>> =
        LazyLock::new(|| Regex::new(r"(?im)^VERDICT:[ \t]*(.*?)[ \t]*\r?$"));
    static SHA_RE: LazyLock<std::result::Result<Regex, regex::Error>> =
        LazyLock::new(|| Regex::new(r"(?im)^SPEC_SHA256:[ \t]*(.*?)[ \t]*\r?$"));
    static MODEL_RE: LazyLock<std::result::Result<Regex, regex::Error>> =
        LazyLock::new(|| Regex::new(r"(?im)^MODEL:[ \t]*(.*?)[ \t]*\r?$"));

    let verdict_re = VERDICT_RE.as_ref().map_err(|err| {
        ShieldError::InvalidArg(format!("failed to compile verdict regex: {err}"))
    })?;
    let sha_re = SHA_RE
        .as_ref()
        .map_err(|err| ShieldError::InvalidArg(format!("failed to compile sha regex: {err}")))?;
    let model_re = MODEL_RE
        .as_ref()
        .map_err(|err| ShieldError::InvalidArg(format!("failed to compile model regex: {err}")))?;

    let mut seen_sha = false;
    for caps in sha_re.captures_iter(text) {
        if seen_sha {
            return Err(ShieldError::InvalidArg(
                "design verdict file must not contain duplicate SPEC_SHA256 lines".to_owned(),
            ));
        }
        seen_sha = true;
        let raw_sha = caps.get(1).map_or("", |m| m.as_str()).trim();
        let valid_hex = raw_sha.len() == 64 && raw_sha.bytes().all(|b| b.is_ascii_hexdigit());
        if !valid_hex {
            return Err(ShieldError::InvalidArg(format!(
                "design verdict file contains invalid SPEC_SHA256 {raw_sha:?}"
            )));
        }
        let lowered = raw_sha.to_ascii_lowercase();
        if lowered != expected_sha256 {
            return Err(ShieldError::InvalidArg(format!(
                "design verdict file SPEC_SHA256 mismatch: expected {expected_sha256}, got {lowered}"
            )));
        }
    }
    if !seen_sha {
        return Err(ShieldError::InvalidArg(
            "design verdict file must contain a 'SPEC_SHA256: <64-hex>' line".to_owned(),
        ));
    }

    let mut file_model: Option<String> = None;
    for caps in model_re.captures_iter(text) {
        if file_model.is_some() {
            return Err(ShieldError::InvalidArg(
                "design verdict file must not contain duplicate MODEL lines".to_owned(),
            ));
        }
        let raw_model = caps.get(1).map_or("", |m| m.as_str()).trim();
        if raw_model.is_empty() {
            return Err(ShieldError::InvalidArg(
                "design verdict file MODEL line must not be empty".to_owned(),
            ));
        }
        file_model = Some(raw_model.to_owned());
    }

    let resolved_model = match (
        file_model,
        model_arg.map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(fm), Some(cm)) if fm != cm => {
            return Err(ShieldError::InvalidArg(format!(
                "MODEL mismatch between --model ({cm:?}) and verdict file ({fm:?})"
            )));
        }
        (Some(fm), _) => fm,
        (None, Some(cm)) => cm.to_owned(),
        (None, None) => {
            return Err(ShieldError::InvalidArg(
                "design verdict file must contain a 'MODEL: <name>' line (or pass --model)"
                    .to_owned(),
            ));
        }
    };

    let mut verdict: Option<String> = None;
    for caps in verdict_re.captures_iter(text) {
        if verdict.is_some() {
            return Err(ShieldError::InvalidArg(
                "design verdict file must not contain duplicate VERDICT lines".to_owned(),
            ));
        }
        let raw_verdict = caps.get(1).map_or("", |m| m.as_str()).trim();
        verdict = Some(normalize_verdict(raw_verdict)?);
    }

    let resolved_verdict = verdict.ok_or_else(|| {
        ShieldError::InvalidArg(
            "design verdict file must contain a 'VERDICT: pass|fail' line".to_owned(),
        )
    })?;

    Ok((resolved_verdict, resolved_model))
}

fn parse_spec_review_verdict_file(
    text: &str,
    expected_tree_sha: &str,
    specs: &[SpecBinding],
) -> Result<String> {
    static VERDICT_RE: LazyLock<std::result::Result<Regex, regex::Error>> =
        LazyLock::new(|| Regex::new(r"(?im)^VERDICT:[ \t]*(.*?)[ \t]*\r?$"));
    static TREE_RE: LazyLock<std::result::Result<Regex, regex::Error>> =
        LazyLock::new(|| Regex::new(r"(?im)^TREE_SHA:[ \t]*(.*?)[ \t]*\r?$"));
    static SHA_RE: LazyLock<std::result::Result<Regex, regex::Error>> =
        LazyLock::new(|| Regex::new(r"(?im)^SPEC_SHA256:[ \t]*(.*?)[ \t]*\r?$"));

    let verdict_re = VERDICT_RE.as_ref().map_err(|err| {
        ShieldError::InvalidArg(format!("failed to compile verdict regex: {err}"))
    })?;
    let tree_re = TREE_RE
        .as_ref()
        .map_err(|err| ShieldError::InvalidArg(format!("failed to compile tree regex: {err}")))?;
    let sha_re = SHA_RE
        .as_ref()
        .map_err(|err| ShieldError::InvalidArg(format!("failed to compile sha regex: {err}")))?;

    let mut seen_tree = false;
    for caps in tree_re.captures_iter(text) {
        if seen_tree {
            return Err(ShieldError::InvalidArg(
                "verdict file must not contain duplicate TREE_SHA lines".to_owned(),
            ));
        }
        seen_tree = true;
        let raw = caps.get(1).map_or("", |m| m.as_str()).trim();
        let valid_hex =
            (raw.len() == 40 || raw.len() == 64) && raw.bytes().all(|b| b.is_ascii_hexdigit());
        if !valid_hex {
            return Err(ShieldError::InvalidArg(format!(
                "verdict file contains invalid TREE_SHA {raw:?}"
            )));
        }
        let lowered = raw.to_ascii_lowercase();
        if lowered != expected_tree_sha {
            return Err(ShieldError::InvalidArg(format!(
                "verdict file TREE_SHA mismatch: expected {expected_tree_sha}, got {lowered}"
            )));
        }
    }

    let known_shas: BTreeSet<&str> = specs.iter().map(|s| s.sha256.as_str()).collect();
    for caps in sha_re.captures_iter(text) {
        let raw = caps.get(1).map_or("", |m| m.as_str()).trim();
        let valid_hex = raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit());
        if !valid_hex {
            return Err(ShieldError::InvalidArg(format!(
                "verdict file contains invalid SPEC_SHA256 {raw:?}"
            )));
        }
        let lowered = raw.to_ascii_lowercase();
        if !known_shas.contains(lowered.as_str()) {
            return Err(ShieldError::InvalidArg(format!(
                "verdict file SPEC_SHA256 {lowered} does not match any active spec"
            )));
        }
    }

    let mut verdict: Option<String> = None;
    for caps in verdict_re.captures_iter(text) {
        if verdict.is_some() {
            return Err(ShieldError::InvalidArg(
                "verdict file must not contain duplicate VERDICT lines".to_owned(),
            ));
        }
        let raw = caps.get(1).map_or("", |m| m.as_str()).trim();
        verdict = Some(normalize_verdict(raw)?);
    }

    verdict.ok_or_else(|| {
        ShieldError::InvalidArg("verdict file must contain a 'VERDICT: pass|fail' line".to_owned())
    })
}

fn read_bounded_utf8(abs: &Path, rel: &str, max_bytes: u64) -> Result<String> {
    let meta = std::fs::symlink_metadata(abs)
        .map_err(|err| ShieldError::Config(format!("failed to inspect {rel}: {err}")))?;
    if !meta.file_type().is_file() {
        return Err(ShieldError::Config(format!("{rel} is not a regular file")));
    }
    if meta.len() > max_bytes {
        return Err(ShieldError::Config(format!(
            "{rel} exceeds maximum readable size ({max_bytes} bytes)"
        )));
    }
    let bytes = std::fs::read(abs)?;
    String::from_utf8(bytes)
        .map_err(|err| ShieldError::Config(format!("{rel} is not valid UTF-8: {err}")))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
