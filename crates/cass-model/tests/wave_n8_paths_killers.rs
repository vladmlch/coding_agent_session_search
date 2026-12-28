//! Permanent Wave N.8 behavioral regression tests for `cass_model::model::paths`.
//!
//! Locks down:
//! - `M8-SEM-CASS-01`: `resolve_data_dir` `--db` parent isolation vs default dir & explicit override
//! - `M8-SEM-CASS-02`: `same_directory` canonical symlink identity vs distinct directories
//! - `M8-SEM-CASS-03`: `default_data_dir_with_source` `CASS_DATA_DIR` > `XDG_DATA_HOME` > `default`
//! - `default_db_path` and `default_data_dir` consistency

use cass_model::model::paths::{
    default_data_dir, default_data_dir_with_source, default_db_path, resolve_data_dir,
    same_directory,
};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    cass_data_dir: Option<String>,
    xdg_data_home: Option<String>,
}

impl EnvGuard {
    fn capture() -> Self {
        Self {
            cass_data_dir: std::env::var("CASS_DATA_DIR").ok(),
            xdg_data_home: std::env::var("XDG_DATA_HOME").ok(),
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        #[allow(unused_unsafe)]
        unsafe {
            match &self.cass_data_dir {
                Some(v) => std::env::set_var("CASS_DATA_DIR", v),
                None => std::env::remove_var("CASS_DATA_DIR"),
            }
            match &self.xdg_data_home {
                Some(v) => std::env::set_var("XDG_DATA_HOME", v),
                None => std::env::remove_var("XDG_DATA_HOME"),
            }
        }
    }
}

#[test]
fn same_directory_handles_literal_canonical_symlink_and_distinct_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let dir_a = tmp.path().join("dir_a");
    let dir_b = tmp.path().join("dir_b");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();

    // Literal equality (also covers non-existent paths)
    assert!(same_directory(&dir_a, &dir_a));
    let ghost = tmp.path().join("does_not_exist_yet");
    assert!(same_directory(&ghost, &ghost));
    assert!(!same_directory(&ghost, &tmp.path().join("other_ghost")));

    // Distinct existing directories must NOT match
    assert!(!same_directory(&dir_a, &dir_b));

    // Relative dot-segment resolving to the same directory must match
    let dot_a = dir_a.join(".").join("..").join("dir_a");
    assert!(same_directory(&dir_a, &dot_a));

    // Symlink resolving to dir_a must match dir_a and not dir_b (kills M8-SEM-CASS-02)
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let link_a = tmp.path().join("link_to_a");
        symlink(&dir_a, &link_a).unwrap();
        assert!(same_directory(&dir_a, &link_a));
        assert!(same_directory(&link_a, &dir_a));
        assert!(!same_directory(&link_a, &dir_b));
    }
}

#[test]
fn default_data_dir_with_source_env_precedence_and_trimming() {
    let _lock = ENV_LOCK.lock().unwrap();
    let _guard = EnvGuard::capture();

    let tmp = tempfile::tempdir().unwrap();
    let cass_dir = tmp.path().join("explicit_cass_data");
    let xdg_home = tmp.path().join("explicit_xdg_home");

    // 1. CASS_DATA_DIR takes strict precedence over XDG_DATA_HOME (kills M8-SEM-CASS-03)
    #[allow(unused_unsafe)]
    unsafe {
        std::env::set_var("CASS_DATA_DIR", format!("  {}  ", cass_dir.display()));
        std::env::set_var("XDG_DATA_HOME", xdg_home.display().to_string());
    }
    let (dir, src) = default_data_dir_with_source();
    assert_eq!(dir, cass_dir);
    assert_eq!(src, "env:CASS_DATA_DIR");
    assert_eq!(default_data_dir(), cass_dir);
    assert_eq!(default_db_path(), cass_dir.join("agent_search.db"));

    // 2. Whitespace-only CASS_DATA_DIR falls through to XDG_DATA_HOME
    #[allow(unused_unsafe)]
    unsafe {
        std::env::set_var("CASS_DATA_DIR", "   \t  ");
    }
    let (dir, src) = default_data_dir_with_source();
    assert_eq!(dir, xdg_home.join("coding-agent-search"));
    assert_eq!(src, "env:XDG_DATA_HOME");

    // 3. Both unset/blank falls through to platform default
    #[allow(unused_unsafe)]
    unsafe {
        std::env::remove_var("CASS_DATA_DIR");
        std::env::set_var("XDG_DATA_HOME", "   ");
    }
    let (dir, src) = default_data_dir_with_source();
    assert_eq!(src, "default");
    assert!(!dir.as_os_str().is_empty());
}

#[test]
fn resolve_data_dir_honors_override_and_external_db_isolation() {
    let _lock = ENV_LOCK.lock().unwrap();
    let _guard = EnvGuard::capture();

    let tmp = tempfile::tempdir().unwrap();
    let default_dir = tmp.path().join("live_default_data");
    let scratch_dir = tmp.path().join("scratch_probe");
    let explicit_data_dir = tmp.path().join("explicit_split_data");
    std::fs::create_dir_all(&default_dir).unwrap();
    std::fs::create_dir_all(&scratch_dir).unwrap();
    std::fs::create_dir_all(&explicit_data_dir).unwrap();

    #[allow(unused_unsafe)]
    unsafe {
        std::env::set_var("CASS_DATA_DIR", default_dir.display().to_string());
        std::env::remove_var("XDG_DATA_HOME");
    }

    // Rule 1: explicit --data-dir always wins even when --db is outside default
    let scratch_db = scratch_dir.join("probe.db");
    assert_eq!(
        resolve_data_dir(&Some(explicit_data_dir.clone()), Some(&scratch_db)),
        explicit_data_dir
    );

    // Rule 2: --db outside default dir isolates data dir to --db's parent (kills M8-SEM-CASS-01)
    assert_eq!(resolve_data_dir(&None, Some(&scratch_db)), scratch_dir);

    // Rule 3: --db inside default dir keeps default dir
    let live_db = default_dir.join("agent_search.db");
    assert_eq!(resolve_data_dir(&None, Some(&live_db)), default_dir);

    // Rule 3b: no --db keeps default dir
    assert_eq!(resolve_data_dir(&None, None), default_dir);

    // Rule 3c: bare filename --db with empty parent keeps default dir
    let bare_db = PathBuf::from("agent_search.db");
    assert_eq!(bare_db.parent(), Some(Path::new("")));
    assert_eq!(resolve_data_dir(&None, Some(&bare_db)), default_dir);
}
