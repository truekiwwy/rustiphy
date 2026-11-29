//! `rustiphy watch`: load or build the index, then apply file changes as they happen.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use notify_debouncer_mini::new_debouncer;
use notify_debouncer_mini::notify::RecursiveMode;
use rustiphy_core::scan;
use rustiphy_core::{CodeGraph, GraphStore, reconcile, sync_path};

use crate::index::repo_root;

const DEBOUNCE: Duration = Duration::from_millis(100);

pub async fn run(path: &Path) -> Result<()> {
    let root = repo_root(path)?;
    // redb locks the file: this is the only handle for the whole session.
    let store = GraphStore::open_or_create(&GraphStore::default_path(&root))
        .context("cannot open the index (is another rustiphy process using it?)")?;

    let started = Instant::now();
    let mut graph = match store.load_graph()? {
        Some(mut g) => {
            let changed = reconcile(&mut g, Some(&store), &root)?;
            println!(
                "[watch] loaded index ({} files), {changed} changed while stopped, in {}",
                g.files().count(),
                ms(started)
            );
            g
        }
        None => {
            let scan = scan::scan(&root)?;
            for e in &scan.errors {
                eprintln!("[watch] skipped: {e}");
            }
            let g = CodeGraph::build(&scan.files);
            store.save_full_graph(&g, &root)?;
            println!(
                "[watch] indexed {} files ({} nodes, {} edges) in {}",
                scan.files.len(),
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
                    let paths: BTreeSet<PathBuf> = events.into_iter().map(|e| e.path).collect();
                    for path in paths {
                        match sync_path(&mut graph, Some(&store), &root, &path) {
                            Ok(done) => done.iter().for_each(|f| println!("[watch] {}", f.describe())),
                            Err(e) => eprintln!("[watch] error on {}: {e:#}", path.display()),
                        }
                    }
                }
                Some(Err(e)) => eprintln!("[watch] watcher error: {e}"),
                None => break,
            },
        }
    }
    drop(debouncer);
    store.flush().context("cannot flush the index")?;
    println!("[watch] index saved, stopped");
    Ok(())
}

fn ms(since: Instant) -> String {
    format!("{:.1} ms", since.elapsed().as_secs_f64() * 1000.0)
}
