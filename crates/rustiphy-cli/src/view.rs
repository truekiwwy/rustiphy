//! `rustiphy view`: local web viewer, a single embedded page plus a JSON API.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use rustiphy_compact::dsl::{self, Summaries, kind_label};
use rustiphy_compact::{SliceQuery, slice_subgraph};
use rustiphy_core::CodeGraph;
use rustiphy_llm::cached_summaries;
use serde_json::json;
use tiny_http::{Header, Request, Response, Server};

use crate::index::{self, repo_name, repo_root};

const PAGE: &str = include_str!("../assets/viewer.html");
/// Ports tried after the requested one before falling back to any free port.
const PORT_ATTEMPTS: u16 = 20;

struct View {
    graph: CodeGraph,
    summaries: Summaries,
    repo: String,
    graph_json: String,
    port: u16,
    /// Asked by the API: every account of the machine reaches loopback.
    token: String,
}

pub async fn run(path: &Path, port: u16, open: bool) -> Result<()> {
    let root = repo_root(path)?;
    let (graph, store) = index::load(&root)?;
    let summaries = match &store {
        Some(store) => cached_summaries(&graph, store)?,
        None => Summaries::default(),
    };
    drop(store);
    let repo = repo_name(&root);
    let server = bind(port)?;
    let port = server
        .server_addr()
        .to_ip()
        .map(|a| a.port())
        .ok_or_else(|| anyhow!("viewer is not listening on TCP"))?;
    let mut secret = [0u8; 16];
    getrandom::fill(&mut secret).map_err(|e| anyhow!("no randomness from the system: {e}"))?;
    let token = format!("{:032x}", u128::from_ne_bytes(secret));
    let url = format!("http://127.0.0.1:{port}/?token={token}");
    let view = Arc::new(View {
        graph_json: graph_json(&graph, &summaries, &repo),
        graph,
        summaries,
        repo,
        port,
        token,
    });
    println!("[view] serving {url} (Ctrl+C to stop)");
    if open {
        open_browser(&url);
    }
    std::thread::spawn(move || {
        for request in server.incoming_requests() {
            handle(&view, request);
        }
    });
    tokio::signal::ctrl_c().await?;
    println!("[view] stopped");
    Ok(())
}

/// Loopback only, and the API asks for the token of the run: the page exposes
/// the repository's code structure.
fn bind(port: u16) -> Result<Server> {
    let candidates = (0..PORT_ATTEMPTS)
        .filter_map(|i| port.checked_add(i))
        .filter(|_| port != 0)
        .chain(std::iter::once(0));
    for p in candidates {
        if let Ok(server) = Server::http(("127.0.0.1", p)) {
            return Ok(server);
        }
    }
    Err(anyhow!("no free port on 127.0.0.1"))
}

fn open_browser(url: &str) {
    let result = if cfg!(windows) {
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(url).spawn()
    };
    if let Err(e) = result {
        eprintln!("[view] cannot open a browser ({e}), visit {url}");
    }
}

fn handle(view: &View, request: Request) {
    let (path, query) = match request.url().split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (request.url().to_owned(), String::new()),
    };
    // A page on another origin resolving to 127.0.0.1 must not read the graph.
    let host_ok = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Host"))
        .is_some_and(|h| {
            let host = h.value.as_str();
            host == format!("127.0.0.1:{}", view.port) || host == format!("localhost:{}", view.port)
        });
    let response = if !host_ok {
        text(403, "forbidden host")
    } else if request.method() != &tiny_http::Method::Get {
        text(405, "GET only")
    } else {
        let params = params(&query);
        let allowed = params.get("token") == Some(&view.token);
        match path.as_str() {
            "/" | "/index.html" => body(200, "text/html; charset=utf-8", PAGE.to_owned()),
            "/api/graph" | "/api/slice" if !allowed => {
                text(403, "open the address printed by rustiphy view")
            }
            "/api/graph" => body(200, "application/json", view.graph_json.clone()),
            "/api/slice" => slice(view, &params),
            _ => text(404, "not found"),
        }
    };
    let _ = request.respond(response);
}

fn slice(view: &View, params: &HashMap<String, String>) -> Response<std::io::Cursor<Vec<u8>>> {
    let Some(seed) = params.get("seed").filter(|s| !s.is_empty()) else {
        return text(400, "missing seed");
    };
    let number = |key: &str, default: usize| {
        params
            .get(key)
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let r = slice_subgraph(
        &view.graph,
        &SliceQuery {
            seeds: vec![seed.clone()],
            max_depth: number("depth", 2),
            token_budget: number("budget", 1500),
            repo: view.repo.clone(),
            summaries: view.summaries.clone(),
            ..SliceQuery::default()
        },
    );
    let graph = view.graph.graph();
    let value = json!({
        "dsl": r.dsl,
        "tokens": r.tokens,
        "nodes": r.nodes.iter().map(|&i| graph[i].id.as_str()).collect::<Vec<_>>(),
        "truncated": r.truncated_count,
        "unresolved": r.unresolved,
    });
    body(200, "application/json", value.to_string())
}

/// Nodes in id order (an edge refers to nodes by position), edges, communities and totals.
fn graph_json(g: &CodeGraph, summaries: &Summaries, repo: &str) -> String {
    let graph = g.graph();
    let order: Vec<_> = g.nodes_by_id().collect();
    let pos: HashMap<_, usize> = order.iter().enumerate().map(|(i, &n)| (n, i)).collect();
    let labels = dsl::community_labels(g);
    let mut sizes: HashMap<u32, usize> = HashMap::new();
    for &c in g.communities().values() {
        *sizes.entry(c).or_default() += 1;
    }
    let mut communities: Vec<(u32, usize)> = sizes.into_iter().collect();
    communities.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let nodes: Vec<_> = order
        .iter()
        .map(|&ix| {
            let n = &graph[ix];
            json!({
                "id": n.id,
                "name": n.name,
                "kind": kind_label(n.kind),
                "comm": g.communities().get(&ix),
                "path": n.path,
                "start": n.start_line,
                "end": n.end_line,
                "sig": dsl::signature(n),
                "sum": summaries.node(g, ix),
            })
        })
        .collect();
    let edges: Vec<_> = graph
        .edge_indices()
        .filter_map(|e| {
            let (a, b) = graph.edge_endpoints(e)?;
            Some(json!([pos[&a], pos[&b], graph[e].as_str()]))
        })
        .collect();
    json!({
        "repo": repo,
        "stats": {
            "files": g.files().count(),
            "nodes": graph.node_count(),
            "edges": graph.edge_count(),
            "communities": communities.len(),
        },
        "communities": communities.iter().map(|&(c, size)| json!({
            "id": c,
            "label": labels.get(&c),
            "summary": summaries.community(c),
            "size": size,
        })).collect::<Vec<_>>(),
        "nodes": nodes,
        "edges": edges,
    })
    .to_string()
}

fn params(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (decode(k), decode(v)))
        .collect()
}

/// `application/x-www-form-urlencoded` decoding.
fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(hi), Some(lo)) => {
                    out.push(hi * 16 + lo);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn body(status: u16, content_type: &str, text: String) -> Response<std::io::Cursor<Vec<u8>>> {
    // The length is known: send Content-Length rather than chunks above 32 KB.
    let mut response = Response::from_string(text)
        .with_status_code(status)
        .with_chunked_threshold(usize::MAX);
    if let Ok(h) = Header::from_bytes("Content-Type", content_type) {
        response.add_header(h);
    }
    if let Ok(h) = Header::from_bytes("Cache-Control", "no-store") {
        response.add_header(h);
    }
    response
}

fn text(status: u16, message: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    body(status, "text/plain; charset=utf-8", message.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_query_strings() {
        assert_eq!(decode("src%2Fa.rs%23Foo%3A%3Abar"), "src/a.rs#Foo::bar");
        assert_eq!(decode("a+b"), "a b");
        assert_eq!(decode("100%"), "100%");
        assert_eq!(decode("%zz"), "%zz");
        let p = params("seed=x%20y&depth=3");
        assert_eq!(p["seed"], "x y");
        assert_eq!(p["depth"], "3");
    }
}
