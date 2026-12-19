use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ffi::OsString;
use std::io::ErrorKind;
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

pub const RECEIPT_PREFIX: &str = "I-HAVE-READ-THE-GOVERNING-DOCS";
pub const EDIT_PREFIX: &str = "I-HAVE-READ-THE-WHOLE-FILE";

const MAX_SYMLINK_HOPS: usize = 40;
const MAX_LOCATE_HITS: usize = 200;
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
type DocEntries<'a> = Vec<(&'a str, Vec<u8>)>;

enum OwnedComponent {
    RootDir,
    CurDir,
    ParentDir,
    Normal(OsString),
}

pub struct GovernanceGate {
    repo: PathBuf,
    config: GovernanceConfig,
    salt: String,
    gate_id: String,
    rotation_seconds: u64,
    served: Mutex<HashMap<String, u64>>,
}

impl GovernanceGate {
    pub fn new(
        repo: PathBuf,
        config: GovernanceConfig,
        rotation_override: Option<u64>,
    ) -> Result<Self> {
        let rotation_seconds = rotation_override.unwrap_or(config.rotation_seconds);
        let mut salt_bytes = [0u8; 8];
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
        for (doc_rel, bytes) in docs {
            let content = String::from_utf8(bytes).map_err(|err| {
                ShieldError::Gate(format!("governing doc {doc_rel} is not valid UTF-8: {err}"))
            })?;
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
        let is_source = self.config.is_source_path(&rel);

        if is_source && tier.is_none_or(|t| t.read_only) {
            let body = self.read_existing_utf8(&rel)?;
            let line_count = body.lines().count();
            self.record_served(&rel, self.bucket(now));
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
        self.record_served(&rel, self.bucket(now));

        if let Some(sha) = docs_sha {
            let file_sha = sha256_hex(body.as_bytes());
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

        let after = apply_patch(&rel, &before, old_string, new_string)?;
        self.check_source_rules(&rel, tier, old_string, new_string, now)?;
        let target = self.repo.join(&rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&target, after.as_bytes())?;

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
        let start = if under.is_empty() {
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
            let Ok(bytes) = std::fs::read(&resolved_path) else {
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
        if glob.is_empty() || glob.contains('\0') {
            return Err(ShieldError::Gate(
                "glob pattern must not be empty".to_owned(),
            ));
        }
        if Path::new(glob).is_absolute() || glob.starts_with('/') {
            return Err(ShieldError::Gate(
                "glob must be relative to the repository root".to_owned(),
            ));
        }
        if glob.split('/').any(|seg| seg == "..")
            || Path::new(glob)
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(ShieldError::Gate(
                "glob must not contain '..' traversal components".to_owned(),
            ));
        }

        let matcher = GlobBuilder::new(glob)
            .literal_separator(true)
            .build()
            .map_err(|err| ShieldError::Gate(format!("invalid glob {glob:?}: {err}")))?
            .compile_matcher();

        let mut found = Vec::new();
        self.walk_files(&self.repo, &mut |rel, _resolved_path| {
            if matcher.is_match(&rel) {
                found.push(rel);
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
            let Ok(bytes) = std::fs::read(self.repo.join(&rel)) else {
                return Ok(None);
            };
            docs.push((doc.as_str(), bytes));
        }
        Ok(Some(docs))
    }

    fn docs_hash(&self, tier: &TierConfig) -> Result<Option<String>> {
        Ok(self.read_docs(tier)?.map(|docs| hash_docs(&docs)))
    }

    fn read_target_utf8(&self, rel: &str) -> Result<String> {
        let target = self.repo.join(rel);
        match std::fs::read(&target) {
            Ok(bytes) => String::from_utf8(bytes)
                .map_err(|err| ShieldError::Gate(format!("{rel} is not valid UTF-8: {err}"))),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(String::new()),
            Err(err) => Err(ShieldError::Gate(format!("failed to read {rel}: {err}"))),
        }
    }

    fn read_existing_utf8(&self, rel: &str) -> Result<String> {
        let target = self.repo.join(rel);
        match std::fs::read(&target) {
            Ok(bytes) => String::from_utf8(bytes)
                .map_err(|err| ShieldError::Gate(format!("{rel} is not valid UTF-8: {err}"))),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                Err(ShieldError::Gate(format!("{rel} not found")))
            }
            Err(err) => Err(ShieldError::Gate(format!("failed to read {rel}: {err}"))),
        }
    }

    fn record_served(&self, rel: &str, bucket: u64) {
        let mut served = self.served.lock().unwrap_or_else(|err| err.into_inner());
        served.insert(rel.to_owned(), bucket);
    }

    fn is_served_in_window(&self, rel: &str, bucket: u64) -> bool {
        let prev = bucket.saturating_sub(1);
        let served = self.served.lock().unwrap_or_else(|err| err.into_inner());
        served
            .get(rel)
            .is_some_and(|&seen| seen >= prev && seen <= bucket)
    }

    fn check_source_rules(
        &self,
        rel: &str,
        tier: &TierConfig,
        old_string: &str,
        new_string: &str,
        now: Option<u64>,
    ) -> Result<()> {
        let bucket = self.bucket(now);
        let mut unread = BTreeSet::new();

        for rule in &self.config.source_rules {
            if !rule.applies_to_tier(&tier.name) {
                continue;
            }
            for raw_dir in rule.matching_dirs(&[old_string, new_string]) {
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

                let mut files = Vec::new();
                self.walk_dir(&dir_abs, &mut |file_rel, _| {
                    files.push(file_rel);
                    Ok(())
                })?;
                if files.is_empty() {
                    continue;
                }
                for file_rel in files {
                    if !self.is_served_in_window(&file_rel, bucket) {
                        unread.insert(file_rel);
                    }
                }
            }
        }

        if !unread.is_empty() {
            let listed = unread.into_iter().collect::<Vec<_>>().join("\n  ");
            return Err(ShieldError::Gate(format!(
                "cannot patch {rel}: unread required source file(s):\n  {listed}\nCall get_file on each path first."
            )));
        }
        Ok(())
    }

    fn bucket(&self, now: Option<u64>) -> u64 {
        let secs = now.unwrap_or_else(unix_now_secs);
        secs / self.rotation_seconds
    }

    fn mac_prefix8(&self, msg: &str) -> Result<String> {
        let mut mac = HmacSha256::new_from_slice(self.salt.as_bytes())
            .map_err(|err| ShieldError::Gate(format!("invalid HMAC key: {err}")))?;
        mac.update(msg.as_bytes());
        let tag = mac.finalize().into_bytes();
        Ok(hex_encode(&tag[..4]))
    }

    fn receipt_key_for_bucket(
        &self,
        tier: &TierConfig,
        docs_sha: &str,
        bucket: u64,
    ) -> Result<String> {
        let sig = self.mac_prefix8(&format!("{bucket}:{}:{docs_sha}", tier.name))?;
        Ok(format!("{RECEIPT_PREFIX}-{}-{sig}", self.gate_id))
    }

    fn edit_key_for_bucket(
        &self,
        tier: &TierConfig,
        docs_sha: &str,
        rel: &str,
        file_sha: &str,
        bucket: u64,
    ) -> Result<String> {
        let sig = self.mac_prefix8(&format!(
            "{bucket}:{}:{docs_sha}:{rel}:{file_sha}",
            tier.name
        ))?;
        Ok(format!("{EDIT_PREFIX}-{}-{sig}", self.gate_id))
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
                " This is gate {}, the one that minted the key, so the process has not restarted: the content the key was bound to has changed.",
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
        let (_, rel) = self.resolve_path_to_repo(Path::new(path))?;
        if rel.is_empty() {
            return Err(ShieldError::Gate(
                "path must not refer to the repository root".to_owned(),
            ));
        }
        Ok(rel)
    }

    fn resolve_path_to_repo(&self, input: &Path) -> Result<(PathBuf, String)> {
        let mut queue = path_components_owned(input)?;
        let mut current = if input.is_absolute() {
            if matches!(queue.front(), Some(OwnedComponent::RootDir)) {
                queue.pop_front();
            }
            PathBuf::from("/")
        } else {
            self.repo.clone()
        };

        let mut hops = MAX_SYMLINK_HOPS;
        let mut in_missing_tail = false;

        while let Some(comp) = queue.pop_front() {
            if in_missing_tail {
                match comp {
                    OwnedComponent::Normal(seg) => current.push(seg),
                    _ => {
                        return Err(ShieldError::Gate(
                            "path contains non-normal component after missing directory".to_owned(),
                        ));
                    }
                }
                continue;
            }

            match comp {
                OwnedComponent::RootDir => current = PathBuf::from("/"),
                OwnedComponent::CurDir => {}
                OwnedComponent::ParentDir => {
                    if !current.pop() {
                        return Err(ShieldError::Gate("path escapes repository root".to_owned()));
                    }
                }
                OwnedComponent::Normal(seg) => {
                    current.push(seg);
                    match std::fs::symlink_metadata(&current) {
                        Ok(meta) if meta.file_type().is_symlink() => {
                            if hops == 0 {
                                return Err(ShieldError::Gate(
                                    "too many symlink hops while resolving path".to_owned(),
                                ));
                            }
                            hops -= 1;
                            let target = std::fs::read_link(&current).map_err(|err| {
                                ShieldError::Gate(format!("failed to read symlink target: {err}"))
                            })?;
                            let mut target_comps = path_components_owned(&target)?;
                            if target.is_absolute() {
                                current = PathBuf::from("/");
                                if matches!(target_comps.front(), Some(OwnedComponent::RootDir)) {
                                    target_comps.pop_front();
                                }
                            } else if !current.pop() {
                                return Err(ShieldError::Gate(
                                    "symlink parent escapes repository root".to_owned(),
                                ));
                            }
                            while let Some(tc) = target_comps.pop_back() {
                                queue.push_front(tc);
                            }
                        }
                        Ok(_) => {}
                        Err(err) if err.kind() == ErrorKind::NotFound => {
                            let parent_inside =
                                current.parent().is_some_and(|p| p.starts_with(&self.repo));
                            if !parent_inside {
                                return Err(ShieldError::Gate(
                                    "path escapes repository".to_owned(),
                                ));
                            }
                            in_missing_tail = true;
                        }
                        Err(err) => {
                            return Err(ShieldError::Gate(format!(
                                "cannot inspect path component: {err}"
                            )));
                        }
                    }
                }
            }
        }

        let rel = self.rel_posix(&current)?;
        Ok((current, rel))
    }

    fn rel_posix(&self, abs: &Path) -> Result<String> {
        let rel = abs
            .strip_prefix(&self.repo)
            .map_err(|_| ShieldError::Gate("path escapes repository".to_owned()))?;
        let mut parts = Vec::new();
        for comp in rel.components() {
            match comp {
                Component::Normal(os) => {
                    let s = os
                        .to_str()
                        .ok_or_else(|| ShieldError::Gate("path is not valid UTF-8".to_owned()))?;
                    parts.push(s);
                }
                _ => {
                    return Err(ShieldError::Gate(
                        "path contains unexpected component".to_owned(),
                    ));
                }
            }
        }
        Ok(parts.join("/"))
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
            let rel = self.rel_posix(start)?;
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
                let Ok((resolved_abs, resolved_rel)) = self.resolve_path_to_repo(&entry_path)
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
                let entry_rel = self.rel_posix(&entry_path)?;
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
                let entry_rel = self.rel_posix(&entry_path)?;
                visit(entry_rel, entry_path)?;
            }
        }
        Ok(())
    }
}

fn path_components_owned(path: &Path) -> Result<VecDeque<OwnedComponent>> {
    let mut comps = VecDeque::new();
    for comp in path.components() {
        let owned = match comp {
            Component::RootDir => OwnedComponent::RootDir,
            Component::CurDir => OwnedComponent::CurDir,
            Component::ParentDir => OwnedComponent::ParentDir,
            Component::Normal(os) => OwnedComponent::Normal(os.to_os_string()),
            Component::Prefix(_) => {
                return Err(ShieldError::Gate("path prefix is not supported".to_owned()));
            }
        };
        comps.push_back(owned);
    }
    Ok(comps)
}

fn apply_patch(rel: &str, before: &str, old_string: &str, new_string: &str) -> Result<String> {
    if old_string.is_empty() {
        if before.is_empty() {
            return Ok(new_string.to_owned());
        }
        return Err(ShieldError::Gate(format!(
            "old_string is empty but {rel} is not; supply an exact match to replace"
        )));
    }

    let count = before.matches(old_string).count();
    match count {
        0 => Err(ShieldError::Gate(format!(
            "old_string was not found in {rel}"
        ))),
        1 => Ok(before.replacen(old_string, new_string, 1)),
        n => Err(ShieldError::Gate(format!(
            "old_string matched {n} times in {rel}; supply more context to make it unique"
        ))),
    }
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

fn hash_docs(docs: &[(&str, Vec<u8>)]) -> String {
    let mut hasher = Sha256::new();
    for (_, bytes) in docs {
        hasher.update(bytes);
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
