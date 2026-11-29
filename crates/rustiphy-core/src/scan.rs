use std::fs;
use std::path::{Path, PathBuf};

use ignore::{Walk, WalkBuilder};
use rayon::prelude::*;

use crate::error::CoreError;
use crate::extract::{FileFacts, extract};
use crate::lang::Lang;

/// Files above this size are skipped: almost always generated or minified.
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Directories never indexed, with or without a `.gitignore`.
pub const EXCLUDED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".rustiphy",
];

/// Result of a repository scan. `files` is sorted by path; per-file failures
/// land in `errors` instead of aborting the scan.
#[derive(Debug, Default)]
pub struct Scan {
    pub files: Vec<FileFacts>,
    pub errors: Vec<CoreError>,
}

/// A supported file found by the walker.
#[derive(Debug, Clone)]
pub struct SourceFile {
    /// Root-relative, `/`-separated.
    pub rel: String,
    pub abs: PathBuf,
    pub lang: Lang,
}

/// Walks `root` honoring `.gitignore`/`.ignore` and [`EXCLUDED_DIRS`], then parses supported files in parallel.
pub fn scan(root: &Path) -> Result<Scan, CoreError> {
    let (found, mut errors) = source_files(root)?;
    let results: Vec<Result<FileFacts, CoreError>> = found
        .into_par_iter()
        .map(|f| load(&f.rel, &f.abs, f.lang))
        .collect();
    let mut files = Vec::with_capacity(results.len());
    for r in results {
        match r {
            Ok(f) => files.push(f),
            Err(e) => errors.push(e),
        }
    }
    Ok(Scan { files, errors })
}

/// Lists supported files under `root`, sorted by relative path, without reading them.
pub fn source_files(root: &Path) -> Result<(Vec<SourceFile>, Vec<CoreError>), CoreError> {
    if !root.is_dir() {
        return Err(CoreError::Io {
            path: root.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "not a directory"),
        });
    }
    let mut found = Vec::new();
    let mut errors = Vec::new();
    for entry in walker(root, None) {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                errors.push(e.into());
                continue;
            }
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if let Some(lang) = Lang::from_path(entry.path()) {
            found.push(SourceFile {
                rel: relative(root, entry.path()),
                abs: entry.into_path(),
                lang,
            });
        }
    }
    found.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    Ok((found, errors))
}

/// True when a path component is one of [`EXCLUDED_DIRS`].
pub fn is_excluded(rel: &str) -> bool {
    rel.split('/').any(|c| EXCLUDED_DIRS.contains(&c))
}

/// Whether a full scan would visit `rel`. Walks only the directories leading
/// to it, so nested `.gitignore` files apply at the cost of a few `readdir`.
pub fn is_indexable(root: &Path, rel: &str) -> bool {
    walker(root, Some(rel.to_owned()))
        .filter_map(Result::ok)
        .any(|e| e.file_type().is_some_and(|t| t.is_file()) && relative(root, e.path()) == rel)
}

fn walker(root: &Path, only: Option<String>) -> Walk {
    let base = root.to_path_buf();
    WalkBuilder::new(root)
        .require_git(false)
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            let is_dir = e.file_type().is_some_and(|t| t.is_dir());
            if is_dir
                && e.file_name()
                    .to_str()
                    .is_some_and(|n| EXCLUDED_DIRS.contains(&n))
            {
                return false;
            }
            only.as_deref().is_none_or(|target| {
                let rel = relative(&base, e.path());
                target == rel
                    || target
                        .strip_prefix(rel.as_str())
                        .is_some_and(|r| r.starts_with('/'))
            })
        })
        .build()
}

/// Reads a source file, rejecting files above [`MAX_FILE_BYTES`].
pub fn read_source(abs: &Path) -> Result<String, CoreError> {
    let io = |source| CoreError::Io {
        path: abs.to_path_buf(),
        source,
    };
    if fs::metadata(abs).map_err(io)?.len() > MAX_FILE_BYTES {
        return Err(CoreError::TooLarge {
            path: abs.to_path_buf(),
            limit: MAX_FILE_BYTES,
        });
    }
    let bytes = fs::read(abs).map_err(io)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Reads and extracts one file. `rel` becomes the node path.
pub fn load(rel: &str, abs: &Path, lang: Lang) -> Result<FileFacts, CoreError> {
    let src = read_source(abs)?;
    extract(rel, lang, &src).ok_or_else(|| CoreError::Parse {
        path: abs.to_path_buf(),
    })
}

/// Root-relative path with `/` separators on every platform.
pub fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}
