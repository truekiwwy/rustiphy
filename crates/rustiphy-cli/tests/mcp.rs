use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};
use std::{fs, thread};

use serde_json::{Value, json};

struct Client {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
}

impl Client {
    fn start(root: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rustiphy"))
            .arg("mcp")
            .arg(root)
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
    let mut c = Client::start(root);

    let init = c.request(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}),
    );
    assert_eq!(init["serverInfo"]["name"], "rustiphy");
    c.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));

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
            "search_symbols"
        ]
    );
    for t in tools["tools"].as_array().unwrap() {
        assert_eq!(t["inputSchema"]["type"], "object", "{t}");
        assert!(!t["description"].as_str().unwrap().is_empty());
    }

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

    let (err, _) = c.call("get_file_skeleton", json!({"file": "../outside.rs"}));
    assert!(err, "paths outside the repository are refused");
    let (err, _) = c.call(
        "get_context_slice",
        json!({"symbols": ["no_such_thing_anywhere"]}),
    );
    assert!(err);

    // The resident watcher picks up edits without a restart.
    let mut src = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    src.push_str("\npub fn freshly_added() -> u32 {\n    check(2)\n}\n");
    fs::write(root.join("src/lib.rs"), src).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (_, found) = c.call("search_symbols", json!({"query": "freshly_added"}));
        if found[0].contains("matches=1") {
            assert!(found[0].contains("src/lib.rs#freshly_added|fn|"));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "watcher never applied the edit: {found:?}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}
