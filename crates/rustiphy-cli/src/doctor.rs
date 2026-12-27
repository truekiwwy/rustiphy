//! `rustiphy doctor`: what the agents of this machine will find. Reads only.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use rustiphy_core::scan::source_files;
use rustiphy_core::{GraphStore, LanguageRegistry, WorkspaceConfig};

use crate::index::repo_root;
use crate::semantic::engines;
use crate::setup::{self, Change};

pub fn run(path: &Path) -> Result<()> {
    let root = repo_root(path)?;
    let mut problems = 0;
    let mut say = |what: &str, found: Result<String>| {
        let text = found.unwrap_or_else(|e| {
            problems += 1;
            // Outer message only: a parser quotes the line it stops at, and
            // agent configs hold tokens that must not end up in a bug report.
            format!("PROBLEM: {e}")
        });
        println!("[doctor] {what:<12} {text}");
    };
    say("version", Ok(env!("CARGO_PKG_VERSION").to_owned()));
    say("command", command());
    say("auto setup", setup::auto_state());
    for o in setup::inspect()? {
        let state = o.result.map(|change| {
            let state = match change {
                Change::Removed(_) => "set",
                Change::Custom => "set, with your own command",
                _ => "not set",
            };
            format!("{:<6} {}  {state}", o.what, o.path.display())
        });
        let state = state.map_err(|e| anyhow!("{}: {e}", o.path.display()));
        say(o.agent, state);
    }
    say("repository", Ok(root.display().to_string()));
    say("workspace", workspace(&root));
    let (index, files) = index(&root);
    say("index", index);
    say("files", files);
    if problems > 0 {
        bail!("{problems} problem(s) found, nothing was changed");
    }
    println!("[doctor] no problem found, nothing was changed");
    Ok(())
}

/// Agents start `rustiphy` by name, so what `PATH` finds matters more than this binary.
fn command() -> Result<String> {
    let name = format!("rustiphy{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found: PathBuf = std::env::split_paths(&path)
        .map(|dir| dir.join(&name))
        .find(|file| file.is_file())
        .context("no `rustiphy` on PATH, agents cannot start it")?;
    let this = std::env::current_exe().and_then(|p| p.canonicalize()).ok();
    if this.is_some() && found.canonicalize().ok() == this {
        return Ok(found.display().to_string());
    }
    Ok(format!(
        "{} (agents start this one, not the one running now)",
        found.display()
    ))
}

fn workspace(root: &Path) -> Result<String> {
    Ok(match WorkspaceConfig::find(root)? {
        Some(config) => format!(
            "{} ({} repositories)",
            config.root.display(),
            config.repo.len()
        ),
        None => "none, this repository alone".to_owned(),
    })
}

/// State of the stored index, then of the files behind it.
fn index(root: &Path) -> (Result<String>, Result<String>) {
    let candidates = || {
        let registry = LanguageRegistry::load(root)?;
        let (files, _) = source_files(root, &registry)?;
        Ok(format!("{} to index", files.len()))
    };
    let db = GraphStore::default_path(root);
    if !db.is_file() {
        let none = "none: each start reads every file, `rustiphy build` keeps an index";
        return (Ok(none.to_owned()), candidates());
    }
    let read = || {
        let store = GraphStore::open_read_only(&db)?;
        let fresh = store.matches_disk(root)?;
        let graph = if fresh.is_some() {
            store.load_graph()?
        } else {
            None
        };
        anyhow::Ok((fresh, graph))
    };
    let (fresh, graph) = match read() {
        Ok(found) => found,
        Err(e) => {
            let e = e.context("the index cannot be read, run `rustiphy build`");
            return (Err(e), candidates());
        }
    };
    let state = match fresh {
        Some(true) => "up to date",
        Some(false) => "may be behind the files on disk, refreshed at the next start",
        None => "from another version, rebuilt at the next start",
    };
    let files = graph.map_or_else(candidates, |g| Ok(engines(&g)));
    (Ok(format!("{}  {state}", db.display())), files)
}
