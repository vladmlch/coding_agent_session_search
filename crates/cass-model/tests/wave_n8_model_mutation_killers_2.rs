use std::fs;
use std::io;

use cass_model::model::cli_error::{CliError, WrapConfig};
use cass_model::resource_plan::daemon_monitor::ResourceMonitor;
use cass_model::resource_plan::fs_atomic::{
    atomic_exchange_paths, linux_atomic_exchange_is_unsupported,
};
use cass_model::search_defaults::{
    SearchMaintenanceJobKind, SearchMaintenanceMode, config_path, load_search_defaults_from,
};

#[test]
fn search_maintenance_mode_lock_values_and_flags() {
    let cases = [
        (SearchMaintenanceMode::Index, "index", false, true),
        (SearchMaintenanceMode::WatchStartup, "watch_startup", true, true),
        (SearchMaintenanceMode::Watch, "watch", true, false),
        (SearchMaintenanceMode::WatchOnce, "watch_once", false, true),
    ];
    for (mode, expected_str, watch_active, rebuild_active) in cases {
        assert_eq!(mode.as_lock_value(), expected_str);
        assert_eq!(SearchMaintenanceMode::parse_lock_value(expected_str), Some(mode));
        assert_eq!(
            SearchMaintenanceMode::parse_lock_value(&format!("  {expected_str}  ")),
            Some(mode)
        );
        assert_eq!(mode.watch_active(), watch_active);
        assert_eq!(mode.rebuild_active(), rebuild_active);
    }
    assert_eq!(SearchMaintenanceMode::parse_lock_value("unknown"), None);
    assert_eq!(SearchMaintenanceMode::parse_lock_value(""), None);
}

#[test]
fn search_maintenance_job_kind_lock_values_roundtrip() {
    let cases = [
        (SearchMaintenanceJobKind::LexicalRefresh, "lexical_refresh"),
        (SearchMaintenanceJobKind::SemanticAcquire, "semantic_acquire"),
        (SearchMaintenanceJobKind::SemanticRebuild, "semantic_rebuild"),
        (SearchMaintenanceJobKind::AnalyticsRebuild, "analytics_rebuild"),
    ];
    for (kind, expected_str) in cases {
        assert_eq!(kind.as_lock_value(), expected_str);
        assert_eq!(SearchMaintenanceJobKind::parse_lock_value(expected_str), Some(kind));
        assert_eq!(
            SearchMaintenanceJobKind::parse_lock_value(&format!("\t{expected_str}\n")),
            Some(kind)
        );
    }
    assert_eq!(SearchMaintenanceJobKind::parse_lock_value("bogus"), None);
    assert_eq!(SearchMaintenanceJobKind::parse_lock_value(""), None);
}

#[test]
fn load_search_defaults_from_valid_and_missing_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = dir.path().join("config.toml");
    fs::write(
        &cfg,
        "[search]\ntimeout_ms = 4321\nlimit = 42\nmode = \"lexical\"\n",
    )
    .expect("write config");

    let loaded = load_search_defaults_from(&cfg).expect("load valid config");
    assert_eq!(loaded.timeout_ms, Some(4321));
    assert_eq!(loaded.limit, Some(42));
    assert_eq!(loaded.mode.as_deref(), Some("lexical"));

    let missing = dir.path().join("does-not-exist.toml");
    let default_loaded = load_search_defaults_from(&missing).expect("missing file returns default");
    assert_eq!(default_loaded.timeout_ms, None);
    assert_eq!(default_loaded.limit, None);

    // config_path should resolve to Some(...) when HOME or XDG_CONFIG_HOME is set
    assert!(config_path().is_some());
}

#[test]
fn cli_error_reported_flag_display_and_wrap_config() {
    let normal = CliError::usage("bad flag --foo", Some("try --help".into()));
    assert!(!normal.was_already_reported());
    let rendered = format!("{normal}");
    assert!(rendered.contains("bad flag --foo"), "Display must include message: {rendered}");

    let reported = CliError::already_reported_from(&normal);
    assert!(reported.was_already_reported());
    assert_eq!(reported.code, normal.code);

    let direct_reported = CliError::already_reported(2, "usage", false);
    assert!(direct_reported.was_already_reported());

    let wrap_active = WrapConfig::new(Some(92), false);
    assert_eq!(wrap_active.effective_width(), Some(92));

    let wrap_disabled = WrapConfig::new(Some(92), true);
    assert_eq!(wrap_disabled.effective_width(), None);

    let wrap_none = WrapConfig::new(None, false);
    assert_eq!(wrap_none.effective_width(), None);
}

#[test]
fn daemon_monitor_memory_usage_human_and_linux_rss() {
    let mon = ResourceMonitor::new();
    let rss = mon.memory_usage();
    assert!(rss > 0, "current process RSS on Linux must be > 0, got {rss}");
    let human = mon.memory_usage_human();
    assert!(
        human.ends_with(" B")
            || human.ends_with(" KB")
            || human.ends_with(" MB")
            || human.ends_with(" GB"),
        "unexpected human memory format: {human}"
    );
    // For a Rust test binary on Linux, RSS is at least several hundred KB (not 0.00 B)
    assert!(!human.starts_with("0 "), "unexpected zero memory: {human}");
}

#[test]
fn fs_atomic_exchange_and_unsupported_error_detection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let left = dir.path().join("left.txt");
    let right = dir.path().join("right.txt");
    fs::write(&left, b"LEFT_PAYLOAD").expect("write left");
    fs::write(&right, b"RIGHT_PAYLOAD").expect("write right");

    atomic_exchange_paths(&left, &right).expect("atomic exchange on tmpfs/ext4");
    assert_eq!(fs::read(&left).unwrap(), b"RIGHT_PAYLOAD");
    assert_eq!(fs::read(&right).unwrap(), b"LEFT_PAYLOAD");

    // EINVAL (22 on Linux) must be classified as unsupported
    let einval_err = anyhow::Error::new(io::Error::from_raw_os_error(22));
    assert!(linux_atomic_exchange_is_unsupported(&einval_err));

    // ENOENT (2 on Linux) must NOT be classified as unsupported
    let enoent_err = anyhow::Error::new(io::Error::from_raw_os_error(2));
    assert!(!linux_atomic_exchange_is_unsupported(&enoent_err));
}
