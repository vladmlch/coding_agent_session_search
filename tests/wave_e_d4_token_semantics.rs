use cass_storage::model::types::{Agent, AgentKind};
use cass_storage::storage::sqlite::FrankenStorage;
use coding_agent_search::connectors::opencode::OpenCodeConnector;
use coding_agent_search::connectors::{Connector, ScanContext, ScanRoot, codex::CodexConnector};
use coding_agent_search::franken_sync::compat::{ConnectionExt, RowExt};
use coding_agent_search::franken_sync::{Connection, params};
use coding_agent_search::source_onboarding::conv_map::map_to_internal;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const TS_MS: i64 = 1_766_000_000_000;
const EXPECTED_CASE_A_COST: f64 = 0.014_721_6;
const SHARED_PROMPT: &str = "Synthetic anonymized prompt 0";
const SHARED_ANSWER: &str = "Synthetic anonymized reply 0.0";

fn scan_ctx(root: &Path) -> ScanContext {
    ScanContext::with_roots(
        root.to_path_buf(),
        vec![ScanRoot::local(root.to_path_buf())],
        None,
    )
    .without_local_default_stores()
}

fn ensure_agent(storage: &FrankenStorage, slug: &str) -> i64 {
    storage
        .ensure_agent(&Agent {
            id: None,
            slug: slug.into(),
            name: slug.into(),
            version: None,
            kind: AgentKind::Cli,
        })
        .expect("ensure agent")
}

fn insert_normalized(
    storage: &FrankenStorage,
    convs: &[coding_agent_search::connectors::NormalizedConversation],
) {
    for conv in convs {
        let agent_id = ensure_agent(storage, &conv.agent_slug);
        let internal = map_to_internal(conv);
        storage
            .insert_conversations_batched_with_analytics(&[(agent_id, None, &internal)], false)
            .expect("insert normalized conversation");
    }
}

fn opencode_data_user(created: i64, text: &str) -> String {
    json!({
        "text": text,
        "time": {"created": created}
    })
    .to_string()
}

#[derive(Clone, Copy)]
struct OpenCodeTokenSpec {
    input: i64,
    output: i64,
    reasoning: i64,
    cache_read: i64,
    cache_write: i64,
}

fn opencode_data_assistant(
    model: &str,
    provider: &str,
    tokens: OpenCodeTokenSpec,
    created: i64,
    text: &str,
) -> String {
    json!({
        "modelID": model,
        "providerID": provider,
        "tokens": {
            "input": tokens.input,
            "output": tokens.output,
            "reasoning": tokens.reasoning,
            "cache": {"read": tokens.cache_read, "write": tokens.cache_write}
        },
        "content": [{"type": "text", "text": text}],
        "time": {"created": created}
    })
    .to_string()
}

#[allow(clippy::too_many_arguments)]
fn insert_opencode_message(
    conn: &Connection,
    session: &str,
    message_id: &str,
    message_type: &str,
    seq: i64,
    created: i64,
    data: String,
) {
    conn.execute_compat(
        "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            message_id,
            session,
            message_type,
            seq,
            created,
            created,
            data
        ],
    )
    .expect("insert opencode session_message");
}

fn create_d4_opencode_db(dir: &Path) -> PathBuf {
    let db_path = dir.join("opencode.db");
    let conn = Connection::open(db_path.to_string_lossy().as_ref()).expect("open opencode db");
    conn.execute_batch(
        "CREATE TABLE session_v2 (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            directory TEXT NOT NULL,
            title TEXT,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL
        );
        CREATE TABLE session_message (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            type TEXT NOT NULL,
            seq INTEGER NOT NULL,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            data TEXT NOT NULL
        );",
    )
    .expect("create opencode v2 fixture schema");

    for (session, title, base_ts) in [
        ("ses_d4_opencode_v2_a", "D4 oracle case A", TS_MS),
        (
            "ses_d4_opencode_v2_b",
            "D4 oracle case B",
            TS_MS + 86_400_000,
        ),
        (
            "ses_d4_opencode_v2_c",
            "D4 oracle case C",
            TS_MS + 172_800_000,
        ),
    ] {
        conn.execute_compat(
            "INSERT INTO session_v2 (id, project_id, directory, title, time_created, time_updated)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                session,
                "proj_d4",
                "/work/d4",
                title,
                base_ts,
                base_ts + 1_000
            ],
        )
        .expect("insert opencode session");
    }

    insert_opencode_message(
        &conn,
        "ses_d4_opencode_v2_a",
        "ses_d4_opencode_v2_a_msg_user_1",
        "user",
        0,
        TS_MS + 100,
        opencode_data_user(TS_MS + 100, SHARED_PROMPT),
    );
    insert_opencode_message(
        &conn,
        "ses_d4_opencode_v2_a",
        "ses_d4_opencode_v2_a_msg_asst_2",
        "assistant",
        1,
        TS_MS + 400,
        opencode_data_assistant(
            "claude-sonnet-4-5",
            "anthropic",
            OpenCodeTokenSpec {
                input: 2_984,
                output: 97,
                reasoning: 111,
                cache_read: 8_832,
                cache_write: 0,
            },
            TS_MS + 400,
            SHARED_ANSWER,
        ),
    );

    insert_opencode_message(
        &conn,
        "ses_d4_opencode_v2_b",
        "ses_d4_opencode_v2_b_msg_user_1",
        "user",
        0,
        TS_MS + 86_400_100,
        opencode_data_user(TS_MS + 86_400_100, "Synthetic anonymized prompt 1"),
    );
    insert_opencode_message(
        &conn,
        "ses_d4_opencode_v2_b",
        "ses_d4_opencode_v2_b_msg_asst_2",
        "assistant",
        1,
        TS_MS + 86_400_400,
        opencode_data_assistant(
            "gpt-5",
            "openai",
            OpenCodeTokenSpec {
                input: 8_618,
                output: 45,
                reasoning: 0,
                cache_read: 1_536,
                cache_write: 0,
            },
            TS_MS + 86_400_400,
            "Synthetic anonymized reply 1.0",
        ),
    );

    insert_opencode_message(
        &conn,
        "ses_d4_opencode_v2_c",
        "ses_d4_opencode_v2_c_msg_user_1",
        "user",
        0,
        TS_MS + 172_800_100,
        opencode_data_user(TS_MS + 172_800_100, "Synthetic anonymized prompt 2"),
    );
    insert_opencode_message(
        &conn,
        "ses_d4_opencode_v2_c",
        "ses_d4_opencode_v2_c_msg_asst_2",
        "assistant",
        1,
        TS_MS + 172_800_400,
        opencode_data_assistant(
            "claude-opus-4-5",
            "anthropic",
            OpenCodeTokenSpec {
                input: 9_857,
                output: 27,
                reasoning: 170,
                cache_read: 128,
                cache_write: 0,
            },
            TS_MS + 172_800_400,
            "Synthetic anonymized reply 2.0",
        ),
    );
    insert_opencode_message(
        &conn,
        "ses_d4_opencode_v2_c",
        "ses_d4_opencode_v2_c_msg_asst_3",
        "assistant",
        2,
        TS_MS + 172_800_600,
        opencode_data_assistant(
            "claude-opus-4-5",
            "anthropic",
            OpenCodeTokenSpec {
                input: 193_307,
                output: 29_696,
                reasoning: 7_641,
                cache_read: 1_536,
                cache_write: 182_797,
            },
            TS_MS + 172_800_600,
            "Synthetic anonymized reply 2.1",
        ),
    );
    drop(conn);
    db_path
}

fn create_codex_contrast_rollout(dir: &Path) -> PathBuf {
    let sessions = dir.join("sessions/2025/12/17");
    fs::create_dir_all(&sessions).expect("create codex sessions");
    let path = sessions.join("rollout-d4-contrast.jsonl");
    let rows = [
        json!({"timestamp":"2025-12-17T19:33:20.000Z","type":"session_meta","payload":{"id":"codex-d4-contrast","cwd":"/work/d4"}}),
        json!({"timestamp":"2025-12-17T19:33:20.100Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":SHARED_PROMPT}]}}),
        json!({"timestamp":"2025-12-17T19:33:20.400Z","type":"response_item","model":"claude-sonnet-4-5","payload":{"type":"message","role":"assistant","content":[{"type":"text","text":SHARED_ANSWER}]}}),
        json!({"timestamp":"2025-12-17T19:33:20.500Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":11_816,"cached_input_tokens":8_832,"output_tokens":208,"reasoning_output_tokens":111,"total_tokens":12_024}}}}),
    ];
    let body = rows
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()
        .expect("serialize codex fixture")
        .join("\n");
    fs::write(&path, format!("{body}\n")).expect("write codex fixture");
    path
}

fn token_semantics_version(storage: &FrankenStorage) -> Option<String> {
    storage
        .raw()
        .query_row_map(
            "SELECT value FROM meta WHERE key = 'token_semantics_version'",
            params![],
            |row| row.get_typed(0),
        )
        .ok()
}

type CanonicalApiRow = (
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

fn canonical_api_rows(storage: &FrankenStorage) -> Vec<CanonicalApiRow> {
    let mut rows = storage
        .raw()
        .query_map_collect(
            "SELECT a.slug, tu.model_name, tu.input_tokens, tu.cache_read_tokens,
                    tu.cache_creation_tokens, tu.output_tokens, tu.thinking_tokens, tu.total_tokens
             FROM token_usage tu JOIN agents a ON a.id = tu.agent_id
             WHERE tu.data_source = 'api'
             ORDER BY a.slug, tu.message_id",
            params![],
            |row| {
                Ok((
                    row.get_typed(0)?,
                    row.get_typed(1)?,
                    row.get_typed(2)?,
                    row.get_typed(3)?,
                    row.get_typed(4)?,
                    row.get_typed(5)?,
                    row.get_typed(6)?,
                    row.get_typed(7)?,
                ))
            },
        )
        .expect("query canonical api rows");
    rows.sort();
    rows
}

fn api_cost(storage: &FrankenStorage, slug: &str) -> Option<f64> {
    storage
        .raw()
        .query_row_map(
            "SELECT tu.estimated_cost_usd
             FROM token_usage tu JOIN agents a ON a.id = tu.agent_id
             WHERE a.slug = ?1 AND tu.data_source = 'api' AND tu.model_name = 'claude-sonnet-4-5'",
            params![slug],
            |row| row.get_typed(0),
        )
        .expect("query api cost")
}

fn claude_rollup(storage: &FrankenStorage, slug: &str) -> (i64, i64, i64, i64, i64, i64, i64, f64) {
    storage
        .raw()
        .query_row_map(
            "SELECT api_call_count, total_input_tokens, total_cache_read_tokens,
                    total_cache_creation_tokens, total_output_tokens, total_thinking_tokens,
                    grand_total_tokens, estimated_cost_usd
             FROM token_daily_stats
             WHERE agent_slug = ?1 AND source_id = 'local' AND model_family = 'claude'
               AND day_id = ?2",
            params![slug, FrankenStorage::day_id_from_millis(TS_MS)],
            |row| {
                Ok((
                    row.get_typed(0)?,
                    row.get_typed(1)?,
                    row.get_typed(2)?,
                    row.get_typed(3)?,
                    row.get_typed(4)?,
                    row.get_typed(5)?,
                    row.get_typed(6)?,
                    row.get_typed(7)?,
                ))
            },
        )
        .expect("query claude token rollup")
}

fn usage_daily_api_totals(storage: &FrankenStorage, slug: &str) -> (i64, i64, i64, i64, i64) {
    storage
        .raw()
        .query_row_map(
            "SELECT api_tokens_total, api_input_tokens_total, api_cache_read_tokens_total,
                    api_output_tokens_total, api_thinking_tokens_total
             FROM usage_daily WHERE agent_slug = ?1 AND day_id = ?2",
            params![slug, FrankenStorage::day_id_from_millis(TS_MS)],
            |row| {
                Ok((
                    row.get_typed(0)?,
                    row.get_typed(1)?,
                    row.get_typed(2)?,
                    row.get_typed(3)?,
                    row.get_typed(4)?,
                ))
            },
        )
        .expect("query usage_daily totals")
}

fn snapshot_query(storage: &FrankenStorage, sql: &str) -> String {
    storage
        .raw()
        .query_row_map(sql, params![], |row| row.get_typed::<String>(0))
        .expect("snapshot query")
}

fn archive_snapshot(storage: &FrankenStorage) -> [String; 5] {
    [
        snapshot_query(
            storage,
            "SELECT json_group_array(json_array(
                id, message_id, conversation_id, agent_id, workspace_id, source_id, timestamp_ms,
                day_id, model_name, model_family, model_tier, service_tier, provider,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                thinking_tokens, total_tokens, estimated_cost_usd, role, content_chars,
                has_tool_calls, tool_call_count, data_source))
             FROM (SELECT * FROM token_usage ORDER BY id)",
        ),
        snapshot_query(
            storage,
            "SELECT json_group_array(json_array(
                total_input_tokens, total_output_tokens, total_cache_read_tokens,
                total_cache_creation_tokens, grand_total_tokens, estimated_cost_usd,
                primary_model, api_call_count, tool_call_count, user_message_count,
                assistant_message_count))
             FROM (SELECT * FROM conversations ORDER BY id)",
        ),
        snapshot_query(
            storage,
            "SELECT json_group_array(json_array(
                day_id, agent_slug, source_id, model_family, api_call_count, user_message_count,
                assistant_message_count, tool_message_count, total_input_tokens,
                total_output_tokens, total_cache_read_tokens, total_cache_creation_tokens,
                total_thinking_tokens, grand_total_tokens, total_content_chars, total_tool_calls,
                estimated_cost_usd, session_count, last_updated))
             FROM (SELECT * FROM token_daily_stats ORDER BY day_id, agent_slug, source_id, model_family)",
        ),
        snapshot_query(
            storage,
            "SELECT json_group_array(json_array(
                day_id, agent_slug, workspace_id, source_id, message_count, user_message_count,
                assistant_message_count, tool_call_count, plan_message_count,
                api_coverage_message_count, content_tokens_est_total, content_tokens_est_user,
                content_tokens_est_assistant, api_tokens_total, api_input_tokens_total,
                api_output_tokens_total, api_cache_read_tokens_total,
                api_cache_creation_tokens_total, api_thinking_tokens_total, last_updated,
                plan_content_tokens_est_total, plan_api_tokens_total))
             FROM (SELECT * FROM usage_daily ORDER BY day_id, agent_slug, workspace_id, source_id)",
        ),
        snapshot_query(
            storage,
            "SELECT json_group_array(json_array(
                hour_id, agent_slug, workspace_id, source_id, message_count, user_message_count,
                assistant_message_count, tool_call_count, plan_message_count,
                api_coverage_message_count, content_tokens_est_total, content_tokens_est_user,
                content_tokens_est_assistant, api_tokens_total, api_input_tokens_total,
                api_output_tokens_total, api_cache_read_tokens_total,
                api_cache_creation_tokens_total, api_thinking_tokens_total, last_updated,
                plan_content_tokens_est_total, plan_api_tokens_total))
             FROM (SELECT * FROM usage_hourly ORDER BY hour_id, agent_slug, workspace_id, source_id)",
        ),
    ]
}

#[test]
fn fresh_v2_ingest_matches_opencode_oracle_and_codex_contrast() {
    let fixture_dir = TempDir::new().expect("fixture tempdir");
    let opencode_dir = fixture_dir.path().join("opencode");
    let codex_dir = fixture_dir.path().join("codex");
    fs::create_dir_all(&opencode_dir).expect("opencode dir");
    fs::create_dir_all(&codex_dir).expect("codex dir");
    create_d4_opencode_db(&opencode_dir);
    create_codex_contrast_rollout(&codex_dir);

    let archive_dir = TempDir::new().expect("archive tempdir");
    let db_path = archive_dir.path().join("agent_search.db");
    let storage = FrankenStorage::open(&db_path).expect("open v2 archive");
    assert_eq!(token_semantics_version(&storage).as_deref(), Some("2"));

    let opencode_convs = OpenCodeConnector::new()
        .scan(&scan_ctx(&opencode_dir))
        .expect("scan opencode fixture");
    assert_eq!(opencode_convs.len(), 3);
    insert_normalized(&storage, &opencode_convs);

    let codex_convs = CodexConnector::new()
        .scan(&scan_ctx(&codex_dir))
        .expect("scan codex contrast");
    assert_eq!(codex_convs.len(), 1);
    insert_normalized(&storage, &codex_convs);

    let rows = canonical_api_rows(&storage);
    assert!(
        rows.contains(&(
            "opencode".into(),
            Some("claude-sonnet-4-5".into()),
            Some(2_984),
            Some(8_832),
            Some(0),
            Some(208),
            Some(111),
            Some(12_024),
        )),
        "OpenCode Case A canonical row missing: {rows:?}"
    );
    for expected in [
        (
            Some(8_618),
            Some(1_536),
            Some(0),
            Some(45),
            Some(0),
            Some(10_199),
        ),
        (
            Some(9_857),
            Some(128),
            Some(0),
            Some(197),
            Some(170),
            Some(10_182),
        ),
        (
            Some(193_307),
            Some(1_536),
            Some(182_797),
            Some(37_337),
            Some(7_641),
            Some(414_977),
        ),
    ] {
        assert!(
            rows.iter().any(|row| {
                row.0 == "opencode" && (row.2, row.3, row.4, row.5, row.6, row.7) == expected
            }),
            "OpenCode oracle row {expected:?} missing: {rows:?}"
        );
    }
    assert!(
        rows.contains(&(
            "codex".into(),
            Some("claude-sonnet-4-5".into()),
            Some(2_984),
            Some(8_832),
            Some(0),
            Some(208),
            Some(111),
            Some(12_024),
        )),
        "Codex contrast canonical row missing: {rows:?}"
    );

    let opencode_cost = api_cost(&storage, "opencode").expect("opencode cost");
    let codex_cost = api_cost(&storage, "codex").expect("codex cost");
    assert!((opencode_cost - EXPECTED_CASE_A_COST).abs() < 1e-12);
    assert!((codex_cost - EXPECTED_CASE_A_COST).abs() < 1e-12);
    assert_eq!(opencode_cost.to_bits(), codex_cost.to_bits());
    assert_eq!(
        claude_rollup(&storage, "opencode"),
        claude_rollup(&storage, "codex")
    );
    assert_eq!(
        usage_daily_api_totals(&storage, "opencode"),
        usage_daily_api_totals(&storage, "codex")
    );
    assert_eq!(
        usage_daily_api_totals(&storage, "codex"),
        (12_024, 2_984, 8_832, 208, 111)
    );
    storage.close().expect("close archive");
}

fn seed_legacy_v1_archive(db_path: &Path) {
    let storage = FrankenStorage::open(db_path).expect("create seed archive");
    let conn = storage.raw();
    conn.execute_compat(
        "INSERT INTO agents(id, slug, name, version, kind, created_at, updated_at) VALUES
         (1, 'opencode', 'OpenCode', NULL, 'cli', 1, 1),
         (2, 'codex', 'Codex', NULL, 'cli', 1, 1)",
        params![],
    )
    .expect("insert legacy agents");
    conn.execute_compat(
        "INSERT INTO conversations(id, agent_id, workspace_id, source_id, external_id, title, source_path, started_at, ended_at) VALUES
         (1, 1, NULL, 'local', 'legacy-opencode', 'legacy opencode', '/legacy/opencode.db', ?1, ?1),
         (2, 2, NULL, 'local', 'legacy-codex', 'legacy codex', '/legacy/codex.jsonl', ?1, ?1)",
        params![TS_MS],
    )
    .expect("insert legacy conversations");

    let opencode_extra = json!({
        "modelID": "claude-sonnet-4-5",
        "providerID": "anthropic",
        "tokens": {"input": 2_984, "output": 97, "reasoning": 111, "cache": {"read": 8_832, "write": 0}}
    });
    let codex_extra = json!({
        "model": "claude-sonnet-4-5",
        "cass": {"token_usage": {"input_tokens": 11_816, "cached_input_tokens": 8_832, "output_tokens": 208, "reasoning_output_tokens": 111}}
    });
    conn.execute_compat(
        "INSERT INTO messages(id, conversation_id, idx, role, author, created_at, content, extra_json, extra_bin) VALUES
         (1, 1, 0, 'agent', NULL, ?1, ?2, ?3, NULL),
         (2, 2, 0, 'agent', NULL, ?1, ?2, ?4, NULL)",
        params![
            TS_MS,
            SHARED_ANSWER,
            opencode_extra.to_string(),
            codex_extra.to_string()
        ],
    )
    .expect("insert legacy messages");

    let insert_token_row = |message_id: i64,
                            conversation_id: i64,
                            agent_id: i64,
                            input: i64,
                            output: i64,
                            cache_read: i64,
                            cache_creation: i64,
                            thinking: i64,
                            total: i64,
                            stale_cost: f64| {
        conn.execute_compat(
            "INSERT INTO token_usage(
                message_id, conversation_id, agent_id, workspace_id, source_id, timestamp_ms, day_id,
                model_name, model_family, model_tier, service_tier, provider,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                thinking_tokens, total_tokens, estimated_cost_usd, role, content_chars,
                has_tool_calls, tool_call_count, data_source)
             VALUES (?1,?2,?3,NULL,'local',?4,?5,
                'claude-sonnet-4-5','claude','sonnet',NULL,'anthropic',
                ?6,?7,?8,?9,?10,?11,?12,'agent',?13,0,0,'api')",
            params![
                message_id,
                conversation_id,
                agent_id,
                TS_MS,
                FrankenStorage::day_id_from_millis(TS_MS),
                input,
                output,
                cache_read,
                cache_creation,
                thinking,
                total,
                stale_cost,
                SHARED_ANSWER.len() as i64
            ],
        )
        .expect("insert legacy token row");
    };
    insert_token_row(1, 1, 1, 2_984, 97, 8_832, 0, 111, 11_913, 0.001);
    insert_token_row(2, 2, 2, 11_816, 208, 8_832, 0, 111, 20_856, 0.001);

    let insert_metrics =
        |message_id: i64, slug: &str, input: i64, output: i64, cache_read: i64, thinking: i64| {
            conn.execute_compat(
                "INSERT INTO message_metrics(
                message_id, created_at_ms, hour_id, day_id, agent_slug, workspace_id, source_id,
                role, content_chars, content_tokens_est, api_input_tokens, api_output_tokens,
                api_cache_read_tokens, api_cache_creation_tokens, api_thinking_tokens,
                api_data_source, model_name, model_family, model_tier, provider)
             VALUES (?1,?2,?3,?4,?5,0,'local','agent',?6,5,?7,?8,?9,0,?10,'api',
                'claude-sonnet-4-5','claude','sonnet','anthropic')",
                params![
                    message_id,
                    TS_MS,
                    FrankenStorage::hour_id_from_millis(TS_MS),
                    FrankenStorage::day_id_from_millis(TS_MS),
                    slug,
                    SHARED_ANSWER.len() as i64,
                    input,
                    output,
                    cache_read,
                    thinking
                ],
            )
            .expect("insert legacy metrics");
        };
    insert_metrics(1, "opencode", 2_984, 97, 8_832, 111);
    insert_metrics(2, "codex", 11_816, 208, 8_832, 111);

    conn.execute_compat(
        "INSERT INTO token_daily_stats(day_id, agent_slug, source_id, model_family, api_call_count, total_input_tokens, grand_total_tokens, last_updated)
         VALUES (?1, 'opencode', 'local', 'claude', 999, 999, 999, 1),
                (?1, 'codex', 'local', 'claude', 999, 999, 999, 1)",
        params![FrankenStorage::day_id_from_millis(TS_MS)],
    )
    .expect("insert stale token rollup");
    conn.execute_compat(
        "INSERT INTO usage_daily(day_id, agent_slug, workspace_id, source_id, api_tokens_total, last_updated)
         VALUES (?1, 'opencode', 0, 'local', 999, 1), (?1, 'codex', 0, 'local', 999, 1)",
        params![FrankenStorage::day_id_from_millis(TS_MS)],
    )
    .expect("insert stale usage_daily");
    conn.execute_compat(
        "DELETE FROM meta WHERE key = 'token_semantics_version'",
        params![],
    )
    .expect("remove v2 marker for legacy fixture");
    storage.close().expect("close seed archive");
}

#[test]
fn legacy_v1_archive_migrates_costs_rollups_and_stays_idempotent() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("agent_search.db");
    seed_legacy_v1_archive(&db_path);

    for open_readonly in [
        FrankenStorage::open_readonly,
        FrankenStorage::open_strict_readonly,
    ] {
        let readonly = open_readonly(&db_path).expect("open legacy archive readonly");
        assert_eq!(token_semantics_version(&readonly), None);
        readonly.close().expect("close readonly archive");
        let probe = FrankenStorage::open_readonly(&db_path).expect("reprobe readonly archive");
        assert_eq!(
            token_semantics_version(&probe),
            None,
            "readonly opens must never migrate token semantics"
        );
        probe.close().expect("close readonly probe");
    }

    let storage = FrankenStorage::open(&db_path).expect("open legacy archive writable");
    assert_eq!(token_semantics_version(&storage).as_deref(), Some("2"));
    let rows = canonical_api_rows(&storage);
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_eq!(
            (row.2, row.3, row.4, row.5, row.6, row.7),
            (
                Some(2_984),
                Some(8_832),
                Some(0),
                Some(208),
                Some(111),
                Some(12_024)
            ),
            "migrated row must be canonical D4 v2: {row:?}"
        );
    }
    for slug in ["opencode", "codex"] {
        let cost = api_cost(&storage, slug).expect("migrated cost");
        assert!(
            (cost - EXPECTED_CASE_A_COST).abs() < 1e-12,
            "{slug} migrated cost {cost} must equal {EXPECTED_CASE_A_COST}"
        );
        assert_eq!(
            usage_daily_api_totals(&storage, slug),
            (12_024, 2_984, 8_832, 208, 111),
            "{slug} usage_daily must be rebuilt without double-counting thinking"
        );
        let rollup = claude_rollup(&storage, slug);
        assert_eq!(rollup.1, 2_984);
        assert_eq!(rollup.2, 8_832);
        assert_eq!(rollup.4, 208);
        assert_eq!(rollup.6, 12_024);
        assert!((rollup.7 - EXPECTED_CASE_A_COST).abs() < 1e-12);
    }

    let conversation_totals: Vec<(Option<i64>, Option<f64>)> = storage
        .raw()
        .query_map_collect(
            "SELECT grand_total_tokens, estimated_cost_usd FROM conversations ORDER BY id",
            params![],
            |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
        )
        .expect("conversation summaries");
    assert_eq!(conversation_totals.len(), 2);
    for (total, cost) in conversation_totals {
        assert_eq!(total, Some(12_024));
        assert!((cost.expect("conversation cost") - EXPECTED_CASE_A_COST).abs() < 1e-12);
    }

    let snapshot = archive_snapshot(&storage);
    storage.close().expect("close migrated archive");
    for reopen in 1..=2 {
        let storage = FrankenStorage::open(&db_path).expect("reopen migrated archive");
        assert_eq!(token_semantics_version(&storage).as_deref(), Some("2"));
        assert_eq!(
            archive_snapshot(&storage),
            snapshot,
            "writable reopen #{reopen} must be a strict token-semantics no-op"
        );
        storage.close().expect("close reopened archive");
    }
}
