// lena-core/src/db.rs

//! Database handle and query wrapper supporting embedded MesoDB and opt-in remote `mesodb-server`.

use arrow::record_batch::RecordBatch;
use mesodb_core::{
    config::Config,
    db::{MesoDb, OutputFormat},
    transactor::{Fact, TxOp},
};
#[cfg(feature = "remote")]
use mesodb_core::{formatter, parser};
use std::path::Path;
use thiserror::Error;

pub use mesodb_core::{
    db::{QueryInput, QueryOptions},
    types::Value,
};

#[cfg(feature = "remote")]
use crate::remote::{RemoteClient, RemoteConfig};
use crate::rules::STANDARD_RULES;
use crate::schema;

#[derive(Error, Debug)]
pub enum DbError {
    #[error("MesoDB internal error: {0}")]
    MesoDb(String),
    #[error("Remote MesoDB support is not enabled (rebuild with `--features remote`)")]
    RemoteDisabled,
    #[cfg(feature = "remote")]
    #[error("Remote MesoDB error: {0}")]
    Remote(String),
}

enum DbBackend {
    Embedded(MesoDb),
    #[cfg(feature = "remote")]
    Remote(RemoteClient),
}

pub struct LenaDb {
    backend: DbBackend,
}

impl LenaDb {
    /// Opens or creates a local embedded MesoDB database at `path`.
    ///
    /// # Errors
    /// Returns `DbError::MesoDb` if the underlying database engine fails.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DbError> {
        let inner = MesoDb::open(path, schema::bootstrap(), Config::default())
            .map_err(|e| DbError::MesoDb(e.to_string()))?;
        Ok(Self {
            backend: DbBackend::Embedded(inner),
        })
    }

    /// Connects to a remote `mesodb-server` (REST + Arrow Flight) and ensures Leña's UIR schema
    /// is registered idempotently.
    ///
    /// # Errors
    /// Returns `DbError::Remote` if connection, health check, or schema registration fails.
    #[cfg(feature = "remote")]
    pub async fn connect_remote(config: RemoteConfig) -> Result<Self, DbError> {
        let client = RemoteClient::connect(config).await?;
        let specs = schema::uir_attribute_specs();
        let _ = client.register_schema(&specs).await?;
        Ok(Self {
            backend: DbBackend::Remote(client),
        })
    }

    /// Returns `true` when backed by a remote `mesodb-server`.
    #[must_use]
    pub fn is_remote(&self) -> bool {
        match &self.backend {
            DbBackend::Embedded(_) => false,
            #[cfg(feature = "remote")]
            DbBackend::Remote(_) => true,
        }
    }

    /// Exposes standard rules for caller-constructed ad-hoc queries.
    #[must_use]
    pub fn standard_rules() -> &'static str {
        STANDARD_RULES
    }

    /// Executes a Datalog query and returns native Apache Arrow `RecordBatch`es.
    ///
    /// Both Embedded (`MesoDb::query_with_options`) and Remote (Arrow Flight `do_get`)
    /// return `Ok(Vec::new())` when 0 rows match.
    ///
    /// # Errors
    /// Returns `DbError` on parse, plan, execution, or transport failure.
    pub async fn query_batches(
        &self,
        query_str: &str,
        mut options: QueryOptions,
    ) -> Result<Vec<RecordBatch>, DbError> {
        options.format = OutputFormat::Arrow;
        match &self.backend {
            DbBackend::Embedded(db) => db
                .query_with_options(query_str, options)
                .await
                .map_err(|e| DbError::MesoDb(e.to_string())),
            #[cfg(feature = "remote")]
            DbBackend::Remote(client) => client.query_batches(query_str, options).await,
        }
    }

    /// Evaluates a raw Datalog query string and formats the result as JSON (for user-facing CLI output).
    pub async fn query_json(&self, query_str: &str) -> Result<String, DbError> {
        self.query_json_with_options(query_str, QueryOptions::default())
            .await
    }

    /// Evaluates a Datalog query with explicit `QueryOptions` and formats the result as JSON.
    pub async fn query_json_with_options(
        &self,
        query_str: &str,
        mut options: QueryOptions,
    ) -> Result<String, DbError> {
        match &self.backend {
            DbBackend::Embedded(db) => {
                options.format = OutputFormat::Json;
                db.query_json_with_options(query_str, options)
                    .await
                    .map_err(|e| DbError::MesoDb(e.to_string()))
            }
            #[cfg(feature = "remote")]
            DbBackend::Remote(client) => {
                let ast =
                    parser::parse_query(query_str).map_err(|e| DbError::MesoDb(e.to_string()))?;
                let batches = client.query_batches(query_str, options).await?;
                Ok(formatter::to_json_string_for_query(&batches, &ast))
            }
        }
    }

    /// Evaluates an ad-hoc Datalog query, injecting `STANDARD_RULES` only if rule predicates
    /// or rule bindings (`%`) are detected in the query string.
    pub async fn query_with_rules(&self, query_str: &str) -> Result<String, DbError> {
        let trimmed = query_str.trim();
        if trimmed.contains('%') || contains_rule_call(trimmed) {
            self.query_with_custom_rules(trimmed, STANDARD_RULES).await
        } else {
            self.query_json(trimmed).await
        }
    }

    /// Evaluates a Datalog query with explicit rules provided as an EDN string.
    pub async fn query_with_custom_rules(
        &self,
        query_str: &str,
        rules_str: &str,
    ) -> Result<String, DbError> {
        let prepared = inject_rules_binding_if_missing(query_str);
        let options = QueryOptions {
            rules: Some(rules_str.to_string()),
            format: OutputFormat::Json,
            ..Default::default()
        };
        self.query_json_with_options(&prepared, options).await
    }

    /// Returns the MesoDB logical/physical execution plan for a query without executing scans.
    pub async fn explain(&self, query_str: &str, options: QueryOptions) -> Result<String, DbError> {
        match &self.backend {
            DbBackend::Embedded(db) => db
                .explain(query_str, options)
                .map_err(|e| DbError::MesoDb(e.to_string())),
            #[cfg(feature = "remote")]
            DbBackend::Remote(client) => client.explain(query_str, options).await,
        }
    }

    /// Atomically transacts a chunk of concrete `Fact`s.
    ///
    /// Uses `MesoDb::transact` locally and Arrow Flight `do_put` (`WireBatchBuilder`) remotely.
    /// Returns the number of datoms/facts written.
    pub async fn transact_facts(&self, facts: Vec<Fact>) -> Result<usize, DbError> {
        if facts.is_empty() {
            return Ok(0);
        }
        match &self.backend {
            DbBackend::Embedded(db) => {
                let report = db
                    .transact(facts)
                    .await
                    .map_err(|e| DbError::MesoDb(e.to_string()))?;
                Ok(report.datoms_written)
            }
            #[cfg(feature = "remote")]
            DbBackend::Remote(client) => {
                let (_tx_id, count) = client.transact_facts(facts, None).await?;
                Ok(count)
            }
        }
    }

    /// Atomically transacts expressive `TxOp`s (`TempId`, `LookupRef`, `Cas`, `RetractEntity`).
    ///
    /// Uses `MesoDb::transact_ops` locally and REST `POST /api/v1/transact` remotely.
    pub async fn transact_ops(&self, ops: Vec<TxOp>) -> Result<usize, DbError> {
        if ops.is_empty() {
            return Ok(0);
        }
        match &self.backend {
            DbBackend::Embedded(db) => {
                let report = db
                    .transact_ops(ops)
                    .await
                    .map_err(|e| DbError::MesoDb(e.to_string()))?;
                Ok(report.datoms_written)
            }
            #[cfg(feature = "remote")]
            DbBackend::Remote(client) => {
                let report = client.transact_ops(&ops, None).await?;
                Ok(report.datom_count)
            }
        }
    }

    /// Flushes pending RAM batches to Parquet and Tier-1 indexes.
    pub async fn flush(&self) -> Result<(), DbError> {
        match &self.backend {
            DbBackend::Embedded(db) => db.flush().await.map_err(|e| DbError::MesoDb(e.to_string())),
            #[cfg(feature = "remote")]
            DbBackend::Remote(client) => client.flush().await,
        }
    }

    /// Flushes and compacts bitemporal Parquet files.
    pub async fn compact(&self) -> Result<(), DbError> {
        match &self.backend {
            DbBackend::Embedded(db) => db
                .compact()
                .await
                .map_err(|e| DbError::MesoDb(e.to_string())),
            #[cfg(feature = "remote")]
            DbBackend::Remote(client) => client.compact().await,
        }
    }

    /// Physically erases an entity across all storage tiers.
    pub async fn evict(&self, entity_id: u64) -> Result<(), DbError> {
        match &self.backend {
            DbBackend::Embedded(db) => db
                .evict(entity_id)
                .await
                .map_err(|e| DbError::MesoDb(e.to_string())),
            #[cfg(feature = "remote")]
            DbBackend::Remote(client) => client.evict(entity_id).await,
        }
    }

    /// Cleanly flushes and shuts down the embedded background worker and WAL flusher.
    /// No-op for remote connections.
    pub async fn shutdown(&self) -> Result<(), DbError> {
        match &self.backend {
            DbBackend::Embedded(db) => db
                .shutdown()
                .await
                .map_err(|e| DbError::MesoDb(e.to_string())),
            #[cfg(feature = "remote")]
            DbBackend::Remote(_) => Ok(()),
        }
    }
}

fn inject_rules_binding_if_missing(query_str: &str) -> String {
    let trimmed = query_str.trim();
    if !trimmed.contains(":in")
        && (trimmed.contains('%') || contains_rule_call(trimmed))
        && let Some(pos) = trimmed.find(":where")
    {
        let (head, tail) = trimmed.split_at(pos);
        return format!("{head} :in $ % {tail}");
    }
    trimmed.to_string()
}

#[must_use]
fn contains_rule_call(query: &str) -> bool {
    query.contains("calls_rule")
        || query.contains("calls_transitive")
        || query.contains("calls_internal")
        || query.contains("calls_internal_transitive")
        || query.contains("parent_rule")
        || query.contains("parent_transitive")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arrow_decode::collect_single_string_col;
    use mesodb_core::types::Value;
    use tempfile::tempdir;

    async fn setup_db() -> LenaDb {
        let dir = tempdir().unwrap();
        LenaDb::open(dir.path().join("test_db.db")).unwrap()
    }

    #[test]
    fn test_contains_rule_call() {
        assert!(contains_rule_call("[:find ?e :where (calls_rule ?a ?b)]"));
        assert!(contains_rule_call("(calls_internal_transitive ?a ?b)"));
        assert!(contains_rule_call("(parent_transitive ?p ?c)"));
        assert!(!contains_rule_call(
            "[:find ?e :where [?e :entity/type :type/module]]"
        ));
    }

    #[tokio::test]
    async fn test_query_batches_and_json() {
        let db = setup_db().await;

        db.transact_facts(vec![Fact {
            e: 1,
            ident: ":symbol/name".into(),
            v: Value::String("main_func".into()),
            op: true,
            cas_old_v: None,
            valid_time: None,
        }])
        .await
        .unwrap();

        let query = "[:find ?name :where [1 :symbol/name ?name]]";
        let batches = db
            .query_batches(query, QueryOptions::default())
            .await
            .unwrap();
        assert_eq!(collect_single_string_col(&batches), vec!["main_func"]);

        let json = db.query_json(query).await.unwrap();
        assert!(json.contains("main_func"));

        db.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn test_query_with_rules_auto_injects() {
        let db = setup_db().await;

        db.transact_facts(vec![Fact {
            e: 200,
            ident: ":parent/entity".into(),
            v: Value::Ref(100),
            op: true,
            cas_old_v: None,
            valid_time: None,
        }])
        .await
        .unwrap();

        let query = "[:find ?child :where (parent_rule 100 ?child)]";
        let res = db.query_with_rules(query).await.unwrap();
        assert!(res.contains("200"));

        db.shutdown().await.unwrap();
    }
}
