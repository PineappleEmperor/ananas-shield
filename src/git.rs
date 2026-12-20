use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::time::SystemTime;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::{Result, ShieldError};

const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";
const DEFAULT_MAX_ENTRIES: usize = 32;
const DEFAULT_DESIGN_MAX_ENTRIES: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRepo {
    pub toplevel: PathBuf,
    pub common_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: String,
    pub kind: String,
    pub object: String,
    pub size: Option<u64>,
    pub path: String,
}

impl GitRepo {
    pub fn discover(start: &Path) -> Result<Self> {
        let toplevel_raw = run_git_stdout(start, &["rev-parse", "--show-toplevel"])?;
        let toplevel_path = PathBuf::from(toplevel_raw);
        let toplevel = std::fs::canonicalize(&toplevel_path).unwrap_or(toplevel_path);

        let common_raw = run_git_stdout(&toplevel, &["rev-parse", "--git-common-dir"])?;
        let common_path = PathBuf::from(common_raw);
        let joined = if common_path.is_absolute() {
            common_path
        } else {
            toplevel.join(common_path)
        };
        let common_dir = std::fs::canonicalize(&joined).unwrap_or(joined);

        Ok(Self {
            toplevel,
            common_dir,
        })
    }

    pub fn head_tree(&self) -> Result<Option<String>> {
        self.rev_tree("HEAD")
    }

    pub fn rev_tree(&self, rev: &str) -> Result<Option<String>> {
        validate_git_ref(rev)?;
        let spec = format!("{rev}^{{tree}}");
        let args = ["rev-parse", "--verify", "--quiet", spec.as_str()];
        let out = run_git_output(&self.toplevel, &args)?;
        if out.status.success() {
            return parse_utf8_trimmed(out.stdout, &format!("rev-parse {spec}")).map(Some);
        }
        if out.status.code() == Some(1) {
            return Ok(None);
        }
        Err(git_failure(&args, &out))
    }

    pub fn head_sha(&self) -> Result<String> {
        run_git_stdout(&self.toplevel, &["rev-parse", "HEAD"])
    }

    pub fn is_dirty_tracked(&self) -> Result<bool> {
        let out = run_git_stdout(
            &self.toplevel,
            &["status", "--porcelain", "--untracked-files=no"],
        )?;
        Ok(!out.is_empty())
    }

    pub fn changed_files_since(
        &self,
        base_ref: Option<&str>,
        default_base: &str,
    ) -> Result<Vec<String>> {
        self.changed_files_filtered(base_ref, default_base, None)
    }

    pub fn changed_files_filtered(
        &self,
        base_ref: Option<&str>,
        default_base: &str,
        diff_filter: Option<&str>,
    ) -> Result<Vec<String>> {
        let candidate = base_ref.unwrap_or(default_base);
        validate_git_ref(candidate)?;
        let Some(head_tree) = self.head_tree()? else {
            return Ok(Vec::new());
        };

        let resolved = self.resolve_base_commit(candidate, base_ref.is_some())?;
        if base_ref.is_some() && resolved.is_none() {
            return Err(ShieldError::Git(format!(
                "base ref {candidate:?} does not resolve to a commit"
            )));
        }

        let filter_arg = diff_filter.map(|f| format!("--diff-filter={f}"));

        if let Some(resolved) = resolved {
            if self.has_merge_base(&resolved)? {
                let range = format!("{resolved}...HEAD");
                let mut args = vec!["diff", "--name-only", "--no-renames", "-z"];
                if let Some(ref f) = filter_arg {
                    args.push(f.as_str());
                }
                args.push(range.as_str());
                let out = run_git_output(&self.toplevel, &args)?;
                if !out.status.success() {
                    return Err(git_failure(&args, &out));
                }
                return parse_nul_paths(out.stdout);
            }
            if base_ref.is_some() {
                return Err(ShieldError::Git(format!(
                    "no merge-base between base ref {candidate:?} and HEAD; fetch deeper history"
                )));
            }
        }

        let empty_tree = if head_tree.len() == 64 {
            EMPTY_TREE_SHA256
        } else {
            EMPTY_TREE_SHA1
        };
        let mut args = vec!["diff", "--name-only", "--no-renames", "-z"];
        if let Some(ref f) = filter_arg {
            args.push(f.as_str());
        }
        args.push(empty_tree);
        args.push("HEAD");
        let out = run_git_output(&self.toplevel, &args)?;
        if !out.status.success() {
            return Err(git_failure(&args, &out));
        }
        parse_nul_paths(out.stdout)
    }

    pub fn staged_files(&self, diff_filter: Option<&str>) -> Result<Vec<String>> {
        let filter_arg = diff_filter.map(|f| format!("--diff-filter={f}"));
        let mut args = vec!["diff", "--cached", "--name-only", "--no-renames", "-z"];
        if let Some(ref f) = filter_arg {
            args.push(f.as_str());
        }
        let out = run_git_output(&self.toplevel, &args)?;
        if !out.status.success() {
            return Err(git_failure(&args, &out));
        }
        parse_nul_paths(out.stdout)
    }

    pub fn modified_tracked_files(&self, diff_filter: Option<&str>) -> Result<Vec<String>> {
        let filter_arg = diff_filter.map(|f| format!("--diff-filter={f}"));
        let mut args = vec!["diff", "--name-only", "--no-renames", "-z"];
        if let Some(ref f) = filter_arg {
            args.push(f.as_str());
        }
        let out = run_git_output(&self.toplevel, &args)?;
        if !out.status.success() {
            return Err(git_failure(&args, &out));
        }
        parse_nul_paths(out.stdout)
    }

    pub fn regular_tree_blob(
        &self,
        rev: &str,
        rel_path: &str,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>> {
        validate_git_ref(rev)?;
        if rel_path.is_empty() || rel_path.contains('\0') {
            return Err(ShieldError::InvalidArg(format!(
                "invalid blob path {rel_path:?}"
            )));
        }
        let args = [
            "--literal-pathspecs",
            "ls-tree",
            "-l",
            "-z",
            rev,
            "--",
            rel_path,
        ];
        let out = run_git_output(&self.toplevel, &args)?;
        if !out.status.success() {
            return Err(git_failure(&args, &out));
        }
        let entries = parse_ls_tree_entries(&out.stdout)?;
        let Some(entry) = entries.into_iter().find(|e| e.path == rel_path) else {
            return Ok(None);
        };
        if entry.kind != "blob" || (entry.mode != "100644" && entry.mode != "100755") {
            return Err(ShieldError::Config(format!(
                "{rel_path} in {rev} is not a regular file (mode {})",
                entry.mode
            )));
        }
        let size = entry
            .size
            .ok_or_else(|| ShieldError::Git(format!("{rel_path} in {rev} has no blob size")))?;
        if size > max_bytes {
            return Err(ShieldError::Config(format!(
                "{rel_path} exceeds maximum readable size ({max_bytes} bytes)"
            )));
        }
        let bytes = self.object_bytes(&entry.object)?;
        if bytes.len() as u64 > max_bytes {
            return Err(ShieldError::Config(format!(
                "{rel_path} exceeds maximum readable size ({max_bytes} bytes)"
            )));
        }
        Ok(Some(bytes))
    }

    pub fn index_regular_blob(&self, rel_path: &str, max_bytes: u64) -> Result<Option<Vec<u8>>> {
        if rel_path.is_empty() || rel_path.contains('\0') {
            return Err(ShieldError::InvalidArg(format!(
                "invalid blob path {rel_path:?}"
            )));
        }
        let args = [
            "--literal-pathspecs",
            "ls-files",
            "--stage",
            "-z",
            "--",
            rel_path,
        ];
        let out = run_git_output(&self.toplevel, &args)?;
        if !out.status.success() {
            return Err(git_failure(&args, &out));
        }
        let mut matched = Vec::new();
        for record in out.stdout.split(|&b| b == 0) {
            if record.is_empty() {
                continue;
            }
            let text = std::str::from_utf8(record)
                .map_err(|err| ShieldError::Git(format!("non-UTF-8 git index entry: {err}")))?;
            let Some((meta, path)) = text.split_once('\t') else {
                return Err(ShieldError::Git(format!(
                    "malformed git ls-files --stage entry: {text:?}"
                )));
            };
            if path != rel_path {
                continue;
            }
            let parts: Vec<&str> = meta.split_whitespace().collect();
            if parts.len() != 3 {
                return Err(ShieldError::Git(format!(
                    "malformed git ls-files --stage metadata: {meta:?}"
                )));
            }
            matched.push((
                parts[0].to_owned(),
                parts[1].to_owned(),
                parts[2].to_owned(),
            ));
        }

        if matched.is_empty() {
            return Ok(None);
        }
        if matched.len() > 1 || matched[0].2 != "0" {
            return Err(ShieldError::Config(format!(
                "{rel_path} has unmerged entries in the git index"
            )));
        }
        let (mode, object, _) = &matched[0];
        if mode != "100644" && mode != "100755" {
            return Err(ShieldError::Config(format!(
                "{rel_path} in git index is not a regular file (mode {mode})"
            )));
        }
        let size = self.object_size(object)?;
        if size > max_bytes {
            return Err(ShieldError::Config(format!(
                "{rel_path} exceeds maximum readable size ({max_bytes} bytes)"
            )));
        }
        let bytes = self.object_bytes(object)?;
        if bytes.len() as u64 > max_bytes {
            return Err(ShieldError::Config(format!(
                "{rel_path} exceeds maximum readable size ({max_bytes} bytes)"
            )));
        }
        Ok(Some(bytes))
    }

    pub fn head_tree_entries(&self) -> Result<Vec<TreeEntry>> {
        let args = ["ls-tree", "-r", "-l", "-z", "HEAD"];
        let out = run_git_output(&self.toplevel, &args)?;
        if !out.status.success() {
            return Err(git_failure(&args, &out));
        }
        parse_ls_tree_entries(&out.stdout)
    }

    pub fn object_size(&self, object: &str) -> Result<u64> {
        validate_hex_oid(object)?;
        let raw = run_git_stdout(&self.toplevel, &["cat-file", "-s", object])?;
        raw.trim().parse::<u64>().map_err(|err| {
            ShieldError::Git(format!("failed to parse git object size {raw:?}: {err}"))
        })
    }

    pub fn object_bytes(&self, object: &str) -> Result<Vec<u8>> {
        validate_hex_oid(object)?;
        let args = ["cat-file", "blob", object];
        let out = run_git_output(&self.toplevel, &args)?;
        if !out.status.success() {
            return Err(git_failure(&args, &out));
        }
        Ok(out.stdout)
    }

    pub fn blob_bytes(&self, rev: &str, rel_path: &str) -> Result<Option<Vec<u8>>> {
        validate_git_ref(rev)?;
        if rel_path.is_empty() || rel_path.contains('\0') {
            return Err(ShieldError::InvalidArg(format!(
                "invalid blob path {rel_path:?}"
            )));
        }
        let spec = format!("{rev}:{rel_path}");
        let args = ["cat-file", "blob", spec.as_str()];
        let out = run_git_output(&self.toplevel, &args)?;
        if out.status.success() {
            return Ok(Some(out.stdout));
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains("does not exist")
            || stderr.contains("Not a valid object name")
            || stderr.contains("exists on disk, but not in")
        {
            return Ok(None);
        }
        Err(git_failure(&args, &out))
    }

    pub fn tracked_files(&self) -> Result<Vec<String>> {
        let args = ["ls-files", "-z"];
        let out = run_git_output(&self.toplevel, &args)?;
        if !out.status.success() {
            return Err(git_failure(&args, &out));
        }
        parse_nul_paths(out.stdout)
    }

    pub fn commits_ahead(&self, default_base: &str) -> Result<usize> {
        validate_git_ref(default_base)?;
        if self.head_tree()?.is_none() {
            return Ok(0);
        }

        let raw_count = if let Some(resolved) = self.resolve_base_commit(default_base, false)? {
            let range = format!("{resolved}..HEAD");
            run_git_stdout(&self.toplevel, &["rev-list", "--count", range.as_str()])?
        } else {
            run_git_stdout(&self.toplevel, &["rev-list", "--count", "HEAD"])?
        };

        raw_count
            .parse::<usize>()
            .map_err(|err| ShieldError::Git(format!("invalid commit count {raw_count:?}: {err}")))
    }

    fn resolve_base_commit(&self, base: &str, explicit: bool) -> Result<Option<String>> {
        validate_git_ref(base)?;
        if let Some(base_sha) = self.resolve_commit_sha(base)? {
            // When working directly on `base_branch` (e.g. local commits on `main`),
            // fall back to `origin/<base>` or `@{upstream}` if it points to a different commit.
            if !explicit
                && let Ok(head_sha) = self.head_sha()
                && base_sha == head_sha
            {
                if !base.starts_with("origin/") {
                    let remote_ref = format!("origin/{base}");
                    if let Some(remote_sha) = self.resolve_commit_sha(&remote_ref)?
                        && remote_sha != head_sha
                    {
                        return Ok(Some(remote_ref));
                    }
                }
                if let Some(upstream_sha) = self.resolve_commit_sha("@{upstream}")?
                    && upstream_sha != head_sha
                {
                    return Ok(Some("@{upstream}".to_owned()));
                }
            }
            return Ok(Some(base.to_owned()));
        }
        if !base.starts_with("origin/") {
            let remote_ref = format!("origin/{base}");
            if self.resolve_commit_sha(&remote_ref)?.is_some() {
                return Ok(Some(remote_ref));
            }
        }
        Ok(None)
    }

    fn has_merge_base(&self, rev: &str) -> Result<bool> {
        validate_git_ref(rev)?;
        let args = ["merge-base", rev, "HEAD"];
        let out = run_git_output(&self.toplevel, &args)?;
        if out.status.success() {
            return Ok(true);
        }
        if out.status.code() == Some(1) {
            return Ok(false);
        }
        Err(git_failure(&args, &out))
    }

    fn resolve_commit_sha(&self, rev: &str) -> Result<Option<String>> {
        validate_git_ref(rev)?;
        let spec = format!("{rev}^{{commit}}");
        let args = ["rev-parse", "--verify", "--quiet", spec.as_str()];
        let out = run_git_output(&self.toplevel, &args)?;
        if out.status.success() {
            return parse_utf8_trimmed(out.stdout, &format!("rev-parse {spec}")).map(Some);
        }
        if out.status.code() == Some(1) {
            return Ok(None);
        }
        Err(git_failure(&args, &out))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StampKind {
    Verify,
    Review,
    Design,
    SpecReview,
}

impl StampKind {
    fn as_dir_name(self) -> &'static str {
        match self {
            Self::Verify => "verify",
            Self::Review => "review",
            Self::Design => "design",
            Self::SpecReview => "spec-review",
        }
    }
}

#[derive(Debug, Clone)]
pub struct StateStore {
    primary: PathBuf,
    fallback: PathBuf,
    max_entries: usize,
    design_max_entries: usize,
}

impl StateStore {
    pub fn for_repo(repo: &GitRepo) -> Self {
        Self {
            primary: repo.common_dir.join("agent-state"),
            fallback: repo.toplevel.join(".tmp").join("agent-state"),
            max_entries: DEFAULT_MAX_ENTRIES,
            design_max_entries: DEFAULT_DESIGN_MAX_ENTRIES,
        }
    }

    pub fn with_dirs(primary: PathBuf, fallback: PathBuf, max_entries: usize) -> Self {
        Self {
            primary,
            fallback,
            max_entries,
            design_max_entries: max_entries,
        }
    }

    fn cap_for(&self, kind: StampKind) -> usize {
        match kind {
            StampKind::Design => self.design_max_entries,
            StampKind::Verify | StampKind::Review | StampKind::SpecReview => self.max_entries,
        }
    }

    pub fn write_json<T: Serialize>(
        &self,
        kind: StampKind,
        stamp_key: &str,
        value: &T,
    ) -> Result<PathBuf> {
        validate_stamp_key(stamp_key)?;
        let mut payload = serde_json::to_vec_pretty(value)?;
        payload.push(b'\n');
        let cap = self.cap_for(kind);

        let primary_dir = self.primary.join(kind.as_dir_name());
        match write_stamp_in_dir(&self.primary, &primary_dir, stamp_key, &payload, cap) {
            Ok(path) => Ok(path),
            Err(WriteAttemptError::FallbackEligible(_)) => {
                let fallback_dir = self.fallback.join(kind.as_dir_name());
                match write_stamp_in_dir(&self.fallback, &fallback_dir, stamp_key, &payload, cap) {
                    Ok(path) => Ok(path),
                    Err(WriteAttemptError::FallbackEligible(err)) => Err(err.into()),
                    Err(WriteAttemptError::Fatal(err)) => Err(err),
                }
            }
            Err(WriteAttemptError::Fatal(err)) => Err(err),
        }
    }

    pub fn read_json<T: DeserializeOwned>(
        &self,
        kind: StampKind,
        stamp_key: &str,
    ) -> Result<Option<T>> {
        validate_stamp_key(stamp_key)?;
        let filename = format!("{stamp_key}.json");

        let primary_dir = self.primary.join(kind.as_dir_name());
        let primary_path = primary_dir.join(&filename);
        let fallback_dir = self.fallback.join(kind.as_dir_name());
        let fallback_path = fallback_dir.join(&filename);

        let mut first_err: Option<ShieldError> = None;
        let primary_entry = read_stamp_file::<T>(&self.primary, &primary_path, &mut first_err);

        // When primary holds a valid stamp and is writable, never allow `.tmp/` fallback
        // to override it by mtime. Only consult fallback if primary is absent/corrupt or
        // primary is read-only (e.g. sandboxed ROFS where a newer stamp was written to `.tmp/`).
        if let Some((p_mtime, p_val)) = primary_entry {
            if is_dir_writable(&primary_dir) {
                return Ok(Some(p_val));
            }
            if let Some((f_mtime, f_val)) =
                read_stamp_file::<T>(&self.fallback, &fallback_path, &mut first_err)
                && f_mtime > p_mtime
            {
                return Ok(Some(f_val));
            }
            return Ok(Some(p_val));
        }

        if let Some((_, f_val)) =
            read_stamp_file::<T>(&self.fallback, &fallback_path, &mut first_err)
        {
            return Ok(Some(f_val));
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(None)
    }
}

fn read_stamp_file<T: DeserializeOwned>(
    store_root: &Path,
    path: &Path,
    first_err: &mut Option<ShieldError>,
) -> Option<(SystemTime, T)> {
    if path_has_symlink_component(store_root, path) {
        return None;
    }
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => meta,
        Ok(_) => return None,
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied
            ) =>
        {
            return None;
        }
        Err(err) => {
            if first_err.is_none() {
                *first_err = Some(err.into());
            }
            return None;
        }
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied
            ) =>
        {
            return None;
        }
        Err(err) => {
            if first_err.is_none() {
                *first_err = Some(err.into());
            }
            return None;
        }
    };
    match serde_json::from_slice::<T>(&bytes) {
        Ok(value) => {
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            Some((mtime, value))
        }
        Err(err) => {
            if first_err.is_none() {
                *first_err = Some(err.into());
            }
            None
        }
    }
}

fn is_dir_writable(dir: &Path) -> bool {
    let Ok(nonce) = random_nonce_hex() else {
        return false;
    };
    let probe = dir.join(format!(".writable-probe.{}.{nonce}", std::process::id()));
    match open_temp_file(&probe) {
        Ok(file) => {
            drop(file);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

enum WriteAttemptError {
    FallbackEligible(std::io::Error),
    Fatal(ShieldError),
}

fn write_stamp_in_dir(
    store_root: &Path,
    dir: &Path,
    tree_sha: &str,
    payload: &[u8],
    max_entries: usize,
) -> std::result::Result<PathBuf, WriteAttemptError> {
    if path_has_symlink_component(store_root, dir) {
        return Err(WriteAttemptError::Fatal(ShieldError::Config(format!(
            "refusing to write state into symlinked directory {}",
            dir.display()
        ))));
    }
    if let Err(err) = ensure_private_dir(dir) {
        if is_fallback_error(&err) {
            return Err(WriteAttemptError::FallbackEligible(err));
        }
        return Err(WriteAttemptError::Fatal(err.into()));
    }
    if path_has_symlink_component(store_root, dir) {
        return Err(WriteAttemptError::Fatal(ShieldError::Config(format!(
            "refusing to write state into symlinked directory {}",
            dir.display()
        ))));
    }

    let nonce = random_nonce_hex().map_err(WriteAttemptError::Fatal)?;
    let tmp_name = format!("{tree_sha}.json.tmp.{}.{nonce}", std::process::id());
    let tmp_path = dir.join(tmp_name);
    let final_path = dir.join(format!("{tree_sha}.json"));

    let mut file = match open_temp_file(&tmp_path) {
        Ok(file) => file,
        Err(err) => {
            if is_fallback_error(&err) {
                return Err(WriteAttemptError::FallbackEligible(err));
            }
            return Err(WriteAttemptError::Fatal(err.into()));
        }
    };

    let write_res = file.write_all(payload).and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        if is_fallback_error(&err) {
            return Err(WriteAttemptError::FallbackEligible(err));
        }
        return Err(WriteAttemptError::Fatal(err.into()));
    }

    if let Err(err) = std::fs::rename(&tmp_path, &final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        if is_fallback_error(&err) {
            return Err(WriteAttemptError::FallbackEligible(err));
        }
        return Err(WriteAttemptError::Fatal(err.into()));
    }

    prune_old_entries(dir, &final_path, max_entries).map_err(WriteAttemptError::Fatal)?;
    Ok(final_path)
}

fn path_has_symlink_component(store_root: &Path, target: &Path) -> bool {
    // Check store_root itself (and its parent if store_root is inside `.tmp`) plus every
    // component down to target.
    if let Ok(meta) = std::fs::symlink_metadata(store_root)
        && meta.file_type().is_symlink()
    {
        return true;
    }
    let Ok(rel) = target.strip_prefix(store_root) else {
        return false;
    };
    let mut cur = store_root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = std::fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            return true;
        }
    }
    false
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn open_temp_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn is_fallback_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::PermissionDenied
            | ErrorKind::ReadOnlyFilesystem
            | ErrorKind::NotADirectory
            | ErrorKind::AlreadyExists
    )
}

fn prune_old_entries(dir: &Path, keep_path: &Path, max_entries: usize) -> Result<()> {
    let mut entries: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry_res in std::fs::read_dir(dir)? {
        let entry = match entry_res {
            Ok(entry) => entry,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension() != Some(OsStr::new("json")) {
            continue;
        }
        let mtime = match entry.metadata() {
            Ok(meta) => meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        entries.push((mtime, path));
    }

    if entries.len() <= max_entries {
        return Ok(());
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut remaining = entries.len();
    for (_, path) in entries {
        if remaining <= max_entries {
            break;
        }
        if path == keep_path {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => remaining -= 1,
            Err(err) if err.kind() == ErrorKind::NotFound => remaining -= 1,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn validate_git_ref(rev: &str) -> Result<()> {
    if rev.trim().is_empty() || rev.trim_start().starts_with('-') || rev.contains('\0') {
        return Err(ShieldError::InvalidArg(format!("invalid git ref {rev:?}")));
    }
    Ok(())
}

fn validate_stamp_key(key: &str) -> Result<()> {
    if key.is_empty()
        || key == "."
        || key.contains('/')
        || key.contains('\\')
        || key.contains('\0')
        || key.contains("..")
    {
        return Err(ShieldError::InvalidArg(format!(
            "invalid stamp key {key:?}"
        )));
    }
    let mut components = Path::new(key).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(ShieldError::InvalidArg(format!(
            "invalid stamp key {key:?}"
        ))),
    }
}

fn random_nonce_hex() -> Result<String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes)
        .map_err(|err| ShieldError::Io(std::io::Error::other(err.to_string())))?;
    let mut out = String::with_capacity(16);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    Ok(out)
}

fn run_git_output(cwd: &Path, args: &[&str]) -> Result<Output> {
    let out = Command::new("git")
        .env("LC_MESSAGES", "C")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()?;
    Ok(out)
}

fn run_git_stdout(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = run_git_output(cwd, args)?;
    if !out.status.success() {
        return Err(git_failure(args, &out));
    }
    parse_utf8_trimmed(out.stdout, &args.join(" "))
}

fn parse_utf8_trimmed(bytes: Vec<u8>, label: &str) -> Result<String> {
    let text = String::from_utf8(bytes)
        .map_err(|err| ShieldError::Git(format!("non-utf8 git output for {label}: {err}")))?;
    Ok(text.trim_end_matches(['\r', '\n']).to_owned())
}

fn parse_nul_paths(bytes: Vec<u8>) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    for segment in bytes.split(|b| *b == 0) {
        if segment.is_empty() {
            continue;
        }
        let path = String::from_utf8(segment.to_vec())
            .map_err(|err| ShieldError::Git(format!("non-utf8 path from git diff: {err}")))?;
        paths.push(path);
    }
    Ok(paths)
}

fn parse_ls_tree_entries(bytes: &[u8]) -> Result<Vec<TreeEntry>> {
    let mut entries = Vec::new();
    for record in bytes.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let text = std::str::from_utf8(record)
            .map_err(|err| ShieldError::Git(format!("non-UTF-8 git ls-tree entry: {err}")))?;
        let Some((meta, path)) = text.split_once('\t') else {
            return Err(ShieldError::Git(format!(
                "malformed git ls-tree entry: {text:?}"
            )));
        };
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() != 4 {
            return Err(ShieldError::Git(format!(
                "malformed git ls-tree metadata: {meta:?}"
            )));
        }
        let size = if parts[3] == "-" {
            None
        } else {
            let parsed = parts[3].parse::<u64>().map_err(|err| {
                ShieldError::Git(format!(
                    "invalid git ls-tree blob size {:?}: {err}",
                    parts[3]
                ))
            })?;
            Some(parsed)
        };
        entries.push(TreeEntry {
            mode: parts[0].to_owned(),
            kind: parts[1].to_owned(),
            object: parts[2].to_owned(),
            size,
            path: path.to_owned(),
        });
    }
    Ok(entries)
}

fn validate_hex_oid(oid: &str) -> Result<()> {
    let valid = (oid.len() == 40 || oid.len() == 64) && oid.bytes().all(|b| b.is_ascii_hexdigit());
    if !valid {
        return Err(ShieldError::Git(format!("invalid git object id {oid:?}")));
    }
    Ok(())
}

fn git_failure(args: &[&str], out: &Output) -> ShieldError {
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    let code = out
        .status
        .code()
        .map_or_else(|| "signal".to_owned(), |c| c.to_string());
    if stderr.is_empty() {
        ShieldError::Git(format!("git {} failed (exit {code})", args.join(" ")))
    } else {
        ShieldError::Git(format!(
            "git {} failed (exit {code}): {stderr}",
            args.join(" ")
        ))
    }
}
