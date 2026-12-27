use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use petgraph::visit::{EdgeRef, IntoEdgeReferences};
use rustiphy_core::workspace::{FILE_NAME, Workspace, WorkspaceConfig, restrict};
use rustiphy_core::{CodeGraph, GraphStore, NodeKind, scan};

fn write(root: &Path, rel: &str, src: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, src).unwrap();
}

/// Writes files as `repo/path` and declares each first folder as a repository.
fn workspace(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut config = "[workspace]\nname = \"t\"\n".to_owned();
    let repos: BTreeSet<&str> = files
        .iter()
        .map(|(p, _)| p.split('/').next().unwrap())
        .collect();
    for repo in repos {
        config.push_str(&format!("[[repo]]\nid = \"{repo}\"\npath = \"{repo}\"\n"));
    }
    write(dir.path(), FILE_NAME, &config);
    for (path, src) in files {
        write(dir.path(), path, src);
    }
    dir
}

fn open(root: &Path) -> Workspace {
    let (ws, report) = Workspace::open(WorkspaceConfig::load(root).unwrap()).unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    ws
}

fn links(ws: &Workspace) -> Vec<String> {
    let mut all: Vec<String> = ws
        .links()
        .map(|l| format!("{} {} -> {}", l.kind.as_str(), l.from, l.to))
        .collect();
    all.sort();
    all
}

/// Ids of the routes and operations of a workspace.
fn routes(ws: &Workspace) -> Vec<String> {
    let joined = ws.federate().graph;
    let graph = joined.graph();
    joined
        .nodes_by_id()
        .filter(|&i| graph[i].kind == NodeKind::Route)
        .map(|i| graph[i].id.clone())
        .collect()
}

fn unresolved(ws: &Workspace) -> usize {
    ws.unresolved().values().sum()
}

type Dump = (Vec<String>, Vec<(String, String, &'static str)>);

fn dump(g: &CodeGraph) -> Dump {
    let graph = g.graph();
    let id = |i: petgraph::stable_graph::NodeIndex| graph[i].id.clone();
    let mut edges: Vec<_> = graph
        .edge_references()
        .map(|e| (id(e.source()), id(e.target()), e.weight().as_str()))
        .collect();
    edges.sort();
    (g.nodes_by_id().map(id).collect(), edges)
}

fn copy_demo(to: &Path) {
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../benchmarks/workspace-demo");
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for entry in fs::read_dir(from.join(&rel)).unwrap() {
            let entry = entry.unwrap();
            let rel = rel.join(entry.file_name());
            if entry.file_name().to_string_lossy().starts_with(".rustiphy") {
                continue;
            }
            if entry.file_type().unwrap().is_dir() {
                fs::create_dir_all(to.join(&rel)).unwrap();
                stack.push(rel);
            } else {
                fs::copy(entry.path(), to.join(&rel)).unwrap();
            }
        }
    }
}

#[test]
fn a_schema_never_takes_the_id_of_an_indexed_key() {
    let spec =
        "openapi: 3.0.0\npaths: {}\ncomponents:\n  schemas:\n    paths:\n      type: object\n";
    let dir = workspace(&[("api/spec.yaml", spec)]);
    let joined = open(dir.path()).federate().graph;
    assert_eq!(joined.nodes_by_id().count(), joined.graph().node_count());
}

/// Every link of the demo, checked by hand. The decoys in it (another host, a
/// path two services answer, a type that only shares a name) must stay out.
#[test]
fn demo_links_are_exactly_the_expected_ones() {
    let dir = tempfile::tempdir().unwrap();
    copy_demo(dir.path());
    let ws = open(dir.path());
    let expected = include_str!("../../../benchmarks/workspace-demo/expected-links.txt");
    assert_eq!(links(&ws), expected.lines().collect::<Vec<_>>());
    assert_eq!(unresolved(&ws), 4, "{:?}", ws.unresolved());
}

#[test]
fn incremental_builds_match_cold_ones() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    copy_demo(root);
    drop(open(root));

    let edit = |rel: &str, from: &str, to: &str| {
        let src = fs::read_to_string(root.join(rel)).unwrap();
        assert!(src.contains(from), "{rel}");
        write(root, rel, &src.replace(from, to));
    };
    edit("api/src/users.rs", "\"/users/{id}\"", "\"/people/{id}\"");
    edit(
        "contracts/openapi/users.yaml",
        "  /users/{id}:",
        "  /people/{id}:",
    );
    edit("ui-kit/src/format.ts", "formatEmail", "normalizeEmail");
    fs::remove_file(root.join("web/src/api/invoices.ts")).unwrap();

    let (ws, report) = Workspace::open(WorkspaceConfig::load(root).unwrap()).unwrap();
    // The contract is a YAML file, which the index only holds with `lang-config`.
    let yaml = usize::from(cfg!(feature = "lang-config"));
    assert_eq!(
        report.changed,
        [yaml, 1, 0, 1, 1],
        "only edited files are parsed"
    );
    let warm = (links(&ws), dump(&ws.federate().graph));
    drop(ws);
    assert!(
        !warm.0.iter().any(|l| l.contains("fetchUser -> api:")),
        "{:#?}",
        warm.0
    );

    fs::remove_dir_all(root.join(".rustiphy-workspace")).unwrap();
    let ws = open(root);
    assert_eq!(warm, (links(&ws), dump(&ws.federate().graph)));
}

#[test]
fn a_running_workspace_follows_watcher_batches() {
    let dir = workspace(&[
        (
            "api/main.py",
            "from fastapi import FastAPI\napp = FastAPI()\n@app.get(\"/a\")\ndef a():\n    return 1\n",
        ),
        (
            "web/index.js",
            "export function load() {\n  return fetch(\"/b\");\n}\n",
        ),
        ("web/package.json", "{\"name\": \"web\"}"),
        ("lib/package.json", "{\"name\": \"lib\"}"),
    ]);
    let mut ws = open(dir.path());
    assert!(links(&ws).is_empty());
    let mut touch = |rel: &str, src: &str| {
        write(dir.path(), rel, src);
        let path = dir.path().join(rel);
        let report = ws.sync([path.as_path()].into_iter()).unwrap();
        (report.updated, links(&ws))
    };
    let app =
        "from fastapi import FastAPI\napp = FastAPI()\n@app.get(\"/b\")\ndef a():\n    return 1\n";
    let (updated, found) = touch("api/main.py", app);
    assert!(updated);
    assert_eq!(
        found,
        ["http_call web:index.js::load -> api:main.py::GET /b"]
    );
    // The index does not hold manifests, the workspace follows them anyway.
    let (updated, found) = touch(
        "web/package.json",
        "{\"name\": \"web\", \"dependencies\": {\"lib\": \"1\"}}",
    );
    assert!(updated);
    assert_eq!(found[1], "package_dep web:package.json -> lib:package.json");
    assert!(!touch("web/.rustiphy/noise.json", "{}").0);
}

#[test]
fn ids_never_collide_and_local_indexes_stay_as_they_were() {
    let src =
        "pub struct A;\nimpl A {\n    pub fn new() -> A { A }\n}\npub fn new() -> A { A::new() }\n";
    let dir = workspace(&[
        ("one/src/lib.rs", src),
        ("two/src/lib.rs", src),
        (
            "one/src/dup.rs",
            "#[cfg(a)]\nfn d() {}\n#[cfg(b)]\nfn d() {}\n",
        ),
    ]);
    let ws = open(dir.path());
    let joined = ws.federate().graph;
    let own: usize = ws.repos.iter().map(|r| r.graph.graph().node_count()).sum();
    assert_eq!(joined.nodes_by_id().count(), own, "one id per node");
    for id in [
        "one:src/lib.rs",
        "one:src/lib.rs::A::new",
        "two:src/lib.rs::new",
        "one:src/dup.rs::d~2",
    ] {
        assert!(joined.index_of(id).is_some(), "{id}");
    }
    // Same names on both sides, and still no edge between them.
    for (from, to, _) in dump(&joined).1 {
        assert_eq!(
            from.split(':').next(),
            to.split(':').next(),
            "{from} -> {to}"
        );
    }
    drop(ws);

    let root = dir.path().join("one");
    let store = GraphStore::open_or_create(&GraphStore::default_path(&root)).unwrap();
    assert_eq!(store.meta("schema_version").unwrap().as_deref(), Some("12"));
    assert!(store.matches_disk(&root).unwrap().is_some());
    let stored = store.load_graph().unwrap().unwrap();
    assert_eq!(
        dump(&stored),
        dump(&CodeGraph::from_scan(&scan(&root).unwrap()))
    );
    assert!(stored.index_of("src/lib.rs#A::new").is_some());
}

#[test]
fn configuration_mistakes_are_explained() {
    let dir = tempfile::tempdir().unwrap();
    for d in ["a/sub", "b"] {
        fs::create_dir_all(dir.path().join(d)).unwrap();
    }
    let file = dir.path().join("f");
    fs::write(&file, "").unwrap();
    let repo = |id: &str, path: &str| format!("[[repo]]\nid = {id:?}\npath = {path:?}\n");
    let head = "[workspace]\nname = \"t\"\n";
    let cases = [
        (head.to_owned(), "no [[repo]]"),
        (
            "[workspace]\nname = \" \"\n".to_owned() + &repo("a", "a"),
            "name is empty",
        ),
        (
            head.to_owned() + &repo("a", "a") + &repo("A", "b"),
            "declared twice",
        ),
        (head.to_owned() + &repo("a:b", "a"), "repo id"),
        (head.to_owned() + &repo("../a", "a"), "repo id"),
        (head.to_owned() + &repo("", "a"), "repo id"),
        (head.to_owned() + &repo("a", "missing"), "repo a:"),
        (head.to_owned() + &repo("a", "f"), "not a directory"),
        (
            head.to_owned() + &repo("a", "a") + &repo("s", "./b/../a/sub"),
            "overlap",
        ),
        (
            head.to_owned() + &repo("a", "a") + "exclude = [\"{a\"]\n",
            "exclude",
        ),
        (head.to_owned() + &repo("a", "a") + "typo = 1\n", "typo"),
        (
            head.to_owned() + "links = [\"calls\"]\n" + &repo("a", "a"),
            "workspace.links",
        ),
        ("not toml".to_owned(), ""),
    ];
    for (text, reason) in cases {
        write(dir.path(), FILE_NAME, &text);
        let err = WorkspaceConfig::load(dir.path()).unwrap_err().to_string();
        assert!(
            err.contains(reason) && err.contains(FILE_NAME),
            "{text}\n{err}"
        );
    }

    write(dir.path(), FILE_NAME, &(head.to_owned() + &repo("a", "a")));
    let find = |d: &str| {
        WorkspaceConfig::find(&dir.path().join(d))
            .unwrap()
            .is_some()
    };
    assert!(
        find("a") && find("."),
        "a listed repository belongs to the workspace above it"
    );
    assert!(
        !find("b") && !find("a/sub"),
        "any other folder stays a single repository"
    );
}

#[test]
fn options_exclude_files_choose_links_and_check_branches() {
    let dir = workspace(&[
        (
            "api/main.py",
            "from flask import Flask\napp = Flask(__name__)\n@app.route(\"/a\")\ndef a():\n    return 1\n",
        ),
        ("web/index.js", "fetch(\"/a\");\n"),
        ("web/legacy/old.js", "fetch(\"/a\");\n"),
        ("web/.git/HEAD", "ref: refs/heads/feat/x\n"),
    ]);
    let config = "[workspace]\nname = \"t\"\nlinks = [\"http_call\"]\n[[repo]]\nid = \"api\"\npath = \"api\"\nbranch = \"main\"\n[[repo]]\nid = \"web\"\npath = \"web\"\nbranch = \"feat/x\"\nexclude = [\"legacy/\"]\n";
    write(dir.path(), FILE_NAME, config);
    let ws = open(dir.path());
    assert_eq!(
        links(&ws),
        ["http_call web:index.js -> api:main.py::GET /a"]
    );
    assert!(ws.federate().graph.index_of("web:legacy/old.js").is_none());
    assert!(
        ws.repos[1].graph.has_file("legacy/old.js"),
        "the local index keeps it"
    );
    assert_eq!(
        Workspace::branch_warnings(&ws.config),
        ["api: expected branch main, found no branch"]
    );
    drop(ws);
    write(
        dir.path(),
        FILE_NAME,
        &config.replace("http_call", "contract"),
    );
    assert!(links(&open(dir.path())).is_empty());
}

#[test]
fn one_process_writes_the_links() {
    let dir = workspace(&[
        ("a/x.js", "fetch(\"/x\");\n"),
        ("b/y.js", "export function y() {}\n"),
    ]);
    let first = open(dir.path());
    let second = open(dir.path());
    assert!(first.is_writable() && !second.is_writable());
    assert!(!second.repos[0].store.is_writable());
    assert_eq!(
        dump(&first.federate().graph),
        dump(&second.federate().graph)
    );
    drop((first, second));
    assert!(open(dir.path()).is_writable());
}

#[test]
fn routes_of_each_framework() {
    let next = "{\"dependencies\": {\"next\": \"15\"}}";
    let dir = workspace(&[
        // Actix: attributes count once registered, scopes nest.
        (
            "actix/src/main.rs",
            "use actix_web::{App, HttpServer, get, web};\n#[get(\"/users/{id}\")]\nasync fn user() {}\n#[get(\"/orphan\")]\nasync fn orphan() {}\nfn admin(cfg: &mut web::ServiceConfig) {\n    cfg.service(web::resource(\"/stats\").route(web::get().to(stats)));\n}\nasync fn stats() {}\nfn main() {\n    HttpServer::new(|| App::new().service(web::scope(\"/v1\").service(user).service(web::scope(\"/admin\").configure(admin))).route(\"/ping\", web::post().to(stats)));\n}\n",
        ),
        // Axum: local routers, merge, several methods, a prefix known at run time.
        (
            "axum/src/main.rs",
            "use axum::{Router, routing::{get, post}};\nmod orders;\nmod items;\nconst V: &str = \"/v2\";\nfn app(p: &str) -> Router {\n    let admin = Router::new().route(\"/jobs\", get(list).post(run));\n    let hidden = Router::new().route(\"/secret\", get(list));\n    Router::new().nest(\"/admin\", admin).nest(p, hidden).nest(V, orders::routes()).merge(items::routes())\n}\nasync fn list() {}\nasync fn run() {}\n",
        ),
        (
            "axum/src/orders.rs",
            "use axum::{Router, routing::get};\npub fn routes() -> Router { Router::new().route(\"/orders\", get(|| async {})) }\n",
        ),
        (
            "axum/src/items.rs",
            "use axum::{Router, routing::get};\npub fn routes() -> Router { Router::new().route(\"/items/{*path}\", get(|| async {})) }\n",
        ),
        (
            "express/app.js",
            "const express = require('express');\nconst users = require('./routes/users');\nconst app = express();\napp.get('view engine');\napp.use(express.json());\napp.use('/api', auth, users);\napp.route('/multi').get(a).post(b);\nfunction auth() {}\nfunction a() {}\nfunction b() {}\n",
        ),
        (
            "express/routes/users.js",
            "const express = require('express');\nconst router = express.Router();\nrouter.get('/users/:id(\\\\d+)', show);\nfunction show() {}\nmodule.exports = router;\n",
        ),
        (
            "express/lost.js",
            "const { Router } = require('express');\nconst lost = Router();\nlost.get('/lost', (q, r) => r.end());\n",
        ),
        (
            "fastify/server.ts",
            "import Fastify from 'fastify';\nimport { items } from './items';\nconst app = Fastify({ logger: true });\napp.register(items, { prefix: '/v1' });\napp.route({ method: ['GET', 'HEAD'], url: '/up', handler: up });\nfunction up() {}\n",
        ),
        (
            "fastify/items.ts",
            "import type { FastifyInstance } from 'fastify';\nexport async function items(server: FastifyInstance) {\n  server.get<{ Params: P }>('/items', async () => []);\n}\n",
        ),
        (
            "flask/app.py",
            "from flask import Flask\nfrom shop.views import bp\napp = Flask(__name__)\napp.register_blueprint(bp, url_prefix=\"/new\")\n",
        ),
        (
            "flask/shop/views.py",
            "from flask import Blueprint\nbp = Blueprint(\"shop\", __name__, url_prefix=\"/old\")\n@bp.route(\"/cart/<int:id>\", methods=[\"GET\", \"POST\"])\ndef cart(id):\n    return id\n",
        ),
        ("next/package.json", next),
        (
            "next/src/app/(shop)/api/items/[id]/route.ts",
            "export async function GET() {}\nexport const DELETE = async () => {};\nfunction helper() {}\n",
        ),
        (
            "next/pages/api/hello.js",
            "export default function handler() {}\n",
        ),
    ]);
    let ws = open(dir.path());
    assert_eq!(
        routes(&ws),
        [
            "actix:src/main.rs::GET /v1/admin/stats",
            "actix:src/main.rs::GET /v1/users/{id}",
            "actix:src/main.rs::POST /ping",
            "axum:src/items.rs::GET /items/{*path}",
            "axum:src/main.rs::GET /admin/jobs",
            "axum:src/main.rs::POST /admin/jobs",
            "axum:src/orders.rs::GET /v2/orders",
            "express:app.js::GET /multi",
            "express:app.js::POST /multi",
            "express:routes/users.js::GET /api/users/:id(\\\\d+)",
            "fastify:items.ts::GET /v1/items",
            "fastify:server.ts::GET /up",
            "fastify:server.ts::HEAD /up",
            "flask:shop/views.py::GET /new/cart/<int:id>",
            "flask:shop/views.py::POST /new/cart/<int:id>",
            "next:pages/api/hello.js::ANY /api/hello",
            "next:src/app/(shop)/api/items/[id]/route.ts::DELETE /api/items/[id]",
            "next:src/app/(shop)/api/items/[id]/route.ts::GET /api/items/[id]",
        ]
    );
    let reasons = ws.unresolved();
    assert_eq!(
        reasons["route on a router with no proven mount"], 3,
        "{reasons:?}"
    );
    assert_eq!(reasons["route with a wildcard"], 1, "{reasons:?}");

    let (_, edges) = dump(&ws.federate().graph);
    let serves = |route: &str, handler: &str| {
        assert!(
            edges.contains(&(route.to_owned(), handler.to_owned(), "calls")),
            "{route} -> {handler}"
        );
    };
    serves(
        "actix:src/main.rs::GET /v1/users/{id}",
        "actix:src/main.rs::user",
    );
    serves(
        "axum:src/main.rs::POST /admin/jobs",
        "axum:src/main.rs::run",
    );
    serves("express:app.js::GET /multi", "express:app.js::a");
    serves(
        "next:pages/api/hello.js::ANY /api/hello",
        "next:pages/api/hello.js::handler",
    );
}

#[test]
fn client_calls_need_a_literal_url_method_and_owner() {
    let dir = workspace(&[
        (
            "api/main.py",
            "from fastapi import FastAPI\napp = FastAPI()\n@app.get(\"/u/{id}\")\ndef one(id):\n    return id\n@app.get(\"/u/me\")\ndef me():\n    return 0\n@app.post(\"/u\")\ndef add():\n    return 0\n",
        ),
        (
            "web/a.ts",
            "const BASE = 'http://localhost:8000';\nexport const exact = () => fetch('/u/me?x=1');\nexport const param = (id) => fetch(`${BASE}/u/${id}`);\nexport const concat = (id) => fetch('/u/' + id);\nexport const object = () => axios({ url: '/u', method: 'post' });\nexport const typed = () => axios.post<User>('/u', {});\nexport const wrongMethod = () => fetch('/u', { method });\nexport const spread = (o) => fetch('/u/me', { ...o });\nexport const partial = (id) => fetch(`/u/x-${id}`);\nexport const external = () => fetch('https://api.github.com/u/me');\nexport const cache = () => store.get('/u/me');\n",
        ),
        (
            "cli/src/main.rs",
            "async fn call(c: reqwest::Client, id: u32) {\n    c.get(format!(\"http://127.0.0.1:8000/u/{id}\")).send().await;\n    c.get(&format!(\"{}/u/me\", base)).send().await;\n    map.get(\"/u/me\");\n}\nasync fn plain() { reqwest::get(\"http://localhost/u/me\").await; }\n",
        ),
        // A repository that serves the path itself does not call another one.
        (
            "own/app.js",
            "const express = require('express');\nconst app = express();\napp.post('/u', (q, r) => r.end());\nfetch('/u', { method: 'POST' });\n",
        ),
    ]);
    // `own` also answers POST /u: both calls to it become ambiguous.
    let ws = open(dir.path());
    let one = "api:main.py::GET /u/{id}";
    let me = "api:main.py::GET /u/me";
    assert_eq!(
        links(&ws),
        [
            format!("http_call cli:src/main.rs::call -> {one}"),
            format!("http_call cli:src/main.rs::plain -> {me}"),
            format!("http_call web:a.ts::concat -> {one}"),
            format!("http_call web:a.ts::exact -> {me}"),
            format!("http_call web:a.ts::param -> {one}"),
        ]
    );
    assert_eq!(
        ws.unresolved()["HTTP call several endpoints could answer"],
        2
    );
}

#[test]
fn packages_link_by_path_name_and_public_symbols() {
    let dir = workspace(&[
        ("shared/Cargo.toml", "[package]\nname = \"demo-shared\"\n"),
        (
            "shared/src/lib.rs",
            "mod inner;\npub use inner::deep;\npub fn top() {}\nfn private() {}\n",
        ),
        (
            "shared/src/inner.rs",
            "pub fn deep() {}\npub fn unexposed() {}\n",
        ),
        (
            "shared/py/pyproject.toml",
            "[project]\nname = \"demo-py\"\n",
        ),
        ("shared/py/src/demo/text.py", "def slug(s):\n    return s\n"),
        (
            "app/Cargo.toml",
            "[package]\nname = \"app\"\n[dependencies]\ndemo-shared = \"1\"\nserde = \"1\"\n",
        ),
        (
            "app/src/main.rs",
            "use demo_shared::{deep, private, unexposed};\nfn main() { deep(); demo_shared::top(); }\nfn top() {}\n",
        ),
        (
            "app/tools/pyproject.toml",
            "[project]\nname = \"tools\"\ndependencies = [\"Demo_Py>=1\"]\n",
        ),
        (
            "app/tools/run.py",
            "from demo.text import slug\ndef go():\n    return slug(\"x\")\n",
        ),
        (
            "app/go.mod",
            "module ex.com/app\nrequire ex.com/twice v1.0.0\n",
        ),
        ("dup1/go.mod", "module ex.com/twice\n"),
        ("dup2/go.mod", "module ex.com/twice\n"),
    ]);
    let ws = open(dir.path());
    let dep = |from: &str, to: &str| format!("package_dep app:{from} -> shared:{to}");
    assert_eq!(
        links(&ws),
        [
            dep("Cargo.toml", "Cargo.toml"),
            dep("src/main.rs", "src/inner.rs::deep"),
            dep("src/main.rs::main", "src/inner.rs::deep"),
            dep("src/main.rs::main", "src/lib.rs::top"),
            dep("tools/pyproject.toml", "py/pyproject.toml"),
            dep("tools/run.py", "py/src/demo/text.py::slug"),
            dep("tools/run.py::go", "py/src/demo/text.py::slug"),
        ]
    );
    assert_eq!(
        ws.unresolved()["package name published by several repositories"],
        1
    );
}

const SDK_CLIENT: &str = "export class SdkClient {\n  async request<T>(path: string): Promise<T> { return fetch(path) as T; }\n  close() {}\n}\nexport class Other { request() {} }\n";

/// Calls from `app/src/store.ts` to the methods of a client published by `sdk`.
fn sdk_calls(store: &str) -> Vec<String> {
    let dir = workspace(&[
        (
            "sdk/package.json",
            r#"{"name":"@demo/sdk","main":"dist/index.js"}"#,
        ),
        ("sdk/src/index.ts", "export * from './client.js';\n"),
        ("sdk/src/client.ts", SDK_CLIENT),
        (
            "app/package.json",
            r#"{"name":"app","dependencies":{"@demo/sdk":"1.0.0"}}"#,
        ),
        ("app/src/store.ts", store),
    ]);
    links(&open(dir.path()))
        .into_iter()
        .filter_map(|l| {
            let (from, to) = l.split_once(" -> sdk:src/client.ts::")?;
            let from = from.strip_prefix("package_dep app:src/store.ts::")?;
            to.contains('.').then(|| format!("{from} -> {to}"))
        })
        .collect()
}

#[test]
fn calls_on_a_class_field_reach_the_sdk_method() {
    let declared = "import { SdkClient } from '@demo/sdk';\nexport class Store {\n  private readonly client: SdkClient;\n  constructor(url: string) { this.client = new SdkClient(url); }\n  async load() { return await this.client.request<string>('/a'); }\n  lazy() { return () => this.client?.close(); }\n}\n";
    assert_eq!(
        sdk_calls(declared),
        [
            "Store.lazy -> SdkClient.close",
            "Store.load -> SdkClient.request"
        ]
    );
    let forms = [
        // Optional, aliased, and only typed by what is assigned to it.
        "import type { SdkClient } from '@demo/sdk';\nexport class Store {\n  private client?: SdkClient | null;\n  load() { return this.client?.request('/a'); }\n}\n",
        "import { SdkClient as Sdk } from '@demo/sdk';\nexport class Store {\n  #client = new Sdk();\n  load() { return this.#client.request('/a'); }\n}\n",
        "import { SdkClient } from '@demo/sdk';\nexport class Store {\n  client;\n  constructor() { this.client = new SdkClient(); }\n  load() { return this.client.request('/a'); }\n}\n",
        "import { SdkClient } from '@demo/sdk';\nexport class Store {\n  constructor(private client: SdkClient) {}\n  load() { return this.client.request('/a'); }\n}\n",
    ];
    for store in forms {
        assert_eq!(
            sdk_calls(store),
            ["Store.load -> SdkClient.request"],
            "{store}"
        );
    }
}

const SDK_RICH: &str = "export class Volumes { open() {} }\n\
export class SdkClient { request() {} close() {} }\n\
export type Alias = SdkClient;\n\
export class Holder { volumes = new Volumes(); }\n\
export class Chain { next: Chain; ping() {} }\n\
class Base { ping() {} }\n\
export class Child extends Base {}\n";

#[test]
fn aliases_fields_and_inherited_members_reach_the_sdk() {
    let dir = workspace(&[
        (
            "sdk/package.json",
            r#"{"name":"@demo/sdk","main":"dist/index.js"}"#,
        ),
        ("sdk/src/index.ts", "export * from './client.js';\n"),
        ("sdk/src/client.ts", SDK_RICH),
        (
            "app/package.json",
            r#"{"name":"app","dependencies":{"@demo/sdk":"1.0.0"}}"#,
        ),
        (
            "app/src/store.ts",
            "import { Alias, Chain, Child, Holder, SdkClient } from '@demo/sdk';\n\
             type Client = SdkClient;\n\
             export class Store extends SdkClient {\n\
               private client?: Client;\n\
               private other: Alias;\n\
               private holder: Holder;\n\
               private chain: Chain;\n\
               private child: Child;\n\
               load() { return this.client?.request('/a'); }\n\
               close() { return this.other.close(); }\n\
               open() { return this.holder.volumes.open(); }\n\
               walk() { return this.chain.next.next.ping(); }\n\
               inherited() { return this.request('/b'); }\n\
               deep() { return this.child.ping(); }\n\
             }\n",
        ),
    ]);
    let calls: Vec<String> = links(&open(dir.path()))
        .into_iter()
        .filter_map(|l| {
            let (from, to) = l.split_once(" -> sdk:src/client.ts::")?;
            let from = from.strip_prefix("package_dep app:src/store.ts::")?;
            to.contains('.').then(|| format!("{from} -> {to}"))
        })
        .collect();
    assert_eq!(
        calls,
        [
            "Store.close -> SdkClient.close",
            "Store.deep -> Base.ping",
            "Store.inherited -> SdkClient.request",
            "Store.load -> SdkClient.request",
            "Store.open -> Volumes.open",
            "Store.walk -> Chain.ping",
        ]
    );
}

#[test]
fn unresolved_sdk_aliases_and_inherited_members_stay_out() {
    let dir = workspace(&[
        (
            "sdk/package.json",
            r#"{"name":"@demo/sdk","main":"dist/index.js"}"#,
        ),
        (
            "sdk/src/index.ts",
            "export class SdkClient { request() {} }\n",
        ),
        (
            "app/package.json",
            r#"{"name":"app","dependencies":{"@demo/sdk":"1.0.0"}}"#,
        ),
        (
            "app/src/store.ts",
            "import { SdkClient } from '@demo/sdk';\n\
             type Missing = Unknown;\n\
             class Other { close() {} }\n\
             export class Store extends Other {\n\
               private client: Missing;\n\
               load() { return this.client.request('/a'); }\n\
               inherited() { return this.request('/b'); }\n\
             }\n",
        ),
    ]);
    let calls: Vec<String> = links(&open(dir.path()))
        .into_iter()
        .filter(|l| l.starts_with("package_dep app:src/store.ts::"))
        .filter(|l| !l.contains(" -> sdk:src/index.ts::SdkClient"))
        .collect();
    assert!(calls.is_empty(), "{calls:?}");
}

#[test]
fn calls_on_a_field_of_another_type_do_not_reach_the_sdk() {
    let decoys = [
        // No type, a global type, two types, a method the class lacks, a plain parameter.
        "import { SdkClient } from '@demo/sdk';\nexport class Store {\n  client;\n  load() { return this.client.request('/a'); }\n}\n",
        "import { SdkClient } from '@demo/sdk';\nexport class Store {\n  client: Map<string, SdkClient>;\n  load() { return this.client.request('/a'); }\n}\n",
        "import { SdkClient, Other } from '@demo/sdk';\nexport class Store {\n  client;\n  a() { this.client = new SdkClient(); }\n  b() { this.client = new Other(); }\n  load() { return this.client.request('/a'); }\n}\n",
        "import { SdkClient } from '@demo/sdk';\nexport class Store {\n  client: SdkClient;\n  load() { return this.client.missing('/a'); }\n}\n",
        "import { SdkClient } from '@demo/sdk';\nexport class Store {\n  constructor(client: SdkClient) {}\n  load() { return this.client.request('/a'); }\n}\n",
    ];
    for store in decoys {
        assert_eq!(sdk_calls(store), [""; 0], "{store}");
    }
}

#[test]
fn package_subpaths_link_to_the_sources_behind_exports() {
    let manifest = r#"{
        "name": "@demo/kit",
        "main": "./dist/index.js",
        "exports": {
            ".": { "types": "./dist/index.d.ts", "default": "./dist/index.js" },
            "./booking": { "types": "./dist/booking/index.d.ts", "default": "./dist/booking/index.js" },
            "./theme": { "import": { "types": "./dist/look/theme-entry.d.ts", "default": "./dist/look/theme-entry.js" } },
            "./hooks/*": "./dist/hooks/*.js",
            "./hooks/internal/*": null,
            "./raw": "./lib/raw.js"
        }
    }"#;
    let dir = workspace(&[
        ("kit/package.json", manifest),
        ("kit/src/index.ts", "export const Root = () => null;\n"),
        (
            "kit/src/booking/index.ts",
            "export * from './panel.js';\nexport type { Slot } from './types.js';\n",
        ),
        (
            "kit/src/booking/panel.tsx",
            "export function Panel() { return null; }\nexport function Hidden() { return null; }\n",
        ),
        (
            "kit/src/booking/types.ts",
            "export interface Slot { at: string }\n",
        ),
        (
            "kit/src/look/theme-entry.ts",
            "export function useTheme() {}\n",
        ),
        (
            "kit/src/hooks/use-slot.ts",
            "export function useSlot() {}\n",
        ),
        (
            "kit/src/hooks/internal/secret.ts",
            "export function secret() {}\n",
        ),
        ("kit/src/private.ts", "export function hiddenAway() {}\n"),
        ("kit/lib/raw.js", "export function raw() {}\n"),
        ("plain/package.json", r#"{"name":"plain"}"#),
        ("plain/lib/text.js", "export function slug() {}\n"),
        (
            "app/package.json",
            r#"{"name":"app","dependencies":{"@demo/kit":"1.0.0","plain":"1.0.0"}}"#,
        ),
        (
            "app/src/page.tsx",
            "import { Panel, type Slot } from '@demo/kit/booking';\nimport { useTheme } from '@demo/kit/theme';\nimport { useSlot } from '@demo/kit/hooks/use-slot';\nimport { raw } from '@demo/kit/raw';\nimport { slug } from 'plain/lib/text.js';\nexport function Page() {\n  useTheme(); useSlot(); raw(); slug();\n  return <Panel />;\n}\n",
        ),
        // Not exported, excluded, missing, or a local alias that looks like the package.
        (
            "app/src/decoys.ts",
            "import { hiddenAway } from '@demo/kit/private';\nimport { secret } from '@demo/kit/hooks/internal/secret';\nimport { Panel } from '@demo/kit/missing';\nimport { Nope } from '@demo/kit/booking';\nimport { other } from '@/plain/lib/other';\nexport function go() { hiddenAway(); secret(); Panel(); Nope(); other(); }\n",
        ),
        ("plain/lib/other.js", "export function other() {}\n"),
        ("app/plain/lib/other.ts", "export function other() {}\n"),
    ]);
    let kit = |from: &str, to: &str| format!("package_dep app:{from} -> {to}");
    let mut expected = vec![
        kit("package.json", "kit:package.json"),
        kit("package.json", "plain:package.json"),
        kit("src/page.tsx", "kit:src/booking/types.ts::Slot"),
    ];
    for from in ["src/page.tsx", "src/page.tsx::Page"] {
        for to in [
            "kit:lib/raw.js::raw",
            "kit:src/booking/panel.tsx::Panel",
            "kit:src/hooks/use-slot.ts::useSlot",
            "kit:src/look/theme-entry.ts::useTheme",
            "plain:lib/text.js::slug",
        ] {
            expected.push(kit(from, to));
        }
    }
    expected.sort();
    assert_eq!(links(&open(dir.path())), expected);
}

#[test]
fn contracts_need_generated_code_not_just_names() {
    let proto = "syntax = \"proto3\";\npackage p.v1;\noption go_package = \"ex.com/gen/p\";\nmessage Item { string id = 1; }\nservice Shop { rpc Get(Item) returns (Item); }\n";
    let dir = workspace(&[
        ("idl/p.proto", proto),
        (
            "idl/api.json",
            "{\n  \"openapi\": \"3.0.0\",\n  \"paths\": {},\n  \"components\": {\n    \"schemas\": {\n      \"Order\": {\n        \"type\": \"object\"\n      }\n    }\n  }\n}\n",
        ),
        (
            "idl/s.graphql",
            "type Query {\n  items: [Item]\n}\ntype Item {\n  id: ID\n}\n",
        ),
        (
            "web/package.json",
            "{\"dependencies\": {\"@apollo/server\": \"4\"}}",
        ),
        (
            "web/a.ts",
            "import { Item } from './gen/p_pb';\nimport type { components } from './gen/api';\nimport { Shop } from './models';\ntype Order = components[\"schemas\"][\"Order\"];\nexport const resolvers = { Query: { items: () => [], other: 1 } };\n",
        ),
        (
            "svc/main.go",
            "package main\n\nimport \"ex.com/gen/p\"\n\nfunc main() {\n\tp.NewShopClient(nil)\n}\n",
        ),
        (
            "svc/named.py",
            "class Item:\n    pass\ndef f():\n    return Item()\n",
        ),
    ]);
    let found = links(&open(dir.path()));
    assert_eq!(
        found,
        [
            "contract svc:main.go::main -> idl:p.proto::Shop",
            "contract web:a.ts -> idl:p.proto::Item",
            "contract web:a.ts::Order -> idl:api.json::Order",
            "contract web:a.ts::resolvers -> idl:s.graphql::Query.items",
        ]
    );
}

#[test]
fn a_restricted_graph_holds_nothing_of_the_other_repositories() {
    let dir = tempfile::tempdir().unwrap();
    copy_demo(dir.path());
    let ws = open(dir.path());
    let full = ws.federate().graph;
    for repo in &ws.repos {
        let part = restrict(&full, &BTreeSet::from([repo.id.clone()]));
        let mine = format!("{}:", repo.id);
        let (nodes, edges) = dump(&part);
        assert!(!nodes.is_empty());
        let of = |all: Vec<String>| -> Vec<String> {
            all.into_iter().filter(|n| n.starts_with(&mine)).collect()
        };
        assert_eq!(nodes, of(dump(&full).0));
        assert!(edges.len() < dump(&full).1.len());
        for ix in part.nodes_by_id() {
            let n = &part.graph()[ix];
            assert!(
                n.path.starts_with(&mine) && n.id.starts_with(&mine),
                "{n:?}"
            );
        }
    }
    let every: BTreeSet<String> = ws.repos.iter().map(|r| r.id.clone()).collect();
    assert_eq!(dump(&restrict(&full, &every)), dump(&full));
}

#[test]
fn a_workspace_file_found_on_the_way_stays_in_its_folder() {
    let (dir, outside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let away = outside.path().display();
    let config = format!("[workspace]\nname = \"t\"\n[[repo]]\nid = \"home\"\npath = '{away}'\n");
    write(dir.path(), FILE_NAME, &config);
    fs::create_dir(dir.path().join("sub")).unwrap();
    let err = WorkspaceConfig::find(dir.path()).unwrap_err().to_string();
    assert!(err.contains("--workspace"), "{err}");
    assert!(
        WorkspaceConfig::find(&dir.path().join("sub"))
            .unwrap()
            .is_none()
    );
    // Naming it is trusting it.
    assert!(WorkspaceConfig::load(dir.path()).is_ok());
}
