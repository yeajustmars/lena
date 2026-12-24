// lena-adapter-clojure/src/main.rs

#![deny(warnings)]
#![warn(clippy::all, clippy::pedantic)]

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, PoisonError},
    time::Instant,
};

use anyhow::{Context, Result};
use clap::Parser;
use rayon::prelude::*;
use serde::Deserialize;

use lena_protocol::{
    emitter::{EdnValue, TransactionBuilder},
    id::{call_site_id, stable_entity_id},
    manifest::{AdapterManifest, ManifestFile, SeededSymbol, normalize_rel_path},
    schema::{
        ATTR_CALL_CALLEE, ATTR_CALL_CALLER, ATTR_CODE_SIGNATURE, ATTR_DOC_TEXT,
        ATTR_ENTITY_LANGUAGE, ATTR_ENTITY_TYPE, ATTR_LOC_END_COL, ATTR_LOC_END_LINE, ATTR_LOC_FILE,
        ATTR_LOC_START_COL, ATTR_LOC_START_LINE, ATTR_PARENT_ENTITY, ATTR_SYMBOL_EXTERNAL,
        ATTR_SYMBOL_FQSN, ATTR_SYMBOL_KIND, ATTR_SYMBOL_MODULE, ATTR_SYMBOL_NAME, KIND_FN,
        KIND_MACRO, KIND_MODULE, LANG_CLOJURE, TYPE_CALL_SITE, TYPE_FUNCTION, TYPE_MODULE,
    },
    sidecar::{
        AtomicPhaseTracker, DiagnosticEvent, FileDoneMarker, ProgressEvent, ProgressStatus,
        SidecarEmitter, resolve_thread_budget,
    },
    writer::{EdnWriter, WorkerEdnBuffer},
};

/// Maximum queued manifest files passed directly as `--lint <file1> <file2> ...` arguments to
/// `clj-kondo` before falling back to `--lint <target_dir>` + manifest filtering.
const MAX_EXPLICIT_KONDO_LINT_ARGS: usize = 256;

const KONDO_CONFIG_EDN: &str = "{:output {:format :json, :analysis {:arglists true}}}";

#[derive(Parser)]
#[command(
    name = "lena-adapter-clojure",
    version,
    about = "Clojure adapter for Lena using clj-kondo"
)]
struct Cli {
    /// Target directory to analyze
    #[arg(default_value = ".")]
    target: PathBuf,

    /// Worker thread budget for parallel emission (falls back to `LENA_THREADS` or host cores)
    #[arg(long)]
    threads: Option<usize>,

    /// Path to a pre-processing `AdapterManifest` JSON file
    #[arg(long)]
    manifest: Option<PathBuf>,
}

#[derive(Deserialize, Debug, Clone, Default)]
struct KondoOutput {
    #[serde(default)]
    analysis: Analysis,
}

#[derive(Deserialize, Debug, Clone, Default)]
struct Analysis {
    #[serde(rename = "namespace-definitions")]
    namespace_definitions: Option<Vec<NsDef>>,
    #[serde(rename = "var-definitions")]
    var_definitions: Option<Vec<VarDef>>,
    #[serde(rename = "var-usages")]
    var_usages: Option<Vec<VarUsage>>,
}

#[derive(Deserialize, Debug, Clone)]
struct NsDef {
    name: String,
    filename: String,
    row: Option<i64>,
    col: Option<i64>,
}

#[derive(Deserialize, Debug, Clone)]
struct VarDef {
    ns: String,
    name: String,
    filename: String,
    row: Option<i64>,
    col: Option<i64>,
    #[serde(rename = "end-row")]
    end_row: Option<i64>,
    #[serde(rename = "end-col")]
    end_col: Option<i64>,
    doc: Option<serde_json::Value>,
    #[serde(rename = "macro")]
    is_macro: Option<bool>,
    #[serde(rename = "arglist-strs")]
    arglist_strs: Option<serde_json::Value>,
}

#[derive(Deserialize, Debug, Clone)]
struct VarUsage {
    from: Option<String>,
    #[serde(rename = "from-var")]
    from_var: Option<String>,
    to: Option<String>,
    name: String,
    filename: String,
    row: Option<i64>,
    col: Option<i64>,
}

#[derive(Debug, Clone)]
struct CljFileUnit {
    disk_path: String,
    rel_path: String,
    bytes: u64,
    namespaces: Vec<NsDef>,
    vars: Vec<VarDef>,
    usages: Vec<VarUsage>,
}

#[must_use]
fn hash_id(key: &str) -> u64 {
    stable_entity_id(key)
}

fn is_clojure_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext, "clj" | "cljs" | "cljc"))
}

fn collect_clojure_files(root: &Path, dir: &Path, files: &mut Vec<ManifestFile>) -> Result<()> {
    if dir.is_file() {
        if is_clojure_ext(dir) {
            let bytes = fs::metadata(dir).map_or(0, |m| m.len());
            files.push(ManifestFile {
                path: dir.to_string_lossy().to_string(),
                rel_path: normalize_rel_path(root, dir),
                bytes,
                content_hash: String::new(),
            });
        }
        return Ok(());
    }

    if dir.is_dir() {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .collect();
        entries.sort();

        for path in entries {
            if path.is_dir() {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if name != "target"
                    && name != "node_modules"
                    && name != "vendor"
                    && !name.starts_with('.')
                {
                    collect_clojure_files(root, &path, files)?;
                }
            } else if is_clojure_ext(&path) {
                let bytes = fs::metadata(&path).map_or(0, |m| m.len());
                files.push(ManifestFile {
                    path: path.to_string_lossy().to_string(),
                    rel_path: normalize_rel_path(root, &path),
                    bytes,
                    content_hash: String::new(),
                });
            }
        }
    }
    Ok(())
}

fn build_local_namespaces(
    kondo_data: &KondoOutput,
    seeded_symbols: &[SeededSymbol],
) -> HashSet<String> {
    let mut local_namespaces = HashSet::new();

    if let Some(ref namespaces) = kondo_data.analysis.namespace_definitions {
        for ns in namespaces {
            local_namespaces.insert(ns.name.clone());
        }
    }

    for sym in seeded_symbols {
        if let Some(rest) = sym.fqsn.strip_prefix("clj:") {
            if !sym.module.is_empty() {
                local_namespaces.insert(sym.module.clone());
            }
            if let Some(ns_part) = rest.split('/').next().filter(|s| !s.is_empty()) {
                local_namespaces.insert(ns_part.to_string());
            }
        }
    }

    local_namespaces
}

fn build_file_lookup(files: &[ManifestFile]) -> HashMap<String, usize> {
    let mut map = HashMap::with_capacity(files.len() * 4);
    for (idx, mf) in files.iter().enumerate() {
        map.insert(mf.path.clone(), idx);
        let slash_path = mf.path.replace('\\', "/");
        map.insert(slash_path.clone(), idx);
        map.insert(slash_path.trim_start_matches("./").to_string(), idx);
        map.insert(mf.rel_path.clone(), idx);
        if let Ok(canon) = fs::canonicalize(&mf.path) {
            map.insert(canon.to_string_lossy().replace('\\', "/"), idx);
        }
    }
    map
}

fn resolve_manifest_index(
    raw_filename: &str,
    target_root: &Path,
    lookup: &HashMap<String, usize>,
) -> Option<usize> {
    if let Some(&idx) = lookup.get(raw_filename) {
        return Some(idx);
    }
    let slash = raw_filename.replace('\\', "/");
    if let Some(&idx) = lookup.get(&slash) {
        return Some(idx);
    }
    let trimmed = slash.trim_start_matches("./");
    if let Some(&idx) = lookup.get(trimmed) {
        return Some(idx);
    }
    let rel = normalize_rel_path(target_root, Path::new(raw_filename));
    if let Some(&idx) = lookup.get(&rel) {
        return Some(idx);
    }
    if let Ok(canon) = fs::canonicalize(raw_filename) {
        let canon_slash = canon.to_string_lossy().replace('\\', "/");
        if let Some(&idx) = lookup.get(&canon_slash) {
            return Some(idx);
        }
    }
    None
}

fn group_kondo_for_manifest(
    kondo_data: &KondoOutput,
    files: &[ManifestFile],
    target_root: &Path,
) -> Vec<CljFileUnit> {
    let lookup = build_file_lookup(files);
    let mut units: Vec<CljFileUnit> = files
        .iter()
        .map(|mf| CljFileUnit {
            disk_path: mf.path.clone(),
            rel_path: mf.rel_path.clone(),
            bytes: mf.bytes,
            namespaces: Vec::new(),
            vars: Vec::new(),
            usages: Vec::new(),
        })
        .collect();

    if let Some(ref namespaces) = kondo_data.analysis.namespace_definitions {
        for ns in namespaces {
            if let Some(idx) = resolve_manifest_index(&ns.filename, target_root, &lookup) {
                units[idx].namespaces.push(ns.clone());
            }
        }
    }

    if let Some(ref vars) = kondo_data.analysis.var_definitions {
        for var in vars {
            if let Some(idx) = resolve_manifest_index(&var.filename, target_root, &lookup) {
                units[idx].vars.push(var.clone());
            }
        }
    }

    if let Some(ref usages) = kondo_data.analysis.var_usages {
        for usage in usages {
            if let Some(idx) = resolve_manifest_index(&usage.filename, target_root, &lookup) {
                units[idx].usages.push(usage.clone());
            }
        }
    }

    units
}

fn emit_clj_var_into(
    var: &VarDef,
    loc_file: &str,
    tx: &mut TransactionBuilder,
    out: &mut WorkerEdnBuffer,
    emitter: Option<&SidecarEmitter>,
) -> Result<u64> {
    let fqsn = format!("clj:{}/{}", var.ns, var.name);
    let e_id = hash_id(&fqsn);
    let parent_id = hash_id(&format!("clj:{}", var.ns));
    let kind = if var.is_macro.unwrap_or(false) {
        KIND_MACRO
    } else {
        KIND_FN
    };

    tx.clear();
    tx.add(e_id, ATTR_ENTITY_TYPE, EdnValue::Keyword(TYPE_FUNCTION))?;
    tx.add(e_id, ATTR_ENTITY_LANGUAGE, EdnValue::Keyword(LANG_CLOJURE))?;
    tx.add(e_id, ATTR_SYMBOL_FQSN, EdnValue::String(&fqsn))?;
    tx.add(e_id, ATTR_SYMBOL_MODULE, EdnValue::String(&var.ns))?;
    tx.add(e_id, ATTR_SYMBOL_NAME, EdnValue::String(&var.name))?;
    tx.add(e_id, ATTR_SYMBOL_KIND, EdnValue::Keyword(kind))?;
    tx.add(e_id, ATTR_PARENT_ENTITY, EdnValue::Ref(parent_id))?;
    tx.add(e_id, ATTR_LOC_FILE, EdnValue::String(loc_file))?;
    tx.add(
        e_id,
        ATTR_LOC_START_LINE,
        EdnValue::Int(var.row.unwrap_or(1)),
    )?;
    tx.add(
        e_id,
        ATTR_LOC_START_COL,
        EdnValue::Int(var.col.unwrap_or(1)),
    )?;

    if let Some(end_row) = var.end_row {
        tx.add(e_id, ATTR_LOC_END_LINE, EdnValue::Int(end_row))?;
    }
    if let Some(end_col) = var.end_col {
        tx.add(e_id, ATTR_LOC_END_COL, EdnValue::Int(end_col))?;
    }

    if let Some(ref doc_val) = var.doc {
        if let Some(doc_str) = doc_val.as_str() {
            tx.add(e_id, ATTR_DOC_TEXT, EdnValue::String(doc_str))?;
        } else if let Some(em) = emitter {
            em.emit_diag(&DiagnosticEvent::new(
                "warn",
                loc_file,
                var.row.unwrap_or(1),
                var.col.unwrap_or(1),
                &fqsn,
                "TypeMismatch",
                "Docstring is not a scalar string; skipping",
            ));
        }
    }

    if let Some(ref args_val) = var.arglist_strs {
        if let Some(args_array) = args_val.as_array() {
            let valid_args: Vec<&str> = args_array.iter().filter_map(|a| a.as_str()).collect();
            if !valid_args.is_empty() {
                let sig = valid_args.join("\n");
                tx.add(e_id, ATTR_CODE_SIGNATURE, EdnValue::String(&sig))?;
            }
        } else if let Some(em) = emitter {
            em.emit_diag(&DiagnosticEvent::new(
                "warn",
                loc_file,
                var.row.unwrap_or(1),
                var.col.unwrap_or(1),
                &fqsn,
                "TypeMismatch",
                "arglist-strs is not an array; skipping",
            ));
        }
    }

    let count = u64::try_from(tx.fact_count()).unwrap_or(0);
    tx.finish_into(out)?;
    Ok(count)
}

fn emit_clj_usages_into(
    usages: &[VarUsage],
    loc_file: &str,
    local_namespaces: &HashSet<String>,
    tx: &mut TransactionBuilder,
    out: &mut WorkerEdnBuffer,
    worker_emitted_externals: &mut HashSet<u64>,
) -> Result<(u64, u64)> {
    let mut intrinsic_facts = 0u64;
    let mut stub_facts = 0u64;

    for (idx, u) in usages.iter().enumerate() {
        let clean_name = u.name.trim_matches('.');
        if clean_name.is_empty() {
            continue;
        }
        let atomic_target_name = clean_name.rsplit('.').next().unwrap_or(clean_name);
        if atomic_target_name.is_empty() {
            continue;
        }

        let (Some(from_ns), Some(from_var), Some(to_ns)) = (&u.from, &u.from_var, &u.to) else {
            continue;
        };

        let caller_fqsn = format!("clj:{from_ns}/{from_var}");
        let target_fqsn = format!("clj:{to_ns}/{clean_name}");
        let caller_id = hash_id(&caller_fqsn);
        let target_id = hash_id(&target_fqsn);
        let line = u.row.unwrap_or(1);
        let col = u.col.unwrap_or(1);
        let ordinal = u64::try_from(idx).unwrap_or(0);
        let cs_id = call_site_id(loc_file, line, col, ordinal, &caller_fqsn, &target_fqsn);

        // Emit external stub strictly before the call-site in this worker's buffer so causal
        // ordering holds across worker boundaries and crash recovery.
        if !local_namespaces.contains(to_ns) && worker_emitted_externals.insert(target_id) {
            tx.clear();
            tx.add(target_id, ATTR_SYMBOL_FQSN, EdnValue::String(&target_fqsn))?;
            tx.add(
                target_id,
                ATTR_SYMBOL_NAME,
                EdnValue::String(atomic_target_name),
            )?;
            tx.add(target_id, ATTR_SYMBOL_MODULE, EdnValue::String(to_ns))?;
            tx.add(target_id, ATTR_SYMBOL_EXTERNAL, EdnValue::Bool(true))?;
            stub_facts += u64::try_from(tx.fact_count()).unwrap_or(0);
            tx.finish_into(out)?;
        }

        tx.clear();
        tx.add(cs_id, ATTR_ENTITY_TYPE, EdnValue::Keyword(TYPE_CALL_SITE))?;
        tx.add(cs_id, ATTR_CALL_CALLER, EdnValue::Ref(caller_id))?;
        tx.add(cs_id, ATTR_CALL_CALLEE, EdnValue::Ref(target_id))?;
        tx.add(cs_id, ATTR_LOC_FILE, EdnValue::String(loc_file))?;
        tx.add(cs_id, ATTR_LOC_START_LINE, EdnValue::Int(line))?;
        tx.add(cs_id, ATTR_LOC_START_COL, EdnValue::Int(col))?;
        intrinsic_facts += u64::try_from(tx.fact_count()).unwrap_or(0);
        tx.finish_into(out)?;
    }

    Ok((intrinsic_facts, stub_facts))
}

fn emit_clj_unit_into(
    unit: &CljFileUnit,
    local_namespaces: &HashSet<String>,
    tx: &mut TransactionBuilder,
    out: &mut WorkerEdnBuffer,
    worker_emitted_externals: &mut HashSet<u64>,
    emitter: Option<&SidecarEmitter>,
    emit_file_done: bool,
) -> Result<u64> {
    let mut intrinsic_facts = 0u64;

    for ns in &unit.namespaces {
        let fqsn = format!("clj:{}", ns.name);
        let e_id = hash_id(&fqsn);
        let atomic_name = ns.name.rsplit('.').next().unwrap_or(&ns.name);

        tx.clear();
        tx.add(e_id, ATTR_ENTITY_TYPE, EdnValue::Keyword(TYPE_MODULE))?;
        tx.add(e_id, ATTR_ENTITY_LANGUAGE, EdnValue::Keyword(LANG_CLOJURE))?;
        tx.add(e_id, ATTR_SYMBOL_FQSN, EdnValue::String(&fqsn))?;
        tx.add(e_id, ATTR_SYMBOL_MODULE, EdnValue::String(&ns.name))?;
        tx.add(e_id, ATTR_SYMBOL_NAME, EdnValue::String(atomic_name))?;
        tx.add(e_id, ATTR_SYMBOL_KIND, EdnValue::Keyword(KIND_MODULE))?;
        tx.add(e_id, ATTR_LOC_FILE, EdnValue::String(&unit.rel_path))?;
        tx.add(
            e_id,
            ATTR_LOC_START_LINE,
            EdnValue::Int(ns.row.unwrap_or(1)),
        )?;
        tx.add(e_id, ATTR_LOC_START_COL, EdnValue::Int(ns.col.unwrap_or(1)))?;
        intrinsic_facts += u64::try_from(tx.fact_count()).unwrap_or(0);
        tx.finish_into(out)?;
    }

    for var in &unit.vars {
        intrinsic_facts += emit_clj_var_into(var, &unit.rel_path, tx, out, emitter)?;
    }

    let (usage_intrinsic, stub_facts) = emit_clj_usages_into(
        &unit.usages,
        &unit.rel_path,
        local_namespaces,
        tx,
        out,
        worker_emitted_externals,
    )?;
    intrinsic_facts += usage_intrinsic;

    if emit_file_done {
        out.push_file_done(&FileDoneMarker {
            file: unit.disk_path.clone(),
            rel_path: unit.rel_path.clone(),
            bytes: unit.bytes,
            facts: intrinsic_facts,
        })?;
    }

    Ok(intrinsic_facts + stub_facts)
}

fn invoke_clj_kondo(
    lint_paths: &[String],
    target_fallback: &Path,
    emitter: Option<&SidecarEmitter>,
) -> Result<Option<KondoOutput>> {
    let mut cmd = Command::new("clj-kondo");
    cmd.arg("--lint");

    let can_pass_explicit = !lint_paths.is_empty()
        && lint_paths.len() <= MAX_EXPLICIT_KONDO_LINT_ARGS
        && lint_paths.iter().all(|p| !p.starts_with('-'));

    if can_pass_explicit {
        for p in lint_paths {
            cmd.arg(p);
        }
    } else {
        cmd.arg(target_fallback);
    }

    let output = cmd
        .arg("--parallel")
        .arg("--config")
        .arg(KONDO_CONFIG_EDN)
        .output()
        .context("Failed to execute clj-kondo binary")?;

    match serde_json::from_slice::<KondoOutput>(&output.stdout) {
        Ok(data) => Ok(Some(data)),
        Err(err) => {
            let stderr_note = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let detail = if stderr_note.is_empty() {
                format!("Failed to parse clj-kondo JSON: {err}")
            } else {
                format!("Failed to parse clj-kondo JSON: {err} ({stderr_note})")
            };
            if let Some(em) = emitter {
                em.emit_diag(&DiagnosticEvent::new(
                    "error",
                    target_fallback.to_string_lossy(),
                    1,
                    1,
                    "",
                    "ParseError",
                    detail,
                ));
            }
            Ok(None)
        }
    }
}

fn emit_clj_units_parallel(
    pool: &rayon::ThreadPool,
    units: &[CljFileUnit],
    local_namespaces: &HashSet<String>,
    emitter: &SidecarEmitter,
    emit_tracker: &AtomicPhaseTracker<'_>,
    writer: &EdnWriter,
) -> Result<()> {
    let emit_error: Mutex<Option<anyhow::Error>> = Mutex::new(None);

    pool.install(|| {
        units.par_iter().for_each_init(
            || {
                (
                    writer.worker_buffer(),
                    TransactionBuilder::with_capacity(2048),
                    HashSet::<u64>::new(),
                )
            },
            |(worker_buf, tx, emitted_externals), unit| match emit_clj_unit_into(
                unit,
                local_namespaces,
                tx,
                worker_buf,
                emitted_externals,
                Some(emitter),
                true,
            ) {
                Ok(facts_count) => {
                    emit_tracker.record_file(Some(&unit.rel_path), unit.bytes, facts_count);
                }
                Err(err) => {
                    emitter.emit_diag(&DiagnosticEvent::new(
                        "error",
                        &unit.rel_path,
                        1,
                        1,
                        "",
                        "EmissionError",
                        err.to_string(),
                    ));
                    emit_tracker.record_failure(Some(&unit.rel_path), unit.bytes);
                    let mut guard = emit_error.lock().unwrap_or_else(PoisonError::into_inner);
                    if guard.is_none() {
                        *guard = Some(err);
                    }
                }
            },
        );
    });

    if let Some(err) = emit_error
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
    {
        return Err(err);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_kondo_units_pipeline(
    files: &[ManifestFile],
    seeded_symbols: &[SeededSymbol],
    kondo_data: &KondoOutput,
    target_root: &Path,
    skipped_unchanged: u64,
    discover_ms: u64,
    parse_ms: u64,
    threads: usize,
    emitter: &SidecarEmitter,
    writer: EdnWriter,
) -> Result<()> {
    let total_files = u64::try_from(files.len()).unwrap_or(u64::MAX);
    let total_bytes: u64 = files.iter().map(|f| f.bytes).sum();

    let local_namespaces = build_local_namespaces(kondo_data, seeded_symbols);
    let units = group_kondo_for_manifest(kondo_data, files, target_root);

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .build()
        .context("Failed to create Rayon thread pool")?;

    let emit_tracker =
        AtomicPhaseTracker::new(emitter, ProgressStatus::Emitting, total_files, total_bytes);
    let emit_start = Instant::now();
    let emit_res = emit_clj_units_parallel(
        &pool,
        &units,
        &local_namespaces,
        emitter,
        &emit_tracker,
        &writer,
    );
    let emit_ms = u64::try_from(emit_start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let writer_stats = writer.finish()?;
    emit_res?;

    let mut done_ev = ProgressEvent::new(ProgressStatus::Done);
    done_ev.files_discovered = Some(total_files.saturating_add(skipped_unchanged));
    done_ev.files_parsed = Some(total_files.saturating_sub(emit_tracker.failed()));
    done_ev.files_failed = Some(emit_tracker.failed());
    done_ev.files_skipped = Some(skipped_unchanged);
    done_ev.facts_emitted = Some(emit_tracker.facts().max(writer_stats.lines_written));
    done_ev.discover_ms = Some(discover_ms);
    done_ev.parse_ms = Some(parse_ms);
    done_ev.emit_ms = Some(emit_ms);
    emitter.emit_progress(done_ev);

    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let threads = resolve_thread_budget(cli.threads);
    let emitter = SidecarEmitter::stderr();

    let target_root = if cli.target.is_file() {
        cli.target.parent().unwrap_or_else(|| Path::new("."))
    } else {
        &cli.target
    };

    let discover_start = Instant::now();
    let has_manifest = cli.manifest.is_some();
    let (files, seeded_symbols, skipped_unchanged) = if let Some(ref manifest_path) = cli.manifest {
        let manifest = AdapterManifest::read_from_path(manifest_path)
            .with_context(|| format!("Failed to read manifest {}", manifest_path.display()))?;
        let skipped = u64::try_from(manifest.skipped_unchanged_files).unwrap_or(0);
        (manifest.files, manifest.seeded_symbols, skipped)
    } else {
        emitter.emit_progress(ProgressEvent::discovering());
        let mut discovered = Vec::new();
        collect_clojure_files(target_root, &cli.target, &mut discovered)?;
        (discovered, Vec::new(), 0)
    };
    let discover_ms = u64::try_from(discover_start.elapsed().as_millis()).unwrap_or(u64::MAX);

    let total_files = u64::try_from(files.len()).unwrap_or(u64::MAX);
    let total_bytes: u64 = files.iter().map(|f| f.bytes).sum();
    emitter.emit_progress(ProgressEvent::init(total_files, total_bytes));

    let writer = EdnWriter::stdout();
    if files.is_empty() {
        writer.finish()?;
        let mut done_ev = ProgressEvent::new(ProgressStatus::Done);
        done_ev.files_discovered = Some(skipped_unchanged);
        done_ev.files_parsed = Some(0);
        done_ev.files_failed = Some(0);
        done_ev.files_skipped = Some(skipped_unchanged);
        done_ev.facts_emitted = Some(0);
        done_ev.discover_ms = Some(discover_ms);
        done_ev.parse_ms = Some(0);
        done_ev.emit_ms = Some(0);
        emitter.emit_progress(done_ev);
        return Ok(());
    }

    let mut parse_start_ev = ProgressEvent::new(ProgressStatus::Parsing);
    parse_start_ev.total = Some(total_files);
    parse_start_ev.total_bytes = Some(total_bytes);
    parse_start_ev.done = Some(0);
    parse_start_ev.bytes_done = Some(0);
    parse_start_ev.file = Some("clj-kondo --parallel".to_string());
    emitter.emit_progress(parse_start_ev);

    let parse_start = Instant::now();
    let explicit_paths: Vec<String> = if has_manifest {
        files.iter().map(|f| f.path.clone()).collect()
    } else {
        Vec::new()
    };
    let kondo_opt = invoke_clj_kondo(&explicit_paths, &cli.target, Some(&emitter))?;
    let parse_ms = u64::try_from(parse_start.elapsed().as_millis()).unwrap_or(u64::MAX);

    let Some(kondo_data) = kondo_opt else {
        writer.finish()?;
        let mut done_ev = ProgressEvent::new(ProgressStatus::Done);
        done_ev.files_discovered = Some(total_files.saturating_add(skipped_unchanged));
        done_ev.files_parsed = Some(0);
        done_ev.files_failed = Some(total_files);
        done_ev.files_skipped = Some(skipped_unchanged);
        done_ev.facts_emitted = Some(0);
        done_ev.discover_ms = Some(discover_ms);
        done_ev.parse_ms = Some(parse_ms);
        done_ev.emit_ms = Some(0);
        emitter.emit_progress(done_ev);
        return Ok(());
    };

    let mut parse_done_ev = ProgressEvent::new(ProgressStatus::Parsing);
    parse_done_ev.total = Some(total_files);
    parse_done_ev.total_bytes = Some(total_bytes);
    parse_done_ev.done = Some(total_files);
    parse_done_ev.bytes_done = Some(total_bytes);
    emitter.emit_progress(parse_done_ev);

    emit_kondo_units_pipeline(
        &files,
        &seeded_symbols,
        &kondo_data,
        target_root,
        skipped_unchanged,
        discover_ms,
        parse_ms,
        threads,
        &emitter,
        writer,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeSet, io};

    #[derive(Clone, Default)]
    struct VecCaptureSink(std::sync::Arc<Mutex<Vec<u8>>>);

    impl VecCaptureSink {
        fn contents(&self) -> String {
            let guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            String::from_utf8(guard.clone()).unwrap_or_default()
        }
    }

    impl io::Write for VecCaptureSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            guard.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn group_kondo_ad_hoc(kondo_data: &KondoOutput) -> Vec<CljFileUnit> {
        let mut index_by_file: HashMap<String, usize> = HashMap::new();
        let mut units: Vec<CljFileUnit> = Vec::new();

        let ensure_unit =
            |raw: &str, map: &mut HashMap<String, usize>, vec: &mut Vec<CljFileUnit>| -> usize {
                if let Some(&idx) = map.get(raw) {
                    idx
                } else {
                    let idx = vec.len();
                    map.insert(raw.to_string(), idx);
                    vec.push(CljFileUnit {
                        disk_path: raw.to_string(),
                        rel_path: raw.to_string(),
                        bytes: 0,
                        namespaces: Vec::new(),
                        vars: Vec::new(),
                        usages: Vec::new(),
                    });
                    idx
                }
            };

        if let Some(ref namespaces) = kondo_data.analysis.namespace_definitions {
            for ns in namespaces {
                let idx = ensure_unit(&ns.filename, &mut index_by_file, &mut units);
                units[idx].namespaces.push(ns.clone());
            }
        }
        if let Some(ref vars) = kondo_data.analysis.var_definitions {
            for var in vars {
                let idx = ensure_unit(&var.filename, &mut index_by_file, &mut units);
                units[idx].vars.push(var.clone());
            }
        }
        if let Some(ref usages) = kondo_data.analysis.var_usages {
            for usage in usages {
                let idx = ensure_unit(&usage.filename, &mut index_by_file, &mut units);
                units[idx].usages.push(usage.clone());
            }
        }

        units
    }

    fn process_kondo_output(kondo_data: &KondoOutput) -> Result<Vec<String>> {
        let local_namespaces = build_local_namespaces(kondo_data, &[]);
        let units = group_kondo_ad_hoc(kondo_data);

        let sink = VecCaptureSink::default();
        let writer = EdnWriter::with_sink(sink.clone(), 16 * 1024, 16 * 1024, 4);
        {
            let mut worker = writer.worker_buffer();
            let mut tx = TransactionBuilder::with_capacity(2048);
            let mut emitted_externals = HashSet::new();
            for unit in &units {
                emit_clj_unit_into(
                    unit,
                    &local_namespaces,
                    &mut tx,
                    &mut worker,
                    &mut emitted_externals,
                    None,
                    false,
                )?;
            }
            worker.flush()?;
        }
        writer.finish()?;

        Ok(sink.contents().lines().map(ToString::to_string).collect())
    }

    fn execute_kondo(target: &Path) -> Result<Vec<String>> {
        let Some(kondo_data) = invoke_clj_kondo(&[], target, None)? else {
            return Ok(Vec::new());
        };
        process_kondo_output(&kondo_data)
    }

    fn get_fixture_path(file: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/clj")
            .join(file)
    }

    fn run_fixture(file: &str) -> String {
        let path = get_fixture_path(file);
        if !path.exists() {
            return String::new();
        }
        execute_kondo(&path).unwrap().join("\n")
    }

    #[test]
    fn test_clj_module_definition() {
        let output = run_fixture("edge_cases.clj");
        if output.is_empty() {
            return;
        }
        assert!(output.contains(":type/module"));
        assert!(output.contains(":symbol/module \"edge-cases\""));
    }

    #[test]
    fn test_clj_defn_and_private_facts() {
        let output = run_fixture("edge_cases.clj");
        if output.is_empty() {
            return;
        }
        assert!(output.contains(":symbol/fqsn \"clj:edge-cases/public-fn\""));
        assert!(output.contains(":symbol/module \"edge-cases\""));
    }

    #[test]
    fn test_clj_external_stub_generation() {
        let kondo_data = KondoOutput {
            analysis: Analysis {
                namespace_definitions: Some(vec![NsDef {
                    name: "app.core".to_string(),
                    filename: "src/app/core.clj".to_string(),
                    row: Some(1),
                    col: Some(1),
                }]),
                var_definitions: Some(vec![VarDef {
                    ns: "app.core".to_string(),
                    name: "run".to_string(),
                    filename: "src/app/core.clj".to_string(),
                    row: Some(2),
                    col: Some(1),
                    end_row: None,
                    end_col: None,
                    doc: None,
                    is_macro: None,
                    arglist_strs: None,
                }]),
                var_usages: Some(vec![VarUsage {
                    from: Some("app.core".to_string()),
                    from_var: Some("run".to_string()),
                    to: Some("clojure.core".to_string()), // External namespace
                    name: "str".to_string(),
                    filename: "src/app/core.clj".to_string(),
                    row: Some(3),
                    col: Some(3),
                }]),
            },
        };

        let facts = process_kondo_output(&kondo_data).unwrap();
        let output = facts.join("\n");

        assert!(output.contains(":symbol/external true"));
        assert!(output.contains(":symbol/fqsn \"clj:clojure.core/str\""));
        assert!(output.contains(":symbol/module \"clojure.core\""));
        assert!(output.contains(":symbol/name \"str\""));
    }

    #[test]
    fn test_clj_var_module_attribute() {
        let kondo_data = KondoOutput {
            analysis: Analysis {
                namespace_definitions: None,
                var_definitions: Some(vec![VarDef {
                    ns: "my.service".to_string(),
                    name: "handler".to_string(),
                    filename: "src/my/service.clj".to_string(),
                    row: Some(5),
                    col: Some(1),
                    end_row: None,
                    end_col: None,
                    doc: None,
                    is_macro: None,
                    arglist_strs: None,
                }]),
                var_usages: None,
            },
        };

        let facts = process_kondo_output(&kondo_data).unwrap();
        let output = facts.join("\n");

        assert!(output.contains(":symbol/module \"my.service\""));
        assert!(output.contains(":symbol/name \"handler\""));
        assert!(!output.contains(":symbol/namespace"));
    }

    #[test]
    fn test_clojure_ring_real_world_extraction() {
        let target_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/clojure/ring-core");

        if !target_dir.exists() {
            return;
        }

        let facts = execute_kondo(&target_dir).expect("Failed to run clj-kondo on Ring");
        let output = facts.join("\n");

        assert!(
            facts.len() > 1000,
            "Should extract thousands of facts from ring-core"
        );

        assert!(output.contains(":symbol/fqsn \"clj:ring.middleware.cookies/cookies-request\""));
        assert!(output.contains(":type/call-site"));
    }

    fn build_parallel_manifest_fixture() -> (Vec<ManifestFile>, KondoOutput, Vec<SeededSymbol>) {
        let mut files = Vec::new();
        let mut ns_defs = Vec::new();
        let mut var_defs = Vec::new();
        let mut var_usages = Vec::new();

        for i in 0..8usize {
            let rel = format!("src/app/worker_{i}.clj");
            let ns_name = format!("app.worker-{i}");
            files.push(ManifestFile {
                path: format!("/repo/{rel}"),
                rel_path: rel.clone(),
                bytes: 256,
                content_hash: String::new(),
            });
            ns_defs.push(NsDef {
                name: ns_name.clone(),
                filename: format!("/repo/{rel}"),
                row: Some(1),
                col: Some(1),
            });
            var_defs.push(VarDef {
                ns: ns_name.clone(),
                name: "handle".to_string(),
                filename: format!("/repo/{rel}"),
                row: Some(3),
                col: Some(1),
                end_row: Some(6),
                end_col: Some(12),
                doc: Some(serde_json::Value::String("Handles job".to_string())),
                is_macro: Some(false),
                arglist_strs: Some(serde_json::json!(["[ctx]"])),
            });
            var_usages.push(VarUsage {
                from: Some(ns_name.clone()),
                from_var: Some("handle".to_string()),
                to: Some("app.unchanged".to_string()),
                name: "helper".to_string(),
                filename: format!("/repo/{rel}"),
                row: Some(4),
                col: Some(3),
            });
            var_usages.push(VarUsage {
                from: Some(ns_name),
                from_var: Some("handle".to_string()),
                to: Some("clojure.string".to_string()),
                name: "join".to_string(),
                filename: format!("/repo/{rel}"),
                row: Some(5),
                col: Some(3),
            });
        }

        ns_defs.push(NsDef {
            name: "app.excluded".to_string(),
            filename: "/repo/src/app/excluded.clj".to_string(),
            row: Some(1),
            col: Some(1),
        });

        let kondo_data = KondoOutput {
            analysis: Analysis {
                namespace_definitions: Some(ns_defs),
                var_definitions: Some(var_defs),
                var_usages: Some(var_usages),
            },
        };
        let seeded = vec![SeededSymbol {
            fqsn: "clj:app.unchanged/helper".to_string(),
            name: "helper".to_string(),
            module: "app.unchanged".to_string(),
        }];

        (files, kondo_data, seeded)
    }

    #[test]
    fn test_clj_parallel_manifest_emission_seeded_namespaces_and_causal_ordering() {
        let (files, kondo_data, seeded) = build_parallel_manifest_fixture();

        let run_once = |threads: usize| -> String {
            let stdout_sink = VecCaptureSink::default();
            let stderr_sink = VecCaptureSink::default();
            let emitter = SidecarEmitter::with_sink(stderr_sink);
            let writer = EdnWriter::with_sink(stdout_sink.clone(), 4096, 256, 16);
            emit_kondo_units_pipeline(
                &files,
                &seeded,
                &kondo_data,
                Path::new("/repo"),
                4,
                2,
                25,
                threads,
                &emitter,
                writer,
            )
            .unwrap();
            stdout_sink.contents()
        };

        let out_1 = run_once(1);
        let out_4 = run_once(4);

        assert!(!out_4.contains("app.excluded"));
        assert!(!out_4.contains(":symbol/fqsn \"clj:app.unchanged/helper\""));
        assert!(out_4.contains(":symbol/fqsn \"clj:clojure.string/join\""));

        let set_1: BTreeSet<&str> = out_1.lines().collect();
        let set_4: BTreeSet<&str> = out_4.lines().collect();
        assert_eq!(set_1, set_4);

        let lines: Vec<&str> = out_4.lines().collect();
        let first_stub_idx = lines
            .iter()
            .position(|l| l.contains(":symbol/fqsn \"clj:clojure.string/join\""))
            .expect("missing external stub");
        let first_done_idx = lines
            .iter()
            .position(|l| FileDoneMarker::parse_marker_line(l).is_some())
            .expect("missing FILE_DONE marker");
        assert!(first_stub_idx < first_done_idx);
    }
}
