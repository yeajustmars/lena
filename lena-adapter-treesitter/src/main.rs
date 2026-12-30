// lena-adapter-treesitter/src/main.rs

#![deny(warnings)]
#![warn(clippy::all, clippy::pedantic)]

mod scope;

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::Instant,
};

use anyhow::{Context, Result};
use clap::Parser;
use rayon::prelude::*;
use tree_sitter::{Language, Parser as TsParser, Query, QueryCursor, StreamingIterator};

use lena_protocol::{
    emitter::{EdnValue, TransactionBuilder},
    id::{call_site_id, stable_entity_id},
    manifest::{AdapterManifest, ManifestFile, SeededSymbol, normalize_rel_path},
    schema::{
        ATTR_CALL_CALLEE, ATTR_CALL_CALLER, ATTR_ENTITY_LANGUAGE, ATTR_ENTITY_TYPE,
        ATTR_LOC_END_COL, ATTR_LOC_END_LINE, ATTR_LOC_FILE, ATTR_LOC_START_COL,
        ATTR_LOC_START_LINE, ATTR_PARENT_ENTITY, ATTR_SYMBOL_CONTAINER, ATTR_SYMBOL_EXTERNAL,
        ATTR_SYMBOL_FQSN, ATTR_SYMBOL_MODULE, ATTR_SYMBOL_NAME, TYPE_CALL_SITE, TYPE_MODULE,
    },
    sidecar::{
        AtomicPhaseTracker, DiagnosticEvent, FileDoneMarker, ProgressEvent, ProgressStatus,
        SidecarEmitter, resolve_thread_budget,
    },
    writer::{EdnWriter, WorkerEdnBuffer},
};

use scope::{Receiver, Scope, follows_imports};

const DEFAULT_PYTHON_SCM: &str = include_str!("queries/python.scm");
const DEFAULT_JAVASCRIPT_SCM: &str = include_str!("queries/javascript.scm");
const DEFAULT_TYPESCRIPT_SCM: &str = include_str!("queries/typescript.scm");
const DEFAULT_BASH_SCM: &str = include_str!("queries/bash.scm");
const DEFAULT_JAVA_SCM: &str = include_str!("queries/java.scm");
const DEFAULT_PHP_SCM: &str = include_str!("queries/php.scm");
const DEFAULT_RUBY_SCM: &str = include_str!("queries/ruby.scm");

#[derive(Parser, Debug)]
#[command(
    name = "lena-adapter-treesitter",
    version,
    about = "Universal Tree-sitter adapter for Lena"
)]
struct Args {
    /// The target directory or file to analyze
    #[arg(index = 1, default_value = ".")]
    target: PathBuf,

    /// The name of the language (e.g., 'python', 'javascript', 'java')
    #[arg(short, long)]
    lang: String,

    /// Optional: Path to a custom Tree-sitter query file (.scm)
    #[arg(short, long)]
    query: Option<PathBuf>,

    /// Worker thread budget for parallel parsing and emission (falls back to `LENA_THREADS` or host cores)
    #[arg(long)]
    threads: Option<usize>,

    /// Path to a pre-processing `AdapterManifest` JSON file
    #[arg(long)]
    manifest: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct SymbolTable {
    /// Maps raw symbol names (e.g., `"processPayment"`) to candidate FQSNs globally.
    pub global_symbols: HashMap<String, Vec<String>>,
    /// Every known FQSN.
    pub fqsns: HashSet<String>,
    /// FQSNs of methods and of functions that belong to an object.
    pub on_objects: HashSet<String>,
    /// Imports and exports by logical module, for languages that are resolved through them.
    pub scopes: HashMap<String, Scope>,
}

impl SymbolTable {
    fn insert_candidate(&mut self, name: String, fqsn: String, on_object: bool) {
        self.fqsns.insert(fqsn.clone());
        if on_object {
            self.on_objects.insert(fqsn.clone());
        }
        let entry = self.global_symbols.entry(name).or_default();
        if !entry.contains(&fqsn) {
            entry.push(fqsn);
        }
    }
}

pub struct ParsedFile {
    pub path: String,
    pub logical_module: String,
    pub source: String,
    pub tree: tree_sitter::Tree,
}

#[derive(Debug, Clone)]
struct ExtractedTsSymbol {
    name: String,
    entity_type: String,
    fqsn: String,
    container: Option<String>,
    /// Whether it is called on an object: a method, or a function assigned to a property.
    on_object: bool,
    start_byte: usize,
    end_byte: usize,
    start_line: i64,
    start_col: i64,
    end_line: i64,
    end_col: i64,
}

#[derive(Debug, Clone)]
struct ExtractedTsCall {
    target_name: String,
    receiver: Receiver,
    start_byte: usize,
    line: i64,
    col: i64,
}

/// Owned, `Send + Sync` single-pass Tree-sitter extraction result so `tree_sitter::Tree` and
/// raw source text can be dropped immediately after Pass 1.
#[derive(Debug, Clone)]
struct ExtractedTsFile {
    disk_path: String,
    rel_path: String,
    bytes: u64,
    logical_module: String,
    symbols: Vec<ExtractedTsSymbol>,
    calls: Vec<ExtractedTsCall>,
    scope: Option<Scope>,
}

#[must_use]
fn hash_id(input: &str) -> u64 {
    stable_entity_id(input)
}

fn derive_logical_module(rel_path: &str) -> String {
    let clean = rel_path.replace('\\', "/");
    let stripped = clean.trim_start_matches("./");
    let without_ext = Path::new(stripped)
        .with_extension("")
        .to_string_lossy()
        .replace('\\', "/");
    let trimmed = without_ext.trim_start_matches("./").to_string();
    if trimmed.is_empty() {
        stripped.to_string()
    } else {
        trimmed
    }
}

fn collect_ts_files(
    root: &Path,
    dir: &Path,
    extensions: &[&str],
    files: &mut Vec<ManifestFile>,
) -> io::Result<()> {
    if dir.is_dir() {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .collect();
        entries.sort();

        for path in entries {
            if path.is_dir() {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if name != "node_modules"
                    && name != ".git"
                    && name != ".lena"
                    && name != "venv"
                    && name != ".venv"
                    && name != "target"
                    && name != "vendor"
                {
                    collect_ts_files(root, &path, extensions, files)?;
                }
            } else if let Some(ext) = path.extension().and_then(|e| e.to_str())
                && extensions.contains(&ext)
            {
                let bytes = fs::metadata(&path).map_or(0, |m| m.len());
                files.push(ManifestFile {
                    path: path.to_string_lossy().to_string(),
                    rel_path: normalize_rel_path(root, &path),
                    bytes,
                    content_hash: String::new(),
                });
            }
        }
    } else if let Some(ext) = dir.extension().and_then(|e| e.to_str())
        && extensions.contains(&ext)
    {
        let bytes = fs::metadata(dir).map_or(0, |m| m.len());
        files.push(ManifestFile {
            path: dir.to_string_lossy().to_string(),
            rel_path: normalize_rel_path(root, dir),
            bytes,
            content_hash: String::new(),
        });
    }
    Ok(())
}

fn setup_parser(lang: &str) -> Result<(Language, &'static str, Vec<&'static str>, &'static str)> {
    let config = match lang {
        "python" => (
            Language::from(tree_sitter_python::LANGUAGE),
            DEFAULT_PYTHON_SCM,
            vec!["py"],
            "python",
        ),
        "javascript" | "js" => (
            Language::from(tree_sitter_javascript::LANGUAGE),
            DEFAULT_JAVASCRIPT_SCM,
            vec!["js", "jsx"],
            "javascript",
        ),
        "typescript" | "ts" => (
            Language::from(tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
            DEFAULT_TYPESCRIPT_SCM,
            vec!["ts", "tsx"],
            "typescript",
        ),
        "bash" | "sh" => (
            Language::from(tree_sitter_bash::LANGUAGE),
            DEFAULT_BASH_SCM,
            vec!["sh", "bash"],
            "bash",
        ),
        "java" => (
            Language::from(tree_sitter_java::LANGUAGE),
            DEFAULT_JAVA_SCM,
            vec!["java"],
            "java",
        ),
        "php" => (
            Language::from(tree_sitter_php::LANGUAGE_PHP),
            DEFAULT_PHP_SCM,
            vec!["php"],
            "php",
        ),
        "ruby" | "rb" => (
            Language::from(tree_sitter_ruby::LANGUAGE),
            DEFAULT_RUBY_SCM,
            vec!["rb"],
            "ruby",
        ),
        _ => anyhow::bail!("Unsupported language: {lang}"),
    };

    Ok(config)
}

fn find_enclosing_container(
    node: tree_sitter::Node<'_>,
    source_code: &str,
) -> Result<Option<String>, std::str::Utf8Error> {
    let mut current = node.parent();
    while let Some(ancestor) = current {
        if matches!(
            ancestor.kind(),
            "class_definition" | "class_declaration" | "class"
        ) {
            for i in 0..ancestor.child_count() {
                if let Some(child) = ancestor.child(i)
                    && matches!(
                        child.kind(),
                        "identifier" | "type_identifier" | "constant" | "name"
                    )
                {
                    return Ok(Some(child.utf8_text(source_code.as_bytes())?.to_string()));
                }
            }
            break;
        }
        current = ancestor.parent();
    }
    Ok(None)
}

/// Whether a definition belongs to an object without being in a class: `{ run() {} }` or
/// `app.run = function run() {}`.
fn is_called_on_object(definition: tree_sitter::Node<'_>) -> bool {
    match definition.kind() {
        "method_definition" => true,
        "function_expression" => definition
            .parent()
            .is_some_and(|p| matches!(p.kind(), "assignment_expression" | "pair")),
        _ => false,
    }
}

/// What a call is made on, from the name that is called.
fn receiver_of(
    callee: tree_sitter::Node<'_>,
    source_code: &str,
) -> Result<Receiver, std::str::Utf8Error> {
    let object = callee
        .parent()
        .filter(|p| p.kind() == "member_expression")
        .and_then(|p| p.child_by_field_name("object"));
    Ok(match object {
        None => Receiver::None,
        Some(o) if o.kind() == "this" => {
            Receiver::This(find_enclosing_container(callee, source_code)?)
        }
        Some(o) if o.kind() == "identifier" => {
            Receiver::Name(o.utf8_text(source_code.as_bytes())?.to_string())
        }
        Some(_) => Receiver::Other,
    })
}

#[allow(clippy::too_many_arguments)]
fn extract_ts_file_single_pass(
    tree: &tree_sitter::Tree,
    source_code: &str,
    ts_query: &Query,
    cursor: &mut QueryCursor,
    disk_path: String,
    rel_path: String,
    bytes: u64,
    logical_module: String,
    lang_tag: &str,
    emitter: Option<&SidecarEmitter>,
) -> Result<ExtractedTsFile> {
    let mut matches = cursor.matches(ts_query, tree.root_node(), source_code.as_bytes());
    let capture_names = ts_query.capture_names();

    let mut symbols = Vec::new();
    let mut calls = Vec::new();
    let mut seen_symbols: HashSet<(usize, usize, String)> = HashSet::new();
    let mut seen_calls: HashSet<(usize, String)> = HashSet::new();

    while let Some(m) = matches.next() {
        for capture in m.captures() {
            let capture_name = capture_names[capture.index as usize];

            if let Some(entity_type) = capture_name.strip_prefix("symbol.") {
                let name = match capture.node.utf8_text(source_code.as_bytes()) {
                    Ok(n) => n,
                    Err(e) => {
                        if let Some(em) = emitter {
                            let pos = capture.node.start_position();
                            em.emit_diag(&DiagnosticEvent::new(
                                "warn",
                                &rel_path,
                                i64::try_from(pos.row + 1).unwrap_or(1),
                                i64::try_from(pos.column + 1).unwrap_or(1),
                                "",
                                "EncodingError",
                                e.to_string(),
                            ));
                        }
                        continue;
                    }
                };

                let container = find_enclosing_container(capture.node, source_code)?;
                let fqsn = if let Some(ref c) = container {
                    format!("{lang_tag}:{logical_module}::{c}::{name}")
                } else {
                    format!("{lang_tag}:{logical_module}::{name}")
                };

                let parent_node = capture.node.parent().unwrap_or(capture.node);
                let on_object = container.is_some() || is_called_on_object(parent_node);
                let start_byte = parent_node.start_byte();
                let end_byte = parent_node.end_byte();

                if seen_symbols.insert((start_byte, end_byte, fqsn.clone())) {
                    let pos = capture.node.start_position();
                    let end = parent_node.end_position();
                    symbols.push(ExtractedTsSymbol {
                        name: name.to_string(),
                        entity_type: entity_type.to_string(),
                        fqsn,
                        container,
                        on_object,
                        start_byte,
                        end_byte,
                        start_line: i64::try_from(pos.row + 1).unwrap_or(1),
                        start_col: i64::try_from(pos.column + 1).unwrap_or(1),
                        end_line: i64::try_from(end.row + 1).unwrap_or(1),
                        end_col: i64::try_from(end.column + 1).unwrap_or(1),
                    });
                }
            } else if capture_name == "call.callee"
                && let Ok(target_name) = capture.node.utf8_text(source_code.as_bytes())
            {
                let start_byte = capture.node.start_byte();
                if seen_calls.insert((start_byte, target_name.to_string())) {
                    let pos = capture.node.start_position();
                    calls.push(ExtractedTsCall {
                        target_name: target_name.to_string(),
                        receiver: receiver_of(capture.node, source_code)?,
                        start_byte,
                        line: i64::try_from(pos.row + 1).unwrap_or(1),
                        col: i64::try_from(pos.column + 1).unwrap_or(1),
                    });
                }
            }
        }
    }

    let scope =
        follows_imports(lang_tag).then(|| Scope::read(tree.root_node(), source_code, &rel_path));

    Ok(ExtractedTsFile {
        disk_path,
        rel_path,
        bytes,
        logical_module,
        symbols,
        calls,
        scope,
    })
}

fn sanitize_atomic_target(raw: &str) -> &str {
    let mut atomic = raw;
    if let Some(idx) = atomic.rfind('/') {
        atomic = &atomic[idx + 1..];
    }
    if let Some(idx) = atomic.rfind("::") {
        atomic = &atomic[idx + 2..];
    }
    if let Some(idx) = atomic.rfind('.') {
        atomic = &atomic[idx + 1..];
    }
    atomic.trim_matches(|c: char| !c.is_alphanumeric() && c != '_')
}

/// Finds a definition by its name alone: the only one, or else the one in the same file.
fn resolve_by_name(
    target_name: &str,
    logical_module: &str,
    lang_tag: &str,
    table: &SymbolTable,
) -> (String, bool) {
    if let Some(candidates) = table.global_symbols.get(target_name) {
        if candidates.len() == 1 {
            return (candidates[0].clone(), false);
        }
        let local_prefix = format!("{lang_tag}:{logical_module}::");
        if let Some(local_match) = candidates.iter().find(|c| c.starts_with(&local_prefix)) {
            return (local_match.clone(), false);
        }
        return (format!("{lang_tag}:{logical_module}::{target_name}"), false);
    }
    (format!("{lang_tag}:external::{target_name}"), true)
}

fn emit_ts_calls_into(
    file: &ExtractedTsFile,
    lang_tag: &str,
    table: &SymbolTable,
    tx: &mut TransactionBuilder,
    out: &mut WorkerEdnBuffer,
    worker_emitted_externals: &mut HashSet<u64>,
) -> Result<(u64, u64)> {
    let mut intrinsic_facts = 0u64;
    let mut stub_facts = 0u64;

    for (idx, call) in file.calls.iter().enumerate() {
        let mut enclosing_fqsn: Option<&str> = None;
        let mut min_size = usize::MAX;

        for sym in &file.symbols {
            if sym.start_byte <= call.start_byte && call.start_byte <= sym.end_byte {
                let size = sym.end_byte - sym.start_byte;
                if size < min_size {
                    min_size = size;
                    enclosing_fqsn = Some(sym.fqsn.as_str());
                }
            }
        }

        let Some(caller_fqsn) = enclosing_fqsn else {
            continue;
        };

        let caller_id = hash_id(caller_fqsn);
        let (target_fqsn, is_external) = scope::resolve(
            &call.target_name,
            &call.receiver,
            &file.logical_module,
            lang_tag,
            table,
        );
        let target_id = hash_id(&target_fqsn);
        let ordinal = u64::try_from(idx).unwrap_or(0);
        let cs_id = call_site_id(
            &file.rel_path,
            call.line,
            call.col,
            ordinal,
            caller_fqsn,
            &target_fqsn,
        );

        if is_external && worker_emitted_externals.insert(target_id) {
            let atomic_target = sanitize_atomic_target(&call.target_name);
            if !atomic_target.is_empty() {
                tx.clear();
                tx.add(target_id, ATTR_SYMBOL_FQSN, EdnValue::String(&target_fqsn))?;
                tx.add(target_id, ATTR_SYMBOL_NAME, EdnValue::String(atomic_target))?;
                tx.add(target_id, ATTR_SYMBOL_MODULE, EdnValue::String("external"))?;
                tx.add(target_id, ATTR_SYMBOL_EXTERNAL, EdnValue::Bool(true))?;
                stub_facts += u64::try_from(tx.fact_count()).unwrap_or(0);
                tx.finish_into(out)?;
            }
        }

        tx.clear();
        tx.add(cs_id, ATTR_ENTITY_TYPE, EdnValue::Keyword(TYPE_CALL_SITE))?;
        tx.add(cs_id, ATTR_CALL_CALLER, EdnValue::Ref(caller_id))?;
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
    file: &ExtractedTsFile,
    lang_tag: &str,
    table: &SymbolTable,
    tx: &mut TransactionBuilder,
    out: &mut WorkerEdnBuffer,
    worker_emitted_externals: &mut HashSet<u64>,
    emit_file_done: bool,
) -> Result<u64> {
    let mut intrinsic_facts = 0u64;
    let lang_kw = format!(":lang/{lang_tag}");

    let mod_fqsn = format!("{lang_tag}:{}", file.logical_module);
    let mod_id = hash_id(&mod_fqsn);
    let atomic_mod_name = file
        .logical_module
        .rsplit('/')
        .next()
        .unwrap_or(&file.logical_module);

    tx.clear();
    tx.add(mod_id, ATTR_ENTITY_TYPE, EdnValue::Keyword(TYPE_MODULE))?;
    tx.add(mod_id, ATTR_ENTITY_LANGUAGE, EdnValue::Keyword(&lang_kw))?;
    tx.add(mod_id, ATTR_SYMBOL_FQSN, EdnValue::String(&mod_fqsn))?;
    tx.add(
        mod_id,
        ATTR_SYMBOL_MODULE,
        EdnValue::String(&file.logical_module),
    )?;
    tx.add(mod_id, ATTR_SYMBOL_NAME, EdnValue::String(atomic_mod_name))?;
    tx.add(mod_id, ATTR_LOC_FILE, EdnValue::String(&file.rel_path))?;
    intrinsic_facts += u64::try_from(tx.fact_count()).unwrap_or(0);
    tx.finish_into(out)?;

    for sym in &file.symbols {
        let sym_id = hash_id(&sym.fqsn);
        let type_kw = format!(":type/{}", sym.entity_type);

        tx.clear();
        tx.add(sym_id, ATTR_SYMBOL_FQSN, EdnValue::String(&sym.fqsn))?;
        tx.add(sym_id, ATTR_ENTITY_TYPE, EdnValue::Keyword(&type_kw))?;
        tx.add(sym_id, ATTR_ENTITY_LANGUAGE, EdnValue::Keyword(&lang_kw))?;
        tx.add(sym_id, ATTR_SYMBOL_NAME, EdnValue::String(&sym.name))?;
        tx.add(
            sym_id,
            ATTR_SYMBOL_MODULE,
            EdnValue::String(&file.logical_module),
        )?;
        tx.add(sym_id, ATTR_PARENT_ENTITY, EdnValue::Ref(mod_id))?;
        tx.add(sym_id, ATTR_LOC_FILE, EdnValue::String(&file.rel_path))?;
        tx.add(sym_id, ATTR_LOC_START_LINE, EdnValue::Int(sym.start_line))?;
        tx.add(sym_id, ATTR_LOC_START_COL, EdnValue::Int(sym.start_col))?;
        tx.add(sym_id, ATTR_LOC_END_LINE, EdnValue::Int(sym.end_line))?;
        tx.add(sym_id, ATTR_LOC_END_COL, EdnValue::Int(sym.end_col))?;

        if let Some(ref container) = sym.container {
            tx.add(sym_id, ATTR_SYMBOL_CONTAINER, EdnValue::String(container))?;
        }

        intrinsic_facts += u64::try_from(tx.fact_count()).unwrap_or(0);
        tx.finish_into(out)?;
    }

    let (call_intrinsic, stub_facts) =
        emit_ts_calls_into(file, lang_tag, table, tx, out, worker_emitted_externals)?;
    intrinsic_facts += call_intrinsic;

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

/// Discovers symbols within the parsed AST and populates the global symbol table.
///
/// # Errors
/// Returns an error if a matched node's content cannot be decoded as UTF-8.
pub fn discover_symbols(
    tree: &tree_sitter::Tree,
    source_code: &str,
    ts_query: &Query,
    logical_module: &str,
    lang_tag: &str,
    table: &mut SymbolTable,
) -> Result<()> {
    let mut cursor = QueryCursor::new();
    let extracted = extract_ts_file_single_pass(
        tree,
        source_code,
        ts_query,
        &mut cursor,
        logical_module.to_string(),
        logical_module.to_string(),
        u64::try_from(source_code.len()).unwrap_or(0),
        logical_module.to_string(),
        lang_tag,
        None,
    )?;

    for sym in extracted.symbols {
        table.insert_candidate(sym.name, sym.fqsn, sym.on_object);
    }
    if let Some(scope) = extracted.scope {
        table.scopes.insert(extracted.logical_module, scope);
    }
    Ok(())
}

/// Emits ND-EDN facts for the symbols and call sites discovered in the parsed file.
///
/// # Errors
/// Returns an error if UTF-8 decoding or ND-EDN emission fails.
pub fn emit_facts(
    tree: &tree_sitter::Tree,
    source_code: &str,
    ts_query: &Query,
    file_path: &str,
    logical_module: &str,
    lang_tag: &str,
    table: &SymbolTable,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut cursor = QueryCursor::new();
    let extracted = extract_ts_file_single_pass(
        tree,
        source_code,
        ts_query,
        &mut cursor,
        file_path.to_string(),
        file_path.to_string(),
        u64::try_from(source_code.len()).unwrap_or(0),
        logical_module.to_string(),
        lang_tag,
        None,
    )?;

    let sink = VecCaptureSink::default();
    let writer = EdnWriter::with_sink(sink.clone(), 16 * 1024, 16 * 1024, 4);
    {
        let mut worker = writer.worker_buffer();
        let mut tx = TransactionBuilder::with_capacity(2048);
        let mut emitted_externals = HashSet::new();
        emit_extracted_file_into(
            &extracted,
            lang_tag,
            table,
            &mut tx,
            &mut worker,
            &mut emitted_externals,
            false,
        )?;
        worker.flush()?;
    }
    writer.finish()?;

    let mut facts: Vec<String> = sink.contents().lines().map(ToString::to_string).collect();
    facts.sort();
    facts.dedup();
    Ok(facts)
}

/// Extracts all symbols and call site facts from a single source file.
///
/// # Errors
/// Returns an error if language setup, parsing, query compilation, or extraction fails.
pub fn extract_facts(
    language: &Language,
    source_code: &str,
    query_source: &str,
    file_path: &str,
    logical_module: &str,
    lang_tag: &str,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut parser = TsParser::new();
    parser.set_language(language)?;

    let tree = parser
        .parse(source_code, None)
        .ok_or("Failed to parse source code")?;
    let ts_query = Query::new(language, query_source)?;

    let mut table = SymbolTable::default();
    discover_symbols(
        &tree,
        source_code,
        &ts_query,
        logical_module,
        lang_tag,
        &mut table,
    )?;
    emit_facts(
        &tree,
        source_code,
        &ts_query,
        file_path,
        logical_module,
        lang_tag,
        &table,
    )
}

fn parse_ts_files_parallel(
    pool: &rayon::ThreadPool,
    files: &[ManifestFile],
    language: &Language,
    ts_query: &Query,
    lang_tag: &str,
    emitter: &SidecarEmitter,
    parse_tracker: &AtomicPhaseTracker<'_>,
) -> Vec<ExtractedTsFile> {
    pool.install(|| {
        files
            .par_iter()
            .map_init(
                || {
                    let mut parser = TsParser::new();
                    let lang_ok = parser.set_language(language).is_ok();
                    (parser, QueryCursor::new(), lang_ok)
                },
                |(parser, cursor, lang_ok), mf| {
                    if !*lang_ok {
                        emitter.emit_diag(&DiagnosticEvent::new(
                            "error",
                            &mf.rel_path,
                            1,
                            1,
                            "",
                            "ParserInitError",
                            "Failed to configure Tree-sitter language",
                        ));
                        parse_tracker.record_failure(Some(&mf.rel_path), mf.bytes);
                        return None;
                    }

                    let source_code = match fs::read_to_string(&mf.path) {
                        Ok(s) => s,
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

                    let Some(tree) = parser.parse(&source_code, None) else {
                        emitter.emit_diag(&DiagnosticEvent::new(
                            "error",
                            &mf.rel_path,
                            1,
                            1,
                            "",
                            "ParseError",
                            "Tree-sitter parser returned no syntax tree",
                        ));
                        parse_tracker.record_failure(Some(&mf.rel_path), mf.bytes);
                        return None;
                    };

                    let logical_module = derive_logical_module(&mf.rel_path);
                    match extract_ts_file_single_pass(
                        &tree,
                        &source_code,
                        ts_query,
                        cursor,
                        mf.path.clone(),
                        mf.rel_path.clone(),
                        mf.bytes,
                        logical_module,
                        lang_tag,
                        Some(emitter),
                    ) {
                        Ok(extracted) => {
                            parse_tracker.record_file(Some(&mf.rel_path), mf.bytes, 0);
                            Some(extracted)
                        }
                        Err(e) => {
                            emitter.emit_diag(&DiagnosticEvent::new(
                                "error",
                                &mf.rel_path,
                                1,
                                1,
                                "",
                                "ExtractError",
                                e.to_string(),
                            ));
                            parse_tracker.record_failure(Some(&mf.rel_path), mf.bytes);
                            None
                        }
                    }
                },
            )
            .flatten()
            .collect()
    })
}

fn emit_ts_files_parallel(
    pool: &rayon::ThreadPool,
    extracted_files: &[ExtractedTsFile],
    lang_tag: &str,
    table: &SymbolTable,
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
                lang_tag,
                table,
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

#[allow(clippy::too_many_arguments)]
fn run_pipeline_with_io(
    files: &[ManifestFile],
    seeded_symbols: &[SeededSymbol],
    skipped_unchanged: u64,
    discover_ms: u64,
    language: &Language,
    ts_query: &Query,
    lang_tag: &str,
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
    let extracted_files = parse_ts_files_parallel(
        &pool,
        files,
        language,
        ts_query,
        lang_tag,
        emitter,
        &parse_tracker,
    );
    let parse_ms = u64::try_from(parse_start.elapsed().as_millis()).unwrap_or(u64::MAX);

    let mut table = SymbolTable::default();
    let lang_prefix = format!("{lang_tag}:");
    for sym in seeded_symbols {
        if sym.fqsn.starts_with(&lang_prefix) && !sym.name.is_empty() {
            // Between its module and its name, a method has its class.
            let plain = format!("{lang_prefix}{}::{}", sym.module, sym.name);
            table.insert_candidate(sym.name.clone(), sym.fqsn.clone(), sym.fqsn != plain);
        }
    }
    for file in &extracted_files {
        if let Some(scope) = &file.scope {
            table
                .scopes
                .insert(file.logical_module.clone(), scope.clone());
        }
        for sym in &file.symbols {
            table.insert_candidate(sym.name.clone(), sym.fqsn.clone(), sym.on_object);
        }
    }

    let emit_tracker = AtomicPhaseTracker::new(
        emitter,
        ProgressStatus::Emitting,
        u64::try_from(extracted_files.len()).unwrap_or(0),
        extracted_files.iter().map(|f| f.bytes).sum(),
    );
    let emit_start = Instant::now();
    let emit_res = emit_ts_files_parallel(
        &pool,
        &extracted_files,
        lang_tag,
        &table,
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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let threads = resolve_thread_budget(args.threads);
    let (language, query_default, extensions, lang_tag) = setup_parser(&args.lang)?;

    let query_source = if let Some(custom_query_path) = args.query {
        fs::read_to_string(custom_query_path)?
    } else {
        query_default.to_string()
    };
    let ts_query = Query::new(&language, &query_source)?;

    let emitter = SidecarEmitter::stderr();
    let discover_start = Instant::now();
    let (files, seeded_symbols, skipped_unchanged) = if let Some(ref manifest_path) = args.manifest
    {
        let manifest = AdapterManifest::read_from_path(manifest_path)?;
        let skipped = u64::try_from(manifest.skipped_unchanged_files).unwrap_or(0);
        (manifest.files, manifest.seeded_symbols, skipped)
    } else {
        emitter.emit_progress(ProgressEvent::discovering());
        let root = if args.target.is_file() {
            args.target.parent().unwrap_or_else(|| Path::new("."))
        } else {
            &args.target
        };
        let mut discovered = Vec::new();
        collect_ts_files(root, &args.target, &extensions, &mut discovered)?;
        (discovered, Vec::new(), 0)
    };
    let discover_ms = u64::try_from(discover_start.elapsed().as_millis()).unwrap_or(u64::MAX);

    let writer = EdnWriter::stdout();
    run_pipeline_with_io(
        &files,
        &seeded_symbols,
        skipped_unchanged,
        discover_ms,
        &language,
        &ts_query,
        lang_tag,
        threads,
        &emitter,
        writer,
    )?;

    Ok(())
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
            "lena-ts-adapter-test-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // Reusable fixture runner
    fn run_ts_fixture(
        lang: &tree_sitter::Language,
        source: &str,
        query: &str,
        path: &str,
        module: &str,
        tag: &str,
    ) -> Vec<String> {
        extract_facts(lang, source, query, path, module, tag).expect("Failed to extract facts")
    }

    #[test]
    fn test_python_symbol_captures() {
        let source = include_str!("../tests/fixtures/python/edge_cases.py");
        let facts = run_ts_fixture(
            &Language::from(tree_sitter_python::LANGUAGE),
            source,
            DEFAULT_PYTHON_SCM,
            "src/edge_cases.py",
            "edge_cases",
            "python",
        );
        let output = facts.join("\n");
        assert!(output.contains(":symbol/fqsn \"python:edge_cases::func_a\""));
        assert!(output.contains(":symbol/container \"MyClass\""));
        assert!(output.contains(":type/call-site"));
    }

    #[test]
    fn test_javascript_symbol_captures() {
        let source = include_str!("../tests/fixtures/javascript/edge_cases.js");
        let facts = run_ts_fixture(
            &Language::from(tree_sitter_javascript::LANGUAGE),
            source,
            DEFAULT_JAVASCRIPT_SCM,
            "src/edge_cases.js",
            "edge_cases",
            "javascript",
        );
        let output = facts.join("\n");
        assert!(output.contains(":symbol/fqsn \"javascript:edge_cases::js_func\""));
    }

    #[test]
    fn test_typescript_symbol_captures() {
        let source = include_str!("../tests/fixtures/typescript/edge_cases.ts");
        let facts = run_ts_fixture(
            &Language::from(tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
            source,
            DEFAULT_TYPESCRIPT_SCM,
            "src/edge_cases.ts",
            "edge_cases",
            "typescript",
        );
        let output = facts.join("\n");
        assert!(output.contains(":symbol/fqsn \"typescript:edge_cases::ApiClient::fetchData\""));
        assert!(output.contains(":symbol/fqsn \"typescript:edge_cases::standalone\""));
        assert!(output.contains(":type/call-site"));
    }

    #[test]
    fn test_java_symbol_captures() {
        let source = include_str!("../tests/fixtures/java/EdgeCases.java");
        let facts = run_ts_fixture(
            &Language::from(tree_sitter_java::LANGUAGE),
            source,
            DEFAULT_JAVA_SCM,
            "src/EdgeCases.java",
            "EdgeCases",
            "java",
        );
        let output = facts.join("\n");
        assert!(output.contains(":symbol/fqsn \"java:EdgeCases::EdgeCases::runProcess\""));
        assert!(output.contains(":type/call-site"));
    }

    #[test]
    fn test_php_symbol_captures() {
        let source = include_str!("../tests/fixtures/php/edge_cases.php");
        let facts = run_ts_fixture(
            &Language::from(tree_sitter_php::LANGUAGE_PHP),
            source,
            DEFAULT_PHP_SCM,
            "src/edge_cases.php",
            "edge_cases",
            "php",
        );
        let output = facts.join("\n");
        assert!(output.contains(":symbol/fqsn \"php:edge_cases::Processor::handle\""));
        assert!(output.contains(":type/call-site"));
    }

    #[test]
    fn test_ruby_symbol_captures() {
        let source = include_str!("../tests/fixtures/ruby/edge_cases.rb");
        let facts = run_ts_fixture(
            &Language::from(tree_sitter_ruby::LANGUAGE),
            source,
            DEFAULT_RUBY_SCM,
            "src/edge_cases.rb",
            "edge_cases",
            "ruby",
        );
        let output = facts.join("\n");
        assert!(output.contains(":symbol/fqsn \"ruby:edge_cases::Worker::perform\""));
        assert!(output.contains(":type/call-site"));
    }

    #[test]
    fn test_bash_symbol_captures() {
        let source = include_str!("../tests/fixtures/bash/edge_cases.sh");
        let facts = run_ts_fixture(
            &Language::from(tree_sitter_bash::LANGUAGE),
            source,
            DEFAULT_BASH_SCM,
            "src/edge_cases.sh",
            "edge_cases",
            "bash",
        );
        let output = facts.join("\n");
        assert!(output.contains(":symbol/fqsn \"bash:edge_cases::deploy_server\""));
        assert!(output.contains(":type/call-site"));
    }

    #[test]
    fn test_definitions_record_where_they_end() {
        let source = "function one() {}\n\nconst two = () => {\n  one();\n};\n";
        let facts = run_ts_fixture(
            &Language::from(tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
            source,
            DEFAULT_TYPESCRIPT_SCM,
            "src/ends.ts",
            "ends",
            "typescript",
        );
        let ends_at = |name: &str, line: i64, col: i64| {
            let fqsn = format!(":symbol/fqsn \"typescript:ends::{name}\"");
            let tx = facts.iter().find(|f| f.contains(&fqsn)).unwrap();
            assert!(tx.contains(&format!(":location/end-line {line}]")), "{tx}");
            assert!(tx.contains(&format!(":location/end-col {col}]")), "{tx}");
        };
        ends_at("one", 1, 18);
        ends_at("two", 5, 2);
    }

    // Helper for loading file-based fixtures
    fn run_file_fixture(
        lang: &tree_sitter::Language,
        rel_path: &str,
        query: &str,
        lang_tag: &str,
    ) -> Vec<String> {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel_path);
        if !path.exists() {
            return Vec::new();
        }
        let source = std::fs::read_to_string(&path).unwrap();
        let logical_module = path.file_stem().unwrap().to_string_lossy().to_string();
        extract_facts(
            lang,
            &source,
            query,
            &path.to_string_lossy(),
            &logical_module,
            lang_tag,
        )
        .expect("Failed to extract facts")
    }

    #[test]
    fn test_typescript_nestjs_real_world() {
        let facts = run_file_fixture(
            &Language::from(tree_sitter_typescript::LANGUAGE_TYPESCRIPT),
            "tests/fixtures/typescript/nestjs/packages/nest-router/router-explorer.ts",
            DEFAULT_TYPESCRIPT_SCM,
            "typescript",
        );
        if facts.is_empty() {
            return;
        }
        let output = facts.join("\n");

        assert!(
            facts.len() > 100,
            "Should extract many facts from NestJS router"
        );
        assert!(
            output.contains(":symbol/fqsn \"typescript:router-explorer::RouterExplorer::explore\"")
        );
        assert!(output.contains(":type/call-site"));
    }

    #[test]
    fn test_java_spring_real_world() {
        let facts = run_file_fixture(
            &Language::from(tree_sitter_java::LANGUAGE),
            "tests/fixtures/java/spring-framework/spring-webmvc/src/main/java/org/springframework/web/servlet/DispatcherServlet.java",
            DEFAULT_JAVA_SCM,
            "java",
        );
        if facts.is_empty() {
            return;
        }
        let output = facts.join("\n");

        assert!(
            facts.len() > 100,
            "Should extract hundreds of facts from DispatcherServlet"
        );
        assert!(
            output
                .contains(":symbol/fqsn \"java:DispatcherServlet::DispatcherServlet::doDispatch\"")
        );
        assert!(output.contains(":type/call-site"));
    }

    #[test]
    fn test_php_laravel_real_world() {
        let facts = run_file_fixture(
            &Language::from(tree_sitter_php::LANGUAGE_PHP),
            "tests/fixtures/php/laravel/illuminate/routing/Route.php",
            DEFAULT_PHP_SCM,
            "php",
        );
        if facts.is_empty() {
            return;
        }
        let output = facts.join("\n");

        assert!(facts.len() > 100, "Should extract facts from Laravel Route");
        assert!(output.contains(":symbol/fqsn \"php:Route::Route::run\""));
        assert!(output.contains(":type/call-site"));
    }

    #[test]
    fn test_ruby_sinatra_real_world() {
        let facts = run_file_fixture(
            &Language::from(tree_sitter_ruby::LANGUAGE),
            "tests/fixtures/ruby/sinatra/lib/sinatra/base.rb",
            DEFAULT_RUBY_SCM,
            "ruby",
        );
        if facts.is_empty() {
            return;
        }
        let output = facts.join("\n");

        assert!(
            facts.len() > 1000,
            "Should extract massive graph from Sinatra base"
        );
        assert!(output.contains(":symbol/fqsn \"ruby:base::Base::call\""));
        assert!(output.contains(":type/call-site"));
    }

    #[test]
    fn test_bash_nvm_real_world() {
        let facts = run_file_fixture(
            &Language::from(tree_sitter_bash::LANGUAGE),
            "tests/fixtures/bash/nvm/nvm.sh",
            DEFAULT_BASH_SCM,
            "bash",
        );
        if facts.is_empty() {
            return;
        }
        let output = facts.join("\n");

        assert!(facts.len() > 200, "Should extract facts from NVM");
        assert!(output.contains(":symbol/fqsn \"bash:nvm::nvm_echo\""));
        assert!(output.contains(":type/call-site"));
    }

    #[test]
    fn test_treesitter_language_keyword_and_call_site_omits_fqsn() {
        let source = "def alpha():\n    external_lib_call()\n";
        let facts = run_ts_fixture(
            &Language::from(tree_sitter_python::LANGUAGE),
            source,
            DEFAULT_PYTHON_SCM,
            "pkg/alpha.py",
            "pkg/alpha",
            "python",
        );

        let joined = facts.join("\n");
        // `:entity/language` MUST be an unquoted keyword `:lang/python`, never a quoted string
        assert!(joined.contains(":entity/language :lang/python"));
        assert!(!joined.contains(":entity/language \":lang/python\""));

        // Call-site entities MUST NOT carry `:symbol/fqsn`
        let call_site_lines: Vec<&String> = facts
            .iter()
            .filter(|line| line.contains(":type/call-site"))
            .collect();
        assert_eq!(call_site_lines.len(), 1);
        for line in call_site_lines {
            assert!(
                !line.contains(":symbol/fqsn"),
                "call-site must not emit :symbol/fqsn: {line}"
            );
            assert!(line.contains(":location/start-line 2"));
        }
    }

    #[test]
    fn test_treesitter_parallel_determinism_seeded_symbols_and_causal_ordering() {
        let dir = make_temp_dir("parallel");
        fs::create_dir_all(dir.join("pkg")).unwrap();

        let mut files = Vec::new();
        for i in 0..8usize {
            let rel = format!("pkg/worker_{i}.py");
            let full = dir.join(&rel);
            let body = format!(
                "def run_{i}():\n\
                 \tseeded_helper()\n\
                 \tprint({i})\n"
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
            fqsn: "python:pkg/common::seeded_helper".to_string(),
            name: "seeded_helper".to_string(),
            module: "pkg/common".to_string(),
        }];

        let language = Language::from(tree_sitter_python::LANGUAGE);
        let ts_query = Query::new(&language, DEFAULT_PYTHON_SCM).unwrap();

        let run_once = |threads: usize| -> String {
            let stdout_sink = VecCaptureSink::default();
            let stderr_sink = VecCaptureSink::default();
            let emitter = SidecarEmitter::with_sink(stderr_sink);
            let writer = EdnWriter::with_sink(stdout_sink.clone(), 4096, 256, 16);
            run_pipeline_with_io(
                &files, &seeded, 5, 2, &language, &ts_query, "python", threads, &emitter, writer,
            )
            .unwrap();
            stdout_sink.contents()
        };

        let out_1 = run_once(1);
        let out_4 = run_once(4);

        // Seeded helper resolved internally (no external stub for `seeded_helper`), while `print`
        // emits an external stub
        assert!(!out_4.contains(":symbol/fqsn \"python:external::seeded_helper\""));
        assert!(out_4.contains(":symbol/fqsn \"python:external::print\""));

        // Module paths derived from `rel_path`, not absolute disk path
        assert!(out_4.contains(":symbol/module \"pkg/worker_0\""));

        let set_1: BTreeSet<&str> = out_1.lines().collect();
        let set_4: BTreeSet<&str> = out_4.lines().collect();
        assert_eq!(set_1, set_4);

        // Causal ordering: external stub for `print` appears before the first `;@FILE_DONE:` marker
        let lines: Vec<&str> = out_4.lines().collect();
        let first_stub_idx = lines
            .iter()
            .position(|l| l.contains(":symbol/fqsn \"python:external::print\""))
            .expect("missing external stub");
        let first_done_idx = lines
            .iter()
            .position(|l| FileDoneMarker::parse_marker_line(l).is_some())
            .expect("missing FILE_DONE marker");
        assert!(first_stub_idx < first_done_idx);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Runs the whole pipeline on a project and returns its calls as `caller > callee`,
    /// without the language. Unknown callees are `external::name`.
    fn calls_between(lang: &str, sources: &[(&str, &str)], seeded: &[SeededSymbol]) -> Vec<String> {
        let dir = make_temp_dir("calls");
        let files: Vec<ManifestFile> = sources
            .iter()
            .map(|(rel, body)| {
                let full = dir.join(rel);
                fs::create_dir_all(full.parent().unwrap()).unwrap();
                fs::write(&full, body).unwrap();
                ManifestFile {
                    path: full.to_string_lossy().to_string(),
                    rel_path: (*rel).to_string(),
                    bytes: u64::try_from(body.len()).unwrap(),
                    content_hash: String::new(),
                }
            })
            .collect();
        let (language, query, _, tag) = setup_parser(lang).unwrap();
        let ts_query = Query::new(&language, query).unwrap();
        let sink = VecCaptureSink::default();
        run_pipeline_with_io(
            &files,
            seeded,
            0,
            0,
            &language,
            &ts_query,
            tag,
            2,
            &SidecarEmitter::with_sink(VecCaptureSink::default()),
            EdnWriter::with_sink(sink.clone(), 4096, 256, 16),
        )
        .unwrap();
        let _ = fs::remove_dir_all(&dir);

        let out = sink.contents();
        let quoted = |line: &str, attr: &str| -> Option<String> {
            let rest = line.split(&format!("{attr} \"")).nth(1)?;
            Some(rest.split('"').next()?.to_string())
        };
        let mut names: HashMap<u64, String> = seeded
            .iter()
            .map(|s| (hash_id(&s.fqsn), s.fqsn.clone()))
            .collect();
        for line in out.lines() {
            if let Some(fqsn) = quoted(line, ":symbol/fqsn") {
                names.insert(hash_id(&fqsn), fqsn);
            }
        }
        let end = |line: &str, attr: &str| -> String {
            let rest = line.split(&format!("{attr} ")).nth(1).unwrap();
            let digits: String = rest
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(char::is_ascii_digit)
                .collect();
            let name = names.get(&digits.parse().unwrap());
            name.map_or("nowhere".to_string(), |n| {
                n.trim_start_matches(&format!("{tag}:")).to_string()
            })
        };
        let mut calls: Vec<String> = out
            .lines()
            .filter(|l| l.contains(":type/call-site"))
            .map(|l| format!("{} > {}", end(l, ":call/caller"), end(l, ":call/callee")))
            .collect();
        calls.sort();
        calls.dedup();
        calls
    }

    #[test]
    fn an_imported_name_is_the_one_from_that_file() {
        let calls = calls_between(
            "typescript",
            &[
                (
                    "src/api.ts",
                    "export const get = () => 1;\nexport function list() {}\n",
                ),
                (
                    "server/places.ts",
                    "export function get() {}\nexport function list() {}\n",
                ),
                (
                    "src/main.ts",
                    "import { get, list as all } from \"./api.ts\";\n\
                     import * as places from '../server/places';\n\
                     function run() { get(); all(); places.get(); places.nope(); }\n",
                ),
            ],
            &[],
        );
        assert_eq!(
            calls,
            [
                "src/main::run > external::nope",
                "src/main::run > server/places::get",
                "src/main::run > src/api::get",
                "src/main::run > src/api::list",
            ]
        );
    }

    #[test]
    fn a_call_on_an_object_is_never_a_plain_function() {
        let calls = calls_between(
            "typescript",
            &[
                (
                    "a.ts",
                    "export function add() {}\nexport class Cart { total() {} }\n",
                ),
                (
                    "b.ts",
                    "import { x } from './c';\n\
                     function run(set) { set.add(1); set.total(); }\n\
                     function call(add) { add(); }\n",
                ),
            ],
            &[],
        );
        assert_eq!(
            calls,
            [
                "b::call > external::add",
                "b::run > a::Cart::total",
                "b::run > external::add",
            ]
        );
    }

    #[test]
    fn methods_are_found_through_this_and_through_their_class() {
        let calls = calls_between(
            "typescript",
            &[
                (
                    "a.ts",
                    "export class A { run() { this.go(); } go() {} static make() {} }\n",
                ),
                (
                    "b.ts",
                    "import { A as First } from './a';\n\
                     class B { run() { this.go(); First.make(); B.make(); } go() {} static make() {} }\n",
                ),
            ],
            &[],
        );
        assert_eq!(
            calls,
            [
                "a::A::run > a::A::go",
                "b::B::run > a::A::make",
                "b::B::run > b::B::go",
                "b::B::run > b::B::make",
            ]
        );
    }

    #[test]
    fn exports_are_followed_to_where_the_function_is() {
        let calls = calls_between(
            "typescript",
            &[
                (
                    "lib/one.ts",
                    "function first() {}\nexport { first as one };\n",
                ),
                (
                    "lib/two.ts",
                    "export default function second() {}\nexport function same() {}\n",
                ),
                (
                    "lib/three.ts",
                    "const third = () => 3;\nexport default third;\n",
                ),
                (
                    "lib/index.ts",
                    "import three from './three';\n\
                     export { one } from './one';\n\
                     export * from './two';\n\
                     export { default as two } from './two';\n\
                     export { three };\n\
                     export * from './index';\n",
                ),
                ("other.ts", "export function same() {}\n"),
                (
                    "main.ts",
                    "import { one, two, three, same, gone } from './lib';\n\
                     import other from './lib/two.js';\n\
                     function run() { one(); two(); three(); same(); gone(); }\n\
                     function direct() { other(); }\n",
                ),
            ],
            &[],
        );
        assert_eq!(
            calls,
            [
                "main::direct > lib/two::second",
                "main::run > external::gone",
                "main::run > lib/one::first",
                "main::run > lib/three::third",
                "main::run > lib/two::same",
                "main::run > lib/two::second",
            ]
        );
    }

    #[test]
    fn a_package_may_be_another_name_for_a_file_so_its_calls_are_guessed() {
        let calls = calls_between(
            "typescript",
            &[
                (
                    "src/api.ts",
                    "export function get() {}\nexport function readFile() {}\n",
                ),
                (
                    "src/main.ts",
                    "import { get } from '@/api';\nimport * as api from '@/api';\n\
                     import { useState } from 'react';\nimport { readFile } from 'node:fs';\n\
                     function run() { get(); useState(); readFile(); }\n\
                     function all() { api.get(); }\n",
                ),
            ],
            &[],
        );
        assert_eq!(
            calls,
            [
                "src/main::all > src/api::get",
                "src/main::run > external::readFile",
                "src/main::run > external::useState",
                "src/main::run > src/api::get",
            ]
        );
    }

    #[test]
    fn scripts_without_imports_share_their_names() {
        let calls = calls_between(
            "javascript",
            &[
                (
                    "a.js",
                    "function helper() {}\nmodule.exports = { helper };\n",
                ),
                (
                    "b.js",
                    "const a = require('./a');\nfunction run() { helper(); a.helper(); }\n",
                ),
            ],
            &[],
        );
        assert_eq!(calls, ["b::run > a::helper"]);
    }

    #[test]
    fn functions_in_objects_are_called_on_objects() {
        let calls = calls_between(
            "javascript",
            &[
                (
                    "a.js",
                    "export const api = { load() {} };\napi.save = function save() {};\n",
                ),
                (
                    "b.js",
                    "import { api } from './a.js';\nfunction run() { api.load(); api.save(); }\n",
                ),
            ],
            &[],
        );
        assert_eq!(calls, ["b::run > a::load", "b::run > a::save"]);
    }

    #[test]
    fn imports_reach_files_that_did_not_change() {
        let symbol = |module: &str, name: &str| SeededSymbol {
            fqsn: format!("typescript:{module}::{name}"),
            name: name.to_string(),
            module: module.to_string(),
        };
        let calls = calls_between(
            "typescript",
            &[(
                "src/main.ts",
                "import { get } from './api';\nimport { put } from './lib';\n\
                 function run() { get(); put(); }\n",
            )],
            &[
                symbol("src/api", "get"),
                symbol("server/places", "get"),
                symbol("src/lib/index", "put"),
                symbol("server/places", "put"),
            ],
        );
        assert_eq!(
            calls,
            [
                "src/main::run > src/api::get",
                "src/main::run > src/lib/index::put",
            ]
        );
    }

    #[test]
    fn other_languages_still_go_by_name() {
        let calls = calls_between(
            "python",
            &[
                ("a.py", "def add():\n    pass\n"),
                (
                    "b.py",
                    "from a import add\ndef run(x):\n    add()\n    x.add()\n",
                ),
            ],
            &[],
        );
        assert_eq!(calls, ["b::run > a::add"]);
    }
}
