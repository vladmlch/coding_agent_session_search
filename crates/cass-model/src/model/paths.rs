//! Canonical application data/database paths and path-identity normalization.

use std::path::{Path, PathBuf};

pub fn default_db_path() -> PathBuf {
    default_data_dir().join("agent_search.db")
}

/// Resolve the effective data dir, honoring an explicit `--db` override
/// (GH #403).
///
/// Historically `--db` overrode only the SQLite path while every derived
/// asset — lexical/Tantivy index, raw-mirror, checkpoints, `index-run.lock` —
/// still resolved to the live data dir. A command that read as fully
/// sandboxed (`cass --db /scratch/probe.db index --full`) therefore wrote a
/// foreign database's lexical fingerprint into the LIVE install's checkpoint
/// and contended for the live install's locks.
///
/// Rules, in order:
/// 1. An explicit data-dir override (`--data-dir` / per-command flag) always
///    wins, preserving any deliberate split layout.
/// 2. Otherwise, when `--db` points OUTSIDE the default data dir, the db
///    file's parent directory becomes the data dir — the exact inverse of
///    the `data_dir.join("agent_search.db")` fallback — so a scratch db is
///    fully isolated.
/// 3. `--db <default_data_dir>/agent_search.db`, or no `--db` at all, keeps
///    the default data dir: existing setups are untouched.
pub fn resolve_data_dir(
    data_dir_override: &Option<PathBuf>,
    db_override: Option<&PathBuf>,
) -> PathBuf {
    if let Some(dir) = data_dir_override {
        return dir.clone();
    }
    let default_dir = default_data_dir();
    if let Some(parent) = db_override
        .and_then(|db| db.parent())
        .filter(|p| !p.as_os_str().is_empty())
        && !same_directory(parent, &default_dir)
    {
        return parent.to_path_buf();
    }
    default_dir
}

/// Best-effort path identity: canonicalize both sides when possible (resolves
/// symlinks and relative segments), fall back to the literal paths otherwise
/// (e.g. the default data dir does not exist yet on a fresh install).
pub fn same_directory(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

pub fn default_data_dir() -> PathBuf {
    default_data_dir_with_source().0
}

/// The default data dir and what chose it: `env:CASS_DATA_DIR`,
/// `env:XDG_DATA_HOME`, or `default` (the platform data dir).
pub fn default_data_dir_with_source() -> (PathBuf, &'static str) {
    if let Ok(dir) = dotenvy::var("CASS_DATA_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return (PathBuf::from(trimmed), "env:CASS_DATA_DIR");
        }
    }
    if let Ok(dir) = dotenvy::var("XDG_DATA_HOME") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return (
                PathBuf::from(trimmed).join("coding-agent-search"),
                "env:XDG_DATA_HOME",
            );
        }
    }
    let dir = directories::ProjectDirs::from("com", "coding-agent-search", "coding-agent-search")
        .map(|p| p.data_dir().to_path_buf())
        .or_else(|| dirs::home_dir().map(|h| h.join(".coding-agent-search")))
        .unwrap_or_else(|| PathBuf::from("./data"));
    (dir, "default")
}

fn fold_lexical_components<'a>(
    mut normalized: PathBuf,
    components: impl IntoIterator<Item = std::path::Component<'a>>,
) -> PathBuf {
    for component in components {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                let tail = normalized.components().next_back();
                if tail.is_some_and(|t| matches!(t, std::path::Component::Normal(_))) {
                    normalized.pop();
                } else if !tail.is_some_and(|t| matches!(t, std::path::Component::RootDir)) {
                    normalized.push(component.as_os_str());
                }
            }
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                normalized.push(component.as_os_str());
            }
            std::path::Component::Normal(_) => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

pub fn normalize_path_identity(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    // dunce: on Windows this identity also reaches error text, lock files and
    // checkpoints, so keep it out of the \\?\ verbatim form (txc9h). Readers
    // that compare a saved value re-normalize it (path_identities_match, watch
    // replay debt), so values saved by an older build still match.
    //
    // Resolve existing paths (including POSIX `symlink/..`) via the OS before
    // falling back to lexical `..` folding on non-existent suffixes.
    if let Ok(canonical) = dunce::canonicalize(&absolute) {
        return canonical;
    }

    let components: Vec<std::path::Component<'_>> = absolute.components().collect();
    for split_idx in (1..components.len()).rev() {
        let mut prefix = PathBuf::new();
        for c in &components[..split_idx] {
            prefix.push(c.as_os_str());
        }
        if let Ok(canonical_prefix) = dunce::canonicalize(&prefix) {
            return fold_lexical_components(
                canonical_prefix,
                components[split_idx..].iter().copied(),
            );
        }
    }

    fold_lexical_components(PathBuf::new(), components)
}

pub fn path_identities_match(lhs: &Path, rhs: &Path) -> bool {
    normalize_path_identity(lhs) == normalize_path_identity(rhs)
}

pub fn stored_path_identity_matches(saved: &str, current: &Path) -> bool {
    path_identities_match(Path::new(saved), current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn normalize_path_identity_existing_and_nonexisting_lexical_cases() {
        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let sub = base.join("a").join("b");
        fs::create_dir_all(&sub).unwrap();
        let existing = sub.join("file.jsonl");
        fs::write(&existing, "ok").unwrap();

        let with_dots = base.join("a").join(".").join("b").join("..").join("b").join("file.jsonl");
        assert_eq!(normalize_path_identity(&with_dots), existing);
        assert_eq!(
            normalize_path_identity(&normalize_path_identity(&with_dots)),
            existing
        );

        let nonexisting = base.join("a").join("b").join("..").join("future_dir").join("new.jsonl");
        let expected_nonexisting = base.join("a").join("future_dir").join("new.jsonl");
        assert_eq!(normalize_path_identity(&nonexisting), expected_nonexisting);
        assert_eq!(
            normalize_path_identity(&normalize_path_identity(&nonexisting)),
            expected_nonexisting
        );
    }

    #[test]
    fn normalize_path_identity_relative_path_resolves_against_cwd() {
        let rel = Path::new("./relative_cass_def01_nonexistent/../relative_cass_def01_leaf.jsonl");
        let norm = normalize_path_identity(rel);
        assert!(norm.is_absolute(), "normalized path must be absolute: {norm:?}");
        assert!(norm.ends_with("relative_cass_def01_leaf.jsonl"));
        assert_eq!(normalize_path_identity(&norm), norm);
    }

    #[cfg(unix)]
    #[test]
    fn cass_def_01_symlink_parent_dir_existing_and_nonexisting_posix_semantics() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let real_parent = base.join("real_parent");
        let real_child = real_parent.join("real_child");
        fs::create_dir_all(&real_child).unwrap();

        let sibling = real_parent.join("sibling.jsonl");
        fs::write(&sibling, "real sibling").unwrap();

        // Create a decoy at base/sibling.jsonl to prove lexical folding chooses the wrong file
        let decoy = base.join("sibling.jsonl");
        fs::write(&decoy, "decoy sibling").unwrap();

        let link_dir = base.join("link_dir");
        symlink(&real_child, &link_dir).unwrap();

        // 1. Existing file accessed via symlink/..
        let via_symlink_existing = link_dir.join("..").join("sibling.jsonl");
        assert_eq!(
            normalize_path_identity(&via_symlink_existing),
            sibling,
            "POSIX symlink/.. must resolve symlink before folding .."
        );
        assert!(path_identities_match(&via_symlink_existing, &sibling));
        assert!(!path_identities_match(&via_symlink_existing, &decoy));
        assert!(stored_path_identity_matches(
            via_symlink_existing.to_str().unwrap(),
            &sibling
        ));

        // 2. Non-existing file accessed via symlink/..
        let via_symlink_nonexisting = link_dir.join("..").join("future_session.jsonl");
        let expected_future = real_parent.join("future_session.jsonl");
        assert_eq!(
            normalize_path_identity(&via_symlink_nonexisting),
            expected_future,
            "POSIX symlink/.. on non-existing leaf must resolve existing symlink/.. prefix first"
        );
        // Idempotency
        assert_eq!(
            normalize_path_identity(&normalize_path_identity(&via_symlink_nonexisting)),
            expected_future
        );

        // 3. Non-existing nested directory with .. after symlink/..
        let via_symlink_nested = link_dir
            .join("..")
            .join("nonexistent_mid")
            .join("..")
            .join("future2.jsonl");
        let expected_future2 = real_parent.join("future2.jsonl");
        assert_eq!(normalize_path_identity(&via_symlink_nested), expected_future2);
        assert_eq!(
            normalize_path_identity(&normalize_path_identity(&via_symlink_nested)),
            expected_future2
        );
    }

    #[cfg(unix)]
    #[test]
    fn cass_def_01_critic_edge_cases_double_parent_dangling_and_root_clamp() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(tmp.path()).unwrap();
        let grandparent = base.join("gp");
        let parent = grandparent.join("p");
        let child = parent.join("c");
        fs::create_dir_all(&child).unwrap();

        let link_dir = base.join("link_c");
        symlink(&child, &link_dir).unwrap();

        // 1. Multi-level parent traversal after symlink into nonexistent sibling
        let two_up = link_dir.join("..").join("..").join("future_uncle.jsonl");
        let expected_two_up = grandparent.join("future_uncle.jsonl");
        assert_eq!(normalize_path_identity(&two_up), expected_two_up);
        assert_eq!(
            normalize_path_identity(&normalize_path_identity(&two_up)),
            expected_two_up
        );

        // 2. Dangling symlink does not panic and normalizes deterministically
        let dangling = base.join("dangling_link");
        symlink(base.join("does_not_exist_target"), &dangling).unwrap();
        let dangling_norm = normalize_path_identity(&dangling);
        assert!(dangling_norm.is_absolute());
        assert_eq!(normalize_path_identity(&dangling_norm), dangling_norm);

        // 3. Root clamping: /../../foo -> /foo
        let root_clamped = normalize_path_identity(Path::new("/../../cass_root_clamp_probe"));
        assert_eq!(root_clamped, PathBuf::from("/cass_root_clamp_probe"));
    }
}
