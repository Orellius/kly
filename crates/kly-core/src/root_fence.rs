use anyhow::{bail, Context, Result};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAccess {
    Read,
    Write,
    Unlink,
}

#[derive(Debug, Clone, Default)]
pub struct RootFence {
    root: Option<PathBuf>,
}

impl RootFence {
    pub fn unconstrained() -> Self {
        Self { root: None }
    }

    pub fn from_root(root: &Path) -> Result<Self> {
        let canon = std::fs::canonicalize(root)
            .with_context(|| format!("failed to canonicalize root '{}'", root.display()))?;
        Ok(Self { root: Some(canon) })
    }

    pub fn from_env() -> Result<Self> {
        match std::env::var("KLY_ROOT") {
            Ok(val) if !val.trim().is_empty() => Self::from_root(Path::new(val.trim())),
            _ => Ok(Self::unconstrained()),
        }
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Resolve a path relative to `cwd` and enforce `--root` containment.
    /// Resolves macOS `/tmp`, `/var`, `/etc` -> `/private/...` firmlinks and symlinks eagerly.
    pub fn resolve_path(
        &self,
        cwd: &Path,
        raw: &Path,
        access: PathAccess,
    ) -> Result<PathBuf> {
        let expanded = expand_tilde(raw);
        let candidate = if expanded.is_absolute() {
            expanded
        } else {
            cwd.join(expanded)
        };

        let resolved = canonicalize_partial(&candidate)?;

        if let Some(ref root) = self.root {
            if !resolved.starts_with(root) {
                bail!(
                    "root fence blocked {:?} access to '{}' (outside root '{}')",
                    access,
                    resolved.display(),
                    root.display()
                );
            }
        }
        Ok(resolved)
    }
}

fn expand_tilde(raw: &Path) -> PathBuf {
    let Some(s) = raw.to_str() else {
        return raw.to_path_buf();
    };
    if s == "~" {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = s.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    raw.to_path_buf()
}

/// Canonicalize the longest existing prefix of `path`, then normalize remaining components
/// while disallowing `..` traversal above the canonicalized prefix.
pub fn canonicalize_partial(path: &Path) -> Result<PathBuf> {
    if path.exists() {
        return std::fs::canonicalize(path)
            .with_context(|| format!("canonicalize failed for '{}'", path.display()));
    }

    let mut existing = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();

    while !existing.exists() {
        match existing.file_name() {
            Some(name) => {
                tail.push(name.to_os_string());
                if !existing.pop() {
                    break;
                }
            }
            None => break,
        }
    }

    let mut base = if existing.as_os_str().is_empty() {
        std::env::current_dir()?
    } else if existing.exists() {
        std::fs::canonicalize(&existing)?
    } else {
        existing
    };

    for part in tail.into_iter().rev() {
        let comp_path = Path::new(&part);
        for c in comp_path.components() {
            match c {
                Component::Normal(seg) => base.push(seg),
                Component::CurDir => {}
                Component::ParentDir => {
                    base.pop();
                }
                Component::RootDir | Component::Prefix(_) => {}
            }
        }
    }

    Ok(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_fence_blocks_escape_and_symlinks() {
        let tmp = std::env::temp_dir().join(format!("kly-fence-{}", std::process::id()));
        let root = tmp.join("workspace");
        let outside = tmp.join("outside.txt");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&outside, "secret").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link.txt")).unwrap();

        let fence = RootFence::from_root(&root).unwrap();

        // Inside file allowed
        assert!(fence
            .resolve_path(&root, Path::new("new_file.rs"), PathAccess::Write)
            .is_ok());

        // Parent traversal blocked
        assert!(fence
            .resolve_path(&root, Path::new("../outside.txt"), PathAccess::Read)
            .is_err());

        // Symlink pointing outside root blocked
        assert!(fence
            .resolve_path(&root, Path::new("link.txt"), PathAccess::Read)
            .is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
