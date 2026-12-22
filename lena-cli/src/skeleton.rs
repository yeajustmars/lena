// lena-cli/src/skeleton.rs

#![deny(warnings)]
#![warn(clippy::all, clippy::pedantic)]

use anyhow::Result;
use lena_core::{
    db::LenaDb,
    skeleton::{SkeletonFormat, generate_skeleton},
};
use std::sync::Arc;

pub async fn run(
    db: &Arc<LenaDb>,
    fqsn: &str,
    depth: usize,
    format: &str,
    by_callee: bool,
    include_external: bool,
) -> Result<()> {
    let skel_format = match format.to_lowercase().as_str() {
        "dot" => SkeletonFormat::Dot,
        "indented" | "text" => SkeletonFormat::Indented,
        "mermaid" => SkeletonFormat::Mermaid,
        _ => anyhow::bail!("Invalid format. Use 'indented', 'mermaid', or 'dot'."),
    };

    let output =
        generate_skeleton(db, fqsn, depth, skel_format, by_callee, include_external).await?;
    println!("{output}");
    Ok(())
}
