//! Pure, zero-dependency query group nesting depth guard shared by `cass-search`
//! and `cass-viewer-bridge`.

/// Maximum allowed grouping parenthesis nesting depth in a CASS query.
pub const MAX_QUERY_NESTING_DEPTH: usize = 128;

/// A query whose group nesting exceeds [`MAX_QUERY_NESTING_DEPTH`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryDepthExceeded {
    /// The nesting depth the lexer read.
    pub depth: usize,
    /// The limit the query exceeded ([`MAX_QUERY_NESTING_DEPTH`]).
    pub limit: usize,
}

impl std::fmt::Display for QueryDepthExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "query nesting depth {} exceeds the limit of {} groups",
            self.depth, self.limit
        )
    }
}

impl std::error::Error for QueryDepthExceeded {}

/// Compute the maximum grouping parenthesis nesting depth using the same rules
/// as the CASS boolean query lexer: `(` opens a group at word start, `)` closes
/// one while a group is open, and double-quoted phrases are opaque.
pub fn query_nesting_depth(raw: &str) -> usize {
    let mut chars = raw.chars().peekable();
    let mut in_phrase = false;
    let mut at_word_start = true;
    let mut open_groups = 0_usize;
    let mut max_depth = 0_usize;
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                in_phrase = !in_phrase;
                at_word_start = true;
            }
            _ if in_phrase => {}
            '(' if at_word_start => {
                open_groups += 1;
                max_depth = max_depth.max(open_groups);
            }
            ')' if open_groups > 0 => {
                open_groups -= 1;
                at_word_start = true;
            }
            ' ' | '\t' | '\n' => {
                at_word_start = true;
            }
            '&' | '|' if chars.peek() == Some(&ch) => {
                chars.next();
                at_word_start = true;
            }
            '-' if at_word_start => {}
            _ => {
                at_word_start = false;
            }
        }
    }
    max_depth
}

/// Refuse a query nested deeper than [`MAX_QUERY_NESTING_DEPTH`] before any
/// search lane runs.
pub fn ensure_query_nesting_depth(query: &str) -> Result<(), QueryDepthExceeded> {
    let depth = query_nesting_depth(query);
    if depth > MAX_QUERY_NESTING_DEPTH {
        return Err(QueryDepthExceeded {
            depth,
            limit: MAX_QUERY_NESTING_DEPTH,
        });
    }
    Ok(())
}
