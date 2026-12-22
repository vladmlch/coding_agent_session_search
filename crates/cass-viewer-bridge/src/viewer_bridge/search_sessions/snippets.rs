//! Bounded snippets around an already-proven positive witness.
//!
//! Adapted from local-archive 7b1137f5c. This module changes presentation only:
//! it uses the current LiteralMatcher semantics and the existing bounded
//! region hydration. It does not expand membership or read additional text.

use super::dsl::LiteralMatcher;

const WITNESS_SNIPPET_MAX_CHARS: usize = 160;
const WITNESS_SNIPPET_SNAP_MARGIN: usize = 16;

fn is_snippet_punct_boundary(ch: char) -> bool {
    matches!(
        ch,
        '.' | '!' | '?' | ';' | ',' | ':' | '。' | '！' | '？' | '、' | '；' | '：'
    )
}

fn prefix_witness_snippet(text: &str) -> String {
    let budget = WITNESS_SNIPPET_MAX_CHARS.saturating_sub(1);
    let chars: Vec<(usize, char)> = text.char_indices().take(budget + 1).collect();
    if chars.len() <= budget {
        return text.to_owned();
    }
    let mut end = budget;
    let min_snap = end.saturating_sub(WITNESS_SNIPPET_SNAP_MARGIN);
    for idx in (min_snap..=end).rev() {
        if chars[idx].1.is_whitespace() {
            end = idx;
            break;
        }
        if idx > 0 && is_snippet_punct_boundary(chars[idx - 1].1) {
            end = idx;
            break;
        }
    }
    while end > 0 && chars[end - 1].1.is_whitespace() {
        end -= 1;
    }
    if end == 0 {
        end = budget;
    }
    let end_byte = chars[end].0;
    let mut out = String::with_capacity(end_byte + '…'.len_utf8());
    out.push_str(&text[..end_byte]);
    if end_byte < text.len() {
        out.push('…');
    }
    out
}

/// At most 160 Unicode scalars, including any ellipses. Short regions are
/// verbatim. If bounded hydration does not include the witness, use the
/// leading preview; never load the whole body just to render a snippet.
pub(super) fn format_witness_snippet(text: &str, matcher: Option<&LiteralMatcher>) -> String {
    if text.chars().nth(WITNESS_SNIPPET_MAX_CHARS).is_none() {
        return text.to_owned();
    }
    let Some((match_start, match_end)) = matcher.and_then(|m| m.find_earliest_match_span(text))
    else {
        return prefix_witness_snippet(text);
    };

    let inner_budget = WITNESS_SNIPPET_MAX_CHARS.saturating_sub(2).max(1);
    // A matched token/phrase may itself be huge. Retain only enough scalar
    // offsets to bound the output instead of allocating the complete match.
    let match_chars: Vec<(usize, char)> = text[match_start..match_end]
        .char_indices()
        .take(inner_budget + 1)
        .map(|(rel, ch)| (match_start + rel, ch))
        .collect();
    if match_chars.len() > inner_budget {
        let end_byte = match_chars[inner_budget].0;
        let mut out = String::new();
        if match_start > 0 {
            out.push('…');
        }
        out.push_str(&text[match_start..end_byte]);
        out.push('…');
        return out;
    }

    let mut left_rev: Vec<(usize, char)> = text[..match_start]
        .char_indices()
        .rev()
        .take(inner_budget)
        .collect();
    left_rev.reverse();
    let m_start_idx = left_rev.len();
    let m_end_idx = m_start_idx + match_chars.len();
    let right_chars = text[match_end..]
        .char_indices()
        .take(inner_budget)
        .map(|(rel, ch)| (match_end + rel, ch));
    let mut local = left_rev;
    local.extend(match_chars);
    local.extend(right_chars);

    let total_local = local.len();
    let end_byte_of_local = local.last().map_or(0, |(idx, ch)| idx + ch.len_utf8());
    let at_text_start = local.first().is_some_and(|(idx, _)| *idx == 0);
    let at_text_end = end_byte_of_local == text.len();
    let match_len = m_end_idx - m_start_idx;
    let (mut start, mut end) = if match_len >= inner_budget {
        (m_start_idx, (m_start_idx + inner_budget).min(total_local))
    } else {
        let pad = inner_budget - match_len;
        let want_left = pad / 2;
        let want_right = pad - want_left;
        if at_text_start && m_start_idx <= want_left {
            let budget = WITNESS_SNIPPET_MAX_CHARS.saturating_sub(1).min(total_local);
            (0, budget)
        } else if at_text_end && total_local - m_end_idx <= want_right {
            let budget = WITNESS_SNIPPET_MAX_CHARS.saturating_sub(1).min(total_local);
            (total_local.saturating_sub(budget), total_local)
        } else {
            (
                m_start_idx.saturating_sub(want_left),
                (m_end_idx + want_right).min(total_local),
            )
        }
    };

    if !(at_text_start && start == 0) && start < m_start_idx {
        let max_snap = (start + WITNESS_SNIPPET_SNAP_MARGIN).min(m_start_idx);
        for idx in start..max_snap {
            let prev = idx.checked_sub(1).map(|p| local[p].1);
            if prev.is_some_and(|ch| ch.is_whitespace() || is_snippet_punct_boundary(ch)) {
                start = idx;
                break;
            }
        }
        while start < m_start_idx && local[start].1.is_whitespace() {
            start += 1;
        }
    }
    if !(at_text_end && end == total_local) && end > m_end_idx {
        let min_snap = end
            .saturating_sub(WITNESS_SNIPPET_SNAP_MARGIN)
            .max(m_end_idx);
        for idx in (min_snap..=end).rev() {
            if idx < total_local && local[idx].1.is_whitespace() {
                end = idx;
                break;
            }
            if idx > m_end_idx && is_snippet_punct_boundary(local[idx - 1].1) {
                end = idx;
                break;
            }
        }
        while end > m_end_idx && local[end - 1].1.is_whitespace() {
            end -= 1;
        }
    }
    if start >= end {
        return prefix_witness_snippet(text);
    }
    let start_byte = local[start].0;
    let end_byte = if end < total_local {
        local[end].0
    } else {
        end_byte_of_local
    };
    let mut out = String::new();
    if start_byte > 0 {
        out.push('…');
    }
    out.push_str(&text[start_byte..end_byte]);
    if end_byte < text.len() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn witness_spans_preserve_exact_and_prefix_token_boundaries() {
        let text = "before İSTANBUL_marker foo-bar baz after";
        let exact = LiteralMatcher::new("İstanbul marker", true);
        assert!(exact.matches(text));
        let span = exact
            .find_earliest_match_span(text)
            .expect("Unicode phrase");
        assert_eq!(&text[span.0..span.1], "İSTANBUL_marker");
        let prefix = LiteralMatcher::new("bar", false);
        assert!(prefix.matches(text));
        let span = prefix.find_earliest_match_span(text).expect("prefix term");
        assert_eq!(&text[span.0..span.1], "bar");
        assert!(
            LiteralMatcher::new("foo baz", true)
                .find_earliest_match_span(text)
                .is_none()
        );
        assert!(
            LiteralMatcher::new("ar", false)
                .find_earliest_match_span(text)
                .is_none()
        );
    }

    #[test]
    fn witness_snippet_centered_past_char_500_without_utf8_panic() {
        let prefix = "alpha beta 🚀 gamma ".repeat(35);
        let suffix = " delta epsilon 🧩 zeta".repeat(20);
        let text = format!("{prefix}target_needle_token{suffix}");
        let snippet = format_witness_snippet(
            &text,
            Some(&LiteralMatcher::new("target_needle_token", false)),
        );
        assert!(snippet.contains("target_needle_token"));
        assert!(snippet.starts_with('…') && snippet.ends_with('…'));
        assert!(snippet.chars().count() <= WITNESS_SNIPPET_MAX_CHARS);
    }

    #[test]
    fn witness_snippet_original_offsets_survive_unicode_lowercase_expansion() {
        let prefix = "İzmir İstanbul ".repeat(40);
        let text = format!(
            "{prefix}Checkpoint_Alpha{}",
            " devam ediyor metin".repeat(20)
        );
        let matcher = LiteralMatcher::new("checkpoint alpha", true);
        let span = matcher
            .find_earliest_match_span(&text)
            .expect("exact phrase span");
        assert_eq!(&text[span.0..span.1], "Checkpoint_Alpha");
        let snippet = format_witness_snippet(&text, Some(&matcher));
        assert!(snippet.contains("Checkpoint_Alpha"));
        assert!(snippet.starts_with('…') && snippet.ends_with('…'));
        assert!(snippet.chars().count() <= WITNESS_SNIPPET_MAX_CHARS);
    }

    #[test]
    fn witness_snippet_short_verbatim_and_absent_witness_fallback() {
        let short = "the fluxcap release note";
        assert_eq!(
            format_witness_snippet(short, Some(&LiteralMatcher::new("fluxcap", false))),
            short
        );
        let fallback = format_witness_snippet(
            &"word ".repeat(60),
            Some(&LiteralMatcher::new("missing", false)),
        );
        assert!(fallback.ends_with('…'));
        assert!(!fallback.starts_with('…'));
        assert!(fallback.chars().count() <= WITNESS_SNIPPET_MAX_CHARS);
    }

    #[test]
    fn witness_snippet_bounds_a_single_oversized_matching_token() {
        let text = format!("{}marker{} tail", "pad ".repeat(100), "x".repeat(8192));
        let snippet = format_witness_snippet(&text, Some(&LiteralMatcher::new("marker", false)));
        assert!(snippet.contains("marker"));
        assert!(snippet.starts_with('…') && snippet.ends_with('…'));
        assert!(snippet.chars().count() <= WITNESS_SNIPPET_MAX_CHARS);
    }
}
