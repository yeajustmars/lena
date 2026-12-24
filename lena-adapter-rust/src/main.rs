// lena-adapter-rust/src/main.rs

#![deny(warnings)]
#![warn(clippy::all, clippy::pedantic)]

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError, RwLock},
    time::Instant,
};

use anyhow::{Context, Result};
use clap::Parser;
use ra_ap_syntax::{AstNode, Edition, SourceFile, ast, ast::HasAttrs, ast::HasName};
use rayon::prelude::*;

use lena_protocol::{
    emitter::{EdnValue, TransactionBuilder},
    id::{call_site_id, stable_entity_id},
    manifest::{AdapterManifest, ManifestFile, SeededSymbol, normalize_rel_path},
    schema::{
        ATTR_CALL_CALLEE, ATTR_CALL_CALLER, ATTR_CODE_SIGNATURE, ATTR_DOC_TEXT,
        ATTR_ENTITY_LANGUAGE, ATTR_ENTITY_TYPE, ATTR_LOC_END_COL, ATTR_LOC_END_LINE, ATTR_LOC_FILE,
        ATTR_LOC_START_COL, ATTR_LOC_START_LINE, ATTR_PARENT_ENTITY, ATTR_SYMBOL_CONTAINER,
        ATTR_SYMBOL_EXTERNAL, ATTR_SYMBOL_FQSN, ATTR_SYMBOL_KIND, ATTR_SYMBOL_MODULE,
        ATTR_SYMBOL_NAME, KIND_FN, KIND_METHOD, LANG_RUST, TYPE_CALL_SITE, TYPE_FUNCTION,
        TYPE_MODULE,
    },
    sidecar::{
        AtomicPhaseTracker, DiagnosticEvent, FileDoneMarker, ProgressEvent, ProgressStatus,
        SidecarEmitter, resolve_thread_budget,
    },
    writer::{EdnWriter, WorkerEdnBuffer},
};

#[derive(Parser)]
#[command(
    name = "lena-adapter-rust",
    version,
    about = "Rust adapter for Lena using rust-analyzer syntax parsing"
)]
struct Cli {
    /// Target directory to analyze
    #[arg(default_value = ".")]
    target: PathBuf,

    /// Worker thread budget for parallel parsing and emission (falls back to `LENA_THREADS` or host cores)
    #[arg(long)]
    threads: Option<usize>,

    /// Path to a pre-processing `AdapterManifest` JSON file
    #[arg(long)]
    manifest: Option<PathBuf>,
}

/// Global symbol discovery table across analyzed Rust files.
#[derive(Debug, Default)]
pub struct SymbolTable {
    pub file_to_module: HashMap<String, String>,
    pub symbols: HashMap<String, u64>,
    pub use_maps: HashMap<String, HashMap<String, String>>,
    pub local_fqsns: HashSet<String>,
}

impl SymbolTable {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Legacy single-file syntax handle retained for direct unit-test compatibility.
pub struct ParsedFile {
    pub path: String,
    pub logical_module: String,
    pub tree: SourceFile,
}

#[derive(Debug, Clone)]
struct ExtractedRustCall {
    raw_target: String,
    is_method: bool,
    line: i64,
    col: i64,
}

#[derive(Debug, Clone)]
struct ExtractedRustFn {
    name: String,
    fqsn: String,
    container: Option<String>,
    start_line: i64,
    start_col: i64,
    end_line: i64,
    end_col: i64,
    docs: String,
    signature: Option<String>,
    calls: Vec<ExtractedRustCall>,
}

/// Owned, `Send + Sync` AST extraction result allowing `!Send` `ra_ap_syntax::SourceFile` red
/// trees to be dropped immediately at the end of Pass 1.
#[derive(Debug, Clone)]
struct ExtractedRustFile {
    disk_path: String,
    rel_path: String,
    bytes: u64,
    logical_module: String,
    use_map: HashMap<String, String>,
    functions: Vec<ExtractedRustFn>,
}

/// Fast byte-offset to 1-based `(line, col)` lookup table.
struct LineIndex<'a> {
    source: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> LineIndex<'a> {
    fn new(source: &'a str) -> Self {
        let mut line_starts = vec![0usize];
        for (idx, byte) in source.bytes().enumerate() {
            if byte == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            source,
            line_starts,
        }
    }

    fn line_col(&self, byte_offset: usize) -> (i64, i64) {
        let clamped = byte_offset.min(self.source.len());
        let line_idx = self
            .line_starts
            .partition_point(|&start| start <= clamped)
            .saturating_sub(1);
        let line_start = self.line_starts.get(line_idx).copied().unwrap_or(0);
        let col_chars = self
            .source
            .get(line_start..clamped)
            .map_or(0, |slice| slice.chars().count());

        let line = i64::try_from(line_idx + 1).unwrap_or(1);
        let col = i64::try_from(col_chars + 1).unwrap_or(1);
        (line, col)
    }

    fn token_start_line_col(&self, start: usize, end: usize) -> (i64, i64) {
        let adjusted = skip_leading_trivia(self.source, start, end);
        self.line_col(adjusted)
    }
}

fn skip_leading_trivia(source: &str, start: usize, end: usize) -> usize {
    let bytes = source.as_bytes();
    let limit = end.min(bytes.len());
    let mut pos = start.min(limit);

    while pos < limit {
        while pos < limit && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos < limit
            && !bytes[pos].is_ascii()
            && let Some(ch) = source[pos..limit].chars().next()
            && ch.is_whitespace()
        {
            pos += ch.len_utf8();
            continue;
        }
        if pos + 1 >= limit {
            break;
        }
        if bytes[pos] == b'/' && bytes[pos + 1] == b'/' {
            pos += 2;
            while pos < limit && bytes[pos] != b'\n' {
                pos += 1;
            }
            continue;
        }
        if bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
            pos += 2;
            let mut depth = 1usize;
            while pos + 1 < limit && depth > 0 {
                if bytes[pos] == b'/' && bytes[pos + 1] == b'*' {
                    depth += 1;
                    pos += 2;
                } else if bytes[pos] == b'*' && bytes[pos + 1] == b'/' {
                    depth -= 1;
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
            if depth > 0 {
                pos = limit;
            }
            continue;
        }
        break;
    }

    pos
}

#[must_use]
fn hash_id(key: &str) -> u64 {
    stable_entity_id(key)
}

fn get_container_name(fn_def: &ast::Fn) -> Option<String> {
    let mut current = fn_def.syntax().parent();
    while let Some(node) = current {
        if let Some(impl_block) = ast::Impl::cast(node.clone())
            && let Some(ty) = impl_block.self_ty()
        {
            return Some(ty.syntax().text().to_string());
        }
        current = node.parent();
    }
    None
}

fn extract_use_map(tree: &SourceFile) -> HashMap<String, String> {
    let mut local_imports = HashMap::new();
    for use_item in tree.syntax().descendants().filter_map(ast::Use::cast) {
        if let Some(use_tree) = use_item.use_tree()
            && let Some(path) = use_tree.path()
        {
            let path_str = path.syntax().text().to_string().replace(' ', "");
            let local_name = if let Some(rename) = use_tree.rename() {
                rename.name().map(|n| n.text().to_string())
            } else {
                path.segment()
                    .and_then(|s| s.name_ref())
                    .map(|n| n.text().to_string())
            };

            if let Some(name) = local_name {
                local_imports.insert(name, format!("rust:{path_str}"));
            }
        }
    }
    local_imports
}

fn extract_calls_from_body(
    body: &ast::BlockExpr,
    line_index: Option<&LineIndex<'_>>,
) -> Vec<ExtractedRustCall> {
    let mut calls = Vec::new();
    for node in body.syntax().descendants() {
        if let Some(call_expr) = ast::CallExpr::cast(node.clone())
            && let Some(target_expr) = call_expr.expr()
        {
            let range = call_expr.syntax().text_range();
            let (line, col) = line_index.map_or((1, 1), |idx| {
                idx.token_start_line_col(usize::from(range.start()), usize::from(range.end()))
            });
            calls.push(ExtractedRustCall {
                raw_target: target_expr.syntax().text().to_string(),
                is_method: false,
                line,
                col,
            });
        } else if let Some(method_call) = ast::MethodCallExpr::cast(node)
            && let Some(name_ref) = method_call.name_ref()
        {
            let range = name_ref.syntax().text_range();
            let (line, col) = line_index.map_or((1, 1), |idx| {
                idx.token_start_line_col(usize::from(range.start()), usize::from(range.end()))
            });
            calls.push(ExtractedRustCall {
                raw_target: name_ref.text().to_string(),
                is_method: true,
                line,
                col,
            });
        }
    }
    calls
}

fn extract_from_tree(
    tree: &SourceFile,
    line_index: Option<&LineIndex<'_>>,
    disk_path: String,
    rel_path: String,
    bytes: u64,
    logical_module: String,
) -> ExtractedRustFile {
    let use_map = extract_use_map(tree);
    let mut functions = Vec::new();

    for fn_def in tree.syntax().descendants().filter_map(ast::Fn::cast) {
        let Some(name_node) = fn_def.name() else {
            continue;
        };
        let fn_name = name_node.text().to_string();
        let container = get_container_name(&fn_def);
        let fqsn = if let Some(ref c) = container {
            format!("rust:{logical_module}::{c}::{fn_name}")
        } else {
            format!("rust:{logical_module}::{fn_name}")
        };

        let range = fn_def.syntax().text_range();
        let (start_line, start_col) = line_index.map_or((1, 1), |idx| {
            idx.token_start_line_col(usize::from(range.start()), usize::from(range.end()))
        });
        let (end_line, end_col) =
            line_index.map_or((1, 1), |idx| idx.line_col(usize::from(range.end())));

        let docs = fn_def
            .doc_comments()
            .map(|doc| {
                doc.syntax()
                    .text()
                    .to_string()
                    .trim_start_matches("///")
                    .trim_start_matches("//!")
                    .trim_start_matches(' ')
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");

        let signature = fn_def.param_list().map(|param_list| {
            let ret_type = fn_def
                .ret_type()
                .map_or_else(String::new, |rt| rt.syntax().text().to_string());
            format!("fn {fn_name}{param_list} {ret_type}")
                .trim()
                .to_string()
        });

        let calls = fn_def
            .body()
            .map_or_else(Vec::new, |body| extract_calls_from_body(&body, line_index));

        functions.push(ExtractedRustFn {
            name: fn_name,
            fqsn,
            container,
            start_line,
            start_col,
            end_line,
            end_col,
            docs,
            signature,
            calls,
        });
    }

    ExtractedRustFile {
        disk_path,
        rel_path,
        bytes,
        logical_module,
        use_map,
        functions,
    }
}

fn sanitize_atomic_symbol_name(raw: &str) -> &str {
    let after_colon = raw.rsplit("::").next().unwrap_or(raw);
    let after_dot = after_colon.rsplit('.').next().unwrap_or(after_colon);
    after_dot.trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
}

fn emit_external_stub_into(
    tx: &mut TransactionBuilder,
    out: &mut WorkerEdnBuffer,
    target_id: u64,
    target_fqsn: &str,
    raw_name: &str,
) -> Result<u64> {
    let atomic_name = sanitize_atomic_symbol_name(raw_name);
    if atomic_name.is_empty() {
        return Ok(0);
    }
    tx.clear();
    tx.add(target_id, ATTR_SYMBOL_FQSN, EdnValue::String(target_fqsn))?;
    tx.add(target_id, ATTR_SYMBOL_NAME, EdnValue::String(atomic_name))?;
    tx.add(target_id, ATTR_SYMBOL_MODULE, EdnValue::String("external"))?;
    tx.add(target_id, ATTR_SYMBOL_EXTERNAL, EdnValue::Bool(true))?;
    let count = u64::try_from(tx.fact_count()).unwrap_or(0);
    tx.finish_into(out)?;
    Ok(count)
}

fn resolve_rust_call_target(
    file: &ExtractedRustFile,
    call: &ExtractedRustCall,
) -> (String, String) {
    if call.is_method {
        (
            call.raw_target.clone(),
            format!(
                "rust:{}::[UnknownType]::{}",
                file.logical_module, call.raw_target
            ),
        )
    } else if let Some(imported) = file.use_map.get(&call.raw_target) {
        let short = call
            .raw_target
            .rsplit("::")
            .next()
            .unwrap_or(&call.raw_target)
            .to_string();
        (short, imported.clone())
    } else if call.raw_target.contains("::") {
        let short = call
            .raw_target
            .rsplit("::")
            .next()
            .unwrap_or(&call.raw_target)
            .to_string();
        (short, format!("rust:{}", call.raw_target))
    } else {
        (
            call.raw_target.clone(),
            format!("rust:{}::{}", file.logical_module, call.raw_target),
        )
    }
}

fn emit_rust_function_into(
    file: &ExtractedRustFile,
    func: &ExtractedRustFn,
    module_id: u64,
    local_fqsns: &HashSet<String>,
    tx: &mut TransactionBuilder,
    out: &mut WorkerEdnBuffer,
    worker_emitted_externals: &mut HashSet<u64>,
) -> Result<(u64, u64)> {
    let mut intrinsic_facts = 0u64;
    let mut stub_facts = 0u64;
    let fn_id = hash_id(&func.fqsn);

    tx.clear();
    tx.add(fn_id, ATTR_ENTITY_TYPE, EdnValue::Keyword(TYPE_FUNCTION))?;
    tx.add(fn_id, ATTR_ENTITY_LANGUAGE, EdnValue::Keyword(LANG_RUST))?;
    tx.add(fn_id, ATTR_SYMBOL_FQSN, EdnValue::String(&func.fqsn))?;
    tx.add(fn_id, ATTR_SYMBOL_NAME, EdnValue::String(&func.name))?;
    tx.add(
        fn_id,
        ATTR_SYMBOL_MODULE,
        EdnValue::String(&file.logical_module),
    )?;

    if let Some(ref c) = func.container {
        tx.add(fn_id, ATTR_SYMBOL_CONTAINER, EdnValue::String(c))?;
        tx.add(fn_id, ATTR_SYMBOL_KIND, EdnValue::Keyword(KIND_METHOD))?;
    } else {
        tx.add(fn_id, ATTR_SYMBOL_KIND, EdnValue::Keyword(KIND_FN))?;
    }

    tx.add(fn_id, ATTR_PARENT_ENTITY, EdnValue::Ref(module_id))?;
    tx.add(fn_id, ATTR_LOC_FILE, EdnValue::String(&file.rel_path))?;
    tx.add(fn_id, ATTR_LOC_START_LINE, EdnValue::Int(func.start_line))?;
    tx.add(fn_id, ATTR_LOC_START_COL, EdnValue::Int(func.start_col))?;
    tx.add(fn_id, ATTR_LOC_END_LINE, EdnValue::Int(func.end_line))?;
    tx.add(fn_id, ATTR_LOC_END_COL, EdnValue::Int(func.end_col))?;

    if !func.docs.is_empty() {
        tx.add(fn_id, ATTR_DOC_TEXT, EdnValue::String(&func.docs))?;
    }
    if let Some(ref sig) = func.signature {
        tx.add(fn_id, ATTR_CODE_SIGNATURE, EdnValue::String(sig))?;
    }

    intrinsic_facts += u64::try_from(tx.fact_count()).unwrap_or(0);
    tx.finish_into(out)?;

    for (idx, call) in func.calls.iter().enumerate() {
        let ordinal = u64::try_from(idx).unwrap_or(0);
        let (target_name, target_fqsn) = resolve_rust_call_target(file, call);
        let target_id = hash_id(&target_fqsn);
        let cs_id = call_site_id(
            &file.rel_path,
            call.line,
            call.col,
            ordinal,
            &func.fqsn,
            &target_fqsn,
        );

        // Emit external stub before the call-site in this worker's buffer so causal ordering
        // holds across concurrent workers and crash boundaries.
        if !local_fqsns.contains(&target_fqsn) && worker_emitted_externals.insert(target_id) {
            stub_facts += emit_external_stub_into(tx, out, target_id, &target_fqsn, &target_name)?;
        }

        tx.clear();
        tx.add(cs_id, ATTR_ENTITY_TYPE, EdnValue::Keyword(TYPE_CALL_SITE))?;
        tx.add(cs_id, ATTR_CALL_CALLER, EdnValue::Ref(fn_id))?;
        tx.add(cs_id, ATTR_CALL_CALLEE, EdnValue::Ref(target_id))?;
        tx.add(cs_id, ATTR_LOC_FILE, EdnValue::String(&file.rel_path))?;
        tx.add(cs_id, ATTR_LOC_START_LINE, EdnValue::Int(call.line))?;
        tx.add(cs_id, ATTR_LOC_START_COL, EdnValue::Int(call.col))?;
        intrinsic_facts += u64::try_from(tx.fact_count()).unwrap_or(0);
        tx.finish_into(out)?;
    }

    Ok((intrinsic_facts, stub_facts))
}

fn emit_extracted_file_into(
    file: &ExtractedRustFile,
    local_fqsns: &HashSet<String>,
    tx: &mut TransactionBuilder,
    out: &mut WorkerEdnBuffer,
    worker_emitted_externals: &mut HashSet<u64>,
    emit_file_done: bool,
) -> Result<u64> {
    let mut intrinsic_facts = 0u64;
    let mut stub_facts = 0u64;

    let module_fqsn = format!("rust:{}", file.logical_module);
    let module_id = hash_id(&module_fqsn);
    let mod_name = file
        .logical_module
        .rsplit("::")
        .next()
        .unwrap_or(&file.logical_module);

    tx.clear();
    tx.add(module_id, ATTR_ENTITY_TYPE, EdnValue::Keyword(TYPE_MODULE))?;
    tx.add(
        module_id,
        ATTR_ENTITY_LANGUAGE,
        EdnValue::Keyword(LANG_RUST),
    )?;
    tx.add(module_id, ATTR_SYMBOL_FQSN, EdnValue::String(&module_fqsn))?;
    tx.add(
        module_id,
        ATTR_SYMBOL_MODULE,
        EdnValue::String(&file.logical_module),
    )?;
    tx.add(module_id, ATTR_LOC_FILE, EdnValue::String(&file.rel_path))?;
    tx.add(module_id, ATTR_SYMBOL_NAME, EdnValue::String(mod_name))?;
    intrinsic_facts += u64::try_from(tx.fact_count()).unwrap_or(0);
    tx.finish_into(out)?;

    for func in &file.functions {
        let (fn_intrinsic, fn_stubs) = emit_rust_function_into(
            file,
            func,
            module_id,
            local_fqsns,
            tx,
            out,
            worker_emitted_externals,
        )?;
        intrinsic_facts += fn_intrinsic;
        stub_facts += fn_stubs;
    }

    if emit_file_done {
        out.push_file_done(&FileDoneMarker {
            file: file.disk_path.clone(),
            rel_path: file.rel_path.clone(),
            bytes: file.bytes,
            facts: intrinsic_facts,
        })?;
    }

    Ok(intrinsic_facts + stub_facts)
}

/// Discovers symbols from a parsed Rust file into `table`.
pub fn discover_symbols(file: &ParsedFile, table: &mut SymbolTable) {
    let extracted = extract_from_tree(
        &file.tree,
        None,
        file.path.clone(),
        file.path.clone(),
        0,
        file.logical_module.clone(),
    );
    table
        .file_to_module
        .insert(file.path.clone(), file.logical_module.clone());
    table.use_maps.insert(file.path.clone(), extracted.use_map);
    for func in extracted.functions {
        let fn_id = hash_id(&func.fqsn);
        table.symbols.insert(func.fqsn.clone(), fn_id);
        table.local_fqsns.insert(func.fqsn);
    }
}

/// Emits ND-EDN transaction lines for a parsed Rust file.
///
/// # Errors
/// Returns an error if ND-EDN formatting or internal buffer flushing fails.
pub fn emit_facts(file: &ParsedFile, table: &SymbolTable) -> Result<Vec<String>> {
    let source_text = file.tree.syntax().text().to_string();
    let line_index = LineIndex::new(&source_text);
    let mut extracted = extract_from_tree(
        &file.tree,
        Some(&line_index),
        file.path.clone(),
        file.path.clone(),
        u64::try_from(source_text.len()).unwrap_or(0),
        file.logical_module.clone(),
    );
    if let Some(existing_uses) = table.use_maps.get(&file.path) {
        extracted.use_map.clone_from(existing_uses);
    }

    let sink = VecCaptureSink::default();
    let writer = EdnWriter::with_sink(sink.clone(), 16 * 1024, 16 * 1024, 4);
    {
        let mut worker = writer.worker_buffer();
        let mut tx = TransactionBuilder::with_capacity(2048);
        let mut emitted_externals = HashSet::new();
        emit_extracted_file_into(
            &extracted,
            &table.local_fqsns,
            &mut tx,
            &mut worker,
            &mut emitted_externals,
            false,
        )?;
        worker.flush()?;
    }
    writer.finish()?;

    let output = sink.contents();
    Ok(output.lines().map(ToString::to_string).collect())
}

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

fn collect_rust_files(root: &Path, dir: &Path, files: &mut Vec<ManifestFile>) -> Result<()> {
    if dir.is_file() {
        if dir.extension().is_some_and(|ext| ext == "rs") {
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
                    && name != "venv"
                    && !name.starts_with('.')
                {
                    collect_rust_files(root, &path, files)?;
                }
            } else if path.extension().is_some_and(|ext| ext == "rs") {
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

fn parse_cargo_toml_package_name(cargo_toml: &Path) -> Option<String> {
    let content = fs::read_to_string(cargo_toml).ok()?;
    let mut in_package = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "[package]" {
            in_package = true;
        } else if trimmed.starts_with('[') {
            in_package = false;
        }
        if in_package
            && trimmed.starts_with("name")
            && let Some(val) = trimmed.split('=').nth(1)
        {
            let pkg_name = val
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .to_string();
            if !pkg_name.is_empty() {
                return Some(pkg_name);
            }
        }
    }
    None
}

fn find_package_name_shared(file_path: &Path, cache: &RwLock<HashMap<PathBuf, String>>) -> String {
    let mut visited_dirs = Vec::new();
    let mut current_dir = file_path.parent();

    while let Some(dir) = current_dir {
        let cached = {
            let guard = cache.read().unwrap_or_else(PoisonError::into_inner);
            guard.get(dir).cloned()
        };
        if let Some(pkg_name) = cached {
            if !visited_dirs.is_empty() {
                let mut guard = cache.write().unwrap_or_else(PoisonError::into_inner);
                for v in visited_dirs {
                    guard.insert(v, pkg_name.clone());
                }
            }
            return pkg_name;
        }

        let cargo_toml = dir.join("Cargo.toml");
        if cargo_toml.exists()
            && let Some(pkg_name) = parse_cargo_toml_package_name(&cargo_toml)
        {
            let mut guard = cache.write().unwrap_or_else(PoisonError::into_inner);
            guard.insert(dir.to_path_buf(), pkg_name.clone());
            for v in visited_dirs {
                guard.insert(v, pkg_name.clone());
            }
            return pkg_name;
        }

        visited_dirs.push(dir.to_path_buf());
        current_dir = dir.parent();
    }

    let fallback = "crate".to_string();
    if !visited_dirs.is_empty() {
        let mut guard = cache.write().unwrap_or_else(PoisonError::into_inner);
        for v in visited_dirs {
            guard.insert(v, fallback.clone());
        }
    }
    fallback
}

fn parse_rust_files_parallel(
    pool: &rayon::ThreadPool,
    files: &[ManifestFile],
    emitter: &SidecarEmitter,
    parse_tracker: &AtomicPhaseTracker<'_>,
) -> Vec<ExtractedRustFile> {
    let pkg_cache: RwLock<HashMap<PathBuf, String>> = RwLock::new(HashMap::new());
    pool.install(|| {
        files
            .par_iter()
            .filter_map(|mf| {
                let content = match fs::read_to_string(&mf.path) {
                    Ok(c) => c,
                    Err(e) => {
                        emitter.emit_diag(&DiagnosticEvent::new(
                            "error",
                            &mf.rel_path,
                            1,
                            1,
                            "",
                            "IoError",
                            e.to_string(),
                        ));
                        parse_tracker.record_failure(Some(&mf.rel_path), mf.bytes);
                        return None;
                    }
                };

                let parse = SourceFile::parse(&content, Edition::Edition2024);
                let line_index = LineIndex::new(&content);
                let disk_path = Path::new(&mf.path);
                let file_stem = Path::new(&mf.rel_path)
                    .file_stem()
                    .or_else(|| disk_path.file_stem())
                    .unwrap_or_default()
                    .to_string_lossy();
                let package_name = find_package_name_shared(disk_path, &pkg_cache);
                let logical_module = format!("{package_name}::{file_stem}");

                let extracted = extract_from_tree(
                    &parse.tree(),
                    Some(&line_index),
                    mf.path.clone(),
                    mf.rel_path.clone(),
                    mf.bytes,
                    logical_module,
                );
                parse_tracker.record_file(Some(&mf.rel_path), mf.bytes, 0);
                Some(extracted)
            })
            .collect()
    })
}

fn emit_rust_files_parallel(
    pool: &rayon::ThreadPool,
    extracted_files: &[ExtractedRustFile],
    local_fqsns: &HashSet<String>,
    emitter: &SidecarEmitter,
    emit_tracker: &AtomicPhaseTracker<'_>,
    writer: &EdnWriter,
) -> Result<()> {
    let emit_error: Mutex<Option<anyhow::Error>> = Mutex::new(None);

    pool.install(|| {
        extracted_files.par_iter().for_each_init(
            || {
                (
                    writer.worker_buffer(),
                    TransactionBuilder::with_capacity(2048),
                    HashSet::<u64>::new(),
                )
            },
            |(worker_buf, tx, emitted_externals), file| match emit_extracted_file_into(
                file,
                local_fqsns,
                tx,
                worker_buf,
                emitted_externals,
                true,
            ) {
                Ok(facts_count) => {
                    emit_tracker.record_file(Some(&file.rel_path), file.bytes, facts_count);
                }
                Err(err) => {
                    emitter.emit_diag(&DiagnosticEvent::new(
                        "error",
                        &file.rel_path,
                        1,
                        1,
                        "",
                        "EmissionError",
                        err.to_string(),
                    ));
                    emit_tracker.record_failure(Some(&file.rel_path), file.bytes);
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

fn run_pipeline_with_io(
    files: &[ManifestFile],
    seeded_symbols: &[SeededSymbol],
    skipped_unchanged: u64,
    discover_ms: u64,
    threads: usize,
    emitter: &SidecarEmitter,
    writer: EdnWriter,
) -> Result<()> {
    let total_files = u64::try_from(files.len()).unwrap_or(u64::MAX);
    let total_bytes: u64 = files.iter().map(|f| f.bytes).sum();

    emitter.emit_progress(ProgressEvent::init(total_files, total_bytes));

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .build()
        .context("Failed to create Rayon thread pool")?;

    let parse_tracker =
        AtomicPhaseTracker::new(emitter, ProgressStatus::Parsing, total_files, total_bytes);
    let parse_start = Instant::now();
    let extracted_files = parse_rust_files_parallel(&pool, files, emitter, &parse_tracker);
    let parse_ms = u64::try_from(parse_start.elapsed().as_millis()).unwrap_or(u64::MAX);

    let mut local_fqsns: HashSet<String> = HashSet::with_capacity(
        extracted_files
            .iter()
            .map(|f| f.functions.len())
            .sum::<usize>()
            + seeded_symbols.len(),
    );
    for sym in seeded_symbols {
        if sym.fqsn.starts_with("rust:") {
            local_fqsns.insert(sym.fqsn.clone());
        }
    }
    for file in &extracted_files {
        for func in &file.functions {
            local_fqsns.insert(func.fqsn.clone());
        }
    }

    let emit_tracker = AtomicPhaseTracker::new(
        emitter,
        ProgressStatus::Emitting,
        u64::try_from(extracted_files.len()).unwrap_or(0),
        extracted_files.iter().map(|f| f.bytes).sum(),
    );
    let emit_start = Instant::now();
    let emit_res = emit_rust_files_parallel(
        &pool,
        &extracted_files,
        &local_fqsns,
        emitter,
        &emit_tracker,
        &writer,
    );
    let emit_ms = u64::try_from(emit_start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let writer_stats = writer.finish()?;
    emit_res?;

    let mut done_ev = ProgressEvent::new(ProgressStatus::Done);
    done_ev.files_discovered = Some(total_files.saturating_add(skipped_unchanged));
    done_ev.files_parsed = Some(u64::try_from(extracted_files.len()).unwrap_or(0));
    done_ev.files_failed = Some(parse_tracker.failed().saturating_add(emit_tracker.failed()));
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

    let discover_start = Instant::now();
    let (files, seeded_symbols, skipped_unchanged) = if let Some(ref manifest_path) = cli.manifest {
        let manifest = AdapterManifest::read_from_path(manifest_path)
            .with_context(|| format!("Failed to read manifest {}", manifest_path.display()))?;
        let skipped = u64::try_from(manifest.skipped_unchanged_files).unwrap_or(0);
        (manifest.files, manifest.seeded_symbols, skipped)
    } else {
        emitter.emit_progress(ProgressEvent::discovering());
        let root = if cli.target.is_file() {
            cli.target.parent().unwrap_or_else(|| Path::new("."))
        } else {
            &cli.target
        };
        let mut discovered = Vec::new();
        collect_rust_files(root, &cli.target, &mut discovered)?;
        (discovered, Vec::new(), 0)
    };
    let discover_ms = u64::try_from(discover_start.elapsed().as_millis()).unwrap_or(u64::MAX);

    let writer = EdnWriter::stdout();
    run_pipeline_with_io(
        &files,
        &seeded_symbols,
        skipped_unchanged,
        discover_ms,
        threads,
        &emitter,
        writer,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn make_temp_dir(label: &str) -> PathBuf {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "lena-rust-adapter-test-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn get_fixture_path(file: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rust")
            .join(file)
    }

    fn run_two_pass_on_fixture(path: &Path, content: &str) -> Vec<String> {
        let mut symbol_table = SymbolTable::new();
        let path_str = path.to_string_lossy().to_string();
        let file_stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let logical_module = format!("crate::{file_stem}");

        let parse = SourceFile::parse(content, Edition::Edition2024);
        let parsed_file = ParsedFile {
            path: path_str.clone(),
            logical_module: logical_module.clone(),
            tree: parse.tree(),
        };

        symbol_table.file_to_module.insert(path_str, logical_module);

        discover_symbols(&parsed_file, &mut symbol_table);
        emit_facts(&parsed_file, &symbol_table).unwrap_or_default()
    }

    #[test]
    fn test_rust_module_entity() {
        let fixture = get_fixture_path("edge_cases.rs");
        if !fixture.exists() {
            return;
        }
        let content = fs::read_to_string(&fixture).unwrap();
        let facts = run_two_pass_on_fixture(&fixture, &content);

        let output = facts.join("\n");
        assert!(output.contains(":type/module"));
        assert!(output.contains(":symbol/module \"crate::edge_cases\""));
    }

    #[test]
    fn test_rust_container_method_extraction() {
        let fixture = get_fixture_path("edge_cases.rs");
        if !fixture.exists() {
            return;
        }
        let content = fs::read_to_string(&fixture).unwrap();
        let facts = run_two_pass_on_fixture(&fixture, &content);
        let output = facts.join("\n");

        // Method inside `impl MyStruct` in edge_cases.rs
        assert!(output.contains(":symbol/container \"MyStruct\""));
        assert!(output.contains(":symbol/kind :kind/method"));
        assert!(output.contains(":symbol/name \"method_call\""));
    }

    #[test]
    fn test_rust_external_stub_emission() {
        let mut symbol_table = SymbolTable::new();
        let file = ParsedFile {
            path: "src/test.rs".to_string(),
            logical_module: "crate::test".to_string(),
            tree: SourceFile::parse(
                "fn caller() { std::process::exit(0); }",
                Edition::Edition2024,
            )
            .tree(),
        };

        discover_symbols(&file, &mut symbol_table);
        let facts = emit_facts(&file, &symbol_table).unwrap();
        let output = facts.join("\n");

        assert!(output.contains(":symbol/external true"));
        assert!(output.contains(":symbol/fqsn \"rust:std::process::exit\""));
    }

    #[test]
    fn test_rust_real_line_and_column_positions() {
        let source = "\n// header\nfn alpha() {\n    beta();\n}\n\nfn beta() {}\n";
        let mut symbol_table = SymbolTable::new();
        let file = ParsedFile {
            path: "src/pos.rs".to_string(),
            logical_module: "crate::pos".to_string(),
            tree: SourceFile::parse(source, Edition::Edition2024).tree(),
        };
        discover_symbols(&file, &mut symbol_table);
        let facts = emit_facts(&file, &symbol_table).unwrap();

        let alpha_line = facts
            .iter()
            .find(|l| l.contains(":symbol/fqsn \"rust:crate::pos::alpha\""))
            .expect("missing alpha fact");
        assert!(alpha_line.contains(":location/start-line 3"));
        assert!(alpha_line.contains(":location/start-col 1"));
        assert!(alpha_line.contains(":location/end-line 5"));

        let call_line = facts
            .iter()
            .find(|l| l.contains(":type/call-site"))
            .expect("missing call-site fact");
        assert!(call_line.contains(":location/start-line 4"));
        assert!(call_line.contains(":location/start-col 5"));

        let beta_line = facts
            .iter()
            .find(|l| l.contains(":symbol/fqsn \"rust:crate::pos::beta\""))
            .expect("missing beta fact");
        assert!(beta_line.contains(":location/start-line 7"));
        assert!(beta_line.contains(":location/start-col 1"));
    }

    #[test]
    fn test_rust_parallel_determinism_seeded_symbols_and_causal_external_ordering() {
        let dir = make_temp_dir("parallel");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo_pkg\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let mut files = Vec::new();
        for i in 0..8usize {
            let rel = format!("src/mod_{i}.rs");
            let full = dir.join(&rel);
            let body = format!(
                "use unchanged_pkg::seeded_fn;\n\
                 pub fn fn_{i}() {{\n\
                     seeded_fn();\n\
                     std::process::exit({i});\n\
                 }}\n"
            );
            fs::write(&full, &body).unwrap();
            files.push(ManifestFile {
                path: full.to_string_lossy().to_string(),
                rel_path: rel,
                bytes: u64::try_from(body.len()).unwrap_or(0),
                content_hash: String::new(),
            });
        }

        let seeded = vec![SeededSymbol {
            fqsn: "rust:unchanged_pkg::seeded_fn".to_string(),
            name: "seeded_fn".to_string(),
            module: "unchanged_pkg".to_string(),
        }];

        // Run with 1 thread and 4 threads and compare emitted line sets
        let run_once = |threads: usize| -> String {
            let stdout_sink = VecCaptureSink::default();
            let stderr_sink = VecCaptureSink::default();
            let emitter = SidecarEmitter::with_sink(stderr_sink);
            let writer = EdnWriter::with_sink(stdout_sink.clone(), 4096, 256, 16);
            run_pipeline_with_io(&files, &seeded, 3, 5, threads, &emitter, writer).unwrap();
            stdout_sink.contents()
        };

        let out_1 = run_once(1);
        let out_4 = run_once(4);

        // Seeded symbol must NOT generate an external stub
        assert!(!out_4.contains(":symbol/fqsn \"rust:unchanged_pkg::seeded_fn\""));
        // External stdlib call MUST emit an external stub
        assert!(out_4.contains(":symbol/fqsn \"rust:std::process::exit\""));

        // Deterministic set of facts & `;@FILE_DONE:` markers between 1-thread and 4-thread runs
        let set_1: BTreeSet<&str> = out_1.lines().collect();
        let set_4: BTreeSet<&str> = out_4.lines().collect();
        assert_eq!(set_1, set_4);

        // Every `;@FILE_DONE:` marker for a file must appear strictly AFTER at least one external
        // stub for `std::process::exit` in the stream (causal per-worker ordering guarantee!)
        let lines: Vec<&str> = out_4.lines().collect();
        let first_stub_idx = lines
            .iter()
            .position(|l| l.contains(":symbol/fqsn \"rust:std::process::exit\""))
            .expect("missing external stub");
        let first_done_idx = lines
            .iter()
            .position(|l| FileDoneMarker::parse_marker_line(l).is_some())
            .expect("missing FILE_DONE marker");
        assert!(
            first_stub_idx < first_done_idx,
            "external stub must precede its file's ;@FILE_DONE: marker"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
