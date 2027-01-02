//! Source-tree scanners used by architecture and doctor contract tests.

use std::path::{Path, PathBuf};

fn lib_split_is_src_test_only(rel_path: &str) -> bool {
    rel_path.ends_with("_tests.rs")
        || rel_path.ends_with(".tests.rs")
        || rel_path.contains("/tests/")
        || rel_path.ends_with("/tests.rs")
}

fn lib_split_collect_rs_files(dir: &Path, manifest_dir: &Path, out: &mut Vec<(String, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            lib_split_collect_rs_files(&path, manifest_dir, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            let rel = path
                .strip_prefix(manifest_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
            out.push((rel, content));
        }
    }
}

fn lib_split_strip_cfg_test_items(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut item_attr_start: Option<usize> = None;
    let mut item_has_cfg_test = false;
    let mut skipping_until_brace_depth: Option<usize> = None;
    let mut skipping_brace_opened = false;
    let mut skipping_stmt_semicolon_depth: Option<usize> = None;

    let push_slice = |out: &mut String, start: usize, end: usize, active_skip: bool| {
        if !active_skip {
            out.push_str(&source[start..end]);
        }
    };

    while i < len {
        let is_skipping =
            skipping_until_brace_depth.is_some() || skipping_stmt_semicolon_depth.is_some();

        // Comments & strings are scanned atomically so braces/quotes inside them never confuse depth.
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            let start = i;
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            push_slice(&mut out, start, i, is_skipping);
            continue;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            let mut bc = 1usize;
            while i < len && bc > 0 {
                if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    bc += 1;
                    i += 2;
                } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    bc -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            push_slice(&mut out, start, i, is_skipping);
            continue;
        }
        if bytes[i] == b'r' {
            let mut j = i + 1;
            while j < len && bytes[j] == b'#' {
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                let hashes = j - (i + 1);
                let start = i;
                i = j + 1;
                while i < len {
                    if bytes[i] == b'"'
                        && i + 1 + hashes <= len
                        && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
                    {
                        i += 1 + hashes;
                        break;
                    }
                    i += 1;
                }
                push_slice(&mut out, start, i, is_skipping);
                continue;
            }
        }
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            push_slice(&mut out, start, i, is_skipping);
            continue;
        }
        if bytes[i] == b'\'' {
            if i + 2 < len && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                push_slice(&mut out, i, i + 3, is_skipping);
                i += 3;
                continue;
            }
            if i + 3 < len && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                push_slice(&mut out, i, i + 4, is_skipping);
                i += 4;
                continue;
            }
        }

        // At top of an attribute/item at brace_depth == 0
        if !is_skipping
            && brace_depth == 0
            && paren_depth == 0
            && bracket_depth == 0
            && (i == 0 || bytes[i - 1] == b'\n')
        {
            let line_end = source[i..].find('\n').map_or(len, |off| i + off);
            let trimmed = source[i..line_end].trim();
            if trimmed.starts_with("#[") {
                if item_attr_start.is_none() {
                    item_attr_start = Some(out.len());
                }
                if trimmed == "#[cfg(test)]"
                    || trimmed.starts_with("#[cfg(all(test,")
                    || trimmed.starts_with("#[cfg(all(test ")
                    || trimmed == "#[test]"
                {
                    item_has_cfg_test = true;
                }
            } else if trimmed.starts_with("//") || trimmed.is_empty() {
                if trimmed.is_empty() && !item_has_cfg_test {
                    item_attr_start = None;
                }
            } else if item_has_cfg_test {
                if let Some(cut) = item_attr_start.take() {
                    out.truncate(cut);
                }
                item_has_cfg_test = false;
                let rest = trimmed;
                let is_stmt = rest.starts_with("use ")
                    || rest.starts_with("pub use ")
                    || rest.starts_with("pub(crate) use ")
                    || rest.starts_with("const ")
                    || rest.starts_with("pub const ")
                    || rest.starts_with("pub(crate) const ")
                    || rest.starts_with("static ")
                    || rest.starts_with("pub static ")
                    || rest.starts_with("pub(crate) static ")
                    || rest.starts_with("type ")
                    || rest.starts_with("pub type ")
                    || rest.starts_with("pub(crate) type ")
                    || (rest.starts_with("mod ") && rest.ends_with(';'))
                    || (rest.starts_with("pub mod ") && rest.ends_with(';'))
                    || (rest.starts_with("pub(crate) mod ") && rest.ends_with(';'));
                if is_stmt && !rest.contains("const fn ") {
                    skipping_stmt_semicolon_depth = Some(brace_depth);
                } else {
                    skipping_until_brace_depth = Some(brace_depth);
                    skipping_brace_opened = false;
                }
            } else {
                item_attr_start = None;
            }
        }

        let ch = bytes[i];
        let mut ended_skip = false;
        if ch == b'{' {
            brace_depth += 1;
            if skipping_until_brace_depth.is_some() {
                skipping_brace_opened = true;
            }
        } else if ch == b'}' {
            brace_depth = brace_depth.saturating_sub(1);
            if let Some(target) = skipping_until_brace_depth
                && skipping_brace_opened
                && brace_depth == target
            {
                skipping_until_brace_depth = None;
                skipping_brace_opened = false;
                ended_skip = true;
            }
        } else if ch == b'(' {
            paren_depth += 1;
        } else if ch == b')' {
            paren_depth = paren_depth.saturating_sub(1);
        } else if ch == b'[' {
            bracket_depth += 1;
        } else if ch == b']' {
            bracket_depth = bracket_depth.saturating_sub(1);
        } else if ch == b';' && paren_depth == 0 && bracket_depth == 0 {
            if let Some(target) = skipping_stmt_semicolon_depth
                && brace_depth == target
            {
                skipping_stmt_semicolon_depth = None;
                ended_skip = true;
            } else if let Some(target) = skipping_until_brace_depth
                && !skipping_brace_opened
                && brace_depth == target
            {
                skipping_until_brace_depth = None;
                ended_skip = true;
            }
        }

        if !is_skipping && !ended_skip {
            let next_i = i + source[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&source[i..next_i]);
            i = next_i;
        } else {
            i += source[i..].chars().next().map_or(1, char::len_utf8);
        }
    }

    out
}

pub fn lib_split_all_sources() -> Vec<(String, String)> {
    let manifest_dir = crate::subsystem_coverage_matrix::workspace_paths::workspace_root();
    let mut files = Vec::new();
    let lib_path = crate::subsystem_coverage_matrix::workspace_paths::resolve_workspace_source_file(
        &manifest_dir,
        "src/lib.rs",
    );
    let lib_src = std::fs::read_to_string(&lib_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", lib_path.display()));
    files.push(("src/lib.rs".to_string(), lib_src));
    let mut subdirs = Vec::new();
    for src_dir in
        crate::subsystem_coverage_matrix::workspace_paths::workspace_source_dirs(&manifest_dir)
    {
        for dir_name in ["cli_root", "lib_doctor", "cli_app"] {
            let dir = src_dir.join(dir_name);
            if dir.is_dir() {
                lib_split_collect_rs_files(&dir, &manifest_dir, &mut subdirs);
            }
        }
    }
    subdirs.sort_by(|a, b| a.0.cmp(&b.0));
    files.extend(subdirs);
    files
}

pub fn lib_split_production_sources() -> Vec<(String, String)> {
    lib_split_all_sources()
        .into_iter()
        .filter(|(rel_path, _)| !lib_split_is_src_test_only(rel_path))
        .map(|(rel_path, content)| (rel_path, lib_split_strip_cfg_test_items(&content)))
        .collect()
}

pub fn lib_split_production_concat_source() -> String {
    lib_split_production_sources()
        .into_iter()
        .map(|(_, content)| content)
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod n93_a01_005_oob_regression_tests {
    use super::*;

    #[test]
    fn n93_a01_005_trailing_line_comment_without_newline_does_not_panic() {
        let src = "fn ok() {}\n// trailing comment without newline";
        let stripped = lib_split_strip_cfg_test_items(src);
        assert!(stripped.contains("fn ok()"));
    }

    #[test]
    fn n94_bh_cass_057_line_comment_with_brace_inside_cfg_test_kills_newline_mutant() {
        let src = concat!(
            "pub fn prod_before() {}
",
            "#[cfg(test)]
",
            "mod tests {
",
            "    // } fake closing brace inside line comment
",
            "    fn secret_test_helper() { let x = 1; }
",
            "}
",
            "pub fn prod_after() {}
",
        );
        let stripped = lib_split_strip_cfg_test_items(src);
        assert!(stripped.contains("prod_before"));
        assert!(stripped.contains("prod_after"));
        assert!(
            !stripped.contains("secret_test_helper"),
            "line comment containing '}}' must not prematurely terminate #[cfg(test)] skip"
        );
    }
}

#[cfg(test)]
mod n96_source_scanner_oracles {
    use super::lib_split_strip_cfg_test_items;

    #[test]
    fn n96_cass_058_nested_block_comment_does_not_consume_following_items() {
        let source = "
pub fn visible_before() {}
/* outer /* fake close with } */ next outer segment */
#[cfg(test)]
mod checks { fn test_only_nested_case() {} }
pub fn visible_after() {}
";
        let result = lib_split_strip_cfg_test_items(source);
        assert!(result.contains("visible_before"));
        assert!(result.contains("visible_after"));
        assert!(
            !result.contains("test_only_nested_case"),
            "scanner must resume after the balanced nested comment and remove the test item"
        );
    }

    #[test]
    fn n96_cass_059_raw_string_with_embedded_quote_and_brace_is_atomic() {
        let source = r###"
pub fn visible_before() {}
#[cfg(test)]
mod checks {
    const TEXT: &str = r##"quote " and } /* not a comment */"##;
    fn test_only_after_string() {}
}
pub fn visible_after() {}
"###;
        let result = lib_split_strip_cfg_test_items(source);
        assert!(result.contains("visible_before"));
        assert!(result.contains("visible_after"));
        assert!(
            !result.contains("test_only_after_string"),
            "a brace inside a fenced raw string must not close the enclosing test item"
        );
    }
}
