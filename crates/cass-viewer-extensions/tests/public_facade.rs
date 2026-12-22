use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use cass_model::model::types::Conversation;
use cass_storage::franken_sync::Connection;
use cass_viewer_extensions::viewer_extensions::{facts, search_regions};
use serde_json::Value;

#[derive(Default)]
struct RecordingSink {
    batches: usize,
    docs: usize,
}

impl search_regions::RegionDocSink for RecordingSink {
    fn upsert_cass_documents(
        &mut self,
        documents: &[frankensearch::quill::cass::CassDocument],
    ) -> Result<()> {
        self.batches += 1;
        self.docs += documents.len();
        Ok(())
    }
}

#[derive(Clone, Default)]
struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl SharedWriter {
    fn contents(&self) -> String {
        let bytes = self.0.lock().expect("trace buffer lock");
        String::from_utf8(bytes.clone()).expect("tracing JSON output is UTF-8")
    }
}

impl io::Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("trace buffer lock")
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn canonical_storage_model_types_are_shared() {
    fn publish_sig(_: fn(&Connection, &Conversation, i64) -> Result<facts::FactPublishOutcome>) {}
    fn receipts_sig(_: fn(&Connection) -> Result<Vec<facts::IngestReceipt>>) {}
    fn roundtrip_conversation(conv: Conversation) -> Conversation {
        conv
    }
    fn roundtrip_connection(conn: &Connection) -> &Connection {
        conn
    }

    publish_sig(facts::publish_facts_for_canonical);
    receipts_sig(facts::list_incomplete_ingest_receipts);

    let conn = Connection::open(":memory:").expect("in-memory canonical connection");
    let _conn_ref = roundtrip_connection(&conn);
    let _ = roundtrip_conversation;

    let mut sink = RecordingSink::default();
    search_regions::RegionDocSink::upsert_cass_documents(&mut sink, &[])
        .expect("empty batch upsert");
    assert_eq!(sink.batches, 1);
    assert_eq!(sink.docs, 0);
}

#[test]
fn resolver_sees_viewer_member_sources() {
    use cass_model::subsystem_coverage_matrix::workspace_paths::{
        resolve_workspace_source_file, workspace_root_from_manifest_dir,
    };

    let root = workspace_root_from_manifest_dir(Path::new(env!("CARGO_MANIFEST_DIR")));
    let cases = [
        (
            "src/viewer_extensions/mod.rs",
            "crates/cass-viewer-extensions/src/viewer_extensions/mod.rs",
        ),
        (
            "src/viewer_extensions/facts.rs",
            "crates/cass-viewer-extensions/src/viewer_extensions/facts.rs",
        ),
    ];
    for (logical, canonical) in cases {
        let resolved = resolve_workspace_source_file(&root, logical);
        assert_eq!(
            resolved,
            root.join(canonical),
            "resolver output for {logical}"
        );
        assert!(
            resolved.is_file(),
            "resolved source is missing: {}",
            resolved.display()
        );
    }
}

#[test]
fn legacy_trace_target_is_preserved() {
    let conn = Connection::open(":memory:").expect("in-memory canonical connection");
    conn.execute_batch("CREATE TABLE viewer_meta (key TEXT PRIMARY KEY, value TEXT);")
        .expect("create viewer_meta table");
    conn.execute_with_params(
        "INSERT INTO viewer_meta (key, value) VALUES (?1, ?2)",
        &[
            cass_storage::franken_sync::SqliteValue::Text("ingest_receipt:1".to_string()),
            cass_storage::franken_sync::SqliteValue::Text("{not-valid-json".to_string()),
        ],
    )
    .expect("insert malformed ingest receipt");

    let buffer = SharedWriter::default();
    let writer_clone = buffer.clone();
    let filter =
        tracing_subscriber::EnvFilter::new("coding_agent_search::viewer_extensions::facts=warn");
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_ansi(false)
        .with_env_filter(filter)
        .with_writer(move || writer_clone.clone())
        .finish();

    let receipts = tracing::subscriber::with_default(subscriber, || {
        facts::list_incomplete_ingest_receipts(&conn).expect("list incomplete receipts")
    });
    assert!(receipts.is_empty(), "malformed receipt must be ignored");

    let output = buffer.contents();
    let events: Vec<Value> = output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("valid JSON trace event"))
        .collect();
    assert_eq!(
        events.len(),
        1,
        "expected exactly one WARN event, got: {output}"
    );
    let event = &events[0];
    assert_eq!(event["level"], "WARN");
    assert_eq!(
        event["target"],
        "coding_agent_search::viewer_extensions::facts"
    );
    assert_eq!(
        event["fields"]["message"],
        "ignoring undecodable ingest receipt in viewer_meta"
    );
    let error = event["fields"]["error"]
        .as_str()
        .expect("error field must be a string");
    assert!(!error.is_empty(), "error field must be non-empty");
}
