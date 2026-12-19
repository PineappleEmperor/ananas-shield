use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use globset::GlobBuilder;
use hmac::{Hmac, KeyInit, Mac};
use regex::Regex;
use sha2::{Digest, Sha256};
use similar::{ChangeTag, TextDiff};

use crate::config::{GovernanceConfig, TierConfig};
use crate::error::{Result, ShieldError};
use crate::path::{rel_posix, resolve_path_to_repo, strip_leading_dot_slash};

pub const RECEIPT_PREFIX: &str = "I-HAVE-READ-THE-GOVERNING-DOCS";
pub const EDIT_PREFIX: &str = "I-HAVE-READ-THE-WHOLE-FILE";

const MAX_LOCATE_HITS: usize = 200;
const MAX_FIND_HITS: usize = 2000;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".tmp",
    "__pycache__",
    ".venv",
    "node_modules",
    ".pytest_cache",
    "target",
];

type HmacSha256 = Hmac<Sha256>;
type DocEntries<'a> = Vec<(&'a str, String)>;

pub struct GovernanceGate {
    repo: PathBuf,
    config: GovernanceConfig,
    salt: String,
    gate_id: String,
    rotation_seconds: u64,
    served: Mutex<HashMap<String, (u64, String)>>,
}

impl GovernanceGate {
    pub fn new(
        repo: PathBuf,
        config: GovernanceConfig,
        rotation_override: Option<u64>,
    ) -> Result<Self> {
        let rotation_seconds = rotation_override.unwrap_or(config.rotation_seconds);
        let mut salt_bytes = [0u8; 32];
        getrandom::fill(&mut salt_bytes)
            .map_err(|err| ShieldError::Gate(format!("failed to generate gate salt: {err}")))?;
        let mut id_bytes = [0u8; 2];
        getrandom::fill(&mut id_bytes)
            .map_err(|err| ShieldError::Gate(format!("failed to generate gate id: {err}")))?;
        Self::with_identity(
            repo,
            config,
            hex_encode(&salt_bytes),
            hex_encode(&id_bytes),
            rotation_seconds,
        )
    }

    pub fn with_identity(
        repo: PathBuf,
        config: GovernanceConfig,
        salt: String,
        gate_id: String,
        rotation_seconds: u64,
    ) -> Result<Self> {
        if rotation_seconds == 0 {
            return Err(ShieldError::Config(
                "rotation_seconds must be greater than 0".to_owned(),
            ));
        }
        let repo = std::fs::canonicalize(&repo)?;
        Ok(Self {
            repo,
            config,
            salt,
            gate_id,
            rotation_seconds,
            served: Mutex::new(HashMap::new()),
        })
    }

    pub fn gate_id(&self) -> &str {
        &self.gate_id
    }

    pub fn tier_names(&self) -> Vec<&str> {
        self.config
            .tiers
            .iter()
            .map(|tier| tier.name.as_str())
            .collect()
    }

    pub fn has_source_rules(&self) -> bool {
        !self.config.source_rules.is_empty()
    }

    pub fn get_docs(&self, tier: &str, now: Option<u64>) -> Result<String> {
        let Some(tier_cfg) = self.config.tiers.iter().find(|t| t.name == tier) else {
            let mut known: Vec<&str> = self.config.tiers.iter().map(|t| t.name.as_str()).collect();
            known.sort_unstable();
            let listed = if known.is_empty() {
                "(none)".to_owned()
            } else {
                known.join(", ")
            };
            return Err(ShieldError::Gate(format!(
                "unknown tier {tier:?}; known tiers: {listed}"
            )));
        };

        let Some(docs) = self.read_docs(tier_cfg)? else {
            return Ok(format!(
                "A governing doc for '{tier}' is unreadable, so no key can be issued and the gate is OPEN for this tier. Fix the doc to restore it."
            ));
        };

        let docs_sha = hash_docs(&docs);
        let receipt_key = self.receipt_key_for_bucket(tier_cfg, &docs_sha, self.bucket(now))?;

        let mut out = format!(
            "Acknowledgment key: {receipt_key} - pass this as ReceiptKey to get_file for paths under '{}'. It is a read-receipt, not a secret: published here deliberately, rotates, is bound to the current content of the docs below, and grants no privileges. Replaying it is the designed protocol.",
            tier_cfg.name
        );
        for (doc_rel, content) in docs {
            out.push_str(&format!("\n\n===== {doc_rel} =====\n{content}"));
        }
        Ok(out)
    }

    pub fn get_file(
        &self,
        path: &str,
        receipt_key: Option<&str>,
        now: Option<u64>,
    ) -> Result<String> {
        let rel = self.safe_relpath(path)?;
        let tier = self.config.resolve_tier(&rel);
        let entry_is_source = self
            .lexical_repo_rel(path)
            .is_some_and(|entry_rel| self.config.is_source_path(&entry_rel));
        let is_source = self.config.is_source_path(&rel) || entry_is_source;

        if is_source && tier.is_none_or(|t| t.read_only) {
            let body = self.read_existing_utf8(&rel)?;
            let line_count = body.lines().count();
            let file_sha = sha256_hex(body.as_bytes());
            self.record_served(&rel, self.bucket(now), file_sha);
            return Ok(format!(
                "Read-only source: {rel} ({line_count} lines) - recorded as read.\n\n===== {rel} ({line_count} lines) =====\n{body}"
            ));
        }

        let Some(tier) = tier else {
            return Err(ShieldError::Gate(format!(
                "{rel} is not governed; read it with the ordinary tools rather than through this gate"
            )));
        };

        let docs_sha = self.docs_hash(tier)?;
        if let Some(ref sha) = docs_sha {
            let valid_receipts = self.valid_receipt_keys_with_hash(tier, sha, now)?;
            if !key_matches_any(receipt_key, &valid_receipts) {
                return Err(ShieldError::Gate(format!(
                    "missing or invalid ReceiptKey for {rel} (tier '{}'). Call get_docs(tier='{}') first and pass the returned key.{}",
                    tier.name,
                    tier.name,
                    self.cause(receipt_key)
                )));
            }
        }

        let body = self.read_target_utf8(&rel)?;
        let line_count = body.lines().count();
        let file_sha = sha256_hex(body.as_bytes());
        self.record_served(&rel, self.bucket(now), file_sha.clone());

        if tier.read_only {
            return Ok(format!(
                "Read-only file: {rel} ({line_count} lines) under tier '{}' (cannot be patched).\n\n===== {rel} ({line_count} lines) =====\n{body}",
                tier.name
            ));
        }

        if let Some(sha) = docs_sha {
            let edit_key =
                self.edit_key_for_bucket(tier, &sha, &rel, &file_sha, self.bucket(now))?;
            Ok(format!(
                "EditKey: {edit_key} - pass this as EditKey on patch_file for {rel}. It is bound to the current content of {rel} and the governing docs, so re-read if either changes.\n\n===== {rel} ({line_count} lines) =====\n{body}"
            ))
        } else {
            Ok(format!(
                "gate OPEN: a governing doc for '{}' is unreadable, so no EditKey is required for {rel}.\n\n===== {rel} ({line_count} lines) =====\n{body}",
                tier.name
            ))
        }
    }

    pub fn patch_file(
        &self,
        path: &str,
        old_string: &str,
        new_string: &str,
        edit_key: Option<&str>,
        now: Option<u64>,
    ) -> Result<String> {
        let rel = self.safe_relpath(path)?;
        let Some(tier) = self.config.resolve_tier(&rel) else {
            return Err(ShieldError::Gate(format!(
                "{rel} is not governed; edit it with the ordinary tools rather than through this gate"
            )));
        };

        if tier.read_only {
            return Err(ShieldError::Gate(format!(
                "{rel} is read-only under tier '{}' and cannot be patched",
                tier.name
            )));
        }

        let before = self.read_target_utf8(&rel)?;
        let docs_sha = self.docs_hash(tier)?;

        if let Some(ref sha) = docs_sha {
            let before_sha = sha256_hex(before.as_bytes());
            let valid_edits = self.valid_edit_keys_with_hash(tier, sha, &rel, &before_sha, now)?;
            if !key_matches_any(edit_key, &valid_edits) {
                return Err(ShieldError::Gate(format!(
                    "missing or invalid EditKey for {rel} (tier '{}'). Call get_docs(tier='{}') and get_file(path='{rel}') first and pass the returned EditKey.{}",
                    tier.name,
                    tier.name,
                    self.cause(edit_key)
                )));
            }
        }

        let (after, match_start) = apply_patch(&rel, &before, old_string, new_string)?;
        let before_lines = affected_lines(&before, match_start, match_start + old_string.len());
        let after_lines = affected_lines(&after, match_start, match_start + new_string.len());
        self.check_source_rules(
            &rel,
            tier,
            &[old_string, new_string, before_lines, after_lines],
            now,
        )?;

        let target = self.repo.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Re-verify canonical target containment right before atomic write.
        let (verified_target, _) = resolve_path_to_repo(&self.repo, Path::new(&rel))?;
        write_file_atomic(&verified_target, after.as_bytes())?;

        let diff_report = format_diff(&rel, &before, &after);
        if let Some(sha) = docs_sha {
            let after_sha = sha256_hex(after.as_bytes());
            let next_key =
                self.edit_key_for_bucket(tier, &sha, &rel, &after_sha, self.bucket(now))?;
            Ok(format!(
                "wrote {rel}\n{diff_report}\nEditKey: {next_key} - for the next patch to {rel}; it is bound to the text as now written, so it dies if anything else touches it."
            ))
        } else {
            Ok(format!(
                "wrote {rel} (gate OPEN: a governing doc for '{}' is unreadable)\n{diff_report}",
                tier.name
            ))
        }
    }

    pub fn locate(&self, pattern: &str, under: &str) -> Result<Vec<String>> {
        let rx = Regex::new(pattern)
            .map_err(|err| ShieldError::Gate(format!("invalid regex {pattern:?}: {err}")))?;
        let trimmed_under = strip_leading_dot_slash(under);
        let start = if trimmed_under.is_empty() || trimmed_under == "." {
            self.repo.clone()
        } else {
            let rel = self.safe_relpath(under)?;
            if has_ignored_component(&rel) {
                return Ok(Vec::new());
            }
            self.repo.join(rel)
        };

        let mut hits = Vec::new();
        self.walk_files(&start, &mut |rel, resolved_path| {
            let Ok(bytes) = read_regular_file_bounded(&resolved_path, &rel) else {
                return Ok(());
            };
            if bytes.contains(&0) {
                return Ok(());
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                return Ok(());
            };
            if rx.is_match(text) {
                hits.push(rel);
                if hits.len() > MAX_LOCATE_HITS {
                    return Err(ShieldError::Gate(
                        "more than 200 files match; narrow the pattern or the prefix".to_owned(),
                    ));
                }
            }
            Ok(())
        })?;
        hits.sort();
        Ok(hits)
    }

    pub fn find_files(&self, glob: &str) -> Result<Vec<String>> {
        let clean = strip_leading_dot_slash(glob);
        if clean.is_empty() || clean.contains('\0') {
            return Err(ShieldError::Gate(
                "glob pattern must not be empty".to_owned(),
            ));
        }
        if Path::new(clean).is_absolute() || clean.starts_with('/') {
            return Err(ShieldError::Gate(
                "glob must be relative to the repository root".to_owned(),
            ));
        }
        if clean.split('/').any(|seg| seg == "..")
            || Path::new(clean)
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(ShieldError::Gate(
                "glob must not contain '..' traversal components".to_owned(),
            ));
        }

        let matcher = GlobBuilder::new(clean)
            .literal_separator(true)
            .build()
            .map_err(|err| ShieldError::Gate(format!("invalid glob {glob:?}: {err}")))?
            .compile_matcher();

        let mut found = Vec::new();
        self.walk_files(&self.repo, &mut |rel, _resolved_path| {
            if matcher.is_match(&rel) {
                found.push(rel);
                if found.len() > MAX_FIND_HITS {
                    return Err(ShieldError::Gate(format!(
                        "more than {MAX_FIND_HITS} files match; narrow the glob pattern"
                    )));
                }
            }
            Ok(())
        })?;
        found.sort();
        Ok(found)
    }

    fn read_docs<'a>(&self, tier: &'a TierConfig) -> Result<Option<DocEntries<'a>>> {
        let mut docs = Vec::with_capacity(tier.docs.len());
        for doc in &tier.docs {
            let rel = self.safe_relpath(doc)?;
            let Ok(bytes) = read_regular_file_bounded(&self.repo.join(&rel), &rel) else {
                return Ok(None);
            };
            let Ok(text) = String::from_utf8(bytes) else {
                return Ok(None);
            };
            docs.push((doc.as_str(), text));
        }
        Ok(Some(docs))
    }

    fn docs_hash(&self, tier: &TierConfig) -> Result<Option<String>> {
        Ok(self.read_docs(tier)?.map(|docs| hash_docs(&docs)))
    }

    fn read_target_utf8(&self, rel: &str) -> Result<String> {
        let target = self.repo.join(rel);
        match read_regular_file_bounded_optional(&target, rel)? {
            Some(bytes) => String::from_utf8(bytes)
                .map_err(|err| ShieldError::Gate(format!("{rel} is not valid UTF-8: {err}"))),
            None => Ok(String::new()),
        }
    }

    fn read_existing_utf8(&self, rel: &str) -> Result<String> {
        let target = self.repo.join(rel);
        match read_regular_file_bounded_optional(&target, rel)? {
            Some(bytes) => String::from_utf8(bytes)
                .map_err(|err| ShieldError::Gate(format!("{rel} is not valid UTF-8: {err}"))),
            None => Err(ShieldError::Gate(format!("{rel} not found"))),
        }
    }

    fn record_served(&self, rel: &str, bucket: u64, file_sha: String) {
        let mut served = self.served.lock().unwrap_or_else(|err| err.into_inner());
        served.insert(rel.to_owned(), (bucket, file_sha));
    }

    fn is_served_in_window(&self, rel: &str, bucket: u64, current_sha: &str) -> bool {
        let prev = bucket.saturating_sub(1);
        let served = self.served.lock().unwrap_or_else(|err| err.into_inner());
        served
            .get(rel)
            .is_some_and(|(seen, sha)| *seen >= prev && *seen <= bucket && sha == current_sha)
    }

    fn check_source_rules(
        &self,
        rel: &str,
        tier: &TierConfig,
        texts: &[&str],
        now: Option<u64>,
    ) -> Result<()> {
        let bucket = self.bucket(now);
        let mut unread = BTreeSet::new();

        for rule in &self.config.source_rules {
            if !rule.applies_to_tier(&tier.name) {
                continue;
            }
            for raw_dir in rule.matching_dirs(texts) {
                let dir_rel = self.safe_relpath(&raw_dir)?;
                let dir_abs = self.repo.join(&dir_rel);
                match std::fs::symlink_metadata(&dir_abs) {
                    Ok(meta) if meta.file_type().is_dir() => {}
                    Ok(_) => continue,
                    Err(err) if err.kind() == ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(ShieldError::Gate(format!(
                            "cannot inspect source directory {dir_rel}: {err}"
                        )));
                    }
                }

                let mut files: Vec<(String, PathBuf)> = Vec::new();
                let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
                visited_dirs.insert(dir_abs.clone());
                self.walk_source_dir(&dir_abs, &mut visited_dirs, &mut |resolved_rel, abs| {
                    files.push((resolved_rel, abs));
                    Ok(())
                })?;
                if files.is_empty() {
                    continue;
                }
                for (file_rel, file_abs) in files {
                    let Ok(bytes) = read_regular_file_bounded(&file_abs, &file_rel) else {
                        continue;
                    };
                    // Skip binary / non-UTF-8 assets (images, PDFs, etc.) that get_file cannot serve.
                    if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
                        continue;
                    }
                    let current_sha = sha256_hex(&bytes);
                    if !self.is_served_in_window(&file_rel, bucket, &current_sha) {
                        unread.insert(file_rel);
                    }
                }
            }
        }

        if !unread.is_empty() {
            let listed = unread.into_iter().collect::<Vec<_>>().join("\n  ");
            return Err(ShieldError::Gate(format!(
                "cannot patch {rel}: unread required source file(s):\n  {listed}\nCall get_file on each path first (no ReceiptKey is needed for read-only source files)."
            )));
        }
        Ok(())
    }

    fn walk_source_dir(
        &self,
        dir: &Path,
        visited_dirs: &mut HashSet<PathBuf>,
        visit: &mut impl FnMut(String, PathBuf) -> Result<()>,
    ) -> Result<()> {
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            return Ok(());
        };
        let mut entries: Vec<PathBuf> = read_dir.flatten().map(|e| e.path()).collect();
        entries.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

        for entry_path in entries {
            let Ok(meta) = std::fs::symlink_metadata(&entry_path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                let Ok((resolved_abs, resolved_rel)) =
                    resolve_path_to_repo(&self.repo, &entry_path)
                else {
                    continue;
                };
                if has_ignored_component(&resolved_rel) {
                    continue;
                }
                let Ok(resolved_meta) = std::fs::symlink_metadata(&resolved_abs) else {
                    continue;
                };
                if resolved_meta.file_type().is_dir() {
                    if visited_dirs.insert(resolved_abs.clone()) {
                        self.walk_source_dir(&resolved_abs, visited_dirs, visit)?;
                    }
                } else if resolved_meta.file_type().is_file() {
                    // Record canonical resolved_rel to match get_file's safe_relpath key.
                    visit(resolved_rel, resolved_abs)?;
                }
            } else if ft.is_dir() {
                let is_ignored = entry_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| IGNORED_DIRS.contains(&n));
                if is_ignored {
                    continue;
                }
                if visited_dirs.insert(entry_path.clone()) {
                    self.walk_source_dir(&entry_path, visited_dirs, visit)?;
                }
            } else if ft.is_file() {
                let entry_rel = rel_posix(&self.repo, &entry_path)?;
                visit(entry_rel, entry_path)?;
            }
        }
        Ok(())
    }

    fn lexical_repo_rel(&self, raw_path: &str) -> Option<String> {
        let p = Path::new(raw_path);
        let rel = if p.is_absolute() {
            p.strip_prefix(&self.repo).ok()?
        } else {
            p
        };
        let mut parts = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(os) => parts.push(os.to_str()?),
                _ => return None,
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("/"))
        }
    }

    fn bucket(&self, now: Option<u64>) -> u64 {
        let secs = now.unwrap_or_else(unix_now_secs);
        secs / self.rotation_seconds
    }

    fn mac_prefix8(&self, domain: &str, fields: &[&str]) -> Result<String> {
        let mut mac = HmacSha256::new_from_slice(self.salt.as_bytes())
            .map_err(|err| ShieldError::Gate(format!("invalid HMAC key: {err}")))?;
        mac.update(domain.as_bytes());
        mac.update(&[0]);
        for field in fields {
            mac.update(&(field.len() as u64).to_be_bytes());
            mac.update(field.as_bytes());
        }
        let tag = mac.finalize().into_bytes();
        Ok(hex_encode(&tag[..4]))
    }

    fn receipt_key_for_bucket(
        &self,
        tier: &TierConfig,
        docs_sha: &str,
        bucket: u64,
    ) -> Result<String> {
        let bucket_str = bucket.to_string();
        let tag = self.mac_prefix8("receipt", &[&tier.name, docs_sha, &bucket_str])?;
        Ok(format!("{RECEIPT_PREFIX}-{}-{tag}", self.gate_id))
    }

    fn valid_receipt_keys_with_hash(
        &self,
        tier: &TierConfig,
        docs_sha: &str,
        now: Option<u64>,
    ) -> Result<Vec<String>> {
        let b = self.bucket(now);
        let curr = self.receipt_key_for_bucket(tier, docs_sha, b)?;
        let prev = b.saturating_sub(1);
        if prev == b {
            Ok(vec![curr])
        } else {
            Ok(vec![
                curr,
                self.receipt_key_for_bucket(tier, docs_sha, prev)?,
            ])
        }
    }

    fn edit_key_for_bucket(
        &self,
        tier: &TierConfig,
        docs_sha: &str,
        rel: &str,
        file_sha: &str,
        bucket: u64,
    ) -> Result<String> {
        let bucket_str = bucket.to_string();
        let tag = self.mac_prefix8("edit", &[&tier.name, docs_sha, rel, file_sha, &bucket_str])?;
        Ok(format!("{EDIT_PREFIX}-{}-{tag}", self.gate_id))
    }

    fn valid_edit_keys_with_hash(
        &self,
        tier: &TierConfig,
        docs_sha: &str,
        rel: &str,
        file_sha: &str,
        now: Option<u64>,
    ) -> Result<Vec<String>> {
        let b = self.bucket(now);
        let curr = self.edit_key_for_bucket(tier, docs_sha, rel, file_sha, b)?;
        let prev = b.saturating_sub(1);
        if prev == b {
            Ok(vec![curr])
        } else {
            Ok(vec![
                curr,
                self.edit_key_for_bucket(tier, docs_sha, rel, file_sha, prev)?,
            ])
        }
    }

    fn cause(&self, key: Option<&str>) -> String {
        let raw = key.unwrap_or("");
        let parts: Vec<&str> = raw.split('-').collect();
        let minted = if parts.len() >= 3 {
            let seg = parts[parts.len() - 2];
            if seg.len() == 4 && seg.bytes().all(is_lower_hex) {
                seg
            } else {
                ""
            }
        } else {
            ""
        };

        if !minted.is_empty() && minted != self.gate_id {
            format!(
                " That key was minted by gate {minted}; this is gate {}, so the server has restarted since and every key issued before it is dead. Re-read to mint new ones.",
                self.gate_id
            )
        } else if !minted.is_empty() {
            format!(
                " This is gate {}, the one that minted the key, so the process has not restarted: the content the key was bound to has changed, the key expired, or it was minted for a different tier/file.",
                self.gate_id
            )
        } else {
            format!(" This is gate {}.", self.gate_id)
        }
    }

    fn safe_relpath(&self, path: &str) -> Result<String> {
        if path.is_empty() {
            return Err(ShieldError::Gate("path must not be empty".to_owned()));
        }
        if path.contains('\0') {
            return Err(ShieldError::Gate(
                "path must not contain NUL bytes".to_owned(),
            ));
        }
        let (_, rel) = resolve_path_to_repo(&self.repo, Path::new(path))?;
        if rel.is_empty() {
            return Err(ShieldError::Gate(
                "path must not refer to the repository root".to_owned(),
            ));
        }
        Ok(rel)
    }

    fn walk_files(
        &self,
        start: &Path,
        visit: &mut impl FnMut(String, PathBuf) -> Result<()>,
    ) -> Result<()> {
        let meta = match std::fs::symlink_metadata(start) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(ShieldError::Gate(format!(
                    "cannot inspect search root: {err}"
                )));
            }
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Ok(());
        }
        if ft.is_file() {
            let rel = rel_posix(&self.repo, start)?;
            return visit(rel, start.to_path_buf());
        }
        if !ft.is_dir() {
            return Ok(());
        }

        self.walk_dir(start, visit)
    }

    fn walk_dir(
        &self,
        dir: &Path,
        visit: &mut impl FnMut(String, PathBuf) -> Result<()>,
    ) -> Result<()> {
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            return Ok(());
        };
        let mut entries: Vec<PathBuf> = read_dir.flatten().map(|e| e.path()).collect();
        entries.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

        for entry_path in entries {
            let Ok(meta) = std::fs::symlink_metadata(&entry_path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                let Ok((resolved_abs, resolved_rel)) =
                    resolve_path_to_repo(&self.repo, &entry_path)
                else {
                    continue;
                };
                if has_ignored_component(&resolved_rel) {
                    continue;
                }
                let Ok(resolved_meta) = std::fs::symlink_metadata(&resolved_abs) else {
                    continue;
                };
                if resolved_meta.file_type().is_dir() || !resolved_meta.file_type().is_file() {
                    continue;
                }
                let entry_rel = rel_posix(&self.repo, &entry_path)?;
                visit(entry_rel, resolved_abs)?;
            } else if ft.is_dir() {
                let is_ignored = entry_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| IGNORED_DIRS.contains(&n));
                if is_ignored {
                    continue;
                }
                self.walk_dir(&entry_path, visit)?;
            } else if ft.is_file() {
                let entry_rel = rel_posix(&self.repo, &entry_path)?;
                visit(entry_rel, entry_path)?;
            }
        }
        Ok(())
    }
}

fn read_regular_file_bounded(abs: &Path, rel: &str) -> Result<Vec<u8>> {
    match read_regular_file_bounded_optional(abs, rel)? {
        Some(bytes) => Ok(bytes),
        None => Err(ShieldError::Gate(format!("{rel} not found"))),
    }
}

fn read_regular_file_bounded_optional(abs: &Path, rel: &str) -> Result<Option<Vec<u8>>> {
    let meta = match std::fs::symlink_metadata(abs) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(ShieldError::Gate(format!("failed to read {rel}: {err}"))),
    };
    if !meta.file_type().is_file() {
        return Err(ShieldError::Gate(format!("{rel} is not a regular file")));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(ShieldError::Gate(format!(
            "{rel} exceeds maximum readable size ({MAX_FILE_BYTES} bytes)"
        )));
    }
    match std::fs::read(abs) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(ShieldError::Gate(format!("failed to read {rel}: {err}"))),
    }
}

fn write_file_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target
        .parent()
        .ok_or_else(|| ShieldError::Gate("target file has no parent directory".to_owned()))?;
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("patch");
    let mut nonce_bytes = [0u8; 8];
    getrandom::fill(&mut nonce_bytes)
        .map_err(|err| ShieldError::Gate(format!("failed to generate temp nonce: {err}")))?;
    let nonce = hex_encode(&nonce_bytes);
    let tmp_path = parent.join(format!(".{name}.tmp.{}.{nonce}", std::process::id()));

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)?;
    let write_res = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    if let Err(err) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

fn apply_patch(
    rel: &str,
    before: &str,
    old_string: &str,
    new_string: &str,
) -> Result<(String, usize)> {
    if old_string.is_empty() {
        if before.is_empty() {
            return Ok((new_string.to_owned(), 0));
        }
        return Err(ShieldError::Gate(format!(
            "old_string is empty but {rel} is not; supply an exact match to replace"
        )));
    }

    let mut matches = before.match_indices(old_string);
    let Some((first_idx, _)) = matches.next() else {
        return Err(ShieldError::Gate(format!(
            "old_string was not found in {rel}"
        )));
    };
    let extra = matches.count();
    if extra > 0 {
        return Err(ShieldError::Gate(format!(
            "old_string matched {} times in {rel}; supply more context to make it unique",
            extra + 1
        )));
    }
    let mut after = String::with_capacity(before.len() - old_string.len() + new_string.len());
    after.push_str(&before[..first_idx]);
    after.push_str(new_string);
    after.push_str(&before[first_idx + old_string.len()..]);
    Ok((after, first_idx))
}

fn affected_lines(text: &str, start: usize, end: usize) -> &str {
    let clamped_start = start.min(text.len());
    let clamped_end = end.min(text.len()).max(clamped_start);
    let line_start = text[..clamped_start].rfind('\n').map_or(0, |idx| idx + 1);
    let line_end = text[clamped_end..]
        .find('\n')
        .map_or(text.len(), |off| clamped_end + off);
    &text[line_start..line_end]
}

fn format_diff(rel: &str, before: &str, after: &str) -> String {
    if before == after {
        return "  no textual change".to_owned();
    }

    let text_diff = TextDiff::from_lines(before, after);
    let mut unified = text_diff.unified_diff();
    unified
        .context_radius(3)
        .header(&format!("a/{rel}"), &format!("b/{rel}"));

    let mut hunks = 0usize;
    let mut added = 0usize;
    let mut removed = 0usize;
    for hunk in unified.iter_hunks() {
        hunks += 1;
        for change in hunk.iter_changes() {
            match change.tag() {
                ChangeTag::Insert => added += 1,
                ChangeTag::Delete => removed += 1,
                ChangeTag::Equal => {}
            }
        }
    }

    let diff_text = unified.to_string();
    format!("  {hunks} hunk(s), +{added} -{removed} lines\n{diff_text}")
}

fn has_ignored_component(rel_posix: &str) -> bool {
    rel_posix.split('/').any(|seg| IGNORED_DIRS.contains(&seg))
}

fn hash_docs(docs: &[(&str, String)]) -> String {
    let mut hasher = Sha256::new();
    for (path, text) in docs {
        hasher.update((path.len() as u64).to_be_bytes());
        hasher.update(path.as_bytes());
        hasher.update((text.len() as u64).to_be_bytes());
        hasher.update(text.as_bytes());
    }
    hex_encode(&hasher.finalize())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_encode(&hasher.finalize())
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

fn is_lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

fn const_time_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let ab = a.get(i).copied().unwrap_or(0);
        let bb = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(ab ^ bb);
    }
    diff == 0
}

fn key_matches_any(provided: Option<&str>, valid: &[String]) -> bool {
    let Some(candidate) = provided else {
        return false;
    };
    valid
        .iter()
        .fold(false, |found, k| found | const_time_eq(candidate, k))
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
