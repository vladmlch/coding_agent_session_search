use coding_agent_search::franken_sync::Connection;
use coding_agent_search::storage::sqlite::{MigrationError, SqliteStorage};
use tempfile::TempDir;

use cass_test_support::database::create_v1_db;

#[test]
fn test_migration_v1_requires_rebuild() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("v1_to_curr.db");

    create_v1_db(&db_path);

    match SqliteStorage::open_or_rebuild(&db_path) {
        Err(MigrationError::Other(reason)) => {
            assert!(
                reason.contains("rebuild required")
                    && reason.contains("lacks the schema-v1 identity stamp"),
                "unexpected schema-v1 refusal reason for unstamped legacy V1 db: {reason}"
            );
            assert!(
                db_path.exists(),
                "refused unstamped legacy V1 db should remain untouched on disk"
            );
        }
        Ok(_) => panic!("expected schema-v1 stamp refusal for V1 schema, got Ok(_)"),
        Err(err) => panic!("expected MigrationError::Other(SchemaRebuildRequired), got {err}"),
    }
}

#[test]
fn test_rebuild_safety_on_corruption() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("corrupt.db");

    // Create a corrupted file
    std::fs::write(&db_path, "Not a SQLite file").unwrap();

    // open_or_rebuild should fail with RebuildRequired
    let result = SqliteStorage::open_or_rebuild(&db_path);

    match result {
        Err(MigrationError::RebuildRequired {
            reason,
            backup_path,
        }) => {
            println!("Rebuild required as expected: {}", reason);
            assert!(backup_path.is_some());
            let backup = backup_path.unwrap();
            assert!(backup.exists());

            // Verify backup contains original corrupted data
            let content = std::fs::read_to_string(&backup).unwrap();
            assert_eq!(content, "Not a SQLite file");

            // The original file should be gone (or replaced? logic says remove_database_files called)
            assert!(!db_path.exists());

            // Now we can "rebuild" by opening fresh
            let _new_storage = SqliteStorage::open(&db_path).expect("open fresh");
            assert!(db_path.exists());
        }
        _ => panic!("Should have required rebuild"),
    }
}

#[test]
fn test_missing_meta_triggers_rebuild() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("no_meta.db");

    // Create a valid SQLite DB but without meta table (simulating very old or broken state)
    {
        let conn = Connection::open(db_path.to_string_lossy().as_ref()).unwrap();
        conn.execute("CREATE TABLE some_table (id INTEGER)")
            .unwrap();
    }

    let result = SqliteStorage::open_or_rebuild(&db_path);
    match result {
        Err(MigrationError::RebuildRequired { reason, .. }) => {
            assert!(reason.contains("metadata"));
        }
        _ => panic!("Should have required rebuild due to missing meta"),
    }
}

#[test]
fn gh596_future_marker_blocks_rebuild_even_without_meta() -> anyhow::Result<()> {
    for (meta, ledger) in [
        (Some("9999"), false),
        (None, true),
        (Some("24"), true),
        (Some("1"), true),
    ] {
        let tmp = TempDir::new()?;
        let db_path = tmp.path().join("future.db");
        {
            use coding_agent_search::franken_sync::compat::{ConnectionExt, ParamValue};
            let conn = Connection::open(db_path.to_string_lossy().as_ref())?;
            if let Some(version) = meta {
                conn.execute("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT)")?;
                conn.execute_compat(
                    "INSERT INTO meta VALUES ('schema_version', ?1)",
                    &[ParamValue::from(version)],
                )?;
            }
            if ledger {
                conn.execute("CREATE TABLE _schema_migrations (version INTEGER PRIMARY KEY)")?;
                conn.execute("INSERT INTO _schema_migrations VALUES (9999)")?;
            }
            conn.execute("CREATE TABLE retained (body TEXT)")?;
            conn.execute("INSERT INTO retained VALUES ('preserve this row')")?;
            conn.close()?;
        }
        let original = std::fs::read(&db_path)?;
        assert!(!original.is_empty());
        for _ in 0..2 {
            let Err(MigrationError::NewerSchema(error)) = SqliteStorage::open_or_rebuild(&db_path)
            else {
                anyhow::bail!("expected a future-version refusal for {meta:?}, {ledger}");
            };
            assert_eq!(error.version, 9999);
            assert!(error.to_string().contains("newer than supported"));
            assert_eq!(std::fs::read(&db_path)?, original);
        }
    }
    Ok(())
}
