//! Languages beyond the dedicated extractors: grammars, text analysis and
//! `rustiphy.toml`, on their own and mixed in one repository.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use petgraph::visit::{EdgeRef, IntoEdgeReferences};
use rustiphy_core::{
    CodeGraph, EdgeKind, Engine, GraphStore, Lang, LanguageRegistry, NodeKind, SkipReason,
    reconcile, scan, sync_paths,
};

fn fixtures(dir: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(dir)
}

fn write(root: &Path, rel: &str, src: impl AsRef<[u8]>) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, src).unwrap();
}

fn cold(root: &Path) -> CodeGraph {
    CodeGraph::from_scan(&scan(root).unwrap())
}

/// `from -Calls-> to` for every edge but containment.
fn links(g: &CodeGraph) -> Vec<String> {
    let graph = g.graph();
    let mut out: Vec<String> = graph
        .edge_references()
        .filter(|e| *e.weight() != EdgeKind::Contains)
        .map(|e| {
            let (from, to) = (&graph[e.source()].id, &graph[e.target()].id);
            format!("{from} -{:?}-> {to}", e.weight())
        })
        .collect();
    out.sort();
    out
}

fn ids(g: &CodeGraph) -> Vec<String> {
    let mut out: Vec<String> = g
        .graph()
        .node_weights()
        .map(|n| {
            format!(
                "{} {:?} {}-{} {}",
                n.id, n.kind, n.start_line, n.end_line, n.hash
            )
        })
        .collect();
    out.sort();
    out
}

/// Everything two graphs of the same repository must agree on.
fn assert_same(g: &CodeGraph, cold: &CodeGraph, what: &str) {
    assert_eq!(ids(g), ids(cold), "nodes {what}");
    assert_eq!(links(g), links(cold), "links {what}");
    assert_eq!(g.engines(), cold.engines(), "engines {what}");
    let reasons = |g: &CodeGraph| -> BTreeMap<String, SkipReason> {
        g.skipped()
            .iter()
            .map(|(p, s)| (p.clone(), s.reason))
            .collect()
    };
    assert_eq!(reasons(g), reasons(cold), "skipped {what}");
}

/// One section per file: symbols with their lines, then links, then calls
/// left unresolved.
fn describe(root: &Path) -> BTreeMap<String, String> {
    let s = scan(root).unwrap();
    let g = CodeGraph::from_scan(&s);
    let links = links(&g);
    let mut out = BTreeMap::new();
    for f in &s.files {
        let mut text = format!("=== {} {} {}\n", f.path, f.lang, f.engine.as_str());
        for n in &f.nodes[1..] {
            let (name, sig) = (&n.qualified_name, &n.signature);
            writeln!(
                text,
                "{:?} {name} {}-{} | {sig}",
                n.kind, n.start_line, n.end_line
            )
            .unwrap();
        }
        for l in &links {
            if l.starts_with(&format!("{} ", f.path)) || l.starts_with(&format!("{}#", f.path)) {
                writeln!(text, "  {l}").unwrap();
            }
        }
        for r in &f.refs {
            let place = r.module.as_deref().or(r.hint.as_deref()).unwrap_or("");
            writeln!(text, "  ? {:?} {} {place}", r.kind, r.target).unwrap();
        }
        out.insert(f.path.clone(), text);
    }
    out
}

/// Compares each analyzed fixture with its reviewed description. Languages
/// whose feature is off fall back to text analysis and are left out.
/// `UPDATE_SNAPSHOTS=1` rewrites the file, with `lang-all` on.
fn check_snapshot(dir: &str, engine: Engine) -> usize {
    let found = describe(&fixtures(dir));
    let file = fixtures(&format!("{dir}.snap"));
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        let all: Vec<&str> = found.values().map(String::as_str).collect();
        fs::write(&file, all.concat()).unwrap();
    }
    let expected = fs::read_to_string(&file).unwrap().replace("\r\n", "\n");
    let mut checked = 0;
    for section in expected.split("=== ").skip(1) {
        let path = section.split(' ').next().unwrap();
        let Some(text) = found
            .get(path)
            .filter(|t| t.lines().next().unwrap().ends_with(engine.as_str()))
        else {
            continue;
        };
        assert_eq!(text.strip_prefix("=== ").unwrap(), section, "{path}");
        checked += 1;
    }
    checked
}

#[test]
fn grammars_match_the_reviewed_snapshot() {
    let registry = LanguageRegistry::builtin();
    let compiled = registry
        .languages()
        .iter()
        .filter(|l| l.feature.is_some() && l.engine == Some(Engine::TreeSitter))
        .count();
    assert_eq!(check_snapshot("langs", Engine::TreeSitter), compiled);
}

#[test]
fn text_analysis_matches_the_reviewed_snapshot() {
    assert_eq!(check_snapshot("fallback", Engine::Heuristic), 15);
}

/// Whatever the features, no known language comes out empty.
#[test]
fn every_fixture_yields_definitions() {
    let s = scan(&fixtures("langs")).unwrap();
    assert!(s.files.len() >= 22, "{}", s.files.len());
    assert!(s.skipped.is_empty(), "{:?}", s.skipped);
    for f in &s.files {
        assert!(f.nodes.len() > 1, "{} by {:?}", f.path, f.engine);
    }
}

/// Every language, by grammar and by text, on files cut anywhere: no panic,
/// and lines that stay inside the file.
#[test]
fn truncated_files_never_break_an_analyzer() {
    let registry = LanguageRegistry::builtin();
    for dir in ["langs", "fallback"] {
        for entry in fs::read_dir(fixtures(dir)).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let src = fs::read_to_string(&path).unwrap();
            let Some(lang) = registry.detect(&name, &src) else {
                continue;
            };
            let cuts = src.char_indices().map(|(i, _)| i).step_by(7);
            for cut in cuts.chain([src.len()]) {
                for text in [&src[..cut], &src[cut..]] {
                    let facts = rustiphy_core::extract(&name, lang, text).unwrap();
                    let lines = text.lines().count().max(1) as u32;
                    for n in &facts.nodes {
                        assert!(
                            1 <= n.start_line && n.start_line <= n.end_line && n.end_line <= lines,
                            "{name} cut at {cut}: {n:?}"
                        );
                    }
                    if let Some(outline) = registry.outline(lang, text) {
                        for f in &outline.functions {
                            assert!(f.range.start <= f.body.start && f.body.end <= text.len());
                            assert!(text.get(f.body.clone()).is_some(), "{name} at {cut}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn a_syntax_error_costs_only_its_own_function() {
    let broken = [
        (
            "go",
            "package a\nfunc bad( {\n\tx :=\n}\n\nfunc good() {}\n",
        ),
        (
            "java",
            "class A {\n  void bad() { int x = ; }\n  void good() {}\n}\n",
        ),
        ("rb", "def bad(\n  x = \nend\n\ndef good\n  1\nend\n"),
        (
            "php",
            "<?php\nfunction bad() { $x = ; }\n\nfunction good() {}\n",
        ),
        (
            "cs",
            "class A {\n  void Bad() { int x = ; }\n  void good() {}\n}\n",
        ),
        ("sol", "function bad( {\n}\n\nfunction good() {\n}\n"),
    ];
    for (ext, src) in broken {
        let path = format!("a.{ext}");
        let lang = Lang::from_path(Path::new(&path)).unwrap();
        let facts = rustiphy_core::extract(&path, lang, src).unwrap();
        if ext != "sol" && facts.engine != Engine::TreeSitter {
            continue;
        }
        assert!(
            facts.nodes.iter().any(|n| n.name == "good"),
            "{ext}: {:?}",
            facts.nodes
        );
    }
}

/// The same names in many languages, plus imports inside each.
fn polyglot(root: &Path) {
    write(
        root,
        "src/lib.rs",
        "pub fn helper() {}\npub fn run() { helper(); }\n",
    );
    write(
        root,
        "tool.py",
        "from lib import helper\ndef run():\n    helper()\n",
    );
    write(root, "lib.py", "def helper():\n    pass\n");
    write(
        root,
        "web/app.ts",
        "import { helper } from './lib';\nexport function run() { helper(); }\n",
    );
    write(root, "web/lib.ts", "export function helper() {}\n");
    write(root, "go.mod", "module acme.dev/app\n");
    write(
        root,
        "cmd/main.go",
        "package main\n\nimport \"acme.dev/app/internal/store\"\n\nfunc main() {\n\tstore.Open()\n\thelper()\n}\n",
    );
    write(root, "cmd/util.go", "package main\n\nfunc helper() {}\n");
    write(
        root,
        "internal/store/store.go",
        "package store\n\nfunc Open() {}\nfunc helper() {}\n",
    );
    write(
        root,
        "java/com/acme/App.java",
        "package com.acme;\nimport com.acme.db.Repo;\nclass App {\n  void run() { helper(); Repo.open(); new Repo(); }\n  void helper() {}\n}\n",
    );
    write(
        root,
        "java/com/acme/db/Repo.java",
        "package com.acme.db;\npublic class Repo {\n  public Repo() {}\n  public static void open() {}\n  void helper() {}\n}\n",
    );
    write(
        root,
        "native/ring.h",
        "#define CAP 8\nint ring_push(int a);\n",
    );
    write(
        root,
        "native/ring.c",
        "#include \"ring.h\"\nint ring_push(int a) { return a; }\n",
    );
    write(
        root,
        "native/main.c",
        "#include \"ring.h\"\nstatic void helper(void) {}\nint main(void) { helper(); return ring_push(1); }\n",
    );
    write(
        root,
        "ruby/app.rb",
        "require_relative 'lib/repo'\n\ndef run\n  Repo.open\n  helper\nend\n",
    );
    write(
        root,
        "ruby/lib/repo.rb",
        "class Repo\n  def self.open\n  end\nend\n",
    );
    write(
        root,
        "php/App.php",
        "<?php\nuse Acme\\Db\\Store;\nclass App {\n  function run() { Store::open(); }\n}\n",
    );
    write(
        root,
        "php/Db/Store.php",
        "<?php\nnamespace Acme\\Db;\nclass Store {\n  static function open() {}\n}\n",
    );
    write(
        root,
        "game/main.luau",
        "local U = require(script.Parent.util)\nlocal function helper()\nend\nfunction run()\n\thelper()\nend\n",
    );
    write(
        root,
        "game/util.luau",
        "local U = {}\nfunction U.open()\nend\nreturn U\n",
    );
    write(
        root,
        "ops/deploy.sh",
        "source ./common.sh\nrun() {\n  helper x\n}\n",
    );
    write(root, "ops/common.sh", "helper() {\n  echo hi\n}\n");
}

#[test]
fn a_polyglot_repository_links_within_each_language_only() {
    let dir = tempfile::tempdir().unwrap();
    polyglot(dir.path());
    let g = cold(dir.path());
    let graph = g.graph();
    for e in graph.edge_references() {
        let (a, b) = (e.source(), e.target());
        assert!(
            g.lang_of(a).shares_symbols_with(g.lang_of(b)),
            "{} -> {}",
            graph[a].id,
            graph[b].id
        );
    }
    let links = links(&g);
    let expect = |feature_lang: &str, link: &str| {
        let on = Lang::from_path(Path::new(&format!("a.{feature_lang}")))
            .is_some_and(|l| g.registry().engine(l) == Engine::TreeSitter);
        assert!(
            !on || links.iter().any(|l| l == link),
            "missing {link} in {links:#?}"
        );
    };
    expect("rs", "src/lib.rs#run -Calls-> src/lib.rs#helper");
    expect("py", "tool.py#run -Calls-> lib.py#helper");
    expect("ts", "web/app.ts#run -Calls-> web/lib.ts#helper");
    expect(
        "go",
        "cmd/main.go#main -Calls-> internal/store/store.go#Open",
    );
    expect("go", "cmd/main.go#main -Calls-> cmd/util.go#helper");
    expect(
        "java",
        "java/com/acme/App.java -Imports-> java/com/acme/db/Repo.java#Repo",
    );
    expect(
        "java",
        "java/com/acme/App.java#App.run -Calls-> java/com/acme/App.java#App.helper",
    );
    expect(
        "java",
        "java/com/acme/App.java#App.run -Calls-> java/com/acme/db/Repo.java#Repo.open",
    );
    expect(
        "java",
        "java/com/acme/App.java#App.run -Calls-> java/com/acme/db/Repo.java#Repo",
    );
    expect("c", "native/main.c -Imports-> native/ring.h");
    expect("c", "native/main.c#main -Calls-> native/main.c#helper");
    expect("c", "native/main.c#main -Calls-> native/ring.c#ring_push");
    expect("rb", "ruby/app.rb -Imports-> ruby/lib/repo.rb");
    expect("rb", "ruby/app.rb#run -Calls-> ruby/lib/repo.rb#Repo::open");
    expect("php", "php/App.php -Imports-> php/Db/Store.php#Store");
    expect(
        "php",
        "php/App.php#App::run -Calls-> php/Db/Store.php#Store::open",
    );
    expect("sh", "ops/deploy.sh -Imports-> ops/common.sh");
    expect("sh", "ops/deploy.sh#run -Calls-> ops/common.sh#helper");
    for link in [
        "game/main.luau -Imports-> game/util.luau",
        "game/main.luau#run -Calls-> game/main.luau#helper",
    ] {
        assert!(
            links.iter().any(|l| l == link),
            "missing {link} in {links:#?}"
        );
    }
}

/// A `Vec` in a shader must not make Rust believe the project defines its own.
#[test]
fn another_language_does_not_shadow_a_rust_std_type() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "a.rs",
        "trait Rows { fn len(&self) -> usize; }\nimpl Rows for Vec<u8> { fn len(&self) -> usize { 0 } }\n",
    );
    write(root, "b.rs", "fn f(v: &Vec<u8>) -> usize { v.len() }\n");
    let alone = links(&cold(root));
    write(root, "k.cu", "struct Vec {\n  int n;\n};\n");
    write(root, "k.metal", "struct Vec {\n  int n;\n};\n");
    assert_eq!(links(&cold(root)), alone);
}

#[test]
fn incremental_updates_match_a_cold_build_across_languages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    polyglot(root);
    let mut store = GraphStore::open_or_create(&GraphStore::default_path(root)).unwrap();
    store.save_full_graph(&cold(root), root).unwrap();
    let mut g = store.load_graph().unwrap().unwrap();
    assert_same(&g, &cold(root), "after a reload");

    let edits: &[(&str, Option<&str>)] = &[
        ("cmd/util.go", Some("package main\n\nfunc renamed() {}\n")),
        ("cmd/extra.go", Some("package main\n\nfunc helper() {}\n")),
        ("internal/store/store.go", None),
        (
            "java/com/acme/db/Repo.java",
            Some("package com.acme.db;\npublic class Repo {}\n"),
        ),
        ("java/com/acme/db/Repo.java", None),
        ("native/ring.c", None),
        (
            "native/other.c",
            Some("int ring_push(int a) { return 2; }\n"),
        ),
        ("native/ring.h", None),
        ("native/sub/ring.h", Some("#define CAP 9\n")),
        (
            "ruby/lib/repo.rb",
            Some("class Repo\n  def self.close\n  end\nend\n"),
        ),
        ("php/Db/Store.php", None),
        (
            "php/Other/Db/Store.php",
            Some("<?php\nclass Store {\n  static function open() {}\n}\n"),
        ),
        ("ops/common.sh", Some("other() {\n  :\n}\n")),
        ("ops/common.sh", None),
        ("game/util.luau", None),
        ("game/util/init.luau", Some("function helper()\nend\n")),
        ("game/main.luau", Some("function run()\nend\n")),
        ("notes.zorg", Some("nothing to see\n")),
        ("notes.zorg", Some("fn launch(x) {\n}\n")),
        ("notes.zorg", Some("nothing again\n")),
        ("web/lib.ts", None),
        ("tool.py", Some("def run():\n    pass\n")),
    ];
    for (rel, src) in edits {
        match src {
            Some(src) => write(root, rel, src),
            None => fs::remove_file(root.join(rel)).unwrap(),
        }
        sync_paths(&mut g, Some(&store), root, [root.join(rel).as_path()]).unwrap();
        let fresh = cold(root);
        assert_same(&g, &fresh, &format!("after {rel}"));
        let stored = store.load_graph().unwrap().unwrap();
        assert_same(&stored, &fresh, &format!("on disk after {rel}"));
    }
}

const ZORG: &str = r##"
[[language]]
id = "zorg"
extensions = ["zorg", "zg"]
filenames = ["Zorgfile"]
shebangs = ["zorg"]
line_comments = [";;"]
strings = ["\""]
blocks = "end_keyword"
end_keyword = "fin"
imports = ['^take "(?P<path>[^"]+)"']

[language.definitions]
function = ['^\s*rite (?P<name>\w+)']
struct = ['^shape (?P<name>\w+)']
"##;

const ZORG_SRC: &str = "take \"lib/base.zorg\"\n\n;; rite commented\nshape Ship\n  hull\nfin\n\nrite launch(x)\n  \"rite quoted\"\n  prepare(x)\nfin\n\nrite prepare(x)\n  x\nfin\n";

#[test]
fn a_repository_declares_its_own_language() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "rustiphy.toml", ZORG);
    write(root, "main.zorg", ZORG_SRC);
    write(root, "lib/base.zorg", "rite base()\nfin\n");
    write(root, "Zorgfile", "rite build()\nfin\n");
    write(root, "bin/go", "#!/usr/bin/env zorg\nrite go()\nfin\n");
    let g = cold(root);
    assert_eq!(g.engines()[&Engine::UserConfig], 4);
    let lines = |id: &str| {
        let n = &g.graph()[g
            .index_of(id)
            .unwrap_or_else(|| panic!("{id} in {:?}", ids(&g)))];
        (n.kind, n.start_line, n.end_line)
    };
    assert_eq!(lines("main.zorg#Ship"), (NodeKind::Struct, 4, 6));
    assert_eq!(lines("main.zorg#launch"), (NodeKind::Function, 8, 11));
    assert_eq!(lines("main.zorg#prepare"), (NodeKind::Function, 13, 15));
    assert_eq!(lines("Zorgfile#build").0, NodeKind::Function);
    assert_eq!(lines("bin/go#go").0, NodeKind::Function);
    assert!(g.index_of("main.zorg#commented").is_none());
    assert!(g.index_of("main.zorg#quoted").is_none());
    assert_eq!(
        links(&g),
        [
            "main.zorg -Imports-> lib/base.zorg",
            "main.zorg#launch -Calls-> main.zorg#prepare"
        ]
    );
}

#[test]
fn a_custom_language_can_replace_a_built_in_extension() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "rustiphy.toml", ZORG.replace("\"zg\"", "\"go\""));
    write(root, "a.go", "rite launch()\nfin\n");
    let g = cold(root);
    assert_eq!(
        g.file_language("a.go").map(|l| l.1),
        Some(Engine::UserConfig)
    );
    assert!(g.index_of("a.go#launch").is_some());
}

#[test]
fn editing_the_configuration_rebuilds_the_graph() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "main.zorg", ZORG_SRC);
    write(root, "a.rs", "pub fn a() {}\n");
    let mut store = GraphStore::open_or_create(&GraphStore::default_path(root)).unwrap();
    let mut g = cold(root);
    store.save_full_graph(&g, root).unwrap();
    assert!(g.index_of("main.zorg#launch").is_none());

    write(root, "rustiphy.toml", ZORG);
    assert_eq!(store.matches_disk(root).unwrap(), Some(false));
    let config = root.join("rustiphy.toml");
    let report = sync_paths(&mut g, Some(&store), root, [config.as_path()]).unwrap();
    let changed: Vec<&str> = report.changed.iter().map(|c| c.rel.as_str()).collect();
    assert!(
        changed.contains(&"main.zorg") && !changed.contains(&"a.rs"),
        "{changed:?}"
    );
    assert!(g.index_of("main.zorg#launch").is_some());
    assert_same(
        &store.load_graph().unwrap().unwrap(),
        &cold(root),
        "after the edit",
    );

    // A broken file is reported and leaves the last good graph alone.
    write(root, "rustiphy.toml", ZORG.replace(r"\w+)']", r"\w+']"));
    let e = sync_paths(&mut g, Some(&store), root, [config.as_path()]).unwrap_err();
    assert!(e.to_string().contains("rustiphy.toml"), "{e}");
    assert!(g.index_of("main.zorg#launch").is_some());

    fs::remove_file(&config).unwrap();
    reconcile(&mut g, Some(&store), root).unwrap();
    assert_same(&g, &cold(root), "without the file");
}

#[test]
fn an_invalid_pattern_is_an_error_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "a.rs", "fn a() {}");
    write(
        root,
        "rustiphy.toml",
        ZORG.replace(r"rite (?P<name>\w+)", r"rite (?P<name>\w+"),
    );
    let message = scan(root).unwrap_err().to_string();
    for part in ["rustiphy.toml", "zorg", "function"] {
        assert!(message.contains(part), "{message}");
    }
}

#[test]
fn binaries_bundles_and_generated_files_stay_out() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "ok.lua", "function ok()\nend\n");
    write(root, "blob.lua", b"function no()\nend\n\0\x01\x02");
    write(root, "latin.nim", b"proc no() =\n  echo \"\xe9\xff\"\n");
    write(root, "bundle.css", ".a{color:red}".repeat(3000));
    write(
        root,
        "gen.go",
        "// Code generated by x. DO NOT EDIT.\npackage a\nfunc No() {}\n",
    );
    write(root, "vendor/dep/dep.go", "package dep\nfunc No() {}\n");
    write(root, "prose.zorg", "just words\n");
    write(root, "Cargo.lock", "fn no() {}\n");
    let g = cold(root);
    assert_eq!(g.files().collect::<Vec<_>>(), ["ok.lua"]);
    let skipped: Vec<(&str, &str)> = g
        .skipped()
        .iter()
        .map(|(p, s)| (p.as_str(), s.reason.as_str()))
        .collect();
    assert_eq!(
        skipped,
        [
            ("blob.lua", "binary"),
            ("bundle.css", "minified"),
            ("gen.go", "generated"),
            ("latin.nim", "binary"),
            ("prose.zorg", "not code"),
        ]
    );
}

#[test]
fn skipped_files_do_not_defeat_the_up_to_date_check() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "ok.lua", "function ok()\nend\n");
    write(root, "prose.zorg", "just words\n");
    for rel in ["ok.lua", "prose.zorg"] {
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let f = fs::File::options()
            .write(true)
            .open(root.join(rel))
            .unwrap();
        f.set_modified(old).unwrap();
    }
    let mut store = GraphStore::open_or_create(&GraphStore::default_path(root)).unwrap();
    store.save_full_graph(&cold(root), root).unwrap();
    assert_eq!(store.matches_disk(root).unwrap(), Some(true));
    write(root, "prose.zorg", "fn code(x) {\n}\n");
    assert_eq!(store.matches_disk(root).unwrap(), Some(false));
    let mut g = store.load_graph().unwrap().unwrap();
    reconcile(&mut g, Some(&store), root).unwrap();
    assert_same(&g, &cold(root), "once the file holds code");
}

/// A definition that never ends stops at the next one, instead of scanning and
/// holding the rest of the file.
#[test]
fn unterminated_definitions_stay_local() {
    let registry = LanguageRegistry::builtin();
    for (name, line) in [
        ("a.sql", "CREATE TABLE tN (\n"),
        ("a.sol", "function fN() public\n"),
    ] {
        let src: String = (0..20_000)
            .map(|i| line.replace('N', &i.to_string()))
            .collect();
        let lang = registry.detect(name, &src).unwrap();
        let facts = rustiphy_core::extract(name, lang, &src).unwrap();
        assert_eq!(facts.nodes.len(), 20_001, "{name}");
        assert_eq!(facts.nodes[1].end_line, 1, "{name}");
    }
}
