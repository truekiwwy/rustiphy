mod bench;
mod doctor;
mod index;
mod languages;
mod mcp;
mod semantic;
mod setup;
mod view;
mod watch;
mod workspace;

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use rustiphy_compact::dsl::Summaries;
use rustiphy_compact::{SliceQuery, TraversalDirection, skeletonize_with, slice_subgraph};
use rustiphy_core::scan::read_source;
use rustiphy_core::{CodeGraph, LanguageRegistry};
use rustiphy_server::config::{Config, Overrides};

#[derive(Parser)]
#[command(
    name = "rustiphy",
    version,
    about = "Token-efficient code graph for AI agents"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create or refresh the index in `.rustiphy/index.redb`.
    #[command(visible_alias = "index")]
    Build {
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Also summarize new or changed symbols with a local LLM.
        #[arg(long)]
        semantic: bool,
        #[command(flatten)]
        llm: semantic::LlmArgs,
    },
    /// Summarize symbols of an existing index with a local LLM.
    Enrich {
        #[arg(default_value = ".")]
        path: PathBuf,
        #[command(flatten)]
        llm: semantic::LlmArgs,
    },
    /// Serve the code graph to AI agents over MCP (stdio), kept current as files change.
    Mcp {
        #[arg(default_value = ".")]
        path: PathBuf,
        /// Serve every repository of this workspace [default: the one PATH belongs to].
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Serve hosted workspaces to several users over authenticated HTTP.
    ///
    /// Needs RUSTIPHY_MASTER_KEY and RUSTIPHY_ADMIN_TOKEN, 32 characters or more each.
    Serve {
        /// Settings file, see deploy/server.toml.
        #[arg(long)]
        config: Option<PathBuf>,
        /// Address to listen on [default: 127.0.0.1].
        #[arg(long)]
        host: Option<IpAddr>,
        /// Port to listen on, 0 picks a free one [default: 7850].
        #[arg(long)]
        port: Option<u16>,
        /// Folder of the accounts, clones and indexes [default: rustiphy-data].
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Index several local repositories and the links between them.
    Workspace {
        #[command(subcommand)]
        command: workspace::Command,
    },
    /// Explore the code graph in a local web page.
    View {
        #[arg(default_value = ".")]
        path: PathBuf,
        /// First port to try; the next free one is used if taken, 0 picks any.
        #[arg(long, default_value_t = 7842)]
        port: u16,
        /// Do not open a browser.
        #[arg(long)]
        no_open: bool,
    },
    /// Keep the index of a repository up to date as files change.
    Watch {
        /// Repository root.
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Print the compact subgraph around symbols, within a token budget.
    Query {
        #[command(flatten)]
        query: QueryArgs,
        /// Repository root.
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Print a file with function bodies stubbed out.
    Skeleton {
        file: PathBuf,
        /// Functions whose bodies stay intact, comma-separated.
        #[arg(long, value_delimiter = ',')]
        focus: Vec<String>,
    },
    /// Compare token costs with and without rustiphy on a repository.
    Bench {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// List the supported languages, how each is analyzed and which files it claims.
    Languages {
        /// Repository whose `rustiphy.toml` adds languages.
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Check the command, the agent configs and the index. Changes nothing.
    Doctor {
        #[arg(default_value = ".")]
        path: PathBuf,
    },
    /// Register the MCP server and the rustiphy skill with every AI agent on this machine.
    ///
    /// Also done by the first launch of each version, unless RUSTIPHY_NO_AUTO_SETUP=1.
    Setup,
    /// Remove what `setup` added to the AI agents on this machine, and keep automatic setup off.
    Disconnect {
        /// Show what would be removed, change nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Args)]
struct QueryArgs {
    /// Symbol names, qualified names, node ids or file paths.
    #[arg(required = true)]
    symbols: Vec<String>,
    #[arg(long, default_value_t = 2)]
    depth: usize,
    #[arg(long, default_value_t = 900)]
    budget: usize,
    /// One full row per node and edge, with communities.
    #[arg(long)]
    verbose: bool,
    #[arg(long, value_enum, default_value_t = Direction::Both)]
    direction: Direction,
}

impl From<QueryArgs> for SliceQuery {
    fn from(a: QueryArgs) -> Self {
        Self {
            seeds: a.symbols,
            max_depth: a.depth,
            token_budget: a.budget,
            direction: a.direction.into(),
            verbose: a.verbose,
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum Direction {
    Both,
    Callers,
    Callees,
}

impl From<Direction> for TraversalDirection {
    fn from(d: Direction) -> Self {
        match d {
            Direction::Both => Self::Both,
            Direction::Callers => Self::Callers,
            Direction::Callees => Self::Callees,
        }
    }
}

fn main() -> Result<()> {
    let command = Cli::parse().command;
    let serves = matches!(command, Command::Serve { .. });
    // `cargo install` runs no post-install step: the first launch of a version does it.
    // A server has no agent to configure.
    if !serves
        && !matches!(
            command,
            Command::Setup | Command::Disconnect { .. } | Command::Doctor { .. }
        )
    {
        setup::auto();
    }
    let mut runtime = if serves {
        tokio::runtime::Builder::new_multi_thread()
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    runtime.enable_all().build()?.block_on(run(command))
}

async fn run(command: Command) -> Result<()> {
    match command {
        Command::Build {
            path,
            semantic,
            llm,
        } => semantic::build(&path, semantic, &llm).await,
        Command::Enrich { path, llm } => semantic::enrich_index(&path, &llm).await,
        Command::Mcp { path, workspace } => mcp::run(&path, workspace.as_deref()).await,
        Command::Serve {
            config,
            host,
            port,
            data_dir,
        } => {
            let over = Overrides {
                host,
                port,
                data_dir,
            };
            rustiphy_server::run(Config::load(config.as_deref(), over)?).await
        }
        Command::Workspace { command } => workspace::run(command),
        Command::View {
            path,
            port,
            no_open,
        } => view::run(&path, port, !no_open).await,
        Command::Watch { path } => watch::run(&path).await,
        Command::Query { query: q, path } => query(&path, q.into()),
        Command::Skeleton { file, focus } => skeleton(&file, &focus),
        Command::Bench { path } => bench::run(&path),
        Command::Languages { path } => languages::run(&path),
        Command::Doctor { path } => doctor::run(&path),
        Command::Setup => setup::run(),
        Command::Disconnect { dry_run } => setup::disconnect(dry_run),
    }
}

fn query(path: &Path, mut q: SliceQuery) -> Result<()> {
    let root = index::repo_root(path)?;
    let (g, store) = index::load(&root)?;
    // Cache reads only: a query never waits on the network.
    q.summaries = match &store {
        Some(store) => rustiphy_llm::cached_summaries(&g, store)?,
        None => Summaries::default(),
    };
    q.repo = index::repo_name(&root);
    print_slice(&g, &q)
}

fn print_slice(g: &CodeGraph, q: &SliceQuery) -> Result<()> {
    let r = slice_subgraph(g, q);
    for s in &r.unresolved {
        eprintln!("[query] no symbol matches {s}");
    }
    for note in &r.ambiguous {
        eprintln!("[query] {note}");
    }
    anyhow::ensure!(!r.seeds.is_empty(), "no single symbol to show");
    print!("{}", r.dsl);
    Ok(())
}

fn skeleton(file: &Path, focus: &[String]) -> Result<()> {
    let abs = std::path::absolute(file)?;
    // The repository of a lone file is the nearest folder that declares languages.
    let root = abs.ancestors().find(|d| d.join("rustiphy.toml").is_file());
    let registry = match root {
        Some(root) => LanguageRegistry::load(root)?,
        None => LanguageRegistry::builtin(),
    };
    let src = read_source(file)?;
    let name = abs.file_name().unwrap_or_default().to_string_lossy();
    let lang = registry
        .detect(&name, &src)
        .filter(|_| registry.is_candidate(&name))
        .with_context(|| format!("unsupported file type: {}", file.display()))?;
    let r = skeletonize_with(&registry, &src, lang, focus)?;
    print!("{}", r.code);
    eprintln!(
        "[skeleton] {}: {} -> {} tokens (-{:.1}%)",
        file.display(),
        r.original_tokens,
        r.skeleton_tokens,
        r.reduction_pct
    );
    Ok(())
}
