//! Operator scan exclusions shared by Codex admission and raw-mirror capture.
//!
//! Generic exclusion policy lives in [`cass_source_policy`]. This module adds
//! Codex-specific rollout/compressed-rollout equivalence via
//! [`CodexScanExclusionsExt`].

use std::io;
use std::path::{Path, PathBuf};

pub use cass_source_policy::{ScanExclusions, resolve_existing_ancestor};

/// Codex-specific extensions for [`ScanExclusions`].
pub trait CodexScanExclusionsExt {
    /// FAD validates every configured namespace before Codex discovery. Keep
    /// an unresolvable policy from becoming a successful, wholly vetoed scan.
    fn validate_codex(&self) -> io::Result<()>;

    /// Codex treats a plain rollout and its compressed representation as one
    /// exact file exclusion. Keep the suffix spelling used by each path, and
    /// resolve aliases before removing the compression suffix, as FAD does.
    ///
    /// Discovery must distinguish a confirmed exclusion from a namespace it
    /// cannot resolve. Boolean admission callers continue to fail closed.
    fn try_excludes_codex(&self, path: &Path) -> io::Result<bool>;

    /// Boolean fail-closed wrapper around [`Self::try_excludes_codex`].
    fn excludes_codex(&self, path: &Path) -> bool {
        self.try_excludes_codex(path).unwrap_or(true)
    }
}

impl CodexScanExclusionsExt for ScanExclusions {
    fn validate_codex(&self) -> io::Result<()> {
        self.validate()?;
        for path in self.paths() {
            let absolute = self.absolute(path).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "unresolvable Codex exclusion")
            })?;
            resolve_existing_ancestor(&absolute)?;
        }
        Ok(())
    }

    fn try_excludes_codex(&self, path: &Path) -> io::Result<bool> {
        if self.try_excludes(path)? {
            return Ok(true);
        }
        if self.paths().is_empty() {
            return Ok(false);
        }
        let Some(logical_source) = codex_logical_path(path) else {
            return Ok(false);
        };
        let absolute_source = self.absolute(path).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "unresolvable Codex source path",
            )
        })?;
        if absolute_source.is_dir() {
            return Ok(false);
        }
        let mut resolved_source = None;
        for excluded in self.paths() {
            let absolute_excluded = self.absolute(excluded).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "unresolvable Codex exclusion")
            })?;
            if absolute_excluded.is_dir() {
                continue;
            }
            if let Some(logical_excluded) = codex_logical_path(excluded)
                && self.absolute(&logical_source) == self.absolute(&logical_excluded)
            {
                return Ok(true);
            }
            if resolved_source.is_none() {
                resolved_source = Some(codex_logical_path(&resolve_existing_ancestor(
                    &absolute_source,
                )?));
            }
            let resolved = resolve_existing_ancestor(&absolute_excluded)?;
            if let Some(logical_excluded) = codex_logical_path(&resolved)
                && resolved_source.as_ref().and_then(Option::as_ref) == Some(&logical_excluded)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn codex_logical_path(path: &Path) -> Option<PathBuf> {
    if franken_agent_detection::connectors::codex::is_compressed_rollout(path) {
        Some(path.with_extension(""))
    } else if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("rollout-"))
        && path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("jsonl"))
    {
        Some(path.to_path_buf())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn policy(root: &Path, value: &str) -> ScanExclusions {
        ScanExclusions::parse_in(value, Some(root.to_path_buf()))
    }

    #[cfg(unix)]
    #[test]
    fn namespace_errors_remain_fail_closed_and_are_reported_to_discovery() -> io::Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir()?;
        symlink("cycle", root.path().join("cycle"))?;
        let source = root.path().join("cycle/rollout-hidden.jsonl");
        let error = fs::canonicalize(&source).unwrap_err();
        let exclusions = policy(root.path(), "unrelated");
        exclusions.validate_codex()?;
        assert_eq!(
            exclusions.try_excludes_codex(&source).unwrap_err().kind(),
            error.kind()
        );
        assert!(exclusions.excludes(&source));
        assert!(exclusions.excludes_codex(&source));
        Ok(())
    }

    #[test]
    fn codex_file_exclusions_cover_both_representations_and_keep_directory_semantics()
    -> io::Result<()> {
        let root = tempfile::tempdir()?;
        for name in [
            "rollout-a.jsonl",
            "rollout-a.jsonl.zst",
            "rollout-b.JSONL",
            "rollout-b.JSONL.ZST",
        ] {
            std::fs::write(root.path().join(name), b"fixture")?;
        }
        for (plain, compressed) in [
            ("rollout-a.jsonl", "rollout-a.jsonl.zst"),
            ("rollout-b.JSONL", "rollout-b.JSONL.ZST"),
        ] {
            for excluded in [plain, compressed] {
                let policy = policy(root.path(), excluded);
                assert!(policy.excludes_codex(&root.path().join(plain)));
                assert!(policy.excludes_codex(&root.path().join(compressed)));
                assert!(!policy.excludes_codex(&root.path().join("rollout-neighbor.jsonl")));
            }
        }
        let directory = root.path().join("rollout-directory.jsonl");
        fs::create_dir(&directory)?;
        let exclusions = policy(root.path(), "rollout-directory.jsonl");
        assert!(exclusions.excludes_codex(&directory.join("rollout-private.jsonl")));
        assert!(!exclusions.excludes_codex(&root.path().join("rollout-directory.jsonl.zst")));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn codex_logical_exclusions_resolve_leaf_aliases_before_format_suffixes() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let plain = root.path().join("rollout-target.jsonl");
        let compressed = root.path().join("rollout-target.jsonl.zst");
        fs::write(&plain, b"plain")?;
        fs::write(&compressed, b"compressed")?;
        symlink(&plain, root.path().join("private-link"))?;
        symlink(&compressed, root.path().join("rollout-alias.jsonl.zst"))?;
        assert!(policy(root.path(), "private-link").excludes_codex(&compressed));
        assert!(
            policy(root.path(), "rollout-target.jsonl")
                .excludes_codex(&root.path().join("rollout-alias.jsonl.zst"))
        );
        Ok(())
    }
}
