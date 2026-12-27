use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustiphy_compact::dsl::Summaries;
use rustiphy_compact::{SliceQuery, count_tokens, slice_subgraph};
use rustiphy_core::{CodeGraph, GraphStore, scan};
use rustiphy_llm::enricher::COMMUNITY_PROMPT;
use rustiphy_llm::{LlmConfig, cached_summaries, enrich};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const ANSWER: &str = "Adds an offset then forwards to the next stage.";

/// Minimal OpenAI-compatible server: `GET /v1/models` and `POST /v1/chat/completions`.
struct Mock {
    addr: SocketAddr,
    delay: Duration,
    node_calls: AtomicUsize,
    community_calls: AtomicUsize,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    /// Bodies of node summary requests, in arrival order.
    prompts: Mutex<Vec<String>>,
    /// When set, requests without this bearer key get `401 Unauthorized`.
    required_key: Option<&'static str>,
}

impl Mock {
    async fn start(delay: Duration) -> Arc<Self> {
        Self::bind(delay, None).await
    }

    async fn start_requiring_key(key: &'static str) -> Arc<Self> {
        Self::bind(Duration::ZERO, Some(key)).await
    }

    async fn bind(delay: Duration, required_key: Option<&'static str>) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock = Arc::new(Self {
            addr: listener.local_addr().unwrap(),
            delay,
            node_calls: AtomicUsize::new(0),
            community_calls: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            prompts: Mutex::new(Vec::new()),
            required_key,
        });
        let served = mock.clone();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                tokio::spawn(served.clone().handle(sock));
            }
        });
        mock
    }

    fn config(&self, concurrency: usize) -> LlmConfig {
        LlmConfig {
            base_url: format!("http://{}/v1", self.addr),
            concurrency,
            ..LlmConfig::default()
        }
    }

    fn nodes(&self) -> usize {
        self.node_calls.load(Ordering::SeqCst)
    }

    async fn handle(self: Arc<Self>, mut sock: TcpStream) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let (body_start, body_len) = loop {
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(0);
                break (i + 4, len);
            }
        };
        while buf.len() < body_start + body_len {
            let n = sock.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let head = String::from_utf8_lossy(&buf[..body_start]).into_owned();
        let body = String::from_utf8_lossy(&buf[body_start..body_start + body_len]).into_owned();
        let authorized = self.required_key.is_none_or(|key| {
            head.lines()
                .any(|l| l.eq_ignore_ascii_case(&format!("authorization: bearer {key}")))
        });
        let (status, reply) = if !authorized {
            (
                "401 Unauthorized",
                r#"{"error":{"message":"Incorrect API key provided"}}"#.to_owned(),
            )
        } else if head.starts_with("GET ") {
            (
                "200 OK",
                r#"{"object":"list","data":[{"id":"mock-model"}]}"#.to_owned(),
            )
        } else {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(now, Ordering::SeqCst);
            let community = body.contains(&COMMUNITY_PROMPT[..30]);
            let counter = if community {
                &self.community_calls
            } else {
                &self.node_calls
            };
            counter.fetch_add(1, Ordering::SeqCst);
            if !community {
                self.prompts.lock().unwrap().push(body.clone());
            }
            tokio::time::sleep(self.delay).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            (
                "200 OK",
                serde_json::json!({"choices": [{"message": {"role": "assistant", "content": format!("\"{ANSWER}\"\n")}}]})
                    .to_string(),
            )
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        );
        let _ = sock.write_all(response.as_bytes()).await;
        let _ = sock.shutdown().await;
    }
}

/// `n` distinct four-line functions calling each other in a ring.
fn write_repo(root: &Path, n: usize) {
    let src: String = (0..n)
        .map(|i| {
            format!(
                "pub fn stage_{i}(x: u32) -> u32 {{\n    let y = x + {i};\n    stage_{}(y)\n}}\n\n",
                (i + 1) % n
            )
        })
        .collect();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), src).unwrap();
}

fn index(root: &Path) -> (CodeGraph, GraphStore) {
    let g = CodeGraph::build(&scan(root).unwrap().files);
    let mut store = GraphStore::open_or_create(&GraphStore::default_path(root)).unwrap();
    store.save_full_graph(&g, root).unwrap();
    (g, store)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_semantic_cache_deduplication() {
    let mock = Mock::start(Duration::ZERO).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_repo(root, 4);
    let (mut g, store) = index(root);

    let first = enrich(&mut g, root, &store, &mock.config(4)).await.unwrap();
    assert_eq!(mock.nodes(), 4);
    assert_eq!((first.cached, first.summarized, first.failed), (0, 4, 0));

    // Change one body, and add a comment above another (its text, so its hash, is unchanged).
    let src = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    let src = src
        .replace("x + 1;", "x * 7;")
        .replace("pub fn stage_2", "// Hot path.\npub fn stage_2");
    fs::write(root.join("src/lib.rs"), src).unwrap();
    // No update_file here: enrich reconciles the graph with the disk itself.

    let second = enrich(&mut g, root, &store, &mock.config(4)).await.unwrap();
    assert_eq!(
        mock.nodes(),
        5,
        "only the edited function goes back to the model"
    );
    assert_eq!((second.cached, second.summarized), (3, 1));

    let summaries = cached_summaries(&g, &store).unwrap();
    assert_eq!(summaries.nodes.len(), 4);
    assert!(
        summaries.nodes.values().all(|s| s == ANSWER),
        "answers are cleaned"
    );
    assert!(!summaries.communities.is_empty());
}

#[tokio::test]
async fn test_graceful_fallback_when_llm_offline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_repo(root, 4);
    let (mut g, store) = index(root);
    let nodes_before = g.graph().node_count();
    let cfg = LlmConfig {
        base_url: "http://127.0.0.1:1/v1".to_owned(),
        ..LlmConfig::default()
    };
    let started = Instant::now();
    let st = enrich(&mut g, root, &store, &cfg).await.unwrap();
    assert!(st.offline);
    assert_eq!(st.summarized + st.failed, 0);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert!(cached_summaries(&g, &store).unwrap().nodes.is_empty());
    let reloaded = store.load_graph().unwrap().unwrap();
    assert_eq!(reloaded.graph().node_count(), nodes_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_concurrency_limit_respected() {
    let mock = Mock::start(Duration::from_millis(60)).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_repo(root, 10);
    let (mut g, store) = index(root);
    let st = enrich(&mut g, root, &store, &mock.config(2)).await.unwrap();
    assert_eq!(st.summarized, 10);
    assert_eq!(mock.nodes(), 10);
    assert_eq!(mock.max_in_flight.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_dsl_with_summaries_respects_token_budget() {
    let mock = Mock::start(Duration::ZERO).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_repo(root, 12);
    let (mut g, store) = index(root);
    enrich(&mut g, root, &store, &mock.config(4)).await.unwrap();
    let summaries = cached_summaries(&g, &store).unwrap();

    for (budget, verbose) in [
        (150, true),
        (300, true),
        (800, true),
        (150, false),
        (800, false),
    ] {
        let r = slice_subgraph(
            &g,
            &SliceQuery {
                seeds: vec!["stage_3".to_owned()],
                token_budget: budget,
                verbose,
                summaries: summaries.clone(),
                ..SliceQuery::default()
            },
        );
        assert!(r.tokens <= budget && count_tokens(&r.dsl) == r.tokens);
        assert!(!r.nodes.is_empty());
        if verbose {
            assert!(
                r.dsl.contains("# NODES (id|kind|comm|loc|sig|sum)"),
                "{}",
                r.dsl
            );
            assert!(r.dsl.contains(&format!("|{ANSWER}\n")));
        } else {
            assert!(r.dsl.contains(&format!(" | {ANSWER}\n")), "{}", r.dsl);
        }
    }
    let plain = slice_subgraph(
        &g,
        &SliceQuery {
            seeds: vec!["stage_3".to_owned()],
            summaries: Summaries::default(),
            ..SliceQuery::default()
        },
    );
    assert!(plain.dsl.contains("# NODES (file, then: id lines sig)\n"));
    assert!(!plain.dsl.contains(ANSWER));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_enrich_reconciles_before_prompt_and_scopes_model_cache() {
    let mock = Mock::start(Duration::ZERO).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_repo(root, 4);
    let (mut g, store) = index(root);
    let model = |name: &str| LlmConfig {
        model: Some(name.to_owned()),
        ..mock.config(4)
    };

    enrich(&mut g, root, &store, &model("model-a"))
        .await
        .unwrap();
    enrich(&mut g, root, &store, &model("model-a"))
        .await
        .unwrap();
    assert_eq!(mock.nodes(), 4, "same model: all cached");
    let second = enrich(&mut g, root, &store, &model("model-b"))
        .await
        .unwrap();
    assert_eq!(mock.nodes(), 8, "a new model gets its own entries");
    assert_eq!(second.cached, 0);

    // Edited on disk only: the stale in-memory graph must not leak into the prompt.
    let src = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    fs::write(root.join("src/lib.rs"), src.replace("x + 2;", "x - 99;")).unwrap();
    enrich(&mut g, root, &store, &model("model-b"))
        .await
        .unwrap();
    assert_eq!(mock.nodes(), 9);
    let last = mock.prompts.lock().unwrap().last().unwrap().clone();
    assert!(
        last.contains("x - 99;") && !last.contains("x + 2;"),
        "{last}"
    );

    let summaries = cached_summaries(&g, &store).unwrap();
    assert_eq!(summaries.nodes.len(), 4, "summaries of the last model");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_rejected_api_key_is_an_error_not_offline() {
    let mock = Mock::start_requiring_key("right-key").await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_repo(root, 4);
    let (mut g, store) = index(root);

    let wrong = LlmConfig {
        api_key: "wrong-key".to_owned(),
        ..mock.config(4)
    };
    let err = enrich(&mut g, root, &store, &wrong)
        .await
        .expect_err("a 401 must not look like an absent server");
    assert!(err.to_string().contains("401"), "{err}");
    assert_eq!(mock.nodes(), 0);

    let right = LlmConfig {
        api_key: "right-key".to_owned(),
        ..mock.config(4)
    };
    let st = enrich(&mut g, root, &store, &right).await.unwrap();
    assert!(!st.offline);
    assert_eq!(st.summarized, 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_prompts_run_in_chunks_without_losing_results() {
    // More nodes than one prompt chunk, so the second chunk is built after the first is written.
    let mock = Mock::start(Duration::ZERO).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_repo(root, 300);
    let (mut g, store) = index(root);

    let st = enrich(&mut g, root, &store, &mock.config(4)).await.unwrap();
    assert_eq!((st.cached, st.summarized, st.failed), (0, 300, 0));
    assert_eq!(mock.nodes(), 300);
    assert_eq!(cached_summaries(&g, &store).unwrap().nodes.len(), 300);
}
