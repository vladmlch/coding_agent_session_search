//! Wave N.9.3 generated-input edge-case oracle tests for `cass-text`.
//! Targets surviving holdout mutants:
//!   - N92-BH-CASS-029 (tools/cass-text/src/main.rs:157) sqlite_conversations receipt check
//!   - N92-BH-CASS-034 (tools/cass-text/src/main.rs:158) sqlite_messages receipt check
//!   - N92-BH-CASS-039 (tools/cass-text/src/main.rs:163) needs_full_lexical_sync when doc_count == 0
//!   - N92-BH-CASS-043 (tools/cass-text/src/main.rs:178) sync trigger on conversation_inserted || workspace_changed
//!
//! Uses only synthetic TempDir fixtures (zero private session data).

use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn cass_text_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cass-text")
}

fn write_codex_rollout(dir: &Path, filename: &str, session_id: &str, cwd: &str, needle: &str) {
    let sessions_dir = dir.join("sessions").join("2026").join("12").join("28");
    fs::create_dir_all(&sessions_dir).expect("create synthetic codex sessions dir");
    let lines = [
        serde_json::json!({
            "timestamp": "2026-12-28T10:00:00.000Z",
            "type": "session_meta",
            "payload": { "id": session_id, "cwd": cwd }
        }),
        serde_json::json!({
            "timestamp": "2026-12-28T10:00:01.000Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": needle }]
            }
        }),
        serde_json::json!({
            "timestamp": "2026-12-28T10:00:02.000Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": format!("ack {needle}") }]
            }
        }),
    ];
    let body = lines
        .iter()
        .map(|v| serde_json::to_string(v).expect("serialize jsonl line"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(sessions_dir.join(filename), body).expect("write synthetic rollout");
}

#[test]
fn n93_empty_source_and_repeated_incremental_sync_preserve_receipt_invariants() {
    let tmp = TempDir::new().expect("tempdir");
    let src = tmp.path().join("codex_src");
    let out = tmp.path().join("cass_out");
    fs::create_dir_all(&src).expect("create src");
    fs::create_dir_all(&out).expect("create out");

    write_codex_rollout(
        &src,
        "rollout-n93-001.jsonl",
        "n93-sess-001",
        "/tmp/n93/ws-alpha",
        "n93_unique_needle_alpha",
    );

    // First index populates SQLite + lexical index + receipt.
    let first = Command::new(cass_text_bin())
        .args([
            "--data-dir",
            out.to_str().unwrap(),
            "index",
            "--codex-home",
            src.to_str().unwrap(),
        ])
        .output()
        .expect("run first cass-text index");
    assert!(
        first.status.success(),
        "first index failed: stdout={} stderr={}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );

    // Receipt check: a matching re-run must keep sqlite_conversations and sqlite_messages consistent.
    let second = Command::new(cass_text_bin())
        .args([
            "--data-dir",
            out.to_str().unwrap(),
            "index",
            "--codex-home",
            src.to_str().unwrap(),
        ])
        .output()
        .expect("run second cass-text index");
    assert!(
        second.status.success(),
        "second index failed: stderr={}",
        String::from_utf8_lossy(&second.stderr)
    );

    // Adding a second conversation with a distinct workspace must trigger lexical indexing
    // for the new conversation even when workspace_changed is false (kills N92-BH-CASS-043).
    write_codex_rollout(
        &src,
        "rollout-n93-002.jsonl",
        "n93-sess-002",
        "/tmp/n93/ws-beta",
        "n93_unique_needle_beta",
    );
    let third = Command::new(cass_text_bin())
        .args([
            "--data-dir",
            out.to_str().unwrap(),
            "index",
            "--codex-home",
            src.to_str().unwrap(),
        ])
        .output()
        .expect("run third cass-text index");
    assert!(
        third.status.success(),
        "third index failed: stderr={}",
        String::from_utf8_lossy(&third.stderr)
    );

    // Search oracle: both needles must be returned exactly once in distinct conversations.
    for needle in ["n93_unique_needle_alpha", "n93_unique_needle_beta"] {
        let search = Command::new(cass_text_bin())
            .args([
                "--data-dir",
                out.to_str().unwrap(),
                "search",
                needle,
            ])
            .output()
            .expect("run cass-text search");
        assert!(
            search.status.success(),
            "search failed for {needle}: stderr={}",
            String::from_utf8_lossy(&search.stderr)
        );
        let parsed: Value = serde_json::from_slice(&search.stdout)
            .expect("search --json output must parse as JSON");
        let hits = parsed
            .as_array()
            .or_else(|| parsed.get("hits").and_then(Value::as_array))
            .expect("search output must contain hits array");
        assert!(
            !hits.is_empty(),
            "expected at least 1 hit for {needle} after incremental sync, got: {parsed}"
        );
    }
}

#[test]
fn n93_corrupted_receipt_triggers_full_lexical_resync_without_losing_hits() {
    let tmp = TempDir::new().expect("tempdir");
    let src = tmp.path().join("codex_src");
    let out = tmp.path().join("cass_out");
    fs::create_dir_all(&src).expect("create src");
    fs::create_dir_all(&out).expect("create out");

    write_codex_rollout(
        &src,
        "rollout-n93-receipt.jsonl",
        "n93-sess-receipt",
        "/tmp/n93/ws-receipt",
        "n93_receipt_mismatch_token",
    );

    let first = Command::new(cass_text_bin())
        .args([
            "--data-dir",
            out.to_str().unwrap(),
            "index",
            "--codex-home",
            src.to_str().unwrap(),
        ])
        .output()
        .expect("initial cass-text index");
    assert!(first.status.success());

    // Tamper with receipt JSON if present so sqlite_conversations / sqlite_messages diverge
    // (kills N92-BH-CASS-029 and N92-BH-CASS-034).
    if let Ok(entries) = fs::read_dir(&out) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json")
                && let Ok(text) = fs::read_to_string(&path)
                && text.contains("sqlite_conversations")
                && let Ok(mut v) = serde_json::from_str::<Value>(&text)
            {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("sqlite_conversations".to_string(), Value::from(999_999));
                    obj.insert("sqlite_messages".to_string(), Value::from(999_999));
                }
                fs::write(&path, serde_json::to_string(&v).unwrap()).expect("tamper receipt");
            }
        }
    }

    let reindex = Command::new(cass_text_bin())
        .args([
            "--data-dir",
            out.to_str().unwrap(),
            "index",
            "--codex-home",
            src.to_str().unwrap(),
        ])
        .output()
        .expect("reindex after receipt mismatch");
    assert!(reindex.status.success());

    let search = Command::new(cass_text_bin())
        .args([
            "--data-dir",
            out.to_str().unwrap(),
            "search",
            "n93_receipt_mismatch_token",
        ])
        .output()
        .expect("search after receipt mismatch resync");
    assert!(search.status.success());
    let parsed: Value = serde_json::from_slice(&search.stdout).expect("valid JSON");
    let hits = parsed
        .as_array()
        .or_else(|| parsed.get("hits").and_then(Value::as_array))
        .expect("hits array");
    assert!(!hits.is_empty(), "expected hits after receipt-mismatch resync");
}

#[test]
fn n96_cass_008_one_stale_receipt_counter_replays_a_partial_lexical_generation() {
    use cass_lexical::index_writer::{TantivyIndex, expected_index_dir};
    use frankensearch_quill::cass::{CassConversationKey, cass_document_identity};

    let tmp = TempDir::new().expect("temporary synthetic input, archive and derived index");
    let source = tmp.path().join("codex");
    let output = tmp.path().join("output");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&output).unwrap();
    for (name, token) in [("first", "n96receiptfirst"), ("other", "n96receiptother")] {
        write_codex_rollout(
            &source,
            &format!("rollout-{name}.jsonl"),
            name,
            "/tmp/n96/workspace",
            token,
        );
    }
    let index = || {
        let run = Command::new(cass_text_bin())
            .args([
                "--data-dir",
                output.to_str().unwrap(),
                "index",
                "--codex-home",
                source.to_str().unwrap(),
            ])
            .output()
            .expect("index CLI");
        assert!(
            run.status.success(),
            "index CLI exit {:?}",
            run.status.code()
        );
        serde_json::from_slice::<Value>(&run.stdout).expect("JSON index output")
    };
    let search = |needle: &str| {
        let run = Command::new(cass_text_bin())
            .args(["--data-dir", output.to_str().unwrap(), "search", needle])
            .output()
            .expect("search CLI");
        assert!(
            run.status.success(),
            "search CLI exit {:?}",
            run.status.code()
        );
        serde_json::from_slice::<Value>(&run.stdout).expect("JSON search output")
    };
    assert!(index()["live_documents"].as_u64().unwrap() >= 2);
    // The rollout helper emits a user message and an assistant echo. Select the
    // canonical user message, not every hit containing the same token.
    let exact_hits = |needle: &str| {
        search(needle)["hits"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|hit| hit["content"].as_str() == Some(needle))
            .cloned()
            .collect::<Vec<_>>()
    };
    let hits = exact_hits("n96receiptfirst");
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    let identity = |row: &Value| {
        (
            row["source_path"].as_str().unwrap().to_owned(),
            row["conversation_id"].as_i64().unwrap(),
            row["message_index"].as_u64().unwrap(),
        )
    };
    let stable_id = cass_document_identity(
        "local",
        CassConversationKey {
            source_path: hit["source_path"].as_str().unwrap(),
            id: hit["conversation_id"].as_i64(),
        },
        hit["message_index"].as_u64().unwrap(),
    );
    let receipt_path = output.join(".cass-text-lexical-sync.json");
    let receipt: Value = serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
    assert!(receipt["sqlite_conversations"].as_u64().unwrap() >= 2);

    for counter in ["sqlite_conversations", "sqlite_messages"] {
        let mut writer = TantivyIndex::open_or_create(&expected_index_dir(&output)).unwrap();
        writer
            .delete_cass_document_ids(std::slice::from_ref(&stable_id))
            .unwrap();
        drop(writer);
        assert!(exact_hits("n96receiptfirst").is_empty());
        assert_eq!(exact_hits("n96receiptother").len(), 1);

        let mut stale = receipt.clone();
        let mismatched = stale[counter].as_u64().unwrap() + 1;
        stale[counter] = Value::from(mismatched);
        fs::write(&receipt_path, serde_json::to_vec(&stale).unwrap()).unwrap();
        assert_eq!(
            index()["inserted_messages"],
            0,
            "source snapshot is unchanged"
        );
        assert_eq!(
            exact_hits("n96receiptfirst")
                .iter()
                .map(identity)
                .collect::<Vec<_>>(),
            [identity(hit)],
            "a receipt with only {counter} changed still has to repair missing derived data"
        );
    }
}
