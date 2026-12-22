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
use lena_core::{config::LenaConfig, db::LenaDb};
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
        /// Maximum number of concurrent subprocesses (default: 16)
        #[arg(long, default_value = "16")]
        concurrency: usize,
        /// Specific adapter(s) to run (e.g., -a rust -a python)
        #[arg(short = 'a', long = "adapter", required_unless_present = "all")]
        adapters: Option<Vec<String>>,
        /// Run all installed adapters registered in lena.toml
        #[arg(short = 'A', long, conflicts_with = "adapters")]
        all: bool,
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
    },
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
        Commands::Snapshot { path, format, out } => {
            use lena_core::exporter::{ExportFormat, export_directory};

            let export_fmt = match format.to_lowercase().as_str() {
                "xml" => ExportFormat::Xml,
                "markdown" | "md" => ExportFormat::Markdown,
                _ => anyhow::bail!("Invalid format. Use 'markdown' or 'xml'."),
            };

            let content = export_directory(path, export_fmt)?;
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
            "Validating Leña configuration and adapters for target: {}",
            target.display()
        );
        println!("Configuration loaded successfully.");
        println!(
            "Total registered adapters: {}",
            config.adapters.registered.len()
        );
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
            adapters,
            all,
            dry_run,
        } => {
            index::run(
                &db,
                index::IndexOptions {
                    target,
                    concurrency,
                    explicit_adapters: adapters,
                    run_all: all,
                    dry_run,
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
