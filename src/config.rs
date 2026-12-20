use std::collections::{BTreeSet, HashSet};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};

use crate::error::{Result, ShieldError};
use crate::path::{resolve_path_to_repo, strip_leading_dot_slash};

pub const SCHEMA_VERSION: u32 = 1;
const DEFAULT_BASE_BRANCH: &str = "main";
const DEFAULT_GOVERNANCE_CONFIG: &str = ".agents/governance.toml";
const DEFAULT_ROTATION_SECONDS: u64 = 3600;
const DEFAULT_PROSE_PATHS: &[&str] = &["*.md", "**/*.md", "docs/**"];
const DEFAULT_SPEC_PATHS: &[&str] = &["docs/specs/**/*.md"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    Claude,
    Gemini,
    Antigravity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleTrigger {
    Glob,
    AlwaysOn,
    ModelDecision,
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShieldConfig {
    pub schema_version: u32,
    pub harnesses: Vec<Harness>,
    #[serde(default)]
    pub instructions: Option<InstructionsConfig>,
    #[serde(default)]
    pub hooks: HooksConfig,
    #[serde(default)]
    pub verify: VerifyConfig,
    #[serde(default)]
    pub governance: GovernanceSection,
    #[serde(default)]
    pub spec: SpecConfig,
    #[serde(default)]
    pub worktree: WorktreeConfig,
    #[serde(default)]
    pub rules: Vec<RuleConfig>,
}

impl ShieldConfig {
    pub fn load(repo_root: &Path) -> Result<Self> {
        let path = repo_root.join(".agents").join("shield.toml");
        let text = std::fs::read_to_string(&path)?;
        Self::from_toml(&text)
    }

    pub fn load_optional(repo_root: &Path) -> Result<Option<Self>> {
        let path = repo_root.join(".agents").join("shield.toml");
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::from_toml(&text).map(Some),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    pub fn from_toml(text: &str) -> Result<Self> {
        let mut cfg: Self =
            toml::from_str(text).map_err(|err| ShieldError::Config(err.to_string()))?;
        cfg.validate_and_normalize()?;
        Ok(cfg)
    }

    fn validate_and_normalize(&mut self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(ShieldError::Config(format!(
                "unsupported shield.toml schema_version {} (expected {SCHEMA_VERSION})",
                self.schema_version
            )));
        }

        let mut seen_harnesses = HashSet::new();
        self.harnesses.retain(|h| seen_harnesses.insert(*h));
        if self.harnesses.is_empty() {
            return Err(ShieldError::Config(
                "harnesses must contain at least one harness".to_owned(),
            ));
        }

        if let Some(instructions) = &self.instructions {
            validate_source_xor_content(
                "instructions",
                instructions.source.as_deref(),
                instructions.content.as_deref(),
            )?;
        }

        let base_branch = &self.verify.base_branch;
        if base_branch.trim().is_empty()
            || base_branch.trim_start().starts_with('-')
            || base_branch.contains('\0')
        {
            return Err(ShieldError::Config(format!(
                "verify.base_branch {base_branch:?} must not be empty, start with '-', or contain NUL"
            )));
        }

        for pattern in &self.verify.prose_paths {
            validate_glob("verify.prose_paths", pattern)?;
        }

        validate_relative_path("governance", "config", &self.governance.config)?;

        if self.spec.addendum_source.is_some() && self.spec.addendum_content.is_some() {
            return Err(ShieldError::Config(
                "spec: set at most one of addendum_source or addendum_content, not both".to_owned(),
            ));
        }
        if let Some(src) = self.spec.addendum_source.as_deref() {
            validate_relative_path("spec", "addendum_source", src)?;
        }
        if self.spec.enabled && self.spec.spec_paths.is_empty() {
            return Err(ShieldError::Config(
                "spec.spec_paths must not be empty when spec.enabled = true".to_owned(),
            ));
        }
        for pattern in &self.spec.spec_paths {
            validate_glob("spec.spec_paths", pattern)?;
        }
        for pattern in &self.spec.always_require_paths {
            validate_glob("spec.always_require_paths", pattern)?;
        }
        for pattern in &self.spec.test_paths {
            validate_glob("spec.test_paths", pattern)?;
        }

        let mut seen_rule_ids = HashSet::new();
        for rule in &self.rules {
            if !is_valid_rule_id(&rule.id) {
                return Err(ShieldError::Config(format!(
                    "invalid rule id {:?}: must match ^[a-z0-9][a-z0-9_-]*$",
                    rule.id
                )));
            }
            if !seen_rule_ids.insert(rule.id.as_str()) {
                return Err(ShieldError::Config(format!(
                    "duplicate rule id {:?}",
                    rule.id
                )));
            }
            match rule.trigger {
                RuleTrigger::Glob => {
                    if rule.paths.is_empty() {
                        return Err(ShieldError::Config(format!(
                            "rule {:?} with trigger = \"glob\" requires non-empty paths",
                            rule.id
                        )));
                    }
                    for pattern in &rule.paths {
                        validate_glob(&format!("rule {:?} paths", rule.id), pattern)?;
                    }
                }
                RuleTrigger::ModelDecision => {
                    if rule
                        .description
                        .as_deref()
                        .is_none_or(|d| d.trim().is_empty())
                    {
                        return Err(ShieldError::Config(format!(
                            "rule {:?} with trigger = \"model_decision\" requires non-empty description",
                            rule.id
                        )));
                    }
                }
                RuleTrigger::AlwaysOn | RuleTrigger::Manual => {}
            }
            validate_source_xor_content(
                &format!("rule {:?}", rule.id),
                rule.source.as_deref(),
                rule.content.as_deref(),
            )?;
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstructionsConfig {
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub claude_extra: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HooksConfig {
    #[serde(default = "default_true")]
    pub no_stash: bool,
    #[serde(default = "default_true")]
    pub no_noverify: bool,
    #[serde(default = "default_true")]
    pub verify_gate: bool,
    #[serde(default = "default_true")]
    pub stop_verify: bool,
    #[serde(default)]
    pub governed_write: Option<bool>,
    #[serde(default)]
    pub governed_err: Option<bool>,
    #[serde(default)]
    pub spec_gate: Option<bool>,
    #[serde(default)]
    pub session_start_compact: Option<String>,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            no_stash: true,
            no_noverify: true,
            verify_gate: true,
            stop_verify: true,
            governed_write: None,
            governed_err: None,
            spec_gate: None,
            session_start_compact: None,
        }
    }
}

impl HooksConfig {
    pub fn effective_governed_write(&self, gov_enabled: bool) -> bool {
        self.governed_write.unwrap_or(gov_enabled)
    }

    pub fn effective_governed_err(&self, gov_enabled: bool) -> bool {
        self.governed_err.unwrap_or(gov_enabled)
    }

    pub fn effective_spec_gate(&self, spec_enabled: bool) -> bool {
        self.spec_gate.unwrap_or(spec_enabled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyConfig {
    #[serde(default = "default_base_branch")]
    pub base_branch: String,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default = "default_true")]
    pub prose_gate: bool,
    #[serde(default = "default_prose_paths")]
    pub prose_paths: Vec<String>,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            base_branch: default_base_branch(),
            commands: Vec::new(),
            prose_gate: true,
            prose_paths: default_prose_paths(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GovernanceSection {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default = "default_governance_config")]
    pub config: String,
    #[serde(default)]
    pub emit_mcp_config: Option<bool>,
}

impl Default for GovernanceSection {
    fn default() -> Self {
        Self {
            enabled: None,
            config: default_governance_config(),
            emit_mcp_config: None,
        }
    }
}

impl GovernanceSection {
    pub fn resolve_config_path(&self, repo_root: &Path) -> Result<PathBuf> {
        validate_relative_path("governance", "config", &self.config)?;
        let canon_repo = std::fs::canonicalize(repo_root)?;
        let (resolved, _) = resolve_path_to_repo(&canon_repo, Path::new(&self.config))
            .map_err(|err| ShieldError::Config(format!("governance.config: {err}")))?;
        Ok(resolved)
    }

    pub fn effective_enabled(&self, repo_root: &Path) -> bool {
        self.enabled.unwrap_or_else(|| {
            self.resolve_config_path(repo_root)
                .is_ok_and(|path| path.is_file())
        })
    }

    pub fn effective_emit_mcp_config(&self, gov_enabled: bool) -> bool {
        self.emit_mcp_config.unwrap_or(gov_enabled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpecConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub addendum_source: Option<String>,
    #[serde(default)]
    pub addendum_content: Option<String>,
    #[serde(default = "default_spec_paths")]
    pub spec_paths: Vec<String>,
    #[serde(default)]
    pub always_require_paths: Vec<String>,
    #[serde(default)]
    pub test_paths: Vec<String>,
    #[serde(default)]
    pub check_invariant_tests: bool,
}

impl Default for SpecConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            addendum_source: None,
            addendum_content: None,
            spec_paths: default_spec_paths(),
            always_require_paths: Vec::new(),
            test_paths: Vec::new(),
            check_invariant_tests: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeConfig {
    #[serde(default)]
    pub include: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleConfig {
    pub id: String,
    pub trigger: RuleTrigger,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
}

#[derive(Debug, Clone)]
pub struct GovernanceConfig {
    pub schema_version: u32,
    pub rotation_seconds: u64,
    pub tiers: Vec<TierConfig>,
    pub source_rules: Vec<SourceRuleConfig>,
}

#[derive(Debug, Clone)]
pub struct SourceRuleConfig {
    pub tiers: Vec<String>,
    pub pattern: String,
    pub sources_dir: String,
    regex: Regex,
    dir_matcher: Regex,
}

impl SourceRuleConfig {
    pub fn applies_to_tier(&self, tier_name: &str) -> bool {
        self.tiers.iter().any(|t| t == tier_name)
    }

    pub fn matches_source_path(&self, rel_posix: &str) -> bool {
        self.dir_matcher.is_match(rel_posix)
    }

    pub fn matching_dirs(&self, texts: &[&str]) -> Vec<String> {
        let mut dirs = BTreeSet::new();
        for text in texts {
            for caps in self.regex.captures_iter(text) {
                if let Some(dir) = expand_sources_dir(&self.sources_dir, &caps) {
                    dirs.insert(dir);
                }
            }
        }
        dirs.into_iter().collect()
    }
}

#[derive(Debug, Clone)]
pub struct TierConfig {
    pub name: String,
    pub patterns: Vec<String>,
    pub docs: Vec<String>,
    pub read_only: bool,
    matcher: GlobSet,
}

impl TierConfig {
    pub fn matches(&self, rel_posix: &str) -> bool {
        self.matcher.is_match(rel_posix)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGovernanceConfig {
    schema_version: u32,
    #[serde(default = "default_rotation_seconds")]
    rotation_seconds: u64,
    #[serde(default)]
    tiers: Vec<RawTierConfig>,
    #[serde(default)]
    source_rules: Vec<RawSourceRuleConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTierConfig {
    name: String,
    patterns: Vec<String>,
    #[serde(default)]
    docs: Vec<String>,
    #[serde(default)]
    read_only: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSourceRuleConfig {
    tiers: Vec<String>,
    pattern: String,
    sources_dir: String,
}

impl GovernanceConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::from_toml(&text)
    }

    pub fn from_toml(text: &str) -> Result<Self> {
        let raw: RawGovernanceConfig =
            toml::from_str(text).map_err(|err| ShieldError::Config(err.to_string()))?;

        if raw.schema_version != SCHEMA_VERSION {
            return Err(ShieldError::Config(format!(
                "unsupported governance.toml schema_version {} (expected {SCHEMA_VERSION})",
                raw.schema_version
            )));
        }

        if raw.rotation_seconds == 0 {
            return Err(ShieldError::Config(
                "rotation_seconds must be greater than 0".to_owned(),
            ));
        }

        let mut seen_names = HashSet::new();
        let mut tiers = Vec::with_capacity(raw.tiers.len());
        for raw_tier in raw.tiers {
            if raw_tier.name.trim().is_empty() {
                return Err(ShieldError::Config(
                    "governance tier name must not be empty".to_owned(),
                ));
            }
            if !seen_names.insert(raw_tier.name.clone()) {
                return Err(ShieldError::Config(format!(
                    "duplicate governance tier name {:?}",
                    raw_tier.name
                )));
            }
            if raw_tier.patterns.is_empty() {
                return Err(ShieldError::Config(format!(
                    "governance tier {:?} must define at least one pattern",
                    raw_tier.name
                )));
            }
            for doc in &raw_tier.docs {
                validate_doc_path(&format!("tier {:?}", raw_tier.name), doc)?;
            }
            let mut builder = GlobSetBuilder::new();
            for pattern in &raw_tier.patterns {
                let glob = validate_glob(&format!("tier {:?}", raw_tier.name), pattern)?;
                builder.add(glob);
            }
            let matcher = builder.build().map_err(|err| {
                ShieldError::Config(format!(
                    "failed to compile globset for tier {:?}: {err}",
                    raw_tier.name
                ))
            })?;
            tiers.push(TierConfig {
                name: raw_tier.name,
                patterns: raw_tier.patterns,
                docs: raw_tier.docs,
                read_only: raw_tier.read_only,
                matcher,
            });
        }

        let mut source_rules = Vec::with_capacity(raw.source_rules.len());
        for (idx, raw_rule) in raw.source_rules.into_iter().enumerate() {
            let label = format!("source_rules[{idx}]");
            if raw_rule.tiers.is_empty() {
                return Err(ShieldError::Config(format!(
                    "{label}: tiers must not be empty"
                )));
            }
            for tier_name in &raw_rule.tiers {
                if !seen_names.contains(tier_name) {
                    return Err(ShieldError::Config(format!(
                        "{label}: references undeclared tier {tier_name:?}"
                    )));
                }
            }
            if raw_rule.pattern.trim().is_empty() {
                return Err(ShieldError::Config(format!(
                    "{label}: pattern must not be empty"
                )));
            }
            let regex = Regex::new(&raw_rule.pattern).map_err(|err| {
                ShieldError::Config(format!(
                    "{label}: invalid regex {:?}: {err}",
                    raw_rule.pattern
                ))
            })?;
            let normalized_dir = normalize_sources_dir(&label, &raw_rule.sources_dir)?;
            let max_group = regex.captures_len().saturating_sub(1);
            let dir_matcher = compile_sources_dir_matcher(&label, &normalized_dir, max_group)?;
            source_rules.push(SourceRuleConfig {
                tiers: raw_rule.tiers,
                pattern: raw_rule.pattern,
                sources_dir: normalized_dir,
                regex,
                dir_matcher,
            });
        }

        Ok(Self {
            schema_version: raw.schema_version,
            rotation_seconds: raw.rotation_seconds,
            tiers,
            source_rules,
        })
    }

    pub fn resolve_tier(&self, rel_posix: &str) -> Option<&TierConfig> {
        let normalized = strip_leading_dot_slash(rel_posix);
        self.tiers.iter().find(|tier| tier.matches(normalized))
    }

    pub fn is_source_path(&self, rel_posix: &str) -> bool {
        let normalized = strip_leading_dot_slash(rel_posix);
        self.source_rules
            .iter()
            .any(|rule| rule.matches_source_path(normalized))
    }
}

fn default_true() -> bool {
    true
}

fn default_base_branch() -> String {
    DEFAULT_BASE_BRANCH.to_owned()
}

fn default_governance_config() -> String {
    DEFAULT_GOVERNANCE_CONFIG.to_owned()
}

fn default_rotation_seconds() -> u64 {
    DEFAULT_ROTATION_SECONDS
}

fn default_prose_paths() -> Vec<String> {
    DEFAULT_PROSE_PATHS
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
}

fn default_spec_paths() -> Vec<String> {
    DEFAULT_SPEC_PATHS.iter().map(|s| (*s).to_owned()).collect()
}

pub(crate) fn compile_globset(label: &str, patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(validate_glob(label, pattern)?);
    }
    builder
        .build()
        .map_err(|err| ShieldError::Config(format!("{label}: failed to compile globset: {err}")))
}

fn is_valid_rule_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !matches!(first, b'a'..=b'z' | b'0'..=b'9') {
        return false;
    }
    bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

fn validate_source_xor_content(
    label: &str,
    source: Option<&str>,
    content: Option<&str>,
) -> Result<()> {
    match (source, content) {
        (Some(_), Some(_)) => Err(ShieldError::Config(format!(
            "{label}: set either source or content, not both"
        ))),
        (None, None) => Err(ShieldError::Config(format!(
            "{label}: set exactly one of source or content"
        ))),
        (Some(src), None) if src.trim().is_empty() => Err(ShieldError::Config(format!(
            "{label}: source must not be empty"
        ))),
        _ => Ok(()),
    }
}

fn normalize_sources_dir(label: &str, raw: &str) -> Result<String> {
    validate_relative_path(label, "sources_dir", raw)?;
    if raw.contains('\\') {
        return Err(ShieldError::Config(format!(
            "{label}: sources_dir {raw:?} must use '/' separators"
        )));
    }
    let trimmed = strip_leading_dot_slash(raw).trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        return Err(ShieldError::Config(format!(
            "{label}: sources_dir must not be empty"
        )));
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(ShieldError::Config(format!(
                "{label}: sources_dir {raw:?} contains invalid path segment {segment:?}"
            )));
        }
    }
    Ok(trimmed.to_owned())
}

enum SourceDirSegment<'a> {
    Literal(&'a str),
    Group,
}

fn parse_sources_dir<'a>(
    label: &str,
    template: &'a str,
    max_group: usize,
) -> Result<Vec<SourceDirSegment<'a>>> {
    let mut segments = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let prefix = &rest[..open];
        if prefix.contains('}') {
            return Err(ShieldError::Config(format!(
                "{label}: sources_dir {template:?} contains stray '}}'"
            )));
        }
        if !prefix.is_empty() {
            segments.push(SourceDirSegment::Literal(prefix));
        }
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('}') else {
            return Err(ShieldError::Config(format!(
                "{label}: sources_dir {template:?} contains unclosed '{{'"
            )));
        };
        let token = &after_open[..close];
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ShieldError::Config(format!(
                "{label}: sources_dir {template:?} contains invalid placeholder {{{token}}}"
            )));
        }
        let index: usize = token.parse().map_err(|_| {
            ShieldError::Config(format!(
                "{label}: sources_dir {template:?} contains invalid capture index {{{token}}}"
            ))
        })?;
        if index == 0 || index > max_group {
            return Err(ShieldError::Config(format!(
                "{label}: sources_dir {template:?} references capture {{{index}}} outside 1..={max_group}"
            )));
        }
        segments.push(SourceDirSegment::Group);
        rest = &after_open[close + 1..];
    }
    if rest.contains('}') {
        return Err(ShieldError::Config(format!(
            "{label}: sources_dir {template:?} contains stray '}}'"
        )));
    }
    if !rest.is_empty() {
        segments.push(SourceDirSegment::Literal(rest));
    }
    Ok(segments)
}

fn compile_sources_dir_matcher(label: &str, template: &str, max_group: usize) -> Result<Regex> {
    let segments = parse_sources_dir(label, template, max_group)?;
    let has_literal_prefix = matches!(
        segments.first(),
        Some(SourceDirSegment::Literal(lit)) if !lit.is_empty()
    );
    if !has_literal_prefix {
        return Err(ShieldError::Config(format!(
            "{label}: sources_dir {template:?} must start with a literal path prefix"
        )));
    }
    let mut rx = String::from("^");
    for seg in segments {
        match seg {
            SourceDirSegment::Literal(lit) => rx.push_str(&regex::escape(lit)),
            SourceDirSegment::Group => rx.push_str("[^/]+"),
        }
    }
    rx.push_str("/.+$");
    Regex::new(&rx).map_err(|err| {
        ShieldError::Config(format!(
            "{label}: failed to compile sources_dir matcher for {template:?}: {err}"
        ))
    })
}

fn expand_sources_dir(template: &str, caps: &Captures<'_>) -> Option<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        let close = after_open.find('}')?;
        let index: usize = after_open[..close].parse().ok()?;
        let matched = caps.get(index)?.as_str();
        if matched.is_empty() || matched.contains('\0') {
            return None;
        }
        out.push_str(matched);
        rest = &after_open[close + 1..];
    }
    out.push_str(rest);
    Some(out)
}

fn validate_doc_path(label: &str, doc: &str) -> Result<()> {
    validate_relative_path(label, "doc path", doc)
}

fn validate_relative_path(label: &str, field: &str, path: &str) -> Result<()> {
    if path.trim().is_empty() {
        return Err(ShieldError::Config(format!(
            "{label}: {field} must not be empty"
        )));
    }
    if path.contains('\0') {
        return Err(ShieldError::Config(format!(
            "{label}: {field} {path:?} must not contain NUL bytes"
        )));
    }
    if Path::new(path).is_absolute() || path.starts_with('/') {
        return Err(ShieldError::Config(format!(
            "{label}: {field} {path:?} must be relative to the repository root"
        )));
    }
    if path.split(['/', '\\']).any(|seg| seg == "..")
        || Path::new(path)
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(ShieldError::Config(format!(
            "{label}: {field} {path:?} must not contain '..' traversal components"
        )));
    }
    Ok(())
}

fn validate_glob(label: &str, pattern: &str) -> Result<Glob> {
    if pattern.trim().is_empty() {
        return Err(ShieldError::Config(format!(
            "{label}: glob pattern must not be empty"
        )));
    }
    if pattern.contains(['\n', '\r', '\0']) {
        return Err(ShieldError::Config(format!(
            "{label}: glob pattern {pattern:?} must not contain control characters"
        )));
    }
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|err| ShieldError::Config(format!("{label}: invalid glob {pattern:?}: {err}")))
}
