use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use cass_lexical::canonical_index::replay_canonical_conversation_for_rebuild;
use cass_lexical::index_meta::open_single_search_reader;
use cass_lexical::index_writer::{
    TantivyIndex, admit_live_lexical_index_write, expected_index_dir,
};
use cass_lexical::quill_bridge::{
    QuillCassFields, canonical_message_query, search_paginated, stored_i64, stored_text,
};
use cass_model::model::types::{Agent, AgentKind};
use cass_model::search_defaults::{SearchMaintenanceJobKind, SearchMaintenanceMode};
use cass_normalized_bridge::conv_map::map_to_internal;
use cass_storage::franken_sync::compat::{ConnectionExt, ParamValue, RowExt};
use cass_storage::storage::run_lock::{acquire_index_run_lock_with_job_kind, index_run_lock_path};
use cass_storage::storage::sqlite::FrankenStorage;
use clap::{Parser, Subcommand};
use cass_connectors::connectors::codex::CodexConnector;
use franken_agent_scan_core::{Connector, ScanContext, ScanRoot};
use frankensearch_quill::query::{CassQueryFilters, CassQueryParser};
use frankensearch_quill::schema::CASS_SEMANTIC_SCHEMA;
use serde_json::{Value, json};

const OWNER_FILE: &str = ".cass-text-source.json";

#[derive(Parser)]
#[command(version, about)]
struct Arguments {
    #[arg(long)]
    data_dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Import or refresh Codex sessions and publish a Quill index")]
    Index {
        #[arg(long)]
        codex_home: PathBuf,
    },
    #[command(about = "Search words and phrases in the published Quill index")]
    Search {
        query: String,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u16).range(1..=200))]
        limit: u16,
    },
}

fn owner_source(path: &Path) -> Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => ensure!(
            metadata.is_file(),
            "cass-text ownership marker must be a regular file"
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
}

fn resolve_output(data_dir: &Path) -> Result<PathBuf> {
    let requested = std::path::absolute(data_dir)?;
    match requested.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let name = requested
                .file_name()
                .context("output directory needs a normal name")?;
            let parent = requested
                .parent()
                .context("output directory has no parent")?
                .canonicalize()
                .context("create the parent of --data-dir first")?;
            Ok(parent.join(name))
        }
        Err(error) => Err(error).context("resolving --data-dir"),
    }
}

fn index(data_dir: &Path, codex_home: &Path) -> Result<Value> {
    let source = codex_home
        .canonicalize()
        .context("resolving Codex input directory")?;
    ensure!(source.is_dir(), "--codex-home must name a directory");
    let output = resolve_output(data_dir)?;
    ensure!(
        !output.starts_with(&source) && !source.starts_with(&output),
        "input and output directories must not overlap"
    );
    fs::create_dir_all(&output)?;
    ensure!(
        output.canonicalize()? == output,
        "output directory changed while opening it"
    );
    let ownership_path = output.join(OWNER_FILE);
    match owner_source(&ownership_path)? {
        Some(existing) => ensure!(
            existing == source,
            "this archive belongs to a different Codex input directory"
        ),
        None => ensure!(
            fs::read_dir(&output)?.next().transpose()?.is_none(),
            "choose a new empty --data-dir; cass-text will not write into an existing CASS archive"
        ),
    }
    let database_path = output.join("agent_search.db");
    let _lock = acquire_index_run_lock_with_job_kind(
        &output,
        &database_path,
        SearchMaintenanceMode::Index,
        SearchMaintenanceJobKind::LexicalRefresh,
    )?;
    match owner_source(&ownership_path)? {
        Some(existing) => ensure!(
            existing == source,
            "this archive belongs to a different Codex input directory"
        ),
        None => {
            ensure!(
                !database_path.try_exists()?,
                "refusing to claim an existing CASS archive"
            );
            let mut marker = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&ownership_path)?;
            serde_json::to_writer(&mut marker, &source)?;
            marker.flush()?;
            marker.sync_all()?;
        }
    }

    let path = expected_index_dir(&output);
    admit_live_lexical_index_write(&path)?;
    let storage = FrankenStorage::open(&database_path)?;
    let agent_id = storage.ensure_agent(&Agent {
        id: None,
        slug: "codex".into(),
        name: "Codex".into(),
        version: None,
        kind: AgentKind::Cli,
    })?;
    let mut writer = TantivyIndex::open_or_create(&path)?;
    let scan = ScanContext::with_roots(source.clone(), vec![ScanRoot::local(source)], None)
        .without_local_default_stores();
    let sync_receipt_path = data_dir.join(".cass-text-lexical-sync.json");
    let pre_sqlite_convs: i64 = storage.raw().raw().query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0)).unwrap_or(0);
    let pre_sqlite_msgs: i64 = storage.raw().raw().query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)).unwrap_or(0);
    let receipt_matches = fs::read_to_string(&sync_receipt_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .map(|v| {
            v.get("sqlite_conversations").and_then(Value::as_u64) == Some(pre_sqlite_convs as u64)
                && v.get("sqlite_messages").and_then(Value::as_u64) == Some(pre_sqlite_msgs as u64)
        })
        .unwrap_or(false);
    let mut scanned_conversations = 0usize;
    let mut inserted_messages = 0usize;
    let needs_full_lexical_sync = writer.doc_count()? == 0 || !receipt_matches;
    let mut index_dirty = false;
    CodexConnector::new().scan_with_callback(&scan, &mut |normalized| {
        let conversation = map_to_internal(&normalized);
        let workspace = conversation
            .workspace
            .as_deref()
            .map(|path| storage.ensure_workspace(path, None))
            .transpose()?;
        let inserted = storage.insert_conversation_tree_with_analytics(
            agent_id,
            workspace,
            &conversation,
            false,
        )?;
        if inserted.conversation_inserted || inserted.workspace_changed || needs_full_lexical_sync {
            replay_canonical_conversation_for_rebuild(&storage, &mut writer, inserted.conversation_id)?;
            index_dirty = true;
        } else if !inserted.inserted_indices.is_empty() || !inserted.updated_indices.is_empty() {
            replay_canonical_conversation_for_rebuild(&storage, &mut writer, inserted.conversation_id)?;
            index_dirty = true;
        }
        scanned_conversations += 1;
        inserted_messages += inserted.inserted_indices.len();
        Ok(())
    })?;
    if index_dirty {
        writer.commit()?;
    }
    let post_sqlite_convs: i64 = storage.raw().raw().query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0)).unwrap_or(0);
    let post_sqlite_msgs: i64 = storage.raw().raw().query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0)).unwrap_or(0);
    let post_lexical_docs = writer.doc_count().unwrap_or(0);
    let receipt_body = serde_json::to_vec_pretty(&json!({
        "sqlite_conversations": post_sqlite_convs,
        "sqlite_messages": post_sqlite_msgs,
        "lexical_docs": post_lexical_docs
    }))?;
    let receipt_tmp = data_dir.join(".cass-text-lexical-sync.json.tmp");
    {
        let mut f = fs::File::create(&receipt_tmp)?;
        f.write_all(&receipt_body)?;
        f.sync_all()?;
    }
    fs::rename(&receipt_tmp, &sync_receipt_path)?;
    Ok(json!({
        "scanned_conversations": scanned_conversations,
        "inserted_messages": inserted_messages,
        "live_documents": writer.doc_count()?,
    }))
}

fn search(data_dir: &Path, query: &str, limit: u16) -> Result<Value> {
    ensure!(!query.trim().is_empty(), "search needs a word or phrase");
    let archive_lock = fs::File::open(index_run_lock_path(data_dir))?;
    archive_lock
        .try_lock_shared()
        .context("indexing is in progress; retry the search")?;
    let archive = FrankenStorage::open_strict_readonly(&data_dir.join("agent_search.db"))?;
    let reader = open_single_search_reader(&expected_index_dir(data_dir))?;
    let parser = CassQueryParser::new(CASS_SEMANTIC_SCHEMA)?;
    let parsed = parser.parse(query, &CassQueryFilters::default());
    let page = search_paginated(
        &reader,
        &canonical_message_query(parsed.query),
        usize::from(limit),
        0,
        false,
    )?;
    let fields = QuillCassFields::compiled();
    let hits = page
        .hits
        .iter()
        .map(|hit| {
            let id = hit.global_docid;
            let path = stored_text(&reader, fields.source_path, id)?;
            let conversation_id = stored_i64(&reader, fields.conversation_id, id)?;
            let message_index = stored_i64(&reader, fields.msg_idx, id)?;
            let content = match (conversation_id, message_index, path.as_deref()) {
                (Some(conversation_id), Some(message_index), Some(path)) => archive
                    .raw()
                    .query_map_collect(
                        "SELECT substr(m.content, 1, 4096)
                 FROM messages m JOIN conversations c ON c.id = m.conversation_id
                 WHERE c.id = ?1 AND m.idx = ?2 AND c.source_path = ?3 LIMIT 1",
                        &[
                            ParamValue::from(conversation_id),
                            ParamValue::from(message_index),
                            ParamValue::from(path),
                        ],
                        |row| row.get_typed::<String>(0),
                    )?
                    .into_iter()
                    .next(),
                _ => None,
            };
            Ok(json!({
                "score": hit.bm25_score,
                "source_path": path,
                "conversation_id": conversation_id,
                "message_index": message_index,
                "content": content,
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"hits": hits, "live_documents": page.doc_count}))
}

fn main() -> Result<()> {
    let args = Arguments::parse();
    let result = match args.command {
        Command::Index { codex_home } => index(&args.data_dir, &codex_home)?,
        Command::Search { query, limit } => search(&args.data_dir, &query, limit)?,
    };
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}
