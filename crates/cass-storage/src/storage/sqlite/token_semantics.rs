use super::aggregators_and_pricing::{
    AnalyticsRollupAggregator, MessageMetricsEntry, PricingTable, TokenStatsAggregator,
    clamp_token_sum, has_plan_for_role,
};
use super::backup_and_integrity::franken_read_message_extra_compat;
use super::storage_core::FrankenStorage;
use super::tx_analytics_rollups::{
    TOKEN_USAGE_REVISION_GENERATION_META_KEY, franken_flush_analytics_rollups_in_tx,
    franken_update_token_daily_stats_batched_in_tx,
};
use crate::franken_sync::compat::{
    ConnectionExt as FrankenConnectionExt, OptionalExtension as FrankenOptionalExtension,
    RowExt as FrankenRowExt, Transaction as FrankenTransaction, TransactionBehavior,
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::sync::OnceLock;

pub(super) const TOKEN_SEMANTICS_VERSION_META_KEY: &str = "token_semantics_version";
const TOKEN_SEMANTICS_VERSION_V2: i64 = 2;
const TOKEN_ROW_BATCH_SIZE: i64 = 1_000;
const METRICS_ROW_BATCH_SIZE: i64 = 5_000;
const CONVERSATION_BATCH_SIZE: i64 = 500;

#[derive(Debug, Clone, Copy, Default)]
struct CanonicalTokenCounts {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_creation_tokens: Option<i64>,
    thinking_tokens: Option<i64>,
    total_tokens: Option<i64>,
}

struct TokenUsageMigrationRow {
    id: i64,
    message_id: i64,
    day_id: i64,
    model_name: Option<String>,
    model_family: Option<String>,
    model_tier: Option<String>,
    provider: Option<String>,
    service_tier: Option<String>,
    timestamp_ms: i64,
    workspace_id: Option<i64>,
    source_id: String,
    tool_call_count: i64,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_creation_tokens: Option<i64>,
    thinking_tokens: Option<i64>,
    data_source: String,
    role: String,
    agent_slug: String,
    content: String,
    extra: Value,
}

impl FrankenStorage {
    pub(super) fn token_semantics_version(&self) -> Result<Option<i64>> {
        let value: Option<String> = self
            .conn
            .query_row_map(
                "SELECT value FROM meta WHERE key = ?1",
                fparams![TOKEN_SEMANTICS_VERSION_META_KEY],
                |row| row.get_typed(0),
            )
            .optional()?;
        Ok(value.and_then(|raw| raw.trim().parse::<i64>().ok()))
    }

    pub(super) fn migrate_token_semantics_to_v2_if_needed(&self) -> Result<bool> {
        if self
            .token_semantics_version()?
            .is_some_and(|version| version >= TOKEN_SEMANTICS_VERSION_V2)
        {
            return Ok(false);
        }

        let pricing = PricingTable::franken_load(&self.conn)?;
        let mut migrated_rows = 0usize;
        let mut tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version_in_tx: Option<String> = tx
            .query_row_map(
                "SELECT value FROM meta WHERE key = ?1",
                fparams![TOKEN_SEMANTICS_VERSION_META_KEY],
                |row| row.get_typed(0),
            )
            .optional()?;
        if version_in_tx
            .and_then(|raw| raw.trim().parse::<i64>().ok())
            .is_some_and(|version| version >= TOKEN_SEMANTICS_VERSION_V2)
        {
            tx.commit()?;
            return Ok(false);
        }
        migrate_token_usage_rows_in_tx(&tx, &pricing, &mut migrated_rows)?;
        refresh_conversation_token_summaries_in_tx(&tx)?;
        rebuild_usage_rollups_in_tx(&tx)?;
        rebuild_token_daily_stats_in_tx(&tx)?;

        let generation = format!(
            "token-semantics-v2-migration:{}",
            FrankenStorage::now_millis()
        );
        tx.execute_compat(
            "INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)",
            fparams![TOKEN_USAGE_REVISION_GENERATION_META_KEY, generation],
        )?;
        tx.execute_compat(
            "INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)",
            fparams![
                TOKEN_SEMANTICS_VERSION_META_KEY,
                TOKEN_SEMANTICS_VERSION_V2.to_string()
            ],
        )?;
        tx.commit()?;

        tracing::info!(
            migrated_rows,
            "completed token_semantics_version=2 archive migration"
        );
        Ok(true)
    }
}

fn extractor_is_token_semantics_v2() -> bool {
    static IS_V2: OnceLock<bool> = OnceLock::new();
    *IS_V2.get_or_init(|| {
        let probe = json!({
            "cass": {
                "token_usage": {
                    "input_tokens": 100,
                    "cached_input_tokens": 60,
                    "output_tokens": 10
                }
            }
        });
        franken_agent_token_usage::extract_tokens_for_agent("codex", &probe, "probe", "assistant")
            .input_tokens
            == Some(40)
    })
}

fn total_tokens(counts: &CanonicalTokenCounts) -> Option<i64> {
    // Match FAD's canonical additive total: retain absent usage, clamp
    // negative legacy inputs to zero, and never wrap large totals.
    let mut total: Option<i64> = None;
    for count in [
        counts.input_tokens,
        counts.output_tokens,
        counts.cache_read_tokens,
        counts.cache_creation_tokens,
    ]
    .into_iter()
    .flatten()
    {
        total = Some(total.unwrap_or(0).saturating_add(count.max(0)));
    }
    total
}

fn canonicalize_counts(
    agent_slug: &str,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_creation_tokens: Option<i64>,
    thinking_tokens: Option<i64>,
    legacy_v1_shape: bool,
) -> CanonicalTokenCounts {
    let canonical_slug =
        franken_agent_types::canonical_connector_slug(agent_slug).unwrap_or(agent_slug);
    let (cache_read_tokens, cache_creation_tokens) = if canonical_slug == "codex"
        && (cache_read_tokens.is_some() || cache_creation_tokens.is_some())
    {
        (
            Some(cache_read_tokens.unwrap_or(0)),
            Some(cache_creation_tokens.unwrap_or(0)),
        )
    } else {
        (cache_read_tokens, cache_creation_tokens)
    };

    let cache_sum = cache_read_tokens
        .unwrap_or(0)
        .saturating_add(cache_creation_tokens.unwrap_or(0));
    let input_tokens = if legacy_v1_shape && canonical_slug == "codex" {
        input_tokens.map(|raw| raw.saturating_sub(cache_sum).max(0))
    } else {
        input_tokens
    };

    let output_tokens = if legacy_v1_shape && canonical_slug == "opencode" {
        if output_tokens.is_some() || thinking_tokens.is_some() {
            Some(
                output_tokens
                    .unwrap_or(0)
                    .saturating_add(thinking_tokens.unwrap_or(0)),
            )
        } else {
            None
        }
    } else {
        match (output_tokens, thinking_tokens) {
            (Some(output), Some(thinking)) => Some(output.max(thinking)),
            (Some(output), None) => Some(output),
            (None, Some(thinking)) => Some(thinking),
            (None, None) => None,
        }
    };

    let mut counts = CanonicalTokenCounts {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_creation_tokens,
        thinking_tokens,
        total_tokens: None,
    };
    counts.total_tokens = total_tokens(&counts);
    counts
}

fn canonical_counts_for_row(row: &TokenUsageMigrationRow) -> (CanonicalTokenCounts, String) {
    let extraction_role = if row.role == "agent" {
        "assistant"
    } else {
        row.role.as_str()
    };
    let extracted = franken_agent_token_usage::extract_tokens_for_agent(
        &row.agent_slug,
        &row.extra,
        &row.content,
        extraction_role,
    );
    // The extractor can identify authoritative API usage while omitting
    // unrepresentable counts. Do not revive stale legacy counts in that case.
    if extracted.data_source == franken_agent_token_usage::TokenDataSource::Api {
        let counts = canonicalize_counts(
            &row.agent_slug,
            extracted.input_tokens,
            extracted.output_tokens,
            extracted.cache_read_tokens,
            extracted.cache_creation_tokens,
            extracted.thinking_tokens,
            !extractor_is_token_semantics_v2(),
        );
        return (counts, "api".to_string());
    }

    (
        canonicalize_counts(
            &row.agent_slug,
            row.input_tokens,
            row.output_tokens,
            row.cache_read_tokens,
            row.cache_creation_tokens,
            row.thinking_tokens,
            true,
        ),
        row.data_source.clone(),
    )
}

fn migrate_token_usage_rows_in_tx(
    tx: &FrankenTransaction<'_>,
    pricing: &PricingTable,
    migrated_rows: &mut usize,
) -> Result<()> {
    let mut last_id = 0_i64;
    loop {
        let rows = tx.query_map_collect(
            "SELECT tu.id, tu.message_id, tu.conversation_id, tu.day_id,
                    tu.model_name, tu.input_tokens, tu.output_tokens, tu.cache_read_tokens,
                    tu.cache_creation_tokens, tu.thinking_tokens, tu.total_tokens,
                    tu.data_source, tu.role, a.slug, m.content, m.extra_json, m.extra_bin,
                    tu.timestamp_ms, tu.workspace_id, tu.source_id, tu.model_family,
                    tu.model_tier, tu.provider, tu.service_tier, tu.tool_call_count
             FROM token_usage tu
             JOIN agents a ON a.id = tu.agent_id
             JOIN messages m ON m.id = tu.message_id
             WHERE tu.id > ?1
             ORDER BY tu.id
             LIMIT ?2",
            fparams![last_id, TOKEN_ROW_BATCH_SIZE],
            |row| {
                Ok(TokenUsageMigrationRow {
                    id: row.get_typed(0)?,
                    message_id: row.get_typed(1)?,
                    day_id: row.get_typed(3)?,
                    model_name: row.get_typed(4)?,
                    input_tokens: row.get_typed(5)?,
                    output_tokens: row.get_typed(6)?,
                    cache_read_tokens: row.get_typed(7)?,
                    cache_creation_tokens: row.get_typed(8)?,
                    thinking_tokens: row.get_typed(9)?,
                    data_source: row.get_typed(11)?,
                    role: row.get_typed(12)?,
                    agent_slug: row.get_typed(13)?,
                    content: row.get_typed(14)?,
                    extra: franken_read_message_extra_compat(row, 15, 16),
                    timestamp_ms: row.get_typed(17)?,
                    workspace_id: row.get_typed(18)?,
                    source_id: row.get_typed(19)?,
                    model_family: row.get_typed(20)?,
                    model_tier: row.get_typed(21)?,
                    provider: row.get_typed(22)?,
                    service_tier: row.get_typed(23)?,
                    tool_call_count: row.get_typed(24)?,
                })
            },
        )?;
        if rows.is_empty() {
            break;
        }
        last_id = rows.last().map_or(last_id, |row| row.id);

        for row in rows {
            let (counts, data_source) = canonical_counts_for_row(&row);
            let cost = pricing.compute_cost(
                row.model_name.as_deref(),
                row.day_id,
                counts.input_tokens,
                counts.output_tokens,
                counts.cache_read_tokens,
                counts.cache_creation_tokens,
            );
            tx.execute_compat(
                "UPDATE token_usage SET
                    input_tokens = ?2,
                    output_tokens = ?3,
                    cache_read_tokens = ?4,
                    cache_creation_tokens = ?5,
                    thinking_tokens = ?6,
                    total_tokens = ?7,
                    estimated_cost_usd = ?8,
                    data_source = ?9
                 WHERE id = ?1",
                fparams![
                    row.id,
                    counts.input_tokens,
                    counts.output_tokens,
                    counts.cache_read_tokens,
                    counts.cache_creation_tokens,
                    counts.thinking_tokens,
                    counts.total_tokens,
                    cost,
                    data_source.clone()
                ],
            )?;
            let content_chars = row.content.len() as i64;
            let model_info = row
                .model_name
                .as_deref()
                .map(franken_agent_token_usage::normalize_model);
            let model_family = row
                .model_family
                .clone()
                .or_else(|| model_info.as_ref().map(|info| info.family.clone()))
                .unwrap_or_else(|| "unknown".to_string());
            let model_tier = row
                .model_tier
                .clone()
                .or_else(|| model_info.as_ref().map(|info| info.tier.clone()))
                .unwrap_or_else(|| "unknown".to_string());
            let provider = row
                .provider
                .clone()
                .or_else(|| model_info.as_ref().map(|info| info.provider.clone()))
                .unwrap_or_else(|| "unknown".to_string());
            let tool_call_count = row.tool_call_count.max(0);
            let has_plan = i64::from(has_plan_for_role(&row.role, &row.content));
            tx.execute_compat(
                "INSERT INTO message_metrics(
                    message_id, created_at_ms, hour_id, day_id, agent_slug, workspace_id,
                    source_id, role, content_chars, content_tokens_est,
                    api_input_tokens, api_output_tokens, api_cache_read_tokens,
                    api_cache_creation_tokens, api_thinking_tokens, api_service_tier,
                    api_data_source, tool_call_count, has_tool_calls, has_plan,
                    model_name, model_family, model_tier, provider)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)
                 ON CONFLICT(message_id) DO UPDATE SET
                    api_input_tokens = excluded.api_input_tokens,
                    api_output_tokens = excluded.api_output_tokens,
                    api_cache_read_tokens = excluded.api_cache_read_tokens,
                    api_cache_creation_tokens = excluded.api_cache_creation_tokens,
                    api_thinking_tokens = excluded.api_thinking_tokens,
                    api_data_source = excluded.api_data_source",
                fparams![
                    row.message_id,
                    row.timestamp_ms,
                    FrankenStorage::hour_id_from_millis(row.timestamp_ms),
                    row.day_id,
                    row.agent_slug,
                    row.workspace_id.unwrap_or(0),
                    row.source_id,
                    row.role,
                    content_chars,
                    content_chars / 4,
                    counts.input_tokens,
                    counts.output_tokens,
                    counts.cache_read_tokens,
                    counts.cache_creation_tokens,
                    counts.thinking_tokens,
                    row.service_tier,
                    data_source,
                    tool_call_count,
                    i64::from(tool_call_count > 0),
                    has_plan,
                    row.model_name,
                    model_family,
                    model_tier,
                    provider
                ],
            )?;
            *migrated_rows += 1;
        }
    }
    Ok(())
}

fn store_conversation_token_totals(
    tx: &FrankenTransaction<'_>,
    conversation_id: i64,
    totals: [Option<i128>; 5],
) -> Result<()> {
    let [input, output, cache_read, cache_creation, total] =
        totals.map(|value| value.map(clamp_token_sum));
    tx.execute_compat(
        "UPDATE conversations SET total_input_tokens = ?2, total_output_tokens = ?3,
            total_cache_read_tokens = ?4, total_cache_creation_tokens = ?5,
            grand_total_tokens = ?6 WHERE id = ?1",
        fparams![
            conversation_id,
            input,
            output,
            cache_read,
            cache_creation,
            total
        ],
    )?;
    Ok(())
}

fn refresh_conversation_token_totals_in_tx(tx: &FrankenTransaction<'_>) -> Result<()> {
    // One bounded index-ordered pass, with a nullable widened accumulator for
    // each token column. SQLite's integer SUM rejects overflow before it can
    // be clamped. These ordinary INTEGER columns were normalized by the
    // preceding migration pass; do not read a computed REAL token total.
    // Express the keyset cursor as two seeks so SQLite uses the index's
    // implicit rowid for the current conversation instead of rescanning it.
    let mut cursor = (i64::MIN, i64::MIN);
    let mut active = None;
    let mut totals: [Option<i128>; 5] = [None; 5];
    loop {
        let batch = tx.query_map_collect(
            "SELECT conversation_id, id, input_tokens, output_tokens, cache_read_tokens,
                    cache_creation_tokens, total_tokens
             FROM token_usage WHERE conversation_id = ?1 AND id > ?2
             UNION ALL
             SELECT conversation_id, id, input_tokens, output_tokens, cache_read_tokens,
                    cache_creation_tokens, total_tokens
             FROM token_usage WHERE conversation_id > ?1
             ORDER BY conversation_id, id LIMIT ?3",
            fparams![cursor.0, cursor.1, TOKEN_ROW_BATCH_SIZE],
            |row| {
                let amounts: [Option<i64>; 5] = [
                    row.get_typed(2)?,
                    row.get_typed(3)?,
                    row.get_typed(4)?,
                    row.get_typed(5)?,
                    row.get_typed(6)?,
                ];
                Ok((row.get_typed::<i64>(0)?, row.get_typed::<i64>(1)?, amounts))
            },
        )?;
        if batch.is_empty() {
            break;
        }
        for (conversation_id, id, amounts) in batch {
            if active != Some(conversation_id) {
                if let Some(previous) = active {
                    store_conversation_token_totals(tx, previous, totals)?;
                }
                active = Some(conversation_id);
                totals = [None; 5];
            }
            for (sum, amount) in totals.iter_mut().zip(amounts) {
                if let Some(amount) = amount {
                    // Like FAD canonical usage, derived totals do not treat
                    // negative legacy counters as credits. Keep the archived
                    // component value and distinguish NULL from numeric zero.
                    *sum = Some(sum.unwrap_or(0).saturating_add(i128::from(amount.max(0))));
                }
            }
            cursor = (conversation_id, id);
        }
    }
    if let Some(previous) = active {
        store_conversation_token_totals(tx, previous, totals)?;
    }
    Ok(())
}

fn refresh_conversation_token_summaries_in_tx(tx: &FrankenTransaction<'_>) -> Result<()> {
    refresh_conversation_token_totals_in_tx(tx)?;
    tx.execute_compat(
        "UPDATE conversations SET
            estimated_cost_usd = (SELECT SUM(estimated_cost_usd) FROM token_usage WHERE conversation_id = conversations.id),
            primary_model = (SELECT model_name FROM token_usage WHERE conversation_id = conversations.id
                             AND model_name IS NOT NULL
                             GROUP BY model_name ORDER BY COUNT(*) DESC LIMIT 1),
            api_call_count = (SELECT COUNT(*) FROM token_usage WHERE conversation_id = conversations.id
                              AND data_source = 'api'),
            tool_call_count = (SELECT SUM(tool_call_count) FROM token_usage WHERE conversation_id = conversations.id),
            user_message_count = (SELECT COUNT(*) FROM token_usage WHERE conversation_id = conversations.id
                                  AND role = 'user'),
            assistant_message_count = (SELECT COUNT(*) FROM token_usage WHERE conversation_id = conversations.id
                                       AND role IN ('assistant', 'agent'))
         WHERE EXISTS (SELECT 1 FROM token_usage WHERE conversation_id = conversations.id)",
        fparams![],
    )?;
    Ok(())
}

fn rebuild_usage_rollups_in_tx(tx: &FrankenTransaction<'_>) -> Result<()> {
    let mut agg = AnalyticsRollupAggregator::for_migration();
    let mut last_message_id = 0_i64;
    loop {
        let entries = tx.query_map_collect(
            "SELECT message_id, created_at_ms, hour_id, day_id,
                    agent_slug, workspace_id, source_id, role, content_chars, content_tokens_est,
                    model_name, model_family, model_tier, provider,
                    api_input_tokens, api_output_tokens, api_cache_read_tokens,
                    api_cache_creation_tokens, api_thinking_tokens, api_service_tier,
                    api_data_source, tool_call_count, has_tool_calls, has_plan
             FROM message_metrics
             WHERE message_id > ?1
             ORDER BY message_id
             LIMIT ?2",
            fparams![last_message_id, METRICS_ROW_BATCH_SIZE],
            |row| {
                Ok(MessageMetricsEntry {
                    message_id: row.get_typed(0)?,
                    created_at_ms: row.get_typed(1)?,
                    hour_id: row.get_typed(2)?,
                    day_id: row.get_typed(3)?,
                    agent_slug: row.get_typed(4)?,
                    workspace_id: row.get_typed(5)?,
                    source_id: row.get_typed(6)?,
                    role: row.get_typed(7)?,
                    content_chars: row.get_typed(8)?,
                    content_tokens_est: row.get_typed(9)?,
                    model_name: row.get_typed(10)?,
                    model_family: row.get_typed(11)?,
                    model_tier: row.get_typed(12)?,
                    provider: row.get_typed(13)?,
                    api_input_tokens: row.get_typed(14)?,
                    api_output_tokens: row.get_typed(15)?,
                    api_cache_read_tokens: row.get_typed(16)?,
                    api_cache_creation_tokens: row.get_typed(17)?,
                    api_thinking_tokens: row.get_typed(18)?,
                    api_service_tier: row.get_typed(19)?,
                    api_data_source: row.get_typed(20)?,
                    tool_call_count: row.get_typed(21)?,
                    has_tool_calls: row.get_typed::<i64>(22)? != 0,
                    has_plan: row.get_typed::<i64>(23)? != 0,
                })
            },
        )?;
        if entries.is_empty() {
            break;
        }
        last_message_id = entries
            .last()
            .map_or(last_message_id, |entry| entry.message_id);
        for entry in entries {
            agg.record(&entry);
        }
    }

    tx.execute_compat("DELETE FROM usage_hourly", fparams![])?;
    tx.execute_compat("DELETE FROM usage_daily", fparams![])?;
    tx.execute_compat("DELETE FROM usage_models_daily", fparams![])?;
    franken_flush_analytics_rollups_in_tx(tx, &agg)?;
    Ok(())
}

fn rebuild_token_daily_stats_in_tx(tx: &FrankenTransaction<'_>) -> Result<()> {
    let mut agg = TokenStatsAggregator::for_migration();
    let mut last_conversation_id = 0_i64;
    loop {
        let conversations = tx.query_map_collect(
            "SELECT c.id, c.started_at, c.source_id, a.slug
             FROM conversations c
             JOIN agents a ON a.id = c.agent_id
             WHERE c.id > ?1
             ORDER BY c.id
             LIMIT ?2",
            fparams![last_conversation_id, CONVERSATION_BATCH_SIZE],
            |row| {
                Ok((
                    row.get_typed::<i64>(0)?,
                    row.get_typed::<Option<i64>>(1)?,
                    row.get_typed::<String>(2)?,
                    row.get_typed::<String>(3)?,
                ))
            },
        )?;
        if conversations.is_empty() {
            break;
        }
        last_conversation_id = conversations
            .last()
            .map_or(last_conversation_id, |(id, _, _, _)| *id);

        for (conversation_id, started_at, source_id, agent_slug) in conversations {
            let day_id = started_at
                .map(FrankenStorage::day_id_from_millis)
                .unwrap_or(0);
            let rows = tx.query_map_collect(
                "SELECT id, day_id, model_family, role, input_tokens, output_tokens,
                        cache_read_tokens, cache_creation_tokens, thinking_tokens,
                        total_tokens, estimated_cost_usd, content_chars, tool_call_count
                 FROM token_usage
                 WHERE conversation_id = ?1
                 ORDER BY id",
                fparams![conversation_id],
                |row| {
                    Ok((
                        row.get_typed::<i64>(0)?,
                        row.get_typed::<i64>(1)?,
                        row.get_typed::<Option<String>>(2)?,
                        row.get_typed::<String>(3)?,
                        row.get_typed::<Option<i64>>(4)?,
                        row.get_typed::<Option<i64>>(5)?,
                        row.get_typed::<Option<i64>>(6)?,
                        row.get_typed::<Option<i64>>(7)?,
                        row.get_typed::<Option<i64>>(8)?,
                        row.get_typed::<Option<i64>>(9)?,
                        row.get_typed::<Option<f64>>(10)?,
                        row.get_typed::<i64>(11)?,
                        row.get_typed::<i64>(12)?,
                    ))
                },
            )?;

            let mut session_model_family = "unknown".to_string();
            for (
                _id,
                row_day_id,
                model_family,
                role,
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_creation_tokens,
                thinking_tokens,
                _row_total_tokens,
                estimated_cost_usd,
                content_chars,
                tool_call_count,
            ) in rows
            {
                let family = model_family.unwrap_or_else(|| "unknown".to_string());
                if family != "unknown" {
                    session_model_family.clone_from(&family);
                }
                let usage = franken_agent_token_usage::ExtractedTokenUsage {
                    model_name: None,
                    provider: None,
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_creation_tokens,
                    thinking_tokens,
                    service_tier: None,
                    has_tool_calls: tool_call_count > 0,
                    tool_call_count: u32::try_from(tool_call_count.max(0)).unwrap_or(0),
                    data_source: franken_agent_token_usage::TokenDataSource::Api,
                };
                agg.record(
                    &agent_slug,
                    &source_id,
                    row_day_id,
                    &family,
                    &role,
                    &usage,
                    content_chars,
                    estimated_cost_usd.unwrap_or(0.0),
                );
            }
            agg.record_session(&agent_slug, &source_id, day_id, &session_model_family);
        }
    }

    tx.execute_compat("DELETE FROM token_daily_stats", fparams![])?;
    franken_update_token_daily_stats_batched_in_tx(tx, &agg.expand())?;
    Ok(())
}

pub(super) fn ensure_token_semantics_v2_for_writable_open(storage: &FrankenStorage) -> Result<()> {
    storage
        .migrate_token_semantics_to_v2_if_needed()
        .context("token_semantics_version=2 migration failed")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn migration_row(agent: &str, extra: Value) -> TokenUsageMigrationRow {
        TokenUsageMigrationRow {
            id: 1,
            message_id: 1,
            day_id: 1,
            model_name: None,
            model_family: None,
            model_tier: None,
            provider: None,
            service_tier: None,
            timestamp_ms: 0,
            workspace_id: None,
            source_id: "local".to_string(),
            tool_call_count: 0,
            input_tokens: Some(12),
            output_tokens: Some(34),
            cache_read_tokens: None,
            cache_creation_tokens: None,
            thinking_tokens: None,
            data_source: "estimated".to_string(),
            role: "assistant".to_string(),
            agent_slug: agent.to_string(),
            content: "Legacy transcript content supports an estimate.".to_string(),
            extra,
        }
    }

    #[test]
    fn migration_keeps_unrepresentable_api_usage_absent_instead_of_reviving_estimates() {
        for (agent, reasoning_key) in [("gemini", "thoughts"), ("opencode", "reasoning")] {
            let extra = json!({
                "tokens": {
                    "output": i64::MAX,
                    (reasoning_key): 1,
                },
            });
            let row = migration_row(agent, extra);
            let (counts, provenance) = canonical_counts_for_row(&row);
            assert_eq!(provenance, "api", "{agent}");
            assert_eq!(counts.input_tokens, None, "{agent}");
            assert_eq!(counts.output_tokens, None, "{agent}");
            assert_eq!(counts.thinking_tokens, None, "{agent}");
            assert_eq!(counts.total_tokens, None, "{agent}");
        }
    }

    #[test]
    fn migration_keeps_explicit_oversized_wire_output_distinct_from_missing_usage() {
        let oversized = i64::MAX as u64 + 1;
        for (agent, thinking_key) in [("gemini", "thoughts"), ("opencode", "reasoning")] {
            for with_thinking in [false, true] {
                let mut extra = json!({ "tokens": { "output": oversized } });
                if with_thinking {
                    extra["tokens"][thinking_key] = json!(1);
                }

                let row = migration_row(agent, extra);
                let (counts, provenance) = canonical_counts_for_row(&row);
                assert_eq!(provenance, "api", "{agent}, thinking={with_thinking}");
                assert!(counts.input_tokens.is_none());
                assert!(counts.output_tokens.is_none());
                assert!(counts.thinking_tokens.is_none());
                assert!(counts.total_tokens.is_none());
            }
        }
    }

    #[test]
    fn migration_saturates_sum_of_representable_api_components() {
        let row = migration_row(
            "gemini",
            json!({
                "tokens": { "input": i64::MAX, "output": 1 },
            }),
        );

        let (counts, provenance) = canonical_counts_for_row(&row);
        assert_eq!(provenance, "api");
        assert_eq!(counts.input_tokens, Some(i64::MAX));
        assert_eq!(counts.output_tokens, Some(1));
        assert_eq!(counts.total_tokens, Some(i64::MAX));
    }

    #[test]
    fn migration_total_ignores_negative_legacy_counts_without_inventing_absent_usage() {
        let mut row = migration_row("gemini", json!({}));
        row.input_tokens = Some(-12);
        let (counts, provenance) = canonical_counts_for_row(&row);
        assert_eq!(provenance, "estimated");
        assert_eq!(counts.total_tokens, Some(34));

        row.input_tokens = None;
        row.output_tokens = None;
        assert_eq!(canonical_counts_for_row(&row).0.total_tokens, None);
    }

    #[test]
    fn writable_open_migrates_overflowing_ordinary_and_missing_conversation_totals() {
        use rusqlite::{Connection, params};

        const HIGH_TS: i64 = 1_700_000_000_000;
        const NORMAL_TS: i64 = HIGH_TS + 2 * 86_400_000;
        const MISSING_TS: i64 = HIGH_TS + 3 * 86_400_000;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent_search.db");
        FrankenStorage::open(&path).unwrap().close().unwrap();

        let mut db = Connection::open(&path).unwrap();
        let tx = db.transaction().unwrap();
        tx.execute(
            "INSERT INTO agents (id, slug, name, kind, created_at, updated_at)
             VALUES (1, 'gemini', 'Gemini', 'cli', 0, 0)",
            [],
        )
        .unwrap();
        for (conversation_id, ts) in [(1, HIGH_TS), (2, HIGH_TS), (3, NORMAL_TS), (4, MISSING_TS)] {
            tx.execute(
                "INSERT INTO conversations (id, agent_id, source_path, started_at)
                 VALUES (?1, 1, ?2, ?3)",
                params![conversation_id, format!("fixture-{conversation_id}"), ts],
            )
            .unwrap();
        }
        let cases = [
            (
                1,
                1,
                0,
                HIGH_TS,
                "gemini",
                json!({"tokens": {"input": i64::MAX, "output": 1}}),
            ),
            (
                2,
                1,
                1,
                HIGH_TS,
                "gemini",
                json!({"tokens": {"input": 1, "output": 2}}),
            ),
            (
                3,
                2,
                0,
                HIGH_TS,
                "second-model",
                json!({"tokens": {"input": 7, "output": 3}}),
            ),
            (
                4,
                3,
                0,
                NORMAL_TS,
                "gemini",
                json!({"tokens": {"input": 11, "output": 6}}),
            ),
            (5, 4, 0, MISSING_TS, "gemini", json!({})),
            (6, 1, 2, HIGH_TS, "gemini", json!({})),
        ];
        for (id, conversation, index, ts, family, extra) in cases {
            tx.execute(
                "INSERT INTO messages
                    (id, conversation_id, idx, role, created_at, content, extra_json)
                 VALUES (?1, ?2, ?3, 'assistant', ?4, '', ?5)",
                params![id, conversation, index, ts, extra.to_string()],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO token_usage
                    (message_id, conversation_id, agent_id, timestamp_ms, day_id,
                     model_family, role, content_chars, data_source, input_tokens, output_tokens)
                 VALUES (?1, ?2, 1, ?3, ?4, ?5, 'assistant', 0, ?6, ?7, ?8)",
                params![
                    id,
                    conversation,
                    ts,
                    FrankenStorage::day_id_from_millis(ts),
                    family,
                    if id == 6 { "api" } else { "estimated" },
                    (id == 6).then_some(-1),
                    (id == 6).then_some(-3)
                ],
            )
            .unwrap();
        }
        tx.execute(
            "DELETE FROM meta WHERE key = ?1",
            [TOKEN_SEMANTICS_VERSION_META_KEY],
        )
        .unwrap();
        tx.commit().unwrap();
        drop(db);

        let migrated = FrankenStorage::open(&path).expect("writable migration must succeed");
        assert_eq!(migrated.token_semantics_version().unwrap(), Some(2));
        migrated.close().unwrap();
        let db = Connection::open(&path).unwrap();

        let summary = |id| {
            db.query_row(
                "SELECT total_input_tokens, total_output_tokens, total_cache_read_tokens,
                        total_cache_creation_tokens, grand_total_tokens
                 FROM conversations WHERE id = ?1",
                [id],
                |row| {
                    let totals: [Option<i64>; 5] = [
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ];
                    Ok(totals)
                },
            )
            .unwrap()
        };
        assert_eq!(
            summary(1),
            [Some(i64::MAX), Some(3), None, None, Some(i64::MAX)]
        );
        assert_eq!(summary(2), [Some(7), Some(3), None, None, Some(10)]);
        assert_eq!(summary(3), [Some(11), Some(6), None, None, Some(17)]);
        assert_eq!(summary(4), [None; 5]);
        let archived_negative: (i64, i64, i64) = db
            .query_row(
                "SELECT input_tokens, output_tokens, total_tokens FROM token_usage
                 WHERE message_id = 6",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(archived_negative, (-1, -3, 0));

        let daily = |sql: &str, ts| {
            db.query_row(sql, [FrankenStorage::day_id_from_millis(ts)], |row| {
                let totals: [i64; 4] = [row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?];
                Ok(totals)
            })
            .unwrap()
        };
        for sql in [
            "SELECT api_input_tokens_total, api_output_tokens_total,
                    api_tokens_total, api_coverage_message_count
             FROM usage_daily WHERE day_id = ?1 AND agent_slug = 'gemini'",
            "SELECT total_input_tokens, total_output_tokens, grand_total_tokens, api_call_count
             FROM token_daily_stats WHERE day_id = ?1 AND agent_slug = 'all'
                                 AND source_id = 'all' AND model_family = 'all'",
        ] {
            assert_eq!(daily(sql, HIGH_TS), [i64::MAX, 6, i64::MAX, 4]);
            assert_eq!(daily(sql, NORMAL_TS), [11, 6, 17, 1]);
        }
    }

    #[test]
    fn migration_keeps_legacy_values_when_there_is_no_api_usage() {
        let row = migration_row("gemini", json!({}));
        let (counts, provenance) = canonical_counts_for_row(&row);
        assert_eq!(provenance, "estimated");
        assert_eq!(counts.input_tokens, Some(12));
        assert_eq!(counts.output_tokens, Some(34));
        assert_eq!(counts.total_tokens, Some(46));
    }
}
