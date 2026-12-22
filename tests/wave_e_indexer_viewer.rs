//! Wave E indexer/viewer regressions: canonical-snapshot viewer generations,
//! verified search-region bindings, and the resumable bounded backfill cursor.

use anyhow::{Result, ensure};
use coding_agent_search::franken_sync::TransactionBehavior;
use coding_agent_search::franken_sync::compat::{ConnectionExt, ParamValue, RowExt};
use coding_agent_search::model::types::{Agent, AgentKind, Conversation, Message, MessageRole};
use coding_agent_search::storage::sqlite::FrankenStorage;
use coding_agent_search::viewer_extensions::{facts, projection, schema, search_regions};
use serde_json::json;

fn message(idx: i64, role: MessageRole, content: &str) -> Message {
    Message {
        id: None,
        idx,
        role,
        author: None,
        created_at: Some(1_700_000_000_000 + idx),
        content: content.into(),
        extra_json: json!({"wave_e": idx}),
        snippets: Vec::new(),
    }
}

fn merge_fragment(messages: Vec<Message>) -> Conversation {
    Conversation {
        id: None,
        agent_slug: "codex".into(),
        workspace: Some("/tmp/wave-e-workspace".into()),
        external_id: Some("wave-e-shared-session".into()),
        title: Some("wave-e shared session".into()),
        source_path: "/tmp/wave-e-rollout.jsonl".into(),
        started_at: Some(1_700_000_000_000),
        ended_at: Some(1_700_000_000_999),
        approx_tokens: None,
        metadata_json: json!({"wave_e": true}),
        source_id: "local".into(),
        origin_host: None,
        messages,
    }
}

fn codex_conversation(external_id: &str, ordinal: i64) -> Conversation {
    Conversation {
        id: None,
        agent_slug: "codex".into(),
        workspace: None,
        external_id: Some(external_id.into()),
        title: Some(format!("wave-e backfill {external_id}")),
        source_path: format!("/missing/{external_id}.jsonl").into(),
        started_at: Some(1_700_000_100_000),
        ended_at: Some(1_700_000_100_010),
        approx_tokens: None,
        metadata_json: json!({"wave_e": true}),
        source_id: "local".into(),
        origin_host: None,
        messages: vec![message(
            0,
            MessageRole::User,
            &format!("backfill body {ordinal}"),
        )],
    }
}

fn codex_agent(storage: &FrankenStorage) -> Result<i64> {
    Ok(storage.ensure_agent(&Agent {
        id: None,
        slug: "codex".into(),
        name: "codex".into(),
        version: None,
        kind: AgentKind::Cli,
    })?)
}

fn complete_receipt(conversation_id: i64, source_revision: i64) -> facts::IngestReceipt {
    facts::IngestReceipt {
        conversation_id,
        state: facts::RECEIPT_COMPLETE.to_string(),
        source_revision,
        extractor_version: facts::FACTS_EXTRACTOR_VERSION,
        projection_version: projection::PROJECTION_VERSION,
        reason: None,
        attempts: 1,
        updated_at_ms: 1,
    }
}

#[test]
fn generation_and_search_regions_come_from_reconciled_canonical_rows() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db = temp.path().join("archive.db");
    let storage = FrankenStorage::open(&db)?;
    schema::ensure_schema(storage.raw())?;
    let agent = codex_agent(&storage)?;

    // Reconciliation merges these two packets into one canonical session.
    // The second incoming packet deliberately lacks canonical idx 2: any
    // projection built from that packet is incomplete and positionally wrong.
    let conv_a = merge_fragment(vec![
        message(2, MessageRole::User, "canonical third"),
        message(3, MessageRole::Agent, "canonical fourth"),
    ]);
    let conv_b = merge_fragment(vec![
        message(0, MessageRole::User, "canonical first"),
        message(1, MessageRole::Agent, "canonical second"),
        message(3, MessageRole::Agent, "canonical fourth"),
    ]);
    let outcomes = storage
        .insert_conversations_batched(&[(agent, None, &conv_a), (agent, None, &conv_b)])?;
    ensure!(outcomes.len() == 2, "{outcomes:?}");
    let conversation_id = outcomes[1].conversation_id;
    ensure!(
        outcomes[0].conversation_id == conversation_id,
        "merge fixture must reconcile both packets: {outcomes:?}"
    );
    ensure!(conv_b.messages.len() == 3, "test premise");

    let generation = projection::generation_for_canonical(storage.raw(), &conv_b, conversation_id)?;
    let packet_contents = generation
        .packet
        .payload
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect::<Vec<_>>();
    ensure!(
        packet_contents
            == vec![
                "canonical first",
                "canonical second",
                "canonical third",
                "canonical fourth"
            ],
        "generation must replay the full canonical row set, not the incoming packet: {packet_contents:?}"
    );
    ensure!(
        generation
            .packet
            .payload
            .messages
            .iter()
            .all(|message| message.message_id.is_some()),
        "every canonical replay message must carry messages.id"
    );

    let mut tx = storage
        .raw()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let receipt = complete_receipt(conversation_id, generation.facts.source_revision);
    projection::publish_ingest_generation_in_tx(
        &tx,
        &conv_b,
        conversation_id,
        &generation,
        &receipt,
    )?;
    tx.commit()?;

    let canonical_ids = storage.raw().query_map_collect(
        "SELECT idx, id FROM messages WHERE conversation_id = ?1 ORDER BY idx",
        &[ParamValue::from(conversation_id)],
        |row| Ok((row.get_typed::<i64>(0)?, row.get_typed::<i64>(1)?)),
    )?;
    ensure!(canonical_ids.len() == 4, "{canonical_ids:?}");
    for (idx, canonical_id) in canonical_ids {
        let region = storage.raw().query_row_map(
            "SELECT message_idx, message_id FROM viewer_search_regions \
             WHERE conversation_id = ?1 AND region_key = ?2",
            &[
                ParamValue::from(conversation_id),
                ParamValue::from(format!("m{idx}:chat")),
            ],
            |row| {
                Ok((
                    row.get_typed::<Option<i64>>(0)?,
                    row.get_typed::<Option<i64>>(1)?,
                ))
            },
        )?;
        ensure!(
            region == (Some(idx), Some(canonical_id)),
            "region for canonical idx {idx} must bind verified messages.id {canonical_id}: {region:?}"
        );
    }
    let facts_rows: i64 = storage.raw().query_row_map(
        "SELECT COUNT(*) FROM viewer_session_facts WHERE conversation_id = ?1",
        &[ParamValue::from(conversation_id)],
        |row| row.get_typed(0),
    )?;
    ensure!(facts_rows == 1, "facts row missing: {facts_rows}");
    Ok(())
}

#[test]
fn search_regions_refuse_id_less_or_orphan_message_bindings() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db = temp.path().join("archive.db");
    let storage = FrankenStorage::open(&db)?;
    schema::ensure_schema(storage.raw())?;
    let agent = codex_agent(&storage)?;
    let conv = merge_fragment(vec![message(0, MessageRole::User, "binding witness")]);
    let conversation_id = storage
        .insert_conversation_tree(agent, None, &conv)?
        .conversation_id;
    let mut generation =
        projection::generation_for_canonical(storage.raw(), &conv, conversation_id)?;

    generation.packet.payload.messages[0].message_id = None;
    let error = search_regions::publish_search_regions(
        storage.raw(),
        conversation_id,
        &generation.packet,
        &generation.structure,
    )
    .expect_err("an ID-less message region must be refused");
    ensure!(
        format!("{error:#}").contains("carries no messages.id"),
        "unexpected refusal text: {error:#}"
    );

    let mut generation =
        projection::generation_for_canonical(storage.raw(), &conv, conversation_id)?;
    generation.packet.payload.messages[0].message_id = Some(i64::MAX);
    let error = search_regions::publish_search_regions(
        storage.raw(),
        conversation_id,
        &generation.packet,
        &generation.structure,
    )
    .expect_err("an orphan canonical id must be refused");
    ensure!(
        format!("{error:#}").contains("is not canonical"),
        "unexpected refusal text: {error:#}"
    );
    Ok(())
}

