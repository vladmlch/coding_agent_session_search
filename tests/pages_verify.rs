use assert_cmd::cargo::cargo_bin_cmd;
use coding_agent_search::pages::bundle::{BundleBuilder, UnencryptedConfig, UnencryptedPayload};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use tempfile::TempDir;

mod ws_paths_1c;

fn fixture_root(name: &str) -> PathBuf {
    ws_paths_1c::workspace_root()
        .join("tests/fixtures/pages_verify")
        .join(name)
}

fn build_current_valid_bundle() -> (TempDir, PathBuf) {
    let temp = TempDir::new().expect("create valid bundle tempdir");
    let export_dir = temp.path().join("export");
    let bundle_dir = temp.path().join("bundle");
    let payload_dir = export_dir.join("payload");
    fs::create_dir_all(&payload_dir).expect("create export payload directory");

    let body: &[u8] = b"pages verifier integration fixture";
    fs::write(payload_dir.join("archive.db"), body).expect("write verifier payload fixture");
    let config = UnencryptedConfig {
        encrypted: false,
        version: "1.0.0".to_string(),
        payload: UnencryptedPayload {
            path: "payload/archive.db".to_string(),
            format: "sqlite".to_string(),
            size_bytes: Some(body.len() as u64),
        },
        warning: Some("UNENCRYPTED".to_string()),
    };
    fs::write(
        export_dir.join("config.json"),
        serde_json::to_vec_pretty(&config).expect("serialize verifier export config"),
    )
    .expect("write verifier export config");

    let result = BundleBuilder::new()
        .build(&export_dir, &bundle_dir, |_, _| {})
        .expect("build current valid Pages bundle");
    (temp, result.site_dir)
}

#[test]
fn test_pages_verify_valid_bundle_json() {
    let (_temp, fixture) = build_current_valid_bundle();

    let output = cargo_bin_cmd!("cass")
        .args(["pages", "--verify"])
        .arg(&fixture)
        .arg("--json")
        .output()
        .expect("run cass pages --verify (valid)");

    assert!(
        output.status.success(),
        "verify should succeed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let json: Value = serde_json::from_slice(&output.stdout).expect("valid JSON output");
    assert_eq!(json.get("status").and_then(Value::as_str), Some("valid"));

    let checks = json.get("checks").expect("checks field");
    assert_eq!(
        checks
            .get("required_files")
            .and_then(|c| c.get("passed"))
            .and_then(Value::as_bool),
        Some(true)
    );
}

#[test]
fn test_pages_verify_missing_required_file_fails() {
    let fixture = fixture_root("missing_required_no_viewer");

    let output = cargo_bin_cmd!("cass")
        .args(["pages", "--verify"])
        .arg(&fixture)
        .arg("--json")
        .output()
        .expect("run cass pages --verify (missing required)");

    assert!(!output.status.success(), "verify should fail");

    let json: Value = serde_json::from_slice(&output.stdout).expect("valid JSON output");
    assert_eq!(json.get("status").and_then(Value::as_str), Some("invalid"));

    let checks = json.get("checks").expect("checks field");
    assert_eq!(
        checks
            .get("required_files")
            .and_then(|c| c.get("passed"))
            .and_then(Value::as_bool),
        Some(false)
    );
}

#[test]
fn test_pages_verify_secret_leak_fails() {
    let fixture = fixture_root("secret_leak");

    let output = cargo_bin_cmd!("cass")
        .args(["pages", "--verify"])
        .arg(&fixture)
        .arg("--json")
        .output()
        .expect("run cass pages --verify (secret leak)");

    assert!(!output.status.success(), "verify should fail on secrets");

    let json: Value = serde_json::from_slice(&output.stdout).expect("valid JSON output");
    assert_eq!(json.get("status").and_then(Value::as_str), Some("invalid"));

    let checks = json.get("checks").expect("checks field");
    assert_eq!(
        checks
            .get("no_secrets_in_site")
            .and_then(|c| c.get("passed"))
            .and_then(Value::as_bool),
        Some(false)
    );
}

#[test]
fn test_attachment_object_urls_are_cached_per_mime_type() {
    let script = r#"
        import { loadBlobAsUrl, reset } from './crates/cass-pages/src/pages_assets/attachments.js';

        const hash = 'b'.repeat(64);
        const dek = new Uint8Array([1, 2, 3, 4]);
        const exportId = new Uint8Array([5, 6, 7, 8]);

        let fetchCalls = 0;
        let decryptCalls = 0;
        const createdTypes = [];

        const originalFetch = globalThis.fetch;
        const originalImportKey = globalThis.crypto.subtle.importKey;
        const originalDeriveBits = globalThis.crypto.subtle.deriveBits;
        const originalDecrypt = globalThis.crypto.subtle.decrypt;
        const originalCreateObjectURL = URL.createObjectURL;
        const originalRevokeObjectURL = URL.revokeObjectURL;

        globalThis.fetch = async (url) => {
            fetchCalls += 1;
            if (!String(url).endsWith(`/${hash}.bin`)) {
                throw new Error(`unexpected fetch url: ${url}`);
            }
            return {
                ok: true,
                status: 200,
                arrayBuffer: async () => new Uint8Array([9, 8, 7, 6]).buffer,
            };
        };

        globalThis.crypto.subtle.importKey = async () => ({});
        globalThis.crypto.subtle.deriveBits = async () => new Uint8Array(12).buffer;
        globalThis.crypto.subtle.decrypt = async () => {
            decryptCalls += 1;
            return new Uint8Array([1, 2, 3]).buffer;
        };

        URL.createObjectURL = (blob) => {
            createdTypes.push(blob.type);
            return `blob:${blob.type}:${createdTypes.length}`;
        };
        URL.revokeObjectURL = () => {};

        try {
            reset();

            const imageUrlA = await loadBlobAsUrl(hash, 'image/png', dek, exportId);
            const imageUrlB = await loadBlobAsUrl(hash, 'image/png', dek, exportId);
            const textUrlA = await loadBlobAsUrl(hash, 'text/plain', dek, exportId);
            const textUrlB = await loadBlobAsUrl(hash, 'text/plain', dek, exportId);

            if (imageUrlA !== imageUrlB) {
                throw new Error(`expected same-MIME image URLs to be reused, got ${imageUrlA} vs ${imageUrlB}`);
            }
            if (textUrlA !== textUrlB) {
                throw new Error(`expected same-MIME text URLs to be reused, got ${textUrlA} vs ${textUrlB}`);
            }
            if (imageUrlA === textUrlA) {
                throw new Error(`expected different MIME types to get distinct object URLs, got ${imageUrlA}`);
            }
            if (fetchCalls !== 1 || decryptCalls !== 1) {
                throw new Error(`expected blob bytes to remain hash-deduplicated, got fetch=${fetchCalls} decrypt=${decryptCalls}`);
            }
            if (
                createdTypes.length !== 2
                || createdTypes[0] !== 'image/png'
                || !createdTypes[1].startsWith('text/plain')
            ) {
                throw new Error(`expected object URLs to preserve requested MIME types, got ${JSON.stringify(createdTypes)}`);
            }
        } finally {
            reset();
            globalThis.fetch = originalFetch;
            globalThis.crypto.subtle.importKey = originalImportKey;
            globalThis.crypto.subtle.deriveBits = originalDeriveBits;
            globalThis.crypto.subtle.decrypt = originalDecrypt;
            URL.createObjectURL = originalCreateObjectURL;
            URL.revokeObjectURL = originalRevokeObjectURL;
        }
    "#;

    // Node 24 removed `--experimental-default-type`; detection loads the
    // ES-module assets on Node 20.10+.
    let output = Command::new("node")
        .args([
            "--experimental-detect-module",
            "--input-type=module",
            "--eval",
            script,
        ])
        .current_dir(ws_paths_1c::workspace_root())
        .output()
        .expect("run node module assertions");

    assert!(
        output.status.success(),
        "node module assertions failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
