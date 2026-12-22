// lena-cli/src/query.rs

#![deny(warnings)]
#![warn(clippy::all, clippy::pedantic)]

use anyhow::Result;
use lena_core::db::{LenaDb, QueryOptions};
use std::sync::Arc;

pub async fn run(db: &Arc<LenaDb>, query: &str, explain: bool) -> Result<()> {
    if explain {
        let plan = db.explain(query, QueryOptions::default()).await?;
        println!("{plan}");
    } else {
        let json = db.query_with_rules(query).await?;
        println!("{json}");
    }
    Ok(())
}
