use std::fs;
use std::path::Path;
use std::time::Instant;

use petgraph::visit::{EdgeRef, IntoEdgeReferences};
use rustiphy_core::{CodeGraph, CoreError, EdgeId, GraphStore, Node, reconcile, scan, sync_paths};

type Snapshot = (Vec<Node>, Vec<EdgeId>, Vec<(String, u32)>);

/// Order-independent view of a graph: nodes, edges and communities by id.
fn snapshot(g: &CodeGraph) -> Snapshot {
    let graph = g.graph();
    let mut nodes: Vec<Node> = graph.node_weights().cloned().collect();
    nodes.sort_by(|a, b| a.id.cmp(&b.id));
    let mut edges: Vec<EdgeId> = graph
        .edge_references()
        .map(|e| g.edge_id((e.source(), e.target(), *e.weight())))
        .collect();
    edges.sort();
    let mut communities: Vec<(String, u32)> = g
        .communities()
        .iter()
        .map(|(ix, c)| (graph[*ix].id.clone(), *c))
        .collect();
    communities.sort();
    (nodes, edges, communities)
}

fn cold(root: &Path) -> CodeGraph {
    let scan = scan(root).unwrap();
    assert!(scan.errors.is_empty(), "{:?}", scan.errors);
    CodeGraph::build(&scan.files)
}

fn write(root: &Path, rel: &str, src: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, src).unwrap();
}

fn has_edge(g: &CodeGraph, from: &str, to: &str) -> bool {
    snapshot(g).1.iter().any(|(a, _, b)| a == from && b == to)
}

#[test]
fn test_redb_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "src/lib.rs",
        "use crate::util::helper;\npub fn entry() { helper(); }",
    );
    write(
        root,
        "src/util.rs",
        "pub fn helper() {}\npub struct S;\nimpl S { fn go(&self) { self.go(); } }",
    );
    write(
        root,
        "app.py",
        "from models import Repo\ndef run(r):\n    r.store()\n",
    );
    write(
        root,
        "models.py",
        "class Repo:\n    def store(self):\n        pass\n",
    );
    let g = cold(root);

    let db = GraphStore::default_path(root);
    GraphStore::open_or_create(&db)
        .unwrap()
        .save_full_graph(&g, root)
        .unwrap();
    // A fresh handle proves the data comes from disk.
    let loaded = GraphStore::open_or_create(&db)
        .unwrap()
        .load_graph()
        .unwrap()
        .expect("index exists");
    assert_eq!(snapshot(&loaded), snapshot(&g));
    assert!(has_edge(&loaded, "app.py#run", "models.py#Repo.store"));
}

#[test]
fn load_without_index_is_none() {
    let dir = tempfile::tempdir().unwrap();
    let store = GraphStore::open_or_create(&dir.path().join("x/index.redb")).unwrap();
    assert!(store.load_graph().unwrap().is_none());
}

#[test]
fn test_incremental_update_equivalence() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "src/lib.rs",
        "use crate::util::helper;\npub fn entry() { helper(); old(); }",
    );
    write(root, "src/util.rs", "pub fn helper() {}\npub fn old() {}");
    write(
        root,
        "src/model.rs",
        "pub struct User;\nimpl User { pub fn save(&self) {} }",
    );
    write(
        root,
        "app.py",
        "from models import Repo\ndef run(r):\n    r.store()\n    build()\n",
    );
    write(
        root,
        "models.py",
        "class Repo:\n    def store(self):\n        pass\n",
    );

    let mut g = cold(root);
    let db = GraphStore::default_path(root);
    let mut store = GraphStore::open_or_create(&db).unwrap();
    store.save_full_graph(&g, root).unwrap();
    assert!(has_edge(&g, "src/lib.rs#entry", "src/util.rs#old"));
    assert!(has_edge(&g, "app.py#run", "models.py#Repo.store"));

    let step = |g: &mut CodeGraph, rel: &str, src: Option<&str>| {
        match src {
            Some(src) => write(root, rel, src),
            None => fs::remove_file(root.join(rel)).unwrap(),
        }
        let st = g.update_file(root, rel).unwrap();
        store.apply(g, &st).unwrap();
        assert_eq!(snapshot(g), snapshot(&cold(root)), "after updating {rel}");
        st
    };

    // A call to a function that does not exist yet, then the function itself.
    step(
        &mut g,
        "src/util.rs",
        Some("pub fn helper() { fresh(); }\npub fn old() {}"),
    );
    step(
        &mut g,
        "src/util.rs",
        Some("pub fn helper() { fresh(); }\npub fn old() {}\npub fn fresh() {}"),
    );
    assert!(has_edge(&g, "src/util.rs#helper", "src/util.rs#fresh"));

    // A new file defines a name another file already calls.
    step(&mut g, "tools.py", Some("def build():\n    pass\n"));
    assert!(has_edge(&g, "app.py#run", "tools.py#build"));

    // Removing a function drops its callers' edges in other files.
    step(
        &mut g,
        "src/util.rs",
        Some("pub fn helper() { fresh(); }\npub fn fresh() {}"),
    );
    assert!(g.index_of("src/util.rs#old").is_none());

    // Shifted lines keep ids and hashes: only the file node changes.
    let st = step(
        &mut g,
        "src/model.rs",
        Some("// header\n\npub struct User;\nimpl User { pub fn save(&self) {} }"),
    );
    assert_eq!(
        (st.nodes_added, st.nodes_changed, st.nodes_removed),
        (0, 1, 0)
    );
    assert_eq!((st.edges_added, st.edges_removed), (0, 0));
    assert!(!st.communities_recomputed);
    assert!(st.delta.nodes.contains("src/model.rs#User::save"));

    // Unchanged content is a no-op.
    assert!(g.update_file(root, "src/model.rs").unwrap().is_unchanged());

    // Deleting a file removes its nodes and the edges pointing into it.
    step(&mut g, "models.py", None);
    assert!(!has_edge(&g, "app.py#run", "models.py#Repo.store"));

    // Every delta was persisted: reloading gives the same graph.
    drop(store);
    let reloaded = GraphStore::open_or_create(&db)
        .unwrap()
        .load_graph()
        .unwrap()
        .unwrap();
    assert_eq!(snapshot(&reloaded), snapshot(&g));
}

/// On-access antivirus scans make the first read of a just-written file cost
/// several ms on Windows. The watcher reads after a 100 ms debounce, once the
/// scan is done, so measure with the scan already out of the way.
fn warm(root: &Path, rel: &str) {
    fs::read(root.join(rel)).unwrap();
}

#[test]
fn test_incremental_update_latency() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for i in 0..1000 {
        let prev = i.max(1) - 1;
        let body: String = (0..5)
            .map(|j| {
                format!(
                    "pub fn f{i}_{j}() {{ f{i}_{}(); crate::m{prev}::f{prev}_0(); }}\n",
                    (j + 1) % 5
                )
            })
            .collect();
        write(root, &format!("src/m{i}.rs"), &body);
    }
    let mut g = cold(root);
    let rel = "src/m500.rs";
    let original = fs::read_to_string(root.join(rel)).unwrap();

    // Body edit without new calls: no edge change, no Louvain.
    write(
        root,
        rel,
        &original.replacen("f500_1(); ", "f500_1(); let _x = 1; ", 1),
    );
    warm(root, rel);
    let t = Instant::now();
    let st = g.update_file(root, rel).unwrap();
    let body_edit = t.elapsed();
    assert_eq!(st.nodes_changed, 2);
    assert_eq!((st.edges_added, st.edges_removed), (0, 0));
    assert!(!st.communities_recomputed);

    // New function and call: edges change and communities are recomputed.
    write(
        root,
        rel,
        &format!("{original}pub fn extra() {{ f500_0(); }}\n"),
    );
    warm(root, rel);
    let t = Instant::now();
    let st = g.update_file(root, rel).unwrap();
    let structural = t.elapsed();
    assert!(st.edges_added > 0 && st.communities_recomputed);

    println!("update_file on 1000 files: body edit {body_edit:?}, structural {structural:?}");
    let limit_ms = if cfg!(debug_assertions) { 200 } else { 5 };
    for took in [body_edit, structural] {
        assert!(took.as_millis() < limit_ms, "update took {took:?}");
    }
}

/// A fixed mtime, so rewriting a file can reproduce its stamp exactly.
fn age(path: &Path, secs: u64) {
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 - secs);
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

#[test]
fn test_unchanged_stamp_skips_reading_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "a.rs", "pub fn one() {}");
    age(&root.join("a.rs"), 3600);
    let mut g = cold(root);
    assert!(g.update_file(root, "a.rs").unwrap().is_unchanged());

    // Same size and mtime, different content: only the stamp can tell it apart,
    // so the update is skipped. This proves the file is not read again.
    write(root, "a.rs", "pub fn two() {}");
    age(&root.join("a.rs"), 3600);
    assert!(g.update_file(root, "a.rs").unwrap().is_unchanged());
    assert!(g.index_of("a.rs#one").is_some());

    age(&root.join("a.rs"), 1800);
    assert!(!g.update_file(root, "a.rs").unwrap().is_unchanged());
    assert!(g.index_of("a.rs#two").is_some());
}

#[test]
fn test_recent_edit_is_never_trusted_by_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "a.rs", "pub fn one() {}");
    let mut g = cold(root);
    g.update_file(root, "a.rs").unwrap();
    write(root, "a.rs", "pub fn two() {}");
    assert!(!g.update_file(root, "a.rs").unwrap().is_unchanged());
}

#[test]
fn test_stamps_survive_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "a.rs", "pub fn one() {}");
    age(&root.join("a.rs"), 3600);
    let mut store = GraphStore::open_or_create(&dir.path().join("idx.redb")).unwrap();
    let mut g = cold(root);
    g.update_file(root, "a.rs").unwrap();
    store.save_full_graph(&g, root).unwrap();

    let mut loaded = store.load_graph().unwrap().unwrap();
    write(root, "a.rs", "pub fn two() {}");
    age(&root.join("a.rs"), 3600);
    assert!(loaded.update_file(root, "a.rs").unwrap().is_unchanged());
}

#[test]
fn matches_disk_detects_any_change() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "a.rs", "pub fn one() {}");
    age(&root.join("a.rs"), 3600);
    let mut store = GraphStore::open_or_create(&GraphStore::default_path(root)).unwrap();
    let g = cold(root);
    store.save_full_graph(&g, root).unwrap();
    assert_eq!(store.matches_disk(root).unwrap(), Some(true));

    // A modified file, a removed file and an added file all invalidate the shortcut.
    write(root, "a.rs", "pub fn two() {}");
    age(&root.join("a.rs"), 1800);
    assert_eq!(store.matches_disk(root).unwrap(), Some(false));
    let mut current = g;
    reconcile(&mut current, Some(&store), root).unwrap();
    assert_eq!(store.matches_disk(root).unwrap(), Some(true));

    write(root, "b.rs", "pub fn b() {}");
    age(&root.join("b.rs"), 3600);
    assert_eq!(store.matches_disk(root).unwrap(), Some(false));
    fs::remove_file(root.join("b.rs")).unwrap();
    fs::remove_file(root.join("a.rs")).unwrap();
    assert_eq!(store.matches_disk(root).unwrap(), Some(false));
}

#[test]
fn test_malformed_files_do_not_abort_the_scan() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "good.rs", "pub fn good() {}");
    write(root, "trunc.rs", "pub fn broken( {{ struct");
    write(root, "trunc.py", "def f(:\n  class");
    write(root, "empty.ts", "");
    fs::write(root.join("bin.js"), [0xff, 0xfe, 0x00, 0x80, 0x7b, 0x7b]).unwrap();
    write(
        root,
        "deep.rs",
        &format!("fn f() {}{}{}", "{", "{".repeat(20_000), "}".repeat(20_000)),
    );
    let scan = scan(root).unwrap();
    assert!(scan.files.iter().any(|f| f.path == "good.rs"));
    let g = CodeGraph::build(&scan.files);
    assert!(g.index_of("good.rs#good").is_some());
}

/// Three linked files with an index, for the batch tests.
fn indexed(root: &Path) -> (CodeGraph, GraphStore) {
    write(root, "a.rs", "pub fn a() { b(); }");
    write(root, "b.rs", "pub fn b() { c(); }");
    write(root, "c.rs", "pub fn c() {}");
    let g = cold(root);
    let mut store = GraphStore::open_or_create(&GraphStore::default_path(root)).unwrap();
    store.save_full_graph(&g, root).unwrap();
    (g, store)
}

#[test]
fn reconcile_batches_match_cold_build() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (mut g, store) = indexed(root);
    // Edited, removed and added files that depend on each other, in one batch.
    write(root, "a.rs", "pub fn a() { d(); b2(); }");
    write(root, "b.rs", "pub fn b2() { a(); }");
    fs::remove_file(root.join("c.rs")).unwrap();
    write(root, "sub/d.rs", "pub fn d() { a(); }");

    let report = reconcile(&mut g, Some(&store), root).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    let changed: Vec<&str> = report.changed.iter().map(|f| f.rel.as_str()).collect();
    assert_eq!(changed, ["a.rs", "b.rs", "c.rs", "sub/d.rs"]);
    let expected = snapshot(&cold(root));
    assert_eq!(snapshot(&g), expected);
    assert_eq!(snapshot(&store.load_graph().unwrap().unwrap()), expected);
}

#[test]
fn newly_ignored_file_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (mut g, store) = indexed(root);
    write(root, ".gitignore", "b.rs\n");
    let mut watched = store.load_graph().unwrap().unwrap();
    sync_paths(
        &mut watched,
        None,
        root,
        [root.join(".gitignore").as_path()],
    )
    .unwrap();
    assert!(!watched.has_file("b.rs"));

    reconcile(&mut g, Some(&store), root).unwrap();
    assert_eq!(snapshot(&g), snapshot(&cold(root)));
    assert!(!store.load_graph().unwrap().unwrap().has_file("b.rs"));
}

/// Windows only: elsewhere an open file can still be read.
#[cfg(windows)]
#[test]
fn locked_file_does_not_abort_load() {
    use std::os::windows::fs::OpenOptionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (mut g, store) = indexed(root);
    write(root, "a.rs", "pub fn renamed() {}");
    write(root, "b.rs", "pub fn b3() {}");
    let lock = fs::File::options()
        .read(true)
        .share_mode(0)
        .open(root.join("a.rs"))
        .unwrap();

    let report = reconcile(&mut g, Some(&store), root).unwrap();
    assert_eq!(report.errors.len(), 1);
    assert!(g.index_of("a.rs#a").is_some(), "keeps its previous state");
    assert!(g.index_of("b.rs#b3").is_some(), "the others are updated");

    drop(lock);
    reconcile(&mut g, Some(&store), root).unwrap();
    assert_eq!(snapshot(&g), snapshot(&cold(root)));
}

/// Every single-file change must give the graph a cold build gives, including
/// when the link to the changed symbol goes through re-exports.
#[test]
fn reexport_changes_match_cold_build() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let base = [
        (
            "src/lib.rs",
            "pub use imp::real as shown;\npub use deep::*;",
        ),
        ("src/imp.rs", "pub fn real() {}"),
        ("src/deep.rs", "pub struct Deep;"),
        (
            "src/user.rs",
            "use crate::{shown, Deep};\nfn go() { shown(); }",
        ),
        ("ts/index.ts", "export * from './mid';"),
        ("ts/mid.ts", "export { inner as outer } from './leaf';"),
        (
            "ts/leaf.ts",
            "export function inner() {}\nexport default inner;",
        ),
        (
            "ts/use.ts",
            "import { outer } from '.';\nimport d from './leaf';\nfunction go() { outer(); d(); }",
        ),
        ("py/pkg/__init__.py", "from .impl import run\n"),
        ("py/pkg/impl.py", "def run(): pass\n"),
        ("py/app.py", "from pkg import run as r\ndef go(): r()\n"),
    ];
    for (rel, src) in base {
        write(root, rel, src);
    }
    let mut g = cold(root);
    assert!(has_edge(&g, "src/user.rs#go", "src/imp.rs#real"));
    assert!(has_edge(&g, "src/user.rs", "src/deep.rs#Deep"));
    assert!(has_edge(&g, "ts/use.ts#go", "ts/leaf.ts#inner"));
    assert!(has_edge(&g, "py/app.py#go", "py/pkg/impl.py#run"));

    let steps = [
        ("src/imp.rs", Some("pub fn gone() {}")),
        ("src/imp.rs", Some("pub fn real() {}")),
        ("src/lib.rs", Some("pub use imp::real as other;")),
        (
            "src/lib.rs",
            Some("pub use imp::real as shown;\npub use deep::*;"),
        ),
        ("src/deep.rs", None),
        ("src/deep.rs", Some("pub struct Deep;")),
        ("ts/leaf.ts", Some("export function renamed() {}")),
        (
            "ts/leaf.ts",
            Some("export function inner() {}\nexport default inner;"),
        ),
        ("ts/mid.ts", None),
        (
            "ts/mid.ts",
            Some("export { inner as outer } from './leaf';"),
        ),
        ("ts/index.ts", Some("export const nothing = 1;")),
        ("ts/index.ts", Some("export * from './mid';")),
        ("ts/leaf.ts", None),
        ("ts/leaf/index.ts", Some("export function inner() {}")),
        ("py/pkg/__init__.py", Some("")),
        ("py/pkg/__init__.py", Some("from .impl import *\n")),
        ("py/pkg/impl.py", Some("def walk(): pass\n")),
        ("py/pkg/__init__.py", None),
    ];
    for (rel, src) in steps {
        match src {
            Some(src) => write(root, rel, src),
            None => fs::remove_file(root.join(rel)).unwrap(),
        }
        g.update_file(root, rel).unwrap();
        assert_eq!(snapshot(&g), snapshot(&cold(root)), "after {rel}: {src:?}");
    }
}

#[test]
fn constant_macro_and_value_changes_match_cold_build() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let user = "use crate::a::{load, LIMIT};\nfn go() { each(load); each(LIMIT); shout!(); }";
    write(root, "src/user.rs", user);
    write(
        root,
        "src/a.rs",
        "pub const LIMIT: u8 = 1;\npub fn load() {}",
    );
    write(root, "src/m.rs", "macro_rules! shout { () => {} }");
    let mut g = cold(root);
    for target in ["src/a.rs#LIMIT", "src/a.rs#load", "src/m.rs#shout!"] {
        assert!(has_edge(&g, "src/user.rs#go", target), "{target}");
    }
    let steps = [
        ("src/a.rs", "pub fn load() {}"),
        ("src/a.rs", "pub static LIMIT: u8 = 2;"),
        ("src/m.rs", "fn shout() {}"),
        ("src/n.rs", "macro_rules! shout { () => {} }"),
        ("src/m.rs", "macro_rules! shout { () => {} }"),
        ("src/user.rs", "fn go(load: u8) { each(load); }"),
        ("src/user.rs", user),
    ];
    for (rel, src) in steps {
        write(root, rel, src);
        g.update_file(root, rel).unwrap();
        assert_eq!(snapshot(&g), snapshot(&cold(root)), "after {rel}: {src:?}");
    }
}

#[test]
fn second_handle_reads_and_follows_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (mut g, writer) = indexed(root);
    let mut reader = GraphStore::open_or_create(&GraphStore::default_path(root)).unwrap();
    assert!(writer.is_writable() && !reader.is_writable());
    assert_eq!(
        snapshot(&reader.load_graph().unwrap().unwrap()),
        snapshot(&g)
    );

    write(root, "c.rs", "pub fn c() { a(); }");
    // The reader catches up with the disk in memory and leaves the index alone.
    let mut ahead = reader.load_graph().unwrap().unwrap();
    let report = reconcile(&mut ahead, Some(&reader), root).unwrap();
    assert_eq!(report.changed.len(), 1);
    assert_eq!(snapshot(&ahead), snapshot(&cold(root)));
    assert_eq!(
        snapshot(&reader.load_graph().unwrap().unwrap()),
        snapshot(&g)
    );
    assert!(matches!(
        reader.save_full_graph(&ahead, root),
        Err(CoreError::ReadOnly)
    ));

    reconcile(&mut g, Some(&writer), root).unwrap();
    assert_eq!(
        snapshot(&reader.load_graph().unwrap().unwrap()),
        snapshot(&cold(root))
    );

    // A reader does not keep the next process from writing.
    drop(writer);
    let next = GraphStore::open_or_create(&GraphStore::default_path(root)).unwrap();
    assert!(next.is_writable());
}

/// A link to a directory: a junction on Windows, which needs no privilege.
fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([link, target])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn a_sync_never_reads_through_a_link() {
    let outside = tempfile::tempdir().unwrap();
    write(outside.path(), "a.rs", "pub fn outside_secret() {}\n");
    // The watcher may name the file behind the link, or the link itself; a
    // reconcile names neither.
    for named in [Some("src/a.rs"), Some("src"), None] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "src/a.rs", "pub fn inside() {}\n");
        let mut graph = cold(root);
        fs::remove_dir_all(root.join("src")).unwrap();
        link_dir(outside.path(), &root.join("src"));
        match named {
            Some(rel) => sync_paths(&mut graph, None, root, [root.join(rel).as_path()]),
            None => reconcile(&mut graph, None, root),
        }
        .unwrap();
        assert!(!graph.has_file("src/a.rs"), "{named:?}");
        assert!(graph.index_of("src/a.rs#outside_secret").is_none());
    }
}

#[cfg(unix)]
#[test]
fn a_file_turned_into_a_link_leaves_the_graph() {
    let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let root = dir.path();
    write(outside.path(), "a.rs", "pub fn outside_secret() {}\n");
    write(root, "b.rs", "pub fn inside() {}\n");
    let mut graph = cold(root);
    fs::remove_file(root.join("b.rs")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("a.rs"), root.join("b.rs")).unwrap();
    sync_paths(&mut graph, None, root, [root.join("b.rs").as_path()]).unwrap();
    assert!(!graph.has_file("b.rs"));
}

#[test]
fn re_export_chains_are_followed_only_so_far() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for i in 0..100 {
        write(
            root,
            &format!("m{i}.py"),
            &format!("from m{} import X\n", i + 1),
        );
    }
    write(root, "m100.py", "def X():\n    pass\n");
    let caller = "from m{} import X\n\ndef use():\n    X()\n";
    write(root, "near.py", &caller.replace("{}", "90"));
    write(root, "far.py", &caller.replace("{}", "0"));
    let graph = cold(root);
    assert!(has_edge(&graph, "near.py#use", "m100.py#X"));
    assert!(!has_edge(&graph, "far.py#use", "m100.py#X"));
}

#[test]
fn an_index_folder_that_is_a_link_is_refused() {
    let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    link_dir(outside.path(), &dir.path().join(".rustiphy"));
    let db = GraphStore::default_path(dir.path());
    let err = GraphStore::open_or_create(&db).err().unwrap().to_string();
    assert!(err.contains("symbolic link"), "{err}");
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn an_index_file_that_is_a_link_is_refused() {
    let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let db = GraphStore::default_path(dir.path());
    fs::create_dir(dir.path().join(".rustiphy")).unwrap();
    let target = outside.path().join("elsewhere");
    fs::write(&target, "").unwrap();
    std::os::unix::fs::symlink(&target, &db).unwrap();
    assert!(GraphStore::open_or_create(&db).is_err());
    assert_eq!(fs::metadata(&target).unwrap().len(), 0);
}
