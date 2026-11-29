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
