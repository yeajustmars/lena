// lena-cli/src/index.rs

//! Coordinated Multi-Adapter Indexing Orchestrator, Dynamic CPU Budget Scheduler,
//! 15 Hz `indicatif` Dashboard (with Non-TTY CI Fallback), and `comfy-table` Summary.

#![deny(warnings)]

use std::{
    collections::HashSet,
    io::IsTerminal,
    num::NonZeroUsize,
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use comfy_table::{Cell, CellAlignment, ContentArrangement, Table, presets::UTF8_FULL_CONDENSED};
use indicatif::{HumanBytes, MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use lena_core::{
    config::{AdapterDefinition, AdaptersConfig, ReportConfig},
    db::LenaDb,
    ingest::{IngestOptions, ingest_stream_with_options},
    registry::GraphSymbolRegistry,
    report::{AdapterRunStatus, AdapterSummary, Diagnostic, IndexingReport},
    state::{
        AdapterScanPlan, CheckpointCoordinator, IndexCheckpointState, IndexMode,
        cleanup_run_manifests, current_unix_nanos, is_official_adapter_command, manifest_file_path,
        plan_workspace_scan, retract_stale_entities, state_file_path,
    },
};
use lena_protocol::sidecar::{
    DiagnosticEvent, ProgressEvent, ProgressStatus, SIDE_DIAG_PREFIX, SIDE_PROG_PREFIX,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::Semaphore,
    task::JoinSet,
};
use tracing::{debug, error, info, warn};

use crate::adapter::{check_adapter_version_drift, resolve_binary};

pub struct IndexOptions {
    pub target: PathBuf,
    pub concurrency: Option<usize>,
    pub threads: Option<usize>,
    pub explicit_adapters: Option<Vec<String>>,
    pub run_all: bool,
    pub dry_run: bool,
    pub mode: IndexMode,
    pub strict: bool,
    pub verbose: bool,
    pub backend_descriptor: String,
    pub config: AdaptersConfig,
    pub report_config: ReportConfig,
}

/// Host-aware CPU concurrency and per-adapter worker thread allocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceBudget {
    pub host_cores: usize,
    pub total_threads: usize,
    pub max_concurrent_adapters: usize,
    pub threads_per_adapter: usize,
}

/// Computes coordinated subprocess concurrency and per-adapter worker budgets from logical host
/// core count, active adapters, and optional CLI overrides (`--threads`, `--concurrency`).
#[must_use]
pub fn compute_resource_budget(
    host_cores: usize,
    active_adapters: usize,
    cli_threads: Option<usize>,
    cli_concurrency: Option<usize>,
) -> ResourceBudget {
    let c = host_cores.max(1);
    let total_threads = cli_threads
        .filter(|&n| n > 0)
        .unwrap_or_else(|| if c <= 3 { c } else { c - (c / 8).max(1) });

    let max_concurrent_adapters = if active_adapters == 0 {
        1
    } else if let Some(p) = cli_concurrency.filter(|&n| n > 0) {
        p.min(active_adapters).max(1)
    } else {
        (total_threads / 2).clamp(1, 6).min(active_adapters).max(1)
    };

    let threads_per_adapter = (total_threads / max_concurrent_adapters).max(1);

    ResourceBudget {
        host_cores: c,
        total_threads,
        max_concurrent_adapters,
        threads_per_adapter,
    }
}

/// RAII guard ensuring ephemeral `.lena/tmp/manifest-<run_id>-*` files are removed on exit.
struct ManifestCleanupGuard {
    project_root: PathBuf,
    run_id: String,
}

impl Drop for ManifestCleanupGuard {
    fn drop(&mut self) {
        cleanup_run_manifests(&self.project_root, &self.run_id);
    }
}

/// Shared atomic progress aggregator driving the overall byte-weighted header progress bar.
struct OverallProgress {
    bar: ProgressBar,
    total_files: AtomicU64,
    files_done: AtomicU64,
    total_bytes: AtomicU64,
    bytes_done: AtomicU64,
    total_units: AtomicU64,
    units_done: AtomicU64,
    started_at: Instant,
    is_tty: bool,
}

impl OverallProgress {
    fn new(bar: ProgressBar, total_files: u64, total_bytes: u64, is_tty: bool) -> Self {
        let base_units = if total_bytes > 0 {
            total_bytes.saturating_mul(2)
        } else {
            total_files.max(1).saturating_mul(2)
        };
        bar.set_length(base_units.max(1));
        let inst = Self {
            bar,
            total_files: AtomicU64::new(total_files),
            files_done: AtomicU64::new(0),
            total_bytes: AtomicU64::new(total_bytes),
            bytes_done: AtomicU64::new(0),
            total_units: AtomicU64::new(base_units.max(1)),
            units_done: AtomicU64::new(0),
            started_at: Instant::now(),
            is_tty,
        };
        inst.refresh_bar();
        inst
    }

    fn add_units(&self, delta_units: u64, delta_files: u64, delta_bytes: u64) {
        if delta_units > 0 {
            let new_units = self.units_done.fetch_add(delta_units, Ordering::Relaxed) + delta_units;
            let cap = self.total_units.load(Ordering::Relaxed);
            self.bar.set_position(new_units.min(cap));
        }
        if delta_files > 0 {
            self.files_done.fetch_add(delta_files, Ordering::Relaxed);
        }
        if delta_bytes > 0 {
            self.bytes_done.fetch_add(delta_bytes, Ordering::Relaxed);
        }
        self.refresh_bar();
    }

    fn expand_totals(&self, extra_files: u64, extra_bytes: u64, extra_units: u64) {
        if extra_files > 0 {
            self.total_files.fetch_add(extra_files, Ordering::Relaxed);
        }
        if extra_bytes > 0 {
            self.total_bytes.fetch_add(extra_bytes, Ordering::Relaxed);
        }
        if extra_units > 0 {
            let new_total =
                self.total_units.fetch_add(extra_units, Ordering::Relaxed) + extra_units;
            self.bar.set_length(new_total.max(1));
        }
        self.refresh_bar();
    }

    fn refresh_bar(&self) {
        if !self.is_tty {
            return;
        }
        let f_done = self.files_done.load(Ordering::Relaxed);
        let f_tot = self.total_files.load(Ordering::Relaxed);
        let b_done = self.bytes_done.load(Ordering::Relaxed);
        let b_tot = self.total_bytes.load(Ordering::Relaxed);
        let u_done = self.units_done.load(Ordering::Relaxed);
        let u_tot = self.total_units.load(Ordering::Relaxed).max(1);

        let elapsed = self.started_at.elapsed().as_secs_f64();
        let rate = if elapsed > 0.05 {
            f_done as f64 / elapsed
        } else {
            0.0
        };

        let eta_str = if u_done > 0 && u_done < u_tot && elapsed > 0.25 {
            let remaining = (u_tot - u_done) as f64;
            let secs = (remaining / (u_done as f64 / elapsed)).round() as u64;
            format_eta(secs)
        } else if u_done >= u_tot {
            "0s".to_string()
        } else {
            "--".to_string()
        };

        self.bar.set_message(format!(
            "{f_done}/{f_tot} files • {}/{} • {rate:.1} files/s • ETA {eta_str}",
            HumanBytes(b_done.min(b_tot.max(b_done))),
            HumanBytes(b_tot),
        ));
    }
}

fn format_eta(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

/// Pure, monotonic v1+v2 sidecar progress state machine for a single adapter subprocess.
#[derive(Debug, Clone)]
pub struct AdapterProgressState {
    pub phase: ProgressStatus,
    pub total_files: u64,
    pub total_bytes: u64,
    pub use_byte_weight: bool,
    pub total_units: u64,
    pub units_done: u64,
    pub files_done: u64,
    pub bytes_done: u64,
    pub facts_live: u64,
    pub files_discovered: Option<u64>,
    pub files_parsed: Option<u64>,
    pub files_failed: Option<u64>,
    pub files_skipped: Option<u64>,
    pub facts_emitted: Option<u64>,
    pub discover_ms: u64,
    pub parse_ms: u64,
    pub emit_ms: u64,
    pub warn_count: usize,
    pub error_count: usize,
    pub current_file: Option<String>,
    v1_parse_ticks: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProgressDelta {
    pub units_delta: u64,
    pub files_delta: u64,
    pub bytes_delta: u64,
    pub extra_total_files: u64,
    pub extra_total_bytes: u64,
    pub extra_total_units: u64,
}

impl AdapterProgressState {
    #[must_use]
    pub fn new(queued_files: u64, queued_bytes: u64) -> Self {
        let use_byte_weight = queued_bytes > 0;
        let base = if use_byte_weight {
            queued_bytes
        } else {
            queued_files.max(1)
        };
        Self {
            phase: ProgressStatus::Discovering,
            total_files: queued_files,
            total_bytes: queued_bytes,
            use_byte_weight,
            total_units: base.saturating_mul(2),
            units_done: 0,
            files_done: 0,
            bytes_done: 0,
            facts_live: 0,
            files_discovered: None,
            files_parsed: None,
            files_failed: None,
            files_skipped: None,
            facts_emitted: None,
            discover_ms: 0,
            parse_ms: 0,
            emit_ms: 0,
            warn_count: 0,
            error_count: 0,
            current_file: None,
            v1_parse_ticks: 0,
        }
    }

    /// Applies an incoming v1 or v2 `@PROG:` event and returns the monotonic delta for updating
    /// the adapter bar and overall header bar.
    pub fn apply_progress(&mut self, ev: &ProgressEvent) -> ProgressDelta {
        let mut delta = ProgressDelta::default();
        self.phase = ev.status;

        if let Some(ref f) = ev.file {
            self.current_file = Some(f.clone());
        }
        if let Some(facts) = ev.facts {
            self.facts_live = self.facts_live.max(facts);
        }

        // Handle late denominator discovery (e.g. legacy custom adapters without a manifest)
        if let Some(tot) = ev.total
            && tot > self.total_files
        {
            delta.extra_total_files = tot - self.total_files;
            self.total_files = tot;
        }
        if let Some(tb) = ev.total_bytes
            && tb > self.total_bytes
        {
            delta.extra_total_bytes = tb - self.total_bytes;
            self.total_bytes = tb;
            self.use_byte_weight = true;
        }

        let desired_total_units = if self.use_byte_weight {
            self.total_bytes.max(1).saturating_mul(2)
        } else {
            self.total_files.max(1).saturating_mul(2)
        };
        if desired_total_units > self.total_units {
            delta.extra_total_units = desired_total_units - self.total_units;
            self.total_units = desired_total_units;
        }

        let half = (self.total_units / 2).max(1);
        let is_v1 = ev.v.is_none();

        match ev.status {
            ProgressStatus::Discovering | ProgressStatus::Init => {}
            ProgressStatus::Parsing => {
                let done_files = if let Some(d) = ev.done {
                    d
                } else if is_v1 {
                    self.v1_parse_ticks += 1;
                    self.v1_parse_ticks
                } else {
                    self.files_done
                };

                let clamped_files = if self.total_files > 0 {
                    done_files.min(self.total_files)
                } else {
                    done_files
                };
                if clamped_files > self.files_done {
                    delta.files_delta = clamped_files - self.files_done;
                    self.files_done = clamped_files;
                }

                if let Some(bd) = ev.bytes_done {
                    let clamped_bytes = if self.total_bytes > 0 {
                        bd.min(self.total_bytes)
                    } else {
                        bd
                    };
                    if clamped_bytes > self.bytes_done {
                        delta.bytes_delta = clamped_bytes - self.bytes_done;
                        self.bytes_done = clamped_bytes;
                    }
                }

                let target_units = if is_v1 {
                    // Legacy v1 adapters only emit Parsing; map directly across 0..100%
                    clamped_files.saturating_mul(2).min(self.total_units)
                } else if self.use_byte_weight {
                    self.bytes_done.min(half)
                } else {
                    clamped_files.min(half)
                };

                if target_units > self.units_done {
                    delta.units_delta = target_units - self.units_done;
                    self.units_done = target_units;
                }
            }
            ProgressStatus::Emitting => {
                let emit_progress = if self.use_byte_weight {
                    ev.bytes_done.unwrap_or(0).min(half)
                } else {
                    ev.done.unwrap_or(0).min(half)
                };
                let target_units = half.saturating_add(emit_progress).min(self.total_units);
                if target_units > self.units_done {
                    delta.units_delta = target_units - self.units_done;
                    self.units_done = target_units;
                }

                if let Some(d) = ev.done {
                    let clamped = if self.total_files > 0 {
                        d.min(self.total_files)
                    } else {
                        d
                    };
                    if clamped > self.files_done {
                        delta.files_delta = clamped - self.files_done;
                        self.files_done = clamped;
                    }
                }
                if let Some(bd) = ev.bytes_done {
                    let clamped = if self.total_bytes > 0 {
                        bd.min(self.total_bytes)
                    } else {
                        bd
                    };
                    if clamped > self.bytes_done {
                        delta.bytes_delta = clamped - self.bytes_done;
                        self.bytes_done = clamped;
                    }
                }
            }
            ProgressStatus::Done => {
                self.files_discovered = ev.files_discovered.or(self.files_discovered);
                self.files_parsed = ev.files_parsed.or(self.files_parsed);
                self.files_failed = ev.files_failed.or(self.files_failed);
                self.files_skipped = ev.files_skipped.or(self.files_skipped);
                self.facts_emitted = ev.facts_emitted.or(self.facts_emitted);
                if let Some(ms) = ev.discover_ms {
                    self.discover_ms = ms;
                }
                if let Some(ms) = ev.parse_ms {
                    self.parse_ms = ms;
                }
                if let Some(ms) = ev.emit_ms {
                    self.emit_ms = ms;
                }
                if let Some(fe) = ev.facts_emitted {
                    self.facts_live = self.facts_live.max(fe);
                }
                let final_delta = self.finish();
                delta.units_delta += final_delta.units_delta;
                delta.files_delta += final_delta.files_delta;
                delta.bytes_delta += final_delta.bytes_delta;
            }
        }

        delta
    }

    pub fn record_diag_level(&mut self, level: &str) {
        match level.to_ascii_lowercase().as_str() {
            "error" | "err" => self.error_count += 1,
            "warn" | "warning" => self.warn_count += 1,
            _ => {}
        }
    }

    /// Snaps remaining progress counters to 100% upon subprocess completion.
    pub fn finish(&mut self) -> ProgressDelta {
        let mut delta = ProgressDelta::default();
        if self.total_units > self.units_done {
            delta.units_delta = self.total_units - self.units_done;
            self.units_done = self.total_units;
        }
        if self.total_files > self.files_done {
            delta.files_delta = self.total_files - self.files_done;
            self.files_done = self.total_files;
        }
        if self.total_bytes > self.bytes_done {
            delta.bytes_delta = self.total_bytes - self.bytes_done;
            self.bytes_done = self.total_bytes;
        }
        delta
    }

    #[must_use]
    pub fn phase_label(&self) -> &'static str {
        match self.phase {
            ProgressStatus::Discovering => "scan",
            ProgressStatus::Init => "init",
            ProgressStatus::Parsing => "parse",
            ProgressStatus::Emitting => "emit",
            ProgressStatus::Done => "done",
        }
    }

    #[must_use]
    pub fn format_bar_message(&self, lang: &str) -> String {
        let mut msg = format!(
            "{lang:<10} [{}] {}/{} files • {} facts",
            self.phase_label(),
            self.files_done,
            self.total_files.max(self.files_done),
            self.facts_live,
        );
        if self.warn_count > 0 {
            msg.push_str(&format!(" • ⚠ {}", self.warn_count));
        }
        if self.error_count > 0 {
            msg.push_str(&format!(" • ✖ {}", self.error_count));
        }
        msg
    }
}

struct PlannedAdapterLaunch {
    lang: String,
    def: AdapterDefinition,
    bin_path: PathBuf,
    manifest_path: Option<PathBuf>,
    scan_plan: Option<AdapterScanPlan>,
}

struct AdapterTask {
    launch: PlannedAdapterLaunch,
    target: PathBuf,
    db: Arc<LenaDb>,
    registry: Arc<GraphSymbolRegistry>,
    coordinator: Arc<CheckpointCoordinator>,
    semaphore: Arc<Semaphore>,
    pb: ProgressBar,
    overall: Arc<OverallProgress>,
    report: Arc<Mutex<IndexingReport>>,
    threads_per_adapter: usize,
    dry_run: bool,
    is_tty: bool,
    verbose: bool,
}

struct AdapterTaskResult {
    lang: String,
    facts_ingested: usize,
    summary: AdapterSummary,
    fatal_error: Option<String>,
}

fn expand_tilde(path_str: &str) -> String {
    if path_str.starts_with("~/")
        && let Some(home) = dirs::home_dir()
    {
        return path_str.replacen('~', &home.to_string_lossy(), 1);
    }
    path_str.to_string()
}

fn resolve_uncommitted_file_failures(
    dry_run: bool,
    exit_ok: bool,
    queued_files: u64,
    observed_files_done: u64,
    coordinator: &CheckpointCoordinator,
    lang: &str,
) -> usize {
    if dry_run {
        if exit_ok {
            0
        } else {
            usize::try_from(queued_files.saturating_sub(observed_files_done)).unwrap_or(0)
        }
    } else {
        coordinator
            .finalize_adapter(lang, exit_ok)
            .unwrap_or_else(|err| {
                error!("[{lang}] Failed to finalize checkpoint state: {err}");
                0
            })
    }
}

async fn run_adapter(task: AdapterTask) -> AdapterTaskResult {
    let AdapterTask {
        launch,
        target,
        db,
        registry,
        coordinator,
        semaphore,
        pb,
        overall,
        report,
        threads_per_adapter,
        dry_run,
        is_tty,
        verbose,
    } = task;

    let lang = launch.lang;
    let Ok(_permit) = semaphore.acquire_owned().await else {
        return AdapterTaskResult {
            lang,
            facts_ingested: 0,
            summary: AdapterSummary {
                status: AdapterRunStatus::Failed,
                ..Default::default()
            },
            fatal_error: Some("Adapter concurrency semaphore closed unexpectedly".to_string()),
        };
    };

    let adapter_start = Instant::now();

    let queued_files = launch.scan_plan.as_ref().map_or(0, |p| {
        u64::try_from(p.queued_files.len()).unwrap_or(u64::MAX)
    });
    let queued_bytes = launch.scan_plan.as_ref().map_or(0, |p| p.queued_bytes);
    let discovered_files = launch.scan_plan.as_ref().map_or(0, |p| p.discovered_files);
    let skipped_unchanged = launch
        .scan_plan
        .as_ref()
        .map_or(0, |p| p.skipped_unchanged_files);

    let state = Arc::new(Mutex::new(AdapterProgressState::new(
        queued_files,
        queued_bytes,
    )));
    {
        let st = state.lock().unwrap_or_else(PoisonError::into_inner);
        pb.set_length(st.total_units.max(1));
        pb.set_message(st.format_bar_message(&lang));
    }

    if !is_tty {
        info!(
            "[{lang}] started ({queued_files} queued file(s), {}, threads={threads_per_adapter})",
            HumanBytes(queued_bytes),
        );
    }

    let mut cmd = Command::new(&launch.bin_path);
    for arg in &launch.def.args {
        cmd.arg(expand_tilde(arg));
    }

    // Place `--threads` and `--manifest` BEFORE positional `<target>` so both Rust `clap`
    // and Go's `flag.Parse()` parse all flags properly.
    if let Some(ref manifest_path) = launch.manifest_path {
        cmd.arg("--threads")
            .arg(threads_per_adapter.to_string())
            .arg("--manifest")
            .arg(manifest_path);
    }
    cmd.arg(&target)
        .env("LENA_THREADS", threads_per_adapter.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let err_msg = format!("Failed to spawn {}: {e}", launch.bin_path.display());
            pb.finish_with_message(format!("{lang:<10} [fail] spawn error"));
            let summary = AdapterSummary {
                status: AdapterRunStatus::Failed,
                files_discovered: discovered_files,
                files_skipped: skipped_unchanged,
                files_failed: launch
                    .scan_plan
                    .as_ref()
                    .map_or(0, |p| p.queued_files.len()),
                duration_ms: u64::try_from(adapter_start.elapsed().as_millis()).unwrap_or(u64::MAX),
                ..Default::default()
            };
            if let Ok(mut r) = report.lock() {
                r.record_adapter_summary(&lang, summary.clone());
            }
            return AdapterTaskResult {
                lang,
                facts_ingested: 0,
                summary,
                fatal_error: Some(err_msg),
            };
        }
    };

    // Concurrently consume stderr for v1/v2 @PROG: and @DIAG: without calling pb.suspend()
    let stderr_task = child.stderr.take().map(|stderr| {
        let pb_clone = pb.clone();
        let overall_clone = Arc::clone(&overall);
        let state_clone = Arc::clone(&state);
        let report_clone = Arc::clone(&report);
        let coord_clone = Arc::clone(&coordinator);
        let lang_clone = lang.clone();

        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.starts_with(SIDE_PROG_PREFIX) {
                    if let Some(ev) = ProgressEvent::parse_line(&line) {
                        let (delta, new_len, new_pos, msg) = {
                            let mut st = state_clone.lock().unwrap_or_else(PoisonError::into_inner);
                            let delta = st.apply_progress(&ev);
                            (
                                delta,
                                st.total_units.max(1),
                                st.units_done,
                                st.format_bar_message(&lang_clone),
                            )
                        };
                        if delta.extra_total_units > 0 {
                            pb_clone.set_length(new_len);
                            overall_clone.expand_totals(
                                delta.extra_total_files,
                                delta.extra_total_bytes,
                                delta.extra_total_units,
                            );
                        }
                        pb_clone.set_position(new_pos.min(new_len));
                        pb_clone.set_message(msg);
                        overall_clone.add_units(
                            delta.units_delta,
                            delta.files_delta,
                            delta.bytes_delta,
                        );
                    }
                } else if line.starts_with(SIDE_DIAG_PREFIX) {
                    if let Some(ev) = DiagnosticEvent::parse_line(&line) {
                        let diag = Diagnostic {
                            level: ev.level.clone(),
                            file: ev.file.clone(),
                            line: ev.line,
                            col: ev.col,
                            symbol: ev.symbol,
                            category: ev.category,
                            message: ev.message,
                            adapter: lang_clone.clone(),
                        };

                        if diag.level.eq_ignore_ascii_case("error") && !diag.file.is_empty() {
                            coord_clone.record_file_diagnostic_error(&lang_clone, &diag.file);
                        }

                        if let Ok(mut r) = report_clone.lock() {
                            r.record_diagnostic(diag);
                        }

                        let msg = {
                            let mut st = state_clone.lock().unwrap_or_else(PoisonError::into_inner);
                            st.record_diag_level(&ev.level);
                            st.format_bar_message(&lang_clone)
                        };
                        pb_clone.set_message(msg);

                        if !is_tty && verbose {
                            warn!("[{lang_clone} DIAG] {line}");
                        }
                    }
                } else if verbose && !is_tty {
                    debug!("[{lang_clone}] {line}");
                }
            }
        })
    });

    // Stream stdout directly into the pipelined MesoDB ingestion engine with causal checkpointing
    let coord_cb = Arc::clone(&coordinator);
    let lang_cb = lang.clone();
    let ingest_opts = IngestOptions::new()
        .with_allow_incomplete_facts(false)
        .with_dry_run(dry_run)
        .with_registry(registry)
        .with_on_files_committed(Arc::new(move |markers| {
            if let Err(err) = coord_cb.mark_files_committed(&lang_cb, markers) {
                error!("[{lang_cb}] Failed to persist checkpoint commit: {err}");
            }
        }));

    let ingest_result = if let Some(stdout) = child.stdout.take() {
        ingest_stream_with_options(&db, stdout, &lang, ingest_opts).await
    } else {
        Ok(lena_core::ingest::IngestStats::default())
    };

    let wait_res = child.wait().await;
    if let Some(handle) = stderr_task {
        let _ = handle.await;
    }

    let elapsed = adapter_start.elapsed();
    let exit_code = wait_res.as_ref().ok().and_then(|s| s.code());
    let exit_ok = wait_res.as_ref().is_ok_and(|s| s.success());

    // Capture observed progress before snapping bars to 100%
    let (observed_files_done, final_state) = {
        let mut st = state.lock().unwrap_or_else(PoisonError::into_inner);
        let observed = st.files_done;
        let rem = st.finish();
        overall.add_units(rem.units_delta, rem.files_delta, rem.bytes_delta);
        (observed, st.clone())
    };

    let newly_failed_pending = resolve_uncommitted_file_failures(
        dry_run,
        exit_ok,
        queued_files,
        observed_files_done,
        &coordinator,
        &lang,
    );

    let (ingest_stats, ingest_err_msg) = match ingest_result {
        Ok(stats) => (stats, None),
        Err(e) => (
            lena_core::ingest::IngestStats::default(),
            Some(format!("Ingestion error for [{lang}]: {e}")),
        ),
    };

    let files_failed_from_prog = final_state
        .files_failed
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0);
    let files_failed = files_failed_from_prog.max(newly_failed_pending);

    let files_parsed = final_state
        .files_parsed
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or_else(|| {
            if ingest_stats.files_committed > 0 {
                ingest_stats.files_committed
            } else {
                usize::try_from(final_state.files_done)
                    .unwrap_or(0)
                    .saturating_sub(files_failed)
            }
        });

    let reported_discovered = final_state
        .files_discovered
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0);
    let total_discovered = discovered_files.max(reported_discovered + skipped_unchanged);
    let total_skipped = skipped_unchanged
        + final_state
            .files_skipped
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0);

    let mut fatal_error = ingest_err_msg;
    if let Err(ref e) = wait_res {
        fatal_error = Some(format!("Failed waiting for adapter [{lang}]: {e}"));
    } else if !exit_ok {
        let code_str = exit_code.map_or_else(|| "signal".to_string(), |c| c.to_string());
        fatal_error = Some(format!("Adapter [{lang}] exited with status {code_str}"));
    }

    let status = if fatal_error.is_some() {
        AdapterRunStatus::Failed
    } else if files_failed > 0
        || final_state.error_count > 0
        || ingest_stats.parse_errors > 0
        || ingest_stats.validation_errors > 0
        || ingest_stats.failed_chunks > 0
    {
        AdapterRunStatus::PartialFailure
    } else {
        AdapterRunStatus::Success
    };

    let summary = AdapterSummary {
        status,
        exit_code,
        total_facts: ingest_stats.facts_ingested,
        files_discovered: total_discovered,
        files_parsed,
        files_skipped: total_skipped,
        files_failed,
        bytes_processed: queued_bytes.max(final_state.bytes_done),
        duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        discover_ms: final_state.discover_ms,
        parse_ms: final_state.parse_ms,
        emit_ms: final_state.emit_ms,
        ingest_ms: ingest_stats.ingest_duration_ms,
        diagnostic_count: final_state.error_count + final_state.warn_count,
        error_count: final_state.error_count,
        warn_count: final_state.warn_count,
        info_count: 0,
        ingest_parse_errors: ingest_stats.parse_errors,
        ingest_validation_errors: ingest_stats.validation_errors,
        ingest_failed_chunks: ingest_stats.failed_chunks,
    };

    if let Ok(mut r) = report.lock() {
        r.record_adapter_summary(&lang, summary.clone());
    }

    let finish_badge = match status {
        AdapterRunStatus::Success => "done",
        AdapterRunStatus::SkippedUnchanged => "cached",
        AdapterRunStatus::PartialFailure => "partial",
        AdapterRunStatus::Failed => "failed",
        AdapterRunStatus::NotFound => "missing",
    };
    pb.set_position(pb.length().unwrap_or(1));
    pb.finish_with_message(format!(
        "{lang:<10} [{finish_badge}] {files_parsed} ok / {files_failed} fail • {} facts ({elapsed:.2?})",
        ingest_stats.facts_ingested,
    ));

    if !is_tty {
        info!(
            "[{lang}] finished: status={} files_ok={files_parsed} files_fail={files_failed} facts={} wall={elapsed:.2?}",
            status.as_str(),
            ingest_stats.facts_ingested,
        );
    }

    AdapterTaskResult {
        lang,
        facts_ingested: ingest_stats.facts_ingested,
        summary,
        fatal_error,
    }
}

fn render_summary_table(report: &IndexingReport) -> String {
    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL_CONDENSED)
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_header(vec![
            Cell::new("Adapter"),
            Cell::new("Status"),
            Cell::new("Files (ok/skip/fail)").set_alignment(CellAlignment::Right),
            Cell::new("Size").set_alignment(CellAlignment::Right),
            Cell::new("Facts").set_alignment(CellAlignment::Right),
            Cell::new("Diags (E/W)").set_alignment(CellAlignment::Right),
            Cell::new("Parse / Wall").set_alignment(CellAlignment::Right),
        ]);

    let mut entries: Vec<(&String, &AdapterSummary)> = report.adapter_summaries.iter().collect();
    entries.sort_by_key(|(lang, _)| *lang);

    for (lang, s) in entries {
        let status_cell = match s.status {
            AdapterRunStatus::Success => "✔ ok".to_string(),
            AdapterRunStatus::SkippedUnchanged => "⏭ cached".to_string(),
            AdapterRunStatus::PartialFailure => "⚠ partial".to_string(),
            AdapterRunStatus::Failed => match s.exit_code {
                Some(code) => format!("✖ failed ({code})"),
                None => "✖ failed".to_string(),
            },
            AdapterRunStatus::NotFound => "✖ not found".to_string(),
        };

        let timing = if s.parse_ms > 0 {
            format!("{}ms / {}ms", s.parse_ms, s.duration_ms)
        } else if s.duration_ms > 0 {
            format!("- / {}ms", s.duration_ms)
        } else {
            "-".to_string()
        };

        table.add_row(vec![
            Cell::new(lang),
            Cell::new(status_cell),
            Cell::new(format!(
                "{}/{}/{}",
                s.files_parsed, s.files_skipped, s.files_failed
            ))
            .set_alignment(CellAlignment::Right),
            Cell::new(HumanBytes(s.bytes_processed).to_string())
                .set_alignment(CellAlignment::Right),
            Cell::new(s.total_facts).set_alignment(CellAlignment::Right),
            Cell::new(format!("{}/{}", s.error_count, s.warn_count))
                .set_alignment(CellAlignment::Right),
            Cell::new(timing).set_alignment(CellAlignment::Right),
        ]);
    }

    table.to_string()
}

pub async fn run(db: &Arc<LenaDb>, opts: IndexOptions) -> Result<()> {
    let IndexOptions {
        target,
        concurrency,
        threads,
        explicit_adapters,
        run_all,
        dry_run,
        mode,
        strict,
        verbose,
        backend_descriptor,
        config,
        report_config,
    } = opts;

    let start_time = Instant::now();
    let project_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let is_tty = std::io::stderr().is_terminal();
    let index_report = Arc::new(Mutex::new(
        IndexingReport::new(&target).with_mode(mode.as_str()),
    ));

    // 1. Resolve candidate adapters & check non-blocking version drift
    let mut candidate_adapters: Vec<(String, AdapterDefinition, PathBuf)> = Vec::new();
    let mut checked_bin_versions: HashSet<PathBuf> = HashSet::new();

    if run_all {
        let mut sorted: Vec<(String, AdapterDefinition)> = config.registered.into_iter().collect();
        sorted.sort_by(|(a, _), (b, _)| a.cmp(b));
        for (lang, def) in sorted {
            if let Some(bin_path) = resolve_binary(&def.command) {
                if checked_bin_versions.insert(bin_path.clone())
                    && let Some(warn_msg) =
                        check_adapter_version_drift(&def.command, &bin_path).await
                {
                    warn!("{warn_msg}");
                }
                candidate_adapters.push((lang, def, bin_path));
            } else {
                debug!(
                    "Skipping [{lang}] because executable '{}' is not installed.",
                    def.command
                );
            }
        }
    } else if let Some(adapters) = explicit_adapters {
        for lang in adapters {
            let Some(def) = config.registered.get(&lang).cloned() else {
                bail!("Unknown adapter '{lang}'. Check your lena.toml configuration.");
            };
            let Some(bin_path) = resolve_binary(&def.command) else {
                let mut report_guard = index_report.lock().unwrap_or_else(PoisonError::into_inner);
                report_guard.record_adapter_summary(
                    &lang,
                    AdapterSummary {
                        status: AdapterRunStatus::NotFound,
                        ..Default::default()
                    },
                );
                report_guard.total_duration_ms =
                    u64::try_from(start_time.elapsed().as_millis()).unwrap_or(u64::MAX);
                let _ = report_guard.write_to_disk(&report_config, &project_root);
                bail!(
                    "Adapter executable '{}' not found in sibling dir, ~/.lena/bin, or PATH.",
                    def.command
                );
            };
            if checked_bin_versions.insert(bin_path.clone())
                && let Some(warn_msg) = check_adapter_version_drift(&def.command, &bin_path).await
            {
                warn!("{warn_msg}");
            }
            candidate_adapters.push((lang, def, bin_path));
        }
    }

    if candidate_adapters.is_empty() {
        info!("No adapters executed. Ensure adapters are installed or check your filters.");
        return Ok(());
    }

    let draw_target = if is_tty {
        ProgressDrawTarget::stderr_with_hz(15)
    } else {
        ProgressDrawTarget::hidden()
    };
    let multi = MultiProgress::with_draw_target(draw_target);

    // 2. Phase 0: Workspace Pre-Processing Scan & Fingerprinting
    let host_cores = std::thread::available_parallelism().map_or(4, NonZeroUsize::get);
    let scan_budget = compute_resource_budget(host_cores, 1, threads, None);

    let builtin_langs: HashSet<String> = candidate_adapters
        .iter()
        .filter(|(_, def, _)| is_official_adapter_command(&def.command))
        .map(|(lang, _, _)| lang.clone())
        .collect();

    let state_path = state_file_path(&project_root, &backend_descriptor, &target);
    let prev_state = match IndexCheckpointState::load_if_exists(&state_path) {
        Ok(s) => s,
        Err(err) => {
            warn!(
                "Could not read prior checkpoint state at {} ({err}); starting fresh scan.",
                state_path.display()
            );
            None
        }
    };

    let scan_spinner = multi.add(ProgressBar::new_spinner());
    if is_tty {
        scan_spinner.set_style(
            ProgressStyle::with_template("{spinner:.cyan} {msg}")
                .unwrap()
                .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏ "),
        );
        scan_spinner.set_message(format!(
            "Scanning workspace {} ({} mode)...",
            target.display(),
            mode.as_str()
        ));
        scan_spinner.enable_steady_tick(Duration::from_millis(80));
    }

    let target_for_scan = target.clone();
    let langs_for_scan = builtin_langs.clone();
    let backend_for_scan = backend_descriptor.clone();
    let spinner_for_scan = scan_spinner.clone();
    let scan_threads = scan_budget.total_threads;

    let scan_plan = tokio::task::spawn_blocking(move || {
        let last_update = Mutex::new(Instant::now());
        let cb = |done: usize, bytes: u64| {
            if !is_tty {
                return;
            }
            if let Ok(mut last) = last_update.try_lock()
                && last.elapsed() >= Duration::from_millis(75)
            {
                *last = Instant::now();
                spinner_for_scan.set_message(format!(
                    "Scanning workspace... {done} files • {}",
                    HumanBytes(bytes)
                ));
            }
        };
        plan_workspace_scan(
            &target_for_scan,
            &langs_for_scan,
            mode,
            prev_state.as_ref(),
            &backend_for_scan,
            scan_threads,
            Some(&cb),
        )
    })
    .await
    .context("Workspace pre-scan task panicked")??;

    // 3. Hydrate GraphSymbolRegistry + Crash-Safe Stale Entity Cleanup
    if is_tty {
        scan_spinner.set_message("Hydrating symbol registry and reconciling modified files...");
    }

    let registry = Arc::new(GraphSymbolRegistry::hydrate(db).await?);
    let coordinator = Arc::new(CheckpointCoordinator::new(
        scan_plan.next_state.clone(),
        state_path.clone(),
        dry_run,
    ));

    // Step A: Persist Pending / PendingDelete checkpoint BEFORE touching MesoDB
    coordinator.persist().with_context(|| {
        format!(
            "Failed to persist checkpoint state to {}",
            state_path.display()
        )
    })?;

    // Step B: Targeted retraction for modified / deleted files
    let mut deleted_files_cleaned = 0usize;
    if !dry_run && !scan_plan.files_requiring_db_cleanup.is_empty() {
        let retraction = retract_stale_entities(db, &scan_plan.files_requiring_db_cleanup).await?;
        registry.prepare_for_retracted_entities(&retraction.retracted_entity_ids);
        deleted_files_cleaned = retraction.deleted_files_cleaned;
        coordinator.complete_deleted_cleanup(&scan_plan.deleted_rel_paths)?;
        debug!(
            "Stale cleanup retracted {} entities ({} shared modules preserved, {} deleted files cleaned).",
            retraction.retracted_entities,
            retraction.preserved_shared_modules,
            retraction.deleted_files_cleaned,
        );
    }

    scan_spinner.finish_and_clear();
    multi.remove(&scan_spinner);

    if !is_tty {
        info!(
            "Pre-scan complete ({}): {} discovered ({}), {} queued ({}), {} skipped unchanged, {} deleted cleaned",
            mode.as_str(),
            scan_plan.total_discovered_files,
            HumanBytes(scan_plan.total_discovered_bytes),
            scan_plan.total_queued_files,
            HumanBytes(scan_plan.total_queued_bytes),
            scan_plan.total_skipped_unchanged,
            deleted_files_cleaned,
        );
    }

    // 4. Write Ephemeral Per-Run Manifests & Filter Zero-Work Built-In Adapters
    let run_id = format!("{}-{}", std::process::id(), current_unix_nanos());
    let _cleanup_guard = ManifestCleanupGuard {
        project_root: project_root.clone(),
        run_id: run_id.clone(),
    };

    let seeded_symbols = registry.seeded_symbols();
    let mut launches: Vec<PlannedAdapterLaunch> = Vec::new();

    for (lang, def, bin_path) in candidate_adapters {
        if is_official_adapter_command(&def.command) {
            let plan = scan_plan.adapters.get(&lang).cloned().unwrap_or_default();
            if plan.discovered_files == 0 {
                if !run_all {
                    if let Ok(mut r) = index_report.lock() {
                        r.record_adapter_summary(
                            &lang,
                            AdapterSummary {
                                status: AdapterRunStatus::SkippedUnchanged,
                                ..Default::default()
                            },
                        );
                    }
                } else {
                    debug!("Skipping [{lang}] (0 matching source files discovered).");
                }
                continue;
            }

            if plan.queued_files.is_empty() {
                if let Ok(mut r) = index_report.lock() {
                    r.record_adapter_summary(
                        &lang,
                        AdapterSummary {
                            status: AdapterRunStatus::SkippedUnchanged,
                            files_discovered: plan.discovered_files,
                            files_skipped: plan.skipped_unchanged_files,
                            ..Default::default()
                        },
                    );
                }
                if !is_tty {
                    info!(
                        "[{lang}] skipped ({} unchanged file(s) cached)",
                        plan.skipped_unchanged_files
                    );
                }
                continue;
            }

            let manifest = plan.build_manifest(&target, seeded_symbols.clone());
            let m_path = manifest_file_path(&project_root, &run_id, &lang);
            manifest
                .write_atomic(&m_path)
                .with_context(|| format!("Failed to write manifest {}", m_path.display()))?;

            launches.push(PlannedAdapterLaunch {
                lang,
                def,
                bin_path,
                manifest_path: Some(m_path),
                scan_plan: Some(plan),
            });
        } else {
            // Custom third-party adapter runs with legacy `<target>` invocation
            launches.push(PlannedAdapterLaunch {
                lang,
                def,
                bin_path,
                manifest_path: None,
                scan_plan: None,
            });
        }
    }

    // 5. Compute Dynamic Budget & Spawn Active Adapters Concurrently
    let mut total_facts = 0usize;
    let mut total_files_indexed = 0usize;
    let mut fatal_errors: Vec<String> = Vec::new();

    if !launches.is_empty() {
        let budget = compute_resource_budget(host_cores, launches.len(), threads, concurrency);
        debug!(
            "Scheduler budget: host_cores={} total_threads={} concurrent_adapters={} threads_per_adapter={}",
            budget.host_cores,
            budget.total_threads,
            budget.max_concurrent_adapters,
            budget.threads_per_adapter,
        );

        let overall_bar = multi.add(ProgressBar::new(1));
        if is_tty {
            overall_bar.set_style(
                ProgressStyle::with_template("{bar:24.cyan/dim} {percent:>3}%  {msg}")
                    .unwrap()
                    .progress_chars("━╸─"),
            );
        }

        let overall = Arc::new(OverallProgress::new(
            overall_bar,
            u64::try_from(scan_plan.total_queued_files).unwrap_or(u64::MAX),
            scan_plan.total_queued_bytes,
            is_tty,
        ));

        let launch_count = launches.len();
        let semaphore = Arc::new(Semaphore::new(budget.max_concurrent_adapters));
        let mut join_set = JoinSet::new();

        for (idx, launch) in launches.into_iter().enumerate() {
            let prefix = if idx + 1 == launch_count {
                "└─ "
            } else {
                "├─ "
            };
            let queued_count = launch
                .scan_plan
                .as_ref()
                .map_or(0, |p| p.queued_files.len());
            let pb = multi.add(ProgressBar::new(1));
            if is_tty {
                pb.set_style(
                    ProgressStyle::with_template(&format!(
                        "{prefix}{{bar:16.green/dim}} {{percent:>3}}%  {{msg}}"
                    ))
                    .unwrap()
                    .progress_chars("█▓░"),
                );
                pb.set_message(format!(
                    "{:<10} [wait] 0/{queued_count} files • queued",
                    launch.lang
                ));
            }

            join_set.spawn(run_adapter(AdapterTask {
                launch,
                target: target.clone(),
                db: Arc::clone(db),
                registry: Arc::clone(&registry),
                coordinator: Arc::clone(&coordinator),
                semaphore: Arc::clone(&semaphore),
                pb,
                overall: Arc::clone(&overall),
                report: Arc::clone(&index_report),
                threads_per_adapter: budget.threads_per_adapter,
                dry_run,
                is_tty,
                verbose,
            }));
        }

        let mut deferred_warnings: Vec<String> = Vec::new();
        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(task_res) => {
                    total_facts += task_res.facts_ingested;
                    total_files_indexed += task_res.summary.files_parsed;
                    if let Some(err_msg) = task_res.fatal_error {
                        fatal_errors.push(err_msg);
                    } else if task_res.summary.status == AdapterRunStatus::PartialFailure {
                        deferred_warnings.push(format!(
                            "[{}] completed with partial failures ({} failed file(s), {} error diag(s))",
                            task_res.lang,
                            task_res.summary.files_failed,
                            task_res.summary.error_count,
                        ));
                    }
                }
                Err(join_err) => {
                    fatal_errors.push(format!("Adapter task panicked: {join_err}"));
                }
            }
        }

        multi.clear().ok();
        for err_msg in &fatal_errors {
            error!("{err_msg}");
        }
        for warn_msg in &deferred_warnings {
            warn!("{warn_msg}");
        }
    } else {
        multi.clear().ok();
    }

    // 6. Finalize Report & Checkpoint Persistence BEFORE Checking Exit Policy
    let elapsed = start_time.elapsed();
    let mut final_report = match Arc::try_unwrap(index_report) {
        Ok(mutex) => mutex.into_inner().unwrap_or_else(PoisonError::into_inner),
        Err(arc) => arc.lock().unwrap_or_else(PoisonError::into_inner).clone(),
    };

    final_report.total_duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    final_report.total_facts_ingested = total_facts;
    final_report.files_discovered = scan_plan.total_discovered_files;
    final_report.files_indexed = total_files_indexed;
    final_report.files_skipped_unchanged = scan_plan.total_skipped_unchanged;
    final_report.files_deleted_cleaned = deleted_files_cleaned;
    final_report.symbols_promoted = registry.promotions_applied();

    if let Err(err) = coordinator.persist() {
        error!("Failed to persist final checkpoint state: {err}");
    }

    let saved_report_path = match final_report.write_to_disk(&report_config, &project_root) {
        Ok(path) if report_config.enabled => Some(path),
        Err(e) => {
            error!("Failed to write indexing report: {e}");
            None
        }
        _ => None,
    };

    // 7. Print Structured comfy-table Summary
    if !final_report.adapter_summaries.is_empty() {
        println!("\n{}", render_summary_table(&final_report));
    }

    if scan_plan.total_skipped_unchanged > 0 {
        info!(
            "Incremental cache: {} unchanged file(s) skipped (use --force to re-index all).",
            scan_plan.total_skipped_unchanged
        );
    }
    if let Some(path) = saved_report_path {
        info!("Indexing report saved to {}", path.display());
    }
    info!(
        "Indexing complete ({}): {total_facts} facts ingested across {total_files_indexed} file(s) in {elapsed:.2?}",
        mode.as_str()
    );

    // 8. Enforce Exit Policy (Fatal Errors Always Non-Zero; Option C `--strict` for Partial Failures)
    if !fatal_errors.is_empty() {
        bail!(
            "Indexing failed with {} fatal adapter error(s): {}",
            fatal_errors.len(),
            fatal_errors.join("; ")
        );
    }

    if strict && final_report.has_strict_failures() {
        bail!(
            "Strict mode (`--strict`) failed: one or more adapters reported failed files, error diagnostics, or ingestion errors."
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn test_host_aware_resource_scheduler_across_core_counts() {
        // 2 cores, 4 active adapters: T=2, P=min(4, clamp(1, 1, 6))=1, per=2
        let b2 = compute_resource_budget(2, 4, None, None);
        assert_eq!(b2.total_threads, 2);
        assert_eq!(b2.max_concurrent_adapters, 1);
        assert_eq!(b2.threads_per_adapter, 2);

        // 4 cores, 4 active adapters: T=4-1=3, P=min(4, clamp(1, 1, 6))=1, per=3
        let b4 = compute_resource_budget(4, 4, None, None);
        assert_eq!(b4.total_threads, 3);
        assert_eq!(b4.max_concurrent_adapters, 1);
        assert_eq!(b4.threads_per_adapter, 3);

        // 8 cores, 4 active adapters: T=8-1=7, P=min(4, clamp(3, 1, 6))=3, per=2
        let b8 = compute_resource_budget(8, 4, None, None);
        assert_eq!(b8.total_threads, 7);
        assert_eq!(b8.max_concurrent_adapters, 3);
        assert_eq!(b8.threads_per_adapter, 2);

        // 16 cores, 4 active adapters: T=16-2=14, P=min(4, clamp(7, 1, 6))=4, per=3
        let b16 = compute_resource_budget(16, 4, None, None);
        assert_eq!(b16.total_threads, 14);
        assert_eq!(b16.max_concurrent_adapters, 4);
        assert_eq!(b16.threads_per_adapter, 3);

        // 32 cores, 10 active adapters: T=32-4=28, P=min(10, clamp(14, 1, 6))=6, per=4
        let b32 = compute_resource_budget(32, 10, None, None);
        assert_eq!(b32.total_threads, 28);
        assert_eq!(b32.max_concurrent_adapters, 6);
        assert_eq!(b32.threads_per_adapter, 4);

        // Explicit CLI overrides
        let custom = compute_resource_budget(16, 4, Some(8), Some(2));
        assert_eq!(custom.total_threads, 8);
        assert_eq!(custom.max_concurrent_adapters, 2);
        assert_eq!(custom.threads_per_adapter, 4);
    }

    #[test]
    fn test_sidecar_v1_and_v2_progress_state_machine_monotonicity() {
        // v1 adapter (no total_bytes, no `v` field)
        let mut v1 = AdapterProgressState::new(0, 0);
        let init_ev = ProgressEvent::parse_line(r#"@PROG:{"status":"init","total":4}"#).unwrap();
        let d0 = v1.apply_progress(&init_ev);
        assert_eq!(v1.total_files, 4);
        assert!(d0.extra_total_units > 0);

        for i in 1..=4 {
            let p_ev = ProgressEvent::parse_line(&format!(
                r#"@PROG:{{"status":"parsing","file":"f{i}.rs"}}"#
            ))
            .unwrap();
            let d = v1.apply_progress(&p_ev);
            assert_eq!(d.files_delta, 1);
            assert_eq!(d.units_delta, 2);
        }
        assert_eq!(v1.units_done, v1.total_units);

        // v2 adapter (byte-weighted Parsing 0..50% + Emitting 50..100% + Done)
        let mut v2 = AdapterProgressState::new(2, 1_000);
        assert_eq!(v2.total_units, 2_000);

        let mut p1 = ProgressEvent::new(ProgressStatus::Parsing);
        p1.total = Some(2);
        p1.total_bytes = Some(1_000);
        p1.done = Some(1);
        p1.bytes_done = Some(400);
        let d1 = v2.apply_progress(&p1);
        assert_eq!(d1.units_delta, 400);
        assert_eq!(v2.units_done, 400);

        // Out-of-order smaller bytes_done never regresses units_done
        let mut stale = ProgressEvent::new(ProgressStatus::Parsing);
        stale.done = Some(1);
        stale.bytes_done = Some(200);
        let d_stale = v2.apply_progress(&stale);
        assert_eq!(d_stale.units_delta, 0);
        assert_eq!(v2.units_done, 400);

        // Transition to Emitting advances past 50% (1000) cleanly
        let mut e1 = ProgressEvent::new(ProgressStatus::Emitting);
        e1.done = Some(1);
        e1.bytes_done = Some(500);
        e1.facts = Some(120);
        let d_emit = v2.apply_progress(&e1);
        assert_eq!(v2.units_done, 1_500);
        assert_eq!(d_emit.units_delta, 1_100);
        assert_eq!(v2.facts_live, 120);

        let mut done_ev = ProgressEvent::new(ProgressStatus::Done);
        done_ev.files_parsed = Some(2);
        done_ev.files_failed = Some(0);
        done_ev.parse_ms = Some(45);
        done_ev.emit_ms = Some(15);
        let d_done = v2.apply_progress(&done_ev);
        assert_eq!(v2.units_done, 2_000);
        assert_eq!(d_done.units_delta, 500);
        assert_eq!(v2.parse_ms, 45);
        assert_eq!(v2.emit_ms, 15);
    }

    #[test]
    fn test_summary_table_renders_all_statuses_without_ansi_tty_feature() {
        let mut report = IndexingReport::new(Path::new(".")).with_mode("incremental");
        report.record_adapter_summary(
            "rust",
            AdapterSummary {
                status: AdapterRunStatus::Success,
                exit_code: Some(0),
                total_facts: 512,
                files_discovered: 10,
                files_parsed: 4,
                files_skipped: 6,
                files_failed: 0,
                bytes_processed: 4096,
                duration_ms: 120,
                parse_ms: 80,
                ..Default::default()
            },
        );
        report.record_adapter_summary(
            "go",
            AdapterSummary {
                status: AdapterRunStatus::Failed,
                exit_code: Some(2),
                files_discovered: 3,
                files_failed: 3,
                error_count: 1,
                duration_ms: 30,
                ..Default::default()
            },
        );
        report.record_adapter_summary(
            "python",
            AdapterSummary {
                status: AdapterRunStatus::SkippedUnchanged,
                files_discovered: 5,
                files_skipped: 5,
                ..Default::default()
            },
        );

        let rendered = render_summary_table(&report);
        assert!(rendered.contains("rust"));
        assert!(rendered.contains("✔ ok"));
        assert!(rendered.contains("✖ failed (2)"));
        assert!(rendered.contains("⏭ cached"));
        assert!(rendered.contains("80ms / 120ms"));
    }

    #[test]
    fn test_dry_run_does_not_sweep_uncommitted_pending_files_to_failed() {
        use lena_protocol::sidecar::FileDoneMarker;
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        for name in ["a.rs", "b.rs", "c.rs"] {
            fs::write(src_dir.join(name), "pub fn demo() {}\n").unwrap();
        }

        let langs = HashSet::from(["rust".to_string()]);
        let noop = |_: usize, _: u64| {};
        let scan_plan = plan_workspace_scan(
            dir.path(),
            &langs,
            IndexMode::Incremental,
            None,
            "embedded:test",
            1,
            Some(&noop),
        )
        .unwrap();
        assert_eq!(scan_plan.total_queued_files, 3);

        // 1. Dry-run with clean exit (0 DB commits): must report 0 failed files
        let dry_coord = CheckpointCoordinator::new(
            scan_plan.next_state.clone(),
            dir.path().join("dry.json"),
            true,
        );
        assert_eq!(
            resolve_uncommitted_file_failures(true, true, 3, 3, &dry_coord, "rust"),
            0
        );
        // Crashed dry-run after 1 of 3 files: must report 2 unprocessed failures
        assert_eq!(
            resolve_uncommitted_file_failures(true, false, 3, 1, &dry_coord, "rust"),
            2
        );

        // 2. Live run with 1 of 3 files committed: sweeps the 2 uncommitted files to Failed
        let live_coord =
            CheckpointCoordinator::new(scan_plan.next_state, dir.path().join("live.json"), false);
        let file_a = src_dir.join("a.rs").to_string_lossy().to_string();
        live_coord
            .mark_files_committed(
                "rust",
                &[FileDoneMarker {
                    file: file_a,
                    rel_path: "src/a.rs".to_string(),
                    bytes: 17,
                    facts: 10,
                }],
            )
            .unwrap();
        assert_eq!(
            resolve_uncommitted_file_failures(false, true, 3, 3, &live_coord, "rust"),
            2
        );
    }
}
