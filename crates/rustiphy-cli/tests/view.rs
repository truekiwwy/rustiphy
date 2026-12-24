use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};

use serde_json::Value;

struct Viewer(Child);

impl Drop for Viewer {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

fn get(port: u16, path: &str, host: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let status = raw.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = raw.split_once("\r\n\r\n").unwrap().1.to_owned();
    (status, body)
}

#[test]
fn test_viewer_http_endpoints() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("src/lib.rs"),
        "pub fn parse(x: &str) -> u32 {\n    let n = x.len();\n    check(n as u32)\n}\n\npub fn check(n: u32) -> u32 {\n    n + 1\n}\n",
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_rustiphy"))
        .arg("view")
        .arg(dir.path())
        .args(["--port", "0", "--no-open"])
        .env("RUSTIPHY_NO_AUTO_SETUP", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    let _viewer = Viewer(child);
    let (port, token) = first
        .split_once("http://127.0.0.1:")
        .and_then(|(_, rest)| rest.split_whitespace().next()?.split_once("/?token="))
        .unwrap_or_else(|| panic!("no address in {first:?}"));
    let port: u16 = port.parse().unwrap();
    let host = format!("127.0.0.1:{port}");

    let (status, page) = get(port, "/", &host);
    assert_eq!(status, 200);
    assert!(page.to_lowercase().starts_with("<!doctype html>"));
    assert!(page.contains("/api/graph"), "the page loads the graph API");

    for path in [
        "/api/graph",
        "/api/graph?token=guess",
        "/api/slice?seed=check",
    ] {
        assert_eq!(get(port, path, &host).0, 403, "{path}");
    }

    let graph_path = format!("/api/graph?token={token}");
    let (status, body) = get(port, &graph_path, &host);
    assert_eq!(status, 200);
    let graph: Value = serde_json::from_str(&body).unwrap();
    let nodes = graph["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 3);
    assert!(
        nodes
            .iter()
            .any(|n| n["id"] == "src/lib.rs#parse" && n["kind"] == "fn")
    );
    assert!(!graph["communities"].as_array().unwrap().is_empty());
    assert_eq!(graph["stats"]["files"], 1);
    assert!(
        graph["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e[2] == "calls")
    );

    let slice_path = format!("/api/slice?token={token}&seed=src%2Flib.rs%23check&budget=300");
    let (status, body) = get(port, &slice_path, &host);
    assert_eq!(status, 200);
    let slice: Value = serde_json::from_str(&body).unwrap();
    assert!(slice["tokens"].as_u64().unwrap() <= 300);
    assert!(slice["dsl"].as_str().unwrap().starts_with("# META:"));

    assert_eq!(
        get(port, &format!("/api/slice?token={token}"), &host).0,
        400
    );
    assert_eq!(get(port, "/nope", &host).0, 404);
    assert_eq!(get(port, &graph_path, "evil.example:80").0, 403);
}
