//! Workspaces in memory. A view is immutable once published: a sync builds the
//! next one aside and swaps it, so queries never wait for a rebuild and those
//! under way finish on the view they started with.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Instant;

use rustiphy_core::workspace::FILE_NAME;
use rustiphy_core::{Workspace, WorkspaceConfig};
use serde_json::json;

use crate::config::Config;
use crate::error::AppError;
use crate::tenant::Org;
use crate::tools::View;

/// Restricted views kept per workspace, one per distinct key scope in use.
const MAX_PARTS: usize = 8;

/// Never written after publication: the lock is what the tools take.
pub type SharedView = Arc<RwLock<View>>;
/// Organization and workspace.
type Id = (String, String);

struct Loaded {
    full: SharedView,
    parts: Mutex<HashMap<BTreeSet<String>, SharedView>>,
    used: Mutex<Instant>,
}

pub struct Views {
    root: PathBuf,
    capacity: usize,
    loaded: Mutex<HashMap<Id, Arc<Loaded>>>,
    /// Held while the files or the indexes of a workspace change.
    locks: Mutex<HashMap<Id, Arc<tokio::sync::Mutex<()>>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn read(view: &SharedView) -> std::sync::RwLockReadGuard<'_, View> {
    view.read().unwrap_or_else(|e| e.into_inner())
}

impl Views {
    pub fn new(config: &Config) -> Self {
        Self {
            root: config.data_dir.join("orgs"),
            capacity: config.loaded_workspaces,
            loaded: Mutex::default(),
            locks: Mutex::default(),
        }
    }

    pub fn dir(&self, org: &str, workspace: &str) -> PathBuf {
        self.root.join(org).join(workspace)
    }

    pub async fn exclusive(&self, org: &str, ws: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let id = (org.to_owned(), ws.to_owned());
        let lock = lock(&self.locks).entry(id).or_default().clone();
        lock.lock_owned().await
    }

    /// The part of a workspace made of the `visible` repositories. The others
    /// are absent from the graph itself, so no tool can reveal them.
    pub async fn get(
        &self,
        org: &Org,
        ws: &str,
        visible: BTreeSet<String>,
    ) -> Result<SharedView, AppError> {
        let id = (org.slug.clone(), ws.to_owned());
        let cached = lock(&self.loaded).get(&id).cloned();
        let loaded = match cached {
            Some(loaded) => loaded,
            None => {
                let _guard = self.exclusive(&org.slug, ws).await;
                // Another request may have loaded it in the meantime.
                let cached = lock(&self.loaded).get(&id).cloned();
                match cached {
                    Some(loaded) => loaded,
                    None => self.rebuild(org, ws, false, None).await?,
                }
            }
        };
        *lock(&loaded.used) = Instant::now();
        if read(&loaded.full)
            .repos()
            .all(|(id, _)| visible.contains(id))
        {
            return Ok(loaded.full.clone());
        }
        if let Some(part) = lock(&loaded.parts).get(&visible) {
            return Ok(part.clone());
        }
        let full = loaded.full.clone();
        let wanted = visible.clone();
        let part = tokio::task::spawn_blocking(move || read(&full).restricted(&wanted)).await?;
        let part = Arc::new(RwLock::new(part));
        let mut parts = lock(&loaded.parts);
        if parts.len() >= MAX_PARTS {
            parts.clear();
        }
        parts.insert(visible, part.clone());
        Ok(part)
    }

    /// Brings the indexes and links in line with the files, then publishes the
    /// result. `syncing` is a repository whose files are ready but whose commit
    /// is not recorded yet. The caller holds [`Self::exclusive`].
    pub async fn rebuild_locked(
        &self,
        org: &Org,
        ws: &str,
        compact: bool,
        syncing: Option<&str>,
    ) -> Result<(), AppError> {
        self.rebuild(org, ws, compact, syncing).await.map(drop)
    }

    async fn rebuild(
        &self,
        org: &Org,
        ws: &str,
        compact: bool,
        syncing: Option<&str>,
    ) -> Result<Arc<Loaded>, AppError> {
        let found = org
            .workspaces
            .get(ws)
            .ok_or(AppError::NotFound("workspace"))?;
        let dir = self.dir(&org.slug, ws);
        let repos: Vec<String> = found
            .repos
            .iter()
            // The files can be missing: a restored backup holds the accounts only.
            .filter(|(id, r)| {
                (r.sync.commit.is_some() || syncing == Some(id.as_str()))
                    && dir.join(id).is_dir()
            })
            .map(|(id, _)| id.clone())
            .collect();
        if repos.is_empty() {
            return Err(AppError::Conflict(
                "no repository of this workspace is indexed yet: sync one first",
            ));
        }
        let name = ws.to_owned();
        let started = Instant::now();
        let view =
            tokio::task::spawn_blocking(move || build(&dir, &name, &repos, compact)).await??;
        crate::log(
            "view",
            json!({
                "workspace": format!("{}/{ws}", org.slug),
                "nodes": view.graph.graph().node_count(),
                "edges": view.graph.graph().edge_count(),
                "ms": started.elapsed().as_millis() as u64,
                "rss_mb": rss_mb(),
            }),
        );
        let loaded = Arc::new(Loaded {
            full: Arc::new(RwLock::new(view)),
            parts: Mutex::default(),
            used: Mutex::new(Instant::now()),
        });
        let mut all = lock(&self.loaded);
        all.insert((org.slug.clone(), ws.to_owned()), loaded.clone());
        while all.len() > self.capacity {
            let oldest = all.iter().min_by_key(|(_, l)| *lock(&l.used));
            let Some(id) = oldest.map(|(id, _)| id.clone()) else {
                break;
            };
            all.remove(&id);
        }
        Ok(loaded)
    }

    pub fn forget(&self, org: &str, ws: &str) {
        lock(&self.loaded).remove(&(org.to_owned(), ws.to_owned()));
    }
}

/// Only the joined graph survives: the per-repository ones and their stores
/// are closed on return, which halves the memory of an idle workspace.
fn build(dir: &Path, name: &str, repos: &[String], compact: bool) -> Result<View, AppError> {
    // Names are slugs: nothing to escape.
    let mut text = format!("[workspace]\nname = \"{name}\"\n");
    for id in repos {
        text.push_str(&format!("\n[[repo]]\nid = \"{id}\"\npath = \"{id}\"\n"));
    }
    fs::write(dir.join(FILE_NAME), text)?;
    let (mut ws, report) = Workspace::open(WorkspaceConfig::load(dir)?)?;
    if !report.errors.is_empty() {
        crate::log(
            "index",
            json!({ "workspace": name, "skipped_files": report.errors.len() }),
        );
    }
    if compact {
        ws.compact()?;
    }
    Ok(View::of_workspace(&ws))
}

/// Resident memory, where `/proc` tells it.
fn rss_mb() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    let kb: u64 = line.trim().trim_end_matches("kB").trim().parse().ok()?;
    Some(kb / 1024)
}
