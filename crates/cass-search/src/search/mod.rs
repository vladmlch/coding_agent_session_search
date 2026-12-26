//! Search layer facade.
//!
//! This module provides the search infrastructure for cass, including:
//!
//! - **[`query`]**: Query parsing, execution, and caching for Tantivy-based full-text search.
//! - **[`tantivy`]**: Tantivy index creation, schema management, and document indexing.
//! - **[`embedder`]**: Embedder trait for semantic search (hash and ML implementations).
//! - **[`embedder_registry`]**: Embedder registry for model selection (bd-2mbe).
//! - **[`hash_embedder`]**: FNV-1a feature hashing embedder (explicit degraded mode).
//! - **[`fastembed_embedder`]**: Pure-Rust native MiniLM embedder (historical module name).
//! - **[`reranker`]**: Reranker trait for cross-encoder reranking of search results.
//! - **[`reranker_registry`]**: Reranker registry for model selection with bake-off support.
//! - **[`fastembed_reranker`]**: Pure-Rust native cross-encoder reranker (historical module name).
//! - **[`daemon_client`]**: Daemon client wrappers for warm embedder/reranker (bd-1lps).
//! - **[`model_manager`]**: Semantic model detection + context wiring (no downloads).
//! - **[`model_download`]**: Local-only model installation from files with checksum verification and atomic install.
//! - **[`policy`]**: Semantic policy contract: model defaults, tiers, budgets, invalidation.
//! - **[`semantic_manifest`]**: Durable semantic asset manifests, backlog ledger, and checkpoints.
//! - **[`canonicalize`]**: Text preprocessing for consistent embedding input.
//! - **[`ann_index`]**: HNSW-based approximate nearest neighbor index (Opt 9).
//! - **[`two_tier_search`]**: Two-tier progressive search with fast/quality embeddings (bd-3dcw).
//! - **[`pack_planner`]**: Deterministic answer-pack evidence selection core.

pub mod ann_index;
pub mod asset_state;
#[doc(hidden)]
pub mod bounded_discovery;
pub mod canonicalize;
#[doc(hidden)]
pub mod command_envelope;
#[doc(hidden)]
pub mod contention_diagnostics;
pub mod daemon_client;
#[doc(hidden)]
pub mod drill_down;
pub mod e2e_scenarios;
pub mod embedder;
pub mod embedder_registry;
pub mod fastembed_embedder;
pub mod fastembed_reranker;
pub mod hash_embedder;
#[doc(hidden)]
pub mod human_readiness_summary;
#[doc(hidden)]
pub mod incident_categories;
#[doc(hidden)]
pub mod incident_redaction;
#[doc(hidden)]
pub mod inline_repair;
pub mod lexical_quarantine;
pub mod lexical_quarantine_diagnostics;
#[doc(hidden)]
pub mod liveness_fixtures;
#[doc(hidden)]
pub mod model_acquisition;
pub mod model_download;
pub mod model_manager;
#[cfg(feature = "answer-pack")]
pub mod pack_planner;
pub mod policy;
#[doc(hidden)]
pub mod progress_contract;
#[doc(hidden)]
pub mod proof_log;
#[doc(hidden)]
pub mod quarantine_status;
pub mod query;
pub mod quill_bridge;
#[doc(hidden)]
pub mod readiness;
#[doc(hidden)]
pub mod readiness_fixtures;
#[doc(hidden)]
pub mod readiness_projection;
#[doc(hidden)]
pub mod recovery_journeys;
#[doc(hidden)]
pub mod regression_corpus;
pub mod reranker;
pub mod reranker_registry;
pub mod runtime_optimizations;
#[doc(hidden)]
pub mod salvage_ledger;
#[doc(hidden)]
pub mod search_mode_metadata;
pub mod semantic_manifest;
#[doc(hidden)]
pub mod semantic_publish_safety;
pub mod semantic_reader;
#[doc(hidden)]
pub mod semantic_readiness;
#[doc(hidden)]
pub mod source_provenance;
#[doc(hidden)]
pub mod storage_integrity;
#[doc(hidden)]
pub mod storage_salvage;
pub mod tantivy;
pub mod trust_correlation;
pub mod trust_scoring;
pub mod two_tier_search;
pub mod vector_index;
#[doc(hidden)]
pub mod watch_exit_envelope;
#[doc(hidden)]
pub mod watch_recovery;
#[doc(hidden)]
pub mod workspace_source_fixtures;
#[doc(hidden)]
pub mod zero_result_diagnosis;
