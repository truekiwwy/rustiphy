//! `rustiphy build` and `rustiphy enrich`: the persisted index, plus optional local LLM summaries.

use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use clap::Args;
use rustiphy_core::scan::scan;
use rustiphy_core::{CodeGraph, GraphStore, reconcile};
use rustiphy_llm::{LlmConfig, enrich};

use crate::index::repo_root;

/// LLM settings; unset flags fall back to `RUSTIPHY_LLM_*` variables, then local defaults.
#[derive(Args)]
pub struct LlmArgs {
    /// OpenAI-compatible base URL [default: http://localhost:11434/v1].
    #[arg(long)]
    llm_url: Option<String>,
    /// Model name [default: qwen2.5-coder:7b, else the server's first model].
    #[arg(long)]
    llm_model: Option<String>,
    /// Requests in flight at once.
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
}

impl LlmArgs {
    fn config(&self) -> LlmConfig {
        let mut cfg = LlmConfig::from_env();
        if let Some(url) = &self.llm_url {
            cfg.base_url = url.clone();
        }
        if let Some(model) = &self.llm_model {
            cfg.model = Some(model.clone());
        }
        cfg.concurrency = self.concurrency;
        cfg
    }
}

/// Creates or refreshes `.rustiphy/index.redb`, then summarizes new hashes if asked.
pub async fn build(path: &Path, semantic: bool, llm: &LlmArgs) -> Result<()> {
    let root = repo_root(path)?;
    let started = Instant::now();
    let store = open(&root)?;
    let mut g = match store.load_graph()? {
        Some(mut g) => {
            let changed = reconcile(&mut g, Some(&store), &root)?;
            println!(
                "[build] index up to date ({changed} files changed) in {:.1} ms",
                ms(started)
            );
            g
        }
        None => {
            let scan = scan(&root)?;
            for e in &scan.errors {
                eprintln!("[build] skipped: {e}");
            }
            let g = CodeGraph::build(&scan.files);
            store.save_full_graph(&g, &root)?;
            println!(
                "[build] indexed {} files ({} nodes, {} edges) in {:.1} ms",
                scan.files.len(),
                g.graph().node_count(),
                g.graph().edge_count(),
                ms(started)
            );
            g
        }
    };
    if semantic {
        summarize(&mut g, &root, &store, &llm.config()).await?;
    }
    Ok(())
}

/// Summarizes an existing index without rebuilding it.
pub async fn enrich_index(path: &Path, llm: &LlmArgs) -> Result<()> {
    let root = repo_root(path)?;
    let store = open(&root)?;
    let mut g = store
        .load_graph()?
        .with_context(|| format!("no index in {}, run `rustiphy build` first", root.display()))?;
    summarize(&mut g, &root, &store, &llm.config()).await
}

fn open(root: &Path) -> Result<GraphStore> {
    let db: PathBuf = GraphStore::default_path(root);
    GraphStore::open_or_create(&db).with_context(|| {
        format!(
            "cannot open {} (is `rustiphy watch` running?)",
            db.display()
        )
    })
}

/// Reconciles the graph with the disk first (inside `enrich`), then summarizes.
async fn summarize(
    g: &mut CodeGraph,
    root: &Path,
    store: &GraphStore,
    cfg: &LlmConfig,
) -> Result<()> {
    let started = Instant::now();
    let st = enrich(g, root, store, cfg).await?;
    if st.offline {
        eprintln!(
            "[semantic] no LLM server at {}, structural index only",
            cfg.base_url
        );
        return Ok(());
    }
    println!(
        "[semantic] {} cached, {} summarized, {} failed in {:.1}s (communities: {} cached, {} summarized)",
        st.cached,
        st.summarized,
        st.failed,
        started.elapsed().as_secs_f64(),
        st.communities_cached,
        st.communities_summarized
    );
    Ok(())
}

fn ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}
