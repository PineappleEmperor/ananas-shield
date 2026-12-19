use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::error::{Result, ShieldError};

const MAX_SYMLINK_HOPS: usize = 40;

enum OwnedComponent {
    RootDir,
    CurDir,
    ParentDir,
    Normal(OsString),
}

pub(crate) fn strip_leading_dot_slash(path: &str) -> &str {
    let mut normalized = path;
    while let Some(rest) = normalized.strip_prefix("./") {
        normalized = rest;
    }
    normalized
}

/// Resolve `input` component-by-component relative to canonical `repo`, following
/// symlinks before applying `..` (matching POSIX resolution) and rejecting any
/// path that escapes `repo`.
pub(crate) fn resolve_path_to_repo(repo: &Path, input: &Path) -> Result<(PathBuf, String)> {
    let mut queue = path_components_owned(input)?;
    let mut current = if input.is_absolute() {
        if matches!(queue.front(), Some(OwnedComponent::RootDir)) {
            queue.pop_front();
        }
        PathBuf::from("/")
    } else {
        repo.to_path_buf()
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
                        let parent_inside = current.parent().is_some_and(|p| p.starts_with(repo));
                        if !parent_inside {
                            return Err(ShieldError::Gate("path escapes repository".to_owned()));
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

    let rel = rel_posix(repo, &current)?;
    Ok((current, rel))
}

/// Resolve `input` component-by-component following symlinks before applying `..`
/// without requiring containment in a specific repository. Used to find the
/// actual target path before discovering which repository owns it.
pub(crate) fn resolve_path_freely(input: &Path) -> Result<PathBuf> {
    let mut queue = path_components_owned(input)?;
    let mut current = if input.is_absolute() {
        if matches!(queue.front(), Some(OwnedComponent::RootDir)) {
            queue.pop_front();
        }
        PathBuf::from("/")
    } else {
        std::env::current_dir()?
    };

    let mut hops = MAX_SYMLINK_HOPS;
    let mut in_missing_tail = false;

    while let Some(comp) = queue.pop_front() {
        if in_missing_tail {
            match comp {
                OwnedComponent::Normal(seg) => current.push(seg),
                OwnedComponent::CurDir => {}
                OwnedComponent::ParentDir => {
                    current.pop();
                }
                OwnedComponent::RootDir => current = PathBuf::from("/"),
            }
            continue;
        }

        match comp {
            OwnedComponent::RootDir => current = PathBuf::from("/"),
            OwnedComponent::CurDir => {}
            OwnedComponent::ParentDir => {
                current.pop();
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
                        } else {
                            current.pop();
                        }
                        while let Some(tc) = target_comps.pop_back() {
                            queue.push_front(tc);
                        }
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == ErrorKind::NotFound => {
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

    Ok(current)
}

/// Verify that no existing component of `rel` under `repo` is a symlink.
pub(crate) fn ensure_no_symlinks_under(repo: &Path, rel: &Path) -> Result<PathBuf> {
    let mut current = repo.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                current.push(seg);
                match std::fs::symlink_metadata(&current) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(ShieldError::Config(format!(
                            "refusing to traverse or modify symlink {:?}",
                            current.strip_prefix(repo).unwrap_or(&current)
                        )));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ShieldError::Config(format!(
                    "path {:?} must stay within repository root",
                    rel
                )));
            }
        }
    }
    Ok(current)
}

pub(crate) fn rel_posix(repo: &Path, abs: &Path) -> Result<String> {
    let rel = abs
        .strip_prefix(repo)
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
