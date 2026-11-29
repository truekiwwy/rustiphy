use std::fs;
use std::path::Path;
use std::time::Instant;

use petgraph::visit::{EdgeRef, IntoEdgeReferences};
use rustiphy_core::{CodeGraph, EdgeId, GraphStore, Node, scan};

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
    let store = GraphStore::open_or_create(&db).unwrap();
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
