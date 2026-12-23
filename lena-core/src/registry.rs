// lena-core/src/registry.rs

//! Shared graph symbol registry providing cross-adapter `EntityId` stability,
//! legacy non-FNV forward-reference remapping, duplicate external-stub suppression,
//! and external-to-internal symbol promotion.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{PoisonError, RwLock};

use lena_protocol::id::{STABLE_ID_MASK, is_local_id, stable_entity_id};
use lena_protocol::manifest::SeededSymbol;
use mesodb_core::db::QueryOptions;

use crate::arrow_decode::{col_bool, col_string_or_empty, col_u64};
use crate::db::{DbError, LenaDb};

/// Decision returned by [`GraphSymbolRegistry::resolve_symbol`] for an incoming symbol entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolResolution {
    /// Keep the incoming facts, remapping the entity ID to `canonical_e`.
    Accept { canonical_e: u64 },
    /// The incoming entity is a redundant `:symbol/external true` stub for an already-registered
    /// symbol. Remap references to `canonical_e` and drop the duplicate stub facts.
    SuppressDuplicateExternal { canonical_e: u64 },
    /// The symbol was previously registered as `:symbol/external true` and is now being defined
    /// internally. Remap to `canonical_e` and retract `:symbol/external true`.
    PromoteToInternal { canonical_e: u64 },
}

impl SymbolResolution {
    /// Returns the canonical persistent `EntityId` chosen for this symbol.
    #[must_use]
    pub const fn canonical_e(self) -> u64 {
        match self {
            Self::Accept { canonical_e }
            | Self::SuppressDuplicateExternal { canonical_e }
            | Self::PromoteToInternal { canonical_e } => canonical_e,
        }
    }
}

#[derive(Debug, Clone)]
struct SymbolEntry {
    canonical_e: u64,
    is_external: bool,
    module: String,
    name: String,
}

#[derive(Debug)]
struct RegistryInner {
    fqsn_to_entry: HashMap<String, SymbolEntry>,
    /// Preserves `fqsn -> canonical_e` for entities retracted from modified files during the
    /// current run so surviving symbols re-bind to their exact original `EntityId`s.
    retained_fqsn_ids: HashMap<String, u64>,
    claimed_e_to_fqsn: HashMap<u64, String>,
    /// Pre-seeded `expected_fnv_hash_e -> existing_db_e` map so Chunk 1 forward references
    /// (`[call_site :call/callee expected_hash_e]`) rewrite to `existing_db_e` even before
    /// Chunk 2 defines `:symbol/fqsn`.
    baseline_e_remap: HashMap<u64, u64>,
    occupied_e: HashSet<u64>,
    next_custom_cursor: u64,
}

impl Default for RegistryInner {
    fn default() -> Self {
        Self {
            fqsn_to_entry: HashMap::new(),
            retained_fqsn_ids: HashMap::new(),
            claimed_e_to_fqsn: HashMap::new(),
            baseline_e_remap: HashMap::new(),
            occupied_e: HashSet::new(),
            next_custom_cursor: 1,
        }
    }
}

fn alloc_persistent_id_locked(inner: &mut RegistryInner) -> u64 {
    if inner.next_custom_cursor == 0 || inner.next_custom_cursor > STABLE_ID_MASK {
        inner.next_custom_cursor = 1;
    }

    loop {
        let candidate = inner.next_custom_cursor;
        inner.next_custom_cursor = if candidate >= STABLE_ID_MASK {
            1
        } else {
            candidate + 1
        };

        if candidate != 0
            && !is_local_id(candidate)
            && !inner.occupied_e.contains(&candidate)
            && !inner.claimed_e_to_fqsn.contains_key(&candidate)
        {
            inner.occupied_e.insert(candidate);
            return candidate;
        }
    }
}

/// Concurrent symbol registry shared across parallel adapter ingestion streams.
#[derive(Debug, Default)]
pub struct GraphSymbolRegistry {
    inner: RwLock<RegistryInner>,
    promotions: AtomicUsize,
}

impl GraphSymbolRegistry {
    /// Creates an empty in-memory symbol registry without querying `MesoDB`.
    #[must_use]
    pub fn new_empty() -> Self {
        Self::default()
    }

    /// Hydrates the symbol registry from `MesoDB` prior to spawning adapters.
    ///
    /// Executes Arrow projections to load all existing `:symbol/fqsn` mappings and occupied
    /// entity IDs, pre-computing `baseline_e_remap` entries whenever an existing `EntityId`
    /// differs from [`stable_entity_id`].
    ///
    /// # Errors
    /// Returns [`DbError`] if querying `MesoDB` fails.
    pub async fn hydrate(db: &LenaDb) -> Result<Self, DbError> {
        let sym_query = "[:find ?e ?fqsn ?ext ?mod ?name
                          :where
                          [?e :symbol/fqsn ?fqsn]
                          [(get-else $ ?e :symbol/external false) ?ext]
                          [(get-else $ ?e :symbol/module \"\") ?mod]
                          [(get-else $ ?e :symbol/name \"\") ?name]]";

        let sym_batches = db.query_batches(sym_query, QueryOptions::default()).await?;

        let type_query = "[:find ?e :where [?e :entity/type ?t]]";
        let type_batches = db
            .query_batches(type_query, QueryOptions::default())
            .await?;

        let mut inner = RegistryInner::default();
        let mut max_existing_e = 0u64;

        for batch in &type_batches {
            for row in 0..batch.num_rows() {
                if let Some(eid) = col_u64(batch, 0, row) {
                    inner.occupied_e.insert(eid);
                    if eid <= STABLE_ID_MASK && eid > max_existing_e {
                        max_existing_e = eid;
                    }
                }
            }
        }

        for batch in &sym_batches {
            for row in 0..batch.num_rows() {
                let Some(eid) = col_u64(batch, 0, row) else {
                    continue;
                };
                let fqsn = col_string_or_empty(batch, 1, row);
                if fqsn.is_empty() {
                    continue;
                }
                let is_external = col_bool(batch, 2, row).unwrap_or(false);
                let module = col_string_or_empty(batch, 3, row);
                let name = col_string_or_empty(batch, 4, row);

                inner.occupied_e.insert(eid);
                if eid <= STABLE_ID_MASK && eid > max_existing_e {
                    max_existing_e = eid;
                }

                inner.claimed_e_to_fqsn.insert(eid, fqsn.clone());
                inner.fqsn_to_entry.insert(
                    fqsn,
                    SymbolEntry {
                        canonical_e: eid,
                        is_external,
                        module,
                        name,
                    },
                );
            }
        }

        // Leave generous headroom below LOCAL_ID_FLAG for sequential custom allocations;
        // wrap to 1 (with occupied_e collision skipping) if existing 62-bit FNV hashes sit near the top.
        inner.next_custom_cursor = if max_existing_e < STABLE_ID_MASK.saturating_sub(1_000_000) {
            (max_existing_e + 1).max(1)
        } else {
            1
        };

        let hydrated_pairs: Vec<(String, u64)> = inner
            .fqsn_to_entry
            .iter()
            .map(|(fqsn, entry)| (fqsn.clone(), entry.canonical_e))
            .collect();

        for (fqsn, existing_e) in hydrated_pairs {
            let expected_hash_e = stable_entity_id(&fqsn);
            if expected_hash_e != existing_e
                && !inner.claimed_e_to_fqsn.contains_key(&expected_hash_e)
            {
                inner.baseline_e_remap.insert(expected_hash_e, existing_e);
            }
        }

        Ok(Self {
            inner: RwLock::new(inner),
            promotions: AtomicUsize::new(0),
        })
    }

    /// Transitions retracted symbol entities (from modified or deleted files) out of the active
    /// `seeded_symbols` set while retaining their `fqsn -> canonical_e` binding so surviving
    /// symbols re-bind to their exact original `EntityId`s upon re-ingestion.
    pub fn prepare_for_retracted_entities(&self, retracted_eids: &HashSet<u64>) {
        if retracted_eids.is_empty() {
            return;
        }
        let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        let to_retain: Vec<(String, u64)> = inner
            .fqsn_to_entry
            .iter()
            .filter(|(_, entry)| retracted_eids.contains(&entry.canonical_e))
            .map(|(fqsn, entry)| (fqsn.clone(), entry.canonical_e))
            .collect();

        for (fqsn, eid) in to_retain {
            inner.fqsn_to_entry.remove(&fqsn);
            inner.retained_fqsn_ids.insert(fqsn, eid);
        }
    }

    /// Exports all currently active non-external symbols for [`lena_protocol::manifest::AdapterManifest::seeded_symbols`].
    #[must_use]
    pub fn seeded_symbols(&self) -> Vec<SeededSymbol> {
        let inner = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        let mut out: Vec<SeededSymbol> = inner
            .fqsn_to_entry
            .iter()
            .filter(|(_, entry)| !entry.is_external)
            .map(|(fqsn, entry)| SeededSymbol {
                fqsn: fqsn.clone(),
                name: entry.name.clone(),
                module: entry.module.clone(),
            })
            .collect();
        out.sort_by(|a, b| a.fqsn.cmp(&b.fqsn));
        out
    }

    /// Returns the total number of active symbols (internal + external) currently in the registry.
    #[must_use]
    pub fn len(&self) -> usize {
        let inner = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        inner.fqsn_to_entry.len()
    }

    /// Returns `true` if no active symbols are currently registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the cumulative count of external-to-internal symbol promotions applied so far.
    #[must_use]
    pub fn promotions_applied(&self) -> usize {
        self.promotions.load(Ordering::Relaxed)
    }

    /// Looks up a pre-seeded `expected_hash_e -> existing_e` remap entry for cross-chunk
    /// forward references.
    #[must_use]
    pub fn baseline_remap(&self, raw_e: u64) -> Option<u64> {
        let inner = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        inner.baseline_e_remap.get(&raw_e).copied()
    }

    /// Returns `true` if `eid` is already claimed by a symbol entity in this registry.
    #[must_use]
    pub fn is_claimed_symbol_id(&self, eid: u64) -> bool {
        let inner = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        inner.claimed_e_to_fqsn.contains_key(&eid)
    }

    /// Allocates a collision-free persistent `EntityId` (`1 ..= STABLE_ID_MASK`) for FQSN-less
    /// entities (such as `:type/call-site`) that used a stream-local ID or collided with a symbol.
    #[must_use]
    pub fn alloc_custom_id(&self) -> u64 {
        let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        alloc_persistent_id_locked(&mut inner)
    }

    /// Resolves or registers a symbol entity by `fqsn`, enforcing `EntityId` reuse, duplicate
    /// external-stub suppression, and external-to-internal promotion.
    #[must_use]
    pub fn resolve_symbol(
        &self,
        fqsn: &str,
        preferred_e: u64,
        incoming_is_external: bool,
        module: Option<&str>,
        name: Option<&str>,
    ) -> SymbolResolution {
        let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);

        if let Some(entry) = inner.fqsn_to_entry.get_mut(fqsn) {
            let canonical_e = entry.canonical_e;
            if incoming_is_external {
                return SymbolResolution::SuppressDuplicateExternal { canonical_e };
            }
            if entry.is_external {
                entry.is_external = false;
                if let Some(m) = module.filter(|s| !s.is_empty()) {
                    entry.module = m.to_string();
                }
                if let Some(n) = name.filter(|s| !s.is_empty()) {
                    entry.name = n.to_string();
                }
                self.promotions.fetch_add(1, Ordering::Relaxed);
                return SymbolResolution::PromoteToInternal { canonical_e };
            }

            if entry.module.is_empty()
                && let Some(m) = module.filter(|s| !s.is_empty())
            {
                entry.module = m.to_string();
            }
            if entry.name.is_empty()
                && let Some(n) = name.filter(|s| !s.is_empty())
            {
                entry.name = n.to_string();
            }
            return SymbolResolution::Accept { canonical_e };
        }

        let canonical_e = if let Some(retained_e) = inner.retained_fqsn_ids.remove(fqsn) {
            retained_e
        } else if preferred_e != 0
            && !is_local_id(preferred_e)
            && preferred_e <= STABLE_ID_MASK
            && !inner.occupied_e.contains(&preferred_e)
            && !inner.claimed_e_to_fqsn.contains_key(&preferred_e)
        {
            preferred_e
        } else {
            let fallback_hash = stable_entity_id(fqsn);
            if !inner.occupied_e.contains(&fallback_hash)
                && !inner.claimed_e_to_fqsn.contains_key(&fallback_hash)
            {
                fallback_hash
            } else {
                alloc_persistent_id_locked(&mut inner)
            }
        };

        inner.occupied_e.insert(canonical_e);
        inner
            .claimed_e_to_fqsn
            .insert(canonical_e, fqsn.to_string());
        inner.fqsn_to_entry.insert(
            fqsn.to_string(),
            SymbolEntry {
                canonical_e,
                is_external: incoming_is_external,
                module: module.unwrap_or_default().to_string(),
                name: name.unwrap_or_default().to_string(),
            },
        );

        let expected_hash = stable_entity_id(fqsn);
        if expected_hash != canonical_e && !inner.claimed_e_to_fqsn.contains_key(&expected_hash) {
            inner.baseline_e_remap.insert(expected_hash, canonical_e);
        }

        SymbolResolution::Accept { canonical_e }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lena_protocol::id::LocalIdAllocator;
    use mesodb_core::{transactor::Fact, types::Value};
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_hydrate_legacy_id_preseeds_baseline_remap_and_seeded_symbols() {
        let dir = tempdir().unwrap();
        let db = LenaDb::open(dir.path().join("reg.db")).unwrap();

        let legacy_eid = 42u64;
        let fqsn = "rust:legacy::process";
        assert_ne!(stable_entity_id(fqsn), legacy_eid);

        db.transact_facts(vec![
            Fact {
                e: legacy_eid,
                ident: ":entity/type".into(),
                v: Value::Keyword(":type/function".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: legacy_eid,
                ident: ":symbol/fqsn".into(),
                v: Value::String(fqsn.into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: legacy_eid,
                ident: ":symbol/name".into(),
                v: Value::String("process".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: legacy_eid,
                ident: ":symbol/module".into(),
                v: Value::String("legacy".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            // External symbol must NOT appear in seeded_symbols()
            Fact {
                e: 99,
                ident: ":symbol/fqsn".into(),
                v: Value::String("rust:std::exit".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 99,
                ident: ":symbol/name".into(),
                v: Value::String("exit".into()),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
            Fact {
                e: 99,
                ident: ":symbol/external".into(),
                v: Value::Boolean(true),
                op: true,
                cas_old_v: None,
                valid_time: None,
            },
        ])
        .await
        .unwrap();

        let reg = GraphSymbolRegistry::hydrate(&db).await.unwrap();
        assert_eq!(reg.len(), 2);

        // Pre-seeded forward-ref hash remap maps FNV-1a(fqsn) -> legacy_eid (42)
        let fnv_hash = stable_entity_id(fqsn);
        assert_eq!(reg.baseline_remap(fnv_hash), Some(legacy_eid));

        // Seeded symbols export only non-external entries
        let seeded = reg.seeded_symbols();
        assert_eq!(
            seeded,
            vec![SeededSymbol {
                fqsn: fqsn.to_string(),
                name: "process".to_string(),
                module: "legacy".to_string(),
            }]
        );

        // Custom persistent IDs start safely above max_existing_e (99) and outside local partition
        let custom = reg.alloc_custom_id();
        assert!(custom >= 100);
        assert!(!is_local_id(custom));

        db.shutdown().await.unwrap();
    }

    #[test]
    fn test_duplicate_external_suppression_and_promotion_to_internal() {
        let reg = GraphSymbolRegistry::new_empty();
        let fqsn = "rust:shared::util";
        let expected_id = stable_entity_id(fqsn);

        // 1. First seen as external stub
        let first = reg.resolve_symbol(fqsn, expected_id, true, Some("external"), Some("util"));
        assert_eq!(
            first,
            SymbolResolution::Accept {
                canonical_e: expected_id
            }
        );
        assert!(reg.seeded_symbols().is_empty());

        // 2. Second external stub from another worker/adapter is suppressed
        let dup_ext = reg.resolve_symbol(fqsn, 12345, true, Some("external"), Some("util"));
        assert_eq!(
            dup_ext,
            SymbolResolution::SuppressDuplicateExternal {
                canonical_e: expected_id
            }
        );

        // 3. Internal definition arrives -> promotes in place at expected_id
        let promoted = reg.resolve_symbol(fqsn, 99999, false, Some("shared"), Some("util"));
        assert_eq!(
            promoted,
            SymbolResolution::PromoteToInternal {
                canonical_e: expected_id
            }
        );
        assert_eq!(reg.promotions_applied(), 1);
        assert_eq!(reg.seeded_symbols().len(), 1);
        assert_eq!(reg.seeded_symbols()[0].module, "shared");

        // 4. Subsequent external stub after promotion is still suppressed
        let late_ext = reg.resolve_symbol(fqsn, expected_id, true, Some("external"), Some("util"));
        assert_eq!(
            late_ext,
            SymbolResolution::SuppressDuplicateExternal {
                canonical_e: expected_id
            }
        );
        assert_eq!(reg.promotions_applied(), 1);
    }

    #[test]
    fn test_local_id_isolation_and_retracted_entity_id_retention() {
        let reg = GraphSymbolRegistry::new_empty();
        let alloc_a = LocalIdAllocator::new();
        let alloc_b = LocalIdAllocator::new();

        // Both streams allocate identical stream-local ID 0x4000_0000_0000_0001
        let local_a = alloc_a.alloc();
        let local_b = alloc_b.alloc();
        assert_eq!(local_a, local_b);
        assert!(is_local_id(local_a));

        let res_a = reg.resolve_symbol("rust:a::one", local_a, false, Some("a"), Some("one"));
        let res_b = reg.resolve_symbol("rust:b::two", local_b, false, Some("b"), Some("two"));
        assert!(!is_local_id(res_a.canonical_e()));
        assert!(!is_local_id(res_b.canonical_e()));
        assert_ne!(res_a.canonical_e(), res_b.canonical_e());

        // Simulate retracting `rust:a::one` during modified-file cleanup:
        // removed from seeded_symbols, but re-ingestion reclaims its exact original EntityId.
        let original_a_id = res_a.canonical_e();
        let retracted: HashSet<u64> = [original_a_id].into_iter().collect();
        reg.prepare_for_retracted_entities(&retracted);

        assert_eq!(reg.seeded_symbols().len(), 1);
        assert_eq!(reg.seeded_symbols()[0].fqsn, "rust:b::two");

        let rebound = reg.resolve_symbol("rust:a::one", 777_777, false, Some("a"), Some("one"));
        assert_eq!(
            rebound,
            SymbolResolution::Accept {
                canonical_e: original_a_id
            }
        );
    }
}
