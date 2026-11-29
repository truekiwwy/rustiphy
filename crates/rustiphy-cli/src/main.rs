mod bench;
mod index;
mod mcp;
mod semantic;
mod setup;
mod view;
mod watch;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use rustiphy_compact::dsl::Summaries;
use rustiphy_compact::{SliceQuery, TraversalDirection, skeletonize_file, slice_subgraph};
use rustiphy_core::Lang;
use rustiphy_core::scan::read_source;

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
        /// Symbol names, qualified names, node ids or file paths.
        #[arg(required = true)]
        symbols: Vec<String>,
        #[arg(long, default_value_t = 2)]
        depth: usize,
        #[arg(long, default_value_t = 1500)]
        budget: usize,
        #[arg(long, value_enum, default_value_t = Direction::Both)]
        direction: Direction,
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
    /// Register the MCP server and the rustiphy skill with every AI agent on this machine.
    Setup,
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

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let command = Cli::parse().command;
    // `cargo install` runs no post-install step: the first launch of a version does it.
    if !matches!(command, Command::Setup) {
        setup::auto();
    }
    match command {
        Command::Build {
            path,
            semantic,
            llm,
        } => semantic::build(&path, semantic, &llm).await,
        Command::Enrich { path, llm } => semantic::enrich_index(&path, &llm).await,
        Command::Mcp { path } => mcp::run(&path).await,
        Command::View {
            path,
            port,
            no_open,
        } => view::run(&path, port, !no_open).await,
        Command::Watch { path } => watch::run(&path).await,
        Command::Query {
            symbols,
            depth,
            budget,
            direction,
            path,
        } => query(&path, symbols, depth, budget, direction.into()),
        Command::Skeleton { file, focus } => skeleton(&file, &focus),
        Command::Bench { path } => bench::run(&path),
        Command::Setup => setup::run(),
    }
}

fn query(
    path: &Path,
    seeds: Vec<String>,
    max_depth: usize,
    token_budget: usize,
    direction: TraversalDirection,
) -> Result<()> {
    let root = index::repo_root(path)?;
    let (g, store) = index::load(&root)?;
    // Cache reads only: a query never waits on the network.
    let summaries = match &store {
        Some(store) => rustiphy_llm::cached_summaries(&g, store)?,
        None => Summaries::default(),
    };
    let r = slice_subgraph(
        &g,
        &SliceQuery {
            seeds,
            max_depth,
            token_budget,
            direction,
            repo: index::repo_name(&root),
            summaries,
        },
    );
    for s in &r.unresolved {
        eprintln!("[query] no symbol matches {s}");
    }
    anyhow::ensure!(!r.seeds.is_empty(), "no symbol matched");
    print!("{}", r.dsl);
    Ok(())
}

fn skeleton(file: &Path, focus: &[String]) -> Result<()> {
    let lang = Lang::from_path(file)
        .with_context(|| format!("unsupported file type: {}", file.display()))?;
    let src = read_source(file)?;
    let r = skeletonize_file(&src, lang, focus)?;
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
