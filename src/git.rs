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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRepo {
    pub toplevel: PathBuf,
    pub common_dir: PathBuf,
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

        if let Some(resolved) = resolved
            && self.has_merge_base(&resolved)?
        {
            let range = format!("{resolved}...HEAD");
            let args = ["diff", "--name-only", "-z", range.as_str()];
            let out = run_git_output(&self.toplevel, &args)?;
            if !out.status.success() {
                return Err(git_failure(&args, &out));
            }
            return parse_nul_paths(out.stdout);
        }

        let empty_tree = if head_tree.len() == 64 {
            EMPTY_TREE_SHA256
        } else {
            EMPTY_TREE_SHA1
        };
        let args = ["diff", "--name-only", "-z", empty_tree, "HEAD"];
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
}

impl StampKind {
    fn as_dir_name(self) -> &'static str {
        match self {
            Self::Verify => "verify",
            Self::Review => "review",
        }
    }
}

#[derive(Debug, Clone)]
pub struct StateStore {
    primary: PathBuf,
    fallback: PathBuf,
    max_entries: usize,
}

impl StateStore {
    pub fn for_repo(repo: &GitRepo) -> Self {
        Self::with_dirs(
            repo.common_dir.join("agent-state"),
            repo.toplevel.join(".tmp").join("agent-state"),
            DEFAULT_MAX_ENTRIES,
        )
    }

    pub fn with_dirs(primary: PathBuf, fallback: PathBuf, max_entries: usize) -> Self {
        Self {
            primary,
            fallback,
            max_entries,
        }
    }

    pub fn write_json<T: Serialize>(
        &self,
        kind: StampKind,
        tree_sha: &str,
        value: &T,
    ) -> Result<PathBuf> {
        validate_tree_sha(tree_sha)?;
        let mut payload = serde_json::to_vec_pretty(value)?;
        payload.push(b'\n');

        let primary_dir = self.primary.join(kind.as_dir_name());
        match write_stamp_in_dir(
            &self.primary,
            &primary_dir,
            tree_sha,
            &payload,
            self.max_entries,
        ) {
            Ok(path) => Ok(path),
            Err(WriteAttemptError::FallbackEligible(_)) => {
                let fallback_dir = self.fallback.join(kind.as_dir_name());
                match write_stamp_in_dir(
                    &self.fallback,
                    &fallback_dir,
                    tree_sha,
                    &payload,
                    self.max_entries,
                ) {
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
        tree_sha: &str,
    ) -> Result<Option<T>> {
        validate_tree_sha(tree_sha)?;
        let filename = format!("{tree_sha}.json");

        let mut best: Option<(SystemTime, T)> = None;
        let mut first_err: Option<ShieldError> = None;

        for base in [&self.primary, &self.fallback] {
            let dir = base.join(kind.as_dir_name());
            let path = dir.join(&filename);
            if path_has_symlink_component(base, &path) {
                continue;
            }
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_file() => meta,
                Ok(_) => continue,
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::NotFound
                            | ErrorKind::NotADirectory
                            | ErrorKind::PermissionDenied
                    ) =>
                {
                    continue;
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err.into());
                    }
                    continue;
                }
            };
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::NotFound
                            | ErrorKind::NotADirectory
                            | ErrorKind::PermissionDenied
                    ) =>
                {
                    continue;
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err.into());
                    }
                    continue;
                }
            };
            match serde_json::from_slice::<T>(&bytes) {
                Ok(value) => {
                    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    let replace = best
                        .as_ref()
                        .is_none_or(|(best_mtime, _)| mtime > *best_mtime);
                    if replace {
                        best = Some((mtime, value));
                    }
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err.into());
                    }
                }
            }
        }

        if let Some((_, value)) = best {
            return Ok(Some(value));
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(None)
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

fn validate_tree_sha(tree_sha: &str) -> Result<()> {
    if tree_sha.is_empty()
        || tree_sha == "."
        || tree_sha.contains('/')
        || tree_sha.contains('\\')
        || tree_sha.contains('\0')
        || tree_sha.contains("..")
    {
        return Err(ShieldError::InvalidArg(format!(
            "invalid tree_sha {tree_sha:?}"
        )));
    }
    let mut components = Path::new(tree_sha).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(ShieldError::InvalidArg(format!(
            "invalid tree_sha {tree_sha:?}"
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
