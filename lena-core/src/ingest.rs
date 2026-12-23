// lena-core/src/ingest.rs

//! Pipelined Chunked ND-EDN Streaming Ingestion Engine with Shared `GraphSymbolRegistry`
//! Deduplication, External-to-Internal Promotion, and Causal `;@FILE_DONE:` Checkpointing.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use lena_protocol::id::{Fnv1a128Hasher, is_local_id};
use lena_protocol::sidecar::{FILE_DONE_PREFIX, FileDoneMarker};
use lena_protocol::validate::{FactValidator, ValidationFact};
use mesodb_core::{edn::parse_transaction, schema::ValueType, transactor::Fact, types::Value};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tracing::{debug, error, warn};

use crate::db::LenaDb;
use crate::registry::{GraphSymbolRegistry, SymbolResolution};
use crate::schema;

/// Maximum concrete facts buffered per transaction / Flight `do_put` chunk.
pub const MAX_CHUNK_FACTS: usize = 10_000;

/// Target estimated wire payload cap per chunk (~6 MiB, well under MesoDB's 32 MiB limit).
pub const MAX_CHUNK_BYTES: usize = 6 * 1024 * 1024;

/// Async `stdout` reader buffer capacity (256 KiB).
const READER_BUF_CAPACITY: usize = 256 * 1024;

/// Bounded producer/consumer channel depth decoupling ND-EDN parsing from `MesoDB` commits.
const PIPELINE_CHANNEL_CAPACITY: usize = 3;

/// Conservative per-fact Arrow framing overhead across the 24-column wire schema.
const WIRE_FACT_OVERHEAD_BYTES: usize = 80;

type FactFingerprint = (u64, u64);

/// Callback invoked **only after** `MesoDB` durably commits the transaction chunk containing the
/// facts preceding each [`FileDoneMarker`].
pub type FileCommitCallback = Arc<dyn Fn(&[FileDoneMarker]) + Send + Sync>;

#[derive(Error, Debug)]
pub enum IngestError {
    #[error("I/O error during ingestion: {0}")]
    Io(#[from] std::io::Error),
    #[error("Database transaction error: {0}")]
    Database(String),
}

/// Telemetry returned by [`ingest_stream_with_options`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngestStats {
    pub facts_ingested: usize,
    pub lines_processed: usize,
    pub files_committed: usize,
    pub promotions_applied: usize,
    pub parse_errors: usize,
    pub validation_errors: usize,
    pub chunks_committed: usize,
    pub failed_chunks: usize,
    pub ingest_duration_ms: u64,
}

/// Configuration options for [`ingest_stream_with_options`].
#[derive(Clone)]
pub struct IngestOptions {
    pub allow_incomplete_facts: bool,
    pub dry_run: bool,
    pub max_chunk_facts: usize,
    pub max_chunk_bytes: usize,
    pub registry: Option<Arc<GraphSymbolRegistry>>,
    pub on_files_committed: Option<FileCommitCallback>,
}

impl Default for IngestOptions {
    fn default() -> Self {
        Self {
            allow_incomplete_facts: false,
            dry_run: false,
            max_chunk_facts: MAX_CHUNK_FACTS,
            max_chunk_bytes: MAX_CHUNK_BYTES,
            registry: None,
            on_files_committed: None,
        }
    }
}

impl IngestOptions {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn with_allow_incomplete_facts(mut self, allow: bool) -> Self {
        self.allow_incomplete_facts = allow;
        self
    }

    #[must_use]
    pub const fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    #[must_use]
    pub fn with_chunk_limits(mut self, max_facts: usize, max_bytes: usize) -> Self {
        self.max_chunk_facts = max_facts.max(1);
        self.max_chunk_bytes = max_bytes.max(1);
        self
    }

    #[must_use]
    pub fn with_registry(mut self, registry: Arc<GraphSymbolRegistry>) -> Self {
        self.registry = Some(registry);
        self
    }

    #[must_use]
    pub fn with_on_files_committed(mut self, callback: FileCommitCallback) -> Self {
        self.on_files_committed = Some(callback);
        self
    }
}

/// Maintains per-stream temporary/colliding `EntityId` remappings backed by a shared
/// [`GraphSymbolRegistry`] so concurrent adapters isolate stream-local IDs while collapsing
/// cross-chunk and cross-adapter `:symbol/fqsn` duplicates cleanly.
struct StreamDeduplicator {
    registry: Arc<GraphSymbolRegistry>,
    e_replacements: HashMap<u64, u64>,
    custom_allocated: HashSet<u64>,
    ref_attrs: HashSet<String>,
    pending_chunk_promotions: HashSet<u64>,
    chunk_touched_files: HashSet<String>,
    saw_local_id: bool,
    promotions_applied: usize,
}

impl Default for StreamDeduplicator {
    fn default() -> Self {
        Self::with_registry(Arc::new(GraphSymbolRegistry::new_empty()))
    }
}

impl StreamDeduplicator {
    fn with_registry(registry: Arc<GraphSymbolRegistry>) -> Self {
        let mut ref_attrs = HashSet::new();
        for spec in schema::uir_attribute_specs() {
            if spec.value_type == ValueType::Ref {
                if let Some(stripped) = spec.ident.strip_prefix(':') {
                    ref_attrs.insert(stripped.to_string());
                }
                ref_attrs.insert(spec.ident);
            }
        }
        Self {
            registry,
            e_replacements: HashMap::new(),
            custom_allocated: HashSet::new(),
            ref_attrs,
            pending_chunk_promotions: HashSet::new(),
            chunk_touched_files: HashSet::new(),
            saw_local_id: false,
            promotions_applied: 0,
        }
    }

    fn is_ref_attr(&self, ident: &str) -> bool {
        self.ref_attrs.contains(ident)
    }

    fn resolve_e(&self, mut e: u64) -> u64 {
        let mut hops = 0usize;
        loop {
            let next = if let Some(&mapped) = self.e_replacements.get(&e) {
                Some(mapped)
            } else if self.custom_allocated.contains(&e) {
                None
            } else {
                self.registry.baseline_remap(e)
            };

            match next {
                Some(target) if target != e && hops < 16 => {
                    e = target;
                    hops += 1;
                }
                _ => break,
            }
        }
        e
    }

    fn bind_replacement(&mut self, raw_e: u64, canonical_e: u64) -> u64 {
        let root_raw = self.resolve_e(raw_e);
        let root_target = self.resolve_e(canonical_e);
        if root_raw != root_target {
            self.e_replacements.insert(root_raw, root_target);
        }
        if raw_e != root_target {
            self.e_replacements.insert(raw_e, root_target);
        }
        root_target
    }

    fn resolve_entity_group(
        &mut self,
        raw_e: u64,
        facts: &[Fact],
        suppressed_raw_es: &mut HashSet<u64>,
        chunk_fingerprints: &mut HashSet<FactFingerprint>,
        out: &mut Vec<Fact>,
        estimated_bytes: &mut usize,
    ) {
        if is_local_id(raw_e) {
            self.saw_local_id = true;
        }

        let mut fqsn_opt: Option<&str> = None;
        let mut is_external = false;
        let mut is_call_site = false;
        let mut module_opt: Option<&str> = None;
        let mut name_opt: Option<&str> = None;

        for fact in facts.iter().filter(|f| f.e == raw_e && f.op) {
            match fact.ident.as_str() {
                ":symbol/fqsn" | "symbol/fqsn" => {
                    if let Value::String(ref s) = fact.v {
                        fqsn_opt = Some(s.as_str());
                    }
                }
                ":symbol/external" | "symbol/external" => {
                    if fact.v == Value::Boolean(true) {
                        is_external = true;
                    }
                }
                ":entity/type" | "entity/type" => match &fact.v {
                    Value::Keyword(k) | Value::String(k)
                        if k.trim_start_matches(':') == "type/call-site" =>
                    {
                        is_call_site = true;
                    }
                    _ => {}
                },
                ":symbol/module" | "symbol/module" => {
                    if let Value::String(ref m) = fact.v {
                        module_opt = Some(m.as_str());
                    }
                }
                ":symbol/name" | "symbol/name" => {
                    if let Value::String(ref n) = fact.v {
                        name_opt = Some(n.as_str());
                    }
                }
                _ => {}
            }
        }

        if let Some(fqsn) = fqsn_opt {
            let current_resolved = self.resolve_e(raw_e);
            let preferred_e = if is_local_id(current_resolved) {
                0
            } else {
                current_resolved
            };

            let resolution =
                self.registry
                    .resolve_symbol(fqsn, preferred_e, is_external, module_opt, name_opt);
            let target_e = self.bind_replacement(raw_e, resolution.canonical_e());

            match resolution {
                SymbolResolution::SuppressDuplicateExternal { .. } => {
                    suppressed_raw_es.insert(raw_e);
                }
                SymbolResolution::PromoteToInternal { .. } => {
                    self.promotions_applied += 1;
                    self.pending_chunk_promotions.insert(target_e);
                    let retract_fact = Fact {
                        e: target_e,
                        ident: ":symbol/external".to_string(),
                        v: Value::Boolean(true),
                        op: false,
                        cas_old_v: None,
                        valid_time: None,
                    };
                    let fp = fact_fingerprint(&retract_fact);
                    if chunk_fingerprints.insert(fp) {
                        *estimated_bytes += estimate_fact_wire_bytes(&retract_fact);
                        out.push(retract_fact);
                    }
                }
                SymbolResolution::Accept { .. } => {}
            }
        } else if !self.e_replacements.contains_key(&raw_e) {
            let collides_on_call_site = is_call_site
                && (self.registry.is_claimed_symbol_id(raw_e)
                    || self.registry.baseline_remap(raw_e).is_some());
            if is_local_id(raw_e) || collides_on_call_site {
                let fresh = self.registry.alloc_custom_id();
                self.custom_allocated.insert(fresh);
                self.e_replacements.insert(raw_e, fresh);
            }
        }
    }

    fn sanitize_line_into(
        &mut self,
        facts: Vec<Fact>,
        chunk_fingerprints: &mut HashSet<FactFingerprint>,
        out: &mut Vec<Fact>,
        estimated_bytes: &mut usize,
    ) {
        if facts.is_empty() {
            return;
        }

        let mut suppressed_raw_es: HashSet<u64> = HashSet::new();

        // Pass 1: resolve entity IDs per distinct `fact.e` on the transaction line
        let first_e = facts[0].e;
        if facts.iter().all(|f| f.e == first_e) {
            self.resolve_entity_group(
                first_e,
                &facts,
                &mut suppressed_raw_es,
                chunk_fingerprints,
                out,
                estimated_bytes,
            );
        } else {
            let mut distinct_es: Vec<u64> = Vec::with_capacity(2);
            for fact in &facts {
                if !distinct_es.contains(&fact.e) {
                    distinct_es.push(fact.e);
                }
            }
            for raw_e in distinct_es {
                self.resolve_entity_group(
                    raw_e,
                    &facts,
                    &mut suppressed_raw_es,
                    chunk_fingerprints,
                    out,
                    estimated_bytes,
                );
            }
        }

        // Pass 2: remap entity IDs, coerce & remap Ref targets, and deduplicate within this chunk
        for mut fact in facts {
            if suppressed_raw_es.contains(&fact.e) {
                continue;
            }

            fact.e = self.resolve_e(fact.e);
            match fact.v {
                Value::Ref(r) => {
                    if is_local_id(r) {
                        self.saw_local_id = true;
                    }
                    fact.v = Value::Ref(self.resolve_e(r));
                }
                Value::Int64(i) if i >= 0 && self.is_ref_attr(&fact.ident) => {
                    let raw_ref = i.cast_unsigned();
                    if is_local_id(raw_ref) {
                        self.saw_local_id = true;
                    }
                    fact.v = Value::Ref(self.resolve_e(raw_ref));
                }
                _ => {}
            }

            if (fact.ident == ":location/file" || fact.ident == "location/file")
                && let Value::String(ref path_str) = fact.v
                && !path_str.is_empty()
            {
                self.chunk_touched_files.insert(path_str.clone());
            }

            let fingerprint = fact_fingerprint(&fact);
            if chunk_fingerprints.insert(fingerprint) {
                *estimated_bytes += estimate_fact_wire_bytes(&fact);
                out.push(fact);
            }
        }
    }

    fn resolve_or_alloc_final(&mut self, id: u64) -> u64 {
        let resolved = self.resolve_e(id);
        if is_local_id(resolved) {
            let fresh = self.registry.alloc_custom_id();
            self.custom_allocated.insert(fresh);
            self.e_replacements.insert(resolved, fresh);
            if id != resolved {
                self.e_replacements.insert(id, fresh);
            }
            fresh
        } else {
            resolved
        }
    }

    /// Rewrites any intra-chunk forward references, allocates persistent IDs for any still-local
    /// forward references, cancels same-chunk `:symbol/external true` add+retract pairs on
    /// promoted symbols, and collapses newly identical facts.
    fn finalize_chunk(&mut self, facts: &mut Vec<Fact>) {
        if self.e_replacements.is_empty()
            && self.pending_chunk_promotions.is_empty()
            && !self.saw_local_id
        {
            return;
        }

        for fact in facts.iter_mut() {
            fact.e = self.resolve_or_alloc_final(fact.e);
            if let Value::Ref(r) = fact.v {
                fact.v = Value::Ref(self.resolve_or_alloc_final(r));
            }
        }

        // If an external stub (`op: true`) and its internal promotion (`op: false`) landed in the
        // exact same uncommitted chunk, cancel both `:symbol/external true` ops cleanly.
        let mut same_chunk_cancelled_promotions: HashSet<u64> = HashSet::new();
        if !self.pending_chunk_promotions.is_empty() {
            for fact in facts.iter() {
                if fact.op
                    && self.pending_chunk_promotions.contains(&fact.e)
                    && (fact.ident == ":symbol/external" || fact.ident == "symbol/external")
                    && fact.v == Value::Boolean(true)
                {
                    same_chunk_cancelled_promotions.insert(fact.e);
                }
            }
            self.pending_chunk_promotions.clear();
        }

        let mut seen = HashSet::with_capacity(facts.len());
        facts.retain(|fact| {
            if same_chunk_cancelled_promotions.contains(&fact.e)
                && (fact.ident == ":symbol/external" || fact.ident == "symbol/external")
                && fact.v == Value::Boolean(true)
            {
                return false;
            }
            seen.insert(fact_fingerprint(fact))
        });
    }
}

fn split_u128(val: u128) -> FactFingerprint {
    let bytes = val.to_le_bytes();
    let lo = u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let hi = u64::from_le_bytes([
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    ]);
    (lo, hi)
}

fn hash_u64_len(hasher: &mut Fnv1a128Hasher, len: usize) {
    let len_u64 = u64::try_from(len).unwrap_or(u64::MAX);
    hasher.write(&len_u64.to_le_bytes());
}

fn hash_value(hasher: &mut Fnv1a128Hasher, val: &Value) {
    match val {
        Value::Boolean(b) => {
            hasher.write(&[1, u8::from(*b)]);
        }
        Value::Int64(i) => {
            hasher.write(&[2]);
            hasher.write(&i.to_le_bytes());
        }
        Value::Float64(f) => {
            hasher.write(&[3]);
            hasher.write(&f.to_bits().to_le_bytes());
        }
        Value::String(s) => {
            hasher.write(&[4]);
            hash_u64_len(hasher, s.len());
            hasher.write(s.as_bytes());
        }
        Value::Ref(r) => {
            hasher.write(&[5]);
            hasher.write(&r.to_le_bytes());
        }
        Value::Keyword(kw) => {
            hasher.write(&[6]);
            hash_u64_len(hasher, kw.len());
            hasher.write(kw.as_bytes());
        }
        Value::Timestamp(ts) => {
            hasher.write(&[7]);
            hasher.write(&ts.to_le_bytes());
        }
        Value::Uuid(uuid) => {
            hasher.write(&[8]);
            hasher.write(uuid);
        }
        Value::Decimal { mantissa, scale } => {
            hasher.write(&[9]);
            hasher.write(&mantissa.to_le_bytes());
            hasher.write(&scale.to_le_bytes());
        }
        Value::Bytes(bytes) => {
            hasher.write(&[10]);
            hash_u64_len(hasher, bytes.len());
            hasher.write(bytes);
        }
        Value::List(items) => {
            hasher.write(&[11]);
            hash_u64_len(hasher, items.len());
            for item in items {
                hash_value(hasher, item);
            }
        }
    }
}

/// Computes a zero-allocation 128-bit FNV-1a fingerprint over all six `Fact` fields and all
/// eleven `MesoDB` `Value` variants.
fn fact_fingerprint(fact: &Fact) -> FactFingerprint {
    let mut hasher = Fnv1a128Hasher::new();
    hasher.write(&fact.e.to_le_bytes());
    hash_u64_len(&mut hasher, fact.ident.len());
    hasher.write(fact.ident.as_bytes());
    hash_value(&mut hasher, &fact.v);
    hasher.write(&[u8::from(fact.op)]);

    match &fact.cas_old_v {
        None => hasher.write(&[0]),
        Some(old_v) => {
            hasher.write(&[1]);
            hash_value(&mut hasher, old_v);
        }
    }

    match fact.valid_time {
        None => hasher.write(&[0]),
        Some(vt) => {
            hasher.write(&[1]);
            hasher.write(&vt.to_le_bytes());
        }
    }

    split_u128(hasher.finish())
}

fn estimate_fact_wire_bytes(fact: &Fact) -> usize {
    let val_bytes = match &fact.v {
        Value::String(s) | Value::Keyword(s) => s.len(),
        Value::Bytes(b) => b.len(),
        Value::Decimal { .. } => 17,
        Value::Uuid(_) => 16,
        _ => 8,
    };
    WIRE_FACT_OVERHEAD_BYTES + fact.ident.len() + val_bytes
}

struct PreparedChunk {
    facts: Vec<Fact>,
    completed_files: Vec<FileDoneMarker>,
    touched_files: HashSet<String>,
}

async fn send_prepared_chunk(
    tx: &mpsc::Sender<PreparedChunk>,
    dedup: &mut StreamDeduplicator,
    pending_facts: &mut Vec<Fact>,
    pending_files: &mut Vec<FileDoneMarker>,
    chunk_fingerprints: &mut HashSet<FactFingerprint>,
    estimated_bytes: &mut usize,
    next_capacity: usize,
) -> bool {
    if pending_facts.is_empty() && pending_files.is_empty() {
        return true;
    }

    let mut facts = std::mem::replace(pending_facts, Vec::with_capacity(next_capacity));
    let completed_files = std::mem::take(pending_files);
    let touched_files = std::mem::take(&mut dedup.chunk_touched_files);
    chunk_fingerprints.clear();
    *estimated_bytes = 0;

    if !facts.is_empty() {
        dedup.finalize_chunk(&mut facts);
    }

    tx.send(PreparedChunk {
        facts,
        completed_files,
        touched_files,
    })
    .await
    .is_ok()
}

#[derive(Default)]
struct ProducerOutcome {
    lines_processed: usize,
    promotions_applied: usize,
    parse_errors: usize,
    validation_errors: usize,
}

/// Ingests ND-EDN lines from an asynchronous reader (adapter `stdout`), validates each line
/// against `lena-protocol`, deduplicates FQSNs across chunks, and flushes bounded batches.
///
/// # Errors
/// Returns `IngestError::Io` if reading from `reader` fails.
pub async fn ingest_stream<R>(
    db: &Arc<LenaDb>,
    reader: R,
    allow_incomplete_facts: bool,
    dry_run: bool,
    adapter_name: &str,
) -> Result<usize, IngestError>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let stats = ingest_stream_with_options(
        db,
        reader,
        adapter_name,
        IngestOptions::new()
            .with_allow_incomplete_facts(allow_incomplete_facts)
            .with_dry_run(dry_run),
    )
    .await?;
    Ok(stats.facts_ingested)
}

#[cfg(test)]
async fn ingest_stream_with_limits<R>(
    db: &Arc<LenaDb>,
    reader: R,
    allow_incomplete_facts: bool,
    dry_run: bool,
    adapter_name: &str,
    max_chunk_facts: usize,
    max_chunk_bytes: usize,
) -> Result<usize, IngestError>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let stats = ingest_stream_with_options(
        db,
        reader,
        adapter_name,
        IngestOptions::new()
            .with_allow_incomplete_facts(allow_incomplete_facts)
            .with_dry_run(dry_run)
            .with_chunk_limits(max_chunk_facts, max_chunk_bytes),
    )
    .await?;
    Ok(stats.facts_ingested)
}

/// Pipelined ND-EDN ingestion engine supporting shared [`GraphSymbolRegistry`] deduplication,
/// external-to-internal symbol promotion, causal `;@FILE_DONE:` checkpoint callbacks, and rich
/// per-adapter [`IngestStats`] telemetry.
///
/// # Errors
/// Returns [`IngestError::Io`] if reading from `reader` fails, or [`IngestError::Database`] if
/// the internal producer task panics.
pub async fn ingest_stream_with_options<R>(
    db: &Arc<LenaDb>,
    reader: R,
    adapter_name: &str,
    options: IngestOptions,
) -> Result<IngestStats, IngestError>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    let start = Instant::now();
    let max_chunk_facts = options.max_chunk_facts.max(1);
    let max_chunk_bytes = options.max_chunk_bytes.max(1);
    let allow_incomplete_facts = options.allow_incomplete_facts;
    let dry_run = options.dry_run;
    let registry = options
        .registry
        .unwrap_or_else(|| Arc::new(GraphSymbolRegistry::new_empty()));
    let on_files_committed = options.on_files_committed;

    let (tx, mut rx) = mpsc::channel::<PreparedChunk>(PIPELINE_CHANNEL_CAPACITY);
    let producer_adapter = adapter_name.to_string();

    let producer_handle = tokio::spawn(async move {
        let mut buf_reader = BufReader::with_capacity(READER_BUF_CAPACITY, reader);
        let mut line = String::new();
        let mut outcome = ProducerOutcome::default();

        let validator = FactValidator::new(allow_incomplete_facts);
        let mut dedup = StreamDeduplicator::with_registry(registry);
        let initial_cap = max_chunk_facts.min(2048);
        let mut pending_facts: Vec<Fact> = Vec::with_capacity(initial_cap);
        let mut pending_files: Vec<FileDoneMarker> = Vec::new();
        let mut chunk_fingerprints: HashSet<FactFingerprint> = HashSet::with_capacity(initial_cap);
        let mut estimated_bytes = 0usize;

        loop {
            line.clear();
            let bytes_read = buf_reader.read_line(&mut line).await?;
            if bytes_read == 0 {
                break;
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            // 1. Intercept causal `;@FILE_DONE:` markers before EDN parsing.
            // If the active chunk is already at capacity, flush now so this file's completion
            // marker stays bound to the chunk holding its final facts rather than the next file's chunk.
            if trimmed.starts_with(FILE_DONE_PREFIX) {
                if let Some(marker) = FileDoneMarker::parse_marker_line(trimmed) {
                    pending_files.push(marker);
                    if (pending_facts.len() >= max_chunk_facts
                        || estimated_bytes >= max_chunk_bytes)
                        && !send_prepared_chunk(
                            &tx,
                            &mut dedup,
                            &mut pending_facts,
                            &mut pending_files,
                            &mut chunk_fingerprints,
                            &mut estimated_bytes,
                            initial_cap,
                        )
                        .await
                    {
                        break;
                    }
                } else {
                    warn!("[{producer_adapter}] Malformed {FILE_DONE_PREFIX} marker: {trimmed}");
                }
                continue;
            }

            // Skip plain EDN comment lines
            if trimmed.starts_with(';') {
                continue;
            }

            outcome.lines_processed += 1;

            match parse_transaction(trimmed) {
                Ok(raw_facts) => {
                    if raw_facts.is_empty() {
                        continue;
                    }

                    // 2. Zero-copy borrow Strings/Keywords/Booleans for protocol validation
                    let value_cows: Vec<Cow<'_, str>> = raw_facts
                        .iter()
                        .map(|fact| match &fact.v {
                            Value::String(s) | Value::Keyword(s) => Cow::Borrowed(s.as_str()),
                            Value::Boolean(true) => Cow::Borrowed("true"),
                            Value::Boolean(false) => Cow::Borrowed("false"),
                            other => Cow::Owned(other.to_string()),
                        })
                        .collect();

                    let val_facts: Vec<ValidationFact<'_>> = raw_facts
                        .iter()
                        .zip(value_cows.iter())
                        .map(|(fact, cow)| ValidationFact {
                            e: fact.e,
                            ident: &fact.ident,
                            value_str: cow.as_ref(),
                        })
                        .collect();

                    if let Err(errors) = validator.validate_batch(&val_facts) {
                        outcome.validation_errors += errors.len();
                        for err in errors {
                            error!("[{producer_adapter}] Validation Error: {err}");
                        }
                        error!("[{producer_adapter}] Skipping malformed transaction line.");
                        continue;
                    }

                    // 3. If the active chunk already reached its row/byte cap (and no `;@FILE_DONE:`
                    // immediately followed it), flush before buffering the next transaction line.
                    if (pending_facts.len() >= max_chunk_facts
                        || estimated_bytes >= max_chunk_bytes)
                        && !send_prepared_chunk(
                            &tx,
                            &mut dedup,
                            &mut pending_facts,
                            &mut pending_files,
                            &mut chunk_fingerprints,
                            &mut estimated_bytes,
                            initial_cap,
                        )
                        .await
                    {
                        break;
                    }

                    // 4. Remap, promote, and deduplicate into the active chunk
                    dedup.sanitize_line_into(
                        raw_facts,
                        &mut chunk_fingerprints,
                        &mut pending_facts,
                        &mut estimated_bytes,
                    );
                }
                Err(e) => {
                    outcome.parse_errors += 1;
                    warn!("[{producer_adapter}] Failed to parse EDN transaction line: {e}");
                }
            }
        }

        // Final EOF flush (including trailing 0-fact `;@FILE_DONE:` markers)
        let _ = send_prepared_chunk(
            &tx,
            &mut dedup,
            &mut pending_facts,
            &mut pending_files,
            &mut chunk_fingerprints,
            &mut estimated_bytes,
            0,
        )
        .await;

        outcome.promotions_applied = dedup.promotions_applied;
        Ok::<ProducerOutcome, std::io::Error>(outcome)
    });

    let mut facts_ingested = 0usize;
    let mut chunks_committed = 0usize;
    let mut failed_chunks = 0usize;
    let mut files_committed = 0usize;
    // Tracks `:location/file` paths present in any failed DB chunk so a file straddling a
    // failed chunk N and a succeeding chunk N+1 is never falsely marked `Ingested`.
    let mut tainted_files: HashSet<String> = HashSet::new();

    while let Some(chunk) = rx.recv().await {
        if chunk.facts.is_empty() {
            if !dry_run && !chunk.completed_files.is_empty() {
                let eligible: Vec<FileDoneMarker> = chunk
                    .completed_files
                    .into_iter()
                    .filter(|m| {
                        !tainted_files.contains(&m.file) && !tainted_files.contains(&m.rel_path)
                    })
                    .collect();
                if !eligible.is_empty() {
                    files_committed += eligible.len();
                    if let Some(ref cb) = on_files_committed {
                        cb(&eligible);
                    }
                }
            }
            continue;
        }

        let count = chunk.facts.len();
        if dry_run {
            facts_ingested += count;
            chunks_committed += 1;
            continue;
        }

        match db.transact_facts(chunk.facts).await {
            Ok(written) => {
                facts_ingested += written;
                chunks_committed += 1;
                if !chunk.completed_files.is_empty() {
                    let eligible: Vec<FileDoneMarker> = chunk
                        .completed_files
                        .into_iter()
                        .filter(|m| {
                            !tainted_files.contains(&m.file) && !tainted_files.contains(&m.rel_path)
                        })
                        .collect();
                    if !eligible.is_empty() {
                        files_committed += eligible.len();
                        if let Some(ref cb) = on_files_committed {
                            cb(&eligible);
                        }
                    }
                }
            }
            Err(e) => {
                error!(
                    "[{adapter_name}] Failed to transact chunk of {count} facts (skipping): {e}"
                );
                failed_chunks += 1;
                tainted_files.extend(chunk.touched_files);
            }
        }
    }

    let producer_outcome = producer_handle.await.map_err(|join_err| {
        IngestError::Database(format!("Ingest producer task panicked: {join_err}"))
    })??;

    let ingest_duration_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

    debug!(
        "[{adapter_name}] Ingestion complete. Transacted {facts_ingested} facts across {chunks_committed} chunk(s) ({files_committed} file(s) committed, {failed_chunks} failed chunk(s))."
    );

    Ok(IngestStats {
        facts_ingested,
        lines_processed: producer_outcome.lines_processed,
        files_committed,
        promotions_applied: producer_outcome.promotions_applied,
        parse_errors: producer_outcome.parse_errors,
        validation_errors: producer_outcome.validation_errors,
        chunks_committed,
        failed_chunks,
        ingest_duration_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arrow_decode::{collect_single_string_col, collect_string_pair_cols};
    use lena_protocol::id::{LocalIdAllocator, stable_entity_id};
    use mesodb_core::db::QueryOptions;
    use std::sync::{Mutex, PoisonError};

    async fn setup_db() -> Arc<LenaDb> {
        let dir = tempfile::tempdir().unwrap();
        Arc::new(LenaDb::open(dir.path().join("ingest.db")).unwrap())
    }

    #[tokio::test]
    async fn test_ingest_stream_basic_permissive() {
        let db = setup_db().await;
        let edn_stream = b"[[:db/add 100 :entity/type :type/module] [:db/add 100 :symbol/name \"my_mod\"]]\n[[:db/add 101 :entity/type :type/function]]\n";

        let facts_written = ingest_stream(&db, &edn_stream[..], true, false, "test")
            .await
            .expect("Ingestion failed");
        assert_eq!(facts_written, 3);

        let batches = db
            .query_batches(
                "[:find ?e :where [?e :entity/type :type/function]]",
                QueryOptions::default(),
            )
            .await
            .unwrap();
        let row_count: usize = batches.iter().map(|b| b.num_rows()).sum();
        assert_eq!(row_count, 1);
        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_ingest_stream_strict_acceptance_and_rejection() {
        let db = setup_db().await;
        let bad = b"[[:db/add 100 :symbol/name \"my_mod\"]]\n";
        assert_eq!(
            ingest_stream(&db, &bad[..], false, false, "test")
                .await
                .unwrap(),
            0
        );

        let bad_ext = b"[[:db/add 100 :entity/type :type/function] [:db/add 100 :symbol/fqsn \"rust:core::test\"] [:db/add 100 :symbol/name \"test\"] [:db/add 100 :symbol/module \"core.rs\"] [:db/add 100 :location/file \"src/lib.rs\"]]\n";
        assert_eq!(
            ingest_stream(&db, &bad_ext[..], false, false, "test")
                .await
                .unwrap(),
            0
        );

        let good = b"[[:db/add 100 :entity/type :type/function] [:db/add 100 :symbol/fqsn \"rust:core::test\"] [:db/add 100 :symbol/name \"test\"] [:db/add 100 :symbol/module \"core\"] [:db/add 100 :location/file \"src/lib.rs\"]]\n";
        assert_eq!(
            ingest_stream(&db, &good[..], false, false, "test")
                .await
                .unwrap(),
            5
        );

        let batches = db
            .query_batches(
                "[:find ?name :where [100 :symbol/name ?name]]",
                QueryOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(collect_single_string_col(&batches), vec!["test"]);
        db.shutdown().await.unwrap();
    }

    #[test]
    fn test_cross_chunk_stream_deduplicator() {
        let mut dedup = StreamDeduplicator::default();
        let mut fps = HashSet::new();
        let mut chunk1 = Vec::new();
        let mut bytes = 0;

        dedup.sanitize_line_into(
            vec![Fact {
                e: 100,
                ident: ":symbol/fqsn".into(),
                v: Value::String("rust:dup".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            }],
            &mut fps,
            &mut chunk1,
            &mut bytes,
        );

        // Simulate a chunk flush (fingerprints reset, dedup state retained)
        fps.clear();
        let mut chunk2 = Vec::new();
        bytes = 0;

        dedup.sanitize_line_into(
            vec![
                Fact {
                    e: 101,
                    ident: ":symbol/fqsn".into(),
                    v: Value::String("rust:dup".into()),
                    op: true,
                    cas_old_v: None,
                    valid_time: None,
                },
                Fact {
                    e: 200,
                    ident: ":call/callee".into(),
                    v: Value::Ref(101),
                    op: true,
                    cas_old_v: None,
                    valid_time: None,
                },
            ],
            &mut fps,
            &mut chunk2,
            &mut bytes,
        );

        // Entity 101 must remap to canonical Entity 100 across the chunk boundary
        assert_eq!(chunk2[0].e, 100);
        assert_eq!(chunk2[1].v, Value::Ref(100));
    }

    #[test]
    fn test_stream_deduplicator_forward_ref_and_cycle_safety() {
        // 1. Intra-chunk forward reference before FQSN collision resolves in finalize_chunk
        let mut dedup = StreamDeduplicator::default();
        let mut fps = HashSet::new();
        let mut pending = Vec::new();
        let mut bytes = 0;

        let f = |e, ident: &str, v| Fact {
            e,
            ident: ident.into(),
            v,
            op: true,
            cas_old_v: None,
            valid_time: None,
        };

        dedup.sanitize_line_into(
            vec![f(300, ":call/callee", Value::Int64(101))],
            &mut fps,
            &mut pending,
            &mut bytes,
        );
        dedup.sanitize_line_into(
            vec![f(100, ":symbol/fqsn", Value::String("rust:dup".into()))],
            &mut fps,
            &mut pending,
            &mut bytes,
        );
        dedup.sanitize_line_into(
            vec![f(101, ":symbol/fqsn", Value::String("rust:dup".into()))],
            &mut fps,
            &mut pending,
            &mut bytes,
        );

        dedup.finalize_chunk(&mut pending);
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].e, 300);
        assert_eq!(pending[0].v, Value::Ref(100));
        assert_eq!(pending[1].e, 100);

        // 2. Cross-claiming two FQSNs across two entities must never create a replacement cycle
        let mut cyc = StreamDeduplicator::default();
        let mut cyc_fps = HashSet::new();
        let mut cyc_out = Vec::new();
        let mut cyc_bytes = 0;

        for (e, fqsn) in [(100, "A"), (101, "B"), (101, "A"), (100, "B")] {
            cyc.sanitize_line_into(
                vec![f(e, ":symbol/fqsn", Value::String(fqsn.into()))],
                &mut cyc_fps,
                &mut cyc_out,
                &mut cyc_bytes,
            );
        }
        assert_eq!(cyc.resolve_e(100), 100);
        assert_eq!(cyc.resolve_e(101), 100);
    }

    #[tokio::test]
    async fn test_ingest_multichunk_cross_boundary_fqsn_and_ref_remapping() {
        let db = setup_db().await;

        // Chunk limit of 3 facts forces multiple transactions across lines.
        // Entity 101 collides with Entity 100 on `:symbol/fqsn` in a later chunk,
        // and call-site 300 references 101 as an EDN integer literal.
        let edn = b"\
            [[:db/add 100 :entity/type :type/function] [:db/add 100 :symbol/fqsn \"rust:app::target\"] [:db/add 100 :symbol/name \"target\"]]\n\
            [[:db/add 200 :entity/type :type/function] [:db/add 200 :symbol/fqsn \"rust:app::caller\"] [:db/add 200 :symbol/name \"caller\"]]\n\
            [[:db/add 101 :entity/type :type/function] [:db/add 101 :symbol/fqsn \"rust:app::target\"] [:db/add 101 :doc/text \"merged doc\"]]\n\
            [[:db/add 300 :entity/type :type/call-site] [:db/add 300 :call/caller 200] [:db/add 300 :call/callee 101]]\n\
        ";

        let written =
            ingest_stream_with_limits(&db, &edn[..], true, false, "test", 3, MAX_CHUNK_BYTES)
                .await
                .unwrap();
        assert!((10..=12).contains(&written));

        // Doc merged onto canonical entity 100
        let doc_batches = db
            .query_batches(
                "[:find ?doc :where [100 :doc/text ?doc]]",
                QueryOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(collect_single_string_col(&doc_batches), vec!["merged doc"]);

        // Call-site edge remapped from 101 -> 100 so join resolves cleanly
        let edge_batches = db
            .query_batches(
                "[:find ?caller_fqsn ?callee_fqsn
                  :where
                  [?cs :entity/type :type/call-site]
                  [?cs :call/caller ?c]
                  [?cs :call/callee ?t]
                  [?c :symbol/fqsn ?caller_fqsn]
                  [?t :symbol/fqsn ?callee_fqsn]]",
                QueryOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            collect_string_pair_cols(&edge_batches),
            vec![(
                "rust:app::caller".to_string(),
                "rust:app::target".to_string()
            )]
        );

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_ingest_byte_threshold_chunking_and_malformed_edn_resilience() {
        let db = setup_db().await;

        let edn = b"\
            [[:db/add 1 :symbol/fqsn \"rust:ok::one\"] [:db/add 1 :symbol/name \"one\"]]\n\
            not valid edn [[[\n\
            \n\
            [[:db/add 2 :symbol/fqsn \"rust:ok::two\"] [:db/add 2 :symbol/name \"two\"]]\n\
        ";

        // Tiny byte cap forces a flush after line 1; malformed line 2 is skipped; line 4 still ingests.
        let written =
            ingest_stream_with_limits(&db, &edn[..], true, false, "test", MAX_CHUNK_FACTS, 128)
                .await
                .unwrap();
        assert_eq!(written, 4);

        let batches = db
            .query_batches(
                "[:find ?name :where [?e :symbol/name ?name]]",
                QueryOptions::default(),
            )
            .await
            .unwrap();
        let mut names = collect_single_string_col(&batches);
        names.sort();
        assert_eq!(names, vec!["one", "two"]);

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_ingest_strict_external_false_vs_true_and_dry_run() {
        let db = setup_db().await;

        // `:symbol/external false` without `:location/file` MUST be rejected in strict mode
        let internal_missing_file = b"\
            [[:db/add 10 :entity/type :type/function] [:db/add 10 :symbol/fqsn \"rust:int::fn\"] [:db/add 10 :symbol/name \"fn\"] [:db/add 10 :symbol/module \"core\"] [:db/add 10 :symbol/external false]]\n\
        ";
        assert_eq!(
            ingest_stream(&db, &internal_missing_file[..], false, false, "test")
                .await
                .unwrap(),
            0
        );

        // `:symbol/external true` without `:location/file` MUST be accepted in strict mode
        let external_stub = b"\
            [[:db/add 11 :entity/type :type/function] [:db/add 11 :symbol/fqsn \"rust:std::exit\"] [:db/add 11 :symbol/name \"exit\"] [:db/add 11 :symbol/module \"std\"] [:db/add 11 :symbol/external true]]\n\
        ";
        assert_eq!(
            ingest_stream(&db, &external_stub[..], false, false, "test")
                .await
                .unwrap(),
            5
        );

        // dry_run counts validated facts without writing them to the database
        let dry_only = b"\
            [[:db/add 12 :entity/type :type/function] [:db/add 12 :symbol/fqsn \"rust:dry::fn\"] [:db/add 12 :symbol/name \"dry\"] [:db/add 12 :symbol/module \"core\"] [:db/add 12 :location/file \"src/dry.rs\"]]\n\
        ";
        assert_eq!(
            ingest_stream(&db, &dry_only[..], false, true, "test")
                .await
                .unwrap(),
            5
        );

        let batches = db
            .query_batches(
                "[:find ?fqsn :where [?e :symbol/fqsn ?fqsn]]",
                QueryOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(collect_single_string_col(&batches), vec!["rust:std::exit"]);

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_ingest_causal_file_done_callback_and_failed_chunk_isolation() {
        let db = setup_db().await;
        let committed_rel_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let cb_paths = Arc::clone(&committed_rel_paths);

        // max_chunk_facts = 2 so each 2-fact line flushes its own chunk:
        // - Chunk 1 (src/good1.rs): valid -> commits `src/good1.rs`
        // - Chunk 2 (src/bad.rs): `:location/start-line "not_an_i64"` fails MesoDB schema check ->
        //   `src/bad.rs` MUST NOT be passed to `on_files_committed`, even though its `;@FILE_DONE:`
        //   marker arrives right after the chunk flush!
        // - Chunk 3 (src/good2.rs) + trailing 0-fact `src/empty.rs`: valid -> commits both!
        let stream = format!(
            "[[:db/add 1 :symbol/fqsn \"rust:a::one\"] [:db/add 1 :location/file \"src/good1.rs\"]]\n\
             {}\n\
             [[:db/add 2 :location/file \"src/bad.rs\"] [:db/add 2 :location/start-line \"not_an_i64\"]]\n\
             {}\n\
             [[:db/add 3 :symbol/fqsn \"rust:a::three\"] [:db/add 3 :location/file \"src/good2.rs\"]]\n\
             {}\n\
             {}\n",
            FileDoneMarker {
                file: "src/good1.rs".into(),
                rel_path: "src/good1.rs".into(),
                bytes: 100,
                facts: 2,
            }
            .format_marker_line(),
            FileDoneMarker {
                file: "src/bad.rs".into(),
                rel_path: "src/bad.rs".into(),
                bytes: 80,
                facts: 2,
            }
            .format_marker_line(),
            FileDoneMarker {
                file: "src/good2.rs".into(),
                rel_path: "src/good2.rs".into(),
                bytes: 120,
                facts: 2,
            }
            .format_marker_line(),
            FileDoneMarker {
                file: "src/empty.rs".into(),
                rel_path: "src/empty.rs".into(),
                bytes: 10,
                facts: 0,
            }
            .format_marker_line(),
        );

        let stats = ingest_stream_with_options(
            &db,
            std::io::Cursor::new(stream.clone().into_bytes()),
            "rust",
            IngestOptions::new()
                .with_allow_incomplete_facts(true)
                .with_chunk_limits(2, MAX_CHUNK_BYTES)
                .with_on_files_committed(Arc::new(move |markers| {
                    let mut guard = cb_paths.lock().unwrap_or_else(PoisonError::into_inner);
                    for m in markers {
                        guard.push(m.rel_path.clone());
                    }
                })),
        )
        .await
        .unwrap();

        assert_eq!(stats.parse_errors, 0);
        assert_eq!(stats.failed_chunks, 1);
        assert_eq!(stats.files_committed, 3);

        let committed = committed_rel_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(
            committed,
            vec![
                "src/good1.rs".to_string(),
                "src/good2.rs".to_string(),
                "src/empty.rs".to_string()
            ],
            "Failed chunk's file `src/bad.rs` must never be marked committed"
        );

        // Verify dry_run never invokes `on_files_committed`
        let dry_cb_called = Arc::new(Mutex::new(false));
        let dry_cb_flag = Arc::clone(&dry_cb_called);
        let _ = ingest_stream_with_options(
            &db,
            std::io::Cursor::new(stream.into_bytes()),
            "rust",
            IngestOptions::new()
                .with_allow_incomplete_facts(true)
                .with_dry_run(true)
                .with_on_files_committed(Arc::new(move |_| {
                    *dry_cb_flag.lock().unwrap_or_else(PoisonError::into_inner) = true;
                })),
        )
        .await
        .unwrap();
        assert!(!*dry_cb_called.lock().unwrap_or_else(PoisonError::into_inner));

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_ingest_registry_legacy_forward_ref_and_external_to_internal_promotion() {
        let db = setup_db().await;

        // 1. Pre-populate DB with a legacy non-FNV ID (e = 42) and an external stub (e = 77)
        let legacy_fqsn = "rust:legacy::helper";
        let fnv_legacy_id = stable_entity_id(legacy_fqsn);
        assert_ne!(fnv_legacy_id, 42);

        let pre_ext_fqsn = "rust:pkg::pre_external";
        db.transact_facts(vec![
            Fact {
                e: 42,
                ident: ":entity/type".into(),
                v: Value::Keyword(":type/function".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 42,
                ident: ":symbol/fqsn".into(),
                v: Value::String(legacy_fqsn.into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 42,
                ident: ":symbol/name".into(),
                v: Value::String("helper".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 77,
                ident: ":symbol/fqsn".into(),
                v: Value::String(pre_ext_fqsn.into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 77,
                ident: ":symbol/name".into(),
                v: Value::String("pre_external".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 77,
                ident: ":symbol/external".into(),
                v: Value::Boolean(true),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
        ])
        .await
        .unwrap();

        let registry = Arc::new(GraphSymbolRegistry::hydrate(&db).await.unwrap());

        let caller_id = stable_entity_id("rust:pkg::caller");
        let pre_ext_fnv = stable_entity_id(pre_ext_fqsn);
        let same_chunk_fqsn = "rust:pkg::same_chunk_promo";
        let same_chunk_id = stable_entity_id(same_chunk_fqsn);

        // Stream:
        // - Caller + call-site in Chunk 1 referencing `fnv_legacy_id` (not 42!) even though
        //   `rust:legacy::helper` is never re-defined in this incremental stream!
        // - Duplicate external stub for `pre_ext_fqsn` (must be suppressed)
        // - Internal definition for `pre_ext_fqsn` using FNV ID (must reuse 77 and retract `:symbol/external true`)
        // - External stub AND internal definition for `same_chunk_fqsn` within the same final chunk!
        let stream = format!(
            "[[:db/add {caller_id} :entity/type :type/function] [:db/add {caller_id} :symbol/fqsn \"rust:pkg::caller\"] [:db/add {caller_id} :symbol/name \"caller\"] [:db/add {caller_id} :symbol/module \"pkg\"] [:db/add {caller_id} :location/file \"src/lib.rs\"]]\n\
             [[:db/add 9001 :entity/type :type/call-site] [:db/add 9001 :call/caller {caller_id}] [:db/add 9001 :call/callee {fnv_legacy_id}]]\n\
             [[:db/add {pre_ext_fnv} :symbol/fqsn \"{pre_ext_fqsn}\"] [:db/add {pre_ext_fnv} :symbol/name \"pre_external\"] [:db/add {pre_ext_fnv} :symbol/external true]]\n\
             [[:db/add {pre_ext_fnv} :entity/type :type/function] [:db/add {pre_ext_fnv} :symbol/fqsn \"{pre_ext_fqsn}\"] [:db/add {pre_ext_fnv} :symbol/name \"pre_external\"] [:db/add {pre_ext_fnv} :symbol/module \"pkg\"] [:db/add {pre_ext_fnv} :location/file \"src/pre.rs\"]]\n\
             [[:db/add {same_chunk_id} :symbol/fqsn \"{same_chunk_fqsn}\"] [:db/add {same_chunk_id} :symbol/name \"same_chunk_promo\"] [:db/add {same_chunk_id} :symbol/external true]]\n\
             [[:db/add {same_chunk_id} :entity/type :type/function] [:db/add {same_chunk_id} :symbol/fqsn \"{same_chunk_fqsn}\"] [:db/add {same_chunk_id} :symbol/name \"same_chunk_promo\"] [:db/add {same_chunk_id} :symbol/module \"pkg\"] [:db/add {same_chunk_id} :location/file \"src/same.rs\"]]\n"
        );

        let stats = ingest_stream_with_options(
            &db,
            std::io::Cursor::new(stream.into_bytes()),
            "rust",
            IngestOptions::new()
                .with_chunk_limits(8, MAX_CHUNK_BYTES)
                .with_registry(Arc::clone(&registry)),
        )
        .await
        .unwrap();

        assert_eq!(stats.failed_chunks, 0);
        assert_eq!(stats.promotions_applied, 2);

        // 1. Chunk 1 forward reference to `fnv_legacy_id` rewrote directly to legacy DB entity 42!
        let edges = db
            .query_batches(
                "[:find ?caller ?callee
                  :where
                  [?cs :entity/type :type/call-site]
                  [?cs :call/caller ?c]
                  [?cs :call/callee ?t]
                  [?c :symbol/fqsn ?caller]
                  [?t :symbol/fqsn ?callee]]",
                QueryOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            collect_string_pair_cols(&edges),
            vec![(
                "rust:pkg::caller".to_string(),
                "rust:legacy::helper".to_string()
            )]
        );

        // 2. Both promoted symbols are now visible as internal symbols (`(not [?e :symbol/external true])`),
        //    and zero duplicate entities exist!
        let internal_batches = db
            .query_batches(
                "[:find ?fqsn
                  :where
                  [?e :symbol/fqsn ?fqsn]
                  (not [?e :symbol/external true])]",
                QueryOptions::default(),
            )
            .await
            .unwrap();
        let mut internals = collect_single_string_col(&internal_batches);
        internals.sort();
        assert_eq!(
            internals,
            vec![
                "rust:legacy::helper",
                "rust:pkg::caller",
                "rust:pkg::pre_external",
                "rust:pkg::same_chunk_promo",
            ]
        );

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_ingest_concurrent_streams_local_id_isolation_and_shared_fqsn_dedup() {
        let db = setup_db().await;
        let registry = Arc::new(GraphSymbolRegistry::new_empty());

        // Both streams start their own LocalIdAllocator at sequence 1 (identical raw local IDs!)
        let alloc1 = LocalIdAllocator::new();
        let s1_fn = alloc1.alloc();
        let s1_shared = alloc1.alloc();
        let s1_call = alloc1.alloc();

        let alloc2 = LocalIdAllocator::new();
        let s2_fn = alloc2.alloc();
        let s2_shared = alloc2.alloc();
        let s2_call = alloc2.alloc();

        assert_eq!(s1_fn, s2_fn);
        assert_eq!(s1_shared, s2_shared);
        assert_eq!(s1_call, s2_call);

        let stream1 = format!(
            "[[:db/add {s1_fn} :entity/type :type/function] [:db/add {s1_fn} :symbol/fqsn \"rust:a::alpha\"] [:db/add {s1_fn} :symbol/name \"alpha\"] [:db/add {s1_fn} :symbol/module \"a\"] [:db/add {s1_fn} :location/file \"src/a.rs\"]]\n\
             [[:db/add {s1_shared} :symbol/fqsn \"rust:ext::shared_log\"] [:db/add {s1_shared} :symbol/name \"shared_log\"] [:db/add {s1_shared} :symbol/external true]]\n\
             [[:db/add {s1_call} :entity/type :type/call-site] [:db/add {s1_call} :call/caller {s1_fn}] [:db/add {s1_call} :call/callee {s1_shared}]]\n"
        );

        let stream2 = format!(
            "[[:db/add {s2_fn} :entity/type :type/function] [:db/add {s2_fn} :symbol/fqsn \"python:b::beta\"] [:db/add {s2_fn} :symbol/name \"beta\"] [:db/add {s2_fn} :symbol/module \"b\"] [:db/add {s2_fn} :location/file \"b.py\"]]\n\
             [[:db/add {s2_shared} :symbol/fqsn \"rust:ext::shared_log\"] [:db/add {s2_shared} :symbol/name \"shared_log\"] [:db/add {s2_shared} :symbol/external true]]\n\
             [[:db/add {s2_call} :entity/type :type/call-site] [:db/add {s2_call} :call/caller {s2_fn}] [:db/add {s2_call} :call/callee {s2_shared}]]\n"
        );

        let (r1, r2) = tokio::join!(
            ingest_stream_with_options(
                &db,
                std::io::Cursor::new(stream1.into_bytes()),
                "rust",
                IngestOptions::new().with_registry(Arc::clone(&registry)),
            ),
            ingest_stream_with_options(
                &db,
                std::io::Cursor::new(stream2.into_bytes()),
                "python",
                IngestOptions::new().with_registry(Arc::clone(&registry)),
            )
        );
        assert_eq!(r1.unwrap().failed_chunks, 0);
        assert_eq!(r2.unwrap().failed_chunks, 0);

        let edges = db
            .query_batches(
                "[:find ?caller ?callee
                  :where
                  [?cs :entity/type :type/call-site]
                  [?cs :call/caller ?c]
                  [?cs :call/callee ?t]
                  [?c :symbol/fqsn ?caller]
                  [?t :symbol/fqsn ?callee]]",
                QueryOptions::default(),
            )
            .await
            .unwrap();
        let mut pairs = collect_string_pair_cols(&edges);
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                (
                    "python:b::beta".to_string(),
                    "rust:ext::shared_log".to_string()
                ),
                (
                    "rust:a::alpha".to_string(),
                    "rust:ext::shared_log".to_string()
                ),
            ]
        );

        db.shutdown().await.unwrap();
    }
}
