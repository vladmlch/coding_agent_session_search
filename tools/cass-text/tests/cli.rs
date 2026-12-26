use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use anyhow::Result;
use serde_json::{Value, json};

fn invoke(data: &Path, arguments: &[&str]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_cass-text"))
        .arg("--data-dir")
        .arg(data)
        .args(arguments)
        .output()?)
}

fn index(data: &Path, source: &Path) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_cass-text"))
        .arg("--data-dir")
        .arg(data)
        .arg("index")
        .arg("--codex-home")
        .arg(source)
        .output()?)
}

#[test]
fn rejects_a_foreign_archive_and_an_overlapping_source() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let source = scratch.path().join("codex");
    let foreign = scratch.path().join("full");
    fs::create_dir_all(&source)?;
    fs::create_dir_all(&foreign)?;
    let original = foreign.join("agent_search.db");
    fs::write(&original, b"existing archive marker")?;
    let refused = index(&foreign, &source)?;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("existing CASS archive"));
    assert_eq!(fs::read(&original)?, b"existing archive marker");
    let overlap = source.join("data");
    let refused = index(&overlap, &source)?;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("must not overlap"));
    assert!(!overlap.exists());
    Ok(())
}

#[test]
fn imports_searches_and_reimports_one_codex_rollout() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let source = scratch.path().join("codex");
    let data = scratch.path().join("text-index");
    let sessions = source.join("sessions");
    fs::create_dir_all(&sessions)?;
    let path = sessions.join("rollout-2026-12-24-test.jsonl");
    let rows = [
        json!({
            "type": "session_meta", "timestamp": "2026-12-24T10:00:00Z",
            "payload": {"id": "22be0298-7a2a-4a72-a541-9d6e1b7c7adb", "cwd": "/work/test"}
        }),
        json!({
            "type": "response_item", "timestamp": "2026-12-24T10:00:01Z",
            "payload": {"type": "message", "role": "user",
                        "content": [{"type": "input_text", "text": "проверка индексации"}]}
        }),
    ];
    for entry in rows {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)?;
        writeln!(file, "{entry}")?;
    }

    for inserted in [1, 0] {
        let output = index(&data, &source)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let summary: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(summary["inserted_messages"], inserted);
        assert_eq!(summary["live_documents"], 1);
    }
    let output = invoke(&data, &["search", "индексации"])?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let results: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(results["hits"][0]["content"], "проверка индексации");
    assert_eq!(results["hits"][0]["message_index"], 0);
    Ok(())
}
