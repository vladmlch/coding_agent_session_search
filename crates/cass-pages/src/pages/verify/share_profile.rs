use super::checks::validate_payload_path;
use super::types::{CheckResult, ShareProfileEvidence};
use crate::pages::bundle::UnencryptedConfig;
use crate::pages::profiles::ShareProfile;
use crate::pages::redact::RedactionEngine;
use cass_storage::franken_sync::compat::RowExt;
use serde_json::Value;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::Path;

/// Text surfaces a Pages export redacts, as (label, table, column, holds JSON).
/// Both FTS tables are rescanned too: a value left in the search index is as
/// public as one left in the message it indexes.
const SHARE_PROFILE_SURFACES: &[(&str, &str, &str, bool)] = &[
    ("conversations.title", "conversations", "title", false),
    (
        "conversations.workspace",
        "conversations",
        "workspace",
        false,
    ),
    (
        "conversations.source_path",
        "conversations",
        "source_path",
        false,
    ),
    (
        "conversations.metadata_json",
        "conversations",
        "metadata_json",
        true,
    ),
    ("messages.content", "messages", "content", false),
    ("messages.model", "messages", "model", false),
    (
        "messages.attachment_refs",
        "messages",
        "attachment_refs",
        true,
    ),
    ("snippets.file_path", "snippets", "file_path", false),
    ("snippets.language", "snippets", "language", false),
    ("snippets.snippet_text", "snippets", "snippet_text", false),
    ("messages_fts.content", "messages_fts", "content", false),
    (
        "messages_code_fts.content",
        "messages_code_fts",
        "content",
        false,
    ),
];

/// Rescan a plaintext archive with the share profile it declares (2l1b0.60).
///
/// Fails when the archive declares a profile verification cannot check, or
/// when that profile's rules would still rewrite an exported value; the
/// residual is reported as counts per surface, never the values. Workspaces
/// are rescanned as plain text because project-name anonymization is a
/// mapping, not a pattern. The home-path and username rules use the verifying
/// account's home directory, so they catch the exporting account's paths when
/// the exporting account verifies, as every export does before it reports
/// success. What this check cannot read is a warning; the payload checks own
/// structural failures.
pub(super) fn check_share_profile(
    site_dir: &Path,
    warnings: &mut Vec<String>,
) -> (CheckResult, ShareProfileEvidence) {
    let mut evidence = ShareProfileEvidence::default();
    let config = File::open(site_dir.join("config.json"))
        .map_err(anyhow::Error::from)
        .and_then(|file| {
            Ok(serde_json::from_reader::<_, UnencryptedConfig>(
                BufReader::new(file),
            )?)
        });
    let Ok(config) = config else {
        return (CheckResult::pass(), evidence);
    };
    let relative = Path::new(&config.payload.path);
    if !validate_payload_path(&mut Vec::new(), "payload.path", relative) {
        return (CheckResult::pass(), evidence);
    }
    let payload = site_dir.join(relative); // ubs:ignore[rust.security.path-traversal] — relative validated by validate_payload_path above
    if !fs::symlink_metadata(&payload).is_ok_and(|meta| meta.file_type().is_file()) {
        return (CheckResult::pass(), evidence);
    }
    let conn = match crate::pages::open_existing_sqlite_db(&payload) {
        Ok(conn) => conn,
        Err(error) => {
            warnings.push(format!(
                "share profile not checked: the plaintext payload could not be opened ({error:#})"
            ));
            return (CheckResult::pass(), evidence);
        }
    };
    let declared = conn
        .query_row("SELECT value FROM export_meta WHERE key = 'share_profile'")
        .ok()
        .and_then(|row| row.get_typed::<String>(0).ok());
    let Some(declared) = declared else {
        warnings.push(
            "the plaintext archive records no share profile, so it was exported without \
             share-profile redaction of usernames, hostnames and home paths"
                .to_string(),
        );
        return (CheckResult::pass(), evidence);
    };
    evidence.declared = Some(declared.clone());
    let Some(profile) = [
        ShareProfile::Public,
        ShareProfile::Team,
        ShareProfile::Personal,
    ]
    .into_iter()
    .find(|profile| profile.label() == declared) else {
        return (
            CheckResult::fail(format!(
                "archive declares share profile '{declared}', which verification cannot check"
            )),
            evidence,
        );
    };
    let engine = RedactionEngine::new(profile.export_redaction_config());
    for &(label, table, column, json) in SHARE_PROFILE_SURFACES {
        let sql = format!("SELECT \"{column}\" FROM \"{table}\" WHERE \"{column}\" IS NOT NULL");
        let mut residual = 0_u64;
        let scanned = conn.query_with_params_for_each(&sql, &[], |row| {
            residual += residual_values(&engine, &row.get_typed::<String>(0)?, json);
            Ok(())
        });
        if let Err(error) = scanned {
            return (
                CheckResult::fail(format!(
                    "could not rescan {label} for the '{declared}' share profile: {error}"
                )),
                evidence,
            );
        }
        if residual > 0 {
            evidence.residual.insert(label.to_string(), residual);
        }
    }
    evidence.rescanned = true;
    if evidence.residual.is_empty() {
        return (CheckResult::pass(), evidence);
    }
    let surfaces = evidence
        .residual
        .iter()
        .map(|(surface, count)| format!("{surface} ({count})"))
        .collect::<Vec<_>>()
        .join(", ");
    (
        CheckResult::fail(format!(
            "values the '{declared}' share profile removes remain in {surfaces}"
        )),
        evidence,
    )
}

/// How many values in `text` the engine would still rewrite. JSON is rescanned
/// by string value, as the export redacted it; text that does not parse is
/// rescanned whole.
fn residual_values(engine: &RedactionEngine, text: &str, json: bool) -> u64 {
    fn walk(engine: &RedactionEngine, node: &Value) -> u64 {
        match node {
            Value::String(text) => u64::from(!engine.redact_text(text).changes.is_empty()),
            Value::Array(items) => items.iter().map(|item| walk(engine, item)).sum(),
            Value::Object(fields) => fields
                .iter()
                .map(|(key, item)| {
                    u64::from(!engine.redact_text(key).changes.is_empty()) + walk(engine, item)
                })
                .sum(),
            _ => 0,
        }
    }
    if json && let Ok(value) = serde_json::from_str::<Value>(text) {
        return walk(engine, &value);
    }
    u64::from(!engine.redact_text(text).changes.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::profiles::ShareProfile;

    fn public_engine() -> RedactionEngine {
        RedactionEngine::new(ShareProfile::Public.export_redaction_config())
    }

    #[test]
    fn residual_json_scan_includes_object_keys() {
        let engine = public_engine();
        let residual = residual_values(&engine, r#"{"/home/foreign/project": 1, "safe": 2}"#, true);
        assert_eq!(residual, 1);
    }

    #[test]
    fn verifier_rejects_foreign_homes_in_keys_model_and_language_surfaces() {
        use crate::pages::bundle::{UnencryptedConfig, UnencryptedPayload};
        use cass_storage::franken_sync::Connection;
        use std::io::BufWriter;

        let temp = tempfile::tempdir().expect("tempdir");
        let site = temp.path();
        std::fs::create_dir_all(site.join("payload")).expect("create payload dir");
        let payload = site.join("payload").join("data.db");
        let connection = Connection::open(payload.to_string_lossy()).expect("create payload db");
        connection
            .execute_batch(
                r#"
                CREATE TABLE export_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                INSERT INTO export_meta VALUES ('share_profile', 'public');
                CREATE TABLE conversations (title TEXT, workspace TEXT, source_path TEXT, metadata_json TEXT);
                CREATE TABLE messages (content TEXT, model TEXT, attachment_refs TEXT);
                CREATE TABLE snippets (file_path TEXT, language TEXT, snippet_text TEXT);
                CREATE TABLE messages_fts (content TEXT);
                CREATE TABLE messages_code_fts (content TEXT);
                INSERT INTO conversations VALUES ('safe', 'safe', 'safe', '{"/home/foreign/project":1}');
                INSERT INTO messages VALUES ('safe', '/Users/foreign/model', '{}');
                INSERT INTO snippets VALUES ('safe', 'C:\Users\foreign\language', 'safe');
                "#,
            )
            .expect("seed verifier payload");
        connection.close().expect("close verifier payload");

        let config = UnencryptedConfig {
            encrypted: false,
            version: "1.0.0".to_string(),
            payload: UnencryptedPayload {
                path: "payload/data.db".to_string(),
                format: "sqlite".to_string(),
                size_bytes: None,
            },
            warning: None,
        };
        let file = std::fs::File::create(site.join("config.json")).expect("create config");
        serde_json::to_writer_pretty(BufWriter::new(file), &config).expect("write config");

        let mut warnings = Vec::new();
        let (result, evidence) = check_share_profile(site, &mut warnings);
        assert!(
            !result.passed,
            "foreign-home residuals must fail verification"
        );
        for surface in [
            "conversations.metadata_json",
            "messages.model",
            "snippets.language",
        ] {
            assert!(
                evidence.residual.contains_key(surface),
                "missing residual surface {surface}: {:?}",
                evidence.residual
            );
        }
    }

    #[test]
    fn residual_scan_flags_foreign_homes_in_model_and_language_shaped_scalars() {
        let engine = public_engine();
        assert_eq!(
            residual_values(&engine, "model-from-/Users/foreign/bin", false),
            1
        );
        assert_eq!(
            residual_values(&engine, r"lang-C:\Users\foreign\project", false),
            1
        );
        assert_eq!(residual_values(&engine, "~/project", false), 0);
    }

    #[test]
    fn residual_scan_flags_url_query_and_unc_foreign_homes() {
        let engine = public_engine();
        assert_eq!(
            residual_values(&engine, "https://example.com/?dir=/home/rdoe&x=1", false),
            1
        );
        assert_eq!(
            residual_values(&engine, r"\\fileserver\Users\rdoe\project", false),
            1
        );
        let query_redacted = engine
            .redact_text("https://example.com/?dir=/home/rdoe&x=1")
            .output;
        assert!(
            query_redacted.contains("dir=~&x=1") && !query_redacted.contains("rdoe"),
            "query tail was not preserved: {query_redacted}"
        );
        let unc_redacted = engine
            .redact_text(r"\\fileserver\Users\rdoe\project")
            .output;
        assert_eq!(unc_redacted, r"~\project");
    }
}
