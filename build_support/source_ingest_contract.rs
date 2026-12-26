//! Build inputs that can invalidate durable source completions (ayhvu).
//!
//! This deliberately excludes only audited presentation modules. Shared code,
//! unknown source paths, Cargo configuration/dependency identities, and all
//! Cargo features remain inputs. Only the root package's release version is
//! omitted from a verified manifest/lockfile pair. Shared lib.rs edits still
//! invalidate completions. Audit producer dependencies before extending the
//! exclusions: the semantic replay cache also uses this contract.
//!
//! Uses the existing `toml` dependency in both build.rs and the integration
//! target: `cargo test --locked --test source_ingest_contract`.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use toml::Value;

const PRESENTATION_CRATES: &[&str] = &["cass-export"];
const PRESENTATION_DIRECTORIES: &[&str] = &["src/html_export", "src/pages_assets"];
const PRESENTATION_FILES: &[&str] = &["src/doctor_robot_docs.rs", "src/recipes_robot_docs.rs"];

fn crate_member_name(path: &Path) -> Option<&str> {
    let mut components = path.components();
    if let (Some(Component::Normal(root)), Some(Component::Normal(member))) =
        (components.next(), components.next())
        && root == "crates"
    {
        return member.to_str();
    }
    None
}

fn normalized_source_path(path: &Path) -> PathBuf {
    let mut components = path.components();
    if matches!(components.next(), Some(Component::Normal(dir)) if dir == "crates")
        && matches!(components.next(), Some(Component::Normal(_)))
        && matches!(components.next(), Some(Component::Normal(src)) if src == "src")
    {
        let mut normalized = PathBuf::from("src");
        normalized.extend(components);
        return normalized;
    }
    path.to_path_buf()
}

fn presentation_only(path: &Path) -> bool {
    if let Some(member) = crate_member_name(path)
        && PRESENTATION_CRATES.contains(&member)
    {
        let normalized = normalized_source_path(path);
        if normalized.starts_with("src") {
            return true;
        }
    }
    let normalized = normalized_source_path(path);
    PRESENTATION_DIRECTORIES
        .iter()
        .any(|directory| normalized.starts_with(directory))
        || PRESENTATION_FILES
            .iter()
            .any(|file| normalized == Path::new(file))
}

fn input_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("cannot read ingest input {}: {error}", path.display()),
    )
}

/// Stream the exact fingerprint input, with deterministic ordering and framing.
/// The caller supplies the cryptographic hasher and Cargo's change notifications.
pub fn emit_contract(
    manifest_dir: &Path,
    environment: impl IntoIterator<Item = (String, String)>,
    mut update: impl FnMut(&[u8]),
    mut watch: impl FnMut(&Path),
) -> io::Result<()> {
    // Resolve both files together. Unrecognized release metadata retains the
    // original bytes instead of weakening invalidation or breaking a build.
    let (manifest, lockfile) = cargo_contract_inputs(manifest_dir)?;
    let mut inputs = BTreeSet::from([
        PathBuf::from("Cargo.toml"),
        PathBuf::from("Cargo.lock"),
        PathBuf::from("build.rs"),
    ]);
    let mut watched_paths: BTreeSet<PathBuf> = BTreeSet::new();
    let mut directories = vec![PathBuf::from("src"), PathBuf::from("build_support")];
    let crates_rel = Path::new("crates");
    let crates_abs = manifest_dir.join(crates_rel);
    if crates_abs.is_dir() {
        watched_paths.insert(crates_rel.to_path_buf());
        let crate_entries =
            fs::read_dir(&crates_abs).map_err(|error| input_error(crates_rel, error))?;
        for entry in crate_entries {
            let entry = entry.map_err(|error| input_error(crates_rel, error))?;
            let member_rel = crates_rel.join(entry.file_name());
            let kind = entry
                .file_type()
                .map_err(|error| input_error(&member_rel, error))?;
            if !kind.is_dir() {
                continue;
            }
            let member_manifest_rel = member_rel.join("Cargo.toml");
            if manifest_dir.join(&member_manifest_rel).is_file() {
                inputs.insert(member_manifest_rel);
            }
            let src_rel = member_rel.join("src");
            if manifest_dir.join(&src_rel).is_dir() && !presentation_only(&src_rel) {
                directories.push(src_rel);
            }
        }
    }
    while let Some(directory) = directories.pop() {
        if presentation_only(&directory) {
            continue;
        }
        // Watching non-presentation directories notices newly added or removed
        // producer files while keeping presentation-only trees unwatched.
        watched_paths.insert(directory.clone());
        let entries = fs::read_dir(manifest_dir.join(&directory))
            .map_err(|error| input_error(&directory, error))?;
        for entry in entries {
            let entry = entry.map_err(|error| input_error(&directory, error))?;
            let path = directory.join(entry.file_name());
            if presentation_only(&path) {
                continue;
            }
            let kind = entry
                .file_type()
                .map_err(|error| input_error(&path, error))?;
            if kind.is_dir() {
                directories.push(path);
            } else {
                inputs.insert(path);
            }
        }
    }

    watched_paths.extend(inputs.iter().cloned());
    for watched in &watched_paths {
        watch(watched);
    }

    update(b"cass-source-ingest-contract-v3\0");
    update(&(inputs.len() as u64).to_le_bytes());
    for input in inputs {
        let name = input.to_string_lossy().replace('\\', "/");
        emit_field(&mut update, name.as_bytes());
        match name.as_str() {
            "Cargo.toml" => emit_field(&mut update, &manifest),
            "Cargo.lock" => emit_field(&mut update, &lockfile),
            _ => {
                let bytes = fs::read(manifest_dir.join(&input))
                    .map_err(|error| input_error(&input, error))?;
                emit_field(&mut update, &bytes);
            }
        }
    }
    let features: BTreeSet<_> = environment
        .into_iter()
        .filter(|(name, _)| name.starts_with("CARGO_FEATURE_"))
        .collect();
    update(&(features.len() as u64).to_le_bytes());
    for (name, value) in features {
        emit_field(&mut update, name.as_bytes());
        emit_field(&mut update, value.as_bytes());
    }
    Ok(())
}

fn emit_field(update: &mut impl FnMut(&[u8]), bytes: &[u8]) {
    update(&(bytes.len() as u64).to_le_bytes());
    update(bytes);
}

fn invalid_cargo_input(path: &str, detail: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("invalid ingest input {path}: {detail}"),
    )
}

fn cargo_contract_inputs(manifest_dir: &Path) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let read = |path: &str| {
        fs::read(manifest_dir.join(path)).map_err(|error| input_error(Path::new(path), error))
    };
    let manifest = read("Cargo.toml")?;
    let lockfile = read("Cargo.lock")?;
    let normalized = std::str::from_utf8(&manifest)
        .ok()
        .zip(std::str::from_utf8(&lockfile).ok())
        .and_then(|(manifest, lockfile)| normalized_cargo_inputs(manifest, lockfile).ok());
    if let Some((manifest, lockfile)) = normalized {
        return Ok((manifest, lockfile));
    }
    // Preserve prior behavior for workspace inheritance, Cargo install source
    // identities, malformed or mismatched pairs, and future Cargo layouts.
    // Version changes still invalidate in this mode. A distinct tag prevents
    // raw bytes from colliding with the structured normalized representation.
    let raw = |bytes: Vec<u8>| {
        let mut tagged = b"raw-cargo-input\0".to_vec();
        tagged.extend_from_slice(&bytes);
        tagged
    };
    Ok((raw(manifest), raw(lockfile)))
}

/// Ignore release numbering, not dependency changes. In particular, a package
/// with the same name from a registry or git source is NOT the root package.
/// Missing, inherited or ambiguous root identities refuse normalization; the
/// caller then hashes ALL original bytes. This does not relax the independent
/// local-path dependency guard in dependency_blocks_reuse.
fn normalized_cargo_inputs(manifest: &str, lockfile: &str) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut manifest: Value =
        toml::from_str(manifest).map_err(|error| invalid_cargo_input("Cargo.toml", error))?;
    let mut lockfile: Value =
        toml::from_str(lockfile).map_err(|error| invalid_cargo_input("Cargo.lock", error))?;
    let package = manifest
        .get_mut("package")
        .and_then(Value::as_table_mut)
        .ok_or_else(|| invalid_cargo_input("Cargo.toml", "missing package table"))?;
    let root_string = |key: &str| {
        package
            .get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                invalid_cargo_input("Cargo.toml", format!("package.{key} must be a string"))
            })
    };
    let name = root_string("name")?;
    let version = root_string("version")?;
    let packages = lockfile
        .get_mut("package")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| invalid_cargo_input("Cargo.lock", "missing package array"))?;
    let mut roots = packages.iter_mut().filter(|entry| {
        entry.get("name").and_then(Value::as_str) == Some(name.as_str())
            && entry.get("version").and_then(Value::as_str) == Some(version.as_str())
            && entry.get("source").is_none()
    });
    let root = roots.next().ok_or_else(|| {
        invalid_cargo_input("Cargo.lock", "no exact source-less root package match")
    })?;
    if roots.next().is_some() {
        return Err(invalid_cargo_input(
            "Cargo.lock",
            "ambiguous source-less root package",
        ));
    }
    root.as_table_mut()
        .ok_or_else(|| invalid_cargo_input("Cargo.lock", "root package must be a table"))?
        .remove("version");
    package.remove("version");

    let encode = |value: &Value| {
        let mut bytes = b"normalized-cargo-input\0".to_vec();
        emit_toml(&mut |part| bytes.extend_from_slice(part), value);
        bytes
    };
    Ok((encode(&manifest), encode(&lockfile)))
}

/// Type- and length-framed TOML semantics. Sort tables explicitly so a future
/// dependency enabling toml's preserve_order feature cannot change the digest.
/// Keep array order and every unknown field; no dependency/version allowlist.
fn emit_toml(update: &mut impl FnMut(&[u8]), value: &Value) {
    match value {
        Value::String(value) => {
            update(b"s");
            emit_field(update, value.as_bytes());
        }
        Value::Integer(value) => {
            update(b"i");
            update(&value.to_le_bytes());
        }
        Value::Float(value) => {
            update(b"f");
            update(&value.to_bits().to_le_bytes());
        }
        Value::Boolean(value) => update(&[b'b', u8::from(*value)]),
        Value::Datetime(value) => {
            update(b"d");
            emit_field(update, value.to_string().as_bytes());
        }
        Value::Array(values) => {
            update(b"a");
            update(&(values.len() as u64).to_le_bytes());
            for value in values {
                emit_toml(update, value);
            }
        }
        Value::Table(values) => {
            update(b"t");
            update(&(values.len() as u64).to_le_bytes());
            let mut entries: Vec<_> = values.iter().collect();
            entries.sort_unstable_by_key(|(name, _)| *name);
            for (name, value) in entries {
                emit_field(update, name.as_bytes());
                emit_toml(update, value);
            }
        }
    }
}

/// Collect `(name, version)` pairs for internal workspace crates under
/// `crates/cass-*/Cargo.toml`, resolving `version.workspace = true` against the
/// root manifest's `[workspace.package].version` (or `fallback_workspace_version`).
#[allow(dead_code)]
pub fn workspace_internal_packages(
    manifest_dir: &Path,
    fallback_workspace_version: Option<&str>,
) -> BTreeSet<(String, String)> {
    let mut packages = BTreeSet::new();
    let crates_dir = manifest_dir.join("crates");
    if !crates_dir.is_dir() {
        return packages;
    }
    let root_workspace_version = fs::read_to_string(manifest_dir.join("Cargo.toml"))
        .ok()
        .and_then(|text| toml::from_str::<Value>(&text).ok())
        .and_then(|manifest| {
            manifest
                .get("workspace")
                .and_then(|ws| ws.get("package"))
                .and_then(|pkg| pkg.get("version"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| fallback_workspace_version.map(str::to_owned));

    let Ok(entries) = fs::read_dir(&crates_dir) else {
        return packages;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Some(dir_name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !dir_name.starts_with("cass-") {
            continue;
        }
        let manifest_path = entry.path().join("Cargo.toml");
        let Ok(manifest_text) = fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = toml::from_str::<Value>(&manifest_text) else {
            continue;
        };
        let Some(package_table) = manifest.get("package").and_then(Value::as_table) else {
            continue;
        };
        let Some(name) = package_table
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let version = match package_table.get("version") {
            Some(Value::String(version)) if !version.is_empty() => Some(version.clone()),
            Some(Value::Table(table))
                if table.get("workspace").and_then(Value::as_bool) == Some(true) =>
            {
                root_workspace_version.clone()
            }
            _ => None,
        };
        if let Some(version) = version {
            packages.insert((name.to_string(), version));
        }
    }
    packages
}

/// GH#426: the exact root package (and verified internal `crates/cass-*` workspace
/// crates when supplied via `workspace_packages`) are the only source-less lock
/// entries allowed. External `path` dependencies still block reuse.
#[allow(dead_code)]
pub fn dependency_blocks_reuse_with_workspace(
    package_name: Option<&str>,
    package_version: Option<&str>,
    package_source: Option<&str>,
    crate_name: &str,
    crate_version: &str,
    workspace_packages: &BTreeSet<(String, String)>,
) -> bool {
    if package_source.is_some() {
        if let (Some(name), Some(version)) = (package_name, package_version)
            && workspace_packages.contains(&(name.to_string(), version.to_string()))
        {
            return true;
        }
        return false;
    }
    if package_name == Some(crate_name) && package_version == Some(crate_version) {
        return false;
    }
    if let (Some(name), Some(version)) = (package_name, package_version)
        && workspace_packages.contains(&(name.to_string(), version.to_string()))
    {
        return false;
    }
    true
}

/// GH#426: the exact root package is the only source-less lock entry allowed.
/// Keep this predicate independent of TOML so its fail-closed behavior can be
/// tested without compiling the application or resolving another dependency graph.
#[allow(dead_code)]
pub fn dependency_blocks_reuse(
    package_name: Option<&str>,
    package_version: Option<&str>,
    package_source: Option<&str>,
    crate_name: &str,
    crate_version: &str,
) -> bool {
    dependency_blocks_reuse_with_workspace(
        package_name,
        package_version,
        package_source,
        crate_name,
        crate_version,
        &BTreeSet::new(),
    )
}

/// Resolve Git metadata files to watch for `CASS_BUILD_COMMIT` without assuming
/// `.git` is a directory. Supports regular checkouts, linked worktrees (`.git`
/// file pointing to `gitdir:` + optional `commondir`), detached HEAD, and
/// archive/tarball builds (no `.git`).
#[allow(dead_code)]
pub fn resolve_git_watch_paths(manifest_dir: &Path) -> Vec<PathBuf> {
    let dot_git = manifest_dir.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let Ok(contents) = fs::read_to_string(&dot_git) else {
            return Vec::new();
        };
        let Some(raw_gitdir) = contents.trim().strip_prefix("gitdir:") else {
            return Vec::new();
        };
        let raw_gitdir = raw_gitdir.trim();
        if raw_gitdir.is_empty() {
            return Vec::new();
        }
        let candidate = PathBuf::from(raw_gitdir);
        if candidate.is_absolute() {
            candidate
        } else {
            manifest_dir.join(candidate)
        }
    } else {
        return Vec::new();
    };

    let common_dir = fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty())
        .map(|raw| {
            let candidate = PathBuf::from(raw);
            if candidate.is_absolute() {
                candidate
            } else {
                git_dir.join(candidate)
            }
        })
        .unwrap_or_else(|| git_dir.clone());

    let mut watches = Vec::new();
    let head = git_dir.join("HEAD");
    if head.is_file() {
        watches.push(head.clone());
        if let Ok(head_contents) = fs::read_to_string(&head)
            && let Some(reference) = head_contents.trim().strip_prefix("ref: ")
        {
            let git_ref = git_dir.join(reference);
            let common_ref = common_dir.join(reference);
            if git_ref.is_file() {
                watches.push(git_ref);
            } else if common_ref.is_file() {
                watches.push(common_ref);
            }
            let packed_refs = common_dir.join("packed-refs");
            if packed_refs.is_file() {
                watches.push(packed_refs);
            }
        }
    }
    watches
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const MANIFEST: &str = r#"[package]
name = "coding-agent-search"
version = "0.10.0"
edition = "2024"

[dependencies]
parser = "1.0.0"
"#;
    const LOCKFILE: &str = r#"version = 4

[[package]]
name = "coding-agent-search"
version = "0.10.0"
dependencies = ["parser"]

[[package]]
name = "parser"
version = "1.0.0"
source = "registry+https://example.invalid/index"
checksum = "original-checksum"
"#;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = loop {
                let path = std::env::temp_dir().join(format!(
                    "cass-ingest-contract-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed),
                ));
                match fs::create_dir(&path) {
                    Ok(()) => break path,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create contract fixture: {error}"),
                }
            };
            let fixture = Self(path);
            for file in [
                "build.rs",
                "build_support/source_ingest_contract.rs",
                "src/lib.rs",
            ] {
                fixture.write(file, b"original");
            }
            fixture.write("Cargo.toml", MANIFEST.as_bytes());
            fixture.write("Cargo.lock", LOCKFILE.as_bytes());
            fixture
        }

        fn write(&self, path: &str, bytes: &[u8]) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }

        fn stream(&self, environment: &[(&str, &str)]) -> Vec<u8> {
            let mut bytes = Vec::new();
            emit_contract(
                &self.0,
                environment
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.to_string())),
                |part| bytes.extend_from_slice(part),
                |_| {},
            )
            .unwrap();
            bytes
        }
    }

    #[test]
    fn presentation_edits_and_additions_preserve_the_contract() {
        let fixture = Fixture::new();
        let original = fixture.stream(&[]);
        for path in [
            "src/html_export/renderer.rs",
            "src/html_export/styles.rs",
            "src/html_export/template.rs",
            "src/pages_assets/search.js",
            "src/pages_assets/viewer.js",
            "src/doctor_robot_docs.rs",
            "src/recipes_robot_docs.rs",
        ] {
            fixture.write(path, b"original presentation");
            assert_eq!(fixture.stream(&[]), original, "added {path}");
            fixture.write(path, b"changed presentation");
            assert_eq!(fixture.stream(&[]), original, "edited {path}");
        }
    }

    #[test]
    fn producer_and_shared_code_edits_invalidate_the_contract() {
        let fixture = Fixture::new();
        for path in [
            "src/connectors/codex.rs",
            "src/indexer/redact_secrets.rs",
            "src/model/conversation_packet.rs",
            "src/storage/sqlite.rs",
            "src/sources/provenance.rs",
            "src/raw_mirror/store.rs",
            "src/franken_sync.rs",
            "src/search/canonicalize.rs",
            "src/lib.rs",
            "src/connector_ingest_diagnostics.rs",
            "src/future_provider/dictionary.bin",
        ] {
            fixture.write(path, b"original");
            let original = fixture.stream(&[]);
            fixture.write(path, b"changed");
            assert_ne!(fixture.stream(&[]), original, "edited {path}");
        }
    }

    #[test]
    fn producer_addition_and_removal_are_observed() {
        let fixture = Fixture::new();
        let original = fixture.stream(&[]);
        fixture.write("src/new_parser/reader.rs", b"producer");
        assert_ne!(fixture.stream(&[]), original);
        // Move the fixture out of the input tree to model a removed producer.
        fs::rename(
            fixture.0.join("src/new_parser/reader.rs"),
            fixture.0.join("removed-reader.rs"),
        )
        .unwrap();
        assert_eq!(fixture.stream(&[]), original);
        let mut watched = BTreeSet::new();
        emit_contract(
            &fixture.0,
            [],
            |_| {},
            |path| {
                watched.insert(path.to_path_buf());
            },
        )
        .unwrap();
        assert!(watched.contains(Path::new("src")));
        assert!(watched.contains(Path::new("src/new_parser")));
        assert!(watched.contains(Path::new("build_support")));
        assert!(watched.contains(Path::new("Cargo.toml")));
        assert!(watched.contains(Path::new("Cargo.lock")));
    }

    #[test]
    fn build_scripts_and_future_helpers_remain_covered() {
        let fixture = Fixture::new();
        for path in [
            "build.rs",
            "build_support/source_ingest_contract.rs",
            "build_support/future_helper.rs",
        ] {
            fixture.write(path, b"original");
            let original = fixture.stream(&[]);
            fixture.write(path, b"changed");
            assert_ne!(fixture.stream(&[]), original, "edited {path}");
        }
    }

    #[test]
    fn release_version_only_changes_preserve_source_completions() {
        let fixture = Fixture::new();
        let original = fixture.stream(&[]);
        for version in ["0.11.0", "0.11.1", "1.0.0-rc.1"] {
            fixture.write("Cargo.toml", MANIFEST.replace("0.10.0", version).as_bytes());
            fixture.write("Cargo.lock", LOCKFILE.replace("0.10.0", version).as_bytes());
            assert_eq!(fixture.stream(&[]), original, "release {version}");
        }
    }

    #[test]
    fn cargo_dependencies_and_unknown_fields_still_invalidate() {
        for (path, original, before, after) in [
            ("Cargo.toml", MANIFEST, "2024", "2021"),
            ("Cargo.toml", MANIFEST, "1.0.0", "2.0.0"),
            ("Cargo.lock", LOCKFILE, "1.0.0", "2.0.0"),
            (
                "Cargo.lock",
                LOCKFILE,
                "original-checksum",
                "changed-checksum",
            ),
            (
                "Cargo.lock",
                LOCKFILE,
                "example.invalid/index",
                "other.invalid/index",
            ),
            ("Cargo.lock", LOCKFILE, "registry+", "git+"),
            (
                "Cargo.lock",
                LOCKFILE,
                "[\"parser\"]",
                "[\"parser\", \"other\"]",
            ),
            ("Cargo.lock", LOCKFILE, "version = 4", "version = 3"),
        ] {
            let fixture = Fixture::new();
            let expected = fixture.stream(&[]);
            fixture.write(path, original.replace(before, after).as_bytes());
            assert_ne!(fixture.stream(&[]), expected, "{path}: {before}");
        }
        for (path, original, extra) in [
            ("Cargo.toml", MANIFEST, "\n[features]\nproducer = []\n"),
            (
                "Cargo.toml",
                MANIFEST,
                "\n[package.metadata]\nfuture_contract = 1\n",
            ),
            ("Cargo.lock", LOCKFILE, "future_identity = 'new'\n"),
        ] {
            let fixture = Fixture::new();
            let expected = fixture.stream(&[]);
            fixture.write(path, format!("{original}{extra}").as_bytes());
            assert_ne!(fixture.stream(&[]), expected, "{path}: {extra}");
        }
        let fixture = Fixture::new();
        let expected = fixture.stream(&[]);
        fixture.write(
            "Cargo.toml",
            MANIFEST.replace("coding-agent-search", "other").as_bytes(),
        );
        fixture.write(
            "Cargo.lock",
            LOCKFILE.replace("coding-agent-search", "other").as_bytes(),
        );
        assert_ne!(fixture.stream(&[]), expected, "root package name");
    }

    #[test]
    fn a_same_name_registry_dependency_keeps_its_version() {
        let fixture = Fixture::new();
        let dependency = r#"
[[package]]
name = "coding-agent-search"
version = "0.10.0"
source = "registry+https://example.invalid/index"
checksum = "same-name-dependency"
"#;
        fixture.write("Cargo.lock", format!("{LOCKFILE}{dependency}").as_bytes());
        let original = fixture.stream(&[]);
        let new_manifest = MANIFEST.replace("0.10.0", "0.11.0");
        let new_lock = LOCKFILE.replace("0.10.0", "0.11.0");
        fixture.write("Cargo.toml", new_manifest.as_bytes());
        fixture.write("Cargo.lock", format!("{new_lock}{dependency}").as_bytes());
        assert_eq!(fixture.stream(&[]), original, "only the root changed");
        let changed_dependency = dependency.replace("0.10.0", "0.11.0");
        fixture.write(
            "Cargo.lock",
            format!("{new_lock}{changed_dependency}").as_bytes(),
        );
        assert_ne!(fixture.stream(&[]), original, "dependency version changed");
    }

    #[test]
    fn unrecognized_cargo_pairs_retain_every_byte_instead_of_blocking_builds() {
        let duplicate =
            format!("{LOCKFILE}\n[[package]]\nname = 'coding-agent-search'\nversion = '0.10.0'\n");
        for (manifest, lockfile) in [
            (MANIFEST.to_string(), LOCKFILE.replace("0.10.0", "0.11.0")),
            (
                MANIFEST.replace("version = \"0.10.0\"", "version.workspace = true"),
                LOCKFILE.to_string(),
            ),
            (
                MANIFEST.replace("name = \"coding-agent-search\"", "name = ''"),
                LOCKFILE.to_string(),
            ),
            (MANIFEST.to_string(), duplicate),
            (MANIFEST.to_string(), "package = []".to_string()),
            ("not valid TOML".to_string(), LOCKFILE.to_string()),
            (MANIFEST.to_string(), "not valid TOML".to_string()),
            (
                MANIFEST.to_string(),
                LOCKFILE.replace(
                    "dependencies =",
                    "source = 'git+https://example.invalid/cass'\ndependencies =",
                ),
            ),
        ] {
            assert!(normalized_cargo_inputs(&manifest, &lockfile).is_err());
            let fixture = Fixture::new();
            fixture.write("Cargo.toml", manifest.as_bytes());
            fixture.write("Cargo.lock", lockfile.as_bytes());
            let (raw_manifest, raw_lockfile) = cargo_contract_inputs(&fixture.0).unwrap();
            assert_eq!(
                raw_manifest,
                [b"raw-cargo-input\0".as_slice(), manifest.as_bytes()].concat()
            );
            assert_eq!(
                raw_lockfile,
                [b"raw-cargo-input\0".as_slice(), lockfile.as_bytes()].concat()
            );
            let original = fixture.stream(&[]);
            fixture.write(
                "Cargo.toml",
                format!("{manifest}\n# retained in raw mode\n").as_bytes(),
            );
            assert_ne!(fixture.stream(&[]), original);
        }
    }

    #[test]
    fn cargo_formatting_and_table_key_order_do_not_change_semantics() {
        let fixture = Fixture::new();
        let original = fixture.stream(&[]);
        fixture.write(
            "Cargo.toml",
            b"# release metadata\n[dependencies]\nparser='1.0.0'\n\
              [package]\nedition='2024'\nversion='0.10.0'\nname='coding-agent-search'\n",
        );
        fixture.write(
            "Cargo.lock",
            format!("# generated lockfile\n{LOCKFILE}").as_bytes(),
        );
        assert_eq!(fixture.stream(&[]), original);
    }

    #[test]
    fn cargo_values_have_unambiguous_types_lengths_and_array_order() {
        let mut streams = BTreeSet::new();
        for value in [
            "'1'",
            "1",
            "1.0",
            "true",
            "1979-05-27T07:32:00Z",
            "['a', 'bc']",
            "['ab', 'c']",
            "['bc', 'a']",
            "{ a = 'bc' }",
            "{ ab = 'c' }",
            "[]",
            "{}",
        ] {
            let fixture = Fixture::new();
            fixture.write(
                "Cargo.toml",
                format!("{MANIFEST}\n[package.metadata]\nvalue = {value}\n").as_bytes(),
            );
            assert!(streams.insert(fixture.stream(&[])), "collision for {value}");
        }
    }

    #[test]
    fn only_cargo_features_affect_the_environment_contract() {
        let fixture = Fixture::new();
        let features = [("CARGO_FEATURE_QR", "1"), ("CARGO_FEATURE_ENCRYPTION", "1")];
        let original = fixture.stream(&features);
        assert_eq!(
            fixture.stream(&[features[1], ("UNRELATED", "value"), features[0]]),
            original
        );
        assert_ne!(fixture.stream(&[features[0]]), original);
        assert_ne!(
            fixture.stream(&[features[0], ("CARGO_FEATURE_ENCRYPTION", "0")]),
            original
        );
        assert_ne!(fixture.stream(&[]), original);
    }

    #[test]
    fn file_order_is_deterministic_and_names_and_contents_are_framed() {
        let left = Fixture::new();
        let right = Fixture::new();
        left.write("src/z", b"z");
        left.write("src/a", b"a");
        right.write("src/a", b"a");
        right.write("src/z", b"z");
        assert_eq!(left.stream(&[]), right.stream(&[]));

        let left = Fixture::new();
        let right = Fixture::new();
        left.write("src/a", b"bc");
        right.write("src/ab", b"c");
        assert_ne!(left.stream(&[]), right.stream(&[]));
    }

    #[test]
    fn presentation_prefix_lookalikes_are_producer_inputs() {
        let fixture = Fixture::new();
        for path in [
            "src/ui_extra/parser.rs",
            "src/html_exporter/parser.rs",
            "src/pages_assets_backup/payload.bin",
            "src/doctor_robot_docs.rs.extra",
            "src/nested/ui/parser.rs",
        ] {
            let original = fixture.stream(&[]);
            fixture.write(path, b"producer");
            assert_ne!(fixture.stream(&[]), original, "added {path}");
        }
    }

    #[test]
    fn local_path_dependencies_still_block_reuse_except_the_exact_root() {
        let blocks = |name, version, source| {
            dependency_blocks_reuse(name, version, source, "coding-agent-search", "0.10.0")
        };
        assert!(!blocks(Some("coding-agent-search"), Some("0.10.0"), None));
        assert!(blocks(Some("coding-agent-search"), Some("0.9.0"), None));
        assert!(blocks(
            Some("franken-agent-detection"),
            Some("0.10.0"),
            None
        ));
        assert!(blocks(None, Some("0.10.0"), None));
        assert!(blocks(Some("coding-agent-search"), None, None));
        assert!(!blocks(
            Some("parser"),
            Some("1.0.0"),
            Some("registry+https://example.invalid")
        ));
        assert!(!blocks(
            Some("parser"),
            Some("1.0.0"),
            Some("git+https://example.invalid#revision")
        ));
    }

    #[test]
    fn missing_mandatory_input_cannot_certify_a_contract() {
        let fixture = Fixture::new();
        fs::rename(fixture.0.join("Cargo.lock"), fixture.0.join("saved.lock")).unwrap();
        let error = emit_contract(&fixture.0, [], |_| {}, |_| {}).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("Cargo.lock"));
    }

    #[test]
    fn workspace_crates_src_and_presentation_exclusions_are_respected() {
        let fixture = Fixture::new();
        let original = fixture.stream(&[]);

        for path in [
            "crates/cass-pages/src/html_export/renderer.rs",
            "crates/cass-pages/src/pages_assets/viewer.js",
            "crates/cass-doctor/src/doctor_robot_docs.rs",
            "crates/cass-cli/src/recipes_robot_docs.rs",
            "crates/cass-export/src/export.rs",
        ] {
            fixture.write(path, b"original presentation");
            assert_eq!(fixture.stream(&[]), original, "added {path}");
            fixture.write(path, b"changed presentation");
            assert_eq!(fixture.stream(&[]), original, "edited {path}");
        }

        for path in [
            "crates/cass-model/src/lib.rs",
            "crates/cass-pages/src/html_exporter/parser.rs",
            "crates/cass-pages/src/nested/html_export/renderer.rs",
            "crates/cass-viewer-bridge/src/viewer_bridge/revisions.rs",
            "crates/cass-indexer/src/indexer/redact_secrets.rs",
            "crates/cass-indexer/src/connector_ingest_diagnostics.rs",
        ] {
            let before = fixture.stream(&[]);
            fixture.write(path, b"producer-v1");
            assert_ne!(fixture.stream(&[]), before, "added {path}");
            let after_add = fixture.stream(&[]);
            fixture.write(path, b"producer-v2");
            assert_ne!(fixture.stream(&[]), after_add, "edited {path}");
        }
    }

    #[test]
    fn member_manifests_and_model_sources_are_contract_inputs() {
        let fixture = Fixture::new();
        fixture.write(
            "crates/cass-model/Cargo.toml",
            b"[package]\nname = \"cass-model\"\nversion = \"0.11.0\"\n\n[features]\ndefault = []\n",
        );
        fixture.write("crates/cass-model/src/model/types.rs", b"types-v1");
        let original = fixture.stream(&[]);

        let mut watched = BTreeSet::new();
        emit_contract(
            &fixture.0,
            [],
            |_| {},
            |path| {
                watched.insert(path.to_path_buf());
            },
        )
        .unwrap();
        assert!(watched.contains(Path::new("crates")));
        assert!(watched.contains(Path::new("crates/cass-model/Cargo.toml")));
        assert!(watched.contains(Path::new("crates/cass-model/src")));
        assert!(watched.contains(Path::new("crates/cass-model/src/model")));

        fixture.write("crates/cass-model/src/model/types.rs", b"types-v2");
        assert_ne!(fixture.stream(&[]), original, "model source bytes");
        fixture.write("crates/cass-model/src/model/types.rs", b"types-v1");
        assert_eq!(fixture.stream(&[]), original, "restored model source");

        fixture.write(
            "crates/cass-model/Cargo.toml",
            b"[package]\nname = \"cass-model\"\nversion = \"0.11.0\"\n\n[features]\ndefault = []\ntest-support = []\n",
        );
        assert_ne!(fixture.stream(&[]), original, "member feature change");
        fixture.write(
            "crates/cass-model/Cargo.toml",
            b"[package]\nname = \"cass-model\"\nversion = \"0.11.1\"\n\n[features]\ndefault = []\n",
        );
        assert_ne!(fixture.stream(&[]), original, "member version change");

        fs::rename(
            fixture.0.join("crates/cass-model/Cargo.toml"),
            fixture.0.join("crates/cass-model/Cargo.toml.removed"),
        )
        .unwrap();
        assert_ne!(fixture.stream(&[]), original, "member manifest removal");
    }

    #[test]
    fn member_manifests_and_connectors_sources_are_contract_inputs() {
        let fixture = Fixture::new();
        fixture.write(
            "crates/cass-connectors/Cargo.toml",
            b"[package]\nname = \"cass-connectors\"\nversion = \"0.11.0\"\n\n[features]\ndefault = []\n",
        );
        fixture.write(
            "crates/cass-connectors/src/connectors/source_dependencies.rs",
            b"dependencies-v1",
        );
        let original = fixture.stream(&[]);

        let mut watched = BTreeSet::new();
        emit_contract(
            &fixture.0,
            [],
            |_| {},
            |path| {
                watched.insert(path.to_path_buf());
            },
        )
        .unwrap();
        assert!(watched.contains(Path::new("crates/cass-connectors/Cargo.toml")));
        assert!(watched.contains(Path::new("crates/cass-connectors/src")));
        assert!(watched.contains(Path::new("crates/cass-connectors/src/connectors")));

        fixture.write(
            "crates/cass-connectors/src/connectors/source_dependencies.rs",
            b"dependencies-v2",
        );
        assert_ne!(fixture.stream(&[]), original, "connectors source bytes");
        fixture.write(
            "crates/cass-connectors/src/connectors/source_dependencies.rs",
            b"dependencies-v1",
        );
        assert_eq!(fixture.stream(&[]), original, "restored connectors source");

        fixture.write(
            "crates/cass-connectors/Cargo.toml",
            b"[package]\nname = \"cass-connectors\"\nversion = \"0.11.0\"\n\n[features]\ndefault = []\ntest-support = []\n",
        );
        assert_ne!(fixture.stream(&[]), original, "connectors feature change");
        fs::rename(
            fixture.0.join("crates/cass-connectors/Cargo.toml"),
            fixture.0.join("crates/cass-connectors/Cargo.toml.removed"),
        )
        .unwrap();
        assert_ne!(fixture.stream(&[]), original, "connectors manifest removal");
    }

    #[test]
    fn member_manifests_and_storage_and_test_support_sources_are_contract_inputs() {
        let fixture = Fixture::new();
        fixture.write(
            "crates/cass-storage/Cargo.toml",
            b"[package]\nname = \"cass-storage\"\nversion = \"0.11.0\"\n\n[features]\ndefault = []\n",
        );
        fixture.write("crates/cass-storage/src/storage/sqlite.rs", b"storage-v1");
        fixture.write(
            "crates/cass-test-support/Cargo.toml",
            b"[package]\nname = \"cass-test-support\"\nversion = \"0.11.0\"\n\n[features]\ndefault = []\n",
        );
        fixture.write("crates/cass-test-support/src/fixtures.rs", b"fixtures-v1");
        let original = fixture.stream(&[]);

        let mut watched = BTreeSet::new();
        emit_contract(
            &fixture.0,
            [],
            |_| {},
            |path| {
                watched.insert(path.to_path_buf());
            },
        )
        .unwrap();
        for path in [
            "crates/cass-storage/Cargo.toml",
            "crates/cass-storage/src",
            "crates/cass-storage/src/storage",
            "crates/cass-test-support/Cargo.toml",
            "crates/cass-test-support/src",
        ] {
            assert!(watched.contains(Path::new(path)), "missing watch {path}");
        }

        fixture.write("crates/cass-storage/src/storage/sqlite.rs", b"storage-v2");
        assert_ne!(fixture.stream(&[]), original, "storage source bytes");
        fixture.write("crates/cass-test-support/src/fixtures.rs", b"fixtures-v2");
        assert_ne!(fixture.stream(&[]), original, "test-support source bytes");

        fixture.write(
            "crates/cass-storage/Cargo.toml",
            b"[package]\nname = \"cass-storage\"\nversion = \"0.11.0\"\n\n[features]\ndefault = []\ntest-support = []\n",
        );
        assert_ne!(fixture.stream(&[]), original, "storage feature change");
        fixture.write(
            "crates/cass-test-support/Cargo.toml",
            b"[package]\nname = \"cass-test-support\"\nversion = \"0.11.1\"\n\n[features]\ndefault = []\n",
        );
        assert_ne!(fixture.stream(&[]), original, "test-support version change");
    }

    #[test]
    fn workspace_internal_cass_crates_allow_source_none_while_external_path_deps_block_reuse() {
        let fixture = Fixture::new();
        fixture.write(
            "Cargo.toml",
            b"[workspace]\nmembers = [\"crates/cass-model\", \"crates/cass-connectors\", \"crates/cass-storage\", \"crates/cass-test-support\"]\n\
              [workspace.package]\nversion = \"0.11.0\"\n\
              [package]\nname = \"coding-agent-search\"\nversion.workspace = true\n",
        );
        fixture.write(
            "crates/cass-model/Cargo.toml",
            b"[package]\nname = \"cass-model\"\nversion.workspace = true\n",
        );
        fixture.write(
            "crates/cass-connectors/Cargo.toml",
            b"[package]\nname = \"cass-connectors\"\nversion.workspace = true\n",
        );
        fixture.write(
            "crates/cass-storage/Cargo.toml",
            b"[package]\nname = \"cass-storage\"\nversion = \"0.11.0\"\n",
        );
        fixture.write(
            "crates/cass-test-support/Cargo.toml",
            b"[package]\nname = \"cass-test-support\"\nversion = \"0.11.0\"\n",
        );
        // Non-cass-* directory under crates/ must not be exempted.
        fixture.write(
            "crates/external-helper/Cargo.toml",
            b"[package]\nname = \"external-helper\"\nversion = \"0.11.0\"\n",
        );

        let ws_packages = workspace_internal_packages(&fixture.0, Some("0.11.0"));
        assert!(ws_packages.contains(&("cass-model".to_string(), "0.11.0".to_string())));
        assert!(ws_packages.contains(&("cass-connectors".to_string(), "0.11.0".to_string())));
        assert!(ws_packages.contains(&("cass-storage".to_string(), "0.11.0".to_string())));
        assert!(ws_packages.contains(&("cass-test-support".to_string(), "0.11.0".to_string())));
        assert!(!ws_packages.contains(&("external-helper".to_string(), "0.11.0".to_string())));

        let model_blocks = |name, version, source| {
            dependency_blocks_reuse_with_workspace(
                name,
                version,
                source,
                "coding-agent-search",
                "0.11.0",
                &ws_packages,
            )
        };
        assert!(!model_blocks(Some("cass-model"), Some("0.11.0"), None));
        assert!(model_blocks(Some("cass-model"), Some("0.10.0"), None));
        assert!(!model_blocks(Some("cass-connectors"), Some("0.11.0"), None));
        assert!(model_blocks(Some("cass-unlisted"), Some("0.11.0"), None));
        assert!(model_blocks(Some("external-helper"), Some("0.11.0"), None));

        let blocks = |name, version, source| {
            dependency_blocks_reuse_with_workspace(
                name,
                version,
                source,
                "coding-agent-search",
                "0.11.0",
                &ws_packages,
            )
        };
        assert!(!blocks(Some("cass-model"), Some("0.11.0"), None));
        assert!(!blocks(Some("cass-connectors"), Some("0.11.0"), None));
        assert!(!blocks(Some("cass-storage"), Some("0.11.0"), None));
        assert!(!blocks(Some("cass-test-support"), Some("0.11.0"), None));
        assert!(blocks(Some("cass-model"), Some("0.10.0"), None));
        assert!(blocks(Some("cass-unlisted"), Some("0.11.0"), None));
        assert!(blocks(Some("external-helper"), Some("0.11.0"), None));
        assert!(blocks(
            Some("franken-agent-detection"),
            Some("0.3.11"),
            None
        ));
        assert!(blocks(
            Some("cass-connectors"),
            Some("0.11.0"),
            Some("git+https://example.invalid/cass-connectors#revision")
        ));
        assert!(blocks(
            Some("cass-model"),
            Some("0.11.0"),
            Some("git+https://example.invalid/cass-model#revision")
        ));
        assert!(!blocks(
            Some("franken-agent-detection"),
            Some("0.3.11"),
            Some("git+https://example.invalid/franken-agent-detection#revision")
        ));
    }

    fn connectors_member_fixture() -> Fixture {
        let fixture = Fixture::new();
        fixture.write(
            "crates/cass-connectors/Cargo.toml",
            b"[package]\nname = \"cass-connectors\"\nversion = \"0.11.0\"\n\n[features]\ndefault = []\n",
        );
        fixture.write(
            "crates/cass-connectors/src/connectors/source_dependencies.rs",
            b"dependencies-v1",
        );
        fixture.write(
            "crates/cass-connectors/src/source_onboarding/conv_map.rs",
            b"conv-map-v1",
        );
        fixture
    }

    #[test]
    fn connectors_source_mutations_are_independent_contract_inputs() {
        for case in [
            "edit-source",
            "add-source",
            "remove-source",
            "edit-conv-map",
            "remove-conv-map",
            "edit-manifest",
        ] {
            let fixture = connectors_member_fixture();
            let original = fixture.stream(&[]);
            match case {
                "edit-source" => fixture.write(
                    "crates/cass-connectors/src/connectors/source_dependencies.rs",
                    b"dependencies-v2",
                ),
                "add-source" => fixture.write(
                    "crates/cass-connectors/src/connectors/new_source.rs",
                    b"new-source",
                ),
                "remove-source" => fs::rename(
                    fixture.0.join("crates/cass-connectors/src/connectors/source_dependencies.rs"),
                    fixture.0.join("removed-connectors-source_dependencies.rs"),
                )
                .unwrap(),
                "edit-conv-map" => fixture.write(
                    "crates/cass-connectors/src/source_onboarding/conv_map.rs",
                    b"conv-map-v2",
                ),
                "remove-conv-map" => fs::rename(
                    fixture.0.join("crates/cass-connectors/src/source_onboarding/conv_map.rs"),
                    fixture.0.join("removed-connectors-conv_map.rs"),
                )
                .unwrap(),
                "edit-manifest" => fixture.write(
                    "crates/cass-connectors/Cargo.toml",
                    b"[package]\nname = \"cass-connectors\"\nversion = \"0.11.0\"\n\n[features]\ndefault = []\ntest-support = []\n",
                ),
                _ => unreachable!("case list and handler diverged"),
            }
            assert_ne!(fixture.stream(&[]), original, "connectors mutation {case}");
        }
    }

    #[test]
    fn workspace_6_and_7_member_cass_crates_allow_source_none_and_reject_invalid() {
        for (members, allowed_members, disallowed_member) in [
            (
                "[\"crates/cass-model\", \"crates/cass-connectors\", \"crates/cass-storage\", \"crates/cass-test-support\", \"crates/cass-viewer-extensions\"]",
                &[
                    "cass-model",
                    "cass-connectors",
                    "cass-storage",
                    "cass-test-support",
                    "cass-viewer-extensions",
                ][..],
                Some("cass-search"),
            ),
            (
                "[\"crates/cass-model\", \"crates/cass-connectors\", \"crates/cass-storage\", \"crates/cass-test-support\", \"crates/cass-viewer-extensions\", \"crates/cass-search\"]",
                &[
                    "cass-model",
                    "cass-connectors",
                    "cass-storage",
                    "cass-test-support",
                    "cass-viewer-extensions",
                    "cass-search",
                ][..],
                None,
            ),
        ] {
            let fixture = Fixture::new();
            fixture.write(
                "Cargo.toml",
                format!(
                    "[workspace]\nmembers = {members}\n\
                     [workspace.package]\nversion = \"0.11.0\"\n\
                     [package]\nname = \"coding-agent-search\"\nversion.workspace = true\n"
                )
                .as_bytes(),
            );
            for pkg in allowed_members {
                fixture.write(
                    &format!("crates/{pkg}/Cargo.toml"),
                    format!("[package]\nname = \"{pkg}\"\nversion = \"0.11.0\"\n").as_bytes(),
                );
            }
            fixture.write(
                "crates/external-helper/Cargo.toml",
                b"[package]\nname = \"external-helper\"\nversion = \"0.11.0\"\n",
            );

            let ws_packages = workspace_internal_packages(&fixture.0, Some("0.11.0"));
            for pkg in allowed_members {
                assert!(
                    ws_packages.contains(&((*pkg).to_string(), "0.11.0".to_string())),
                    "missing {pkg} in {ws_packages:?}"
                );
                assert!(
                    !dependency_blocks_reuse_with_workspace(
                        Some(pkg),
                        Some("0.11.0"),
                        None,
                        "coding-agent-search",
                        "0.11.0",
                        &ws_packages,
                    ),
                    "source=None {pkg} 0.11.0 must be allowed"
                );
                assert!(
                    dependency_blocks_reuse_with_workspace(
                        Some(pkg),
                        Some("0.10.0"),
                        None,
                        "coding-agent-search",
                        "0.11.0",
                        &ws_packages,
                    ),
                    "wrong version for {pkg} must block reuse"
                );
                assert!(
                    dependency_blocks_reuse_with_workspace(
                        Some(pkg),
                        Some("0.11.0"),
                        Some(&format!("git+https://example.invalid/{pkg}#revision")),
                        "coding-agent-search",
                        "0.11.0",
                        &ws_packages,
                    ),
                    "git source for {pkg} must block reuse"
                );
            }
            if let Some(extra) = disallowed_member {
                assert!(
                    dependency_blocks_reuse_with_workspace(
                        Some(extra),
                        Some("0.11.0"),
                        None,
                        "coding-agent-search",
                        "0.11.0",
                        &ws_packages,
                    ),
                    "unlisted member {extra} must block reuse in 6-member workspace"
                );
            }
            assert!(dependency_blocks_reuse_with_workspace(
                Some("external-helper"),
                Some("0.11.0"),
                None,
                "coding-agent-search",
                "0.11.0",
                &ws_packages,
            ));
            assert!(dependency_blocks_reuse_with_workspace(
                Some("cass-unlisted"),
                Some("0.11.0"),
                None,
                "coding-agent-search",
                "0.11.0",
                &ws_packages,
            ));
        }
    }

    #[test]
    fn viewer_extensions_and_search_source_mutations_are_independent_contract_inputs() {
        for (pkg, src_rel, add_rel) in [
            (
                "cass-viewer-extensions",
                "crates/cass-viewer-extensions/src/viewer_extensions/facts.rs",
                "crates/cass-viewer-extensions/src/viewer_extensions/new_fact.rs",
            ),
            (
                "cass-search",
                "crates/cass-search/src/search/query.rs",
                "crates/cass-search/src/search/new_ranker.rs",
            ),
        ] {
            for case in [
                "edit-source",
                "add-source",
                "remove-source",
                "edit-manifest",
            ] {
                let fixture = Fixture::new();
                let manifest_rel = format!("crates/{pkg}/Cargo.toml");
                fixture.write(
                    &manifest_rel,
                    format!("[package]\nname = \"{pkg}\"\nversion = \"0.11.0\"\n\n[features]\ndefault = []\n").as_bytes(),
                );
                fixture.write(src_rel, b"source-v1");
                let original = fixture.stream(&[]);
                let mut watched_before = BTreeSet::new();
                emit_contract(
                    &fixture.0,
                    [],
                    |_| {},
                    |path| {
                        watched_before.insert(path.to_path_buf());
                    },
                )
                .unwrap();
                assert!(watched_before.contains(Path::new(&manifest_rel)));
                assert!(watched_before.contains(Path::new(src_rel)));

                match case {
                    "edit-source" => fixture.write(src_rel, b"source-v2"),
                    "add-source" => fixture.write(add_rel, b"new-source"),
                    "remove-source" => fs::rename(
                        fixture.0.join(src_rel),
                        fixture.0.join(format!("removed-{pkg}.rs")),
                    )
                    .unwrap(),
                    "edit-manifest" => fixture.write(
                        &manifest_rel,
                        format!("[package]\nname = \"{pkg}\"\nversion = \"0.11.0\"\n\n[features]\ndefault = []\ntest-support = []\n").as_bytes(),
                    ),
                    _ => unreachable!("case list and handler diverged"),
                }
                assert_ne!(fixture.stream(&[]), original, "{pkg} mutation {case}");
            }
        }
    }
    #[test]
    fn cass_export_sources_are_excluded_from_contract_and_watches() {
        let fixture = Fixture::new();
        fixture.write(
            "crates/cass-export/Cargo.toml",
            b"[package]\nname = \"cass-export\"\nversion = \"0.11.0\"\n",
        );
        fixture.write("crates/cass-export/src/export.rs", b"export-v1");
        fixture.write(
            "crates/cass-export/src/conversation_view/loader.rs",
            b"loader-v1",
        );
        fixture.write(
            "crates/cass-connectors/Cargo.toml",
            b"[package]\nname = \"cass-connectors\"\nversion = \"0.11.0\"\n",
        );
        fixture.write("crates/cass-connectors/src/lib.rs", b"connectors-v1");

        let mut watched_vec = Vec::new();
        let mut before_bytes = Vec::new();
        emit_contract(
            &fixture.0,
            std::iter::empty::<(String, String)>(),
            |part| before_bytes.extend_from_slice(part),
            |path| watched_vec.push(path.to_path_buf()),
        )
        .expect("emit baseline contract");

        let unique: BTreeSet<_> = watched_vec.iter().cloned().collect();
        assert_eq!(
            watched_vec.len(),
            unique.len(),
            "rerun-if-changed watches must not contain duplicates"
        );
        assert!(
            !unique.iter().any(|p| p.starts_with("crates/cass-export/src")),
            "crates/cass-export/src must not be watched"
        );
        assert!(unique.contains(Path::new("crates/cass-connectors/src/lib.rs")));

        fixture.write("crates/cass-export/src/export.rs", b"export-v2-changed");
        fixture.write("crates/cass-export/src/new_renderer.rs", b"brand-new-ui");
        let mut after_export_edit = Vec::new();
        emit_contract(
            &fixture.0,
            std::iter::empty::<(String, String)>(),
            |part| after_export_edit.extend_from_slice(part),
            |_| {},
        )
        .expect("emit after export edit");
        assert_eq!(before_bytes, after_export_edit);

        fixture.write("crates/cass-connectors/src/lib.rs", b"connectors-v2");
        let mut after_producer_edit = Vec::new();
        emit_contract(
            &fixture.0,
            std::iter::empty::<(String, String)>(),
            |part| after_producer_edit.extend_from_slice(part),
            |_| {},
        )
        .expect("emit after producer edit");
        assert_ne!(before_bytes, after_producer_edit);
    }

    #[test]
    fn resolve_git_watch_paths_handles_regular_worktree_detached_and_archive() {
        let archive = Fixture::new();
        assert!(resolve_git_watch_paths(&archive.0).is_empty());

        let regular = Fixture::new();
        regular.write(".git/HEAD", b"ref: refs/heads/main\n");
        regular.write(".git/refs/heads/main", b"0123456789abcdef\n");
        regular.write(".git/packed-refs", b"# pack-refs\n");
        let reg_watches = resolve_git_watch_paths(&regular.0);
        assert!(reg_watches.contains(&regular.0.join(".git/HEAD")));
        assert!(reg_watches.contains(&regular.0.join(".git/refs/heads/main")));
        assert!(reg_watches.contains(&regular.0.join(".git/packed-refs")));

        let detached = Fixture::new();
        detached.write(".git/HEAD", b"0123456789abcdef0123456789abcdef01234567\n");
        let det_watches = resolve_git_watch_paths(&detached.0);
        assert_eq!(det_watches, vec![detached.0.join(".git/HEAD")]);

        let wt = Fixture::new();
        wt.write("common_git/refs/heads/feature", b"fedcba9876543210\n");
        wt.write("common_git/packed-refs", b"# packed\n");
        wt.write("common_git/worktrees/wt1/HEAD", b"ref: refs/heads/feature\n");
        wt.write("common_git/worktrees/wt1/commondir", b"../..\n");
        wt.write("wt_checkout/.git", b"gitdir: ../common_git/worktrees/wt1\n");
        let wt_watches = resolve_git_watch_paths(&wt.0.join("wt_checkout"));
        assert!(wt_watches.iter().any(|p| p.ends_with("common_git/worktrees/wt1/HEAD")));
        assert!(wt_watches.iter().any(|p| p.ends_with("refs/heads/feature")));
        assert!(wt_watches.iter().any(|p| p.ends_with("packed-refs")));
    }
}
