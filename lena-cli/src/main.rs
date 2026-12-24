// lena-cli/src/main.rs

mod adapter;
mod callees;
mod callers;
mod doc;
mod index;
mod list;
mod prompt;
mod query;
mod skeleton;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use lena_core::{config::LenaConfig, db::LenaDb, state::IndexMode};
use std::{path::PathBuf, sync::Arc};
use tracing::Level;
use tracing_subscriber::FmtSubscriber;

#[derive(Parser)]
#[command(name = "lena")]
#[command(author, version, about = "Universal Codebase AST/IR Graph Engine", long_about = None)]
struct Cli {
    /// Turn on verbose logging
    #[arg(short, long, global = true)]
    verbose: bool,

    /// Path to the local embedded Lena database directory (defaults to lena.toml or .lena/db)
    #[arg(long, global = true)]
    db_path: Option<PathBuf>,

    /// Remote MesoDB REST base URL (e.g. http://127.0.0.1:8080; requires `--features remote`)
    #[arg(long, global = true)]
    db_url: Option<String>,

    /// Remote MesoDB Arrow Flight gRPC URL (e.g. http://127.0.0.1:50051; requires `--features remote`)
    #[arg(long, global = true)]
    flight_url: Option<String>,

    /// Bearer API key for remote MesoDB authentication (overrides MESODB_API_KEY env var)
    #[arg(long, global = true)]
    api_key: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Manage language adapters (list, install)
    Adapter {
        /// Action to perform: 'list' or 'install'
        action: String,
        /// Adapter name to install (e.g., 'rust', 'go')
        name: Option<String>,
    },
    /// Show all functions called by the given symbol (transitively by default)
    Callees {
        /// The Fully Qualified Symbol Name
        fqsn: String,
        /// Only return direct (1-hop) callees
        #[arg(long)]
        direct: bool,
        /// Include external library/stdlib stubs
        #[arg(long)]
        include_external: bool,
    },
    /// Show all functions that call the given symbol (transitively by default)
    Callers {
        /// The Fully Qualified Symbol Name
        fqsn: String,
        /// Only return direct (1-hop) callers
        #[arg(long)]
        direct: bool,
        /// Include external library/stdlib stubs
        #[arg(long)]
        include_external: bool,
    },
    /// Validate adapters, configuration, and optional remote MesoDB connectivity
    Check {
        /// Target directory to check
        #[arg(default_value = ".")]
        target: PathBuf,
    },
    /// Generate shell completion scripts
    Completion {
        /// The shell to generate the script for (bash, elvish, fish, powershell, zsh)
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Generate static HTML documentation from the indexed codebase
    Doc {
        /// Output directory for the static site
        #[arg(short, long, default_value = "docs")]
        out: PathBuf,
        /// Documentation format: book, single-page, or mdbook
        #[arg(short, long, default_value = "book")]
        format: String,
        /// Optional path to custom CSS file to override default styles
        #[arg(long)]
        css: Option<PathBuf>,
        /// Generate a GitHub Pages deployment workflow
        #[arg(long)]
        github_actions: bool,
    },
    /// Index a codebase by running available adapters
    Index {
        /// Target directory to index
        #[arg(default_value = ".")]
        target: PathBuf,
        /// Maximum number of concurrent adapter subprocesses (defaults to host-aware dynamic budget)
        #[arg(long)]
        concurrency: Option<usize>,
        /// Total CPU worker thread budget shared across concurrent adapters (defaults to host-aware budget)
        #[arg(short = 'j', long = "threads")]
        threads: Option<usize>,
        /// Specific adapter(s) to run (e.g., -a rust -a python)
        #[arg(short = 'a', long = "adapter", required_unless_present = "all")]
        adapters: Option<Vec<String>>,
        /// Run all installed adapters registered in lena.toml
        #[arg(short = 'A', long, conflicts_with = "adapters")]
        all: bool,
        /// Continue an interrupted or partially failed run from .lena/state/
        #[arg(long)]
        resume: bool,
        /// Force-process all discovered files, ignoring cached unchanged status while reusing EntityIds
        #[arg(long, visible_alias = "overwrite", conflicts_with = "resume")]
        force: bool,
        /// Exit non-zero if any adapter reports failed files, error diagnostics, or validation errors (CI mode)
        #[arg(long)]
        strict: bool,
        /// Run the full adapter and validation pipeline without writing to the database
        #[arg(long)]
        dry_run: bool,
    },
    /// List available Fully Qualified Symbol Names (FQSNs) in the database
    List {
        /// Optional regex pattern to filter the symbol list
        #[arg(short, long)]
        filter: Option<String>,
        /// List all symbols in the database
        #[arg(short, long)]
        all: bool,
        /// Include external library/stdlib stubs
        #[arg(long)]
        include_external: bool,
        /// Maximum number of symbols to return
        #[arg(long)]
        limit: Option<usize>,
        /// Offset into the sorted symbol list
        #[arg(long)]
        offset: Option<usize>,
    },
    /// Export an entity as LLM Context
    Prompt {
        /// The Fully Qualified Symbol Name
        fqsn: String,
        /// Format to export (xml, md, or template)
        #[arg(short, long, default_value = "xml")]
        format: String,
        /// Path to custom Jinja2 template file (required if format is 'template')
        #[arg(short, long)]
        template: Option<PathBuf>,
        /// Override prompt traversal depth
        #[arg(long)]
        depth: Option<usize>,
        /// Include full implementation source for all symbols in the prompt subgraph
        #[arg(long)]
        include_source: bool,
        /// Regex patterns matching symbol names to include full source
        #[arg(long)]
        source_pattern: Option<Vec<String>>,
        /// Namespace prefixes to include full source
        #[arg(long)]
        source_ns: Option<Vec<String>>,
        /// Omit docstrings from the prompt context
        #[arg(long)]
        no_docs: bool,
        /// Omit call-site linkages from the prompt context
        #[arg(long)]
        no_call_sites: bool,
        /// Include external library/stdlib stubs in traversal and call sites
        #[arg(long)]
        include_external: bool,
        /// Hard token limit guardrail
        #[arg(long)]
        max_tokens: Option<usize>,
    },
    /// Query the graph using Datalog
    Query {
        /// Datalog query string
        query: String,
        /// Print the query planner explanation instead of executing
        #[arg(long)]
        explain: bool,
    },
    /// Generate a hierarchical call-graph skeleton for a symbol
    Skeleton {
        /// Fully Qualified Symbol Name (e.g., rust:crate::module::func)
        fqsn: String,
        /// Maximum traversal depth (default: 3)
        #[arg(short, long, default_value_t = 3)]
        depth: usize,
        /// Output format: indented (default), mermaid, or dot
        #[arg(long, default_value = "indented")]
        format: String,
        /// Invert traversal: show who calls this symbol (upstream) rather than who it calls
        #[arg(long)]
        by_callee: bool,
        /// Include external library/stdlib stubs in the skeleton
        #[arg(long)]
        include_external: bool,
    },
    /// Export an entire directory of source code into a single context file
    Snapshot {
        /// The path to the directory (or file) to export
        path: PathBuf,
        /// The output format: markdown or xml
        #[arg(short, long, default_value = "markdown")]
        format: String,
        /// Optional path to save the output file directly
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Exclude files or directories matching Unix globs (repeatable, e.g. -x "*.lock" -x "tests/**")
        #[arg(short = 'x', long = "exclude-file")]
        exclude_files: Vec<String>,
        /// Exclude relative paths matching Rust regex patterns (repeatable, e.g. -X "_test\\.rs$")
        #[arg(short = 'X', long = "exclude-pattern")]
        exclude_patterns: Vec<String>,
        /// Include only files matching Unix globs (repeatable, e.g. -i "src/**/*.rs" -i "Cargo.toml")
        #[arg(short = 'i', long = "include-file")]
        include_files: Vec<String>,
        /// Include only relative paths matching Rust regex patterns (repeatable, e.g. -I "\\.rs$")
        #[arg(short = 'I', long = "include-pattern")]
        include_patterns: Vec<String>,
    },
}

fn normalize_embedded_db_path(path: &std::path::Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    };

    let mut cleaned = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                cleaned.pop();
            }
            other => cleaned.push(other.as_os_str()),
        }
    }

    let mut tail = Vec::new();
    let mut cursor = cleaned.as_path();
    while let Some(name) = cursor.file_name() {
        if let Ok(canonical_existing) = std::fs::canonicalize(cursor) {
            let mut resolved = canonical_existing;
            for seg in tail.into_iter().rev() {
                resolved.push(seg);
            }
            return resolved;
        }
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
    }

    if let Ok(canonical_root) = std::fs::canonicalize(cursor) {
        let mut resolved = canonical_root;
        for seg in tail.into_iter().rev() {
            resolved.push(seg);
        }
        return resolved;
    }

    cleaned
}

fn compute_backend_descriptor(cli: &Cli, config: &LenaConfig) -> String {
    let http_url = cli
        .db_url
        .clone()
        .or_else(|| config.database.http_url.clone());
    let flight_url = cli
        .flight_url
        .clone()
        .or_else(|| config.database.flight_url.clone());

    if http_url.is_some() || flight_url.is_some() {
        format!(
            "remote:{}|{}",
            http_url.unwrap_or_default().trim_end_matches('/'),
            flight_url.unwrap_or_default().trim_end_matches('/'),
        )
    } else {
        let db_path = cli
            .db_path
            .clone()
            .unwrap_or_else(|| PathBuf::from(&config.database.path));
        let canonical = normalize_embedded_db_path(&db_path);
        format!("embedded:{}", canonical.display())
    }
}

async fn open_db(cli: &Cli, config: &LenaConfig) -> Result<Arc<LenaDb>> {
    let http_url = cli
        .db_url
        .clone()
        .or_else(|| config.database.http_url.clone());
    let flight_url = cli
        .flight_url
        .clone()
        .or_else(|| config.database.flight_url.clone());

    if http_url.is_some() || flight_url.is_some() {
        #[cfg(feature = "remote")]
        {
            let http = http_url.ok_or_else(|| {
                anyhow::anyhow!(
                    "Remote mode requires `--db-url` (or `database.http_url` in lena.toml)"
                )
            })?;
            let flight = flight_url.ok_or_else(|| {
                anyhow::anyhow!(
                    "Remote mode requires `--flight-url` (or `database.flight_url` in lena.toml)"
                )
            })?;
            let api_key = cli
                .api_key
                .clone()
                .or_else(|| config.database.api_key.clone())
                .or_else(|| {
                    config
                        .database
                        .api_key_env
                        .as_deref()
                        .and_then(|var| std::env::var(var).ok())
                });

            let remote_cfg = lena_core::remote::RemoteConfig {
                http_url: http,
                flight_url: flight,
                api_key,
                query_timeout_ms: config.database.query_timeout_ms,
            };
            return Ok(Arc::new(LenaDb::connect_remote(remote_cfg).await?));
        }

        #[cfg(not(feature = "remote"))]
        {
            anyhow::bail!(
                "Remote MesoDB URL configured, but this `lena` binary was built without remote support. \
                 Recompile with `cargo build --features remote`."
            );
        }
    }

    let db_path = cli
        .db_path
        .clone()
        .unwrap_or_else(|| PathBuf::from(&config.database.path));
    if let Some(parent) = db_path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }

    Ok(Arc::new(LenaDb::open(&db_path)?))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    let log_level = if cli.verbose {
        Level::DEBUG
    } else {
        Level::INFO
    };
    let subscriber = FmtSubscriber::builder().with_max_level(log_level).finish();
    tracing::subscriber::set_global_default(subscriber).expect("Setting default subscriber failed");

    // Commands that do not require opening the database
    match &cli.command {
        Commands::Adapter { action, name } => {
            return adapter::run(action, name.as_deref()).await;
        }
        Commands::Completion { shell } => {
            let mut cmd = Cli::command();
            let bin_name = cmd.get_name().to_string();
            clap_complete::generate(*shell, &mut cmd, bin_name, &mut std::io::stdout());
            return Ok(());
        }
        Commands::Snapshot {
            path,
            format,
            out,
            exclude_files,
            exclude_patterns,
            include_files,
            include_patterns,
        } => {
            use lena_core::exporter::{
                ExportFormat, SnapshotFilterOptions, export_directory_with_options,
            };

            let export_fmt = match format.to_lowercase().as_str() {
                "xml" => ExportFormat::Xml,
                "markdown" | "md" => ExportFormat::Markdown,
                _ => anyhow::bail!("Invalid format. Use 'markdown' or 'xml'."),
            };

            let filters = SnapshotFilterOptions {
                include_files: include_files.clone(),
                include_patterns: include_patterns.clone(),
                exclude_files: exclude_files.clone(),
                exclude_patterns: exclude_patterns.clone(),
            };

            let content = export_directory_with_options(path, export_fmt, &filters)?;
            if let Some(out_path) = out {
                std::fs::write(out_path, content)?;
                println!("Snapshot successfully exported to {}", out_path.display());
            } else {
                println!("{content}");
            }
            return Ok(());
        }
        _ => {}
    }

    let config = LenaConfig::load(std::env::current_dir().ok().as_deref())?;

    if let Commands::Check { target } = &cli.command {
        println!(
            "Validating Leña v{} configuration and adapters for target: {}",
            env!("CARGO_PKG_VERSION"),
            target.display()
        );
        println!("Configuration loaded successfully.");
        println!(
            "Total registered adapters: {}",
            config.adapters.registered.len()
        );

        let mut sorted: Vec<(&String, &lena_core::config::AdapterDefinition)> =
            config.adapters.registered.iter().collect();
        sorted.sort_by_key(|(lang, _)| *lang);

        let mut checked_bins = std::collections::HashMap::<PathBuf, Option<String>>::new();
        for (lang, def) in sorted {
            if let Some(bin_path) = adapter::resolve_binary(&def.command) {
                let raw_ver = if let Some(cached) = checked_bins.get(&bin_path) {
                    cached.clone()
                } else {
                    let fetched = adapter::get_adapter_version(&bin_path).await;
                    checked_bins.insert(bin_path.clone(), fetched.clone());
                    fetched
                };
                let ver_label = raw_ver.as_deref().unwrap_or("unknown version");
                println!("  ✔ [{lang}] {} ({ver_label})", bin_path.display());

                if let Some(ref raw) = raw_ver
                    && let Some(warn_msg) = adapter::format_version_drift_warning(
                        &def.command,
                        env!("CARGO_PKG_VERSION"),
                        raw,
                    )
                {
                    tracing::warn!("{warn_msg}");
                }
            } else {
                println!("  - [{lang}] '{}' not installed", def.command);
            }
        }

        if cli.db_url.is_some()
            || config.database.http_url.is_some()
            || cli.flight_url.is_some()
            || config.database.flight_url.is_some()
        {
            let db = open_db(&cli, &config).await?;
            println!("Remote MesoDB connection and UIR schema check: OK");
            db.shutdown().await?;
        }
        return Ok(());
    }

    let backend_descriptor = compute_backend_descriptor(&cli, &config);
    let verbose = cli.verbose;
    let db = open_db(&cli, &config).await?;

    let cmd_result: Result<()> = match cli.command {
        Commands::List {
            filter,
            all,
            include_external,
            limit,
            offset,
        } => list::run(&db, filter.as_deref(), all, include_external, limit, offset).await,
        Commands::Doc {
            out,
            format,
            css,
            github_actions,
        } => doc::run(&db, &out, &format, css.as_ref(), github_actions).await,
        Commands::Index {
            target,
            concurrency,
            threads,
            adapters,
            all,
            resume,
            force,
            strict,
            dry_run,
        } => {
            let mode = if force {
                IndexMode::Force
            } else if resume {
                IndexMode::Resume
            } else {
                IndexMode::Incremental
            };

            index::run(
                &db,
                index::IndexOptions {
                    target,
                    concurrency,
                    threads,
                    explicit_adapters: adapters,
                    run_all: all,
                    dry_run,
                    mode,
                    strict,
                    verbose,
                    backend_descriptor,
                    config: config.adapters,
                    report_config: config.report,
                },
            )
            .await
        }
        Commands::Prompt {
            fqsn,
            format,
            template,
            depth,
            include_source,
            source_pattern,
            source_ns,
            no_docs,
            no_call_sites,
            include_external,
            max_tokens,
        } => {
            let mut prompt_cfg = config.prompt;
            if let Some(d) = depth {
                prompt_cfg.depth = d;
            }
            if include_source {
                prompt_cfg.include_source = true;
            }
            if let Some(p) = source_pattern {
                prompt_cfg.source_patterns = p;
            }
            if let Some(ns) = source_ns {
                prompt_cfg.source_namespaces = ns;
            }
            if no_docs {
                prompt_cfg.include_docs = false;
            }
            if no_call_sites {
                prompt_cfg.call_sites = false;
            }
            if include_external {
                prompt_cfg.include_external = true;
            }
            if let Some(m) = max_tokens {
                prompt_cfg.max_tokens = Some(m);
            }
            prompt::run(&db, &fqsn, &format, template.as_ref(), prompt_cfg).await
        }
        Commands::Skeleton {
            fqsn,
            depth,
            format,
            by_callee,
            include_external,
        } => skeleton::run(&db, &fqsn, depth, &format, by_callee, include_external).await,
        Commands::Query { query: q, explain } => query::run(&db, &q, explain).await,
        Commands::Callers {
            fqsn,
            direct,
            include_external,
        } => callers::run(&db, &fqsn, direct, include_external).await,
        Commands::Callees {
            fqsn,
            direct,
            include_external,
        } => callees::run(&db, &fqsn, direct, include_external).await,
        Commands::Adapter { .. }
        | Commands::Check { .. }
        | Commands::Completion { .. }
        | Commands::Snapshot { .. } => unreachable!(),
    };

    // Always flush and cleanly shut down MesoDB's background worker before exiting
    let shutdown_res = db.shutdown().await;
    cmd_result?;
    shutdown_res?;
    Ok(())
}
