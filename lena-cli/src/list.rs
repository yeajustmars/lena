// lena-cli/src/list.rs

//! Symbol Listing and Discovery (Arrow `RecordBatch` Pipeline).

#![deny(warnings)]
#![warn(clippy::all, clippy::pedantic)]

use anyhow::Result;
use lena_core::{
    arrow_decode::collect_single_string_col,
    db::{LenaDb, QueryOptions},
};
use regex::Regex;
use std::{fmt::Write, sync::Arc};

pub async fn run(
    db: &Arc<LenaDb>,
    filter: Option<&str>,
    all: bool,
    include_external: bool,
    limit: Option<usize>,
    offset: Option<usize>,
) -> Result<()> {
    if filter.is_none() && !all && limit.is_none() {
        println!(
            "By default, `lena list` requires a filter, `--limit`, or `--all` to prevent overwhelming the terminal.\n"
        );
        println!("Examples:");
        println!("  lena list --filter \"^rust:.*::test_\"    # Find all Rust test functions");
        println!("  lena list --limit 50                    # Show first 50 internal symbols");
        println!("  lena list --all                         # Dump all internal symbols");
        println!("  lena list --all --include-external      # Include external stubs");
        return Ok(());
    }

    let mut query = String::from("[:find ?fqsn :where [?e :symbol/fqsn ?fqsn]");
    if !include_external {
        query.push_str(" (not [?e :symbol/external true])");
    }
    query.push_str(" :order-by [[?fqsn :asc]]");

    // Push pagination into MesoDB when no client-side regex filter is active
    if filter.is_none() {
        if let Some(lim) = limit {
            let _ = write!(query, " :limit {lim}");
        }
        if let Some(off) = offset {
            let _ = write!(query, " :offset {off}");
        }
    }
    query.push(']');

    let batches = db.query_batches(&query, QueryOptions::default()).await?;
    let mut fqsns = collect_single_string_col(&batches);
    fqsns.dedup();

    if let Some(pattern) = filter {
        let re = Regex::new(pattern)?;
        fqsns.retain(|f| re.is_match(f));
        if let Some(off) = offset {
            if off >= fqsns.len() {
                fqsns.clear();
            } else {
                fqsns.drain(..off);
            }
        }
        if let Some(lim) = limit {
            fqsns.truncate(lim);
        }
    }

    if fqsns.is_empty() {
        println!("No symbols found matching the criteria.");
        return Ok(());
    }

    for fqsn in fqsns {
        println!("{fqsn}");
    }

    Ok(())
}
