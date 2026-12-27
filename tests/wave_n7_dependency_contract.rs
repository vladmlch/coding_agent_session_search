//! Permanent Wave N.7 dependency-contract and binary-provenance guard
//! preventing recurrence of DEF-N7-CASS-00A (stale build.rs pins) and
//! DEF-N7-CASS-00B (stale tools/cass-text pins / drifted Cargo.lock).

use std::collections::BTreeSet;
use std::path::Path;

fn extract_revs(text: &str, repo_marker: &str) -> BTreeSet<String> {
    let mut revs = BTreeSet::new();
    for line in text.lines() {
        if !line.contains(repo_marker) {
            continue;
        }
        // Match rev = "<40hex>" or rev=<40hex>
        for pat in ["rev = \"", "rev=\"", "rev="] {
            if let Some(idx) = line.find(pat) {
                let rest = &line[idx + pat.len()..];
                let hex: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
                if hex.len() == 40 {
                    revs.insert(hex);
                }
            }
        }
    }
    revs
}

fn extract_build_rs_hex_revs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in text.split('"') {
        if tok.len() == 40 && tok.chars().all(|c| c.is_ascii_hexdigit()) {
            out.push(tok.to_string());
        }
    }
    out
}

fn verify_contract(
    root_toml: &str,
    root_lock: &str,
    build_rs: &str,
    text_toml: &str,
    text_lock: &str,
) -> Result<(String, String), String> {
    let fs_root = extract_revs(root_toml, "frankensearch");
    let fad_root = extract_revs(root_toml, "franken_agent_detection");
    if fs_root.len() != 1 {
        return Err(format!("root Cargo.toml must pin exactly 1 frankensearch rev, got {:?}", fs_root));
    }
    if fad_root.len() != 1 {
        return Err(format!("root Cargo.toml must pin exactly 1 franken_agent_detection rev, got {:?}", fad_root));
    }
    let fs_rev = fs_root.into_iter().next().unwrap();
    let fad_rev = fad_root.into_iter().next().unwrap();

    // Check root Cargo.lock
    let fs_lock = extract_revs(root_lock, "frankensearch");
    let fad_lock = extract_revs(root_lock, "franken_agent_detection");
    if !fs_lock.contains(&fs_rev) || fs_lock.len() != 1 {
        return Err(format!("root Cargo.lock frankensearch drift: expected {}, got {:?}", fs_rev, fs_lock));
    }
    if !fad_lock.contains(&fad_rev) || fad_lock.len() != 1 {
        return Err(format!("root Cargo.lock FAD drift: expected {}, got {:?}", fad_rev, fad_lock));
    }

    // Check build.rs contract (DEF-N7-CASS-00A)
    let build_revs = extract_build_rs_hex_revs(build_rs);
    if !build_revs.iter().any(|r| r == &fs_rev) {
        return Err(format!("build.rs missing frankensearch rev {}", fs_rev));
    }
    if !build_revs.iter().any(|r| r == &fad_rev) {
        return Err(format!("build.rs missing franken_agent_detection rev {}", fad_rev));
    }
    for r in &build_revs {
        if r != &fs_rev && r != &fad_rev {
            return Err(format!("build.rs contains stale/mismatched 40-hex rev {}", r));
        }
    }

    // Check tools/cass-text/Cargo.toml & Cargo.lock (DEF-N7-CASS-00B)
    let fs_text = extract_revs(text_toml, "frankensearch");
    let fad_text = extract_revs(text_toml, "franken_agent_detection");
    if fs_text.len() != 1 || !fs_text.contains(&fs_rev) {
        return Err(format!("tools/cass-text/Cargo.toml frankensearch drift: expected {}, got {:?}", fs_rev, fs_text));
    }
    if fad_text.len() != 1 || !fad_text.contains(&fad_rev) {
        return Err(format!("tools/cass-text/Cargo.toml FAD drift: expected {}, got {:?}", fad_rev, fad_text));
    }
    let fs_tlock = extract_revs(text_lock, "frankensearch");
    let fad_tlock = extract_revs(text_lock, "franken_agent_detection");
    if fs_tlock.len() != 1 || !fs_tlock.contains(&fs_rev) {
        return Err(format!("tools/cass-text/Cargo.lock frankensearch drift: expected {}, got {:?}", fs_rev, fs_tlock));
    }
    if fad_tlock.len() != 1 || !fad_tlock.contains(&fad_rev) {
        return Err(format!("tools/cass-text/Cargo.lock FAD drift: expected {}, got {:?}", fad_rev, fad_tlock));
    }

    Ok((fs_rev, fad_rev))
}

#[test]
fn wave_n7_dependency_contract_root_and_cass_text_match() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf();
    let root_toml = std::fs::read_to_string(repo_root.join("Cargo.toml")).unwrap();
    let root_lock = std::fs::read_to_string(repo_root.join("Cargo.lock")).unwrap();
    let build_rs = std::fs::read_to_string(repo_root.join("build.rs")).unwrap();
    let text_toml = std::fs::read_to_string(repo_root.join("tools/cass-text/Cargo.toml")).unwrap();
    let text_lock = std::fs::read_to_string(repo_root.join("tools/cass-text/Cargo.lock")).unwrap();

    let (fs_rev, fad_rev) = verify_contract(&root_toml, &root_lock, &build_rs, &text_toml, &text_lock)
        .expect("workspace and cass-text dependency contracts must match identically");

    // Mandatory negative control 1 (DEF-N7-CASS-00A): stale revision in build.rs MUST fail
    let stale_build = build_rs.replace(&fs_rev, "7e868e2b652ac068422998178e97c69e636881ff");
    let err_a = verify_contract(&root_toml, &root_lock, &stale_build, &text_toml, &text_lock)
        .expect_err("stale build.rs rev must be rejected by contract check");
    assert!(err_a.contains("build.rs"), "unexpected error: {err_a}");

    // Mandatory negative control 2 (DEF-N7-CASS-00B): stale revision in tools/cass-text/Cargo.toml MUST fail
    let stale_text = text_toml.replace(&fad_rev, "da3573d597d05f89185875a195e62cc50478f8d1");
    let err_b = verify_contract(&root_toml, &root_lock, &build_rs, &stale_text, &text_lock)
        .expect_err("stale cass-text Cargo.toml rev must be rejected by contract check");
    assert!(err_b.contains("cass-text/Cargo.toml"), "unexpected error: {err_b}");

    eprintln!("WAVE_N7_DEPENDENCY_CONTRACT_PASS fs={fs_rev} fad={fad_rev} neg_controls=2");
}
