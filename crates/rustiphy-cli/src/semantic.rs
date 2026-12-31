//! `rustiphy build` and `rustiphy enrich`: the persisted index, plus optional local LLM summaries.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use clap::Args;
use rustiphy_core::scan::{SkipReason, scan};
use rustiphy_core::storage::SCHEMA_VERSION;
use rustiphy_core::{CodeGraph, GraphStore, reconcile};
use rustiphy_llm::{LlmConfig, enrich};

use crate::index::{open_writable, repo_root};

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
    let db = GraphStore::default_path(&root);
    // Summaries must be stored; a plain refresh is the owner's job when there is one.
    let mut store = if semantic {
        open_writable(&root)?
    } else {
        GraphStore::open_or_create(&db).with_context(|| format!("cannot open {}", db.display()))?
    };
    if !semantic && store.is_writable() && store.matches_disk(&root)? == Some(true) {
        println!(
            "[build] index up to date (0 files changed) in {:.1} ms",
            ms(started)
        );
        return Ok(());
    }
    if let Some(old) = store.outdated_schema()?.filter(|_| store.is_writable()) {
        println!("[build] index schema {old} is outdated (now {SCHEMA_VERSION}), rebuilding");
    }
    let mut g = match store.load_graph()? {
        Some(mut g) => {
            let report = reconcile(&mut g, Some(&store), &root)?;
            for e in &report.errors {
                eprintln!("[build] skipped: {e}");
            }
            if !store.is_writable() {
                println!(
                    "[build] index kept by another rustiphy process, {} files ahead of it",
                    report.changed.len()
                );
                return Ok(());
            }
            println!(
                "[build] index up to date ({} files changed) in {:.1} ms",
                report.changed.len(),
                ms(started)
            );
            if !report.changed.is_empty() {
                println!("[build] files: {}", engines(&g));
            }
            g
        }
        None => {
            anyhow::ensure!(
                store.is_writable(),
                "another rustiphy process is creating {}, or uses another version of it",
                db.display()
            );
            let mut scan = scan(&root)?;
            for e in &scan.errors {
                eprintln!("[build] skipped: {e}");
            }
            let g = CodeGraph::take_scan(&mut scan);
            store.save_full_graph(&g, &root)?;
            println!(
                "[build] indexed {} files ({} nodes, {} edges) in {:.1} ms",
                g.files().count(),
                g.graph().node_count(),
                g.graph().edge_count(),
                ms(started)
            );
            println!("[build] files: {}", engines(&g));
            g
        }
    };
    if semantic {
        summarize(&mut g, &root, &store, &llm.config()).await?;
    }
    Ok(())
}

/// `40 tree-sitter, 2 heuristic | skipped: 1 binary`
pub fn engines(g: &CodeGraph) -> String {
    let mut line: Vec<String> = Vec::new();
    for (engine, n) in g.engines() {
        line.push(format!("{n} {}", engine.as_str()));
    }
    let mut reasons: BTreeMap<SkipReason, usize> = BTreeMap::new();
    for skip in g.skipped().values() {
        *reasons.entry(skip.reason).or_default() += 1;
    }
    let skipped: Vec<String> = reasons
        .iter()
        .map(|(r, n)| format!("{n} {}", r.as_str()))
        .collect();
    let mut out = line.join(", ");
    if !skipped.is_empty() {
        out.push_str(&format!(" | skipped: {}", skipped.join(", ")));
    }
    out
}

/// Summarizes an existing index without rebuilding it.
pub async fn enrich_index(path: &Path, llm: &LlmArgs) -> Result<()> {
    let root = repo_root(path)?;
    let store = open_writable(&root)?;
    let mut g = store
        .load_graph()?
        .with_context(|| format!("no index in {}, run `rustiphy build` first", root.display()))?;
    summarize(&mut g, &root, &store, &llm.config()).await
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
