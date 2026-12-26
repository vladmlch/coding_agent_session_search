//! Projection check for bringing stored messages up to the current redaction
//! policy (GH #622) without `fsqlite` — pure `rusqlite` 0.40.2 + `blake3`.

use cass_model::resource_plan::redact_secrets::REDACTED;

fn appears_in(stored: &str, source: &str) -> bool {
    if !stored.contains(REDACTED) {
        return stored == source;
    }
    let mut parts: Vec<&str> = stored.split(REDACTED).collect();
    let mut rest = source;
    if !stored.starts_with(REDACTED) {
        let first = parts.remove(0);
        let Some(after_first) = rest.strip_prefix(first) else {
            return false;
        };
        rest = after_first;
    }
    if !stored.ends_with(REDACTED) {
        let last = parts.pop().unwrap_or("");
        let Some(before_last) = rest.strip_suffix(last) else {
            return false;
        };
        rest = before_last;
    }
    for part in parts {
        if part.is_empty() {
            continue;
        }
        let Some(offset) = rest.find(part) else {
            return false;
        };
        rest = &rest[offset + part.len()..];
    }
    true
}

/// Could an earlier policy have stored `stored` for the source text `source`?
/// Accepts quotes (`"[REDACTED]"`), JSON-escaped quotes (`\"[REDACTED]\"`),
/// and the doubled bracket left by an earlier double-mask (`[REDACTED]]`).
pub fn is_projection_of(stored: &str, source: &str) -> bool {
    let policy_forms = [
        format!("\\\"{REDACTED}\\\""),
        format!("\"{REDACTED}\""),
        format!("{REDACTED}]"),
    ];
    let unquoted = policy_forms
        .iter()
        .any(|form| stored.contains(form.as_str()))
        .then(|| {
            policy_forms.iter().fold(stored.to_owned(), |text, form| {
                text.replace(form.as_str(), REDACTED)
            })
        });
    let shown = || std::iter::once(stored).chain(unquoted.as_deref());
    if shown().any(|candidate| appears_in(candidate, source)) {
        return true;
    }
    if !source.contains(['{', '[']) {
        return false;
    }
    let compact = |text: &str| -> String {
        text.chars()
            .filter(|character| !character.is_whitespace())
            .collect()
    };
    let source_compact = compact(source);
    shown().any(|candidate| appears_in(&compact(candidate), &source_compact))
}

/// Conditionally replace a stored message body in place on a writable
/// `rusqlite::Connection`, only if the current row still hashes to
/// `expected_old_hash`. Preserves the message row ID and enforces fail-closed
/// conflict detection.
#[allow(dead_code)]
pub(crate) fn replace_masked_row_if_approved(
    conn: &rusqlite::Connection,
    message_id: i64,
    expected_old_hash: &blake3::Hash,
    new_content: &str,
) -> rusqlite::Result<bool> {
    let current: Option<String> = match conn.query_row(
        "SELECT content FROM messages WHERE id = ?1",
        rusqlite::params![message_id],
        |row| row.get(0),
    ) {
        Ok(value) => Some(value),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(err) => return Err(err),
    };
    let Some(current) = current else {
        return Ok(false);
    };
    if blake3::hash(current.as_bytes()) != *expected_old_hash {
        return Ok(false);
    }
    let updated = conn.execute(
        "UPDATE messages SET content = ?1 WHERE id = ?2",
        rusqlite::params![new_content, message_id],
    )?;
    Ok(updated == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cass_model::resource_plan::redact_secrets::redact_content;

    #[test]
    fn is_projection_of_accepts_older_policy_forms() {
        for (stored, source) in [
            (
                "  55: prefersReducedMotion\": \"[REDACTED]\",\n  56: \"a\": 1,\n",
                "  55: prefersReducedMotion\": true,\n  56: \"a\": 1,\n",
            ),
            (
                "a.py:10:    expected_token = \"[REDACTED]\"\n",
                "a.py:10:    expected_token = {\na.py:12:        \"note\": \"walrus\",\na.py:40:    ]\n",
            ),
            (
                r#"{"output":"  55: \"password\": \"[REDACTED]\",\n  56: \"a\": 1"}"#,
                r#"{"output":"  55: \"password\": true,\n  56: \"a\": 1"}"#,
            ),
            (
                "export [REDACTED]]\nother line stays",
                "export API_KEY=sk-ant-abc0123456789\nother line stays",
            ),
            (
                "| `    > [REDACTED]] / next` |",
                "| `    > authorization: Bearer abc.def.ghi / next` |",
            ),
        ] {
            assert!(is_projection_of(stored, source), "{stored} from {source}");
        }
    }

    #[test]
    fn is_projection_of_rejects_edited_rows() {
        for (stored, source) in [
            ("say \"hi\" [REDACTED]", "say hi x"),
            ("k = \"[REDACTED]\" x", "k = 1 y"),
            ("k = \"[REDACTED]\"\n", "j = true\n"),
            (r#"{"a":"[REDACTED]","b":2}"#, r#"{"a":1,"b":3}"#),
            (
                r#"{"output":"\"password\": \"[REDACTED]\", \"a\": 1"}"#,
                r#"{"output":"\"password\": true, \"a\": 2"}"#,
            ),
            (
                "export [REDACTED]]\nother line changed",
                "export API_KEY=sk-ant-abc0123456789\nother line stays",
            ),
            ("a ]b [REDACTED]", "a b c"),
        ] {
            assert!(!is_projection_of(stored, source), "{stored} from {source}");
        }
    }

    #[test]
    fn this_builds_own_masks_are_projections_of_their_source() {
        let failing: Vec<(String, String)> = [
            "export API_KEY=sk-ant-abcdefghijklmnopqrstuvwxyz0123456789\nother line stays",
            "password: hunter2hunter2\nnext line",
            r#"{"type":"function_call_output","output":"  55: \"password\": 12345678,\n  56: \"a\": 1,\n"}"#,
            r#"{"output":"{\"a\": 1, \"note\": \"walrus\", \"pin\": 7319}"}"#,
            r#"{"output":"     1\t{\n     2\t  \"note\": \"walrus\",\n     3\t  \"password\": \"pw9\"\n"}"#,
            "  12\t{\"password\":\n  13\t  \"pw9\",\n  14\t \"note\": 1",
            r#"{"note": "walrus", "body": "{\"password\": \"pw9\", \"pin\": 7}", "b": [1"#,
        ]
        .into_iter()
        .filter_map(|source| {
            let stored = redact_content(source);
            assert_ne!(stored, source, "nothing to mask in {source}");
            (!is_projection_of(&stored, source)).then(|| (stored, source.to_owned()))
        })
        .collect();
        assert!(failing.is_empty(), "stored, source: {failing:#?}");
    }
}
