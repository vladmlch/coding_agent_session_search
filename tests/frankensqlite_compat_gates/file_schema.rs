use coding_agent_search::franken_sync::Connection;
use coding_agent_search::franken_sync::Connection as FrankenConnection;
use coding_agent_search::franken_sync::SqliteValue;
use coding_agent_search::franken_sync::compat::RowExt;
use coding_agent_search::storage::sqlite::{CURRENT_SCHEMA_VERSION, FrankenStorage, SqliteStorage};
use std::fmt::Write as _;

// ============================================================================
// GATE 2: Existing C SQLite Database File Compatibility
// ============================================================================

#[test]
fn gate2_file_compat_create_with_rusqlite_read_with_franken_sync() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("test_compat.db");

    // Step 1: Create database with rusqlite (C SQLite)
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite open for write");
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA user_version=12;
            CREATE TABLE conversations (
                id INTEGER PRIMARY KEY,
                agent TEXT NOT NULL,
                workspace TEXT,
                created_at INTEGER NOT NULL,
                content TEXT
            );
        ",
        )
        .expect("rusqlite schema creation");

        // Insert test data
        for i in 0..10 {
            conn.execute(
                "INSERT INTO conversations (id, agent, workspace, created_at, content) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    i,
                    format!("agent_{}", i % 3),
                    format!("/workspace/{}", i),
                    1700000000 + i * 1000,
                    format!("conversation content for session {i}")
                ],
            ).expect("rusqlite insert");
        }
    }

    // Step 2: Open with franken_sync::Connection and verify
    let conn = Connection::open(db_path.to_str().unwrap())
        .expect("GATE 2.1 FAIL: franken_sync cannot open rusqlite-created database");

    // Verify row count
    let rows = conn
        .query("SELECT COUNT(*) FROM conversations")
        .expect("GATE 2.2 FAIL: franken_sync cannot query rusqlite-created table");

    assert_eq!(
        rows[0].get(0).unwrap(),
        &SqliteValue::Integer(10),
        "GATE 2.2 FAIL: Row count mismatch"
    );

    // Verify data integrity
    let rows = conn
        .query("SELECT id, agent, workspace, created_at, content FROM conversations ORDER BY id")
        .expect("GATE 2.3 FAIL: Cannot read all columns");

    assert_eq!(rows.len(), 10, "GATE 2.3 FAIL: Expected 10 rows");

    // Verify first row
    let first = &rows[0];
    assert_eq!(
        first.get(0).unwrap(),
        &SqliteValue::Integer(0),
        "GATE 2.3 FAIL: First row id mismatch"
    );
    assert_eq!(
        first.get(1).unwrap(),
        &SqliteValue::Text("agent_0".into()),
        "GATE 2.3 FAIL: First row agent mismatch"
    );
}

#[test]
fn gate2_file_compat_pragma_user_version() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("test_pragma.db");

    // Create with rusqlite, set user_version
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite open");
        conn.execute_batch("PRAGMA user_version=12;").unwrap();
        conn.execute_batch("CREATE TABLE t(x);").unwrap();
    }

    // Read with franken_sync::Connection
    let conn = Connection::open(db_path.to_str().unwrap())
        .expect("GATE 2.4 FAIL: Cannot open for PRAGMA check");

    let rows = conn
        .query("PRAGMA user_version")
        .expect("GATE 2.4 FAIL: Cannot read PRAGMA user_version");

    let version = rows[0].get(0).expect("version column");
    assert_eq!(
        version,
        &SqliteValue::Integer(12),
        "GATE 2.4 FAIL: PRAGMA user_version should be 12, got {version:?}"
    );
}

#[test]
fn gate2_file_compat_wal_mode() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("test_wal.db");

    // Create WAL-mode database with rusqlite
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite open");
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        conn.execute_batch("CREATE TABLE data(id INTEGER PRIMARY KEY, val TEXT);")
            .unwrap();
        conn.execute("INSERT INTO data VALUES (1, 'wal test')", [])
            .unwrap();
    }

    // Verify WAL files exist
    let wal_path = db_path.with_extension("db-wal");
    let shm_path = db_path.with_extension("db-shm");

    // Open with franken_sync::Connection (should handle WAL mode)
    let conn = Connection::open(db_path.to_str().unwrap())
        .expect("GATE 2.5 FAIL: Cannot open WAL-mode database");

    let rows = conn
        .query("SELECT val FROM data WHERE id = 1")
        .expect("GATE 2.5 FAIL: Cannot query WAL-mode database");

    assert_eq!(rows.len(), 1, "GATE 2.5 FAIL: Expected 1 row from WAL DB");
    assert_eq!(
        rows[0].get(0).unwrap(),
        &SqliteValue::Text("wal test".into()),
        "GATE 2.5 FAIL: WAL data mismatch"
    );

    // Log WAL file presence for diagnostics
    eprintln!(
        "  WAL file exists: {}, SHM file exists: {}",
        wal_path.exists(),
        shm_path.exists()
    );
}

/// GH #509: one stock SQLite read-only query on a healthy CASS archive whose
/// WAL holds no frames leaves `-shm` holding an unindexed "empty" WAL-index
/// header, because a read-only connection cannot delete the index on close.
/// A fresh CASS writer must commit, and keep committing, after that read.
#[test]
fn gh509_cass_writer_commits_after_a_stock_readonly_query() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("agent_search.db");
    let wal_path = dir.path().join("agent_search.db-wal");
    let shm_path = dir.path().join("agent_search.db-shm");

    // A healthy CASS archive whose WAL is checkpointed down to its header,
    // the state the reporter's archive was in (`-wal` of 32 bytes).
    let storage = FrankenStorage::open(&db_path).expect("create CASS archive");
    storage
        .raw()
        .execute("INSERT OR REPLACE INTO meta(key, value) VALUES('gh509_seed', '1')")
        .expect("seed write");
    storage
        .raw()
        .query("PRAGMA wal_checkpoint(TRUNCATE)")
        .expect("truncate the WAL");
    storage.close().expect("close with checkpoint");
    let wal_len = std::fs::metadata(&wal_path).map_or(0, |meta| meta.len());
    assert!(
        wal_len <= 32,
        "precondition: the WAL holds no frames (len {wal_len})"
    );

    // The trigger: one stock read-only query.
    {
        let stock = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("stock read-only open");
        let journal: String = stock
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("stock journal mode");
        assert_eq!(journal, "wal", "precondition: the archive is in WAL mode");
        let seeded: i64 = stock
            .query_row(
                "SELECT count(*) FROM meta WHERE key = 'gh509_seed'",
                [],
                |row| row.get(0),
            )
            .expect("stock read");
        assert_eq!(seeded, 1);
    }
    assert!(
        shm_path.exists(),
        "precondition: the stock reader left a WAL index"
    );

    // A fresh CASS writer commits, and keeps committing.
    let storage =
        FrankenStorage::open(&db_path).expect("reopen the CASS archive after the stock read");
    for n in 0..3 {
        let result = storage.raw().execute(&format!(
            "INSERT OR REPLACE INTO meta(key, value) VALUES('gh509_after_{n}', '{n}')"
        ));
        assert!(
            result.is_ok(),
            "commit {n} after a stock read-only query failed: {result:?}"
        );
    }
    storage.close().expect("close");

    // Both engines see every row.
    let stock = rusqlite::Connection::open(&db_path).expect("stock open");
    let rows: i64 = stock
        .query_row(
            "SELECT count(*) FROM meta WHERE key LIKE 'gh509_%'",
            [],
            |row| row.get(0),
        )
        .expect("stock count");
    assert_eq!(rows, 4);
    let franken = Connection::open(db_path.to_str().expect("utf-8 path")).expect("sqlite open");
    let rows = franken
        .query("SELECT count(*) FROM meta WHERE key LIKE 'gh509_%'")
        .expect("sqlite count");
    assert_eq!(
        rows[0].get(0).expect("count column"),
        &SqliteValue::Integer(4)
    );
}

#[test]
fn gate2_file_compat_filtered_query() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("test_filter.db");

    // Create with rusqlite
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite open");
        conn.execute_batch("CREATE TABLE msgs(id INTEGER PRIMARY KEY, agent TEXT, content TEXT);")
            .unwrap();
        conn.execute(
            "INSERT INTO msgs VALUES (1, 'claude', 'hello from claude')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO msgs VALUES (2, 'codex', 'hello from codex')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO msgs VALUES (3, 'claude', 'another claude msg')",
            [],
        )
        .unwrap();
    }

    // Query with franken_sync using parameter binding
    let conn = Connection::open(db_path.to_str().unwrap())
        .expect("GATE 2.6 FAIL: Cannot open for filtered query");

    let rows = conn
        .query_with_params(
            "SELECT id, content FROM msgs WHERE agent = ?1",
            &[SqliteValue::Text("claude".into())],
        )
        .expect("GATE 2.6 FAIL: Parameterized query on rusqlite DB failed");

    assert_eq!(
        rows.len(),
        2,
        "GATE 2.6 FAIL: Expected 2 claude rows, got {}",
        rows.len()
    );
}

#[test]
fn gate2_file_compat_write_back() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("test_writeback.db");

    // Create with rusqlite
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite open");
        conn.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY, val TEXT);")
            .unwrap();
        conn.execute("INSERT INTO t VALUES (1, 'original')", [])
            .unwrap();
    }

    // Write with franken_sync
    {
        let conn = Connection::open(db_path.to_str().unwrap())
            .expect("GATE 2.7 FAIL: Cannot open for write-back");
        conn.execute_with_params(
            "INSERT INTO t VALUES (?1, ?2)",
            &[
                SqliteValue::Integer(2),
                SqliteValue::Text("from franken_sync".into()),
            ],
        )
        .expect("GATE 2.7 FAIL: Cannot write to rusqlite-created DB");
    }

    // Verify with rusqlite that the write persisted
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite reopen");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count, 2,
            "GATE 2.7 FAIL: Write from franken_sync not visible to rusqlite"
        );
    }
}

#[test]
fn gate2_file_compat_cass_schema_simulation() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("test_cass_schema.db");

    // Create a simplified cass-like schema with rusqlite
    {
        let conn = rusqlite::Connection::open(&db_path).expect("rusqlite open");
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA user_version=12;

            CREATE TABLE conversations (
                id TEXT PRIMARY KEY,
                agent TEXT NOT NULL,
                workspace TEXT,
                project_dir TEXT,
                created_at INTEGER NOT NULL,
                updated_at INTEGER,
                model TEXT,
                title TEXT,
                message_count INTEGER DEFAULT 0,
                source_id TEXT DEFAULT 'local'
            );

            CREATE TABLE messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                conversation_id TEXT NOT NULL REFERENCES conversations(id),
                role TEXT NOT NULL,
                content TEXT,
                timestamp INTEGER,
                token_count INTEGER DEFAULT 0
            );

            CREATE INDEX idx_conv_agent ON conversations(agent);
            CREATE INDEX idx_conv_created ON conversations(created_at);
            CREATE INDEX idx_msg_conv ON messages(conversation_id);
        ",
        )
        .expect("cass schema creation");

        // Insert realistic test data
        conn.execute(
            "INSERT INTO conversations VALUES ('sess-001', 'claude_code', '/home/user/project', '/home/user/project', 1700000000, 1700001000, 'claude-3-opus', 'Debug auth flow', 5, 'local')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO messages VALUES (1, 'sess-001', 'user', 'Why is my auth failing?', 1700000000, 42)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO messages VALUES (2, 'sess-001', 'assistant', 'Let me check the auth middleware...', 1700000100, 150)",
            [],
        ).unwrap();
    }

    // Verify full schema compatibility with franken_sync
    let conn = Connection::open(db_path.to_str().unwrap())
        .expect("GATE 2.8 FAIL: Cannot open cass-like schema");

    // Read conversations
    let convs = conn
        .query("SELECT id, agent, workspace, created_at, title FROM conversations")
        .expect("GATE 2.8 FAIL: Cannot read conversations table");
    assert_eq!(convs.len(), 1);
    assert_eq!(
        convs[0].get(1).unwrap(),
        &SqliteValue::Text("claude_code".into())
    );

    // Read messages with join
    let msgs = conn
        .query(
            "SELECT m.role, m.content, c.agent FROM messages m JOIN conversations c ON m.conversation_id = c.id ORDER BY m.id",
        )
        .expect("GATE 2.8 FAIL: JOIN query on cass schema failed");
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].get(0).unwrap(), &SqliteValue::Text("user".into()));

    // Verify PRAGMA user_version
    let ver = conn.query("PRAGMA user_version").unwrap();
    assert_eq!(
        ver[0].get(0).unwrap(),
        &SqliteValue::Integer(12),
        "GATE 2.8 FAIL: Schema version mismatch"
    );
}

// ============================================================================
// GATE 3: FrankenStorage Migration/Schema Parity
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
struct TableInfoRow {
    cid: i64,
    name: String,
    col_type: String,
    not_null: i64,
    default_value: Option<String>,
    pk: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct IndexListRow {
    name: String,
    is_unique: i64,
    origin: String,
    is_partial: i64,
}

fn quoted_sql_literal(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('\'');
    for c in input.chars() {
        if c == '\'' {
            out.push('\'');
            out.push('\'');
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

fn schema_tables(conn: &rusqlite::Connection) -> Vec<String> {
    let mut stmt = conn
        .prepare(
            "SELECT name
             FROM sqlite_master
             WHERE type='table'
               AND name NOT LIKE 'sqlite_%'
               AND name NOT LIKE 'fts_messages_%'
             ORDER BY name",
        )
        .expect("prepare table listing");

    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .expect("query table listing");

    rows.collect::<Result<Vec<_>, _>>()
        .expect("collect table listing")
}

fn table_info(conn: &rusqlite::Connection, table_name: &str) -> Vec<TableInfoRow> {
    let mut sql = String::new();
    let _ = write!(
        &mut sql,
        "PRAGMA table_info({})",
        quoted_sql_literal(table_name)
    );

    let mut stmt = conn.prepare(&sql).expect("prepare PRAGMA table_info");
    let rows = stmt
        .query_map([], |row| {
            Ok(TableInfoRow {
                cid: row.get(0)?,
                name: row.get(1)?,
                col_type: row.get(2)?,
                not_null: row.get(3)?,
                default_value: row.get(4)?,
                pk: row.get(5)?,
            })
        })
        .expect("query PRAGMA table_info");

    rows.collect::<Result<Vec<_>, _>>()
        .expect("collect PRAGMA table_info")
}

fn index_list(conn: &rusqlite::Connection, table_name: &str) -> Vec<IndexListRow> {
    let mut sql = String::new();
    let _ = write!(
        &mut sql,
        "PRAGMA index_list({})",
        quoted_sql_literal(table_name)
    );

    let mut stmt = conn.prepare(&sql).expect("prepare PRAGMA index_list");
    let rows = stmt
        .query_map([], |row| {
            Ok(IndexListRow {
                name: row.get(1)?,
                is_unique: row.get(2)?,
                origin: row.get(3)?,
                is_partial: row.get(4)?,
            })
        })
        .expect("query PRAGMA index_list");

    let mut values = rows
        .collect::<Result<Vec<_>, _>>()
        .expect("collect PRAGMA index_list");
    values.sort();
    values
}

#[test]
fn gate3_schema_v1_transition_and_stamp_invariants() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_path = dir.path().join("transition_schema_v1.db");

    // Step 1: Build an existing cass DB via SqliteStorage.
    {
        let storage = SqliteStorage::open(&db_path).expect("create cass db");
        assert_eq!(
            storage.schema_version().expect("schema version"),
            CURRENT_SCHEMA_VERSION
        );
    }

    // Schema v1 must not materialize `_schema_migrations`.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open db with rusqlite");
        let schema_migration_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type='table' AND name='_schema_migrations'",
                [],
                |row| row.get(0),
            )
            .expect("query _schema_migrations existence");
        assert_eq!(
            schema_migration_rows, 0,
            "schema v1 must not create _schema_migrations"
        );
    }

    // Step 2: Reopen with FrankenStorage (idempotent schema v1).
    {
        let storage = FrankenStorage::open(&db_path).expect("reopen with FrankenStorage");
        assert_eq!(
            storage.schema_version().expect("franken schema version"),
            CURRENT_SCHEMA_VERSION
        );
    }

    // Step 3: Validate schema-v1 stamps, meta.schema_version, and 3-column FTS5.
    let conn = FrankenConnection::open(db_path.to_str().expect("db path str"))
        .expect("reopen with franken_sync");
    let app_id: i64 = conn
        .query_row("PRAGMA application_id")
        .expect("query application_id")
        .get_typed(0)
        .expect("application_id col");
    assert_eq!(app_id, 0x4341_5353);

    let user_version: i64 = conn
        .query_row("PRAGMA user_version")
        .expect("query user_version")
        .get_typed(0)
        .expect("user_version col");
    assert_eq!(user_version, CURRENT_SCHEMA_VERSION);

    let rows = conn
        .query("SELECT value FROM meta WHERE key = 'schema_version'")
        .expect("query meta.schema_version");
    let meta_version: String = rows
        .first()
        .expect("meta row")
        .get_typed(0)
        .expect("meta value col");
    assert_eq!(
        meta_version,
        CURRENT_SCHEMA_VERSION.to_string(),
        "meta.schema_version should stay synchronized at schema v1"
    );

    let fts_cols: Vec<String> = conn
        .query("PRAGMA table_info(fts_messages)")
        .expect("query fts_messages columns")
        .iter()
        .map(|row| row.get_typed::<String>(1).expect("fts col name"))
        .collect();
    assert_eq!(
        fts_cols,
        vec!["content".to_string(), "title".to_string()],
        "schema v1 fts_messages must expose (content, title)"
    );
}

#[test]
fn gate3_schema_parity_reopened_db_matches_fresh_db() {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let db_a_path = dir.path().join("db_a_reopened.db");
    let db_b_path = dir.path().join("db_b_fresh_sqlite.db");

    // DB-A: create through SqliteStorage, then reopen through FrankenStorage.
    {
        let storage = SqliteStorage::open(&db_a_path).expect("create db-a with SqliteStorage");
        assert_eq!(
            storage.schema_version().expect("db-a schema version"),
            CURRENT_SCHEMA_VERSION
        );
    }
    {
        let storage = FrankenStorage::open(&db_a_path).expect("reopen db-a with FrankenStorage");
        assert_eq!(
            storage
                .schema_version()
                .expect("db-a franken schema version"),
            CURRENT_SCHEMA_VERSION
        );
    }

    // DB-B: fresh schema-v1 path.
    {
        let storage = FrankenStorage::open(&db_b_path).expect("create db-b with FrankenStorage");
        assert_eq!(
            storage.schema_version().expect("db-b schema version"),
            CURRENT_SCHEMA_VERSION
        );
    }

    let conn_a = rusqlite::Connection::open(&db_a_path).expect("open db-a with rusqlite");
    let conn_b = rusqlite::Connection::open(&db_b_path).expect("open db-b with rusqlite");

    let tables_a = schema_tables(&conn_a);
    let tables_b = schema_tables(&conn_b);
    assert_eq!(
        tables_a, tables_b,
        "table sets differ between reopened and fresh databases"
    );

    for table in &tables_a {
        let cols_a = table_info(&conn_a, table);
        let cols_b = table_info(&conn_b, table);
        assert_eq!(
            cols_a, cols_b,
            "PRAGMA table_info mismatch for table {table}"
        );

        let idx_a = index_list(&conn_a, table);
        let idx_b = index_list(&conn_b, table);
        assert_eq!(idx_a, idx_b, "PRAGMA index_list mismatch for table {table}");
    }
}

// ============================================================================
// Additional Verification: Features cass relies on
// ============================================================================

#[test]
fn verify_count_aggregate() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE TABLE t(x INTEGER)").unwrap();
    conn.execute("INSERT INTO t VALUES (1)").unwrap();
    conn.execute("INSERT INTO t VALUES (2)").unwrap();
    conn.execute("INSERT INTO t VALUES (3)").unwrap();

    let rows = conn.query("SELECT COUNT(*) FROM t").unwrap();
    assert_eq!(rows[0].get(0).unwrap(), &SqliteValue::Integer(3));
}

#[test]
fn verify_group_by_and_order_by() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE TABLE t(agent TEXT, cnt INTEGER)")
        .unwrap();
    conn.execute("INSERT INTO t VALUES ('claude', 1)").unwrap();
    conn.execute("INSERT INTO t VALUES ('codex', 1)").unwrap();
    conn.execute("INSERT INTO t VALUES ('claude', 1)").unwrap();

    let rows = conn
        .query("SELECT agent, SUM(cnt) as total FROM t GROUP BY agent ORDER BY total DESC")
        .unwrap();

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get(0).unwrap(), &SqliteValue::Text("claude".into()));
    assert_eq!(rows[0].get(1).unwrap(), &SqliteValue::Integer(2));
}

#[test]
fn verify_nullable_columns() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, val TEXT)")
        .unwrap();
    conn.execute_with_params(
        "INSERT INTO t VALUES (?1, ?2)",
        &[SqliteValue::Integer(1), SqliteValue::Null],
    )
    .unwrap();

    let rows = conn.query("SELECT val FROM t WHERE id = 1").unwrap();
    assert_eq!(
        rows[0].get(0).unwrap(),
        &SqliteValue::Null,
        "NULL column should return Null variant"
    );

    // IS NULL comparison
    let null_rows = conn.query("SELECT id FROM t WHERE val IS NULL").unwrap();
    assert_eq!(null_rows.len(), 1, "IS NULL should find 1 row");
}

#[test]
fn verify_like_operator() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE TABLE t(name TEXT)").unwrap();
    conn.execute("INSERT INTO t VALUES ('authentication')")
        .unwrap();
    conn.execute("INSERT INTO t VALUES ('authorization')")
        .unwrap();
    conn.execute("INSERT INTO t VALUES ('other')").unwrap();

    let rows = conn
        .query("SELECT name FROM t WHERE name LIKE 'auth%'")
        .unwrap();
    assert_eq!(rows.len(), 2, "LIKE 'auth%' should match 2 rows");
}

#[test]
fn verify_subquery() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE TABLE t(id INTEGER, val INTEGER)")
        .unwrap();
    conn.execute("INSERT INTO t VALUES (1, 10)").unwrap();
    conn.execute("INSERT INTO t VALUES (2, 20)").unwrap();
    conn.execute("INSERT INTO t VALUES (3, 30)").unwrap();

    let rows = conn
        .query("SELECT id FROM t WHERE val > (SELECT AVG(val) FROM t)")
        .unwrap();
    assert_eq!(rows.len(), 1, "Subquery should find 1 row above average");
    assert_eq!(rows[0].get(0).unwrap(), &SqliteValue::Integer(3));
}

#[test]
fn verify_coalesce_and_ifnull() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    let rows = conn
        .query("SELECT COALESCE(NULL, NULL, 'fallback')")
        .unwrap();
    assert_eq!(
        rows[0].get(0).unwrap(),
        &SqliteValue::Text("fallback".into())
    );

    let rows = conn.query("SELECT IFNULL(NULL, 'default')").unwrap();
    assert_eq!(
        rows[0].get(0).unwrap(),
        &SqliteValue::Text("default".into())
    );
}

#[test]
fn verify_begin_immediate() {
    let conn = Connection::open(":memory:").expect("in-memory connection");
    conn.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, val TEXT)")
        .unwrap();

    conn.execute("BEGIN IMMEDIATE").unwrap();
    conn.execute("INSERT INTO t VALUES (1, 'immediate')")
        .unwrap();
    conn.execute("COMMIT").unwrap();

    let rows = conn.query("SELECT val FROM t WHERE id = 1").unwrap();
    assert_eq!(
        rows[0].get(0).unwrap(),
        &SqliteValue::Text("immediate".into()),
        "BEGIN IMMEDIATE transaction should persist data"
    );
}
