//! Wave E Unicode lexical-search end-to-end coverage.
//!
//! These tests intentionally exercise the shipped CLI rather than only the
//! analyzer: indexing, schema admission, scoped-write preservation, canonical
//! rebuild, exact-over-prefix ranking, Unicode case folding, quoted phrases,
//! explicit wildcards, and CJK/Cyrillic/ASCII mixed text all have to agree.

use assert_cmd::Command;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use tempfile::TempDir;

mod util;

const LEGACY_V9_SCHEMA_MARKER: &str = r#"{"schema_hash":"quill-fslx-schema-v9-hyphen-cjk-bigrams-bounded-content-prefix-preview-stored-content-external"}"#;
const EXACT_LOWER_FILE: &str = "rollout-wave-e-exact-lower.jsonl";
const EXACT_UPPER_FILE: &str = "rollout-wave-e-exact-upper.jsonl";
const PREFIX_FILE: &str = "rollout-wave-e-prefix.jsonl";
const MIXED_FILE: &str = "rollout-wave-e-mixed.jsonl";
const EXACT_LOWER_USER: &str = "сервер в центре стойки";
const EXACT_LOWER_ASSISTANT: &str = "ASCII fallback 検索 сервер";
const EXACT_UPPER_USER: &str = "СЕРВЕР требует свёртка";
const EXACT_UPPER_ASSISTANT: &str = "надёжный узел подтверждён";
const PREFIX_USER: &str = "серверный сервисный инженер приехал";
const MIXED_USER: &str = "mixed ASCII сервер データベース検索";

fn base_cmd(home: &Path, codex_home: &Path) -> Command {
    let mut cmd = Command::new(util::cass_bin());
    cmd.current_dir(home)
        .env("HOME", home)
        .env("XDG_DATA_HOME", home.join(".local/share"))
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("CODEX_HOME", codex_home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CASS_AUTO_REFRESH", "0")
        // The migration leg must prove canonical SQLite replay, not recovery
        // from a byte copy of the deleted source transcript.
        .env("CASS_RAW_MIRROR", "0");
    cmd
}

fn write_codex_session(
    codex_home: &Path,
    filename: &str,
    session_id: &str,
    user_text: &str,
    assistant_text: &str,
) -> PathBuf {
    let sessions = codex_home.join("sessions/2026/04/23");
    fs::create_dir_all(&sessions).expect("create Codex sessions directory");
    let path = sessions.join(filename);
    let records = [
        json!({
            "timestamp": "2026-04-23T10:00:00.000Z",
            "type": "session_meta",
            "payload": {
                "id": session_id,
                "cwd": "/wave-e/unicode-workspace",
                "cli_version": "0.42.0"
            }
        }),
        json!({
            "timestamp": "2026-04-23T10:00:01.000Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": user_text}]
            }
        }),
        json!({
            "timestamp": "2026-04-23T10:00:02.000Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{"type": "text", "text": assistant_text}]
            }
        }),
    ];
    let mut body = String::new();
    for record in records {
        body.push_str(&serde_json::to_string(&record).expect("serialize session line"));
        body.push('\n');
    }
    fs::write(&path, body).expect("write Codex session fixture");
    path
}

fn append_codex_user_message(path: &Path, text: &str, timestamp: &str) {
    use std::io::Write;

    let record = json!({
        "timestamp": timestamp,
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": text}]
        }
    });
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open Codex session for append");
    writeln!(
        file,
        "{}",
        serde_json::to_string(&record).expect("serialize appended Codex message")
    )
    .expect("append Codex message");
    drop(file);
    fs::File::options()
        .write(true)
        .open(path)
        .expect("open appended source for mtime pinning")
        .set_times(
            fs::FileTimes::new()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(100)),
        )
        .expect("pin appended source mtime outside the active-write window");
}

fn assert_watch_receipt_covers_source(data_dir: &Path, source_path: &Path) {
    use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
    use coding_agent_search::franken_sync::params;
    use coding_agent_search::storage::sqlite::FrankenStorage;

    let db_path = data_dir.join("agent_search.db");
    let storage = FrankenStorage::open_readonly(&db_path).expect("open archive for receipt proof");
    let rows: Vec<String> = storage
        .raw()
        .query_map_collect(
            "SELECT value FROM meta \
             WHERE key >= 'source_ingest_v1:' AND key < 'source_ingest_v1;'",
            params![],
            |row| row.get_typed::<String>(0),
        )
        .expect("query source ingest receipts");
    storage
        .close_without_checkpoint()
        .expect("close receipt-proof archive");

    let source_names = [
        source_path.to_string_lossy().into_owned(),
        fs::canonicalize(source_path)
            .unwrap_or_else(|_| source_path.to_path_buf())
            .to_string_lossy()
            .into_owned(),
    ];
    let matching_receipts: Vec<serde_json::Value> = rows
        .iter()
        .filter_map(|row| serde_json::from_str::<serde_json::Value>(row).ok())
        .filter(|value| {
            value
                .pointer("/primary/path")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|path| source_names.iter().any(|source| source == path))
        })
        .collect();
    let receipt = matching_receipts
        .iter()
        .find(|value| value["watch_published"].as_bool() == Some(true))
        .unwrap_or_else(|| {
            panic!(
                "watch-once did not publish a per-source receipt for {}: matching={matching_receipts:?} all={rows:?}",
                source_path.display()
            )
        });
    assert_eq!(
        receipt["watch_published"].as_bool(),
        Some(true),
        "the source receipt must certify committed lexical publication: {receipt}"
    );
    assert_eq!(
        receipt["primary"]["size"].as_u64(),
        Some(
            fs::metadata(source_path)
                .expect("stat appended source")
                .len()
        ),
        "the receipt must bind the appended source's current physical size: {receipt}"
    );
}

fn seed_unicode_corpus(codex_home: &Path) -> Vec<PathBuf> {
    vec![
        write_codex_session(
            codex_home,
            EXACT_LOWER_FILE,
            "wave-e-exact-lower",
            EXACT_LOWER_USER,
            EXACT_LOWER_ASSISTANT,
        ),
        write_codex_session(
            codex_home,
            EXACT_UPPER_FILE,
            "wave-e-exact-upper",
            EXACT_UPPER_USER,
            EXACT_UPPER_ASSISTANT,
        ),
        write_codex_session(
            codex_home,
            PREFIX_FILE,
            "wave-e-prefix",
            PREFIX_USER,
            "техника работает без точного слова",
        ),
        write_codex_session(
            codex_home,
            MIXED_FILE,
            "wave-e-mixed",
            MIXED_USER,
            "CJK 检索 and русские слова",
        ),
    ]
}

fn run_index_full(home: &Path, codex_home: &Path, data_dir: &Path) -> Output {
    base_cmd(home, codex_home)
        .args([
            "index",
            "--full",
            "--json",
            "--no-progress-events",
            "--data-dir",
        ])
        .arg(data_dir)
        .output()
        .expect("run cass index --full")
}

fn assert_index_full_success(home: &Path, codex_home: &Path, data_dir: &Path) {
    let output = run_index_full(home, codex_home, data_dir);
    assert!(
        output.status.success(),
        "cass index --full failed\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn search_json(home: &Path, codex_home: &Path, data_dir: &Path, query: &str) -> serde_json::Value {
    let output = base_cmd(home, codex_home)
        .args([
            "search",
            query,
            "--json",
            "--mode",
            "lexical",
            "--limit",
            "50",
            "--color=never",
            "--data-dir",
        ])
        .arg(data_dir)
        .output()
        .expect("run cass search");
    assert!(
        output.status.success(),
        "search {query:?} failed\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "search {query:?} did not emit JSON: {error}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn hits<'a>(payload: &'a serde_json::Value, query: &str) -> &'a [serde_json::Value] {
    payload["hits"]
        .as_array()
        .unwrap_or_else(|| panic!("search {query:?} response has no hits array: {payload}"))
}

fn positions_for_file(hits: &[serde_json::Value], filename: &str) -> Vec<usize> {
    hits.iter()
        .enumerate()
        .filter_map(|(position, hit)| {
            hit["source_path"]
                .as_str()
                .is_some_and(|path| path.ends_with(filename))
                .then_some(position)
        })
        .collect()
}

fn assert_exact_over_prefix_order(payload: &serde_json::Value, query: &str) {
    let hit_rows = hits(payload, query);
    let mut exact_positions = Vec::new();
    for filename in [EXACT_LOWER_FILE, EXACT_UPPER_FILE, MIXED_FILE] {
        exact_positions.extend(positions_for_file(hit_rows, filename));
    }
    let prefix_positions = positions_for_file(hit_rows, PREFIX_FILE);
    assert!(
        !exact_positions.is_empty(),
        "{query:?} must produce exact Cyrillic hits: {payload}"
    );
    assert!(
        !prefix_positions.is_empty(),
        "{query:?} must also expand bare terms to the prefix variant: {payload}"
    );
    let prefix_position = prefix_positions[0];
    assert!(
        exact_positions
            .iter()
            .all(|position| *position < prefix_position),
        "every exact hit must outrank the prefix-only hit for {query:?}: {payload}"
    );
}

fn assert_exact_lower_identity(payload: &serde_json::Value, query: &str) {
    let hit_rows = hits(payload, query);
    let lower_positions: Vec<usize> = hit_rows
        .iter()
        .enumerate()
        .filter_map(|(position, hit)| {
            let exact_content = hit["content"].as_str();
            (hit["source_path"]
                .as_str()
                .is_some_and(|path| path.ends_with(EXACT_LOWER_FILE))
                && (exact_content == Some(EXACT_LOWER_USER)
                    || exact_content == Some(EXACT_LOWER_ASSISTANT)))
            .then_some(position)
        })
        .collect();
    assert_eq!(
        lower_positions.len(),
        2,
        "{query:?} must return both exact lower-case messages: {payload}"
    );
    let mut ordinals = BTreeSet::new();
    let mut conversation_ids = BTreeSet::new();
    let mut saw_user_content = false;
    let mut saw_assistant_content = false;
    for position in lower_positions {
        let hit = &hit_rows[position];
        ordinals.insert(hit["line_number"].as_u64().unwrap_or_else(|| {
            panic!("exact hit lacks canonical message ordinal in {query:?}: {hit}")
        }));
        conversation_ids.insert(hit["conversation_id"].as_i64().unwrap_or_else(|| {
            panic!("exact hit lacks canonical conversation id in {query:?}: {hit}")
        }));
        saw_user_content |= hit["content"].as_str() == Some(EXACT_LOWER_USER);
        saw_assistant_content |= hit["content"].as_str() == Some(EXACT_LOWER_ASSISTANT);
    }
    assert_eq!(
        ordinals,
        BTreeSet::from([1, 2]),
        "exact lower-case hits must retain canonical message ordinals: {payload}"
    );
    assert_eq!(
        conversation_ids.len(),
        1,
        "both exact lower-case hits must share one canonical conversation id: {payload}"
    );
    assert!(
        saw_user_content && saw_assistant_content,
        "exact lower-case hits must hydrate exact user and assistant content: {payload}"
    );
}

fn assert_unicode_search_contract(home: &Path, codex_home: &Path, data_dir: &Path) {
    let lower = search_json(home, codex_home, data_dir, "сервер");
    assert_exact_lower_identity(&lower, "сервер");
    assert_exact_over_prefix_order(&lower, "сервер");
    let mixed_positions = positions_for_file(hits(&lower, "сервер"), MIXED_FILE);
    assert_eq!(
        mixed_positions.len(),
        2,
        "bare lower-case query must hit the mixed-script conversation through content and shared title: {lower}"
    );
    assert!(
        mixed_positions.iter().any(|position| {
            let hit = &hits(&lower, "сервер")[*position];
            hit["line_number"].as_u64() == Some(1) && hit["content"].as_str() == Some(MIXED_USER)
        }),
        "bare lower-case query must hydrate the exact mixed-script user message: {lower}"
    );

    let upper = search_json(home, codex_home, data_dir, "СЕРВЕР");
    assert_exact_lower_identity(&upper, "СЕРВЕР");
    assert_exact_over_prefix_order(&upper, "СЕРВЕР");
    let upper_positions = positions_for_file(hits(&upper, "СЕРВЕР"), EXACT_UPPER_FILE);
    assert_eq!(
        upper_positions.len(),
        2,
        "upper-case query must case-fold onto the upper-case conversation title and exact message: {upper}"
    );
    let upper_hit = &hits(&upper, "СЕРВЕР")[upper_positions[0]];
    assert_eq!(upper_hit["content"].as_str(), Some(EXACT_UPPER_USER));
    assert_eq!(upper_hit["line_number"].as_u64(), Some(1));

    let quoted_exact = search_json(home, codex_home, data_dir, "\"сервер\"");
    assert_exact_lower_identity(&quoted_exact, "\"сервер\"");
    assert!(
        positions_for_file(hits(&quoted_exact, "\"сервер\""), PREFIX_FILE).is_empty(),
        "a quoted exact term must never expand to the prefix-only variant: {quoted_exact}"
    );

    let wildcard = search_json(home, codex_home, data_dir, "серв*");
    for filename in [EXACT_LOWER_FILE, EXACT_UPPER_FILE, PREFIX_FILE, MIXED_FILE] {
        assert!(
            !positions_for_file(hits(&wildcard, "серв*"), filename).is_empty(),
            "explicit Cyrillic wildcard серв* must include {filename}: {wildcard}"
        );
    }

    let phrase = search_json(home, codex_home, data_dir, "\"сервисный инженер\"");
    let phrase_hits = hits(&phrase, "\"сервисный инженер\"");
    let phrase_positions = positions_for_file(phrase_hits, PREFIX_FILE);
    assert_eq!(
        phrase_positions.len(),
        2,
        "quoted Cyrillic phrase must hit the phrase-bearing conversation through its shared title: {phrase}"
    );
    let phrase_hit = phrase_positions
        .iter()
        .map(|position| &phrase_hits[*position])
        .find(|hit| hit["line_number"].as_u64() == Some(1))
        .expect("phrase hit includes the first message");
    assert_eq!(phrase_hit["content"].as_str(), Some(PREFIX_USER));
    assert!(
        positions_for_file(phrase_hits, EXACT_LOWER_FILE).is_empty()
            && positions_for_file(phrase_hits, EXACT_UPPER_FILE).is_empty()
            && positions_for_file(phrase_hits, MIXED_FILE).is_empty(),
        "quoted Cyrillic phrase must not bleed into non-phrase conversations: {phrase}"
    );

    for (query, expected_content, expected_ordinal, expected_positions) in [
        ("свёртка", EXACT_UPPER_USER, 1, 2),
        ("надёжный", EXACT_UPPER_ASSISTANT, 2, 1),
    ] {
        let payload = search_json(home, codex_home, data_dir, query);
        let hit_rows = hits(&payload, query);
        let positions = positions_for_file(hit_rows, EXACT_UPPER_FILE);
        assert_eq!(
            positions.len(),
            expected_positions,
            "{query:?} must find the word containing ё with exact title/content semantics: {payload}"
        );
        let hit = positions
            .iter()
            .map(|position| &hit_rows[*position])
            .find(|hit| hit["line_number"].as_u64() == Some(expected_ordinal))
            .expect("ё query hit includes the expected canonical message");
        assert_eq!(hit["content"].as_str(), Some(expected_content));
    }

    let mixed = search_json(home, codex_home, data_dir, "mixed сервер 検索");
    assert!(
        hits(&mixed, "mixed сервер 検索").iter().any(|hit| {
            hit["source_path"]
                .as_str()
                .is_some_and(|path| path.ends_with(MIXED_FILE))
                && hit["content"].as_str() == Some(MIXED_USER)
                && hit["line_number"].as_u64() == Some(1)
        }),
        "mixed ASCII/Cyrillic/CJK query must hydrate the exact mixed message: {mixed}"
    );
}

fn snapshot_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in walkdir::WalkDir::new(root).sort_by_file_name() {
        let entry = entry.expect("walk lexical index generation");
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(root)
            .expect("index child path")
            .to_string_lossy()
            .replace('\\', "/");
        files.insert(
            relative,
            fs::read(entry.path()).expect("read index artifact"),
        );
    }
    files
}

fn assert_generation_preserved(
    before: &BTreeMap<String, Vec<u8>>,
    index_path: &Path,
    operation: &str,
) {
    let after = snapshot_tree(index_path);
    assert_eq!(
        &after, before,
        "{operation} changed the stale lexical generation despite admission refusal"
    );
}

fn assert_scoped_write_refused(output: &Output, operation: &str) {
    assert!(
        !output.status.success(),
        "{operation} unexpectedly succeeded against a stale lexical generation\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("cass index --full --json"),
        "{operation} refusal must name the rebuild command; combined output: {combined}"
    );
}

#[test]
fn fresh_unicode_index_preserves_casefold_prefix_phrase_yo_mixed_text_and_ranking() {
    let tmp = TempDir::new().expect("temp home");
    let home = tmp.path();
    let data_dir = home.join("data");
    let codex_home = home.join(".codex");
    fs::create_dir_all(&data_dir).expect("create data dir");
    seed_unicode_corpus(&codex_home);

    assert_index_full_success(home, &codex_home, &data_dir);
    assert_unicode_search_contract(home, &codex_home, &data_dir);
}

#[test]
fn old_schema_generation_survives_scoped_writes_and_full_rebuild_recovers_from_sqlite_without_sources()
 {
    let tmp = TempDir::new().expect("temp home");
    let home = tmp.path();
    let data_dir = home.join("data");
    let codex_home = home.join(".codex");
    fs::create_dir_all(&data_dir).expect("create data dir");
    let sources = seed_unicode_corpus(&codex_home);

    assert_index_full_success(home, &codex_home, &data_dir);
    let baseline = search_json(home, &codex_home, &data_dir, "сервер");
    assert_exact_lower_identity(&baseline, "сервер");
    let reconcile_id = hits(&baseline, "сервер")
        .iter()
        .find_map(|hit| hit["conversation_id"].as_i64())
        .expect("baseline hit carries a canonical conversation id");

    let index_path = coding_agent_search::search::tantivy::expected_index_dir(&data_dir);
    assert!(
        index_path.is_dir(),
        "initial full index must create the expected generation {}",
        index_path.display()
    );
    fs::write(index_path.join("schema_hash.json"), LEGACY_V9_SCHEMA_MARKER)
        .expect("install legacy schema marker");
    let preserved_generation = snapshot_tree(&index_path);

    // A real changed source would overwrite canonical messages if startup
    // reached ingestion. Both watch-once entry variants must instead stop at
    // live-writer admission before capture, scan, archive writes or generation
    // mutation.
    write_codex_session(
        &codex_home,
        EXACT_LOWER_FILE,
        "wave-e-exact-lower",
        "сервер changed after the schema upgrade",
        EXACT_LOWER_ASSISTANT,
    );
    let changed_selected_bytes = fs::read(&sources[0]).expect("read changed selected source");
    for watch in [false, true] {
        let mut command = base_cmd(home, &codex_home);
        command.arg("index");
        if watch {
            command.arg("--watch");
        }
        let watch_once = command
            .arg("--watch-once")
            .arg(&sources[0])
            .args(["--json", "--data-dir"])
            .arg(&data_dir)
            .output()
            .expect("run scoped watch-once");
        assert_scoped_write_refused(&watch_once, "watch-once");
        assert_generation_preserved(&preserved_generation, &index_path, "watch-once");
        assert_eq!(
            fs::read(&sources[0]).expect("selected source remains readable"),
            changed_selected_bytes,
            "watch-once must never write the source transcript"
        );
    }

    let reconcile = base_cmd(home, &codex_home)
        .args(["index", "--reconcile-conversation"])
        .arg(reconcile_id.to_string())
        .args(["--json", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("run targeted reconcile");
    assert_scoped_write_refused(&reconcile, "targeted reconcile");
    assert_generation_preserved(&preserved_generation, &index_path, "targeted reconcile");

    use coding_agent_search::indexer::quarantine::{QuarantineKey, QuarantineState};
    let schema_version = u32::try_from(cass_storage::storage::sqlite::CURRENT_SCHEMA_VERSION)
        .expect("SQLite schema version fits u32");
    let key = QuarantineKey::new("wave-e-legacy-quarantined-conversation", schema_version);
    let storage_key = format!("wave-e-legacy-quarantined-conversation::v{schema_version}");
    let mut quarantine = QuarantineState::default();
    quarantine.record_attempt(&key, "index-ingest-out-of-memory", chrono::Utc::now());
    quarantine
        .entries
        .get_mut(&storage_key)
        .expect("inserted quarantine record")
        .cass_version_at_quarantine = None;
    quarantine
        .save(&data_dir)
        .expect("write retry-eligible quarantine state");
    let quarantine_bytes =
        fs::read(QuarantineState::path(&data_dir)).expect("read quarantine state");

    let retry = base_cmd(home, &codex_home)
        .args(["quarantine", "retry", "--apply", "--json", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("run quarantine retry");
    assert_scoped_write_refused(&retry, "quarantine retry");
    assert_generation_preserved(&preserved_generation, &index_path, "quarantine retry");
    assert_eq!(
        fs::read(QuarantineState::path(&data_dir)).expect("read retained quarantine state"),
        quarantine_bytes,
        "quarantine retry refusal must not consume retry eligibility"
    );

    // Remove the only discoverable provider transcripts after the scoped-write
    // proofs. Raw-mirror capture is disabled for every child process in this
    // test, so the later rebuild has no byte copy of those transcripts to
    // rediscover.
    for source in &sources {
        fs::remove_file(source).expect("delete original source transcript");
    }
    assert!(
        !codex_home.join("sessions/2026/04/23").exists()
            || fs::read_dir(codex_home.join("sessions/2026/04/23"))
                .expect("read session directory")
                .next()
                .is_none(),
        "test setup must remove every original Codex transcript"
    );

    assert_index_full_success(home, &codex_home, &data_dir);
    let rebuilt_schema = fs::read_to_string(index_path.join("schema_hash.json"))
        .expect("read rebuilt schema marker");
    assert_ne!(
        rebuilt_schema, LEGACY_V9_SCHEMA_MARKER,
        "full rebuild must replace the legacy lexical schema marker"
    );
    assert_unicode_search_contract(home, &codex_home, &data_dir);
}

#[test]
fn stale_schema_full_migration_then_watch_once_picks_up_new_cyrillic_source_tail() {
    let tmp = TempDir::new().expect("temp home");
    let home = tmp.path();
    let data_dir = home.join("data");
    let codex_home = home.join(".codex");
    fs::create_dir_all(&data_dir).expect("create data dir");
    let sources = seed_unicode_corpus(&codex_home);

    assert_index_full_success(home, &codex_home, &data_dir);
    let index_path = coding_agent_search::search::tantivy::expected_index_dir(&data_dir);
    assert!(
        index_path.ends_with("v11-quill"),
        "the current Unicode schema must live in the v11-quill generation: {}",
        index_path.display()
    );
    fs::write(index_path.join("schema_hash.json"), LEGACY_V9_SCHEMA_MARKER)
        .expect("install legacy schema marker");
    let preserved_generation = snapshot_tree(&index_path);

    append_codex_user_message(
        &sources[0],
        "черновой маркер до миграции",
        "2026-04-23T10:00:03.000Z",
    );
    let stale_write = base_cmd(home, &codex_home)
        .args(["index", "--watch-once"])
        .arg(&sources[0])
        .args(["--json", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("run watch-once against stale schema");
    assert_scoped_write_refused(&stale_write, "combined watch-once stale-schema probe");
    assert_generation_preserved(
        &preserved_generation,
        &index_path,
        "combined watch-once stale-schema probe",
    );

    assert_index_full_success(home, &codex_home, &data_dir);
    let rebuilt_schema: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(index_path.join("schema_hash.json"))
            .expect("read migrated schema marker"),
    )
    .expect("migrated schema marker is JSON");
    assert_eq!(
        rebuilt_schema["schema_hash"].as_str(),
        Some(coding_agent_search::search::tantivy::SCHEMA_HASH),
        "full migration must install the current v11-quill schema marker"
    );
    assert_unicode_search_contract(home, &codex_home, &data_dir);

    let draft = search_json(home, &codex_home, &data_dir, "черновой");
    assert!(
        hits(&draft, "pre-migration draft").iter().any(|hit| {
            hit["source_path"]
                .as_str()
                .is_some_and(|path| path.ends_with(EXACT_LOWER_FILE))
                && hit["content"].as_str() == Some("черновой маркер до миграции")
        }),
        "full migration must index the Cyrillic tail appended before the stale-schema refusal: {draft}"
    );

    let post_migration_text = "обновлённый кириллический маркер после миграции";
    append_codex_user_message(&sources[0], post_migration_text, "2026-04-23T10:00:04.000Z");
    let watch_once = base_cmd(home, &codex_home)
        .args(["index", "--watch-once"])
        .arg(&sources[0])
        .args(["--json", "--data-dir"])
        .arg(&data_dir)
        .output()
        .expect("run post-migration targeted watch-once");
    assert!(
        watch_once.status.success(),
        "post-migration watch-once failed\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&watch_once.stdout),
        String::from_utf8_lossy(&watch_once.stderr)
    );
    let watch_payload: serde_json::Value =
        serde_json::from_slice(&watch_once.stdout).expect("post-migration watch-once emits JSON");
    assert_eq!(
        watch_payload["success"].as_bool(),
        Some(true),
        "post-migration watch-once payload: {watch_payload}"
    );
    assert_watch_receipt_covers_source(&data_dir, &sources[0]);

    let phrase = search_json(
        home,
        &codex_home,
        &data_dir,
        "\"обновлённый кириллический маркер\"",
    );
    assert!(
        hits(&phrase, "post-migration Cyrillic phrase")
            .iter()
            .any(|hit| {
                hit["source_path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with(EXACT_LOWER_FILE))
                    && hit["content"].as_str() == Some(post_migration_text)
            }),
        "post-migration watch-once must index the exact appended Cyrillic message: {phrase}"
    );
}
