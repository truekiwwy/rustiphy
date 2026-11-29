use std::fs;

use rustiphy_core::{CodeGraph, EdgeKind, communities, scan};

#[test]
fn scans_supported_files_and_respects_gitignore() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src/nested")).unwrap();
    fs::create_dir_all(root.join("ignored")).unwrap();
    fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn entry() { nested::work(); }",
    )
    .unwrap();
    fs::write(root.join("src/nested/mod.rs"), "pub fn work() {}").unwrap();
    fs::write(root.join("src/tool.py"), "def tool():\n    pass\n").unwrap();
    fs::write(root.join("ignored/skip.rs"), "fn skip() {}").unwrap();
    fs::write(root.join("notes.txt"), "not code").unwrap();

    let scan = scan(root).unwrap();
    assert!(scan.errors.is_empty(), "{:?}", scan.errors);
    let paths: Vec<&str> = scan.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["src/lib.rs", "src/nested/mod.rs", "src/tool.py"]);

    let g = CodeGraph::build(&scan.files);
    let entry = g.index_of("src/lib.rs#entry").unwrap();
    let work = g.index_of("src/nested/mod.rs#work").unwrap();
    assert_eq!(
        g.graph().find_edge(entry, work).map(|e| g.graph()[e]),
        Some(EdgeKind::Calls)
    );
    assert_eq!(communities(&g).len(), g.graph().node_count());
}

#[test]
fn missing_root_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(scan(&dir.path().join("nope")).is_err());
}
