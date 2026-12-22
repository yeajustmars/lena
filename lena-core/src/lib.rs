//#![deny(warnings)]
//#![warn(clippy::all, clippy::pedantic)]
// TODO: turn on pedantic and fix all warnings and issues

pub mod arrow_decode;
pub mod config;
pub mod db;
pub mod docgen;
pub mod exporter;
pub mod ingest;
#[cfg(feature = "remote")]
pub mod remote;
pub mod report;
pub mod rules;
pub mod schema;
pub mod skeleton;

pub use mesodb_core::{
    db::{QueryInput, QueryOptions},
    types::Value,
};
