//! Keeping hosted repositories up to date: one task per repository at most.
//! Pushes that arrive while it waits are part of its sync; those that arrive
//! while it runs cause exactly one more.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::Semaphore;

use crate::App;
use crate::error::AppError;
use crate::git;
use crate::tenant::{RepoKey, SyncStatus, now};

enum Slot {
    Waiting,
    Running { again: bool },
}

pub struct Queue {
    slots: Mutex<HashMap<RepoKey, Slot>>,
    permits: Semaphore,
}

impl Queue {
    pub fn new(parallel: usize) -> Self {
        Self {
            slots: Mutex::default(),
            permits: Semaphore::new(parallel),
        }
    }

    fn slots(&self) -> MutexGuard<'_, HashMap<RepoKey, Slot>> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// True when the caller must start a task for `key`.
    fn push(&self, key: &RepoKey) -> bool {
        let mut slots = self.slots();
        match slots.get_mut(key) {
            Some(Slot::Waiting) => false,
            Some(Slot::Running { again }) => {
                *again = true;
                false
            }
            None => {
                slots.insert(key.clone(), Slot::Waiting);
                true
            }
        }
    }

    fn start(&self, key: &RepoKey) {
        self.slots()
            .insert(key.clone(), Slot::Running { again: false });
    }

    /// True when pushes arrived during the run.
    fn finish(&self, key: &RepoKey) -> bool {
        let mut slots = self.slots();
        if matches!(slots.get(key), Some(Slot::Running { again: true })) {
            slots.insert(key.clone(), Slot::Waiting);
            return true;
        }
        slots.remove(key);
        false
    }
}

/// Asks for a sync. True when it was not already waiting to start.
pub fn enqueue(app: &Arc<App>, key: RepoKey, actor: &str) -> Result<bool, AppError> {
    let org = app.store.org(&key.org)?;
    org.repo(&key)?;
    org.check_service(app.config.edition)?;
    app.store.check_within_plan(&org)?;
    if !app.queue.push(&key) {
        return Ok(false);
    }
    let marked = app
        .store
        .set_sync(&key, |s| s.status = SyncStatus::Queued)
        .and_then(|()| {
            app.store
                .audit(&key.org, actor, "sync", &key.to_string(), "queued")
        });
    if let Err(e) = marked {
        app.queue.finish(&key);
        return Err(e);
    }
    app.tasks.spawn(drain(app.clone(), key));
    Ok(true)
}

async fn drain(app: Arc<App>, key: RepoKey) {
    loop {
        // A stop here leaves the sync queued in the store: the next start resumes it.
        tokio::select! {
            () = app.stop.cancelled() => return,
            () = tokio::time::sleep(Duration::from_millis(app.config.sync_debounce_ms)) => {}
        }
        let permit = tokio::select! {
            () = app.stop.cancelled() => return,
            permit = app.queue.permits.acquire() => permit,
        };
        app.queue.start(&key);
        let started = Instant::now();
        let done = run(&app, &key).await;
        drop(permit);
        let (status, detail) = match &done {
            Ok(commit) => (SyncStatus::Ok, commit.chars().take(12).collect()),
            Err(e) => (SyncStatus::Failed, e.clone()),
        };
        let saved = app
            .store
            .set_sync(&key, |s| {
                s.status = status;
                s.at = now();
                s.detail.clone_from(&detail);
                s.runs += 1;
            })
            .and_then(|()| {
                let outcome = format!("{}: {detail}", status.as_str());
                app.store
                    .audit(&key.org, "server", "sync", &key.to_string(), &outcome)
            });
        crate::log(
            "sync",
            json!({
                "repo": key.to_string(),
                "status": status.as_str(),
                "detail": detail,
                "ms": started.elapsed().as_millis() as u64,
                "store_error": saved.err().map(|e| format!("{e:?}")),
            }),
        );
        if !app.queue.finish(&key) {
            return;
        }
        // Failing to show the state must not cost the sync itself.
        let _ = app.store.set_sync(&key, |s| s.status = SyncStatus::Queued);
    }
}

/// One sync; the error is what the organization reads.
async fn run(app: &App, key: &RepoKey) -> Result<String, String> {
    let shown = |e: AppError| {
        if let AppError::Internal(cause) = &e {
            crate::log("error", json!({ "repo": key.to_string(), "cause": cause }));
        }
        e.to_string()
    };
    let org = app.store.org(&key.org).map_err(shown)?;
    org.check_service(app.config.edition).map_err(shown)?;
    let repo = org.repo(key).map_err(shown)?;
    app.store
        .set_sync(key, |s| s.status = SyncStatus::Running)
        .map_err(shown)?;
    let dir = app.views.dir(&key.org, &key.workspace).join(&key.repo);
    let commit = git::fetch(&app.config, &key.org, &dir, &repo.remote, &repo.branch).await?;

    // The download is over: from here on, minutes become seconds.
    // shortcut: a source read during these seconds can mix new lines with old
    // positions, give each commit its own folder if that ever matters.
    let _guard = app.views.exclusive(&key.org, &key.workspace).await;
    let previous = git::head(&app.config, &dir).await;
    git::checkout(&app.config, &dir).await?;
    let org = app.store.org(&key.org).map_err(shown)?;
    let runs = org.repo(key).map_err(shown)?.sync.runs + 1;
    let compact = runs % app.config.compact_every == 0;
    // The commit is recorded only once the index describes it. Until then a
    // failure puts the files back, so the tree, the commit and the view agree.
    let rebuilt = app
        .views
        .rebuild_locked(&org, &key.workspace, compact, Some(key.repo.as_str()))
        .await;
    if let Err(e) = rebuilt {
        git::revert(&app.config, &dir, previous).await;
        return Err(shown(e));
    }
    if let Err(e) = app.store.set_sync(key, |s| s.commit = Some(commit.clone())) {
        // The new index is already in service: drop it, so the next query
        // indexes the reverted files instead of the commit that failed.
        app.views.forget(&key.org, &key.workspace);
        git::revert(&app.config, &dir, previous).await;
        return Err(shown(e));
    }
    Ok(commit)
}

/// Deletes the files of a removed repository, or of a whole workspace, and
/// takes them out of memory at once.
pub fn clean_up(app: &Arc<App>, org: String, workspace: String, repo: Option<String>) {
    app.views.forget(&org, &workspace);
    let app = app.clone();
    app.clone().tasks.spawn(async move {
        let _guard = app.views.exclusive(&org, &workspace).await;
        // Added again under the same name in the meantime: the files are in use.
        let current = app.store.org(&org).ok();
        let ws = current.as_ref().and_then(|o| o.workspaces.get(&workspace));
        let dir = app.views.dir(&org, &workspace);
        let (dir, in_use) = match &repo {
            Some(repo) => (
                dir.join(repo),
                ws.is_some_and(|w| w.repos.contains_key(repo)),
            ),
            None => (dir, ws.is_some()),
        };
        app.views.forget(&org, &workspace);
        if in_use || !dir.exists() {
            return;
        }
        if let Err(e) = tokio::fs::remove_dir_all(&dir).await {
            let what = format!("{org}/{workspace}/{}", repo.as_deref().unwrap_or("*"));
            crate::log(
                "error",
                json!({ "cause": format!("cannot delete {what}: {e}") }),
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bursts_collapse_into_one_wait_and_one_more_run() {
        let q = Queue::new(1);
        let key = RepoKey {
            org: "a".to_owned(),
            workspace: "w".to_owned(),
            repo: "r".to_owned(),
        };
        assert!(q.push(&key));
        assert!(!q.push(&key) && !q.push(&key));
        q.start(&key);
        assert!(!q.push(&key) && !q.push(&key));
        assert!(q.finish(&key));
        q.start(&key);
        assert!(!q.finish(&key));
        assert!(q.push(&key));
    }
}
