//! Getting an up-to-date graph for a repository.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rustiphy_core::scan::{scan, source_files};
use rustiphy_core::{CodeGraph, GraphStore};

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

/// The stored index refreshed against disk, with its store, or a graph built
/// in memory when there is no usable index. Never creates an index.
pub fn load(root: &Path) -> Result<(CodeGraph, Option<GraphStore>)> {
    let db = GraphStore::default_path(root);
    if db.is_file() {
        match GraphStore::open_or_create(&db) {
            Ok(store) => {
                if let Some(mut g) = store.load_graph()? {
                    reconcile(&mut g, &store, root)?;
                    return Ok((g, Some(store)));
                }
            }
            // Usually `rustiphy watch` holding the lock.
            Err(e) => eprintln!("[rustiphy] index unavailable ({e}), building in memory"),
        }
    }
    let scan = scan(root)?;
    Ok((CodeGraph::build(&scan.files), None))
}

/// Re-checks every file against its stored hash and persists what changed.
pub fn reconcile(graph: &mut CodeGraph, store: &GraphStore, root: &Path) -> Result<usize> {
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
