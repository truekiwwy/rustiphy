use std::fs;
use std::path::Path;

use ignore::WalkBuilder;
use rayon::prelude::*;

use crate::error::CoreError;
use crate::extract::{FileFacts, extract};
use crate::lang::Lang;

/// Files above this size are skipped: almost always generated or minified.
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Result of a repository scan. `files` is sorted by path; per-file failures
/// land in `errors` instead of aborting the scan.
#[derive(Debug, Default)]
pub struct Scan {
    pub files: Vec<FileFacts>,
    pub errors: Vec<CoreError>,
}

/// Walks `root` honoring `.gitignore`/`.ignore`, then parses supported files in parallel.
pub fn scan(root: &Path) -> Result<Scan, CoreError> {
    if !root.is_dir() {
        return Err(CoreError::Io {
            path: root.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "not a directory"),
        });
    }
    let mut out = Scan::default();
    let mut found = Vec::new();
    for entry in WalkBuilder::new(root).require_git(false).build() {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                out.errors.push(e.into());
                continue;
            }
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if let Some(lang) = Lang::from_path(entry.path()) {
            found.push((relative(root, entry.path()), entry.into_path(), lang));
        }
    }
    found.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let results: Vec<Result<FileFacts, CoreError>> = found
        .into_par_iter()
        .map(|(rel, abs, lang)| load(&rel, &abs, lang))
        .collect();
    for r in results {
        match r {
            Ok(f) => out.files.push(f),
            Err(e) => out.errors.push(e),
        }
    }
    Ok(out)
}

/// Reads and extracts one file. `rel` becomes the node path.
pub fn load(rel: &str, abs: &Path, lang: Lang) -> Result<FileFacts, CoreError> {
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
    extract(rel, lang, &String::from_utf8_lossy(&bytes)).ok_or_else(|| CoreError::Parse {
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
