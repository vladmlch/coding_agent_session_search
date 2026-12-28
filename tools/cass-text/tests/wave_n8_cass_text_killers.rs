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

fn run_index(data: &Path, source: &Path) -> Result<Output> {
    invoke(data, &["index", "--codex-home", source.to_str().unwrap()])
}

fn write_rollout(path: &Path, session_id: &str, messages: &[(&str, &str)]) -> Result<()> {
    let mut lines = Vec::new();
    lines.push(
        json!({
            "type": "session_meta",
            "timestamp": "2026-12-24T10:00:00Z",
            "payload": {"id": session_id, "cwd": "/work/test"}
        })
        .to_string(),
    );
    for (idx, (role, text)) in messages.iter().enumerate() {
        lines.push(
            json!({
                "type": "response_item",
                "timestamp": format!("2026-12-24T10:00:{:02}Z", idx + 1),
                "payload": {
                    "type": "message",
                    "role": role,
                    "content": [{"type": "input_text", "text": text}]
                }
            })
            .to_string(),
        );
    }
    fs::write(path, lines.join("\n") + "\n")?;
    Ok(())
}

#[test]
fn rejects_different_source_directory_and_tracks_multi_conversation_incremental_updates() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    let source_a = scratch.path().join("codex-a");
    let source_b = scratch.path().join("codex-b");
    let data = scratch.path().join("text-index");
    let sessions_a = source_a.join("sessions");
    let sessions_b = source_b.join("sessions");
    fs::create_dir_all(&sessions_a)?;
    fs::create_dir_all(&sessions_b)?;

    let r1 = sessions_a.join("rollout-2026-12-24-one.jsonl");
    let r2 = sessions_a.join("rollout-2026-12-24-two.jsonl");
    write_rollout(
        &r1,
        "11111111-1111-4111-8111-111111111111",
        &[("user", "alpha_token_one")],
    )?;
    write_rollout(
        &r2,
        "22222222-2222-4222-8222-222222222222",
        &[("user", "beta_token_two")],
    )?;

    // First index: 2 conversations, 2 messages
    let out1 = run_index(&data, &source_a)?;
    assert!(out1.status.success(), "stderr: {}", String::from_utf8_lossy(&out1.stderr));
    let v1: Value = serde_json::from_slice(&out1.stdout)?;
    assert_eq!(v1["scanned_conversations"], 2);
    assert_eq!(v1["inserted_messages"], 2);
    assert_eq!(v1["live_documents"], 2);

    // Different --codex-home source must be rejected
    let wrong_src = run_index(&data, &source_b)?;
    assert!(!wrong_src.status.success());
    assert!(
        String::from_utf8_lossy(&wrong_src.stderr).contains("different Codex input directory"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&wrong_src.stderr)
    );

    // Append a new message to r1 and re-index: incremental update must index the new token
    write_rollout(
        &r1,
        "11111111-1111-4111-8111-111111111111",
        &[("user", "alpha_token_one"), ("assistant", "gamma_appended_token")],
    )?;
    let out2 = run_index(&data, &source_a)?;
    assert!(out2.status.success(), "stderr: {}", String::from_utf8_lossy(&out2.stderr));
    let v2: Value = serde_json::from_slice(&out2.stdout)?;
    assert_eq!(v2["scanned_conversations"], 2);
    assert_eq!(v2["inserted_messages"], 1);
    assert_eq!(v2["live_documents"], 3);

    let s = invoke(&data, &["search", "gamma_appended_token"])?;
    assert!(s.status.success());
    let sv: Value = serde_json::from_slice(&s.stdout)?;
    assert_eq!(sv["hits"].as_array().unwrap().len(), 1);

    // Tamper with sync receipt so receipt_matches is false; re-index must rebuild/verify receipt cleanly
    let receipt = data.join(".cass-text-lexical-sync.json");
    fs::write(&receipt, r#"{"sqlite_conversations":999,"sqlite_messages":999,"lexical_docs":0}"#)?;
    let out3 = run_index(&data, &source_a)?;
    assert!(out3.status.success());
    let rec_after: Value = serde_json::from_str(&fs::read_to_string(&receipt)?)?;
    assert_eq!(rec_after["sqlite_conversations"], 2);
    assert_eq!(rec_after["sqlite_messages"], 3);
    assert_eq!(rec_after["lexical_docs"], 3);

    Ok(())
}
