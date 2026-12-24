use std::fs;

use rustiphy_core::{CodeGraph, EdgeKind, LanguageRegistry, scan};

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
    assert_eq!(g.communities().len(), g.graph().node_count());
}

#[test]
fn tsconfig_aliases_resolve_exact_modules() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src/lib")).unwrap();
    fs::create_dir_all(root.join("packages/x/src/lib")).unwrap();
    fs::create_dir_all(root.join("app")).unwrap();
    fs::write(
        root.join("tsconfig.json"),
        r#"{
          // paths are exact, not suffix matches
          "compilerOptions": {"paths": {"@/*": ["./src/*"]}},
        }"#,
    )
    .unwrap();
    fs::write(root.join("src/lib/db.ts"), "export function save() {}\n").unwrap();
    fs::write(
        root.join("packages/x/src/lib/db.ts"),
        "export function save() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("app/page.ts"),
        "import { save } from \"@/lib/db\";\nexport function run() { save(); }\n",
    )
    .unwrap();

    let scanned = scan(root).unwrap();
    assert!(scanned.errors.is_empty(), "{:?}", scanned.errors);
    let mut g = CodeGraph::build(&scanned.files);
    let run = g.index_of("app/page.ts#run").unwrap();
    let save = g.index_of("src/lib/db.ts#save").unwrap();
    let shadow = g.index_of("packages/x/src/lib/db.ts#save").unwrap();
    assert_eq!(
        g.graph().find_edge(run, save).map(|e| g.graph()[e]),
        Some(EdgeKind::Calls)
    );
    assert!(g.graph().find_edge(run, shadow).is_none());

    fs::write(
        root.join("app/page.ts"),
        "import { save } from \"@/lib/db\";\nexport function again() { save(); }\n",
    )
    .unwrap();
    g.update_file(root, "app/page.ts").unwrap();
    let again = g.index_of("app/page.ts#again").unwrap();
    assert_eq!(
        g.graph().find_edge(again, save).map(|e| g.graph()[e]),
        Some(EdgeKind::Calls)
    );
}

#[test]
fn missing_root_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(scan(&dir.path().join("nope")).is_err());
}

#[test]
fn test_default_exclusions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for rel in [
        "node_modules/pkg/index.js",
        "target/debug/build.rs",
        ".rustiphy/cache.rs",
        ".venv/lib/site.py",
        "venv/lib/site.py",
        "src/__pycache__/m.py",
        "src/keep.rs",
    ] {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "fn x() {}").unwrap();
    }
    let (files, errors) = scan::source_files(root, &LanguageRegistry::builtin()).unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    let rels: Vec<&str> = files.iter().map(|f| f.rel.as_str()).collect();
    assert_eq!(rels, ["src/keep.rs"]);
    assert!(scan::is_excluded("a/node_modules/b.js"));
    assert!(!scan::is_excluded("src/targets.rs"));
}

#[test]
fn is_indexable_follows_nested_gitignore() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("a/gen")).unwrap();
    fs::write(root.join("a/.gitignore"), "gen/\n").unwrap();
    fs::write(root.join("a/gen/out.rs"), "fn x() {}").unwrap();
    fs::write(root.join("a/lib.rs"), "fn y() {}").unwrap();
    assert!(scan::is_indexable(root, "a/lib.rs"));
    assert!(!scan::is_indexable(root, "a/gen/out.rs"));
    assert!(!scan::is_indexable(root, "a/missing.rs"));
}

#[test]
fn test_generated_files_are_excluded() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for rel in [
        "dist/app.js",
        "web/app.min.js",
        "types/api.d.ts",
        "src/app.ts",
    ] {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "function x() {}").unwrap();
    }
    let (files, _) = scan::source_files(root, &LanguageRegistry::builtin()).unwrap();
    let rels: Vec<&str> = files.iter().map(|f| f.rel.as_str()).collect();
    assert_eq!(rels, ["src/app.ts"]);
}

#[test]
fn minified_bundles_are_skipped_whatever_their_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let line = "function a(b){return b}";
    fs::write(root.join("index-D2taHmyB.js"), line.repeat(1000)).unwrap();
    fs::write(root.join("large.js"), format!("{line}\n").repeat(1000)).unwrap();
    fs::write(root.join("one_liner.js"), line.repeat(30)).unwrap();
    let scan = scan(root).unwrap();
    let paths: Vec<&str> = scan.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["large.js", "one_liner.js"]);
    assert!(scan.errors[0].to_string().ends_with("minified bundle"));
}

#[test]
fn generated_and_minified_files_are_skipped_in_every_language() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src/proto")).unwrap();
    fs::write(
        root.join("src/proto/service_pb2.py"),
        "# Generated by the protocol buffer compiler.  DO NOT EDIT!\ndef f():\n    pass\n",
    )
    .unwrap();
    fs::write(
        root.join("src/client.ts"),
        "// @generated by a tool\nexport function f() {}\n",
    )
    .unwrap();
    fs::write(root.join("src/one_liner.py"), "def a(b): return b;".repeat(1000)).unwrap();
    fs::write(root.join("src/hand.py"), "def hand():\n    pass\n").unwrap();
    let scan = scan(root).unwrap();
    let paths: Vec<&str> = scan.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["src/hand.py"]);
    assert_eq!(scan.skipped["src/proto/service_pb2.py"].reason.as_str(), "generated");
    assert_eq!(scan.skipped["src/client.ts"].reason.as_str(), "generated");
    assert_eq!(scan.skipped["src/one_liner.py"].reason.as_str(), "minified");
}

#[cfg(unix)]
#[test]
fn non_utf8_file_names_are_left_out_instead_of_renamed() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/ok.rs"), "fn ok() {}").unwrap();
    fs::write(root.join("src").join(OsStr::from_bytes(b"caf\xe9.rs")), "fn a() {}").unwrap();
    fs::write(root.join("src").join(OsStr::from_bytes(b"caf\xe8.rs")), "fn b() {}").unwrap();
    let (files, _) = scan::source_files(root, &LanguageRegistry::builtin()).unwrap();
    let rels: Vec<&str> = files.iter().map(|f| f.rel.as_str()).collect();
    assert_eq!(rels, ["src/ok.rs"]);
}
