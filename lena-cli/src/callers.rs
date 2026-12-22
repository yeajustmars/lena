// lena-cli/src/callers.rs

#![deny(warnings)]
#![warn(clippy::all, clippy::pedantic)]

use std::sync::Arc;

use anyhow::Result;

use lena_core::{
    db::{LenaDb, QueryInput, QueryOptions, Value},
    rules::{RULES_CALLS_ALL_TRANSITIVE, RULES_CALLS_INTERNAL_TRANSITIVE},
};

pub async fn run(db: &Arc<LenaDb>, fqsn: &str, direct: bool, include_external: bool) -> Result<()> {
    let (query, rules) = match (direct, include_external) {
        (true, false) => (
            "[:find ?caller_fqsn
              :in $ ?target_fqsn
              :where
              [?callee :symbol/fqsn ?target_fqsn]
              [?cs :entity/type :type/call-site]
              [?cs :call/callee ?callee]
              [?cs :call/caller ?caller]
              [?caller :symbol/fqsn ?caller_fqsn]
              (not [?caller :symbol/external true])]",
            None,
        ),
        (true, true) => (
            "[:find ?caller_fqsn
              :in $ ?target_fqsn
              :where
              [?callee :symbol/fqsn ?target_fqsn]
              [?cs :entity/type :type/call-site]
              [?cs :call/callee ?callee]
              [?cs :call/caller ?caller]
              [?caller :symbol/fqsn ?caller_fqsn]]",
            None,
        ),
        (false, false) => (
            "[:find ?caller_fqsn
              :in $ % ?target_fqsn
              :where
              [?callee :symbol/fqsn ?target_fqsn]
              (calls_internal_transitive ?caller ?callee)
              [?caller :symbol/fqsn ?caller_fqsn]]",
            Some(RULES_CALLS_INTERNAL_TRANSITIVE.to_string()),
        ),
        (false, true) => (
            "[:find ?caller_fqsn
              :in $ % ?target_fqsn
              :where
              [?callee :symbol/fqsn ?target_fqsn]
              (calls_transitive ?caller ?callee)
              [?caller :symbol/fqsn ?caller_fqsn]]",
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
