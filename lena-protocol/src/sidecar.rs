//! Versioned Sidecar Protocol v2 (`@PROG:`, `@DIAG:`) and causal `stdout` completion markers
//! (`;@FILE_DONE:`).
//!
//! All v2 payloads remain backward-compatible with v1 `@PROG:` and `@DIAG:` consumers/emitters.

use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Current sidecar wire protocol version.
pub const SIDECAR_PROTOCOL_VERSION: u32 = 2;

/// Prefix for progress JSON lines written to `stderr`.
pub const SIDE_PROG_PREFIX: &str = "@PROG:";

/// Prefix for diagnostic JSON lines written to `stderr`.
pub const SIDE_DIAG_PREFIX: &str = "@DIAG:";

/// Valid EDN comment prefix for causal per-file completion markers written to `stdout`.
pub const FILE_DONE_PREFIX: &str = ";@FILE_DONE:";

/// Default minimum interval between throttled intermediate progress emissions.
pub const DEFAULT_THROTTLE_INTERVAL: Duration = Duration::from_millis(75);

/// Default file-count stride that forces an intermediate progress update even within the time window.
pub const DEFAULT_THROTTLE_FILE_STRIDE: u64 = 64;

/// Lifecycle phases reported by adapters via `@PROG:` events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProgressStatus {
    Discovering,
    Init,
    Parsing,
    Emitting,
    Done,
}

/// Versioned progress event emitted on `stderr` with the [`SIDE_PROG_PREFIX`] prefix.
///
/// All fields except `status` are optional so v1 payloads (e.g. `{"status":"init","total":10}`)
/// deserialize seamlessly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<u32>,
    pub status: ProgressStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_done: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_discovered: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_parsed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_failed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_skipped: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facts_emitted: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discover_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parse_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emit_ms: Option<u64>,
}

impl ProgressEvent {
    /// Creates a new v2 progress event for the given `status` with all optional fields cleared.
    #[must_use]
    pub const fn new(status: ProgressStatus) -> Self {
        Self {
            v: Some(SIDECAR_PROTOCOL_VERSION),
            status,
            total: None,
            total_bytes: None,
            done: None,
            bytes_done: None,
            failed: None,
            skipped: None,
            facts: None,
            file: None,
            files_discovered: None,
            files_parsed: None,
            files_failed: None,
            files_skipped: None,
            facts_emitted: None,
            discover_ms: None,
            parse_ms: None,
            emit_ms: None,
        }
    }

    /// Creates a v2 `discovering` progress event.
    #[must_use]
    pub const fn discovering() -> Self {
        Self::new(ProgressStatus::Discovering)
    }

    /// Creates a v2 `init` progress event with file and byte denominators.
    #[must_use]
    pub const fn init(total: u64, total_bytes: u64) -> Self {
        let mut ev = Self::new(ProgressStatus::Init);
        ev.total = Some(total);
        ev.total_bytes = Some(total_bytes);
        ev
    }

    /// Formats this event as a single `@PROG:{...}` wire line without a trailing newline.
    #[must_use]
    pub fn format_line(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string());
        format!("{SIDE_PROG_PREFIX}{json}")
    }

    /// Parses a `@PROG:{...}` line into a [`ProgressEvent`], returning `None` if the prefix is
    /// absent or the JSON payload is invalid.
    #[must_use]
    pub fn parse_line(line: &str) -> Option<Self> {
        let payload = line.trim().strip_prefix(SIDE_PROG_PREFIX)?;
        serde_json::from_str(payload).ok()
    }
}

fn default_diag_level() -> String {
    "error".to_string()
}

/// Versioned diagnostic event emitted on `stderr` with the [`SIDE_DIAG_PREFIX`] prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<u32>,
    #[serde(default = "default_diag_level")]
    pub level: String,
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub line: i64,
    #[serde(default)]
    pub col: i64,
    #[serde(default)]
    pub symbol: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub message: String,
}

impl DiagnosticEvent {
    /// Creates a new v2 diagnostic event.
    #[must_use]
    pub fn new(
        level: impl Into<String>,
        file: impl Into<String>,
        line: i64,
        col: i64,
        symbol: impl Into<String>,
        category: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            v: Some(SIDECAR_PROTOCOL_VERSION),
            level: level.into(),
            file: file.into(),
            line,
            col,
            symbol: symbol.into(),
            category: category.into(),
            message: message.into(),
        }
    }

    /// Formats this event as a single `@DIAG:{...}` wire line without a trailing newline.
    #[must_use]
    pub fn format_line(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string());
        format!("{SIDE_DIAG_PREFIX}{json}")
    }

    /// Parses a `@DIAG:{...}` line into a [`DiagnosticEvent`].
    #[must_use]
    pub fn parse_line(line: &str) -> Option<Self> {
        let payload = line.trim().strip_prefix(SIDE_DIAG_PREFIX)?;
        serde_json::from_str(payload).ok()
    }
}

/// In-band causal completion marker emitted on `stdout` immediately after all ND-EDN facts for
/// a file have been buffered.
///
/// Formatted as `;@FILE_DONE:{...}` so standard EDN readers ignore it as a line comment while
/// `lena-core::ingest` intercepts it to checkpoint files only after `MesoDB` commits the chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDoneMarker {
    pub file: String,
    pub rel_path: String,
    pub bytes: u64,
    pub facts: u64,
}

impl FileDoneMarker {
    /// Formats this marker as a single `;@FILE_DONE:{...}` line without a trailing newline.
    #[must_use]
    pub fn format_marker_line(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string());
        format!("{FILE_DONE_PREFIX}{json}")
    }

    /// Attempts to parse a line beginning with `;@FILE_DONE:` into a [`FileDoneMarker`].
    #[must_use]
    pub fn parse_marker_line(line: &str) -> Option<Self> {
        let payload = line.trim().strip_prefix(FILE_DONE_PREFIX)?;
        serde_json::from_str(payload).ok()
    }
}

struct EmitterInner {
    sink: Box<dyn Write + Send>,
    last_status: Option<ProgressStatus>,
    last_emit_at: Option<Instant>,
    last_emitted_done: u64,
    high_water_done: u64,
    high_water_bytes: u64,
    throttle_interval: Duration,
    throttle_file_stride: u64,
}

/// Thread-safe, monotonic, throttled sidecar wire emitter.
///
/// Guarantees:
/// - Each `@PROG:` or `@DIAG:` line + `\n` is written in a single `write_all` call behind a mutex
///   so concurrent worker threads and child processes never interleave partial JSON lines.
/// - Intermediate `Parsing` and `Emitting` progress updates enforce a monotonic high-water guard
///   so out-of-order worker scheduling never causes progress bars or ETAs to jump backward.
/// - `@DIAG:` events are never throttled or dropped.
#[allow(clippy::module_name_repetitions)]
pub struct SidecarEmitter {
    inner: Mutex<EmitterInner>,
}

impl SidecarEmitter {
    /// Creates a sidecar emitter targeting `stderr` with default throttling (`75 ms` / `64` files).
    #[must_use]
    pub fn stderr() -> Self {
        Self::with_sink(io::stderr())
    }

    /// Creates a sidecar emitter targeting an arbitrary `Write + Send + 'static` sink with
    /// default throttling (`75 ms` / `64` files).
    #[must_use]
    pub fn with_sink<W: Write + Send + 'static>(sink: W) -> Self {
        Self::with_sink_and_throttle(
            sink,
            DEFAULT_THROTTLE_INTERVAL,
            DEFAULT_THROTTLE_FILE_STRIDE,
        )
    }

    /// Creates a sidecar emitter targeting `sink` with explicit throttle bounds.
    #[must_use]
    pub fn with_sink_and_throttle<W: Write + Send + 'static>(
        sink: W,
        throttle_interval: Duration,
        throttle_file_stride: u64,
    ) -> Self {
        Self {
            inner: Mutex::new(EmitterInner {
                sink: Box::new(sink),
                last_status: None,
                last_emit_at: None,
                last_emitted_done: 0,
                high_water_done: 0,
                high_water_bytes: 0,
                throttle_interval,
                throttle_file_stride: throttle_file_stride.max(1),
            }),
        }
    }

    /// Emits a `@PROG:` event subject to monotonic high-water clamping and throttling.
    ///
    /// `Discovering`, `Init`, `Done`, phase transitions, and `done >= total` (100%) are always
    /// emitted immediately.
    pub fn emit_progress(&self, mut event: ProgressEvent) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);

        let phase_changed = inner.last_status != Some(event.status);
        if phase_changed {
            inner.high_water_done = 0;
            inner.high_water_bytes = 0;
            inner.last_emitted_done = 0;
        }

        if matches!(
            event.status,
            ProgressStatus::Parsing | ProgressStatus::Emitting
        ) {
            if let Some(done) = event.done {
                if !phase_changed && done < inner.high_water_done {
                    return;
                }
                inner.high_water_done = done;
            }
            if let Some(bytes_done) = event.bytes_done {
                let clamped = bytes_done.max(inner.high_water_bytes);
                inner.high_water_bytes = clamped;
                event.bytes_done = Some(clamped);
            }
        }

        let is_complete = match (event.done, event.total) {
            (Some(done), Some(total)) => total > 0 && done >= total,
            _ => false,
        };
        let is_immediate = phase_changed
            || is_complete
            || matches!(
                event.status,
                ProgressStatus::Discovering | ProgressStatus::Init | ProgressStatus::Done
            );

        let now = Instant::now();
        if !is_immediate {
            let time_ok = inner
                .last_emit_at
                .is_none_or(|last| now.saturating_duration_since(last) >= inner.throttle_interval);
            let stride_ok = event.done.is_some_and(|done| {
                done.saturating_sub(inner.last_emitted_done) >= inner.throttle_file_stride
            });
            if !time_ok && !stride_ok {
                return;
            }
        }

        inner.last_status = Some(event.status);
        inner.last_emit_at = Some(now);
        if let Some(done) = event.done {
            inner.last_emitted_done = done;
        }

        let mut line = event.format_line();
        line.push('\n');
        let _ = inner.sink.write_all(line.as_bytes());
        let _ = inner.sink.flush();
    }

    /// Emits a `@DIAG:` event immediately (never throttled or dropped).
    pub fn emit_diag(&self, event: &DiagnosticEvent) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let mut line = event.format_line();
        line.push('\n');
        let _ = inner.sink.write_all(line.as_bytes());
        let _ = inner.sink.flush();
    }
}

/// Shared lock-free counter + progress emission helper for parallel adapter phases.
pub struct AtomicPhaseTracker<'a> {
    emitter: &'a SidecarEmitter,
    status: ProgressStatus,
    total_files: u64,
    total_bytes: u64,
    done: AtomicU64,
    bytes_done: AtomicU64,
    failed: AtomicU64,
    skipped: AtomicU64,
    facts: AtomicU64,
}

impl<'a> AtomicPhaseTracker<'a> {
    /// Creates a new tracker for a single adapter phase (such as `Parsing` or `Emitting`).
    #[must_use]
    pub const fn new(
        emitter: &'a SidecarEmitter,
        status: ProgressStatus,
        total_files: u64,
        total_bytes: u64,
    ) -> Self {
        Self {
            emitter,
            status,
            total_files,
            total_bytes,
            done: AtomicU64::new(0),
            bytes_done: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            facts: AtomicU64::new(0),
        }
    }

    /// Records a successfully processed file and submits a throttled progress update.
    pub fn record_file(&self, file: Option<&str>, bytes: u64, facts: u64) {
        let done = self.done.fetch_add(1, Ordering::Relaxed) + 1;
        let bytes_done = self.bytes_done.fetch_add(bytes, Ordering::Relaxed) + bytes;
        let total_facts = self.facts.fetch_add(facts, Ordering::Relaxed) + facts;
        let failed = self.failed.load(Ordering::Relaxed);
        let skipped = self.skipped.load(Ordering::Relaxed);

        let mut ev = ProgressEvent::new(self.status);
        ev.total = Some(self.total_files);
        ev.total_bytes = Some(self.total_bytes);
        ev.done = Some(done);
        ev.bytes_done = Some(bytes_done);
        ev.failed = Some(failed);
        ev.skipped = Some(skipped);
        ev.facts = Some(total_facts);
        ev.file = file.map(ToString::to_string);
        self.emitter.emit_progress(ev);
    }

    /// Records a failed file and submits a throttled progress update.
    pub fn record_failure(&self, file: Option<&str>, bytes: u64) {
        let done = self.done.fetch_add(1, Ordering::Relaxed) + 1;
        let failed = self.failed.fetch_add(1, Ordering::Relaxed) + 1;
        let bytes_done = self.bytes_done.fetch_add(bytes, Ordering::Relaxed) + bytes;
        let skipped = self.skipped.load(Ordering::Relaxed);
        let total_facts = self.facts.load(Ordering::Relaxed);

        let mut ev = ProgressEvent::new(self.status);
        ev.total = Some(self.total_files);
        ev.total_bytes = Some(self.total_bytes);
        ev.done = Some(done);
        ev.bytes_done = Some(bytes_done);
        ev.failed = Some(failed);
        ev.skipped = Some(skipped);
        ev.facts = Some(total_facts);
        ev.file = file.map(ToString::to_string);
        self.emitter.emit_progress(ev);
    }

    /// Records a skipped file and submits a throttled progress update.
    pub fn record_skipped(&self, bytes: u64) {
        let done = self.done.fetch_add(1, Ordering::Relaxed) + 1;
        let skipped = self.skipped.fetch_add(1, Ordering::Relaxed) + 1;
        let bytes_done = self.bytes_done.fetch_add(bytes, Ordering::Relaxed) + bytes;
        let failed = self.failed.load(Ordering::Relaxed);
        let total_facts = self.facts.load(Ordering::Relaxed);

        let mut ev = ProgressEvent::new(self.status);
        ev.total = Some(self.total_files);
        ev.total_bytes = Some(self.total_bytes);
        ev.done = Some(done);
        ev.bytes_done = Some(bytes_done);
        ev.failed = Some(failed);
        ev.skipped = Some(skipped);
        ev.facts = Some(total_facts);
        self.emitter.emit_progress(ev);
    }

    /// Returns the total files recorded (succeeded + failed + skipped).
    #[must_use]
    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    /// Returns the total bytes processed so far.
    #[must_use]
    pub fn bytes_done(&self) -> u64 {
        self.bytes_done.load(Ordering::Relaxed)
    }

    /// Returns the total failed files recorded so far.
    #[must_use]
    pub fn failed(&self) -> u64 {
        self.failed.load(Ordering::Relaxed)
    }

    /// Returns the total skipped files recorded so far.
    #[must_use]
    pub fn skipped(&self) -> u64 {
        self.skipped.load(Ordering::Relaxed)
    }

    /// Returns the total facts recorded so far.
    #[must_use]
    pub fn facts(&self) -> u64 {
        self.facts.load(Ordering::Relaxed)
    }
}

/// Pure helper implementing worker thread budget precedence without touching process environment.
///
/// Precedence: `cli_threads` (if `> 0`) -> `env_val` (parsed as `usize > 0`) -> `host_cores.max(1)`.
#[must_use]
pub fn resolve_thread_budget_with(
    cli_threads: Option<usize>,
    env_val: Option<&str>,
    host_cores: usize,
) -> usize {
    cli_threads
        .filter(|&n| n > 0)
        .or_else(|| {
            env_val
                .and_then(|raw| raw.trim().parse::<usize>().ok())
                .filter(|&n| n > 0)
        })
        .unwrap_or_else(|| host_cores.max(1))
}

/// Resolves the worker thread budget for an adapter invocation.
///
/// Precedence: `--threads` CLI argument -> `LENA_THREADS` environment variable ->
/// `std::thread::available_parallelism()` (falling back to `4`).
#[must_use]
pub fn resolve_thread_budget(cli_threads: Option<usize>) -> usize {
    let env_val = std::env::var("LENA_THREADS").ok();
    let host_cores = std::thread::available_parallelism().map_or(4, NonZeroUsize::get);
    resolve_thread_budget_with(cli_threads, env_val.as_deref(), host_cores)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl SharedBuf {
        fn contents(&self) -> String {
            let guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            String::from_utf8(guard.clone()).expect("sink output must be valid UTF-8")
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            guard.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_v1_and_v2_progress_roundtrips() {
        // v1 init payload
        let v1_init = ProgressEvent::parse_line(r#"@PROG:{"status":"init","total":42}"#)
            .expect("v1 init should parse");
        assert_eq!(v1_init.v, None);
        assert_eq!(v1_init.status, ProgressStatus::Init);
        assert_eq!(v1_init.total, Some(42));

        // v1 parsing payload
        let v1_parse =
            ProgressEvent::parse_line(r#"@PROG:{"status":"parsing","file":"src/main.rs"}"#)
                .expect("v1 parsing should parse");
        assert_eq!(v1_parse.status, ProgressStatus::Parsing);
        assert_eq!(v1_parse.file.as_deref(), Some("src/main.rs"));

        // v2 done payload roundtrip
        let mut v2_done = ProgressEvent::new(ProgressStatus::Done);
        v2_done.files_discovered = Some(100);
        v2_done.files_parsed = Some(98);
        v2_done.files_failed = Some(2);
        v2_done.facts_emitted = Some(12_345);
        v2_done.discover_ms = Some(15);
        v2_done.parse_ms = Some(210);
        v2_done.emit_ms = Some(85);

        let wire = v2_done.format_line();
        assert!(wire.starts_with(SIDE_PROG_PREFIX));
        let parsed = ProgressEvent::parse_line(&wire).expect("v2 done should parse");
        assert_eq!(parsed, v2_done);
    }

    #[test]
    fn test_diagnostic_and_file_done_marker_roundtrips() {
        let diag = DiagnosticEvent::new(
            "warn",
            "src/lib.rs",
            12,
            4,
            "rust:crate::foo",
            "ParseWarn",
            "unusual syntax",
        );
        let diag_line = diag.format_line();
        assert!(diag_line.starts_with(SIDE_DIAG_PREFIX));
        assert_eq!(DiagnosticEvent::parse_line(&diag_line), Some(diag));

        let marker = FileDoneMarker {
            file: "/repo/src/lib.rs".to_string(),
            rel_path: "src/lib.rs".to_string(),
            bytes: 2048,
            facts: 37,
        };
        let marker_line = marker.format_marker_line();
        assert!(marker_line.starts_with(FILE_DONE_PREFIX));
        assert_eq!(
            FileDoneMarker::parse_marker_line(&marker_line),
            Some(marker)
        );
        assert_eq!(
            FileDoneMarker::parse_marker_line("[[:db/add 1 :symbol/name \"x\"]]"),
            None
        );
    }

    #[test]
    fn test_monotonic_high_water_and_phase_reset() {
        let sink = SharedBuf::default();
        // Zero interval so every non-stale event is emitted for deterministic inspection
        let emitter = SidecarEmitter::with_sink_and_throttle(sink.clone(), Duration::ZERO, 1);

        let mut e1 = ProgressEvent::new(ProgressStatus::Parsing);
        e1.total = Some(20);
        e1.done = Some(10);
        e1.bytes_done = Some(1_000);
        emitter.emit_progress(e1);

        // Stale out-of-order update (done < 10) must be dropped
        let mut stale = ProgressEvent::new(ProgressStatus::Parsing);
        stale.total = Some(20);
        stale.done = Some(7);
        stale.bytes_done = Some(900);
        emitter.emit_progress(stale);

        // Newer done count with slightly behind bytes_done must clamp bytes_done to 1000
        let mut clamp = ProgressEvent::new(ProgressStatus::Parsing);
        clamp.total = Some(20);
        clamp.done = Some(11);
        clamp.bytes_done = Some(950);
        emitter.emit_progress(clamp);

        // Event with done: None must not reset high_water_done / last_emitted_done
        let mut no_done = ProgressEvent::new(ProgressStatus::Parsing);
        no_done.file = Some("src/extra.rs".to_string());
        emitter.emit_progress(no_done);

        // Still stale relative to done=11 -> must still be dropped
        let mut still_stale = ProgressEvent::new(ProgressStatus::Parsing);
        still_stale.total = Some(20);
        still_stale.done = Some(10);
        emitter.emit_progress(still_stale);

        // Phase change to Emitting resets high-water cleanly
        let mut emit_phase = ProgressEvent::new(ProgressStatus::Emitting);
        emit_phase.total = Some(20);
        emit_phase.done = Some(1);
        emit_phase.bytes_done = Some(50);
        emitter.emit_progress(emit_phase);

        let out = sink.contents();
        let events: Vec<ProgressEvent> = out
            .lines()
            .map(|l| ProgressEvent::parse_line(l).expect("valid @PROG line"))
            .collect();

        assert_eq!(events.len(), 4);
        assert_eq!(events[0].done, Some(10));
        assert_eq!(events[0].bytes_done, Some(1_000));
        assert_eq!(events[1].done, Some(11));
        assert_eq!(events[1].bytes_done, Some(1_000));
        assert_eq!(events[2].done, None);
        assert_eq!(events[3].status, ProgressStatus::Emitting);
        assert_eq!(events[3].done, Some(1));
        assert_eq!(events[3].bytes_done, Some(50));
    }

    #[test]
    fn test_throttling_and_immediate_milestones() {
        let sink = SharedBuf::default();
        // Large time interval so only stride / milestones trigger
        let emitter =
            SidecarEmitter::with_sink_and_throttle(sink.clone(), Duration::from_secs(60), 64);

        emitter.emit_progress(ProgressEvent::init(100, 10_000));

        for i in 1..=100u64 {
            let mut ev = ProgressEvent::new(ProgressStatus::Parsing);
            ev.total = Some(100);
            ev.done = Some(i);
            ev.bytes_done = Some(i * 100);
            emitter.emit_progress(ev);
        }

        emitter.emit_progress(ProgressEvent::new(ProgressStatus::Done));

        let out = sink.contents();
        let events: Vec<ProgressEvent> = out
            .lines()
            .map(|l| ProgressEvent::parse_line(l).expect("valid @PROG line"))
            .collect();

        // Expect: Init, Parsing(1 - phase change), Parsing(65 - stride 64), Parsing(100 - complete), Done
        assert_eq!(events.len(), 5);
        assert_eq!(events[0].status, ProgressStatus::Init);
        assert_eq!(events[1].done, Some(1));
        assert_eq!(events[2].done, Some(65));
        assert_eq!(events[3].done, Some(100));
        assert_eq!(events[4].status, ProgressStatus::Done);
    }

    #[test]
    fn test_concurrent_diag_non_interleaving_and_unthrottled() {
        let sink = SharedBuf::default();
        let emitter = Arc::new(SidecarEmitter::with_sink(sink.clone()));
        let threads = 8usize;
        let per_thread = 100usize;

        let mut handles = Vec::with_capacity(threads);
        for t in 0..threads {
            let emitter_clone = Arc::clone(&emitter);
            handles.push(thread::spawn(move || {
                for i in 0..per_thread {
                    let diag = DiagnosticEvent::new(
                        "warn",
                        format!("src/file_{t}_{i}.rs"),
                        i64::try_from(i + 1).unwrap_or(1),
                        1,
                        format!("sym_{t}_{i}"),
                        "TestDiag",
                        format!("message from thread {t} iteration {i}"),
                    );
                    emitter_clone.emit_diag(&diag);
                }
            }));
        }

        for h in handles {
            h.join().expect("diag thread panicked");
        }

        let out = sink.contents();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), threads * per_thread);
        for line in lines {
            assert!(
                line.starts_with(SIDE_DIAG_PREFIX),
                "corrupted line prefix: {line}"
            );
            assert!(
                DiagnosticEvent::parse_line(line).is_some(),
                "corrupted JSON payload: {line}"
            );
        }
    }

    #[test]
    fn test_atomic_phase_tracker_counts() {
        let sink = SharedBuf::default();
        let emitter = SidecarEmitter::with_sink(sink);
        let tracker = AtomicPhaseTracker::new(&emitter, ProgressStatus::Emitting, 5, 500);

        tracker.record_file(Some("a.rs"), 100, 10);
        tracker.record_file(Some("b.rs"), 150, 20);
        tracker.record_failure(Some("c.rs"), 50);
        tracker.record_skipped(200);

        assert_eq!(tracker.done(), 4);
        assert_eq!(tracker.bytes_done(), 500);
        assert_eq!(tracker.failed(), 1);
        assert_eq!(tracker.skipped(), 1);
        assert_eq!(tracker.facts(), 30);
    }

    #[test]
    fn test_resolve_thread_budget_precedence() {
        assert_eq!(resolve_thread_budget_with(Some(6), Some("12"), 16), 6);
        assert_eq!(resolve_thread_budget_with(Some(0), Some("12"), 16), 12);
        assert_eq!(resolve_thread_budget_with(None, Some(" 8 "), 16), 8);
        assert_eq!(resolve_thread_budget_with(None, Some("0"), 16), 16);
        assert_eq!(resolve_thread_budget_with(None, Some("invalid"), 16), 16);
        assert_eq!(resolve_thread_budget_with(None, None, 0), 1);
    }
}
