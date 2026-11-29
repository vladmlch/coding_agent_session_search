use cass_storage::franken_sync::Connection;
use std::path::Path;

// Helper to create a V1 database with some data
pub fn create_v1_db(path: &Path) {
    let conn = Connection::open(path.to_string_lossy().as_ref()).expect("create v1 db");
    conn.execute_batch(
        r"
        PRAGMA foreign_keys = ON;
        CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        INSERT INTO meta(key, value) VALUES('schema_version', '1');

        CREATE TABLE agents (
            id INTEGER PRIMARY KEY,
            slug TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL,
            version TEXT,
            kind TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );

        CREATE TABLE workspaces (
            id INTEGER PRIMARY KEY,
            path TEXT NOT NULL UNIQUE,
            display_name TEXT
        );

        CREATE TABLE conversations (
            id INTEGER PRIMARY KEY,
            agent_id INTEGER NOT NULL REFERENCES agents(id),
            workspace_id INTEGER REFERENCES workspaces(id),
            external_id TEXT,
            title TEXT,
            source_path TEXT NOT NULL,
            started_at INTEGER,
            ended_at INTEGER,
            approx_tokens INTEGER,
            metadata_json TEXT,
            UNIQUE(agent_id, external_id)
        );

        CREATE TABLE messages (
            id INTEGER PRIMARY KEY,
            conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            idx INTEGER NOT NULL,
            role TEXT NOT NULL,
            author TEXT,
            created_at INTEGER,
            content TEXT NOT NULL,
            extra_json TEXT,
            UNIQUE(conversation_id, idx)
        );

        CREATE TABLE snippets (
            id INTEGER PRIMARY KEY,
            message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
            file_path TEXT,
            start_line INTEGER,
            end_line INTEGER,
            language TEXT,
            snippet_text TEXT
        );

        CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);

        CREATE TABLE conversation_tags (
            conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
            PRIMARY KEY (conversation_id, tag_id)
        );

        -- Insert sample data
        INSERT INTO agents(slug, name, kind, created_at, updated_at)
        VALUES ('claude', 'Claude', 'cli', 1000, 1000);

        INSERT INTO conversations(agent_id, source_path, title, started_at)
        VALUES (1, '/logs/v1.jsonl', 'V1 Conversation', 2000);

        INSERT INTO messages(conversation_id, idx, role, content, created_at)
        VALUES (1, 0, 'user', 'Hello from V1', 2000);
        ",
    )
    .expect("setup v1 schema/data");
}

#[cfg(test)]
mod tests {
    use super::create_v1_db;
    use cass_storage::franken_sync::Connection;
    use cass_storage::franken_sync::compat::{ConnectionExt, RowExt};
    use cass_storage::storage::sqlite::{MigrationError, SqliteStorage};

    #[test]
    fn legacy_v1_seed_remains_unstamped() {
        let fixture = tempfile::TempDir::new().expect("legacy v1 fixture");
        let db_path = fixture.path().join("legacy-v1.db");
        create_v1_db(&db_path);
        let original_bytes = std::fs::read(&db_path).expect("read seeded legacy db");

        {
            let conn = Connection::open(db_path.to_string_lossy().as_ref())
                .expect("open seeded legacy db");
            let schema_version: String = conn
                .query_row_map(
                    "SELECT value FROM meta WHERE key = 'schema_version'",
                    &[],
                    |row| row.get_typed(0),
                )
                .expect("read legacy schema_version");
            assert_eq!(schema_version, "1");
            let title: String = conn
                .query_row_map("SELECT title FROM conversations WHERE id = 1", &[], |row| {
                    row.get_typed(0)
                })
                .expect("read legacy title");
            let content: String = conn
                .query_row_map("SELECT content FROM messages WHERE idx = 0", &[], |row| {
                    row.get_typed(0)
                })
                .expect("read legacy content");
            assert_eq!(title, "V1 Conversation");
            assert_eq!(content, "Hello from V1");
            let application_id: i64 = conn
                .query_row_map("PRAGMA application_id", &[], |row| row.get_typed(0))
                .expect("read legacy application_id");
            let user_version: i64 = conn
                .query_row_map("PRAGMA user_version", &[], |row| row.get_typed(0))
                .expect("read legacy user_version");
            assert_eq!(application_id, 0);
            assert_eq!(user_version, 0);
        }

        match SqliteStorage::open_or_rebuild(&db_path) {
            Err(MigrationError::Other(reason)) => {
                assert!(
                    reason.contains("rebuild required")
                        && reason.contains("lacks the schema-v1 identity stamp"),
                    "unexpected schema-v1 refusal reason for unstamped legacy V1 db: {reason}"
                );
            }
            Ok(_) => panic!("expected schema-v1 stamp refusal for V1 schema, got Ok(_)"),
            Err(err) => panic!("expected MigrationError::Other(SchemaRebuildRequired), got {err}"),
        }
        assert_eq!(
            std::fs::read(&db_path).expect("read refused legacy db"),
            original_bytes,
            "refused unstamped legacy V1 db should remain byte-identical on disk"
        );
    }
}
