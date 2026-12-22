// lena-core/src/ingest.rs

//! Chunked ND-EDN Streaming Ingestion Pipeline with Cross-Chunk FQSN Deduplication.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use lena_protocol::validate::{FactValidator, ValidationFact};
use mesodb_core::{edn::parse_transaction, schema::ValueType, transactor::Fact, types::Value};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::{debug, error, warn};

use crate::{db::LenaDb, schema};

/// Maximum concrete facts buffered per transaction / Flight `do_put` chunk.
pub const MAX_CHUNK_FACTS: usize = 10_000;

/// Target estimated wire payload cap per chunk (~6 MiB, well under MesoDB's 32 MiB limit).
pub const MAX_CHUNK_BYTES: usize = 6 * 1024 * 1024;

/// Conservative per-fact Arrow framing overhead across the 24-column wire schema.
const WIRE_FACT_OVERHEAD_BYTES: usize = 80;

#[derive(Error, Debug)]
pub enum IngestError {
    #[error("I/O error during ingestion: {0}")]
    Io(#[from] std::io::Error),
    #[error("Database transaction error: {0}")]
    Database(String),
}

/// Maintains `:symbol/fqsn` -> canonical `EntityId` mappings across the entire adapter stream
/// so FQSN collisions spanning chunk boundaries collapse cleanly instead of violating uniqueness.
struct StreamDeduplicator {
    fqsn_to_e: HashMap<String, u64>,
    e_replacements: HashMap<u64, u64>,
    ref_attrs: HashSet<String>,
}

impl Default for StreamDeduplicator {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamDeduplicator {
    fn new() -> Self {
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
            fqsn_to_e: HashMap::new(),
            e_replacements: HashMap::new(),
            ref_attrs,
        }
    }

    fn is_ref_attr(&self, ident: &str) -> bool {
        self.ref_attrs.contains(ident)
    }

    fn resolve_e(&self, mut e: u64) -> u64 {
        while let Some(&target) = self.e_replacements.get(&e) {
            if e == target {
                break;
            }
            e = target;
        }
        e
    }

    fn sanitize_line_into(
        &mut self,
        facts: Vec<Fact>,
        chunk_fingerprints: &mut HashSet<String>,
        out: &mut Vec<Fact>,
        estimated_bytes: &mut usize,
    ) {
        // Pass 1: register any new FQSN collisions root-to-root so e_replacements stays acyclic
        for fact in &facts {
            if (fact.ident == ":symbol/fqsn" || fact.ident == "symbol/fqsn")
                && let Value::String(s) = &fact.v
            {
                let canonical_e = self.resolve_e(fact.e);
                if let Some(&raw_target_e) = self.fqsn_to_e.get(s) {
                    let target_e = self.resolve_e(raw_target_e);
                    if target_e != canonical_e {
                        self.e_replacements.insert(canonical_e, target_e);
                        if fact.e != canonical_e {
                            self.e_replacements.insert(fact.e, target_e);
                        }
                    }
                } else {
                    self.fqsn_to_e.insert(s.clone(), canonical_e);
                }
            }
        }

        // Pass 2: remap entity IDs, coerce & remap Ref targets, and deduplicate within this chunk
        for mut fact in facts {
            fact.e = self.resolve_e(fact.e);
            match fact.v {
                Value::Ref(r) => {
                    fact.v = Value::Ref(self.resolve_e(r));
                }
                Value::Int64(i) if i >= 0 && self.is_ref_attr(&fact.ident) => {
                    fact.v = Value::Ref(self.resolve_e(i.cast_unsigned()));
                }
                _ => {}
            }

            let fingerprint = fact_fingerprint(&fact);
            if chunk_fingerprints.insert(fingerprint) {
                *estimated_bytes += estimate_fact_wire_bytes(&fact);
                out.push(fact);
            }
        }
    }

    /// Rewrites any intra-chunk forward references whose target entity collided on `:symbol/fqsn`
    /// in a subsequent line of the same chunk, and collapses any newly identical facts.
    fn finalize_chunk(&self, facts: &mut Vec<Fact>) {
        if self.e_replacements.is_empty() {
            return;
        }
        let mut seen = HashSet::with_capacity(facts.len());
        facts.retain_mut(|fact| {
            fact.e = self.resolve_e(fact.e);
            if let Value::Ref(r) = fact.v {
                fact.v = Value::Ref(self.resolve_e(r));
            }
            seen.insert(fact_fingerprint(fact))
        });
    }
}

fn fact_fingerprint(fact: &Fact) -> String {
    format!(
        "{}:{}:{:?}:{}:{:?}",
        fact.e, fact.ident, fact.v, fact.op, fact.valid_time
    )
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

async fn flush_chunk(
    db: &Arc<LenaDb>,
    dedup: &StreamDeduplicator,
    pending_facts: &mut Vec<Fact>,
    chunk_fingerprints: &mut HashSet<String>,
    estimated_bytes: &mut usize,
    dry_run: bool,
    adapter_name: &str,
) -> (usize, usize) {
    if pending_facts.is_empty() {
        return (0, 0);
    }

    let mut facts = std::mem::take(pending_facts);
    chunk_fingerprints.clear();
    *estimated_bytes = 0;

    dedup.finalize_chunk(&mut facts);

    let count = facts.len();
    if dry_run {
        return (count, 1);
    }

    match db.transact_facts(facts).await {
        Ok(written) => (written, 1),
        Err(e) => {
            error!("[{adapter_name}] Failed to transact chunk of {count} facts (skipping): {e}");
            (0, 0)
        }
    }
}

/// Ingests ND-EDN lines from an asynchronous reader (adapter stdout), validates each line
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
    ingest_stream_with_limits(
        db,
        reader,
        allow_incomplete_facts,
        dry_run,
        adapter_name,
        MAX_CHUNK_FACTS,
        MAX_CHUNK_BYTES,
    )
    .await
}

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
    let mut buf_reader = BufReader::new(reader);
    let mut line = String::new();
    let mut total_facts = 0usize;
    let mut total_txs = 0usize;

    let validator = FactValidator::new(allow_incomplete_facts);
    let mut dedup = StreamDeduplicator::default();
    let mut pending_facts: Vec<Fact> = Vec::with_capacity(max_chunk_facts.min(2048));
    let mut chunk_fingerprints: HashSet<String> = HashSet::new();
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

        match parse_transaction(trimmed) {
            Ok(raw_facts) => {
                // 1. Validate line against lena-protocol invariants
                let string_cache: Vec<String> = raw_facts
                    .iter()
                    .map(|fact| match &fact.v {
                        Value::String(s) | Value::Keyword(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .collect();

                let val_facts: Vec<ValidationFact<'_>> = raw_facts
                    .iter()
                    .zip(string_cache.iter())
                    .map(|(fact, cached_str)| ValidationFact {
                        e: fact.e,
                        ident: &fact.ident,
                        value_str: cached_str,
                    })
                    .collect();

                if let Err(errors) = validator.validate_batch(&val_facts) {
                    for err in errors {
                        error!("[{adapter_name}] Validation Error: {err}");
                    }
                    error!("[{adapter_name}] Skipping malformed transaction line.");
                    continue;
                }

                // 2. Remap & buffer into current chunk
                dedup.sanitize_line_into(
                    raw_facts,
                    &mut chunk_fingerprints,
                    &mut pending_facts,
                    &mut estimated_bytes,
                );

                // 3. Flush when row or byte threshold is reached
                if pending_facts.len() >= max_chunk_facts || estimated_bytes >= max_chunk_bytes {
                    let (written, txs) = flush_chunk(
                        db,
                        &dedup,
                        &mut pending_facts,
                        &mut chunk_fingerprints,
                        &mut estimated_bytes,
                        dry_run,
                        adapter_name,
                    )
                    .await;
                    total_facts += written;
                    total_txs += txs;
                }
            }
            Err(e) => {
                warn!("[{adapter_name}] Failed to parse EDN transaction line: {e}");
            }
        }
    }

    // Final EOF flush
    let (written, txs) = flush_chunk(
        db,
        &dedup,
        &mut pending_facts,
        &mut chunk_fingerprints,
        &mut estimated_bytes,
        dry_run,
        adapter_name,
    )
    .await;
    total_facts += written;
    total_txs += txs;

    debug!(
        "[{adapter_name}] Ingestion complete. Transacted {total_facts} facts across {total_txs} chunk(s)."
    );
    Ok(total_facts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arrow_decode::{collect_single_string_col, collect_string_pair_cols};
    use mesodb_core::db::QueryOptions;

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
}
