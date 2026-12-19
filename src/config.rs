use std::collections::HashSet;
use std::path::{Component, Path};

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};

use crate::error::{Result, ShieldError};

pub const SCHEMA_VERSION: u32 = 1;
const DEFAULT_BASE_BRANCH: &str = "main";
const DEFAULT_GOVERNANCE_CONFIG: &str = ".agents/governance.toml";
const DEFAULT_ROTATION_SECONDS: u64 = 3600;
const DEFAULT_PROSE_PATHS: &[&str] = &["*.md", "**/*.md", "docs/**"];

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

        if self.governance.config.trim().is_empty() {
            return Err(ShieldError::Config(
                "governance.config must not be empty".to_owned(),
            ));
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
    pub fn effective_enabled(&self, repo_root: &Path) -> bool {
        self.enabled
            .unwrap_or_else(|| repo_root.join(&self.config).is_file())
    }

    pub fn effective_emit_mcp_config(&self, gov_enabled: bool) -> bool {
        self.emit_mcp_config.unwrap_or(gov_enabled)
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

        Ok(Self {
            schema_version: raw.schema_version,
            rotation_seconds: raw.rotation_seconds,
            tiers,
        })
    }

    pub fn resolve_tier(&self, rel_posix: &str) -> Option<&TierConfig> {
        let mut normalized = rel_posix;
        while let Some(rest) = normalized.strip_prefix("./") {
            normalized = rest;
        }
        self.tiers.iter().find(|tier| tier.matches(normalized))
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

fn validate_doc_path(label: &str, doc: &str) -> Result<()> {
    if doc.trim().is_empty() {
        return Err(ShieldError::Config(format!(
            "{label}: doc path must not be empty"
        )));
    }
    if doc.contains('\0') {
        return Err(ShieldError::Config(format!(
            "{label}: doc path {doc:?} must not contain NUL bytes"
        )));
    }
    if Path::new(doc).is_absolute() || doc.starts_with('/') {
        return Err(ShieldError::Config(format!(
            "{label}: doc path {doc:?} must be relative to the repository root"
        )));
    }
    if doc.split(['/', '\\']).any(|seg| seg == "..")
        || Path::new(doc)
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(ShieldError::Config(format!(
            "{label}: doc path {doc:?} must not contain '..' traversal components"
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
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|err| ShieldError::Config(format!("{label}: invalid glob {pattern:?}: {err}")))
}
