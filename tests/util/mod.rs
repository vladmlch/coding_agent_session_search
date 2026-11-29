#![allow(unused_imports)]
pub mod doctor_e2e_runner;
pub mod doctor_fixture;
pub mod e2e_log;
pub mod search_asset_simulation;
pub mod timeout;
#[path = "../ws_paths_1b/mod.rs"]
pub mod ws_paths_1b;

// =============================================================================
// Shared CLI-invocation helpers (bead coding_agent_session_search-ju50o)
// =============================================================================
//
// Before consolidation, `cass_bin()` was byte-identical in cli_robot.rs,
// e2e_full_integration.rs, and watch_e2e.rs. Housing the canonical version
// here means a future env-isolation requirement (or a change to how the
// runtime binary path is resolved) gets one touch instead of three.
//
// Scope note: the `isolated_cass_cmd(home)` duplication called out in
// ju50o is tracked separately. Two of its four callers build
// `assert_cmd::Command` and two build `std::process::Command`, so a
// type-stable consolidation needs an assert_cmd-flavored variant alongside
// the std one — deferred to a follow-up slice rather than jamming a
// lossy `.into()` cast across the current call sites.

/// Resolve the `cass` binary path. Prefers the runtime `CARGO_BIN_EXE_cass`
/// env var (set when cargo runs integration tests) and falls back to the
/// compile-time path from `env!()`.
#[allow(dead_code)]
pub fn cass_bin() -> String {
    std::env::var("CARGO_BIN_EXE_cass")
        .ok()
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_cass").to_string())
}

pub use cass_test_support::command::{sanitize_assert_cass_command, sanitize_cass_command};
/// Admit a copied archive through the real CLI before a read-only pack probe.
/// Checkpoints identify the database path, so copying bytes alone does not
/// produce a valid relocated lexical generation. Keep repair out of timed runs.
#[allow(dead_code)]
pub fn prepare_copied_search_fixture(
    data_dir: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let home = tempfile::TempDir::new()?;
    let mut command = assert_cmd::Command::new(cass_bin());
    sanitize_assert_cass_command(&mut command);
    let output = command
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("CASS_IGNORE_SOURCES_CONFIG", "1")
        .env("CASS_AUTO_REFRESH", "0")
        .args([
            "search",
            "the",
            "--json",
            "--mode",
            "lexical",
            "--limit",
            "1",
            "--timeout",
            "60000",
            "--data-dir",
        ])
        .arg(data_dir)
        .timeout(std::time::Duration::from_secs(90))
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "copied fixture admission failed: status={}, stdout={}, stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }
    let index_path = coding_agent_search::search::tantivy::expected_index_dir(data_dir);
    let checkpoint: serde_json::Value = serde_json::from_slice(&std::fs::read(
        index_path.join(".lexical-rebuild-state.json"),
    )?)?;
    let expected_db = data_dir.join("agent_search.db").canonicalize()?;
    let actual_db = checkpoint
        .pointer("/db/db_path")
        .and_then(serde_json::Value::as_str)
        .ok_or("repaired fixture checkpoint lacks database identity")?;
    if std::path::Path::new(actual_db).canonicalize()? != expected_db {
        return Err(std::io::Error::other(
            "real CLI repair did not bind the copied fixture to its database",
        )
        .into());
    }
    Ok(())
}

/// Write a minimal Codex session JSONL fixture under
/// `<codex_home>/sessions/2026/04/23/<filename>` containing a
/// `session_meta` line and a user `input_text` carrying `keyword`.
/// When `include_assistant` is true, appends a second `response_item`
/// line with an assistant reply `"<keyword> response"`.
///
/// Mirrors the helper previously duplicated as `seed_codex_session` /
/// `seed_codex_session_cold_start` / `seed_codex_session_s0cmk`
/// across cli_robot.rs, e2e_health.rs, and e2e_lexical_fail_open.rs.
/// Bead `coding_agent_session_search-t545x`.
///
/// Important: the `filename` MUST start with `rollout-` so
/// franken_agent_detection's Codex connector actually ingests the
/// fixture — otherwise the connector silently skips the file and
/// `cass index --full` produces an empty DB. See
/// `franken_agent_detection/src/connectors/codex.rs::is_rollout_file`.
#[allow(dead_code)]
pub fn seed_codex_session(
    codex_home: &std::path::Path,
    filename: &str,
    keyword: &str,
    include_assistant: bool,
) {
    use serde_json::json;
    let sessions = codex_home.join("sessions/2026/04/23");
    std::fs::create_dir_all(&sessions).expect("create codex sessions dir");

    let ts_ms = 1_714_000_000_000_u64;
    let iso = |offset_ms: u64| -> String {
        chrono::DateTime::from_timestamp_millis(
            i64::try_from(ts_ms + offset_ms).unwrap_or(i64::MAX),
        )
        .unwrap()
        .to_rfc3339()
    };
    let workspace = codex_home.to_string_lossy().into_owned();

    let mut lines = vec![
        json!({
            "timestamp": iso(0),
            "type": "session_meta",
            "payload": { "id": filename, "cwd": workspace, "cli_version": "0.42.0" },
        }),
        json!({
            "timestamp": iso(1_000),
            "type": "response_item",
            "payload": {
                "type": "message", "role": "user",
                "content": [{ "type": "input_text", "text": keyword }],
            },
        }),
    ];
    if include_assistant {
        lines.push(json!({
            "timestamp": iso(2_000),
            "type": "response_item",
            "payload": {
                "type": "message", "role": "assistant",
                "content": [{ "type": "text", "text": format!("{keyword} response") }],
            },
        }));
    }

    let mut body = String::new();
    for line in lines {
        body.push_str(&serde_json::to_string(&line).expect("serialize session line"));
        body.push('\n');
    }
    std::fs::write(sessions.join(filename), body).expect("write codex session fixture");
}

// =============================================================================
// Verbose Logging Support
// =============================================================================

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::Mutex;

/// Global verbose log file handle (lazily initialized).
static VERBOSE_LOG_FILE: std::sync::LazyLock<Mutex<Option<File>>> =
    std::sync::LazyLock::new(|| Mutex::new(None));

/// Check if verbose logging is enabled via E2E_VERBOSE environment variable.
#[allow(dead_code)]
pub fn is_verbose() -> bool {
    std::env::var("E2E_VERBOSE").is_ok()
}

/// Initialize verbose logging with a specific log file path.
/// Called automatically by VerboseLogger, but can be called manually for custom paths.
#[allow(dead_code)]
pub fn init_verbose_log(path: &std::path::Path) -> std::io::Result<()> {
    if !is_verbose() {
        return Ok(());
    }

    // Ensure parent directory exists
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let file = OpenOptions::new().create(true).append(true).open(path)?;

    let mut guard = VERBOSE_LOG_FILE.lock().unwrap();
    *guard = Some(file);

    // Write init message
    drop(guard);
    verbose_log("Verbose logging initialized");
    Ok(())
}

/// Log a verbose message if E2E_VERBOSE is set.
/// Writes to both stderr and a file (if initialized).
/// Includes ISO-8601 timestamp for correlation with other logs.
#[allow(dead_code)]
pub fn verbose_log(msg: &str) {
    if !is_verbose() {
        return;
    }

    let timestamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ");
    let line = format!("[{} VERBOSE] {}", timestamp, msg);

    // Write to stderr
    eprintln!("{}", line);

    // Write to file if initialized
    if let Ok(mut guard) = VERBOSE_LOG_FILE.lock()
        && let Some(ref mut file) = *guard
    {
        let _ = writeln!(file, "{}", line);
        let _ = file.flush();
    }
}

/// Macro for verbose logging with format string support.
///
/// # Example
/// ```ignore
/// verbose!("Starting test with {} fixtures", fixture_count);
/// verbose!("Created temp directory at {:?}", temp_dir);
/// ```
#[macro_export]
macro_rules! verbose {
    ($($arg:tt)*) => {
        $crate::util::verbose_log(&format!($($arg)*))
    };
}

/// RAII guard for verbose logging session.
/// Automatically initializes the verbose log file and provides structured logging.
#[allow(dead_code)]
pub struct VerboseLogger {
    log_path: std::path::PathBuf,
}

#[allow(dead_code)]
impl VerboseLogger {
    /// Create a new VerboseLogger for a test.
    /// Log file is written to: test-results/e2e/verbose_{suite}_{test}_{timestamp}.log
    pub fn new(suite: &str, test_name: &str) -> Self {
        let timestamp = chrono::Utc::now().format("%Y%m%d_%H%M%S");
        let manifest_dir = ws_paths_1b::workspace_root();

        let log_path = manifest_dir
            .join("test-results")
            .join("e2e")
            .join(format!("verbose_rust_{}_{}.log", suite, timestamp));

        if is_verbose() {
            let _ = init_verbose_log(&log_path);
            verbose_log(&format!("=== Verbose log for {suite}::{test_name} ==="));
        }

        Self { log_path }
    }

    /// Get the path to the verbose log file.
    pub fn log_path(&self) -> &std::path::Path {
        &self.log_path
    }

    /// Log a phase start.
    pub fn phase_start(&self, phase: &str, description: Option<&str>) {
        if let Some(desc) = description {
            verbose_log(&format!("PHASE_START name={phase} description=\"{desc}\""));
        } else {
            verbose_log(&format!("PHASE_START name={phase}"));
        }
    }

    /// Log a phase end with duration.
    pub fn phase_end(&self, phase: &str, duration_ms: u64) {
        verbose_log(&format!("PHASE_END name={phase} duration_ms={duration_ms}"));
    }

    /// Log an operation with context.
    pub fn operation(&self, op: &str, details: &str) {
        verbose_log(&format!("{op}: {details}"));
    }

    /// Log a file operation.
    pub fn file_op(&self, op: &str, path: &std::path::Path) {
        verbose_log(&format!("FILE_{op} path={}", path.display()));
    }

    /// Log a command execution.
    pub fn command(&self, cmd: &str, args: &[&str]) {
        verbose_log(&format!("COMMAND {} {}", cmd, args.join(" ")));
    }

    /// Log an assertion with context.
    pub fn assertion(&self, name: &str, expected: &str, actual: &str) {
        verbose_log(&format!(
            "ASSERT {name}: expected={expected} actual={actual}"
        ));
    }

    /// Log state transition.
    pub fn state(&self, key: &str, value: &str) {
        verbose_log(&format!("STATE {key}={value}"));
    }
}

use coding_agent_search::connectors::{
    NormalizedConversation, NormalizedMessage, NormalizedSnippet,
};
use coding_agent_search::model::types::{Conversation, Message, MessageRole, Snippet};
use coding_agent_search::search::query::{MatchType, SearchHit};
use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use serde_json::json;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// Captures tracing output for tests.
#[allow(dead_code)]
pub struct TestTracing {
    buffer: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

#[allow(dead_code)]
impl TestTracing {
    pub fn new() -> Self {
        Self {
            buffer: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    pub fn install(&self) -> tracing::subscriber::DefaultGuard {
        let writer = self.buffer.clone();
        let make_writer = move || TestWriter(writer.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(make_writer)
            .finish();
        tracing::subscriber::set_default(subscriber)
    }

    pub fn output(&self) -> String {
        let buf = self.buffer.lock().unwrap();
        String::from_utf8_lossy(&buf).to_string()
    }

    /// Assert that the captured log output contains the provided substring.
    pub fn assert_contains(&self, needle: &str) {
        let out = self.output();
        assert!(
            out.contains(needle),
            "expected logs to contain `{needle}`, got:\n{out}"
        );
    }

    /// Return captured log lines (trimmed of trailing newline) for fine-grained checks.
    pub fn lines(&self) -> Vec<String> {
        self.output()
            .lines()
            .map(std::string::ToString::to_string)
            .collect()
    }
}

struct TestWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for TestWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self.0.lock().unwrap();
        guard.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[allow(dead_code)]
pub struct TempFixtureDir {
    pub dir: TempDir,
}

#[allow(dead_code)]
impl TempFixtureDir {
    pub fn new() -> Self {
        Self {
            dir: TempDir::new().expect("tempdir"),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.path().to_path_buf()
    }
}

pub use cass_test_support::fixtures::ConversationFixtureBuilder;

/// Helper to fluently assert `SearchHit` fields in tests.
pub struct SearchHitAssert<'a> {
    hit: &'a SearchHit,
}

#[allow(dead_code)]
pub fn assert_hit(hit: &SearchHit) -> SearchHitAssert<'_> {
    SearchHitAssert { hit }
}

#[allow(dead_code)]
impl SearchHitAssert<'_> {
    pub fn title(self, expected: impl AsRef<str>) -> Self {
        assert_eq!(
            self.hit.title,
            expected.as_ref(),
            "title mismatch for hit {:?}",
            self.hit.source_path
        );
        self
    }

    pub fn agent(self, expected: impl AsRef<str>) -> Self {
        assert_eq!(
            self.hit.agent,
            expected.as_ref(),
            "agent mismatch for hit {:?}",
            self.hit.source_path
        );
        self
    }

    pub fn workspace(self, expected: impl AsRef<str>) -> Self {
        assert_eq!(
            self.hit.workspace,
            expected.as_ref(),
            "workspace mismatch for hit {:?}",
            self.hit.source_path
        );
        self
    }

    pub fn snippet_contains(self, needle: impl AsRef<str>) -> Self {
        let needle = needle.as_ref();
        assert!(
            self.hit.snippet.contains(needle),
            "snippet missing `{}` in hit {:?}",
            needle,
            self.hit.source_path
        );
        self
    }

    pub fn content_contains(self, needle: impl AsRef<str>) -> Self {
        let needle = needle.as_ref();
        assert!(
            self.hit.content.contains(needle),
            "content missing `{}` in hit {:?}",
            needle,
            self.hit.source_path
        );
        self
    }

    pub fn line(self, expected: usize) -> Self {
        assert_eq!(
            self.hit.line_number,
            Some(expected),
            "line number mismatch for hit {:?}",
            self.hit.source_path
        );
        self
    }

    pub fn match_type(self, expected: MatchType) -> Self {
        assert_eq!(
            self.hit.match_type, expected,
            "match type mismatch for hit {:?}",
            self.hit.source_path
        );
        self
    }
}

// -------- Macros & connector presets --------

#[macro_export]
macro_rules! assert_logs_contain {
    ($tracing:expr, $needle:expr) => {{
        let out = $tracing.output();
        assert!(
            out.contains($needle),
            "expected logs to contain `{}` but were:\n{}",
            $needle,
            out
        );
    }};
}

#[macro_export]
macro_rules! assert_logs_not_contain {
    ($tracing:expr, $needle:expr) => {{
        let out = $tracing.output();
        assert!(
            !out.contains($needle),
            "expected logs NOT to contain `{}` but were:\n{}",
            $needle,
            out
        );
    }};
}

pub use cass_test_support::fixtures::{
    fixture_amp, fixture_claude_code, fixture_cline, fixture_codex, fixture_gemini,
    fixture_opencode,
};

// =============================================================================
// Multi-Source Fixture Helpers (P7.6)
// =============================================================================

pub use cass_test_support::fixtures::{MultiSourceConversationBuilder, multi_source_fixtures};

pub use cass_test_support::fixtures::SnippetSpec;
// =============================================================================
// Deterministic RNG Utilities
// =============================================================================

/// Deterministic random number generator for reproducible tests.
///
/// Uses ChaCha8Rng seeded from a u64 for fast, reproducible random generation.
/// This ensures tests produce identical results across runs.
#[allow(dead_code)]
pub struct SeededRng {
    rng: ChaCha8Rng,
    seed: u64,
}

#[allow(dead_code)]
impl SeededRng {
    /// Create a new SeededRng with the given seed.
    pub fn new(seed: u64) -> Self {
        Self {
            rng: ChaCha8Rng::seed_from_u64(seed),
            seed,
        }
    }

    /// Get the seed used to initialize this RNG.
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Generate a random f32 in the range [0, 1).
    pub fn f32(&mut self) -> f32 {
        self.rng.random::<f32>()
    }

    /// Generate a random f32 in the given range [min, max).
    /// If min > max, they are swapped.
    pub fn f32_range(&mut self, min: f32, max: f32) -> f32 {
        let (lo, hi) = if min <= max { (min, max) } else { (max, min) };
        lo + self.rng.random::<f32>() * (hi - lo)
    }

    /// Generate a random i64 in the given range [min, max).
    /// If min >= max, returns min.
    pub fn i64_range(&mut self, min: i64, max: i64) -> i64 {
        if min >= max {
            return min;
        }
        self.rng.random_range(min..max)
    }

    /// Generate a random usize in the given range [min, max).
    /// If min >= max, returns min.
    pub fn usize_range(&mut self, min: usize, max: usize) -> usize {
        if min >= max {
            return min;
        }
        self.rng.random_range(min..max)
    }

    /// Generate a random alphanumeric string of the given length.
    pub fn alphanumeric(&mut self, len: usize) -> String {
        const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        (0..len)
            .map(|_| {
                let idx = self.rng.random_range(0..CHARSET.len());
                CHARSET[idx] as char
            })
            .collect()
    }

    /// Generate a normalized f32 vector of the given dimension.
    /// Each component is in [-1, 1] and the vector is L2-normalized.
    pub fn normalized_vector(&mut self, dimension: usize) -> Vec<f32> {
        let mut vec: Vec<f32> = (0..dimension).map(|_| self.f32_range(-1.0, 1.0)).collect();
        let norm: f32 = vec.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 1e-10 {
            for v in &mut vec {
                *v /= norm;
            }
        }
        vec
    }

    /// Generate a vector of random f32 values.
    pub fn f32_vector(&mut self, dimension: usize) -> Vec<f32> {
        (0..dimension).map(|_| self.f32()).collect()
    }
}

// =============================================================================
// Performance Measurement Utilities
// =============================================================================

/// Performance measurement results with statistical analysis.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct PerfMeasurement {
    pub samples: Vec<Duration>,
    pub warmup_iterations: usize,
    pub measured_iterations: usize,
}

#[allow(dead_code)]
impl PerfMeasurement {
    /// Run a function with warmup and measurement iterations.
    ///
    /// # Arguments
    /// * `warmup` - Number of warmup iterations (not measured)
    /// * `iterations` - Number of measured iterations
    /// * `f` - The function to measure
    pub fn measure<F>(warmup: usize, iterations: usize, mut f: F) -> Self
    where
        F: FnMut(),
    {
        // Warmup phase
        for _ in 0..warmup {
            f();
        }

        // Measurement phase
        let mut samples = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            let start = Instant::now();
            f();
            samples.push(start.elapsed());
        }

        Self {
            samples,
            warmup_iterations: warmup,
            measured_iterations: iterations,
        }
    }

    /// Get the mean duration.
    pub fn mean(&self) -> Duration {
        if self.samples.is_empty() {
            return Duration::ZERO;
        }
        let total: Duration = self.samples.iter().sum();
        total / self.samples.len() as u32
    }

    /// Get the mean as milliseconds (f64).
    pub fn mean_ms(&self) -> f64 {
        self.mean().as_secs_f64() * 1000.0
    }

    /// Get the median duration.
    pub fn median(&self) -> Duration {
        if self.samples.is_empty() {
            return Duration::ZERO;
        }
        let mut sorted: Vec<_> = self.samples.clone();
        sorted.sort();
        let mid = sorted.len() / 2;
        if sorted.len().is_multiple_of(2) {
            (sorted[mid - 1] + sorted[mid]) / 2
        } else {
            sorted[mid]
        }
    }

    /// Get the median as milliseconds (f64).
    pub fn median_ms(&self) -> f64 {
        self.median().as_secs_f64() * 1000.0
    }

    /// Get the standard deviation.
    pub fn std_dev(&self) -> Duration {
        if self.samples.len() < 2 {
            return Duration::ZERO;
        }
        let mean_nanos = self.mean().as_nanos() as f64;
        let variance: f64 = self
            .samples
            .iter()
            .map(|d| {
                let diff = d.as_nanos() as f64 - mean_nanos;
                diff * diff
            })
            .sum::<f64>()
            / (self.samples.len() - 1) as f64;
        Duration::from_nanos(variance.sqrt() as u64)
    }

    /// Get the standard deviation as milliseconds (f64).
    pub fn std_dev_ms(&self) -> f64 {
        self.std_dev().as_secs_f64() * 1000.0
    }

    /// Get the minimum duration.
    pub fn min(&self) -> Duration {
        self.samples.iter().min().copied().unwrap_or(Duration::ZERO)
    }

    /// Get the maximum duration.
    pub fn max(&self) -> Duration {
        self.samples.iter().max().copied().unwrap_or(Duration::ZERO)
    }

    /// Get a percentile (0-100).
    /// Values outside [0, 100] are clamped.
    pub fn percentile(&self, p: f64) -> Duration {
        if self.samples.is_empty() {
            return Duration::ZERO;
        }
        let mut sorted: Vec<_> = self.samples.clone();
        sorted.sort();
        // Clamp p to [0, 100] to avoid negative values or overflow
        let p_clamped = p.clamp(0.0, 100.0);
        let idx = ((p_clamped / 100.0) * (sorted.len() - 1) as f64).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    /// Print a summary of the measurement.
    pub fn print_summary(&self, label: &str) {
        println!(
            "{}: mean={:.3}ms median={:.3}ms std_dev={:.3}ms min={:.3}ms max={:.3}ms p95={:.3}ms",
            label,
            self.mean_ms(),
            self.median_ms(),
            self.std_dev_ms(),
            self.min().as_secs_f64() * 1000.0,
            self.max().as_secs_f64() * 1000.0,
            self.percentile(95.0).as_secs_f64() * 1000.0,
        );
    }
}

/// Compare two implementations and return whether the new one is faster.
///
/// Returns (speedup_ratio, baseline_measurement, new_measurement).
/// A speedup_ratio > 1.0 means the new implementation is faster.
#[allow(dead_code)]
pub fn compare_implementations<F1, F2>(
    warmup: usize,
    iterations: usize,
    mut baseline: F1,
    mut new_impl: F2,
) -> (f64, PerfMeasurement, PerfMeasurement)
where
    F1: FnMut(),
    F2: FnMut(),
{
    let baseline_perf = PerfMeasurement::measure(warmup, iterations, &mut baseline);
    let new_perf = PerfMeasurement::measure(warmup, iterations, &mut new_impl);

    let baseline_mean = baseline_perf.mean_ms();
    let new_mean = new_perf.mean_ms();

    let speedup = if new_mean > 0.0 {
        baseline_mean / new_mean
    } else {
        f64::INFINITY
    };

    (speedup, baseline_perf, new_perf)
}

// =============================================================================
// Float Comparison Assertions
// =============================================================================

/// Assert that two f32 values are approximately equal within epsilon.
#[allow(dead_code)]
pub fn assert_float_eq(a: f32, b: f32, epsilon: f32) {
    let diff = (a - b).abs();
    assert!(
        diff <= epsilon,
        "float mismatch: {} vs {} (diff={}, epsilon={})",
        a,
        b,
        diff,
        epsilon
    );
}

/// Assert that two f64 values are approximately equal within epsilon.
#[allow(dead_code)]
pub fn assert_float64_eq(a: f64, b: f64, epsilon: f64) {
    let diff = (a - b).abs();
    assert!(
        diff <= epsilon,
        "float64 mismatch: {} vs {} (diff={}, epsilon={})",
        a,
        b,
        diff,
        epsilon
    );
}

/// Assert that two f32 vectors are approximately equal (element-wise).
#[allow(dead_code)]
pub fn assert_vec_float_eq(a: &[f32], b: &[f32], epsilon: f32) {
    assert_eq!(
        a.len(),
        b.len(),
        "vector length mismatch: {} vs {}",
        a.len(),
        b.len()
    );
    for (i, (va, vb)) in a.iter().zip(b.iter()).enumerate() {
        let diff = (va - vb).abs();
        assert!(
            diff <= epsilon,
            "vector element mismatch at index {}: {} vs {} (diff={}, epsilon={})",
            i,
            va,
            vb,
            diff,
            epsilon
        );
    }
}

/// Assert that two slices contain the same elements (order-independent).
#[allow(dead_code)]
pub fn assert_same_elements<T: Ord + Clone + std::fmt::Debug>(a: &[T], b: &[T]) {
    let mut a_sorted: Vec<_> = a.to_vec();
    let mut b_sorted: Vec<_> = b.to_vec();
    a_sorted.sort();
    b_sorted.sort();
    assert_eq!(
        a_sorted, b_sorted,
        "slices contain different elements:\n  a={:?}\n  b={:?}",
        a, b
    );
}

/// Macro to assert two values are "isomorphic" (structurally equivalent).
/// Useful for comparing search results where order may vary but content should match.
#[macro_export]
macro_rules! assert_isomorphic {
    ($a:expr, $b:expr, $key_fn:expr) => {{
        let mut a_keys: Vec<_> = $a.iter().map($key_fn).collect();
        let mut b_keys: Vec<_> = $b.iter().map($key_fn).collect();
        a_keys.sort();
        b_keys.sort();
        assert_eq!(
            a_keys, b_keys,
            "collections are not isomorphic:\n  a keys={:?}\n  b keys={:?}",
            a_keys, b_keys
        );
    }};
}

// =============================================================================
// Test Data Generation Utilities
// =============================================================================

/// Generate test metadata (agent, workspace, source) using a seeded RNG.
#[allow(dead_code)]
pub struct TestDataGenerator {
    rng: SeededRng,
}

#[allow(dead_code)]
impl TestDataGenerator {
    pub fn new(seed: u64) -> Self {
        Self {
            rng: SeededRng::new(seed),
        }
    }

    /// Generate a random agent slug.
    pub fn agent(&mut self) -> String {
        const AGENTS: &[&str] = &[
            "claude_code",
            "codex",
            "cline",
            "gemini",
            "opencode",
            "amp",
            "chatgpt",
        ];
        let idx = self.rng.usize_range(0, AGENTS.len());
        AGENTS[idx].to_string()
    }

    /// Generate a random workspace path.
    pub fn workspace(&mut self) -> PathBuf {
        let project = self.rng.alphanumeric(8);
        PathBuf::from(format!("/home/user/projects/{}", project))
    }

    /// Generate random message content with word count in [min_words, max_words].
    /// If min_words > max_words, they are swapped.
    pub fn content(&mut self, min_words: usize, max_words: usize) -> String {
        const WORDS: &[&str] = &[
            "rust",
            "code",
            "function",
            "test",
            "error",
            "fix",
            "implement",
            "refactor",
            "debug",
            "optimize",
            "performance",
            "memory",
            "async",
            "await",
            "struct",
            "enum",
            "trait",
            "impl",
            "pub",
            "mod",
            "use",
            "let",
            "mut",
            "const",
            "static",
            "fn",
            "return",
            "if",
            "else",
            "match",
            "loop",
            "while",
            "for",
            "in",
            "vec",
            "string",
            "option",
            "result",
            "ok",
            "err",
        ];
        let (lo, hi) = if min_words <= max_words {
            (min_words, max_words)
        } else {
            (max_words, min_words)
        };
        let word_count = self.rng.usize_range(lo, hi + 1);
        (0..word_count)
            .map(|_| {
                let idx = self.rng.usize_range(0, WORDS.len());
                WORDS[idx]
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Generate a timestamp in milliseconds.
    pub fn timestamp(&mut self) -> i64 {
        // Range: 2024-01-01 to 2025-12-31
        self.rng.i64_range(1704067200000, 1767225600000)
    }

    /// Generate a vector of random documents for embedding tests.
    pub fn documents(&mut self, count: usize) -> Vec<String> {
        (0..count).map(|_| self.content(10, 50)).collect()
    }

    /// Generate embedding vectors for testing.
    pub fn embeddings(&mut self, count: usize, dimension: usize) -> Vec<Vec<f32>> {
        (0..count)
            .map(|_| self.rng.normalized_vector(dimension))
            .collect()
    }
}
