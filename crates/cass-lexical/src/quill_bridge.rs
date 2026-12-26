//! Synchronous facade over the async Quill lexical engine.
//!
//! CASS's lexical layer is synchronous because Tantivy is synchronous. Quill is
//! `asupersync`-async. Rather than colour 54k lines of indexer call sites with
//! `async fn`, this module drives each Quill future to completion on the calling
//! thread — the same bridge pattern [`cass_storage::franken_sync`] uses for its
//! synchronous SQLite facade, for the same reason.
//!
//! The runtime lives in a thread-local slot and is *taken out* while a future is
//! being driven, so a reentrant bridge call finds the slot empty and builds a
//! fresh runtime instead of re-entering `block_on` on the same instance.
//! `Runtime::block_on` has no `Send` bound and saves/restores the ambient
//! runtime handle, so nesting inside a consumer's own `block_on` is safe.
//!
//! Every future is created, polled, and dropped entirely within one bridge
//! call, so engine state never crosses a thread boundary between poll steps.

use std::cell::RefCell;
use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use asupersync::runtime::{Runtime, RuntimeBuilder};
use asupersync::Cx;
use frankensearch_quill::cass::{
    CASS_MERGE_COOLDOWN_MS, CASS_MERGE_SEGMENT_THRESHOLD, CassDocument as QuillCassDocument,
    CassDocumentRef, CassMergeStatus,
};
use frankensearch_quill::schema::CASS_SEMANTIC_SCHEMA;
use frankensearch_quill::{
    ConcatMergeError, KeeperError, QuillConfig, QuillIndex, QuillIndexError, QuillSearchIndex,
    SchemaDocument, TermDictionaryError,
};
use rayon::prelude::*;

#[path = "quill_bridge/fuel_errors.rs"]
mod fuel_errors;
mod liveness;
mod merge_plan;
#[cfg(all(test, feature = "index-writer"))]
mod merge_tests;
mod reader;
#[cfg(all(test, feature = "index-writer"))]
mod tests;

use liveness::EngineLivenessProbe;
use merge_plan::{
    MAX_BOUNDED_MERGE_PASSES, SegmentFoldProfile, balanced_segment_subrun, comparable_merge_pair,
    fresh_segment_id, plan_capped_balanced_merge_runs, plan_capped_merge_runs,
};

pub use liveness::EngineHeartbeat;
#[doc(hidden)]
pub use liveness::run_with_liveness_ticks;
pub use merge_plan::{
    CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES_DEFAULT, CASS_LEXICAL_MERGE_MAX_OUTPUT_BYTES_ENV,
    lexical_merge_max_output_bytes,
};
#[cfg(any(test, feature = "test-support"))]
pub use reader::open_cass_reader_with_query_fuel_budget;
pub use reader::{
    CASS_SEGMENT_PRESSURE_FILES, QuillDirectoryFootprint, QuillLexicalDocHit, QuillLexicalPage,
    QuillManifestLiveDocs, QuillManifestSource, canonical_message_query, content_snippet_generator,
    live_segment_count, manifest_live_doc_count, open_cass_reader,
    open_cass_reader_with_glob_expansion_limit, quill_directory_footprint, refresh_reader,
    refresh_reader_or_detect_republish, region_documents_query, search_paginated,
    segment_file_count, session_scope_documents_query, stored_i64, stored_text, stored_u64,
};

/// Filename that marks a directory as a published Quill index.
///
/// Verified empirically rather than assumed: a freshly created CASS index
/// contains exactly `MANIFEST` and `LOCK`. The manifest is the published
/// authority, so its presence is what makes a directory readable.
pub const QUILL_INDEX_MARKER: &str = "MANIFEST";

/// Name that a publish gives the old [`QUILL_INDEX_MARKER`] before it installs
/// the new one.
const QUILL_PREVIOUS_MARKER: &str = "MANIFEST.prev";

/// The manifest that announces the Quill index in `path`, if there is one.
///
/// A publish takes two renames, `MANIFEST` to `MANIFEST.prev` and the new file
/// to `MANIFEST`. In between there is no `MANIFEST`: for a moment while a
/// publish runs, and until the next publish after a crash there. The engine
/// reads and continues that state from `MANIFEST.prev`, so it is an index.
///
/// A `meta.json` marks a Tantivy-era folder, whatever else is in it.
#[must_use]
pub fn published_manifest_path(path: &Path) -> Option<PathBuf> {
    let current = path.join(QUILL_INDEX_MARKER);
    if current.exists() {
        return Some(current);
    }
    let previous = path.join(QUILL_PREVIOUS_MARKER);
    (previous.is_file() && !path.join("meta.json").exists()).then_some(previous)
}

/// Operator override for Quill's deterministic per-query work budget
/// (`QuillConfig::query_fuel_budget`, default 10,000,000 units). The budget is
/// what turns a pathological query into a fast typed refusal instead of an
/// unbounded scan, so raising it is a diagnostic/escape hatch, not a tuning
/// knob; the durable fix for fuel exhaustion is a compacted index (#441).
pub const CASS_QUILL_QUERY_FUEL_BUDGET_ENV: &str = "CASS_QUILL_QUERY_FUEL_BUDGET";

/// Whether `error` is a Quill query-fuel refusal, anywhere in its cause chain.
/// Concrete engine errors take precedence over diagnostic text. Historical
/// flattened bridge errors are accepted only in the engine's diagnostic format,
/// not because a query, context or unrelated failure mentions fuel exhaustion.
#[must_use]
pub fn is_query_fuel_exhausted(error: &anyhow::Error) -> bool {
    fuel_errors::is_exhausted(error)
}

/// Whether `error` is Quill's posting-cursor invariant refusal
/// (`ArgusError::CursorInvariant`), anywhere in its context chain. Unlike a
/// busy or cancelled query, this failure belongs to the published
/// generation: the same query over the same segments fails the same way every
/// time (GH #499: a date-filtered Boolean over a sealed segment that holds
/// tombstones), so callers must not report it as retryable.
#[must_use]
pub fn is_engine_invariant_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .to_string()
            .contains("posting cursor invariant failed")
    })
}

/// Whether `error` is Quill's typed per-leaf glob-expansion refusal
/// (`QuillIndexError::Dictionary(TermDictionaryError::GlobExpansionLimitExceeded)`),
/// anywhere in its cause chain. The engine expands a glob query against each
/// sealed leaf's own term dictionary under [`QuillConfig::glob_expansion_limit`]
/// (default 16,384 matching terms per leaf); a prefix that crosses the cap
/// refuses typed instead of silently under-matching, and the engine's own
/// diagnostic names the pattern that exploded. Callers surface it as a typed
/// refusal naming the term and suggesting a longer prefix — never a silent
/// drop and never a truncated match set.
#[must_use]
pub fn is_glob_expansion_limited(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let Some(engine) = cause.downcast_ref::<QuillIndexError>() else {
            return false;
        };
        matches!(
            engine,
            QuillIndexError::Dictionary(TermDictionaryError::GlobExpansionLimitExceeded { .. })
        )
    })
}

/// Engine configuration every CASS reader and writer opens with.
///
/// Two deliberate departures from `QuillConfig::default()`:
///
/// * `max_visibility_lag_ms` is effectively infinite. Quill's default (1 s)
///   is a cross-process visibility contract: once unpublished changes are a
///   second old, the *next ingest call* seals every shard and publishes a new
///   MANIFEST on its own. CASS never relies on that — every reader opens the
///   snapshot CASS itself publishes through an explicit `commit()`, and the
///   rebuild checkpoint (`.lexical-rebuild-state.json`) is written around that
///   same commit. Letting the engine publish underneath the checkpoint is
///   exactly what #440 reported: an interrupted `--force-rebuild` left a
///   staging MANIFEST several conversations ahead of the durable cursor, so
///   the resumed run re-inserted already-live identities and Quill refused
///   the duplicate. It is also why #441's archives grew hundreds of tiny
///   segments: a seal per shard per second, each in its own sparse docid
///   lease, which the hole-ratio-gated tier merge can never fold. With
///   explicit publication only, a segment is sealed on the accumulation
///   budget or at commit, and the MANIFEST moves only when CASS says so.
/// * `tier_fanout` is effectively infinite, which switches off the engine's
///   own tier merge. That merge runs inside every commit and folds any
///   `tier_fanout` adjacent same-tier segments, and its top tier has no upper
///   bound: eight "large" segments are each wider than the medium boundary
///   (524,288 docids), so their fold spans more than 4,194,304 documents —
///   the per-term posting limit every Quill reader and concat merge enforces
///   (`merge_plan::MAX_FOLD_OUTPUT_DOCS`). On a multi-million-message archive a common
///   token is in more documents than that, so the rebuild's final commit
///   failed with "posting validation limit 4194304 exceeded" (GH #498). The
///   same unbounded fold also bypassed the #456 merge-memory cap. CASS's own
///   planners (`plan_capped_merge_runs`, `plan_capped_balanced_merge_runs`)
///   already own merging after incremental runs and at the end of a rebuild,
///   under both the byte cap and the document bound.
/// * `query_fuel_budget` honours [`CASS_QUILL_QUERY_FUEL_BUDGET_ENV`].
///
/// Everything else keeps the engine default so the on-disk format and the
/// admission semantics stay exactly what the pinned engine documents.
#[must_use]
pub fn cass_quill_config() -> QuillConfig {
    let mut config = QuillConfig {
        max_visibility_lag_ms: u64::MAX,
        tier_fanout: usize::MAX,
        ..QuillConfig::default()
    };
    if let Some(budget) = query_fuel_budget_override(
        dotenvy::var(CASS_QUILL_QUERY_FUEL_BUDGET_ENV)
            .ok()
            .as_deref(),
    ) {
        config.query_fuel_budget = budget;
    }
    config
}

/// Parse the fuel-budget override. Zero, garbage, and absent all mean "keep
/// the engine default" — a zero budget would refuse every query, which is
/// never what an operator setting this variable wants.
fn query_fuel_budget_override(raw: Option<&str>) -> Option<u64> {
    raw.and_then(|value| value.trim().replace('_', "").parse::<u64>().ok())
        .filter(|budget| *budget > 0)
}

thread_local! {
    static DRIVER: RefCell<Option<Runtime>> = const { RefCell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static READER_OPEN_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn reader_open_count() -> u64 {
    READER_OPEN_COUNT.with(std::cell::Cell::get)
}

#[doc(hidden)]
#[cfg(test)]
thread_local! {
    static SERIAL_PROJECTION_FOR_AB: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn set_serial_projection_for_ab(serial: bool) {
    SERIAL_PROJECTION_FOR_AB.with(|flag| flag.set(serial));
}

/// Project a batch onto the CASS schema in input order on the rayon pool.
pub(crate) fn project_cass_documents(documents: &[QuillCassDocument]) -> Vec<SchemaDocument> {
    #[cfg(test)]
    if SERIAL_PROJECTION_FOR_AB.with(std::cell::Cell::get) {
        return documents
            .iter()
            .map(QuillCassDocument::to_schema_document)
            .collect();
    }
    documents
        .par_iter()
        .map(QuillCassDocument::to_schema_document)
        .collect()
}

/// [`project_cass_documents`] for borrowed documents; avoids double materialization.
pub(crate) fn project_cass_document_refs(documents: &[CassDocumentRef<'_>]) -> Vec<SchemaDocument> {
    #[cfg(test)]
    if SERIAL_PROJECTION_FOR_AB.with(std::cell::Cell::get) {
        let owned: Vec<QuillCassDocument> = documents.iter().map(owned_cass_document).collect();
        return project_cass_documents(&owned);
    }
    documents
        .par_iter()
        .map(|document| owned_cass_document(document).to_schema_document())
        .collect()
}

fn owned_cass_document(document: &CassDocumentRef<'_>) -> QuillCassDocument {
    QuillCassDocument {
        agent: document.agent.to_owned(),
        workspace: document.workspace.map(str::to_owned),
        workspace_original: document.workspace_original.map(str::to_owned),
        source_path: document.source_path.to_owned(),
        msg_idx: document.msg_idx,
        created_at: document.created_at,
        title: document.title.map(str::to_owned),
        content: document.content.to_owned(),
        source_id: document.source_id.to_owned(),
        origin_kind: document.origin_kind.to_owned(),
        origin_host: document.origin_host.map(str::to_owned),
        conversation_id: document.conversation_id,
    }
}

pub fn shutdown_driver() -> bool {
    DRIVER
        .with(|slot| slot.borrow_mut().take())
        .is_none_or(|runtime| runtime.shutdown_timeout(std::time::Duration::from_secs(30)))
}

/// Shut down synchronous bridge runtimes cached on the calling thread.
///
/// The CLI and viewer bridge call this after their command future completes
/// so Windows tears down the runtimes before the CRT starts destroying
/// thread-local storage.
#[doc(hidden)]
pub fn shutdown_thread_local_bridge_runtimes() -> bool {
    let quill_shutdown = shutdown_driver();
    // SQLite connectors cache a separate runtime inside FAD. Drop it before
    // Windows process teardown terminates its worker threads (GH #519).
    // Evaluate every shutdown before combining results: a timeout in one
    // bridge must not leave another runtime cached until process exit.
    let fad_shutdown = franken_agent_sqlite::shutdown_driver();
    quill_shutdown && fad_shutdown
}

/// Drive one Quill future to completion on the calling thread.
///
/// The closure receives the [`Cx`] installed by this call's runtime boundary.
/// Never mint a context with test-only constructors: those bypass the runtime's
/// capability mask and cancellation ownership.
fn drive<T, F>(call: impl FnOnce(Cx) -> F) -> T
where
    F: Future<Output = T>,
{
    let runtime = DRIVER
        .with(|slot| slot.borrow_mut().take())
        .unwrap_or_else(|| {
            RuntimeBuilder::current_thread()
                .build()
                .expect("failed to build Quill sync-bridge runtime")
        });
    // Restore the runtime on the way out even if the driven future panics.
    //
    // The slot is TAKEN for the duration of the call so a reentrant bridge call
    // finds it empty and builds its own runtime instead of re-entering
    // `block_on` on this one. That take must be paired with a put-back on every
    // exit path: with a plain sequential restore, a panic escaping `block_on`
    // would unwind past it and leave the slot permanently empty, so every later
    // call on this thread would build a fresh runtime. Not a correctness bug —
    // a fresh runtime is always valid — but it silently converts a cached
    // runtime into a per-call allocation for the rest of the thread's life.
    struct RestoreOnDrop(Option<Runtime>);
    impl Drop for RestoreOnDrop {
        fn drop(&mut self) {
            if let Some(runtime) = self.0.take() {
                DRIVER.with(|slot| {
                    let mut slot = slot.borrow_mut();
                    // Only reclaim the slot if it is still empty: a reentrant
                    // call may have built and parked its own runtime while this
                    // one was driving, and clobbering it would drop a live
                    // runtime that an outer frame is still using.
                    if slot.is_none() {
                        *slot = Some(runtime);
                    }
                });
            }
        }
    }

    // The guard OWNS the runtime across the call, so an unwind runs its Drop
    // with the runtime still in hand. Setting the guard after `block_on`
    // returns would be pointless: a panic unwinds before that assignment and
    // drops the runtime instead of parking it.
    let guard = RestoreOnDrop(Some(runtime));
    let output = guard
        .0
        .as_ref()
        .expect("sync-bridge runtime is present for the duration of the call")
        .block_on(async {
            let cx = Cx::current().expect("Quill bridge runtime installs a request context");
            call(cx).await
        });
    drop(guard);
    output
}

/// Field handles for the compiled CASS schema.
///
/// The Tantivy incumbent resolved these from a runtime schema read, because a
/// Tantivy `Field` is an opaque handle minted when the schema is built. Quill
/// field ordinals are fixed by the compiled `CASS_SEMANTIC_SCHEMA`, so this is
/// a constant table rather than a lookup — there is no failure mode where a
/// field is missing, and `conversation_id` is no longer `Option` because the
/// compiled schema always carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuillCassFields {
    pub agent: u16,
    pub workspace: u16,
    pub workspace_original: u16,
    pub source_path: u16,
    pub msg_idx: u16,
    pub created_at: u16,
    pub title: u16,
    pub content: u16,
    pub title_prefix: u16,
    pub content_prefix: u16,
    pub preview: u16,
    pub source_id: u16,
    pub origin_kind: u16,
    pub origin_host: u16,
    pub conversation_id: u16,
}

impl QuillCassFields {
    /// The pinned ordinals of the compiled CASS schema.
    #[must_use]
    pub const fn compiled() -> Self {
        use frankensearch_quill::cass::field;
        Self {
            agent: field::AGENT,
            workspace: field::WORKSPACE,
            workspace_original: field::WORKSPACE_ORIGINAL,
            source_path: field::SOURCE_PATH,
            msg_idx: field::MSG_IDX,
            created_at: field::CREATED_AT,
            title: field::TITLE,
            content: field::CONTENT,
            title_prefix: field::TITLE_PREFIX,
            content_prefix: field::CONTENT_PREFIX,
            preview: field::PREVIEW,
            source_id: field::SOURCE_ID,
            origin_kind: field::ORIGIN_KIND,
            origin_host: field::ORIGIN_HOST,
            conversation_id: field::CONVERSATION_ID,
        }
    }
}

impl Default for QuillCassFields {
    fn default() -> Self {
        Self::compiled()
    }
}

/// A Quill-backed CASS lexical index with a synchronous API.
///
/// Mirrors the surface `CassTantivyIndex` exposed so the calling layer keeps its
/// existing shape across the engine swap.
pub struct QuillCassIndex {
    index: Option<QuillIndex>,
    config: QuillConfig,
    directory: PathBuf,
    /// Epoch milliseconds of the last compaction, 0 when never compacted.
    last_merge_ts: i64,
    /// GH #446: liveness sink for the stall watchdog. `None` outside an
    /// indexing run (searches, tests, tools) — no thread, no ticks.
    liveness: Option<EngineLivenessProbe>,
}

impl QuillCassIndex {
    /// Open an existing CASS-schema index, creating it when absent.
    ///
    /// # Errors
    ///
    /// Returns an error when the directory cannot be created or the index
    /// cannot be opened under the CASS schema.
    pub fn open_or_create(path: &Path) -> Result<Self> {
        Self::open_or_create_with_config(path, &cass_quill_config())
    }

    pub fn open_existing(path: &Path) -> Result<Self> {
        Self::open_with_config(path, &cass_quill_config(), false)
    }

    /// [`Self::open_or_create`] under an explicit engine configuration; tests
    /// use it to isolate one knob against the engine's own behaviour.
    fn open_or_create_with_config(path: &Path, config: &QuillConfig) -> Result<Self> {
        Self::open_with_config(path, config, true)
    }

    fn open_with_config(path: &Path, config: &QuillConfig, create: bool) -> Result<Self> {
        if create {
            std::fs::create_dir_all(path)?;
        }
        let directory = path.to_path_buf();
        // Create ONLY when the directory holds no published manifest.
        //
        // The obvious spelling — try `open_with_schema`, fall back to
        // `create_with_schema` on any error — is wrong: it converts every open
        // failure into "make a new index", so a corrupt manifest, a permission
        // error, or a schema mismatch would all silently produce an empty index
        // in place of the real one. Deciding on the marker's presence keeps
        // "absent" separate from "broken", and lets a genuine open failure
        // propagate.
        //
        // `create_with_schema` is create-or-open-compatible, so two processes
        // racing on a fresh directory both end up with the same index rather
        // than one failing.
        let index_exists = !create || published_manifest_path(path).is_some();
        let index = drive(|cx| {
            let directory = directory.clone();
            let config = config.clone();
            async move {
                if index_exists {
                    QuillIndex::open_with_schema(&cx, directory, CASS_SEMANTIC_SCHEMA, config).await
                } else {
                    QuillIndex::create_with_schema(&cx, directory, CASS_SEMANTIC_SCHEMA, config)
                        .await
                }
            }
        })
        .map_err(|error| {
            anyhow!(
                "{} Quill CASS index at {}: {error}",
                if index_exists { "opening" } else { "creating" },
                path.display()
            )
        })?;
        let mut index = Self {
            index: Some(index),
            config: config.clone(),
            directory: path.to_path_buf(),
            last_merge_ts: 0,
            liveness: None,
        };
        // A freshly created index has a writer but no published manifest, so
        // nothing on disk yet announces it as an index and no reader can open
        // it. Publish the empty snapshot immediately: a caller that indexes
        // zero documents (an empty corpus, or a rebuild that finds nothing)
        // must still leave behind a readable, contract-valid index rather than
        // a directory that later reads as "no index here".
        if !index_exists {
            index.commit()?;
        }
        Ok(index)
    }

    fn index(&self) -> Result<&QuillIndex> {
        self.index.as_ref().ok_or_else(|| {
            anyhow!(
                "Quill CASS writer at {} is closed after a failed reopen; open a new handle",
                self.directory.display()
            )
        })
    }

    /// GH #446: install (or, with `None`, remove) the liveness callback the
    /// sink invokes from real engine work — see `EngineLivenessProbe`.
    /// The indexer passes `IndexingProgress::tick_activity`.
    pub fn set_heartbeat(&mut self, heartbeat: Option<EngineHeartbeat>) {
        self.liveness = heartbeat
            .map(|heartbeat| EngineLivenessProbe::spawn(vec![self.directory.clone()], heartbeat));
    }

    fn tick_heartbeat(&self) {
        if let Some(liveness) = &self.liveness {
            (liveness.heartbeat)();
        }
    }

    /// Run one opaque engine call (commit / merge / compact / accumulate)
    /// with the liveness sampler armed for its duration.
    fn with_engine_liveness<T>(&self, op: impl FnOnce() -> T) -> T {
        match &self.liveness {
            Some(liveness) => liveness.during(op),
            None => op(),
        }
    }

    /// Index one batch of CASS documents.
    ///
    /// # Errors
    ///
    /// Returns an error when admission or accumulation refuses the batch.
    pub fn add_cass_documents(&mut self, documents: &[QuillCassDocument]) -> Result<()> {
        if documents.is_empty() {
            return Ok(());
        }
        self.index_projected_documents(&project_cass_documents(documents))
    }

    fn index_projected_documents(&mut self, projected: &[SchemaDocument]) -> Result<()> {
        let index = self.index()?;
        self.with_engine_liveness(|| {
            drive(|cx| async move { index.index_schema_documents(&cx, projected).await })
        })
        .map_err(|error| {
            let diagnostic = format!("indexing CASS documents into Quill: {error}");
            anyhow::Error::new(error).context(diagnostic)
        })?;
        self.tick_heartbeat();
        Ok(())
    }

    /// Upsert one batch of CASS documents under their stable identities
    /// (source id + source path + canonical conversation id + message idx).
    ///
    /// Unlike [`Self::add_cass_documents`], a document whose identity is
    /// already live REPLACES it instead of appending a duplicate — the
    /// primitive the qhiv2 / gh#382 targeted partial-prefix reconcile needs:
    /// retrying the same source set converges to exactly one live document
    /// per identity.
    ///
    /// # Errors
    ///
    /// Returns an error when admission, identity resolution, or accumulation
    /// refuses the batch.
    pub fn upsert_cass_documents(&mut self, documents: &[QuillCassDocument]) -> Result<()> {
        if documents.is_empty() {
            return Ok(());
        }
        self.upsert_projected_documents(&project_cass_documents(documents))
    }

    fn upsert_projected_documents(&mut self, projected: &[SchemaDocument]) -> Result<()> {
        let index = self.index()?;
        self.with_engine_liveness(|| {
            drive(|cx| async move { index.upsert_schema_documents(&cx, projected).await })
        })
        .map_err(|error| {
            let diagnostic = format!("upserting CASS documents into Quill: {error}");
            anyhow::Error::new(error).context(diagnostic)
        })?;
        self.tick_heartbeat();
        Ok(())
    }

    /// Remove a bounded batch of stable CASS identities. Quill requires a
    /// committed writer for deletion, so publish any pending plain additions
    /// first. The removal publishes its own successor; these two publications
    /// are not one atomic whole-conversation replacement.
    pub fn delete_cass_document_ids(&mut self, document_ids: &[String]) -> Result<()> {
        if document_ids.is_empty() {
            return Ok(());
        }
        self.commit()?;
        let ids: Vec<&str> = document_ids.iter().map(String::as_str).collect();
        let index = self.index()?;
        self.with_engine_liveness(|| {
            drive(|cx| {
                let ids = &ids;
                async move { index.delete_documents(&cx, ids).await }
            })
        })
        .map_err(|error| anyhow!("removing revised CASS documents from Quill: {error}"))?;
        self.tick_heartbeat();
        Ok(())
    }

    /// Publish everything staged since the last commit.
    ///
    /// # Errors
    ///
    /// Returns an error when publication fails.
    pub fn commit(&mut self) -> Result<()> {
        let index = self.index()?;
        self.with_engine_liveness(|| drive(|cx| async move { index.commit(&cx).await }))
            .map(|_| ())
            .map_err(|error| anyhow!("committing the Quill CASS index: {error}"))?;
        self.tick_heartbeat();
        Ok(())
    }

    /// Delete every live document and publish the empty successor.
    ///
    /// # Errors
    ///
    /// Returns an error when the successor cannot be published.
    pub fn delete_all(&mut self) -> Result<()> {
        let index = self.index()?;
        drive(|cx| async move { index.delete_all(&cx).await })
            .map_err(|error| anyhow!("clearing the Quill CASS index: {error}"))
    }

    /// Open a read handle on the published snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when the published snapshot cannot be opened.
    pub fn reader(&self) -> Result<QuillSearchIndex> {
        #[cfg(any(test, feature = "test-support"))]
        READER_OPEN_COUNT.with(|count| count.set(count.get() + 1));
        let reader = self
            .with_engine_liveness(|| {
                drive(|cx| {
                    let directory = self.directory.clone();
                    async move {
                        QuillSearchIndex::open_with_schema(
                            &cx,
                            directory,
                            CASS_SEMANTIC_SCHEMA,
                            cass_quill_config(),
                        )
                        .await
                    }
                })
            })
            .map_err(|error| anyhow!("opening the Quill CASS reader: {error}"))?;
        self.tick_heartbeat();
        Ok(reader)
    }

    /// Live document count in the published snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when publication authority cannot prove the snapshot
    /// readable.
    pub fn doc_count(&self) -> Result<u64> {
        // The writer verified its published snapshot when it opened or
        // committed it. A new reader would hash every segment again, which
        // is a full read of the lexical index per call. Reopen only when the
        // engine says publication may have moved past this writer's view.
        match self.index()?.doc_count() {
            Ok(count) => Ok(count),
            Err(error) => {
                tracing::debug!(
                    target: "coding_agent_search::search::quill_bridge",
                    error = %error,
                    path = %self.directory.display(),
                    "writer snapshot cannot vouch for the published count; reopening a reader"
                );
                Ok(self.reader()?.doc_count()?)
            }
        }
    }

    /// Durable directory backing this index.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.directory
    }

    /// Whether compaction is currently wanted, and why.
    #[must_use]
    pub fn merge_status(&self, segment_count: usize, now_ms: i64) -> CassMergeStatus {
        CassMergeStatus {
            segment_count,
            last_merge_ts: self.last_merge_ts,
            ms_since_last_merge: if self.last_merge_ts > 0 {
                now_ms - self.last_merge_ts
            } else {
                -1
            },
            merge_threshold: CASS_MERGE_SEGMENT_THRESHOLD,
            cooldown_ms: CASS_MERGE_COOLDOWN_MS,
        }
    }

    /// Record that a compaction completed at `now_ms`.
    pub fn note_merged(&mut self, now_ms: i64) {
        self.last_merge_ts = now_ms;
    }

    /// Index one batch of borrowed CASS documents.
    ///
    /// Quill's ingest owns its column values, so the borrowed form is
    /// materialized here. This keeps the caller's streaming shape — it never
    /// has to clone message bodies just to hold a batch — while paying the
    /// copy once, at the engine boundary.
    ///
    /// # Errors
    ///
    /// Returns an error when admission or accumulation refuses the batch.
    pub fn add_cass_document_refs(
        &mut self,
        documents: &[frankensearch_quill::cass::CassDocumentRef<'_>],
    ) -> Result<()> {
        if documents.is_empty() {
            return Ok(());
        }
        self.index_projected_documents(&project_cass_document_refs(documents))
    }

    /// Upsert one batch of borrowed CASS documents under their stable
    /// identities (see [`Self::upsert_cass_documents`]).
    ///
    /// # Errors
    ///
    /// Returns an error when admission, identity resolution, or accumulation
    /// refuses the batch.
    pub fn upsert_cass_document_refs(
        &mut self,
        documents: &[frankensearch_quill::cass::CassDocumentRef<'_>],
    ) -> Result<()> {
        if documents.is_empty() {
            return Ok(());
        }
        self.upsert_projected_documents(&project_cass_document_refs(documents))
    }

    /// Live segment count in the published snapshot.
    ///
    /// Returns 0 when nothing is published yet, which is what the caller's
    /// merge policy treats as "nothing to merge".
    #[must_use]
    pub fn segment_count(&self) -> usize {
        self.reader()
            .ok()
            .and_then(|reader| reader.segment_count().ok())
            .unwrap_or(0)
    }

    /// Compact when the segment count and cooldown say it is worth doing.
    ///
    /// Runs the bounded policy in `plan_capped_balanced_merge_runs`: a
    /// balanced run of adjacent *small* segments is folded into one, so an
    /// append-only archive keeps large segments plus geometric tail tiers
    /// instead of accumulating a segment per session (#441) or rewriting the
    /// same large tail after each tiny append (#479). Comparable adjacent
    /// pairs may also fold; every nonempty output grows its largest input by
    /// at least half its live-document count.
    /// Tombstone-density compaction runs afterwards so replaced/deleted rows
    /// are reclaimed on the same cadence.
    ///
    /// Returns whether any merge or compaction actually ran.
    ///
    /// # Errors
    ///
    /// Returns an error when a merge or compaction itself fails.
    pub fn optimize_if_idle(&mut self, now_ms: i64) -> Result<bool> {
        let segments = self.segment_count();
        if !self.merge_status(segments, now_ms).should_merge() {
            return Ok(false);
        }
        let merged = self.merge_small_segment_runs()?;
        let compacted = self.compact_tombstones()?;
        if merged || compacted {
            self.note_merged(now_ms);
        }
        Ok(merged || compacted)
    }

    /// At most one bounded merge, for use while a streaming ingest is running.
    ///
    /// Every concat merge is a publish, and every publish re-verifies each
    /// live segment's bytes, so [`Self::optimize_if_idle`] — which folds every
    /// planned run and then compacts — costs one full verification per run.
    /// Run mid-ingest on a multi-gigabyte generation, that loop held the
    /// consumer for more than ten minutes. This folds only the planned run
    /// that removes the most segments (normally the tail the run's own
    /// commits left), under the same threshold and cooldown, and leaves the
    /// rest to the post-run fold.
    ///
    /// Returns whether a merge ran.
    ///
    /// # Errors
    ///
    /// Returns an error when the merge itself fails.
    pub fn fold_largest_small_run(&mut self, now_ms: i64) -> Result<bool> {
        let segments = self.segment_count();
        if !self.merge_status(segments, now_ms).should_merge() {
            return Ok(false);
        }
        let profile = self.published_segment_profile()?;
        let fold_profile = self.published_segment_fold_profile()?;
        let Some(run) = plan_capped_balanced_merge_runs(
            &profile,
            &fold_profile,
            lexical_merge_max_output_bytes(),
        )
        .into_iter()
        .max_by_key(Vec::len) else {
            return Ok(false);
        };
        let merged = self.concat_merge_run(&run, 1)?;
        if merged {
            self.note_merged(now_ms);
        }
        Ok(merged)
    }

    /// Fold the published segments into as few as the merge-output byte cap
    /// allows, regardless of the idle policy, then reclaim tombstones.
    ///
    /// This is the end-of-rebuild step: a from-scratch build seals one segment
    /// per ingest shard per accumulation budget, and the query planner's
    /// per-segment dictionary probes make segment count the dominant query
    /// cost (#441), so a freshly published generation should start small.
    ///
    /// It used to fold everything into ONE segment. The engine assembles a
    /// concat-merge output as a single in-memory buffer sized to the finished
    /// file and re-verifies it in place before writing, so that fold held the
    /// entire lexical generation in anonymous memory at once — the
    /// publish-tail RSS spike of GH #456 (36 GB on a 1.1M-message archive),
    /// and the 6.75 GB single segment of GH #453. The runs are now planned
    /// under [`lexical_merge_max_output_bytes`], which bounds the peak merge
    /// allocation by the cap and the generation by roughly
    /// `index_bytes / cap` segments — a handful, not the hundreds #441 was
    /// about. Each run also holds at most `merge_plan::MAX_FOLD_OUTPUT_DOCS` documents,
    /// so a multi-million-message archive folds into several segments rather
    /// than one whose common-token posting lists no reader could open (#498).
    ///
    /// # Errors
    ///
    /// Returns an error when the merge or compaction fails. Requires a fully
    /// committed index (call [`Self::commit`] first).
    pub fn force_merge(&mut self) -> Result<()> {
        self.force_merge_with_output_cap(lexical_merge_max_output_bytes())
    }

    /// [`Self::force_merge`] with an explicit merge-output byte cap.
    ///
    /// # Errors
    ///
    /// Returns an error when the merge or compaction fails.
    pub fn force_merge_with_output_cap(&mut self, max_output_bytes: u64) -> Result<()> {
        let runs =
            plan_capped_merge_runs(&self.published_segment_fold_profile()?, max_output_bytes);
        for run in runs {
            self.concat_merge_run(&run, usize::MAX)?;
        }
        self.compact_tombstones()?;
        Ok(())
    }

    /// Fold consecutive small segments under the configured output cap without
    /// tombstone compaction, before a bulk region upsert or delete.
    ///
    /// # Errors
    ///
    /// Returns an error when the committed snapshot or a concat merge fails.
    pub fn fold_segments_without_compaction(&mut self) -> Result<()> {
        let runs = plan_capped_merge_runs(
            &self.published_segment_fold_profile()?,
            lexical_merge_max_output_bytes(),
        );
        for run in runs {
            self.concat_merge_run(&run, usize::MAX)?;
        }
        Ok(())
    }

    /// The fold profile of every published segment, in manifest (docid)
    /// order: what the merge-output cap plans against.
    fn published_segment_fold_profile(&self) -> Result<Vec<SegmentFoldProfile>> {
        let snapshot = self
            .index()?
            .snapshot()
            .map_err(|error| anyhow!("reading the Quill CASS manifest: {error}"))?;
        Ok(snapshot
            .segments()
            .iter()
            .map(|segment| {
                let manifest = segment.manifest();
                SegmentFoldProfile {
                    segment_id: manifest.segment_id,
                    file_len: manifest.file_len,
                    docid_lo: manifest.docid_lo,
                    docid_hi: manifest.docid_hi,
                    doc_count: u64::from(manifest.doc_count),
                }
            })
            .collect())
    }

    /// `(segment_id, live_doc_count)` for every published segment, in manifest
    /// (docid) order — the order [`QuillIndex::concat_merge`] requires a source
    /// run to be consecutive in.
    fn published_segment_profile(&self) -> Result<Vec<(u64, u64)>> {
        let snapshot = self
            .index()?
            .snapshot()
            .map_err(|error| anyhow!("reading the Quill CASS manifest: {error}"))?;
        Ok(snapshot
            .segments()
            .iter()
            .map(|segment| {
                (
                    segment.manifest().segment_id,
                    u64::from(segment.manifest().live_doc_count()),
                )
            })
            .collect())
    }

    /// Apply [`plan_capped_balanced_merge_runs`] until it has nothing left to fold.
    /// Returns whether at least one merge ran.
    ///
    /// GH #456: the document-tiered run is split under the merge-output byte
    /// cap before it is folded, for the same reason as [`Self::force_merge`]:
    /// a fragmented generation whose segments are all "small" by document
    /// share is one run covering the whole index, and folding it at once
    /// materialises the whole index in memory during an ordinary
    /// `cass index`. A pass that can fold nothing under the cap ends the loop.
    fn merge_small_segment_runs(&mut self) -> Result<bool> {
        let max_output_bytes = lexical_merge_max_output_bytes();
        let mut merged_any = false;
        // Each productive iteration strictly reduces the segment count, so
        // this loop is bounded by the initial count; the cap is a
        // belt-and-braces guard.
        for _ in 0..MAX_BOUNDED_MERGE_PASSES {
            let profile = self.published_segment_profile()?;
            let fold_profile = self.published_segment_fold_profile()?;
            let sub_runs =
                plan_capped_balanced_merge_runs(&profile, &fold_profile, max_output_bytes);
            if sub_runs.is_empty() {
                break;
            }
            let mut merged_this_pass = false;
            for sub_run in sub_runs {
                merged_this_pass |= self.concat_merge_run(&sub_run, usize::MAX)?;
            }
            if !merged_this_pass {
                break;
            }
            merged_any = true;
        }
        Ok(merged_any)
    }

    /// Q1-preserving concat merge of one consecutive manifest run into a
    /// fresh segment. The output id is random and collision-checked against
    /// the live manifest, matching the engine's own id discipline.
    fn concat_merge_run(&mut self, source_segment_ids: &[u64], limit: usize) -> Result<bool> {
        let output_segment_id = fresh_segment_id(&self.published_segment_profile()?);
        let created_unix_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        if self.concat_merge_planned(source_segment_ids, output_segment_id, created_unix_s)? {
            return Ok(true);
        }
        self.fold_smaller_runs(
            source_segment_ids,
            created_unix_s,
            FoldRetry::Incremental { limit },
        )
    }

    /// Bisect only a run refused by the engine's pre-publication size check.
    /// Each candidate is an uninterrupted slice of the original MANIFEST.
    /// An unrepresentable pair stays live as two independently readable segments.
    fn fold_smaller_runs(
        &mut self,
        ids: &[u64],
        created_unix_s: i64,
        retry: FoldRetry,
    ) -> Result<bool> {
        if ids.len() <= 2 {
            return Ok(false);
        }
        let profile = self.published_segment_profile()?;
        let sources = profile
            .iter()
            .position(|&(id, _)| id == ids[0])
            .and_then(|start| profile[start..].get(..ids.len()))
            .filter(|sources| sources.iter().map(|&(id, _)| id).eq(ids.iter().copied()))
            .context("refused Quill CASS merge sources are no longer consecutive")?;
        let mut taken = profile.clone();
        let (left, right) = sources.split_at(sources.len().div_ceil(2));
        let mut pending = vec![right, left];
        let mut published = 0;
        while let Some(mut part) = pending.pop() {
            if part.len() < 2 {
                continue;
            }
            if let FoldRetry::Incremental { .. } = retry {
                if let Some((offset, len)) = balanced_segment_subrun(part) {
                    part = &part[offset..offset + len];
                } else if part.len() != 2 || !comparable_merge_pair(part[0].1, part[1].1) {
                    continue;
                }
            }
            let output_segment_id = fresh_segment_id(&taken);
            let child_ids: Vec<u64> = part.iter().map(|&(id, _)| id).collect();
            if self.concat_merge_planned(&child_ids, output_segment_id, created_unix_s)? {
                taken.push((output_segment_id, 0));
                published += 1;
                if matches!(retry, FoldRetry::Incremental { limit } if published >= limit) {
                    break;
                }
            } else if part.len() > 2 {
                let (left, right) = part.split_at(part.len().div_ceil(2));
                pending.extend([right, left]);
            }
        }
        Ok(published > 0)
    }

    /// Return false only for a typed, pre-publication output-layout refusal.
    fn concat_merge_planned(
        &mut self,
        source_segment_ids: &[u64],
        output_segment_id: u64,
        created_unix_s: i64,
    ) -> Result<bool> {
        let index = self.index()?;
        let outcome = self.with_engine_liveness(|| {
            drive(|cx| async move {
                index
                    .concat_merge(&cx, source_segment_ids, output_segment_id, created_unix_s)
                    .await
            })
        });
        match outcome {
            Ok(_) => {
                self.tick_heartbeat();
                Ok(true)
            }
            Err(QuillIndexError::Keeper(KeeperError::ConcatMerge {
                source: ConcatMergeError::ArithmeticOverflow { .. },
            })) => Ok(false),
            Err(error) => Err(anyhow!(
                "concat-merging {} Quill CASS segments: {error}",
                source_segment_ids.len()
            )),
        }
    }

    /// Density-driven tombstone compaction; a no-op on an append-only index.
    fn compact_tombstones(&mut self) -> Result<bool> {
        let index = self.index()?;
        let changed = self
            .with_engine_liveness(|| {
                drive(|cx| async move {
                    index
                        .compact(&cx, frankensearch_quill::CompactionPolicy::default())
                        .await
                })
            })
            .map(|report| report.changed())
            .map_err(|error| anyhow!("compacting the Quill CASS index: {error}"))?;
        if changed {
            // The pinned Quill writer restores max(seal_seq), rather than
            // max(seal_seq) + 1, after compaction. Reopening derives the next
            // sequence correctly while retaining the exact original config.
            self.reopen_after_compaction()?;
        }
        self.tick_heartbeat();
        Ok(changed)
    }

    fn reopen_after_compaction(&mut self) -> Result<()> {
        // Release the writer lock before reopening. On failure leave a closed
        // handle that returns errors, never an expect() panic or a stale writer.
        drop(self.index.take());
        let directory = self.directory.clone();
        let config = self.config.clone();
        let reopened = self
            .with_engine_liveness(|| {
                drive(|cx| async move {
                    QuillIndex::open_with_schema(&cx, directory, CASS_SEMANTIC_SCHEMA, config).await
                })
            })
            .map_err(|error| {
                anyhow!(
                    "reopening Quill CASS index at {} after compaction: {error}",
                    self.directory.display()
                )
            })?;
        self.index = Some(reopened);
        Ok(())
    }

    /// Move aside a MANIFEST proposal that an interrupted commit left behind.
    ///
    /// Quill writes `.tmp-manifest-{next}` before it claims that generation.
    /// Opening a writer retires a claimed leftover. One without a claim stays,
    /// and because a proposal carries its publish time, every new commit to the
    /// generation differs from it and fails until Quill's sweep collects it.
    /// Call this under the index's exclusive lock before the writer's first commit.
    pub fn retire_unclaimed_manifest(&self) -> Result<()> {
        let is_file = |path: &Path| match std::fs::symlink_metadata(path) {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).with_context(|| format!("checking {}", path.display())),
        };
        let generation = self
            .index()?
            .snapshot()
            .map_err(|error| anyhow!("reading the Quill CASS manifest: {error}"))?
            .loaded_manifest()
            .manifest
            .generation;
        let Some(next) = generation.checked_add(1) else {
            return Ok(());
        };
        if is_file(&self.directory.join(format!("gen-{next}.claim")))? {
            return Ok(());
        }
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        for suffix in [".fec", ""] {
            let proposal = self.directory.join(format!(".tmp-manifest-{next}{suffix}"));
            if !is_file(&proposal)? {
                continue;
            }
            let retired = self.directory.join(format!(
                ".tmp-abandoned-manifest-{next}-{nonce:016x}{suffix}"
            ));
            std::fs::rename(&proposal, &retired).with_context(|| {
                format!(
                    "moving the interrupted commit's {} aside",
                    proposal.display()
                )
            })?;
            tracing::warn!(
                path = %retired.display(),
                "moved an interrupted commit's unclaimed manifest aside"
            );
        }
        Ok(())
    }

    /// Bulk-load merge policy hook.
    ///
    /// Tantivy needed its merge policy relaxed during a bulk load so the writer
    /// did not merge continuously while ingesting. Quill seals segments on
    /// budget and lease boundaries and compacts only when asked, so there is no
    /// equivalent knob and nothing to relax. Retained as a no-op so the
    /// caller's bulk-load sequence keeps its shape.
    pub const fn configure_bulk_load_merge_policy(&self) {}
}

impl cass_viewer_extensions::viewer_extensions::search_regions::RegionDocSink for QuillCassIndex {
    fn upsert_cass_documents(&mut self, documents: &[QuillCassDocument]) -> Result<()> {
        Self::upsert_cass_documents(self, documents)
    }
}

#[cfg(all(test, feature = "index-writer"))]
mod region_convergence_tests {
    use anyhow::Result;

    use cass_storage::franken_sync::compat::{ParamValue, RowExt};
    use cass_model::model::types::{Agent, AgentKind};
    use cass_storage::storage::sqlite::FrankenStorage;
    use cass_viewer_extensions::viewer_extensions::facts::FactsDb;
    use cass_viewer_extensions::viewer_extensions::search_regions::REGION_DOC_BASE;

    fn fixture() -> (tempfile::TempDir, FrankenStorage) {
        let temp = tempfile::tempdir().expect("tempdir");
        let storage =
            FrankenStorage::open(&temp.path().join("archive.db")).expect("canonical schema");
        cass_viewer_extensions::viewer_extensions::schema::ensure_schema(storage.raw()).expect("extension schema");
        (temp, storage)
    }

    fn agent_id(storage: &FrankenStorage) -> i64 {
        storage
            .ensure_agent(&Agent {
                id: None,
                slug: "codex".into(),
                name: "Codex".into(),
                version: None,
                kind: AgentKind::Cli,
            })
            .expect("agent")
    }

    fn insert_conversation(db: &impl FactsDb, id: i64, agent: i64) {
        db.facts_execute(
            "INSERT INTO conversations (id, agent_id, source_path) VALUES (?1, ?2, ?3)",
            &[
                ParamValue::from(id),
                ParamValue::from(agent),
                ParamValue::from(format!("/fixture/{id}.jsonl")),
            ],
        )
        .expect("conversation");
    }

    fn insert_marks(db: &impl FactsDb, conversation_id: i64, pending_doc_deletes: &str) {
        db.facts_execute(
            "INSERT INTO viewer_search_region_marks \
             (conversation_id, region_version, pending_doc_deletes) VALUES (?1, 1, ?2)",
            &[
                ParamValue::from(conversation_id),
                ParamValue::from(pending_doc_deletes),
            ],
        )
        .expect("marks");
    }

    fn insert_region(
        db: &impl FactsDb,
        conversation_id: i64,
        ordinal: i64,
        quill_idx: i64,
        indexed_text: Option<&str>,
    ) {
        db.facts_execute(
            "INSERT INTO viewer_search_regions \
             (conversation_id, region_ordinal, region_key, scope, quill_idx, indexed_text) \
             VALUES (?1, ?2, ?3, 'block', ?4, ?5)",
            &[
                ParamValue::from(conversation_id),
                ParamValue::from(ordinal),
                ParamValue::from(format!("region-{conversation_id}-{ordinal}")),
                ParamValue::from(quill_idx),
                ParamValue::from(indexed_text),
            ],
        )
        .expect("region");
    }

    fn base(offset: i64) -> i64 {
        REGION_DOC_BASE as i64 + offset
    }

    /// per session published one segment per session and validated every
    /// segment each time: quadratic, hours on a real archive. The converge
    /// must batch sessions, and the replacement must still leave exactly one
    /// live document per identity.
    #[test]
    fn converge_all_onto_a_committed_candidate_publishes_per_batch_not_per_session() -> Result<()> {
        let (temp, storage) = fixture();
        let db = storage.raw();
        let agent = agent_id(&storage);
        let sessions = 6_i64;
        for id in 1..=sessions {
            insert_conversation(db, id, agent);
            insert_marks(db, id, "[]");
            insert_region(db, id, 0, base(0), Some("first region"));
            insert_region(db, id, 1, base(1), Some("second region"));
        }
        let index_path = temp.path().join("index");
        let mut index = crate::index_writer::TantivyIndex::open_or_create(&index_path)?;
        // Stage 1: each conversation now ships 2 region documents plus 1
        // session×scope chunk (its two 'block' regions pack into one
        // 28-char chunk) — 3 documents per session.
        assert_eq!(
            index.converge_all_search_region_docs(db, i64::MAX)?,
            (sessions as usize, 3 * sessions as usize)
        );
        index.commit()?;
        drop(index);

        // The resumed run opens a new writer on the committed candidate.
        let mut resumed = crate::index_writer::TantivyIndex::open_or_create(&index_path)?;
        let segments_before = resumed.segment_count();
        assert_eq!(
            resumed.converge_all_search_region_docs(db, i64::MAX)?,
            (sessions as usize, 3 * sessions as usize)
        );
        resumed.commit()?;
        let published = resumed.segment_count().saturating_sub(segments_before);
        assert!(
            published <= 1,
            "re-converging {sessions} sessions published {published} segments; \
             one batch must publish at most one"
        );
        assert_eq!(
            resumed.doc_count()?,
            3 * sessions as u64,
            "replacement must leave one live document per identity"
        );
        Ok(())
    }

    /// A REGION_VERSION bump re-ingests every session of the archive: the
    /// generation republish rewrites each marks row `pending` while its
    /// documents stay live in the committed snapshot, and the incremental
    /// lane's pending sweep re-stages the whole set. One upsert per session
    /// published a successor and validated every segment per session — the
    /// same quadratic pass the twin test above shed for
    /// [`TantivyIndex::converge_all_search_region_docs`], reached from the
    /// incremental lane. The pending sweep must batch sessions the same
    /// way, and the replacement must still leave exactly one live document
    /// per identity.
    ///
    /// [`TantivyIndex::converge_all_search_region_docs`]:
    ///     crate::index_writer::TantivyIndex::converge_all_search_region_docs
    #[test]
    fn converge_pending_onto_a_committed_candidate_publishes_per_batch_not_per_session()
    -> Result<()> {
        let (temp, storage) = fixture();
        let db = storage.raw();
        let agent = agent_id(&storage);
        let sessions = 6_i64;
        for id in 1..=sessions {
            insert_conversation(db, id, agent);
            insert_marks(db, id, "[]");
            insert_region(db, id, 0, base(0), Some("first region"));
            insert_region(db, id, 1, base(1), Some("second region"));
        }
        let index_path = temp.path().join("index");
        let mut index = crate::index_writer::TantivyIndex::open_or_create(&index_path)?;
        // Stage 1: each conversation ships 2 region documents plus 1
        // session×scope chunk (its two 'block' regions pack into one
        // 28-char chunk) — 3 documents per session — and the stamped
        // commit flips every marks row `published`.
        assert_eq!(
            index.converge_pending_search_region_docs(db, i64::MAX)?,
            sessions as usize
        );
        assert_eq!(
            index.pending_region_doc_stamp_count(),
            sessions as usize,
            "every converged session queues exactly one stamp"
        );
        index.commit_with_region_doc_stamps(db)?;
        let states = db.facts_query_map(
            "SELECT docs_state FROM viewer_search_region_marks ORDER BY conversation_id",
            &[],
            |row| row.get_typed::<String>(0),
        )?;
        assert!(
            states.iter().all(|state| state == "published"),
            "the stamped commit publishes every converged session: {states:?}"
        );
        drop(index);

        // The version-bump republish: every marks row flips `pending`
        // again while the same identities stay live in the committed
        // snapshot.
        db.facts_execute(
            "UPDATE viewer_search_region_marks SET docs_state = 'pending'",
            &[],
        )?;

        // The resumed incremental run opens a new writer on the committed
        // candidate.
        let mut resumed = crate::index_writer::TantivyIndex::open_or_create(&index_path)?;
        let segments_before = resumed.segment_count();
        assert_eq!(
            resumed.converge_pending_search_region_docs(db, i64::MAX)?,
            sessions as usize
        );
        resumed.commit_with_region_doc_stamps(db)?;
        let published = resumed.segment_count().saturating_sub(segments_before);
        assert!(
            published <= 1,
            "re-converging {sessions} pending sessions published {published} segments; \
             one batch must publish at most one"
        );
        assert_eq!(
            resumed.doc_count()?,
            3 * sessions as u64,
            "replacement must leave one live document per identity"
        );
        Ok(())
    }

    /// The sweep is idempotent within one writer generation: a session it
    /// already staged (stamp queued, marks still `pending` until the
    /// post-commit stamp) is never re-upserted — a duplicate live id — so a
    /// second pass over the same pending set converges the same sessions
    /// without touching the writer.
    #[test]
    fn converge_pending_is_idempotent_within_one_writer_generation() -> Result<()> {
        let (temp, storage) = fixture();
        let db = storage.raw();
        let agent = agent_id(&storage);
        let sessions = 3_i64;
        for id in 1..=sessions {
            insert_conversation(db, id, agent);
            insert_marks(db, id, "[]");
            insert_region(db, id, 0, base(0), Some("first region"));
            insert_region(db, id, 1, base(1), Some("second region"));
        }
        let index_path = temp.path().join("index");
        let mut index = crate::index_writer::TantivyIndex::open_or_create(&index_path)?;
        assert_eq!(
            index.converge_pending_search_region_docs(db, i64::MAX)?,
            sessions as usize
        );
        let stamps = index.pending_region_doc_stamp_count();
        let segments = index.segment_count();
        let docs = index.doc_count()?;

        // Marks are still `pending` (nothing committed yet), so the second
        // sweep lists the same sessions — but every one is already staged
        // on this writer, so nothing is upserted or queued again.
        assert_eq!(
            index.converge_pending_search_region_docs(db, i64::MAX)?,
            sessions as usize,
            "marks stay pending until the commit stamps them"
        );
        assert_eq!(
            index.pending_region_doc_stamp_count(),
            stamps,
            "no session stages twice in one writer generation"
        );
        assert_eq!(
            index.segment_count(),
            segments,
            "no re-upsert means no publish between the sweeps"
        );
        assert_eq!(index.doc_count()?, docs, "no duplicate live identities");
        index.commit_with_region_doc_stamps(db)?;
        assert_eq!(index.pending_region_doc_stamp_count(), 0);
        Ok(())
    }

    /// A crash mid-sweep — the writer dropped before its commit — must
    /// leave every swept session's marks honestly `pending`: stamps queue
    /// only after their documents are upserted and the marks row itself
    /// only flips at the post-commit stamp, so the next run re-converges
    /// the same sessions and the recovered commit publishes them.
    #[test]
    fn converge_pending_crash_before_commit_leaves_honest_pending_marks() -> Result<()> {
        let (temp, storage) = fixture();
        let db = storage.raw();
        let agent = agent_id(&storage);
        let sessions = 3_i64;
        for id in 1..=sessions {
            insert_conversation(db, id, agent);
            insert_marks(db, id, "[]");
            insert_region(db, id, 0, base(0), Some("first region"));
            insert_region(db, id, 1, base(1), Some("second region"));
        }
        let index_path = temp.path().join("index");
        {
            let mut index = crate::index_writer::TantivyIndex::open_or_create(&index_path)?;
            assert_eq!(
                index.converge_pending_search_region_docs(db, i64::MAX)?,
                sessions as usize
            );
            // Crash: the writer drops WITHOUT commit — staged docs are lost.
        }
        let states = db.facts_query_map(
            "SELECT docs_state FROM viewer_search_region_marks ORDER BY conversation_id",
            &[],
            |row| row.get_typed::<String>(0),
        )?;
        assert!(
            states.iter().all(|state| state == "pending"),
            "a crashed sweep must leave every mark pending: {states:?}"
        );

        // Recovery: a fresh writer re-converges every session and the
        // stamped commit publishes them.
        let mut index = crate::index_writer::TantivyIndex::open_or_create(&index_path)?;
        assert_eq!(
            index.converge_pending_search_region_docs(db, i64::MAX)?,
            sessions as usize
        );
        index.commit_with_region_doc_stamps(db)?;
        let states = db.facts_query_map(
            "SELECT docs_state FROM viewer_search_region_marks ORDER BY conversation_id",
            &[],
            |row| row.get_typed::<String>(0),
        )?;
        assert!(
            states.iter().all(|state| state == "published"),
            "the recovered commit publishes the re-converged sessions: {states:?}"
        );
        assert_eq!(
            index.doc_count()?,
            3 * sessions as u64,
            "recovery converges to one live document per identity"
        );
        Ok(())
    }

    fn fixture_doc_identity(conversation_id: i64, slot: i64) -> String {
        let source_path = format!("/fixture/{conversation_id}.jsonl");
        frankensearch_quill::cass::cass_document_identity(
            "local",
            frankensearch_quill::cass::CassConversationKey {
                source_path: &source_path,
                id: Some(conversation_id),
            },
            slot as u64,
        )
    }

    #[test]
    fn converge_pending_and_stamp_deletes_fold_fragmented_segments() -> Result<()> {
        let (temp, storage) = fixture();
        let db = storage.raw();
        let agent = agent_id(&storage);
        let sessions = 70_i64;
        let mut index =
            crate::index_writer::TantivyIndex::open_or_create(&temp.path().join("index"))?;
        for id in 1..=sessions {
            insert_conversation(db, id, agent);
            insert_marks(db, id, "[]");
            insert_region(db, id, 0, base(0), Some("first region"));
            insert_region(db, id, 1, base(1), Some("second region"));
            assert_eq!(index.converge_pending_search_region_docs(db, i64::MAX)?, 1);
            index.commit_with_region_doc_stamps(db)?;
        }
        assert!(index.segment_count() > 64);
        for id in 1..=sessions {
            let stale: Vec<String> = (0..20)
                .map(|k| fixture_doc_identity(id, base(100 + k)))
                .collect();
            db.facts_execute(
                "UPDATE viewer_search_region_marks \
                 SET docs_state = 'pending', pending_doc_deletes = ?1 \
                 WHERE conversation_id = ?2",
                &[
                    ParamValue::from(serde_json::to_string(&stale)?),
                    ParamValue::from(id),
                ],
            )?;
        }
        assert_eq!(
            index.converge_pending_search_region_docs(db, i64::MAX)?,
            sessions as usize
        );
        index.commit_with_region_doc_stamps(db)?;
        assert!(index.segment_count() <= 16);
        let marks = db.facts_query_map(
            "SELECT docs_state, pending_doc_deletes FROM viewer_search_region_marks ORDER BY conversation_id",
            &[],
            |row| Ok((row.get_typed::<String>(0)?, row.get_typed::<String>(1)?)),
        )?;
        assert_eq!(marks.len(), sessions as usize);
        assert!(
            marks
                .iter()
                .all(|(state, deletes)| state == "published" && deletes == "[]")
        );
        assert_eq!(index.doc_count()?, 3 * sessions as u64);
        Ok(())
    }
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
enum FoldRetry {
    Rebuild,
    Incremental { limit: usize },
}
