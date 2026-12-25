//! Plain text search, listing and line ranges, for what the graph does not
//! cover. Every answer is capped and says so when something was left out.

use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use ignore::overrides::{Override, OverrideBuilder};
use rayon::prelude::*;
use regex::Regex;
use rustiphy_core::scan::{is_indexable, read_source, walk_files};

const MAX_MATCHES: usize = 50;
const MAX_PATHS: usize = 200;
const MAX_OUTPUT_BYTES: usize = 8 * 1024;
const MAX_LINE_CHARS: usize = 200;
/// Files read ahead of the answer: enough to feed every core, little to waste.
const SEARCH_BATCH: usize = 256;
const MAX_SLICE_BYTES: usize = 16 * 1024;
/// Keeps a file without line breaks from being loaded whole.
const MAX_SLICE_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Keys and env files stay out of every answer, even when tracked and visible.
fn is_sensitive(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_ascii_lowercase();
    [".pem", ".key", ".p12", ".pfx"]
        .iter()
        .any(|ext| name.ends_with(ext))
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
        || name.contains(".env")
}

/// Rows up to a count and a size.
struct Rows {
    text: String,
    count: usize,
    max: usize,
}

impl Rows {
    fn new(max: usize) -> Self {
        Self {
            text: String::new(),
            count: 0,
            max,
        }
    }

    /// False when `row` no longer fits.
    fn push(&mut self, row: &str) -> bool {
        if self.count == self.max || self.text.len() + row.len() + 1 > MAX_OUTPUT_BYTES {
            return false;
        }
        self.text.push_str(row);
        self.text.push('\n');
        self.count += 1;
        true
    }

    fn done(self, complete: bool, hint: &str) -> (String, Option<String>) {
        if self.count == 0 {
            return ("no match".to_owned(), None);
        }
        let note = (!complete).then(|| format!("[cut] more than {} shown; {hint}", self.count));
        (self.text, note)
    }
}

/// Matching lines of the text files under `targets`, as `path:line: content`.
/// Files are read in parallel, one batch at a time: rows keep the walk order and
/// a full answer stops the walk.
pub(crate) fn search(targets: &[(String, PathBuf)], pattern: &Regex) -> (String, Option<String>) {
    let mut rows = Rows::new(MAX_MATCHES);
    let hint = "narrow the query or set repo";
    for (prefix, root) in targets {
        let mut files = walk_files(root, None).filter(|(rel, _)| !is_sensitive(rel));
        loop {
            let batch: Vec<_> = files.by_ref().take(SEARCH_BATCH).collect();
            if batch.is_empty() {
                break;
            }
            let found: Vec<Vec<String>> = batch
                .par_iter()
                .map(|(rel, abs)| matches_in(&format!("{prefix}{rel}"), abs, pattern))
                .collect();
            for row in found.iter().flatten() {
                if !rows.push(row) {
                    return rows.done(false, hint);
                }
            }
        }
    }
    rows.done(true, hint)
}

/// Rows of one file, one more than an answer holds at most so a cut shows.
fn matches_in(path: &str, abs: &Path, pattern: &Regex) -> Vec<String> {
    // Binary, oversized and minified files are refused here.
    let Ok(src) = read_source(abs) else {
        return Vec::new();
    };
    src.lines()
        .enumerate()
        .filter(|(_, line)| pattern.is_match(line))
        .take(MAX_MATCHES + 1)
        .map(|(i, line)| {
            let (shown, more) = match line.char_indices().nth(MAX_LINE_CHARS) {
                Some((end, _)) => (&line[..end], "..."),
                None => (line, ""),
            };
            format!("{path}:{}: {shown}{more}", i + 1)
        })
        .collect()
}

pub(crate) fn glob(pattern: &str) -> Result<Override, String> {
    let mut builder = OverrideBuilder::new(".");
    builder
        .add(pattern)
        .and_then(|b| b.build())
        .map_err(|e| format!("invalid glob: {e}"))
}

pub(crate) fn list(
    targets: &[(String, PathBuf)],
    glob: Option<&Override>,
    max_depth: Option<usize>,
) -> (String, Option<String>) {
    let mut rows = Rows::new(MAX_PATHS);
    let hint = "narrow with glob, max_depth or repo";
    for (prefix, root) in targets {
        for (rel, _) in walk_files(root, max_depth) {
            if is_sensitive(&rel) || glob.is_some_and(|g| !g.matched(&rel, false).is_whitelist()) {
                continue;
            }
            if !rows.push(&format!("{prefix}{rel}")) {
                return rows.done(false, hint);
            }
        }
    }
    rows.done(true, hint)
}

/// Lines `start` to `end` of `file`, only if a scan of `root` would visit it:
/// ignored, hidden, linked and outside files stay out of reach.
pub(crate) fn read(
    root: &Path,
    file: &str,
    start: usize,
    end: usize,
    numbered: bool,
) -> Result<(String, Option<String>), String> {
    if start == 0 || end < start {
        return Err(format!(
            "invalid range {start}-{end}: start begins at 1 and end is not before it"
        ));
    }
    let rel = file.replace('\\', "/");
    let rel = rel.trim_start_matches("./");
    if is_sensitive(rel) || !is_indexable(root, rel) {
        return Err(format!("{file} is not a readable file of the repository"));
    }
    let abs = root.join(rel);
    let io = |e: std::io::Error| format!("cannot read {file}: {e}");
    if fs::metadata(&abs).map_err(io)?.len() > MAX_SLICE_FILE_BYTES {
        return Err(format!("{file} is too large to read"));
    }
    let mut reader = BufReader::new(File::open(&abs).map_err(io)?);
    let mut raw = Vec::new();
    let mut text = String::new();
    let mut number = 0;
    while number < end {
        raw.clear();
        if reader.read_until(b'\n', &mut raw).map_err(io)? == 0 {
            break;
        }
        number += 1;
        if number < start {
            continue;
        }
        if raw.contains(&0) {
            return Err(format!("{file} is a binary file"));
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim_end_matches(['\r', '\n']);
        let row = if numbered {
            format!("{number}:{line}\n")
        } else {
            format!("{line}\n")
        };
        if text.len() + row.len() > MAX_SLICE_BYTES {
            if !text.is_empty() {
                let note =
                    format!("[cut] at {MAX_SLICE_BYTES} bytes; continue with start={number}");
                return Ok((text, Some(note)));
            }
            let mut cut = MAX_SLICE_BYTES;
            while !row.is_char_boundary(cut) {
                cut -= 1;
            }
            let note = format!("[cut] line {number} is longer than {MAX_SLICE_BYTES} bytes");
            return Ok((row[..cut].to_owned(), Some(note)));
        }
        text.push_str(&row);
    }
    if number < start {
        return Err(format!(
            "start={start} is past the {number} lines of {file}"
        ));
    }
    Ok((text, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> (tempfile::TempDir, Vec<(String, PathBuf)>) {
        let dir = tempfile::tempdir().unwrap();
        let write = |rel: &str, bytes: &[u8]| {
            let path = dir.path().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        };
        write(".gitignore", b"ignored.txt\n");
        write("ignored.txt", b"needle\n");
        write(".env", b"needle\n");
        write("node_modules/a.js", b"needle\n");
        write("data.bin", b"needle\0\n");
        write("src/deep/a.rs", b"one\r\ntwo needle\nthree\n");
        write(
            "long.txt",
            format!("needle {}\n", "é".repeat(400)).as_bytes(),
        );
        let targets = vec![(String::new(), dir.path().to_path_buf())];
        (dir, targets)
    }

    #[test]
    fn search_skips_ignored_and_binary_files_and_cuts_long_lines() {
        let (_dir, targets) = repo();
        let (text, note) = search(&targets, &Regex::new("needle").unwrap());
        let rows: Vec<&str> = text.lines().collect();
        assert_eq!(rows.len(), 2, "{text}");
        assert!(rows[0].starts_with("long.txt:1: needle é") && rows[0].ends_with("..."));
        assert_eq!(rows[0].chars().count(), "long.txt:1: ".len() + 203);
        assert_eq!(rows[1], "src/deep/a.rs:2: two needle");
        assert_eq!(note, None);
    }

    #[test]
    fn search_and_list_stop_at_their_caps() {
        let (dir, targets) = repo();
        fs::write(dir.path().join("many.txt"), "hit\n".repeat(80)).unwrap();
        let (text, note) = search(&targets, &Regex::new("hit").unwrap());
        assert_eq!(text.lines().count(), MAX_MATCHES);
        assert!(note.unwrap().starts_with("[cut]"));

        fs::write(
            dir.path().join("many.txt"),
            format!("{}\n", "x".repeat(190)).repeat(80),
        )
        .unwrap();
        let (text, note) = search(&targets, &Regex::new("^x").unwrap());
        assert!(text.len() <= MAX_OUTPUT_BYTES && note.is_some());

        for i in 0..MAX_PATHS {
            fs::write(dir.path().join(format!("f{i}")), "").unwrap();
        }
        let (text, note) = list(&targets, None, None);
        assert_eq!(text.lines().count(), MAX_PATHS);
        assert!(note.is_some());
    }

    #[test]
    fn search_keeps_walk_order_across_batches() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..SEARCH_BATCH * 3 {
            let text = if i % 20 == 0 { "hit\n" } else { "miss\n" };
            fs::write(dir.path().join(format!("f{i:04}")), text).unwrap();
        }
        let targets = vec![(String::new(), dir.path().to_path_buf())];
        let (text, note) = search(&targets, &Regex::new("hit").unwrap());
        let expected: String = (0..SEARCH_BATCH * 3)
            .step_by(20)
            .map(|i| format!("f{i:04}:1: hit\n"))
            .collect();
        assert_eq!(text, expected);
        assert_eq!(note, None);
    }

    #[test]
    fn list_filters_by_glob_and_depth() {
        let (_dir, targets) = repo();
        let (all, _) = list(&targets, None, None);
        assert_eq!(all, "data.bin\nlong.txt\nsrc/deep/a.rs\n");
        let rs = glob("*.rs").unwrap();
        assert_eq!(list(&targets, Some(&rs), None).0, "src/deep/a.rs\n");
        assert_eq!(list(&targets, Some(&rs), Some(2)).0, "no match");
        let under = glob("src/**/*.rs").unwrap();
        assert_eq!(list(&targets, Some(&under), None).0, "src/deep/a.rs\n");
        assert!(glob("a{").is_err());
    }

    #[test]
    fn read_returns_the_asked_lines_only_from_visible_files() {
        let (dir, _) = repo();
        let root = dir.path();
        let at = |file: &str, start, end, numbered| read(root, file, start, end, numbered);
        assert_eq!(
            at("src/deep/a.rs", 2, 3, false).unwrap().0,
            "two needle\nthree\n"
        );
        assert_eq!(
            at(".\\src\\deep\\a.rs", 1, 99, true).unwrap().0,
            "1:one\n2:two needle\n3:three\n"
        );
        for (start, end) in [(0, 1), (3, 2), (4, 9)] {
            assert!(
                at("src/deep/a.rs", start, end, false).is_err(),
                "{start}-{end}"
            );
        }
        for file in [
            "ignored.txt",
            ".env",
            "node_modules/a.js",
            "data.bin",
            "src/../.env",
            "src",
        ] {
            assert!(at(file, 1, 1, false).is_err(), "{file}");
        }
    }

    #[test]
    fn keys_and_env_files_are_out_of_reach() {
        let (dir, targets) = repo();
        let names = [
            "server.pem",
            "tls.KEY",
            "a.p12",
            "a.pfx",
            "id_rsa",
            "src/id_ed25519.pub",
            "prod.env",
            "app.env.local",
        ];
        for name in names {
            fs::write(dir.path().join(name), "secret\n").unwrap();
            assert!(read(dir.path(), name, 1, 1, false).is_err(), "{name}");
        }
        assert_eq!(
            search(&targets, &Regex::new("secret").unwrap()).0,
            "no match"
        );
        assert_eq!(
            list(&targets, None, None).0,
            "data.bin\nlong.txt\nsrc/deep/a.rs\n"
        );
    }

    #[test]
    fn read_caps_its_bytes() {
        let (dir, _) = repo();
        fs::write(
            dir.path().join("big.txt"),
            format!("{}\n", "y".repeat(100)).repeat(500),
        )
        .unwrap();
        let (text, note) = read(dir.path(), "big.txt", 1, 500, false).unwrap();
        assert!(text.len() <= MAX_SLICE_BYTES);
        let next = text.lines().count() + 1;
        assert!(note.unwrap().ends_with(&format!("start={next}")));

        fs::write(dir.path().join("big.txt"), "é".repeat(MAX_SLICE_BYTES)).unwrap();
        let (text, note) = read(dir.path(), "big.txt", 1, 1, false).unwrap();
        assert!(text.len() <= MAX_SLICE_BYTES && note.is_some());
    }
}
