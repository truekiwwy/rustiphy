//! Keeping an in-memory graph, and optionally its store, in line with the disk.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::error::CoreError;
use crate::graph::{CodeGraph, UpdateStats};
use crate::jsconfig::{ALIAS_FILES, JsAliases};
use crate::lang::LanguageRegistry;
use crate::scan::{is_excluded, relative, scan, source_files};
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

/// Outcome of a batch: the files that changed and those that could not be
/// read, which keep their previous state.
#[derive(Debug, Default)]
pub struct SyncReport {
    pub changed: Vec<FileSync>,
    pub errors: Vec<CoreError>,
}

/// Re-checks every file against its stamp or hash, persisting deltas when a
/// store is given. Files the walk no longer lists (deleted, newly ignored)
/// leave the graph.
pub fn reconcile(
    graph: &mut CodeGraph,
    store: Option<&GraphStore>,
    root: &Path,
) -> Result<SyncReport, CoreError> {
    let registry = LanguageRegistry::load(root)?;
    if registry.fingerprint() != graph.extracted_with {
        return rebuild(graph, store, root);
    }
    graph.registry = registry;
    let targets = all_targets(graph, root)?;
    sync_batch(graph, store, root, targets)
}

/// Extracts everything again: the languages themselves changed.
fn rebuild(
    graph: &mut CodeGraph,
    store: Option<&GraphStore>,
    root: &Path,
) -> Result<SyncReport, CoreError> {
    let started = Instant::now();
    let scan = scan(root)?;
    let fresh = CodeGraph::from_scan(&scan);
    if let Some(store) = store.filter(|s| s.is_writable()) {
        store.replace(&fresh, root)?;
    }
    let paths: BTreeSet<&str> = graph.files().chain(fresh.files()).collect();
    let changed = paths
        .into_iter()
        .filter(|p| !graph.same_file(&fresh, p))
        .map(|p| FileSync {
            rel: p.to_owned(),
            present: fresh.has_file(p),
            stats: UpdateStats::default(),
            took: started.elapsed(),
        })
        .collect();
    *graph = fresh;
    Ok(SyncReport {
        changed,
        errors: scan.errors,
    })
}

/// Applies the paths reported by a file watcher as one batch. Each may be a
/// file, a removed file or a whole directory that appeared or disappeared.
pub fn sync_paths<'a>(
    graph: &mut CodeGraph,
    store: Option<&GraphStore>,
    root: &Path,
    paths: impl IntoIterator<Item = &'a Path>,
) -> Result<SyncReport, CoreError> {
    let mut targets = BTreeMap::new();
    // One walk serves every directory of the batch.
    let mut listed: Option<Vec<String>> = None;
    // Config and ignore changes take effect after the whole batch is read, so
    // no event in it can hide another.
    let mut reconfigure = false;
    let mut reignore = false;
    for abs in paths {
        if !abs.starts_with(root) {
            continue;
        }
        let rel = relative(root, abs);
        // Excluded dirs include .rustiphy, so index writes never loop back here.
        if rel.is_empty() || is_excluded(&rel) {
            continue;
        }
        if rel == crate::config::FILE_NAME || ALIAS_FILES.contains(&rel.as_str()) {
            reconfigure = true;
            continue;
        }
        if matches!(rel.rsplit('/').next(), Some(".gitignore" | ".ignore")) {
            // New ignore rules can add or drop any file.
            reignore = true;
            continue;
        }
        let prefix = format!("{rel}/");
        if abs.is_dir() {
            // A directory created or moved in brings files that get no event of their own.
            let files = match &mut listed {
                Some(files) => files,
                None => {
                    let found = source_files(root, &graph.registry)?.0;
                    listed.insert(found.into_iter().map(|f| f.rel).collect())
                }
            };
            targets.extend(
                files
                    .iter()
                    .filter(|r| r.starts_with(&prefix))
                    .map(|r| (r.clone(), true)),
            );
        } else if !abs.exists() {
            targets.extend(
                graph
                    .tracked()
                    .filter(|p| *p == rel || p.starts_with(&prefix))
                    .map(|p| (p.to_owned(), true)),
            );
        } else if graph.registry.is_candidate(&rel) {
            targets.insert(rel, true);
        }
    }
    // A reconcile reloads the languages and aliases and checks every file, so
    // it covers the rest of the batch too.
    if reconfigure {
        return reconcile(graph, store, root);
    }
    if reignore {
        targets = all_targets(graph, root)?;
    }
    sync_batch(graph, store, root, targets)
}

/// Every file on disk, plus the indexed ones the walk no longer lists (`false`).
fn all_targets(graph: &CodeGraph, root: &Path) -> Result<BTreeMap<String, bool>, CoreError> {
    let mut targets: BTreeMap<String, bool> =
        graph.tracked().map(|p| (p.to_owned(), false)).collect();
    let found = source_files(root, &graph.registry)?.0;
    targets.extend(found.into_iter().map(|f| (f.rel, true)));
    Ok(targets)
}

/// Brings each target in line with the disk, dropping those marked `false`.
/// Communities are recomputed and the store written once for the whole batch.
fn sync_batch(
    graph: &mut CodeGraph,
    store: Option<&GraphStore>,
    root: &Path,
    targets: BTreeMap<String, bool>,
) -> Result<SyncReport, CoreError> {
    let mut report = SyncReport::default();
    let mut total = UpdateStats::default();
    let aliases = JsAliases::load(root);
    for (rel, listed) in targets {
        let started = Instant::now();
        let stats = if listed {
            match graph.sync_file_with(root, &rel, Some(&aliases)) {
                Ok(stats) => stats,
                Err(e) => {
                    report.errors.push(e);
                    continue;
                }
            }
        } else {
            graph.drop_file(&rel)
        };
        if stats.is_unchanged() {
            continue;
        }
        total.merge(stats.clone());
        report.changed.push(FileSync {
            present: graph.has_file(&rel),
            rel,
            stats,
            took: started.elapsed(),
        });
    }
    graph.refresh_communities(&mut total);
    // A reader leaves the index to the process that owns it.
    if let Some(store) = store.filter(|s| s.is_writable()) {
        let restamped = graph.take_restamped();
        total.delta.files.extend(restamped.files);
        total.delta.skipped.extend(restamped.skipped);
        store.apply(graph, &total)?;
    }
    Ok(report)
}
