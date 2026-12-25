use std::collections::BTreeMap;
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ignore::WalkBuilder;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::extract::FileFacts;
use crate::jsconfig::JsAliases;
use crate::lang::{Engine, Lang, LanguageRegistry};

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
    ".rustiphy-workspace",
    "dist",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
];

/// Minified bundles and type declarations: generated, and costly in tokens for no insight.
const GENERATED_SUFFIXES: &[&str] = &[".min.js", ".min.mjs", ".min.cjs", ".bundle.js", ".d.ts"];

/// Text above this size with lines this long on average is a bundle,
/// whatever its name (`index-D2taHmyB.js`).
const MINIFIED_MIN_BYTES: usize = 10 * 1024;
const MINIFIED_AVG_LINE: usize = 500;

/// A NUL byte this early means the file is not text.
const BINARY_PROBE: usize = 8 * 1024;

/// A file's size and modification time, used to skip re-reading unchanged files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    size: u64,
    mtime_ns: u64,
}

impl Stamp {
    /// `None` when the mtime is too recent to trust: an edit in the same
    /// timestamp tick would keep the stamp identical (racy-git problem).
    pub fn of(meta: &Metadata) -> Option<Self> {
        let mtime = meta.modified().ok()?;
        if mtime.checked_add(Duration::from_secs(2))? > SystemTime::now() {
            return None;
        }
        let ns = mtime.duration_since(UNIX_EPOCH).ok()?.as_nanos();
        Some(Self {
            size: meta.len(),
            mtime_ns: u64::try_from(ns).ok()?,
        })
    }
}

/// Why a file that could hold code is not in the graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SkipReason {
    TooLarge,
    Minified,
    Generated,
    Binary,
    Unrecognized,
}

impl SkipReason {
    fn of(e: &CoreError) -> Option<Self> {
        Some(match e {
            CoreError::TooLarge { .. } => Self::TooLarge,
            CoreError::Minified { .. } => Self::Minified,
            CoreError::Generated { .. } => Self::Generated,
            CoreError::Binary { .. } => Self::Binary,
            CoreError::Unrecognized { .. } => Self::Unrecognized,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TooLarge => "too large",
            Self::Minified => "minified",
            Self::Generated => "generated",
            Self::Binary => "binary",
            Self::Unrecognized => "not code",
        }
    }
}

/// A file left out, with its disk state so it is not read again until it changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skipped {
    pub reason: SkipReason,
    pub(crate) stamp: Option<Stamp>,
}

impl Skipped {
    /// `None` when `e` is a failure rather than a decision.
    pub(crate) fn of(e: &CoreError, stamp: Option<Stamp>) -> Option<Self> {
        SkipReason::of(e).map(|reason| Self { reason, stamp })
    }
}

/// Result of a repository scan. `files` is sorted by path; per-file failures
/// land in `errors` instead of aborting the scan.
#[derive(Debug, Default)]
pub struct Scan {
    pub files: Vec<FileFacts>,
    pub errors: Vec<CoreError>,
    pub skipped: BTreeMap<String, Skipped>,
    pub registry: Arc<LanguageRegistry>,
}

/// A file that may hold code, found by the walker.
#[derive(Debug, Clone)]
pub struct SourceFile {
    /// Root-relative, `/`-separated.
    pub rel: String,
    pub abs: PathBuf,
}

/// Walks `root` honoring `.gitignore`/`.ignore` and [`EXCLUDED_DIRS`], then parses supported files in parallel.
pub fn scan(root: &Path) -> Result<Scan, CoreError> {
    let registry = LanguageRegistry::load(root)?;
    let (found, mut errors) = source_files(root, &registry)?;
    let aliases = JsAliases::load(root);
    let results: Vec<(String, Option<Stamp>, Result<FileFacts, CoreError>)> = found
        .into_par_iter()
        .map(|f| {
            // Stat before reading: a write in between leaves an older stamp, which only costs a re-read.
            let stamp = fs::metadata(&f.abs).ok().as_ref().and_then(Stamp::of);
            let facts = read_text(&f.abs)
                .and_then(|text| facts_of(&f.rel, &f.abs, &text, &registry, Some(&aliases)));
            (f.rel, stamp, facts)
        })
        .collect();
    let mut files = Vec::with_capacity(results.len());
    let mut skipped = BTreeMap::new();
    for (rel, stamp, facts) in results {
        match facts {
            Ok(f) => files.push(FileFacts { stamp, ..f }),
            Err(e) => {
                let skip = Skipped::of(&e, stamp);
                skipped.extend(skip.map(|s| (rel, s)));
                // Files that were never code are only counted.
                if skip.is_none_or(|s| s.reason <= SkipReason::Minified) {
                    errors.push(e);
                }
            }
        }
    }
    Ok(Scan {
        files,
        errors,
        skipped,
        registry,
    })
}

/// Lists the files under `root` that may hold code, sorted by relative path,
/// without reading them.
pub fn source_files(
    root: &Path,
    registry: &LanguageRegistry,
) -> Result<(Vec<SourceFile>, Vec<CoreError>), CoreError> {
    if !root.is_dir() {
        return Err(CoreError::Io {
            path: root.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "not a directory"),
        });
    }
    let mut found = Vec::new();
    let mut errors = Vec::new();
    for entry in walker(root, None).build() {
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
        let rel = relative(root, entry.path());
        if !is_excluded(&rel) && registry.is_candidate(&rel) {
            found.push(SourceFile {
                rel,
                abs: entry.into_path(),
            });
        }
    }
    found.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    Ok((found, errors))
}

/// Every file under `root` whose name satisfies `wanted`, sorted: `(relative path, path)`.
pub(crate) fn named_files(root: &Path, wanted: impl Fn(&str) -> bool) -> Vec<(String, PathBuf)> {
    let mut found: Vec<(String, PathBuf)> = walker(root, None)
        .build()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .filter(|e| e.file_name().to_str().is_some_and(&wanted))
        .map(|e| (relative(root, e.path()), e.into_path()))
        .collect();
    found.sort_unstable();
    found
}

/// True when a path component is one of [`EXCLUDED_DIRS`] or the file is generated.
pub fn is_excluded(rel: &str) -> bool {
    rel.split('/').any(|c| EXCLUDED_DIRS.contains(&c))
        || GENERATED_SUFFIXES.iter().any(|s| rel.ends_with(s))
}

/// Whether a full scan would visit `rel`. Walks only the directories leading
/// to it, so nested `.gitignore` files apply at the cost of a few `readdir`.
pub fn is_indexable(root: &Path, rel: &str) -> bool {
    walker(root, Some(rel.to_owned()))
        .build()
        .filter_map(Result::ok)
        .any(|e| e.file_type().is_some_and(|t| t.is_file()) && relative(root, e.path()) == rel)
}

/// Every file a scan would visit, code or not, in name order: `(relative path, path)`.
/// Lazy, so a caller with enough answers stops the walk.
pub fn walk_files(
    root: &Path,
    max_depth: Option<usize>,
) -> impl Iterator<Item = (String, PathBuf)> {
    let base = root.to_path_buf();
    walker(root, None)
        .max_depth(max_depth)
        .sort_by_file_name(|a, b| a.cmp(b))
        .build()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        .map(move |e| (relative(&base, e.path()), e.into_path()))
}

fn walker(root: &Path, only: Option<String>) -> WalkBuilder {
    let base = root.to_path_buf();
    let mut builder = WalkBuilder::new(root);
    builder.require_git(false).filter_entry(move |e| {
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
    });
    builder
}

fn is_minified(abs: &Path, bytes: &[u8]) -> bool {
    let formatted = Lang::from_path(abs).is_some_and(|l| l.is_core() && l != Lang::JAVASCRIPT);
    !formatted
        && bytes.len() >= MINIFIED_MIN_BYTES
        && bytes.len() / bytes.split(|&b| b == b'\n').count() >= MINIFIED_AVG_LINE
}

/// Whether the head of a file says a tool wrote it.
fn is_generated(src: &str) -> bool {
    let mut end = src.len().min(1024);
    while !src.is_char_boundary(end) {
        end -= 1;
    }
    let head = &src[..end];
    head.contains("@generated")
        || head.contains("DO NOT EDIT") && head.to_ascii_lowercase().contains("generated")
}

/// A file as text.
pub(crate) struct Text {
    pub(crate) src: String,
    /// Some bytes were not UTF-8 and got replaced.
    lossy: bool,
}

/// Reads a source file, rejecting binaries, files above [`MAX_FILE_BYTES`] and
/// minified bundles.
pub fn read_source(abs: &Path) -> Result<String, CoreError> {
    read_text(abs).map(|t| t.src)
}

pub(crate) fn read_text(abs: &Path) -> Result<Text, CoreError> {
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
    if bytes[..bytes.len().min(BINARY_PROBE)].contains(&0) {
        return Err(CoreError::Binary {
            path: abs.to_path_buf(),
        });
    }
    if is_minified(abs, &bytes) {
        return Err(CoreError::Minified {
            path: abs.to_path_buf(),
        });
    }
    Ok(match String::from_utf8(bytes) {
        Ok(src) => Text { src, lossy: false },
        Err(e) => Text {
            src: String::from_utf8_lossy(e.as_bytes()).into_owned(),
            lossy: true,
        },
    })
}

/// Extracts one file already read, or says why it is left out.
pub(crate) fn facts_of(
    rel: &str,
    abs: &Path,
    text: &Text,
    registry: &LanguageRegistry,
    aliases: Option<&JsAliases>,
) -> Result<FileFacts, CoreError> {
    let path = || abs.to_path_buf();
    let lang = registry
        .detect(rel, &text.src)
        .ok_or_else(|| CoreError::Unrecognized { path: path() })?;
    // A parser recovers from a few odd bytes; text patterns must not guess on them.
    if text.lossy && registry.engine(lang) != Engine::TreeSitter {
        return Err(CoreError::Binary { path: path() });
    }
    if !lang.is_core() && is_generated(&text.src) {
        return Err(CoreError::Generated { path: path() });
    }
    let facts = registry
        .extract(rel, lang, &text.src, aliases)
        .ok_or_else(|| CoreError::Parse { path: path() })?;
    if !registry.knows(lang) && facts.nodes.len() == 1 {
        return Err(CoreError::Unrecognized { path: path() });
    }
    Ok(facts)
}

/// Metadata of `rel` under `root` when it is a regular file reached without
/// any link: the walk follows none, so nothing else may either.
pub(crate) fn plain_file(root: &Path, rel: &str) -> Option<Metadata> {
    let mut path = root.to_path_buf();
    let mut meta = None;
    for part in rel.split('/') {
        path.push(part);
        meta = Some(
            fs::symlink_metadata(&path)
                .ok()
                .filter(|m| !m.is_symlink())?,
        );
    }
    meta.filter(Metadata::is_file)
}

/// Reads a file through which a repository configures its analysis: never
/// through a link, which could name any file, nor beyond `limit` bytes.
pub(crate) fn read_config(path: &Path, limit: u64) -> io::Result<String> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other(
            "not a regular file, links are not followed",
        ));
    }
    let mut text = String::new();
    File::open(path)?
        .take(limit + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(io::Error::other(format!("larger than {limit} bytes")));
    }
    Ok(text)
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
