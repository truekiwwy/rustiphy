//! Keeping an in-memory graph, and optionally its store, in line with the disk.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::error::CoreError;
use crate::graph::{CodeGraph, UpdateStats};
use crate::lang::Lang;
use crate::scan::{is_excluded, relative, source_files};
use crate::storage::GraphStore;

/// One file brought up to date.
#[derive(Debug, Clone)]
pub struct FileSync {
    pub rel: String,
    /// False when the file left the graph.
    pub present: bool,
    pub stats: UpdateStats,
    pub took: Duration,
}

impl FileSync {
    /// `updated src/a.rs (+1 ~2 -0 nodes, +3 -1 edges) in 1.4 ms`
    pub fn describe(&self) -> String {
        let st = &self.stats;
        format!(
            "{} {} (+{} ~{} -{} nodes, +{} -{} edges) in {:.1} ms",
            if self.present { "updated" } else { "removed" },
            self.rel,
            st.nodes_added,
            st.nodes_changed,
            st.nodes_removed,
            st.edges_added,
            st.edges_removed,
            self.took.as_secs_f64() * 1000.0
        )
    }
}

/// Re-checks every file against its hash, persisting deltas when a store is
/// given. Returns how many files changed.
pub fn reconcile(
    graph: &mut CodeGraph,
    store: Option<&GraphStore>,
    root: &Path,
) -> Result<usize, CoreError> {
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
            if let Some(store) = store {
                store.apply(graph, &st)?;
            }
            changed += 1;
        }
    }
    Ok(changed)
}

/// Applies one path reported by a file watcher. It may be a file, a removed
/// file or a whole directory that appeared or disappeared.
pub fn sync_path(
    graph: &mut CodeGraph,
    store: Option<&GraphStore>,
    root: &Path,
    abs: &Path,
) -> Result<Vec<FileSync>, CoreError> {
    if !abs.starts_with(root) {
        return Ok(Vec::new());
    }
    let rel = relative(root, abs);
    // Excluded dirs include .rustiphy, so index writes never loop back here.
    if rel.is_empty() || is_excluded(&rel) {
        return Ok(Vec::new());
    }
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
    } else if Lang::from_path(abs).is_some() {
        vec![rel]
    } else {
        Vec::new()
    };
    let mut done = Vec::new();
    for rel in targets {
        let started = Instant::now();
        let stats = graph.update_file(root, &rel)?;
        if stats.is_unchanged() {
            continue;
        }
        if let Some(store) = store {
            store.apply(graph, &stats)?;
        }
        done.push(FileSync {
            present: graph.has_file(&rel),
            rel,
            stats,
            took: started.elapsed(),
        });
    }
    Ok(done)
}
