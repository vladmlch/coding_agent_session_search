use anyhow::{Context, Result};
use frankensearch::lexical_tantivy::cass_sanitize_query as fs_cass_sanitize_query;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use super::SearchSqliteConnection;
use super::types::SearchHit;
use crate::franken_sync::compat::{ParamValue, RowExt};

#[cfg(test)]
pub(in crate::search::query) struct SearchSqliteFixture(Option<SearchSqliteConnection>);

#[cfg(test)]
impl SearchSqliteFixture {
    pub(in crate::search::query) fn in_memory() -> Result<Self, crate::franken_sync::FrankenError> {
        SearchSqliteConnection::open_sync(":memory:").map(|conn| Self(Some(conn)))
    }

    pub(in crate::search::query) fn into_connection(mut self) -> SearchSqliteConnection {
        self.0
            .take()
            .expect("search sqlite fixture connection must be present")
    }

    pub(in crate::search::query) fn connection(&self) -> &SearchSqliteConnection {
        self.0
            .as_ref()
            .expect("search sqlite fixture connection must be present")
    }

    pub(in crate::search::query) fn execute(
        &self,
        sql: &str,
    ) -> Result<usize, crate::franken_sync::FrankenError> {
        self.connection().execute_sync(sql)
    }

    pub(in crate::search::query) fn execute_with_params(
        &self,
        sql: &str,
        params: &[crate::franken_sync::SqliteValue],
    ) -> Result<usize, crate::franken_sync::FrankenError> {
        self.connection().execute_with_params_sync(sql, params)
    }

    pub(in crate::search::query) fn execute_batch(
        &self,
        sql: &str,
    ) -> Result<(), crate::franken_sync::FrankenError> {
        self.connection().execute_batch_sync(sql)
    }

    pub(in crate::search::query) fn execute_compat(
        &self,
        sql: &str,
        params: &[ParamValue],
    ) -> Result<usize, crate::franken_sync::FrankenError> {
        let values = crate::franken_sync::compat::param_slice_to_values(params);
        self.connection().execute_with_params_sync(sql, &values)
    }
}

#[cfg(test)]
impl std::ops::Deref for SearchSqliteFixture {
    type Target = SearchSqliteConnection;

    fn deref(&self) -> &Self::Target {
        self.connection()
    }
}

#[cfg(test)]
impl Drop for SearchSqliteFixture {
    fn drop(&mut self) {
        if let Some(mut conn) = self.0.take()
            && let Err(error) = conn.close_without_checkpoint_sync()
        {
            tracing::warn!(target: "coding_agent_search::search::query::sqlite_hydration", %error, "failed to close search sqlite fixture owner");
        }
    }
}

/// Read snapshot whose rollback obligation remains on the dedicated owner.
///
/// Search hydration deliberately takes an explicit transaction so related
/// message and conversation queries observe one archive generation. The
/// guard makes early-return/error paths rollback on the same worker that owns
/// the connection.
pub(in crate::search::query) struct SearchReadTransaction<'conn> {
    pub(in crate::search::query) conn: &'conn SearchSqliteConnection,
    pub(in crate::search::query) active: bool,
}

impl<'conn> SearchReadTransaction<'conn> {
    pub(in crate::search::query) fn begin(
        conn: &'conn SearchSqliteConnection,
    ) -> Result<Self, crate::franken_sync::FrankenError> {
        conn.begin_transaction_sync()?;
        Ok(Self { conn, active: true })
    }

    pub(in crate::search::query) fn query_map_collect<T, F>(
        &self,
        sql: &str,
        params: &[ParamValue],
        map: F,
    ) -> Result<Vec<T>, crate::franken_sync::FrankenError>
    where
        F: FnMut(&crate::franken_sync::Row) -> Result<T, crate::franken_sync::FrankenError>,
    {
        self.conn.query_map_collect(sql, params, map)
    }

    pub(in crate::search::query) fn rollback(
        &mut self,
    ) -> Result<(), crate::franken_sync::FrankenError> {
        self.conn.rollback_transaction_sync()?;
        self.active = false;
        Ok(())
    }
}

impl Drop for SearchReadTransaction<'_> {
    fn drop(&mut self) {
        if self.active
            && let Err(error) = self.conn.rollback_transaction_sync()
        {
            tracing::warn!(
                target: "coding_agent_search::search::query::sqlite_hydration",
                %error,
                "failed to roll back search hydration read transaction"
            );
        }
    }
}

pub(in crate::search::query) type TantivyContentExactKey = (i64, i64);
pub(in crate::search::query) type TantivyContentFallbackKey = (String, String, i64);
pub(in crate::search::query) type TantivyHydratedContentMaps = (
    HashMap<TantivyContentExactKey, String>,
    HashMap<TantivyContentFallbackKey, String>,
);
pub(in crate::search::query) type SqliteFtsHydratedRow = (
    i64,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
);
pub(in crate::search::query) type SqliteFtsMessageRow = (
    i64,
    String,
    String,
    String,
    String,
    String,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
);

// Keep fallback hydration IN-lists below SQLite's bind-variable ceiling so
// large pages do not turn into empty fallback result sets.
pub(in crate::search::query) const SQLITE_FTS5_HYDRATE_PARAM_CHUNK: usize = 30_000;
pub(in crate::search::query) const SQLITE_MAX_VARIABLE_NUMBER: usize = 32_766;
pub(in crate::search::query) const SQLITE_FTS5_POST_FILTER_SCAN_CHUNK: usize = 1_024;
pub(in crate::search::query) const SQLITE_FTS5_POST_FILTER_SCAN_LIMIT: usize = 30_000;
// Source-table fallback scans the complete read snapshot while materializing
// at most this many raw message rows at once.
pub(in crate::search::query) const SQLITE_MESSAGE_SCAN_FALLBACK_PAGE_ROWS: usize = 1_024;
pub(in crate::search::query) const SEARCH_SQLITE_HYDRATION_CACHE_KIB: i64 = 4_096;
pub(in crate::search::query) const SEMANTIC_EXACT_CHUNK_OVERFETCH_MULTIPLIER: usize = 4;

/// Probe the forget-derived debt marker without retaining the search lane's
/// shared hydration connection. Lexical fast paths must not pay for the
/// shared connection merely to learn that no deletion debt exists; when the
/// marker is pending, dispatch opens that connection explicitly and filters
/// every candidate against canonical SQLite.
///
/// The probe follows the same strict/plain read-only policy as search
/// hydration, but without the shared connection's hydration pragmas or schema
/// recovery work. It is deliberately small in scope: validate whether `meta`
/// exists, read one key, and close the transient handle.
pub(in crate::search::query) fn probe_forget_derived_rebuild_pending(
    path: &Path,
    strict_read_only: bool,
) -> Result<bool> {
    use crate::franken_sync::compat::OpenFlags;

    let mut flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
    if strict_read_only {
        flags |= OpenFlags::SQLITE_OPEN_STRICT_READ_ONLY;
    }
    let path_str = path.to_string_lossy();
    let mut conn = crate::franken_sync::compat::open_with_flags(path_str.as_ref(), flags)
        .map_err(anyhow::Error::new)
        .with_context(|| {
            format!(
                "probing forget-derived rebuild marker in {}",
                path.display()
            )
        })?;

    let result = (|| -> Result<bool> {
        conn.execute("PRAGMA busy_timeout = 250;")
            .map_err(anyhow::Error::new)?;
        let meta_tables = conn
            .query("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta' LIMIT 1")
            .map_err(anyhow::Error::new)?;
        if meta_tables.is_empty() {
            return Ok(false);
        }
        let rows = conn
            .query("SELECT value FROM meta WHERE key = 'forget_derived_rebuild_pending' LIMIT 1")
            .map_err(anyhow::Error::new)?;
        Ok(!rows.is_empty())
    })();
    let close_result = conn
        .close_without_checkpoint_in_place()
        .map_err(anyhow::Error::new);
    match (result, close_result) {
        (Ok(pending), Ok(())) => Ok(pending),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
    }
}

/// Read the forget-derived debt marker through the search lane's own
/// read-only connection. The canonical writer commits deletions before any
/// Tantivy/vector rebuild, so search must treat this flag as a correctness
/// input rather than as rebuild telemetry.
pub(in crate::search::query) fn search_forget_derived_rebuild_pending(
    conn: &SearchSqliteConnection,
) -> Result<bool> {
    let meta_tables = franken_query_map_collect_retry(
        conn,
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta' LIMIT 1",
        &[],
        |row| row.get_typed::<i64>(0),
    )?;
    if meta_tables.is_empty() {
        return Ok(false);
    }
    let rows = franken_query_map_collect_retry(
        conn,
        "SELECT value FROM meta WHERE key = 'forget_derived_rebuild_pending' LIMIT 1",
        &[],
        |row| row.get_typed::<String>(0),
    )?;
    Ok(!rows.is_empty())
}

/// Keep only hits whose `(conversation_id, message idx)` still exists in
/// canonical SQLite. Derived indexes can lag a committed `cass forget`; while
/// the rebuild marker is set, an unverifiable hit is not admissible evidence.
pub(in crate::search::query) fn filter_hits_to_existing_canonical_messages(
    conn: &SearchSqliteConnection,
    hits: Vec<SearchHit>,
) -> Result<Vec<SearchHit>> {
    const PAIRS_PER_QUERY: usize = 512;
    const CONVERSATIONS_PER_QUERY: usize = 768;
    const REGION_DOC_BASE_I64: i64 =
        crate::viewer_extensions::search_regions::REGION_DOC_BASE as i64;

    let hit_message_idx = |hit: &SearchHit| {
        hit.line_number
            .and_then(|line| line.checked_sub(1))
            .and_then(|line| i64::try_from(line).ok())
    };
    let needed: HashSet<(i64, i64)> = hits
        .iter()
        .filter_map(|hit| {
            let conversation_id = hit.conversation_id?;
            let message_idx = hit_message_idx(hit)?;
            (message_idx < REGION_DOC_BASE_I64).then_some((conversation_id, message_idx))
        })
        .collect();
    let synthetic_conversations: HashSet<i64> = hits
        .iter()
        .filter_map(|hit| {
            let conversation_id = hit.conversation_id?;
            let message_idx = hit_message_idx(hit)?;
            (message_idx >= REGION_DOC_BASE_I64).then_some(conversation_id)
        })
        .collect();
    if needed.is_empty() && synthetic_conversations.is_empty() {
        return Ok(Vec::new());
    }

    let needed_vec: Vec<(i64, i64)> = needed.into_iter().collect();
    let mut existing = HashSet::with_capacity(needed_vec.len());
    for chunk in needed_vec.chunks(PAIRS_PER_QUERY) {
        let mut sql = String::from("SELECT conversation_id, idx FROM messages WHERE ");
        let mut params = Vec::with_capacity(chunk.len() * 2);
        for (index, (conversation_id, message_idx)) in chunk.iter().enumerate() {
            if index > 0 {
                sql.push_str(" OR ");
            }
            sql.push_str("(conversation_id = ? AND idx = ?)");
            params.push(ParamValue::from(*conversation_id));
            params.push(ParamValue::from(*message_idx));
        }
        for pair in franken_query_map_collect_retry(conn, &sql, &params, |row| {
            Ok((row.get_typed::<i64>(0)?, row.get_typed::<i64>(1)?))
        })? {
            existing.insert(pair);
        }
    }

    let synthetic_vec: Vec<i64> = synthetic_conversations.into_iter().collect();
    let mut existing_synthetic_conversations = HashSet::with_capacity(synthetic_vec.len());
    for chunk in synthetic_vec.chunks(CONVERSATIONS_PER_QUERY) {
        let mut sql = String::from("SELECT id FROM conversations WHERE id IN (");
        let mut params = Vec::with_capacity(chunk.len());
        for (index, conversation_id) in chunk.iter().enumerate() {
            if index > 0 {
                sql.push(',');
            }
            sql.push('?');
            params.push(ParamValue::from(*conversation_id));
        }
        sql.push(')');
        for conversation_id in
            franken_query_map_collect_retry(conn, &sql, &params, |row| row.get_typed::<i64>(0))?
        {
            existing_synthetic_conversations.insert(conversation_id);
        }
    }

    Ok(hits
        .into_iter()
        .filter(|hit| {
            let Some(conversation_id) = hit.conversation_id else {
                return false;
            };
            let Some(message_idx) = hit_message_idx(hit) else {
                return false;
            };
            if message_idx >= REGION_DOC_BASE_I64 {
                existing_synthetic_conversations.contains(&conversation_id)
            } else {
                existing.contains(&(conversation_id, message_idx))
            }
        })
        .collect())
}

pub(in crate::search::query) fn open_search_hydration_sqlite(
    path: &Path,
    timeout: Duration,
    strict_read_only: bool,
) -> Result<SearchSqliteConnection> {
    let conn = if strict_read_only {
        crate::storage::sqlite::open_franken_async_strict_readonly_connection_with_timeout(
            path, timeout,
        )?
    } else {
        crate::storage::sqlite::open_franken_async_readonly_connection_with_timeout(path, timeout)?
    };
    conn.execute_sync("PRAGMA query_only = 1;")
        .with_context(|| "setting search hydration query_only")?;
    conn.execute_sync("PRAGMA busy_timeout = 5000;")
        .with_context(|| "setting search hydration busy_timeout")?;
    conn.execute_sync(&format!(
        "PRAGMA cache_size = -{SEARCH_SQLITE_HYDRATION_CACHE_KIB};"
    ))
    .with_context(|| "setting search hydration cache_size")?;
    Ok(conn)
}

/// NFC-normalize a query string before sanitization so that decomposed
/// Unicode (NFD — common on macOS keyboard input) matches NFC-indexed content
/// produced by `DefaultCanonicalizer`.
pub(in crate::search::query) fn nfc_sanitize_query(raw: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let nfc: String = raw.nfc().collect();
    fs_cass_sanitize_query(&nfc)
}

pub(in crate::search::query) fn franken_query_map_collect_retry<T, F>(
    conn: &SearchSqliteConnection,
    sql: &str,
    params: &[ParamValue],
    map: F,
) -> Result<Vec<T>, crate::franken_sync::FrankenError>
where
    F: Copy + Fn(&crate::franken_sync::Row) -> Result<T, crate::franken_sync::FrankenError>,
{
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut backoff = Duration::from_millis(4);
    loop {
        match conn.query_map_collect(sql, params, |row| map(row)) {
            Ok(values) => return Ok(values),
            Err(err) if crate::storage::sqlite::retryable_franken_error(&err) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(err);
                }
                let remaining = deadline.saturating_duration_since(now);
                crate::storage::sqlite::sleep_with_franken_retry_backoff(
                    &mut backoff,
                    remaining,
                    Duration::from_millis(64),
                );
            }
            Err(err) => return Err(err),
        }
    }
}

pub(in crate::search::query) fn hydrate_message_content_by_conversation(
    conn: &SearchSqliteConnection,
    requests: &[TantivyContentExactKey],
) -> Result<HashMap<TantivyContentExactKey, String>> {
    if requests.is_empty() {
        return Ok(HashMap::new());
    }

    let mut wanted_by_conversation: HashMap<i64, HashSet<i64>> = HashMap::new();
    for &(conversation_id, line_idx) in requests {
        wanted_by_conversation
            .entry(conversation_id)
            .or_default()
            .insert(line_idx);
    }

    let has_conv_idx =
        franken_query_map_collect_retry(conn, "PRAGMA index_list(messages)", &[], |row| {
            row.get_typed::<String>(1)
        })
        .map(|names| names.iter().any(|name| name == "idx_messages_conv_idx"))
        .unwrap_or(false);
    let index_hint = if has_conv_idx {
        " INDEXED BY idx_messages_conv_idx"
    } else {
        ""
    };

    let mut conversation_ids = wanted_by_conversation.keys().copied().collect::<Vec<_>>();
    conversation_ids.sort_unstable();
    let mut hydrated = HashMap::with_capacity(requests.len());

    for conversation_id in conversation_ids {
        let Some(wanted_indices) = wanted_by_conversation.get(&conversation_id) else {
            continue;
        };
        let mut wanted_indices = wanted_indices.iter().copied().collect::<Vec<_>>();
        wanted_indices.sort_unstable();
        let placeholders = sql_placeholders(wanted_indices.len());
        let sql = format!(
            "SELECT m.conversation_id, m.idx, m.content
             FROM messages m{index_hint}
             WHERE m.conversation_id = ? AND m.idx IN ({placeholders})
             ORDER BY m.idx"
        );
        let mut params = Vec::with_capacity(wanted_indices.len() + 1);
        params.push(ParamValue::from(conversation_id));
        params.extend(wanted_indices.iter().copied().map(ParamValue::from));
        let rows: Vec<(i64, i64, String)> =
            franken_query_map_collect_retry(conn, &sql, &params, |row| {
                Ok((row.get_typed(0)?, row.get_typed(1)?, row.get_typed(2)?))
            })?;
        for (conversation_id, line_idx, content) in rows {
            hydrated.insert((conversation_id, line_idx), content);
        }
    }

    Ok(hydrated)
}

pub(in crate::search::query) fn semantic_message_id_from_db(
    message_id: i64,
) -> std::io::Result<u64> {
    u64::try_from(message_id).map_err(|_| std::io::Error::other("negative message_id"))
}

#[cfg_attr(not(test), allow(dead_code))]
pub(in crate::search::query) fn semantic_doc_component_id_from_db(raw: Option<i64>) -> u32 {
    raw.map(|value| u32::try_from(value.max(0)).unwrap_or(u32::MAX))
        .unwrap_or(0)
}

// ============================================================================
// SQL Placeholder Builder (Opt 4.5: Pre-sized String Buffers)
// ============================================================================

pub use crate::storage::lexical_checkpoint_io::sql_rowid_literal_list;

/// Build a comma-separated list of SQL placeholders with pre-allocated capacity.
///
/// For `n` items, produces "?,?,?..." (n "?" with n-1 ",").
/// Uses pre-sized String to avoid reallocations.
///
/// # Examples
/// ```ignore
/// assert_eq!(sql_placeholders(0), ""); // ubs:ignore[rust.panic.assert-macros] — doctest example
/// assert_eq!(sql_placeholders(1), "?"); // ubs:ignore[rust.panic.assert-macros] — doctest example
/// assert_eq!(sql_placeholders(3), "?,?,?"); // ubs:ignore[rust.panic.assert-macros] — doctest example
/// ```
#[inline]
pub fn sql_placeholders(count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    // Capacity: n "?" + (n-1) "," = 2n - 1
    let capacity = count.saturating_mul(2).saturating_sub(1);
    let mut result = String::with_capacity(capacity);
    for i in 0..count {
        if i > 0 {
            result.push(',');
        }
        result.push('?');
    }
    result
}
