use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};
use std::{fs, thread};

use rustiphy_core::{CodeGraph, GraphStore, scan};
use serde_json::{Value, json};

struct Client {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
}

impl Client {
    fn start(root: &Path) -> Self {
        Self::spawn(&[root.as_os_str()])
    }

    fn spawn(args: &[&OsStr]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rustiphy"))
            .arg("mcp")
            .args(args)
            .env("RUSTIPHY_NO_AUTO_SETUP", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (tx, lines) = channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        // Drain logs so the server never blocks on a full stderr pipe.
        thread::spawn(move || {
            let mut sink = String::new();
            let _ = stderr.read_to_string(&mut sink);
        });
        Self {
            child,
            stdin,
            lines,
            next_id: 1,
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self.lines.recv_timeout(left).expect("server answered");
            let msg: Value = serde_json::from_str(&line).expect("stdout carries JSON-RPC only");
            if msg["id"] == json!(id) {
                assert!(msg.get("error").is_none(), "{msg}");
                return msg["result"].clone();
            }
        }
    }

    fn initialize(&mut self) -> Value {
        let init = self.request(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}),
        );
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        init
    }

    /// Polls until the watcher has indexed the function `name`.
    fn wait_for(&mut self, name: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (_, found) = self.call("search_symbols", json!({"query": name}));
            if found[0].contains("matches=1") {
                assert!(found[0].contains(&format!("#{name}|fn|")));
                return;
            }
            assert!(
                Instant::now() < deadline,
                "watcher never applied the edit: {found:?}"
            );
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn call(&mut self, tool: &str, arguments: Value) -> (bool, Vec<String>) {
        let r = self.request("tools/call", json!({"name": tool, "arguments": arguments}));
        let texts = r["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["text"].as_str().unwrap().to_owned())
            .collect();
        (r["isError"].as_bool().unwrap_or(false), texts)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        // Its file locks are gone once it is reaped.
        let _ = self.child.wait();
    }
}

fn tokens_in_meta(dsl: &str) -> (usize, usize) {
    let field = dsl
        .lines()
        .next()
        .unwrap()
        .split(" | ")
        .find_map(|f| f.strip_prefix("tokens="))
        .unwrap();
    let (used, budget) = field.split_once('/').unwrap();
    (used.parse().unwrap(), budget.parse().unwrap())
}

#[test]
fn test_mcp_tools_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn parse(x: &str) -> u32 {\n    let n = x.len();\n    check(n as u32)\n}\n\npub fn check(n: u32) -> u32 {\n    n + 1\n}\n\npub struct Parser;\nimpl Parser {\n    pub fn run(&self) -> u32 {\n        parse(\"x\")\n    }\n}\n",
    )
    .unwrap();
    fs::write(root.join("secret.rs"), "fn hidden() {}\n").unwrap();
    fs::write(root.join("src/a.rs"), "pub fn dup() -> u32 {\n    1\n}\n").unwrap();
    fs::write(root.join("src/b.rs"), "pub fn dup() -> u32 {\n    2\n}\n").unwrap();
    let wide_body: String = (0..80).map(|i| format!("    let v{i} = {i};\n")).collect();
    fs::write(
        root.join("src/wide.rs"),
        format!("pub fn wide() -> i32 {{\n{wide_body}    0\n}}\n"),
    )
    .unwrap();
    let mut c = Client::start(root);

    assert_eq!(c.initialize()["serverInfo"]["name"], "rustiphy");

    let tools = c.request("tools/list", json!({}));
    let mut names: Vec<&str> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "find_callers",
            "get_architecture_map",
            "get_context_slice",
            "get_file_skeleton",
            "get_symbol_source",
            "list_files",
            "read_slice",
            "search_code",
            "search_symbols"
        ]
    );
    for t in tools["tools"].as_array().unwrap() {
        assert_eq!(t["inputSchema"]["type"], "object", "{t}");
        assert!(!t["description"].as_str().unwrap().is_empty());
        let schema = t["inputSchema"].to_string();
        for noise in ["$schema", "\"format\"", "\"minimum\""] {
            assert!(!schema.contains(noise), "{noise} in {schema}");
        }
    }

    let (err, found) = c.call("search_code", json!({"query": "pub fn check"}));
    assert!(
        !err && found[0] == "src/lib.rs:6: pub fn check(n: u32) -> u32 {\n",
        "{found:?}"
    );
    let (err, listed) = c.call("list_files", json!({"glob": "*.rs", "max_depth": 1}));
    assert!(!err && listed[0] == "secret.rs\n", "{listed:?}");
    let range = json!({"file": "src/lib.rs", "start": 6, "end": 7});
    let (err, lines) = c.call("read_slice", range);
    assert!(!err && lines[0].ends_with("    n + 1\n"), "{lines:?}");
    let (err, message) = c.call("search_code", json!({"query": "("}));
    assert!(err && message[0].contains("invalid regex"), "{message:?}");

    let (err, map) = c.call("get_architecture_map", json!({}));
    assert!(!err && map[0].starts_with("# META: repo="), "{map:?}");
    assert!(map[0].contains("# HUBS (name|kind|comm|loc|sig)"));

    let (_, found) = c.call("search_symbols", json!({"query": "pars"}));
    assert!(
        found[0].contains("src/lib.rs#parse|fn|1-4|pub fn parse(x: &str) -> u32"),
        "{found:?}"
    );
    assert!(found[0].contains("src/lib.rs#Parser|struct|"));

    let (err, slice) = c.call(
        "get_context_slice",
        json!({"symbols": ["parse"], "token_budget": 300}),
    );
    assert!(!err, "{slice:?}");
    let (used, budget) = tokens_in_meta(&slice[0]);
    assert!(used <= budget && budget == 300, "{}", slice[0]);
    assert!(slice[0].contains("Parser::pub fn run(&self) -> u32"));

    let (_, callers) = c.call("find_callers", json!({"symbol": "check"}));
    assert!(
        callers[0].contains("pub fn parse(x: &str) -> u32"),
        "{callers:?}"
    );
    // Walking upstream from check never reaches the struct the file also contains.
    assert!(!callers[0].contains("pub struct Parser"), "{}", callers[0]);

    let (err, skeleton) = c.call(
        "get_file_skeleton",
        json!({"file": "src/lib.rs", "focus_symbols": ["Parser::run"]}),
    );
    assert!(!err, "{skeleton:?}");
    assert!(skeleton[0].contains("pub fn check(n: u32) -> u32 { /* ... */ }"));
    assert!(skeleton[0].contains("parse(\"x\")"), "focused body kept");
    assert!(skeleton[1].starts_with("[skeleton] src/lib.rs: "));

    let (err, src) = c.call("get_symbol_source", json!({"symbol": "parse"}));
    assert!(!err, "{src:?}");
    assert_eq!(
        src[0],
        "pub fn parse(x: &str) -> u32 {\n    let n = x.len();\n    check(n as u32)\n}"
    );
    assert!(
        src[1].starts_with("[source] src/lib.rs:1-4 (fn, 4 lines)"),
        "{src:?}"
    );

    let (err, method) = c.call("get_symbol_source", json!({"symbol": "Parser::run"}));
    assert!(!err, "{method:?}");
    assert!(method[0].contains("parse(\"x\")"), "{method:?}");
    assert!(
        method[1].starts_with("[source] src/lib.rs:12-14 (method, 3 lines)"),
        "{method:?}"
    );

    let (err, ambiguous) = c.call("get_symbol_source", json!({"symbol": "dup"}));
    assert!(err, "{ambiguous:?}");
    assert!(
        ambiguous[0].contains("ambiguous")
            && ambiguous[0].contains("src/a.rs#dup")
            && ambiguous[0].contains("src/b.rs#dup"),
        "{ambiguous:?}"
    );
    let (err, picked) = c.call("get_symbol_source", json!({"symbol": "src/a.rs#dup"}));
    assert!(!err, "{picked:?}");
    assert_eq!(picked[0], "pub fn dup() -> u32 {\n    1\n}");

    let (err, cut) = c.call(
        "get_symbol_source",
        json!({"symbol": "parse", "max_lines": 2}),
    );
    assert!(!err, "{cut:?}");
    assert_eq!(cut[0].lines().count(), 2);
    assert!(cut[1].contains("max_lines"), "{cut:?}");

    let (err, budgeted) = c.call(
        "get_symbol_source",
        json!({"symbol": "wide", "token_budget": 100}),
    );
    assert!(!err, "{budgeted:?}");
    assert!(budgeted[1].contains("token_budget"), "{budgeted:?}");
    assert!(budgeted[0].lines().count() < 82, "{budgeted:?}");

    let (err, missing) = c.call("get_symbol_source", json!({"symbol": "no_such_symbol"}));
    assert!(
        err && missing[0].contains("no symbol matches"),
        "{missing:?}"
    );

    let (_, cut) = c.call(
        "get_file_skeleton",
        json!({"file": "src/lib.rs", "token_budget": 1}),
    );
    // Raised to the smallest budget that can hold an answer.
    assert!(cut[0].contains("pub fn parse"), "{cut:?}");

    let (_, scoped) = c.call(
        "search_symbols",
        json!({"query": "pars", "path": "other/", "lang": "rust"}),
    );
    assert!(scoped[0].contains("matches=0"), "{scoped:?}");
    let (_, py) = c.call("search_symbols", json!({"query": "pars", "lang": "py"}));
    assert!(py[0].contains("matches=0"), "{py:?}");

    let (err, _) = c.call("get_file_skeleton", json!({"file": "../outside.rs"}));
    assert!(err, "paths outside the repository are refused");
    let (err, _) = c.call(
        "get_context_slice",
        json!({"symbols": ["no_such_thing_anywhere"]}),
    );
    assert!(err);

    // Bounds and validation.
    let (_, wide) = c.call(
        "get_context_slice",
        json!({"symbols": ["parse"], "token_budget": 1_000_000, "depth": 1_000_000}),
    );
    assert_eq!(tokens_in_meta(&wide[0]).1, 8000);
    for (tool, arguments, reason) in [
        ("search_symbols", json!({"query": "  "}), "query is empty"),
        (
            "search_symbols",
            json!({"query": "a ".repeat(300)}),
            "longer than",
        ),
        (
            "get_context_slice",
            json!({"symbols": vec!["parse"; 33]}),
            "at most 32",
        ),
        (
            "get_context_slice",
            json!({"symbols": []}),
            "at least one symbol",
        ),
        (
            "get_context_slice",
            json!({"symbols": ["parse", ""]}),
            "at least one symbol",
        ),
        (
            "find_callers",
            json!({"symbol": "parse", "budget": 5}),
            "unknown field",
        ),
        (
            "get_symbol_source",
            json!({"symbol": "parse", "budget": 5}),
            "unknown field",
        ),
    ] {
        let (err, texts) = c.call(tool, arguments);
        assert!(err && texts[0].contains(reason), "{tool}: {texts:?}");
    }

    // The resident watcher picks up edits without a restart.
    let mut src = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    src.push_str("\npub fn freshly_added() -> u32 {\n    check(2)\n}\n");
    fs::write(root.join("src/lib.rs"), src).unwrap();
    c.wait_for("freshly_added");
}

fn cli(root: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rustiphy"))
        .args(args)
        .current_dir(root)
        .env("RUSTIPHY_NO_AUTO_SETUP", "1")
        .output()
        .unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (out.status.success(), text(&out.stdout), text(&out.stderr))
}

/// Two servers, builds and queries share one index while files change.
#[test]
fn processes_share_the_index() {
    const EDITS: usize = 12;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for i in 0..30 {
        let src = format!("pub fn f{i}() {{ f{}(); }}\n", (i + 1) % 30);
        fs::write(root.join(format!("m{i}.rs")), src).unwrap();
    }
    assert!(cli(root, &["build", "."]).0);
    let mut writer = Client::start(root);
    writer.initialize();
    let mut reader = Client::start(root);
    reader.initialize();

    thread::scope(|s| {
        s.spawn(|| {
            for n in 0..EDITS {
                let src = format!("pub fn f0() {{ f1(); }}\npub fn edit{n}() {{ f0(); }}\n");
                fs::write(root.join("m0.rs"), src).unwrap();
                thread::sleep(Duration::from_millis(200));
            }
        });
        for args in [["build", "."], ["query", "f5"]] {
            s.spawn(move || {
                for _ in 0..EDITS {
                    let (ok, out, err) = cli(root, &args);
                    assert!(ok && err.is_empty(), "{args:?}: {err}");
                    assert!(args[0] == "build" || out.contains("pub fn f6()"), "{out}");
                }
            });
        }
    });

    let last = format!("edit{}", EDITS - 1);
    for client in [&mut writer, &mut reader] {
        client.wait_for(&last);
    }
    let (_, out, _) = cli(root, &["build", "."]);
    assert!(
        out.contains("0 files ahead"),
        "the writer saved every edit: {out}"
    );
    let (ok, _, err) = cli(root, &["enrich", "."]);
    assert!(!ok && err.contains("stop it first"), "{err}");

    // Killed in the middle of its session, the writer leaves a usable index.
    drop(writer);
    let (ok, out, err) = cli(root, &["build", "."]);
    assert!(ok && err.is_empty(), "{err}");
    assert!(out.contains("0 files changed"), "{out}");
    fs::write(root.join("m1.rs"), "pub fn after_kill() { f0(); }\n").unwrap();
    reader.wait_for("after_kill");
    assert!(cli(root, &["build", "."]).1.contains("1 files changed"));

    let edges = |g: &CodeGraph| {
        let graph = g.graph();
        let mut all: Vec<_> = graph
            .edge_indices()
            .filter_map(|e| {
                let (a, b) = graph.edge_endpoints(e)?;
                Some(g.edge_id((a, b, graph[e])))
            })
            .collect();
        all.sort();
        all
    };
    let stored = GraphStore::open_or_create(&GraphStore::default_path(root))
        .unwrap()
        .load_graph()
        .unwrap()
        .unwrap();
    let cold = CodeGraph::build(&scan(root).unwrap().files);
    assert_eq!(edges(&stored), edges(&cold));
}

/// Text-analyzed and custom languages answer like the others, and follow edits
/// of files and of `rustiphy.toml` while the server runs.
#[test]
fn other_languages_are_served_and_followed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.rs"), "pub fn rusty() {}\n").unwrap();
    fs::write(
        root.join("vault.sol"),
        "contract Vault {\n    function deposit(uint a) public {\n        fee(a);\n    }\n\n    function fee(uint a) internal {\n        total += a;\n    }\n}\n",
    )
    .unwrap();
    fs::write(root.join("job.acme"), "job deploy {\n  step\n}\n").unwrap();
    let mut c = Client::start(root);
    c.initialize();

    let (err, src) = c.call("get_symbol_source", json!({"symbol": "Vault.fee"}));
    assert!(!err, "{src:?}");
    assert_eq!(
        src[0],
        "    function fee(uint a) internal {\n        total += a;\n    }"
    );
    assert!(
        src[1].starts_with("[source] vault.sol:6-8 (method, 3 lines)"),
        "{src:?}"
    );
    let (_, callers) = c.call("find_callers", json!({"symbol": "Vault.fee"}));
    assert!(
        callers[0].contains("function deposit(uint a) public"),
        "{callers:?}"
    );
    let (err, skeleton) = c.call(
        "get_file_skeleton",
        json!({"file": "vault.sol", "focus_symbols": ["Vault.fee"]}),
    );
    assert!(!err, "{skeleton:?}");
    assert!(
        skeleton[0].contains("deposit(uint a) public { ... }"),
        "{skeleton:?}"
    );
    assert!(skeleton[0].contains("total += a;"), "{skeleton:?}");
    let (_, scoped) = c.call(
        "search_symbols",
        json!({"query": "fee", "lang": "solidity"}),
    );
    assert!(scoped[0].contains("matches=1 "), "{scoped:?}");

    fs::write(
        root.join("rustiphy.toml"),
        "[[language]]\nid = \"acme\"\nextensions = [\"acme\"]\nblocks = \"braces\"\n\n[language.definitions]\nfunction = ['^job (?P<name>\\w+)']\n",
    )
    .unwrap();
    c.wait_for("deploy");
    let (err, src) = c.call("get_symbol_source", json!({"symbol": "deploy"}));
    assert!(!err, "{src:?}");
    assert_eq!(src[0], "job deploy {\n  step\n}");

    fs::write(root.join("tool.nim"), "proc fresh() =\n  echo 1\n").unwrap();
    c.wait_for("fresh");
}

#[test]
fn a_workspace_is_served_as_one_graph() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |rel: &str, src: &str| {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, src).unwrap();
    };
    let app = "from fastapi import FastAPI\n\napp = FastAPI()\n\n\n@app.get(\"/users/{id}\")\ndef get_user(id: str):\n    return id\n";
    let client = "export async function load(id: string) {\n  return fetch(`/users/${id}`);\n}\n";
    write("api/main.py", app);
    write("web/client.ts", client);
    write("secret.py", "KEY = 1\n");
    write("lone/a.py", "def alone():\n    return 1\n");
    let (ok, out, err) = cli(root, &["workspace", "init", "api", "web"]);
    assert!(ok, "{out}{err}");
    let (ok, out, err) = cli(root, &["workspace", "status"]);
    assert!(
        ok && out.contains("api | ") && out.contains("not indexed"),
        "{out}{err}"
    );
    let (ok, out, err) = cli(root, &["workspace", "build", "--links"]);
    assert!(ok && out.contains("links: 1 http_call"), "{out}{err}");
    // Stamps younger than two seconds are not trusted.
    thread::sleep(Duration::from_millis(2100));
    let (_, out, _) = cli(root, &["workspace", "build"]);
    assert!(out.contains("api: 1 files, 0 changed"), "{out}");
    let (_, out, _) = cli(root, &["workspace", "status"]);
    assert!(
        out.contains("up to date") && out.contains("links: 1 http_call"),
        "{out}"
    );
    let (ok, out, err) = cli(root, &["workspace", "query", "get_user"]);
    assert!(
        ok && out.contains("web:client.ts\n") && out.contains("http_call\n"),
        "{out}{err}"
    );

    // Started from one repository, as agents do: the workspace above it is found.
    let mut c = Client::start(&root.join("web"));
    let instructions = c.initialize()["instructions"].as_str().unwrap().to_owned();
    assert!(instructions.contains("(api, web)"), "{instructions}");

    let (_, found) = c.call("search_symbols", json!({"query": "users"}));
    assert!(
        found[0].contains("api:main.py::GET /users/{id}|route|6-8|"),
        "{found:?}"
    );
    for seed in ["get_user", "/users/{id}", "api:main.py::GET /users/{id}"] {
        let (err, callers) = c.call("find_callers", json!({"symbol": seed}));
        assert!(
            !err && callers[0].contains("async function load(id: string)"),
            "{seed}: {callers:?}"
        );
        let (used, budget) = tokens_in_meta(&callers[0]);
        assert!(used <= budget && budget == 700);
    }
    let source =
        |c: &mut Client, symbol: &str| c.call("get_symbol_source", json!({"symbol": symbol}));
    let (err, code) = source(&mut c, "web:client.ts::load");
    assert!(!err);
    assert_eq!(code[0], client.trim_end());
    assert!(code[1].contains("web:client.ts:1-3"), "{code:?}");
    let (_, code) = source(&mut c, "api:main.py::GET /users/{id}");
    assert_eq!(
        code[0],
        "@app.get(\"/users/{id}\")\ndef get_user(id: str):\n    return id"
    );

    let skeleton = |c: &mut Client, file: &str| c.call("get_file_skeleton", json!({"file": file}));
    assert!(!skeleton(&mut c, "web:client.ts").0);
    let absolute = format!("api:{}", root.join("secret.py").display());
    for path in [
        "api:../secret.py",
        "api:../web/client.ts",
        "api:..\\secret.py",
        "../secret.py",
        "nope:main.py",
        "main.py",
        &absolute,
    ] {
        let (err, text) = skeleton(&mut c, path);
        assert!(err && !text[0].contains("KEY"), "{path}: {text:?}");
        assert!(source(&mut c, path).0, "{path}");
    }

    // A route renamed in one repository unlinks its caller in the other.
    write("api/main.py", &app.replace("/users/{id}", "/people/{id}"));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !c.call("search_symbols", json!({"query": "people"})).1[0].contains("matches=1") {
        assert!(Instant::now() < deadline, "watcher never applied the edit");
        thread::sleep(Duration::from_millis(100));
    }
    let (_, callers) = c.call("find_callers", json!({"symbol": "get_user"}));
    assert!(!callers[0].contains("web:client.ts"), "{callers:?}");
    write("web/client.ts", &client.replace("/users/", "/people/"));
    loop {
        let (_, callers) = c.call("find_callers", json!({"symbol": "get_user"}));
        if callers[0].contains("web:client.ts") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the new call was never linked: {callers:?}"
        );
        thread::sleep(Duration::from_millis(100));
    }
    // The server owns the stores; a build beside it only reads them.
    let (ok, out, err) = cli(root, &["workspace", "build"]);
    assert!(ok && out.contains("kept by another"), "{out}{err}");
    drop(c);

    let mut c = Client::spawn(&[
        "--workspace".as_ref(),
        root.as_os_str(),
        root.join("lone").as_os_str(),
    ]);
    assert!(
        c.initialize()["instructions"]
            .as_str()
            .unwrap()
            .contains("(api, web)")
    );
    drop(c);
    // A folder the workspace does not list is still a plain repository.
    let mut c = Client::start(&root.join("lone"));
    assert!(
        !c.initialize()["instructions"]
            .as_str()
            .unwrap()
            .contains("workspace")
    );
    let (_, found) = c.call("search_symbols", json!({"query": "alone"}));
    assert!(found[0].contains("\na.py#alone|fn|"), "{found:?}");
}

#[test]
fn the_map_lists_at_most_a_hundred_communities() {
    let dir = tempfile::tempdir().unwrap();
    // A file holding a function nothing calls is a community of its own.
    for i in 0..120 {
        let src = format!("pub fn f{i}() {{}}\n");
        fs::write(dir.path().join(format!("m{i}.rs")), src).unwrap();
    }
    let mut c = Client::start(dir.path());
    c.initialize();
    let (err, map) = c.call(
        "get_architecture_map",
        json!({"max_communities": 1_000_000, "token_budget": 8000}),
    );
    assert!(!err && map[0].contains("communities=100/120"), "{map:?}");
}
