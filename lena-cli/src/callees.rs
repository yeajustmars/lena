// lena-cli/src/callers.rs

#![deny(warnings)]
#![warn(clippy::all, clippy::pedantic)]

use anyhow::Result;
use lena_core::{
    db::{LenaDb, QueryInput, QueryOptions, Value},
    rules::{RULES_CALLS_ALL_TRANSITIVE, RULES_CALLS_INTERNAL_TRANSITIVE},
};
use std::sync::Arc;

pub async fn run(db: &Arc<LenaDb>, fqsn: &str, direct: bool, include_external: bool) -> Result<()> {
    let (query, rules) = match (direct, include_external) {
        (true, false) => (
            "[:find ?callee_fqsn
              :in $ ?source_fqsn
              :where
              [?caller :symbol/fqsn ?source_fqsn]
              [?cs :entity/type :type/call-site]
              [?cs :call/caller ?caller]
              [?cs :call/callee ?callee]
              [?callee :symbol/fqsn ?callee_fqsn]
              (not [?callee :symbol/external true])]",
            None,
        ),
        (true, true) => (
            "[:find ?callee_fqsn
              :in $ ?source_fqsn
              :where
              [?caller :symbol/fqsn ?source_fqsn]
              [?cs :entity/type :type/call-site]
              [?cs :call/caller ?caller]
              [?cs :call/callee ?callee]
              [?callee :symbol/fqsn ?callee_fqsn]]",
            None,
        ),
        (false, false) => (
            "[:find ?callee_fqsn
              :in $ % ?source_fqsn
              :where
              [?caller :symbol/fqsn ?source_fqsn]
              (calls_internal_transitive ?caller ?callee)
              [?callee :symbol/fqsn ?callee_fqsn]]",
            Some(RULES_CALLS_INTERNAL_TRANSITIVE.to_string()),
        ),
        (false, true) => (
            "[:find ?callee_fqsn
              :in $ % ?source_fqsn
              :where
              [?caller :symbol/fqsn ?source_fqsn]
              (calls_transitive ?caller ?callee)
              [?callee :symbol/fqsn ?callee_fqsn]]",
            Some(RULES_CALLS_ALL_TRANSITIVE.to_string()),
        ),
    };

    let opts = QueryOptions {
        rules,
        inputs: vec![QueryInput::Scalar(Value::String(fqsn.to_string()))],
        ..Default::default()
    };

    let json = db.query_json_with_options(query, opts).await?;
    println!("{json}");
    Ok(())
}
