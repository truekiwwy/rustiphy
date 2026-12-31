//! Getting an up-to-date graph for a repository.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rustiphy_core::scan::scan;
use rustiphy_core::{CodeGraph, GraphStore, reconcile};

pub fn repo_root(path: &Path) -> Result<PathBuf> {
    let root =
        std::path::absolute(path).with_context(|| format!("cannot resolve {}", path.display()))?;
    anyhow::ensure!(root.is_dir(), "{} is not a directory", root.display());
    Ok(root)
}

pub fn repo_name(root: &Path) -> String {
    root.file_name().map_or_else(
        || root.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

/// The index, for commands that must write to it.
pub fn open_writable(root: &Path) -> Result<GraphStore> {
    let db = GraphStore::default_path(root);
    let store =
        GraphStore::open_or_create(&db).with_context(|| format!("cannot open {}", db.display()))?;
    anyhow::ensure!(
        store.is_writable(),
        "{} belongs to another rustiphy process (`mcp` or `watch`), stop it first",
        db.display()
    );
    Ok(store)
}

/// The stored index refreshed against disk, with its store, or a graph built
/// in memory when there is no index. Never creates an index, but an existing
/// one that is outdated or unreadable is rebuilt in place.
pub fn load(root: &Path) -> Result<(CodeGraph, Option<GraphStore>)> {
    let db = GraphStore::default_path(root);
    if db.is_file() {
        match GraphStore::open_or_create(&db) {
            Ok(mut store) => {
                if let Some(mut g) = store.load_graph()? {
                    for e in reconcile(&mut g, Some(&store), root)?.errors {
                        eprintln!("[rustiphy] skipped: {e}");
                    }
                    return Ok((g, Some(store)));
                }
                // Without a graph, a reader falls through to an in-memory build:
                // the owner is still writing its first index, or uses another schema.
                if store.is_writable() {
                    let g = CodeGraph::take_scan(&mut scan(root)?);
                    store.save_full_graph(&g, root)?;
                    return Ok((g, Some(store)));
                }
            }
            Err(e) => eprintln!("[rustiphy] index unavailable ({e}), building in memory"),
        }
    }
    Ok((CodeGraph::take_scan(&mut scan(root)?), None))
}
