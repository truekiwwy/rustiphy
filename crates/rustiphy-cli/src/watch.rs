//! `rustiphy watch`: load or build the index, then apply file changes as they happen.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use notify_debouncer_mini::notify::RecursiveMode;
use notify_debouncer_mini::{DebouncedEventBatch, new_debouncer};
use rustiphy_core::scan;
use rustiphy_core::{CodeGraph, reconcile, sync_paths};

use crate::index::{open_writable, repo_root};

const DEBOUNCE: Duration = Duration::from_millis(100);

pub async fn run(path: &Path) -> Result<()> {
    let root = repo_root(path)?;
    let mut store = open_writable(&root)?;

    let started = Instant::now();
    let mut graph = match store.load_graph()? {
        Some(mut g) => {
            let report = reconcile(&mut g, Some(&store), &root)?;
            for e in &report.errors {
                eprintln!("[watch] skipped: {e}");
            }
            println!(
                "[watch] loaded index ({} files), {} changed while stopped, in {}",
                g.files().count(),
                report.changed.len(),
                ms(started)
            );
            g
        }
        None => {
            let mut scan = scan::scan(&root)?;
            for e in &scan.errors {
                eprintln!("[watch] skipped: {e}");
            }
            let g = CodeGraph::take_scan(&mut scan);
            store.save_full_graph(&g, &root)?;
            println!(
                "[watch] indexed {} files ({} nodes, {} edges) in {}",
                g.files().count(),
                g.graph().node_count(),
                g.graph().edge_count(),
                ms(started)
            );
            g
        }
    };

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut debouncer = new_debouncer(DEBOUNCE, move |res| {
        let _ = tx.send(res);
    })?;
    debouncer
        .watcher()
        .watch(&root, RecursiveMode::Recursive)
        .with_context(|| format!("cannot watch {}", root.display()))?;
    println!("[watch] watching {} (Ctrl+C to stop)", root.display());

    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        tokio::select! {
            _ = &mut ctrl_c => break,
            batch = rx.recv() => match batch {
                Some(Ok(events)) => {
                    let paths: BTreeSet<PathBuf> = match events {
                        DebouncedEventBatch::Events(events) => events.into_iter().map(|e| e.path).collect(),
                        // The watcher lost events: only a full re-check is safe.
                        _ => {
                            match reconcile(&mut graph, Some(&store), &root) {
                                Ok(r) => println!("[watch] rescan: {} files changed", r.changed.len()),
                                Err(e) => eprintln!("[watch] rescan failed: {e:#}"),
                            }
                            continue;
                        }
                    };
                    match sync_paths(&mut graph, Some(&store), &root, paths.iter().map(PathBuf::as_path)) {
                        Ok(r) => {
                            r.changed.iter().for_each(|f| println!("[watch] {}", f.describe()));
                            r.errors.iter().for_each(|e| eprintln!("[watch] skipped: {e}"));
                        }
                        Err(e) => eprintln!("[watch] update failed: {e:#}"),
                    }
                }
                Some(Err(e)) => eprintln!("[watch] watcher error: {e}"),
                None => break,
            },
        }
    }
    drop(debouncer);
    println!("[watch] stopped");
    Ok(())
}

fn ms(since: Instant) -> String {
    format!("{:.1} ms", since.elapsed().as_secs_f64() * 1000.0)
}
