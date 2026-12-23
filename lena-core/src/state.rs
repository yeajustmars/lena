// lena-core/src/state.rs

//! Incremental indexing workspace scanner, racy-`mtime` content fingerprinting,
//! crash-safe `.lena/state/` checkpoints, and targeted `MesoDB` stale-entity retraction.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use lena_protocol::id::{fnv1a_64, hash_reader_128};
use lena_protocol::manifest::{
    AdapterManifest, MANIFEST_VERSION, ManifestFile, SeededSymbol, normalize_rel_path,
};
use lena_protocol::schema::{ATTR_LOC_FILE, TYPE_MODULE};
use lena_protocol::sidecar::FileDoneMarker;
use mesodb_core::db::{QueryInput, QueryOptions};
use mesodb_core::transactor::{EntityRef, TxOp, TxValue};
use mesodb_core::types::Value;
use serde::{Deserialize, Serialize};

use crate::arrow_decode::{col_string_or_empty, col_u64};
use crate::db::{DbError, LenaDb};

/// Schema version for `.lena/state/index-state-<scope>.json`.
pub const STATE_SCHEMA_VERSION: u32 = 1;

/// Minimum age gap (`2 seconds` in nanoseconds) between a file's `mtime` and the checkpoint's
/// write timestamp required before trusting a cached `(bytes, mtime)` fingerprint without
/// re-hashing file bytes.
pub const RACY_MTIME_GUARD_NANOS: u128 = 2_000_000_000;

/// Directories skipped during pre-processing workspace discovery.
pub const IGNORED_WORKSPACE_DIRS: &[&str] = &[
    ".git",
    ".lena",
    "target",
    "node_modules",
    "vendor",
    "venv",
    ".venv",
    "dist",
    "build",
    "__pycache__",
];

const OFFICIAL_ADAPTER_BINARIES: &[&str] = &[
    "lena-adapter-rust",
    "lena-adapter-go",
    "lena-adapter-clojure",
    "lena-adapter-treesitter",
];

const QUERY_FILE_BATCH_SIZE: usize = 500;
const RETRACT_TX_BATCH_SIZE: usize = 2_000;

const fn default_state_version() -> u32 {
    STATE_SCHEMA_VERSION
}

/// Execution mode for `lena index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IndexMode {
    /// Default: skip unchanged `Ingested` files; queue new, modified, `Pending`, and `Failed` files.
    #[default]
    Incremental,
    /// Resume an interrupted or partially failed run (`Pending` + `Failed` + any newly modified files).
    Resume,
    /// Force-process 100% of discovered files while still reusing `EntityId`s via `GraphSymbolRegistry`.
    Force,
}

impl IndexMode {
    /// Returns the canonical lowercase string label used in reports and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Incremental => "incremental",
            Self::Resume => "resume",
            Self::Force => "force",
        }
    }
}

/// Per-file durability lifecycle state inside `.lena/state/index-state-<scope>.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileIndexStatus {
    Pending,
    Ingested,
    Failed,
    PendingDelete,
}

/// Persistent checkpoint metadata for a single tracked workspace file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedFileState {
    pub rel_path: String,
    pub disk_path: String,
    pub adapter: String,
    pub bytes: u64,
    #[serde(default)]
    pub mtime_unix_nanos: Option<u128>,
    pub content_hash: String,
    pub status: FileIndexStatus,
    #[serde(default)]
    pub last_facts: u64,
}

/// On-disk checkpoint state stored under `<project_root>/.lena/state/index-state-<scope>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexCheckpointState {
    #[serde(default = "default_state_version")]
    pub version: u32,
    pub backend_descriptor: String,
    pub target_dir: String,
    #[serde(default)]
    pub written_at_unix_nanos: u128,
    #[serde(default)]
    pub files: BTreeMap<String, TrackedFileState>,
}

impl IndexCheckpointState {
    /// Creates an empty checkpoint state for `(backend_descriptor, target_dir)`.
    #[must_use]
    pub fn new(backend_descriptor: impl Into<String>, target_dir: impl Into<String>) -> Self {
        Self {
            version: STATE_SCHEMA_VERSION,
            backend_descriptor: backend_descriptor.into(),
            target_dir: target_dir.into(),
            written_at_unix_nanos: 0,
            files: BTreeMap::new(),
        }
    }

    /// Loads an existing checkpoint file if present on disk.
    ///
    /// # Errors
    /// Returns an I/O error if reading or parsing an existing state file fails.
    pub fn load_if_exists(path: &Path) -> io::Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let file = File::open(path)?;
        let reader = BufReader::new(file);
        let parsed = serde_json::from_reader(reader)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        Ok(Some(parsed))
    }

    /// Atomically writes this checkpoint state to `path`, stamping `written_at_unix_nanos` with
    /// the current system clock.
    ///
    /// # Errors
    /// Returns any directory creation, serialization, flush, or atomic rename error.
    pub fn write_atomic(&mut self, path: &Path) -> io::Result<()> {
        self.write_atomic_at(path, current_unix_nanos())
    }

    /// Atomically writes this checkpoint state to `path` using an explicit `now_unix_nanos`
    /// timestamp (exposed for deterministic racy-`mtime` unit testing).
    ///
    /// # Errors
    /// Returns any directory creation, serialization, flush, or atomic rename error.
    pub fn write_atomic_at(&mut self, path: &Path, now_unix_nanos: u128) -> io::Result<()> {
        self.written_at_unix_nanos = now_unix_nanos;

        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }

        let mut tmp_name = path
            .file_name()
            .map_or_else(|| OsString::from("index-state.json"), OsStr::to_os_string);
        tmp_name.push(format!(".{}.tmp", std::process::id()));
        let tmp_path = path.with_file_name(tmp_name);

        let write_res = (|| -> io::Result<()> {
            let file = File::create(&tmp_path)?;
            let mut writer = BufWriter::new(file);
            serde_json::to_writer_pretty(&mut writer, self).map_err(io::Error::other)?;
            writer.flush()?;
            Ok(())
        })();

        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        Ok(())
    }
}

/// Returns the current wall-clock time as nanoseconds since `UNIX_EPOCH`.
#[must_use]
pub fn current_unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

/// Returns `true` if `command` refers to one of the four official Leña language adapter binaries.
#[must_use]
pub fn is_official_adapter_command(command: &str) -> bool {
    let base = Path::new(command)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(command);
    let stem = base.strip_suffix(".exe").unwrap_or(base);
    OFFICIAL_ADAPTER_BINARIES.contains(&stem)
}

/// Maps a file extension (case-insensitive, without leading dot) to its built-in registered
/// adapter language key.
#[must_use]
pub fn language_for_extension(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "rs" => Some("rust"),
        "go" => Some("go"),
        "clj" | "cljs" | "cljc" => Some("clojure"),
        "py" => Some("python"),
        "js" | "jsx" => Some("javascript"),
        "ts" | "tsx" => Some("typescript"),
        "sh" | "bash" => Some("bash"),
        "java" => Some("java"),
        "php" => Some("php"),
        "rb" => Some("ruby"),
        _ => None,
    }
}

/// Computes a deterministic 16-char lowercase hex scope hash from `(backend_descriptor, target_dir)`.
#[must_use]
pub fn compute_scope_hash(backend_descriptor: &str, target_dir: &Path) -> String {
    let canonical = fs::canonicalize(target_dir).unwrap_or_else(|_| target_dir.to_path_buf());
    let mut bytes = Vec::with_capacity(backend_descriptor.len() + 64);
    bytes.extend_from_slice(backend_descriptor.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(canonical.to_string_lossy().as_bytes());
    format!("{:016x}", fnv1a_64(&bytes))
}

/// Returns `<project_root>/.lena/state/index-state-<scope_hash>.json`.
#[must_use]
pub fn state_file_path(
    project_root: &Path,
    backend_descriptor: &str,
    target_dir: &Path,
) -> PathBuf {
    let scope = compute_scope_hash(backend_descriptor, target_dir);
    project_root
        .join(".lena")
        .join("state")
        .join(format!("index-state-{scope}.json"))
}

/// Returns `<project_root>/.lena/tmp/manifest-<run_id>-<adapter>.json`.
#[must_use]
pub fn manifest_file_path(project_root: &Path, run_id: &str, adapter: &str) -> PathBuf {
    let safe_adapter: String = adapter
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    project_root
        .join(".lena")
        .join("tmp")
        .join(format!("manifest-{run_id}-{safe_adapter}.json"))
}

/// Best-effort cleanup of ephemeral per-run manifests matching `manifest-<run_id>-*` inside
/// `<project_root>/.lena/tmp/`.
pub fn cleanup_run_manifests(project_root: &Path, run_id: &str) {
    let tmp_dir = project_root.join(".lena").join("tmp");
    let prefix = format!("manifest-{run_id}-");
    let Ok(entries) = fs::read_dir(&tmp_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str()
            && name.starts_with(&prefix)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Per-adapter work plan produced by [`plan_workspace_scan`].
#[derive(Debug, Clone, Default)]
pub struct AdapterScanPlan {
    pub adapter: String,
    pub discovered_files: usize,
    pub discovered_bytes: u64,
    pub queued_files: Vec<ManifestFile>,
    pub queued_bytes: u64,
    pub skipped_unchanged_files: usize,
}

impl AdapterScanPlan {
    /// Materializes an [`AdapterManifest`] ready for [`AdapterManifest::write_atomic`].
    #[must_use]
    pub fn build_manifest(
        &self,
        target_dir: &Path,
        seeded_symbols: Vec<SeededSymbol>,
    ) -> AdapterManifest {
        AdapterManifest {
            version: MANIFEST_VERSION,
            adapter: self.adapter.clone(),
            target_dir: target_dir.to_string_lossy().to_string(),
            files: self.queued_files.clone(),
            total_bytes: self.queued_bytes,
            total_discovered_files: self.discovered_files,
            skipped_unchanged_files: self.skipped_unchanged_files,
            seeded_symbols,
        }
    }
}

/// A modified, retried, forced, or deleted file whose prior `MesoDB` entities require cleanup
/// before re-ingesting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupFileTarget {
    pub rel_path: String,
    pub disk_path: String,
    pub is_deleted: bool,
}

/// Complete workspace pre-processing plan across all active built-in adapters.
#[derive(Debug, Clone)]
pub struct WorkspaceScanPlan {
    pub mode: IndexMode,
    pub target_dir: PathBuf,
    pub total_discovered_files: usize,
    pub total_discovered_bytes: u64,
    pub total_queued_files: usize,
    pub total_queued_bytes: u64,
    pub total_skipped_unchanged: usize,
    pub adapters: HashMap<String, AdapterScanPlan>,
    pub files_requiring_db_cleanup: Vec<CleanupFileTarget>,
    pub deleted_rel_paths: Vec<String>,
    pub next_state: IndexCheckpointState,
}

struct RawDiscoveredFile {
    disk_path: PathBuf,
    rel_path: String,
    adapter: String,
    bytes: u64,
    mtime_unix_nanos: Option<u128>,
}

fn file_mtime_nanos(metadata: &fs::Metadata) -> Option<u128> {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
}

fn walk_workspace_dir(
    root_for_rel: &Path,
    current: &Path,
    active_builtin_langs: &HashSet<String>,
    out: &mut Vec<RawDiscoveredFile>,
) -> io::Result<()> {
    if current.is_file() {
        if let Some(ext) = current.extension().and_then(OsStr::to_str)
            && let Some(lang) = language_for_extension(ext)
            && active_builtin_langs.contains(lang)
        {
            let meta = fs::metadata(current)?;
            out.push(RawDiscoveredFile {
                disk_path: current.to_path_buf(),
                rel_path: normalize_rel_path(root_for_rel, current),
                adapter: lang.to_string(),
                bytes: meta.len(),
                mtime_unix_nanos: file_mtime_nanos(&meta),
            });
        }
        return Ok(());
    }

    if !current.is_dir() {
        return Ok(());
    }

    let mut entries: Vec<PathBuf> = fs::read_dir(current)?
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .collect();
    entries.sort();

    for path in entries {
        if path.is_dir() {
            let dir_name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
            if IGNORED_WORKSPACE_DIRS.contains(&dir_name) {
                continue;
            }
            walk_workspace_dir(root_for_rel, &path, active_builtin_langs, out)?;
        } else if path.is_file()
            && let Some(ext) = path.extension().and_then(OsStr::to_str)
            && let Some(lang) = language_for_extension(ext)
            && active_builtin_langs.contains(lang)
            && let Ok(meta) = fs::metadata(&path)
        {
            out.push(RawDiscoveredFile {
                rel_path: normalize_rel_path(root_for_rel, &path),
                disk_path: path,
                adapter: lang.to_string(),
                bytes: meta.len(),
                mtime_unix_nanos: file_mtime_nanos(&meta),
            });
        }
    }

    Ok(())
}

fn can_reuse_cached_hash(
    raw: &RawDiscoveredFile,
    prev_entry: &TrackedFileState,
    checkpoint_written_at_nanos: u128,
) -> bool {
    if prev_entry.content_hash.is_empty() || prev_entry.bytes != raw.bytes {
        return false;
    }
    let (Some(file_mtime), Some(prev_mtime)) = (raw.mtime_unix_nanos, prev_entry.mtime_unix_nanos)
    else {
        return false;
    };
    checkpoint_written_at_nanos > 0
        && file_mtime == prev_mtime
        && file_mtime.saturating_add(RACY_MTIME_GUARD_NANOS) < checkpoint_written_at_nanos
}

/// Pre-scans `target_dir`, computes racy-`mtime`-safe 128-bit FNV-1a file fingerprints in parallel,
/// and builds the per-adapter execution plan and next checkpoint state (`Pending` / `PendingDelete`).
///
/// # Errors
/// Returns an I/O error if reading the target directory fails.
pub fn plan_workspace_scan(
    target_dir: &Path,
    active_builtin_langs: &HashSet<String>,
    mode: IndexMode,
    prev_state: Option<&IndexCheckpointState>,
    backend_descriptor: &str,
    thread_budget: usize,
    on_scan_progress: Option<&(dyn Fn(usize, u64) + Sync)>,
) -> io::Result<WorkspaceScanPlan> {
    let root_for_rel = if target_dir.is_file() {
        target_dir.parent().unwrap_or_else(|| Path::new("."))
    } else {
        target_dir
    };

    let mut discovered = Vec::new();
    if !active_builtin_langs.is_empty() && target_dir.exists() {
        walk_workspace_dir(
            root_for_rel,
            target_dir,
            active_builtin_langs,
            &mut discovered,
        )?;
    }

    let checkpoint_written_at = prev_state.map_or(0, |s| s.written_at_unix_nanos);

    // Parallel content fingerprinting using std::thread::scope (zero external crate deps in lena-core)
    let total_items = discovered.len();
    let mut computed_hashes: Vec<io::Result<String>> =
        (0..total_items).map(|_| Ok(String::new())).collect();

    if total_items > 0 {
        let worker_count = thread_budget.max(1).min(total_items);
        let next_idx = AtomicUsize::new(0);
        let completed_count = AtomicUsize::new(0);
        let completed_bytes = std::sync::atomic::AtomicU64::new(0);
        let slots: Vec<Mutex<Option<io::Result<String>>>> =
            (0..total_items).map(|_| Mutex::new(None)).collect();

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    loop {
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= total_items {
                            break;
                        }
                        let item = &discovered[idx];
                        let prev_entry = prev_state.and_then(|s| s.files.get(&item.rel_path));

                        let hash_res = if let Some(prev) = prev_entry
                            && can_reuse_cached_hash(item, prev, checkpoint_written_at)
                        {
                            Ok(prev.content_hash.clone())
                        } else {
                            File::open(&item.disk_path).and_then(|mut f| hash_reader_128(&mut f))
                        };

                        *slots[idx].lock().unwrap_or_else(PoisonError::into_inner) = Some(hash_res);

                        let done = completed_count.fetch_add(1, Ordering::Relaxed) + 1;
                        let bytes =
                            completed_bytes.fetch_add(item.bytes, Ordering::Relaxed) + item.bytes;
                        if let Some(cb) = on_scan_progress {
                            cb(done, bytes);
                        }
                    }
                });
            }
        });

        for (idx, slot) in slots.into_iter().enumerate() {
            if let Some(res) = slot.into_inner().unwrap_or_else(PoisonError::into_inner) {
                computed_hashes[idx] = res;
            }
        }
    }

    let canonical_target = fs::canonicalize(target_dir)
        .unwrap_or_else(|_| target_dir.to_path_buf())
        .to_string_lossy()
        .to_string();

    let mut next_state = IndexCheckpointState::new(backend_descriptor, canonical_target);

    // Preserve checkpoint entries belonging to non-active adapters so `lena index -a rust`
    // never treats Python/Go/Clojure files as deleted.
    if let Some(prev) = prev_state {
        for (rel, entry) in &prev.files {
            if !active_builtin_langs.contains(&entry.adapter) {
                next_state.files.insert(rel.clone(), entry.clone());
            }
        }
    }

    let mut adapters: HashMap<String, AdapterScanPlan> = active_builtin_langs
        .iter()
        .map(|lang| {
            (
                lang.clone(),
                AdapterScanPlan {
                    adapter: lang.clone(),
                    ..Default::default()
                },
            )
        })
        .collect();

    let mut seen_active_rel_paths: HashSet<String> = HashSet::with_capacity(total_items);
    let mut files_requiring_db_cleanup = Vec::new();
    let mut total_discovered_files = 0usize;
    let mut total_discovered_bytes = 0u64;
    let mut total_queued_files = 0usize;
    let mut total_queued_bytes = 0u64;
    let mut total_skipped_unchanged = 0usize;

    for (raw, hash_res) in discovered.into_iter().zip(computed_hashes) {
        // If file vanished or became unreadable mid-scan, still queue it so the adapter
        // emits a structured @DIAG: IoError and records failure cleanly.
        let content_hash: String = hash_res.unwrap_or_default();

        seen_active_rel_paths.insert(raw.rel_path.clone());
        total_discovered_files += 1;
        total_discovered_bytes += raw.bytes;

        let plan = adapters
            .entry(raw.adapter.clone())
            .or_insert_with(|| AdapterScanPlan {
                adapter: raw.adapter.clone(),
                ..Default::default()
            });
        plan.discovered_files += 1;
        plan.discovered_bytes += raw.bytes;

        let prev_entry = prev_state.and_then(|s| s.files.get(&raw.rel_path));
        let unchanged_ingested = !content_hash.is_empty()
            && prev_entry.is_some_and(|e| {
                e.status == FileIndexStatus::Ingested && e.content_hash == content_hash
            });

        let should_skip = match mode {
            IndexMode::Incremental | IndexMode::Resume => unchanged_ingested,
            IndexMode::Force => false,
        };

        let disk_path_str = raw.disk_path.to_string_lossy().to_string();

        if should_skip {
            plan.skipped_unchanged_files += 1;
            total_skipped_unchanged += 1;
            let last_facts = prev_entry.map_or(0, |e| e.last_facts);
            next_state.files.insert(
                raw.rel_path.clone(),
                TrackedFileState {
                    rel_path: raw.rel_path,
                    disk_path: disk_path_str,
                    adapter: raw.adapter,
                    bytes: raw.bytes,
                    mtime_unix_nanos: raw.mtime_unix_nanos,
                    content_hash,
                    status: FileIndexStatus::Ingested,
                    last_facts,
                },
            );
        } else {
            // Queue for adapter processing and mark Pending in checkpoint before DB retraction
            if prev_entry.is_some() || mode == IndexMode::Force {
                files_requiring_db_cleanup.push(CleanupFileTarget {
                    rel_path: raw.rel_path.clone(),
                    disk_path: disk_path_str.clone(),
                    is_deleted: false,
                });
            }

            plan.queued_bytes += raw.bytes;
            total_queued_files += 1;
            total_queued_bytes += raw.bytes;

            plan.queued_files.push(ManifestFile {
                path: disk_path_str.clone(),
                rel_path: raw.rel_path.clone(),
                bytes: raw.bytes,
                content_hash: content_hash.clone(),
            });

            next_state.files.insert(
                raw.rel_path.clone(),
                TrackedFileState {
                    rel_path: raw.rel_path,
                    disk_path: disk_path_str,
                    adapter: raw.adapter,
                    bytes: raw.bytes,
                    mtime_unix_nanos: raw.mtime_unix_nanos,
                    content_hash,
                    status: FileIndexStatus::Pending,
                    last_facts: 0,
                },
            );
        }
    }

    // Detect deleted files (or leftover PendingDelete entries from an interrupted cleanup)
    let mut deleted_rel_paths = Vec::new();
    if let Some(prev) = prev_state {
        for (rel_path, prev_entry) in &prev.files {
            if !active_builtin_langs.contains(&prev_entry.adapter) {
                continue;
            }
            if !seen_active_rel_paths.contains(rel_path) {
                deleted_rel_paths.push(rel_path.clone());
                files_requiring_db_cleanup.push(CleanupFileTarget {
                    rel_path: prev_entry.rel_path.clone(),
                    disk_path: prev_entry.disk_path.clone(),
                    is_deleted: true,
                });
                let mut pending_del = prev_entry.clone();
                pending_del.status = FileIndexStatus::PendingDelete;
                next_state.files.insert(rel_path.clone(), pending_del);
            }
        }
    }

    Ok(WorkspaceScanPlan {
        mode,
        target_dir: target_dir.to_path_buf(),
        total_discovered_files,
        total_discovered_bytes,
        total_queued_files,
        total_queued_bytes,
        total_skipped_unchanged,
        adapters,
        files_requiring_db_cleanup,
        deleted_rel_paths,
        next_state,
    })
}

/// Telemetry returned by [`retract_stale_entities`].
#[derive(Debug, Clone, Default)]
pub struct RetractionSummary {
    pub retracted_entities: usize,
    pub retracted_modules: usize,
    pub preserved_shared_modules: usize,
    pub deleted_files_cleaned: usize,
    pub retracted_entity_ids: HashSet<u64>,
}

/// Retracts stale call-sites and symbol entities belonging to modified or deleted files in
/// `MesoDB`, while preserving shared `:type/module` entities (such as Go packages) that still
/// have surviving child entities in unchanged files.
///
/// Always persist `next_state` (`Pending` / `PendingDelete`) to disk **before** calling this
/// function so mid-retraction crashes remain recoverable.
///
/// # Errors
/// Returns [`DbError`] if querying or transacting retraction operations fails.
pub async fn retract_stale_entities(
    db: &LenaDb,
    targets: &[CleanupFileTarget],
) -> Result<RetractionSummary, DbError> {
    if targets.is_empty() {
        return Ok(RetractionSummary::default());
    }

    let mut path_set: HashSet<String> = HashSet::with_capacity(targets.len() * 2);
    let mut deleted_path_set: HashSet<String> = HashSet::new();
    let mut deleted_files_cleaned = 0usize;

    for target in targets {
        if !target.rel_path.is_empty() {
            path_set.insert(target.rel_path.clone());
            if target.is_deleted {
                deleted_path_set.insert(target.rel_path.clone());
            }
        }
        if !target.disk_path.is_empty() {
            path_set.insert(target.disk_path.clone());
            if target.is_deleted {
                deleted_path_set.insert(target.disk_path.clone());
            }
        }
        if target.is_deleted {
            deleted_files_cleaned += 1;
        }
    }

    let all_paths: Vec<String> = path_set.into_iter().collect();
    let find_query = "[:find ?e ?type ?file
                       :in $ [?file ...]
                       :where
                       [?e :location/file ?file]
                       [(get-else $ ?e :entity/type :type/unknown) ?type]]";

    let mut non_module_eids: HashSet<u64> = HashSet::new();
    let mut candidate_modules: HashMap<u64, String> = HashMap::new();

    for path_chunk in all_paths.chunks(QUERY_FILE_BATCH_SIZE) {
        let inputs = vec![QueryInput::Collection(
            path_chunk.iter().cloned().map(Value::String).collect(),
        )];
        let opts = QueryOptions {
            inputs,
            ..Default::default()
        };
        let batches = db.query_batches(find_query, opts).await?;
        for batch in &batches {
            for row in 0..batch.num_rows() {
                let Some(eid) = col_u64(batch, 0, row) else {
                    continue;
                };
                let raw_type = col_string_or_empty(batch, 1, row);
                let loc_file = col_string_or_empty(batch, 2, row);
                let clean_type = raw_type.trim_start_matches(':');
                if clean_type == TYPE_MODULE.trim_start_matches(':') {
                    candidate_modules.insert(eid, loc_file);
                } else {
                    non_module_eids.insert(eid);
                }
            }
        }
    }

    let mut summary = RetractionSummary {
        deleted_files_cleaned,
        ..Default::default()
    };

    // 1. Retract all non-module entities (call-sites, functions, structs, etc.) first
    let non_mod_vec: Vec<u64> = non_module_eids.into_iter().collect();
    for eid_chunk in non_mod_vec.chunks(RETRACT_TX_BATCH_SIZE) {
        let ops: Vec<TxOp> = eid_chunk
            .iter()
            .map(|&eid| TxOp::RetractEntity {
                e: EntityRef::Id(eid),
                valid_time: None,
            })
            .collect();
        db.transact_ops(ops).await?;
    }
    summary.retracted_entities += non_mod_vec.len();
    summary.retracted_entity_ids.extend(non_mod_vec);

    // 2. Check candidate `:type/module` entities for surviving children in unchanged files
    if !candidate_modules.is_empty() {
        let mod_eids: Vec<u64> = candidate_modules.keys().copied().collect();
        let child_query = "[:find ?mod_e ?child_file
                            :in $ [?mod_e ...]
                            :where
                            [?child :parent/entity ?mod_e]
                            [(get-else $ ?child :location/file \"\") ?child_file]]";

        let mut surviving_child_file: HashMap<u64, String> = HashMap::new();
        let mut modules_with_children: HashSet<u64> = HashSet::new();

        for mod_chunk in mod_eids.chunks(QUERY_FILE_BATCH_SIZE) {
            let inputs = vec![QueryInput::Collection(
                mod_chunk.iter().copied().map(Value::Ref).collect(),
            )];
            let opts = QueryOptions {
                inputs,
                ..Default::default()
            };
            let batches = db.query_batches(child_query, opts).await?;
            for batch in &batches {
                for row in 0..batch.num_rows() {
                    let Some(mod_e) = col_u64(batch, 0, row) else {
                        continue;
                    };
                    modules_with_children.insert(mod_e);
                    let child_file = col_string_or_empty(batch, 1, row);
                    if !child_file.is_empty() && !deleted_path_set.contains(&child_file) {
                        surviving_child_file.entry(mod_e).or_insert(child_file);
                    }
                }
            }
        }

        let mut mod_ops = Vec::new();
        for (mod_e, old_mod_file) in candidate_modules {
            if modules_with_children.contains(&mod_e) {
                summary.preserved_shared_modules += 1;
                // If the module's `:location/file` pointed to a deleted file, re-point it to a
                // surviving sibling file in the same package/module.
                if deleted_path_set.contains(&old_mod_file)
                    && let Some(new_file) = surviving_child_file.get(&mod_e)
                {
                    mod_ops.push(TxOp::Add {
                        e: EntityRef::Id(mod_e),
                        ident: ATTR_LOC_FILE.to_string(),
                        v: TxValue::Literal(Value::String(new_file.clone())),
                        valid_time: None,
                    });
                }
            } else {
                summary.retracted_modules += 1;
                summary.retracted_entities += 1;
                summary.retracted_entity_ids.insert(mod_e);
                mod_ops.push(TxOp::RetractEntity {
                    e: EntityRef::Id(mod_e),
                    valid_time: None,
                });
            }
        }

        for op_chunk in mod_ops.chunks(RETRACT_TX_BATCH_SIZE) {
            db.transact_ops(op_chunk.to_vec()).await?;
        }
    }

    Ok(summary)
}

/// Thread-safe coordinator persisting causal `;@FILE_DONE:` checkpoint commits across concurrent
/// adapter ingestion tasks.
pub struct CheckpointCoordinator {
    state: Mutex<IndexCheckpointState>,
    disk_to_rel: HashMap<String, String>,
    state_path: PathBuf,
    dry_run: bool,
}

impl CheckpointCoordinator {
    /// Creates a new coordinator for `state` backed by `state_path`.
    #[must_use]
    pub fn new(state: IndexCheckpointState, state_path: PathBuf, dry_run: bool) -> Self {
        let mut disk_to_rel = HashMap::with_capacity(state.files.len());
        for (rel, entry) in &state.files {
            disk_to_rel.insert(entry.disk_path.clone(), rel.clone());
        }
        Self {
            state: Mutex::new(state),
            disk_to_rel,
            state_path,
            dry_run,
        }
    }

    /// Atomically flushes the current in-memory checkpoint state to disk (no-op when `dry_run`).
    ///
    /// # Errors
    /// Returns an I/O error if atomic persistence fails.
    pub fn persist(&self) -> io::Result<()> {
        if self.dry_run {
            return Ok(());
        }
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.write_atomic(&self.state_path)
    }

    /// Removes `PendingDelete` entries once [`retract_stale_entities`] has committed and
    /// persists the updated checkpoint state.
    ///
    /// # Errors
    /// Returns an I/O error if atomic persistence fails.
    pub fn complete_deleted_cleanup(&self, deleted_rel_paths: &[String]) -> io::Result<()> {
        if deleted_rel_paths.is_empty() {
            return Ok(());
        }
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        for rel in deleted_rel_paths {
            guard.files.remove(rel);
        }
        if self.dry_run {
            Ok(())
        } else {
            guard.write_atomic(&self.state_path)
        }
    }

    fn resolve_key(
        &self,
        files: &BTreeMap<String, TrackedFileState>,
        candidate_rel: &str,
        candidate_file: &str,
    ) -> Option<String> {
        if !candidate_rel.is_empty() && files.contains_key(candidate_rel) {
            return Some(candidate_rel.to_string());
        }
        if let Some(mapped) = self.disk_to_rel.get(candidate_file)
            && files.contains_key(mapped)
        {
            return Some(mapped.clone());
        }
        let clean = candidate_file.replace('\\', "/");
        let stripped = clean.trim_start_matches("./");
        if files.contains_key(stripped) {
            return Some(stripped.to_string());
        }
        None
    }

    /// Marks the given [`FileDoneMarker`] files as [`FileIndexStatus::Ingested`] and atomically
    /// persists the checkpoint state. Must only be invoked **after** `MesoDB` commits the chunk.
    ///
    /// # Errors
    /// Returns an I/O error if writing the checkpoint file fails.
    pub fn mark_files_committed(
        &self,
        adapter: &str,
        markers: &[FileDoneMarker],
    ) -> io::Result<usize> {
        if markers.is_empty() {
            return Ok(0);
        }
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut updated = 0usize;

        for marker in markers {
            if let Some(key) = self.resolve_key(&guard.files, &marker.rel_path, &marker.file)
                && let Some(entry) = guard.files.get_mut(&key)
                && entry.adapter == adapter
            {
                entry.status = FileIndexStatus::Ingested;
                entry.last_facts = marker.facts;
                updated += 1;
            }
        }

        if updated > 0 && !self.dry_run {
            guard.write_atomic(&self.state_path)?;
        }
        Ok(updated)
    }

    /// Marks a specific file as [`FileIndexStatus::Failed`] in memory if it is still `Pending`
    /// when an error-level `@DIAG:` event is observed.
    pub fn record_file_diagnostic_error(&self, adapter: &str, file_or_rel_path: &str) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(key) = self.resolve_key(&guard.files, file_or_rel_path, file_or_rel_path)
            && let Some(entry) = guard.files.get_mut(&key)
            && entry.adapter == adapter
            && entry.status == FileIndexStatus::Pending
        {
            entry.status = FileIndexStatus::Failed;
        }
    }

    /// Finalizes `adapter` at subprocess exit: transitions any remaining uncommitted `Pending`
    /// files for `adapter` to `Failed` when `!adapter_succeeded` (or when left uncommitted) and
    /// atomically persists the checkpoint.
    ///
    /// Returns the number of files transitioned from `Pending` to `Failed`.
    ///
    /// # Errors
    /// Returns an I/O error if writing the checkpoint file fails.
    pub fn finalize_adapter(&self, adapter: &str, _adapter_succeeded: bool) -> io::Result<usize> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut newly_failed = 0usize;

        for entry in guard.files.values_mut() {
            if entry.adapter == adapter && entry.status == FileIndexStatus::Pending {
                entry.status = FileIndexStatus::Failed;
                newly_failed += 1;
            }
        }

        if !self.dry_run {
            guard.write_atomic(&self.state_path)?;
        }
        Ok(newly_failed)
    }

    /// Returns a cloned snapshot of the current checkpoint state.
    #[must_use]
    pub fn snapshot(&self) -> IndexCheckpointState {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::GraphSymbolRegistry;
    use mesodb_core::transactor::Fact;
    use tempfile::tempdir;

    #[test]
    fn test_incremental_skip_resume_force_and_polyglot_isolation() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.rs"), "pub fn a() {}\n").unwrap();
        fs::write(root.join("src/b.rs"), "pub fn b() {}\n").unwrap();
        fs::write(root.join("src/script.py"), "def run(): pass\n").unwrap();

        let state_path = state_file_path(root, "embedded:.lena/db", root);
        let all_langs: HashSet<String> = ["rust".to_string(), "python".to_string()]
            .into_iter()
            .collect();

        // Run 1: Initial scan queues all 3 files
        let plan1 = plan_workspace_scan(
            root,
            &all_langs,
            IndexMode::Incremental,
            None,
            "embedded:.lena/db",
            2,
            None,
        )
        .unwrap();
        assert_eq!(plan1.total_discovered_files, 3);
        assert_eq!(plan1.total_queued_files, 3);
        assert_eq!(plan1.total_skipped_unchanged, 0);
        assert!(plan1.files_requiring_db_cleanup.is_empty());

        // Simulate `a.rs` and `script.py` committing, while `b.rs` crashed/failed
        let coord = CheckpointCoordinator::new(plan1.next_state, state_path.clone(), false);
        coord.persist().unwrap();
        coord
            .mark_files_committed(
                "rust",
                &[FileDoneMarker {
                    file: root.join("src/a.rs").to_string_lossy().to_string(),
                    rel_path: "src/a.rs".to_string(),
                    bytes: 14,
                    facts: 10,
                }],
            )
            .unwrap();
        coord
            .mark_files_committed(
                "python",
                &[FileDoneMarker {
                    file: root.join("src/script.py").to_string_lossy().to_string(),
                    rel_path: "src/script.py".to_string(),
                    bytes: 16,
                    facts: 8,
                }],
            )
            .unwrap();
        let failed_count = coord.finalize_adapter("rust", false).unwrap();
        assert_eq!(failed_count, 1);

        // Run 2 (`--resume`, `-a rust` only): skips `a.rs`, queues `b.rs`, preserves `script.py`
        let saved = IndexCheckpointState::load_if_exists(&state_path)
            .unwrap()
            .unwrap();
        assert_eq!(saved.files["src/b.rs"].status, FileIndexStatus::Failed);

        let rust_only: HashSet<String> = ["rust".to_string()].into_iter().collect();
        let plan_resume = plan_workspace_scan(
            root,
            &rust_only,
            IndexMode::Resume,
            Some(&saved),
            "embedded:.lena/db",
            2,
            None,
        )
        .unwrap();
        assert_eq!(plan_resume.total_queued_files, 1);
        assert_eq!(plan_resume.total_skipped_unchanged, 1);
        assert_eq!(
            plan_resume.adapters["rust"].queued_files[0].rel_path,
            "src/b.rs"
        );
        // Python entry preserved untouched!
        assert_eq!(
            plan_resume.next_state.files["src/script.py"].status,
            FileIndexStatus::Ingested
        );

        // Commit `b.rs` now
        let coord2 = CheckpointCoordinator::new(plan_resume.next_state, state_path.clone(), false);
        coord2
            .mark_files_committed(
                "rust",
                &[FileDoneMarker {
                    file: root.join("src/b.rs").to_string_lossy().to_string(),
                    rel_path: "src/b.rs".to_string(),
                    bytes: 14,
                    facts: 10,
                }],
            )
            .unwrap();

        // Run 3 (Incremental, all unchanged): 0 queued, 3 skipped
        let saved2 = IndexCheckpointState::load_if_exists(&state_path)
            .unwrap()
            .unwrap();
        let plan_inc = plan_workspace_scan(
            root,
            &all_langs,
            IndexMode::Incremental,
            Some(&saved2),
            "embedded:.lena/db",
            2,
            None,
        )
        .unwrap();
        assert_eq!(plan_inc.total_queued_files, 0);
        assert_eq!(plan_inc.total_skipped_unchanged, 3);

        // Run 4 (`--force`): queues all 3 despite Ingested status
        let plan_force = plan_workspace_scan(
            root,
            &all_langs,
            IndexMode::Force,
            Some(&saved2),
            "embedded:.lena/db",
            2,
            None,
        )
        .unwrap();
        assert_eq!(plan_force.total_queued_files, 3);
        assert_eq!(plan_force.total_skipped_unchanged, 0);
    }

    #[test]
    fn test_racy_mtime_two_second_guard_forces_content_rehash() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let file_path = root.join("racy.rs");
        fs::write(&file_path, "fn v1() -> i32 { 100 }\n").unwrap();

        let langs: HashSet<String> = ["rust".to_string()].into_iter().collect();
        let mut plan1 = plan_workspace_scan(
            root,
            &langs,
            IndexMode::Incremental,
            None,
            "embedded",
            1,
            None,
        )
        .unwrap();
        let v1_hash = plan1.next_state.files["racy.rs"].content_hash.clone();
        let v1_mtime = plan1.next_state.files["racy.rs"].mtime_unix_nanos.unwrap();
        plan1.next_state.files.get_mut("racy.rs").unwrap().status = FileIndexStatus::Ingested;

        // Stamp checkpoint within the 2-second racy window of v1_mtime (e.g. +500ms)
        let state_path = state_file_path(root, "embedded", root);
        plan1
            .next_state
            .write_atomic_at(&state_path, v1_mtime + 500_000_000)
            .unwrap();

        // Overwrite file with identical byte length (23 bytes) immediately (same or near mtime)
        fs::write(&file_path, "fn v2() -> i32 { 999 }\n").unwrap();

        let loaded = IndexCheckpointState::load_if_exists(&state_path)
            .unwrap()
            .unwrap();
        let plan2 = plan_workspace_scan(
            root,
            &langs,
            IndexMode::Incremental,
            Some(&loaded),
            "embedded",
            1,
            None,
        )
        .unwrap();

        // Racy-mtime guard MUST re-hash bytes and detect the same-size edit!
        assert_eq!(plan2.total_queued_files, 1);
        assert_ne!(
            plan2.next_state.files["racy.rs"].content_hash, v1_hash,
            "Same-size edit inside 2s racy-mtime window must be detected via byte hashing"
        );
    }

    #[tokio::test]
    async fn test_retract_stale_entities_preserves_shared_go_module_and_surviving_symbol_ids() {
        let dir = tempdir().unwrap();
        let db = LenaDb::open(dir.path().join("retract.db")).unwrap();

        let f = |e, ident: &str, v| Fact {
            e,
            ident: ident.into(),
            v,
            op: true,
            cas_old_v: None,
            valid_time: None,
        };

        // Shared Go package module `go:svc` (e=10) shared by `a.go` (deleted) and `b.go` (unchanged),
        // plus an isolated Rust module `rust:old_mod` (e=50) in `old.rs` (deleted).
        db.transact_facts(vec![
            f(10, ":entity/type", Value::Keyword(":type/module".into())),
            f(10, ":symbol/fqsn", Value::String("go:svc".into())),
            f(10, ":symbol/name", Value::String("svc".into())),
            f(10, ":location/file", Value::String("pkg/a.go".into())),
            // Function in pkg/a.go (deleted/modified)
            f(11, ":entity/type", Value::Keyword(":type/function".into())),
            f(11, ":symbol/fqsn", Value::String("go:svc/FromA".into())),
            f(11, ":symbol/name", Value::String("FromA".into())),
            f(11, ":parent/entity", Value::Ref(10)),
            f(11, ":location/file", Value::String("pkg/a.go".into())),
            // Call-site in pkg/a.go
            f(12, ":entity/type", Value::Keyword(":type/call-site".into())),
            f(12, ":call/caller", Value::Ref(11)),
            f(12, ":call/callee", Value::Ref(13)),
            f(12, ":location/file", Value::String("pkg/a.go".into())),
            // Surviving function in pkg/b.go (unchanged) referencing shared module 10
            f(13, ":entity/type", Value::Keyword(":type/function".into())),
            f(13, ":symbol/fqsn", Value::String("go:svc/FromB".into())),
            f(13, ":symbol/name", Value::String("FromB".into())),
            f(13, ":parent/entity", Value::Ref(10)),
            f(13, ":location/file", Value::String("pkg/b.go".into())),
            // Isolated module in src/old.rs (no surviving children once 51 is retracted)
            f(50, ":entity/type", Value::Keyword(":type/module".into())),
            f(50, ":symbol/fqsn", Value::String("rust:old_mod".into())),
            f(50, ":symbol/name", Value::String("old_mod".into())),
            f(50, ":location/file", Value::String("src/old.rs".into())),
            f(51, ":entity/type", Value::Keyword(":type/function".into())),
            f(
                51,
                ":symbol/fqsn",
                Value::String("rust:old_mod::fn1".into()),
            ),
            f(51, ":symbol/name", Value::String("fn1".into())),
            f(51, ":parent/entity", Value::Ref(50)),
            f(51, ":location/file", Value::String("src/old.rs".into())),
        ])
        .await
        .unwrap();

        let registry = GraphSymbolRegistry::hydrate(&db).await.unwrap();

        let targets = vec![
            CleanupFileTarget {
                rel_path: "pkg/a.go".to_string(),
                disk_path: "pkg/a.go".to_string(),
                is_deleted: true,
            },
            CleanupFileTarget {
                rel_path: "src/old.rs".to_string(),
                disk_path: "src/old.rs".to_string(),
                is_deleted: false,
            },
        ];

        let summary = retract_stale_entities(&db, &targets).await.unwrap();
        registry.prepare_for_retracted_entities(&summary.retracted_entity_ids);

        assert_eq!(summary.preserved_shared_modules, 1);
        assert_eq!(summary.retracted_modules, 1);
        assert!(summary.retracted_entity_ids.contains(&11));
        assert!(summary.retracted_entity_ids.contains(&12));
        assert!(summary.retracted_entity_ids.contains(&50));
        assert!(summary.retracted_entity_ids.contains(&51));
        assert!(!summary.retracted_entity_ids.contains(&10));
        assert!(!summary.retracted_entity_ids.contains(&13));

        // Shared Go module 10 survived AND re-pointed `:location/file` to surviving `pkg/b.go`
        let mod_batches = db
            .query_batches(
                "[:find ?file :where [10 :location/file ?file]]",
                QueryOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            crate::arrow_decode::collect_single_string_col(&mod_batches),
            vec!["pkg/b.go"]
        );

        // Orphaned Rust module 50 was cleanly retracted
        let old_batches = db
            .query_batches(
                "[:find ?fqsn :where [50 :symbol/fqsn ?fqsn]]",
                QueryOptions::default(),
            )
            .await
            .unwrap();
        assert!(old_batches.is_empty());

        // Surviving function in modified `src/old.rs` reclaims its exact original EntityId (51)
        let rebound = registry.resolve_symbol("rust:old_mod::fn1", 9999, false, None, None);
        assert_eq!(rebound.canonical_e(), 51);

        db.shutdown().await.unwrap();
    }
}
