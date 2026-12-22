//! Exercise provider boundary behavior without opening canonical or lexical
//! storage. The fixture reproduces Codex/Claude's completion rule: a delivered
//! prefix has no completion event if its source changed before certification.

use super::*;
use cass_connectors::connectors::{DetectionResult, DiscoveredSourceRole};
use franken_agent_detection::{SourceCompletion, SourceScanHooks};
use serial_test::serial;
use std::io::Write;
use tempfile::TempDir;

struct WithheldCompletionConnector {
    provider: &'static str,
    root: ScanRoot,
    paths: Vec<PathBuf>,
    changing: PathBuf,
    append_once: Cell<bool>,
    withheld: Cell<usize>,
}

impl Connector for WithheldCompletionConnector {
    fn detect(&self) -> DetectionResult {
        DetectionResult {
            detected: true,
            evidence: Vec::new(),
            root_paths: vec![self.root.path.clone()],
        }
    }

    fn scan(&self, ctx: &ScanContext) -> Result<Vec<NormalizedConversation>> {
        let mut conversations = Vec::new();
        self.scan_with_source_boundaries(
            ctx,
            &mut SourceScanHooks::default(),
            &mut |conversation| {
                conversations.push(conversation);
                Ok(())
            },
        )?;
        Ok(conversations)
    }

    fn supports_source_boundaries(&self) -> bool {
        true
    }

    fn discover_source_files(&self, _ctx: &ScanContext) -> Result<Vec<DiscoveredSourceFile>> {
        Ok(self
            .paths
            .iter()
            .map(|path| {
                DiscoveredSourceFile::new(
                    self.provider,
                    &self.root,
                    path.clone(),
                    DiscoveredSourceRole::PrimarySessionLog,
                    true,
                )
                .with_fs_metadata()
            })
            .collect())
    }

    fn scan_with_source_boundaries(
        &self,
        ctx: &ScanContext,
        hooks: &mut SourceScanHooks<'_>,
        on_conversation: &mut dyn FnMut(NormalizedConversation) -> Result<()>,
    ) -> Result<()> {
        assert_eq!(ctx.since_ts, None);
        for source in self.discover_source_files(ctx)? {
            if !hooks.should_scan(&source) {
                continue;
            }
            let content = fs::read_to_string(&source.source_path)?;
            on_conversation(NormalizedConversation {
                agent_slug: self.provider.to_string(),
                external_id: None,
                title: None,
                workspace: None,
                source_path: source.source_path.clone(),
                started_at: None,
                ended_at: None,
                metadata: serde_json::json!({}),
                messages: vec![NormalizedMessage {
                    idx: 0,
                    role: "user".to_string(),
                    author: None,
                    created_at: None,
                    content,
                    extra: serde_json::json!({}),
                    snippets: Vec::new(),
                    invocations: Vec::new(),
                }],
            })?;
            if source.source_path == self.changing && self.append_once.replace(false) {
                // A size change is observable on every supported filesystem;
                // this needs neither a sleep nor a timestamp-granularity bet.
                OpenOptions::new()
                    .append(true)
                    .open(&source.source_path)?
                    .write_all(b" plus newly appended tail")?;
            }
            if source.fs_metadata_changed() {
                self.withheld.set(self.withheld.get() + 1);
            } else {
                hooks.complete(&SourceCompletion {
                    source,
                    required_sidecars: Vec::new(),
                    conversations_emitted: 1,
                })?;
            }
        }
        Ok(())
    }
}

fn detect_withheld_completion(next_source: bool) -> Result<()> {
    for (connector_name, provider) in [("codex", "codex"), ("claude", "claude_code")] {
        let temp = TempDir::new()?;
        let changing = temp.path().join("rollout-changing.jsonl");
        fs::write(&changing, b"delivered prefix")?;
        let stable = temp.path().join("rollout-stable.jsonl");
        let mut paths = vec![changing.clone()];
        if next_source {
            fs::write(&stable, b"stable sibling")?;
            paths.push(stable.clone());
        }
        let root = ScanRoot::local(temp.path().to_path_buf());
        let ctx = ScanContext::with_roots(temp.path().to_path_buf(), vec![root.clone()], Some(1));
        let connector = WithheldCompletionConnector {
            provider,
            root,
            paths,
            changing: changing.clone(),
            append_once: Cell::new(true),
            withheld: Cell::new(0),
        };
        let filter = ActiveSessionSourceFilter::with_recent_write_window_for_test(None);
        let mut ledger = WatchSourceLedger::default();
        let mut delivered = Vec::new();
        ledger.scan(
            &connector,
            connector_name,
            &ctx,
            &HashMap::new(),
            true,
            false,
            &filter,
            None,
            &mut |conversation| {
                assert_eq!(conversation.messages.len(), 1);
                delivered.push((
                    conversation.source_path,
                    conversation.messages[0].content.clone(),
                ));
                Ok(true)
            },
        )?;
        let mut expected = vec![(changing.clone(), "delivered prefix".to_string())];
        if next_source {
            expected.push((stable.clone(), "stable sibling".to_string()));
        }
        assert_eq!(delivered, expected, "each source prefix is delivered once");
        assert_eq!(connector.withheld.get(), 1);
        assert!(
            ledger.unstable_sources,
            "a provider's omitted completion must keep the changing source eligible"
        );
        assert!(!ledger.completions.contains_key(&changing));
        assert_eq!(ledger.completions.len(), usize::from(next_source));
        assert!(filter.take_deferred_sources().is_empty());
        if next_source {
            assert!(ledger.completions.contains_key(&stable));
        }

        // The following scan observes the complete bytes and emits completion.
        // Instability must not become sticky after the source has settled.
        let mut retry = WatchSourceLedger::default();
        let mut delivered = Vec::new();
        retry.scan(
            &connector,
            connector_name,
            &ctx,
            &HashMap::new(),
            true,
            false,
            &filter,
            None,
            &mut |conversation| {
                delivered.push((
                    conversation.source_path,
                    conversation.messages[0].content.clone(),
                ));
                Ok(true)
            },
        )?;
        expected[0].1 = "delivered prefix plus newly appended tail".to_string();
        assert_eq!(delivered, expected);
        assert!(!retry.unstable_sources);
        assert_eq!(connector.withheld.get(), 1);
        assert_eq!(retry.completions.len(), expected.len());
        assert_eq!(retry.completions[&changing].remaining, 1);
        assert!(filter.take_deferred_sources().is_empty());
    }
    Ok(())
}

#[test]
#[serial]
fn gh538_watch_ledger_detects_withheld_completion_at_scan_end() -> Result<()> {
    detect_withheld_completion(false)
}

#[test]
#[serial]
fn gh538_watch_ledger_detects_withheld_completion_at_next_source() -> Result<()> {
    detect_withheld_completion(true)
}

#[test]
fn resolve_completion_key_matches_logical_subpaths() {
    let db = PathBuf::from("/tmp/devin/sessions.db");
    let other = PathBuf::from("/tmp/devin/other.db");
    let mut completions = HashMap::new();
    completions.insert(
        db.clone(),
        Completion {
            remaining: 1,
            entry: SourceIngestLedgerEntry {
                key: "source_ingest_v1:k".to_string(),
                observation: "{}".to_string(),
            },
        },
    );
    assert_eq!(resolve_completion_key(&completions, &db), Some(db.clone()));
    assert_eq!(
        resolve_completion_key(&completions, &db.join("kept")),
        Some(db.clone())
    );
    assert_eq!(
        resolve_completion_key(&completions, &db.join("kept/subagent")),
        Some(db)
    );
    assert_eq!(resolve_completion_key(&completions, &other), None);
}

#[test]
fn validate_discovered_source_path_allows_file_scan_root_sqlite_sidecars_and_rejects_escapes() {
    use crate::indexer::raw_mirror_capture::validate_discovered_source_path;

    let temp = TempDir::new().unwrap();
    let db = temp.path().join("sessions.db");
    fs::write(&db, b"sqlite").unwrap();
    let root = ScanRoot::local(db.clone());

    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = temp.path().join(format!("sessions.db{suffix}"));
        fs::write(&sidecar, b"sidecar").unwrap();
        let discovered = DiscoveredSourceFile::new(
            "devin",
            &root,
            sidecar,
            DiscoveredSourceRole::MetadataSidecar,
            suffix == "-wal",
        );
        assert_eq!(validate_discovered_source_path(&discovered), Ok(()));
    }

    let wrong_role = DiscoveredSourceFile::new(
        "devin",
        &root,
        temp.path().join("sessions.db-wal"),
        DiscoveredSourceRole::PrimarySessionLog,
        true,
    );
    assert!(validate_discovered_source_path(&wrong_role).is_err());

    let unrelated = DiscoveredSourceFile::new(
        "devin",
        &root,
        temp.path().join("sessions.db-other"),
        DiscoveredSourceRole::MetadataSidecar,
        false,
    );
    assert!(validate_discovered_source_path(&unrelated).is_err());

    let escaped = DiscoveredSourceFile::new(
        "devin",
        &root,
        temp.path().join("../sessions.db-wal"),
        DiscoveredSourceRole::MetadataSidecar,
        true,
    );
    assert!(validate_discovered_source_path(&escaped).is_err());

    #[cfg(unix)]
    {
        let target = temp.path().join("outside-wal");
        fs::write(&target, b"outside").unwrap();
        let link = temp.path().join("link.db-wal");
        let link_db = temp.path().join("link.db");
        fs::write(&link_db, b"db").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let linked_root = ScanRoot::local(link_db);
        let linked_sidecar = DiscoveredSourceFile::new(
            "devin",
            &linked_root,
            link,
            DiscoveredSourceRole::MetadataSidecar,
            true,
        );
        assert_eq!(
            validate_discovered_source_path(&linked_sidecar),
            Err("source path contains symlink component")
        );
    }
}

#[cfg(unix)]
#[test]
fn explicit_watch_once_skip_requires_a_matching_per_source_ledger_receipt() -> Result<()> {
    let temp = TempDir::new()?;
    let source_path = temp.path().join("rollout-explicit.jsonl");
    fs::write(&source_path, b"first transcript bytes")?;
    let mut root = ScanRoot::local(source_path.clone());
    let db_path = temp.path().join("cass.db");
    let storage = FrankenStorage::open(&db_path)?;

    assert!(
        !super::super::watch_reindex::explicit_watch_once_root_unchanged_after_last_index(
            &storage,
            ConnectorKind::Codex,
            &root,
        )?,
        "an indexed-looking path without a completion receipt must be scanned"
    );

    let ctx = ScanContext::with_roots(source_path.clone(), vec![root.clone()], None);
    let discovered = DiscoveredSourceFile::new(
        "codex",
        &root,
        source_path.clone(),
        DiscoveredSourceRole::PrimarySessionLog,
        true,
    )
    .with_fs_metadata();
    let key = source_ledger_key(&discovered, &ctx).expect("Unicode fixture path");
    let observation = serde_json::json!({
        "primary": source_file_observation(&source_path).expect("source observation"),
        "dependencies": [],
        "producer_contract": WorkspaceExclusions::from_env()?
            .bind_contract(current_build_metadata().ingest_contract),
        "watch_published": true,
    })
    .to_string();
    storage.raw().execute_compat(
        "INSERT INTO meta(key, value) VALUES(?1, ?2)",
        &[
            ParamValue::from(key.as_str()),
            ParamValue::from(observation),
        ],
    )?;

    assert!(
        super::super::watch_reindex::explicit_watch_once_root_unchanged_after_last_index(
            &storage,
            ConnectorKind::Codex,
            &root,
        )?,
        "the exact physical and producer-contract receipt must permit the skip"
    );

    root.workspace_rewrites = vec![cass_connectors::sources::config::PathMapping::new(
        "/remote/worktree",
        "/local/worktree",
    )];
    assert!(
        !super::super::watch_reindex::explicit_watch_once_root_unchanged_after_last_index(
            &storage,
            ConnectorKind::Codex,
            &root,
        )?,
        "a workspace-mapping change selects a different ledger key and must scan"
    );
    root.workspace_rewrites.clear();

    let original_mtime = fs::metadata(&source_path)?.modified()?;
    let replacement = temp.path().join("replacement.jsonl");
    fs::write(&replacement, b"same-length-transcript!")?;
    fs::rename(&replacement, &source_path)?;
    OpenOptions::new()
        .write(true)
        .open(&source_path)?
        .set_times(std::fs::FileTimes::new().set_modified(original_mtime))?;
    assert!(
        !super::super::watch_reindex::explicit_watch_once_root_unchanged_after_last_index(
            &storage,
            ConnectorKind::Codex,
            &root,
        )?,
        "an inode/ctime replacement with the old mtime must invalidate the receipt"
    );
    Ok(())
}
