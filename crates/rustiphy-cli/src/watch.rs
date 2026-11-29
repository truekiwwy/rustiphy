//! `rustiphy watch`: load or build the index, then apply file changes as they happen.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use notify_debouncer_mini::new_debouncer;
use notify_debouncer_mini::notify::RecursiveMode;
use rustiphy_core::scan::{self, is_excluded, relative, source_files};
use rustiphy_core::{CodeGraph, GraphStore, Lang};

const DEBOUNCE: Duration = Duration::from_millis(100);

pub async fn run(path: &Path) -> Result<()> {
    let root =
        std::path::absolute(path).with_context(|| format!("cannot resolve {}", path.display()))?;
    anyhow::ensure!(root.is_dir(), "{} is not a directory", root.display());
    // redb locks the file: this is the only handle for the whole session.
    let store = GraphStore::open_or_create(&GraphStore::default_path(&root))
        .context("cannot open the index (is another rustiphy process using it?)")?;

    let started = Instant::now();
    let mut graph = match store.load_graph()? {
        Some(mut g) => {
            let changed = reconcile(&mut g, &store, &root)?;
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
                    let paths: BTreeSet<String> = events
                        .into_iter()
                        .filter(|e| e.path.starts_with(&root))
                        .map(|e| relative(&root, &e.path))
                        // Excluded dirs include .rustiphy, so our own writes never loop back.
                        .filter(|rel| !rel.is_empty() && !is_excluded(rel))
                        .collect();
                    for rel in paths {
                        if let Err(e) = sync(&mut graph, &store, &root, &rel) {
                            eprintln!("[watch] error on {rel}: {e:#}");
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

/// Re-checks every file against its stored hash after a restart.
fn reconcile(graph: &mut CodeGraph, store: &GraphStore, root: &Path) -> Result<usize> {
    let (files, _) = source_files(root)?;
    let on_disk: BTreeSet<&str> = files.iter().map(|f| f.rel.as_str()).collect();
    let gone: Vec<String> = graph
        .files()
        .filter(|p| !on_disk.contains(p))
        .map(str::to_owned)
        .collect();
    let mut changed = 0;
    for rel in on_disk
        .iter()
        .copied()
        .chain(gone.iter().map(String::as_str))
    {
        let st = graph.update_file(root, rel)?;
        if !st.is_unchanged() {
            store.apply(graph, &st)?;
            changed += 1;
        }
    }
    Ok(changed)
}

/// Applies one changed path, which may be a file or a whole directory.
fn sync(graph: &mut CodeGraph, store: &GraphStore, root: &Path, rel: &str) -> Result<()> {
    let abs = root.join(rel);
    let prefix = format!("{rel}/");
    let targets: Vec<String> = if abs.is_dir() {
        // A directory created or moved in brings files that get no event of their own.
        source_files(root)?
            .0
            .into_iter()
            .map(|f| f.rel)
            .filter(|r| r.starts_with(&prefix))
            .collect()
    } else if !abs.exists() {
        graph
            .files()
            .filter(|p| *p == rel || p.starts_with(&prefix))
            .map(str::to_owned)
            .collect()
    } else if Lang::from_path(&abs).is_some() {
        vec![rel.to_owned()]
    } else {
        Vec::new()
    };
    for rel in targets {
        let started = Instant::now();
        let st = graph.update_file(root, &rel)?;
        if st.is_unchanged() {
            continue;
        }
        store.apply(graph, &st)?;
        let verb = if graph.has_file(&rel) {
            "updated"
        } else {
            "removed"
        };
        println!(
            "[watch] {verb} {rel} (+{} ~{} -{} nodes, +{} -{} edges) in {}",
            st.nodes_added,
            st.nodes_changed,
            st.nodes_removed,
            st.edges_added,
            st.edges_removed,
            ms(started)
        );
    }
    Ok(())
}

fn ms(since: Instant) -> String {
    format!("{:.1} ms", since.elapsed().as_secs_f64() * 1000.0)
}
