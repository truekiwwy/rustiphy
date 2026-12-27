//! The whole server over real HTTP, with real git repositories.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Form, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::{Client, Response, StatusCode, Url};
use rustiphy_core::workspace::FILE_NAME;
use rustiphy_server::Server;
use rustiphy_server::config::{
    BillingConfig, BillingMode, Config, DomainRule, OidcConfig, Products, Secret, Secrets,
};
use rustiphy_server::plan::Edition;
use rustiphy_server::tenant::Role;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const OPERATOR: &str = "operator-token-operator-token-operator";
const BILLING: &str = "billing-secret-billing-secret-billing";

fn hmac_hex(key: &str, body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    let bytes = mac.finalize().into_bytes();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A git repository on `main`, used as a remote.
struct Origin(PathBuf);

impl Origin {
    fn new(dir: &Path, name: &str, files: &[(&str, &str)]) -> Self {
        let origin = Self(dir.join("origins").join(name));
        std::fs::create_dir_all(&origin.0).unwrap();
        origin.git(&["init", "-q", "-b", "main"]);
        origin.push(files);
        origin
    }

    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(&self.0)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn push(&self, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", "change"]);
    }

    fn url(&self) -> String {
        Url::from_file_path(&self.0).unwrap().into()
    }
}

struct Test {
    server: Option<Server>,
    base: String,
    http: Client,
    config: Config,
    dir: tempfile::TempDir,
}

/// Someone signed in to the admin pages.
struct Session {
    cookie: String,
    csrf: String,
}

fn between<'a>(text: &'a str, from: &str, to: &str) -> &'a str {
    let start = text
        .find(from)
        .unwrap_or_else(|| panic!("{from} in {text}"))
        + from.len();
    &text[start..start + text[start..].find(to).unwrap()]
}

impl Test {
    async fn start(change: impl FnOnce(&mut Config)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            port: 0,
            data_dir: dir.path().join("data"),
            allow_local_remotes: true,
            sync_debounce_ms: 100,
            requests_per_minute_per_ip: 100_000,
            requests_per_minute_per_key: 100_000,
            auth_failures_per_minute_per_ip: 1000,
            secrets: Secrets {
                master_key: Secret::new("m".repeat(40)),
                admin_token: Secret::new(OPERATOR.to_owned()),
            },
            ..Config::default()
        };
        change(&mut config);
        let server = Server::start(config.clone()).await.unwrap();
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        Self {
            base: format!("http://{}", server.addr),
            server: Some(server),
            http,
            config,
            dir,
        }
    }

    async fn restart(&mut self) {
        self.server.take().unwrap().stop().await;
        let server = Server::start(self.config.clone()).await.unwrap();
        self.base = format!("http://{}", server.addr);
        self.server = Some(server);
    }

    async fn sign_in(&self, token: &str) -> Session {
        let r = self
            .http
            .post(format!("{}/admin/login", self.base))
            .form(&[("token", token)])
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        self.session(&r).await
    }

    async fn session(&self, r: &Response) -> Session {
        let set = r.headers()["set-cookie"].to_str().unwrap();
        assert!(set.contains("HttpOnly") && set.contains("SameSite=Lax") && set.contains("Secure"));
        let paths: Vec<&str> = r
            .headers()
            .get_all("set-cookie")
            .iter()
            .map(|c| between(c.to_str().unwrap(), "Path=", ";"))
            .filter(|path| *path != "/auth")
            .collect();
        assert_eq!(paths, ["/admin", "/api/billing/checkout"]);
        let cookie = set.split(';').next().unwrap().to_owned();
        let mut session = Session {
            cookie,
            csrf: String::new(),
        };
        let mut page = self.page(&session, "/admin").await;
        if let Some(to) = page.headers().get("location") {
            let to = to.to_str().unwrap().to_owned();
            page = self.page(&session, &to).await;
        }
        assert_eq!(page.status(), StatusCode::OK);
        let html = page.text().await.unwrap();
        session.csrf = between(&html, "name=\"csrf\" value=\"", "\"").to_owned();
        session
    }

    async fn page(&self, s: &Session, path: &str) -> Response {
        let url = format!("{}{path}", self.base);
        let request = self.http.get(url).header("cookie", &s.cookie);
        request.send().await.unwrap()
    }

    async fn html(&self, s: &Session, org: &str) -> String {
        let page = self.page(s, &format!("/admin/orgs/{org}")).await;
        page.text().await.unwrap()
    }

    async fn submit(
        &self,
        s: &Session,
        path: &str,
        fields: &[(&str, &str)],
    ) -> (StatusCode, String) {
        let mut form = vec![("csrf", s.csrf.as_str())];
        form.extend(fields);
        let r = self
            .http
            .post(format!("{}{path}", self.base))
            .header("cookie", &s.cookie)
            .form(&form)
            .send()
            .await
            .unwrap();
        (r.status(), r.text().await.unwrap())
    }

    /// Performs an action, then follows the redirect as a browser does.
    async fn act(&self, s: &Session, org: &str, action: &str, fields: &[(&str, &str)]) -> String {
        let path = format!("/admin/orgs/{org}/{action}");
        let (status, html) = self.submit(s, &path, fields).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{action}: {html}");
        self.html(s, org).await
    }

    /// An organization with a `main` workspace holding `repos`, all synced.
    async fn org(&self, op: &Session, name: &str, plan: &str, repos: &[(&str, &Origin)]) {
        let owner = format!("owner@{name}.test");
        let fields = [("name", name), ("owner", owner.as_str()), ("plan", plan)];
        let (status, html) = self.submit(op, "/admin/orgs", &fields).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{html}");
        self.act(op, name, "add-workspace", &[("workspace", "main")])
            .await;
        for (repo, origin) in repos {
            let url = origin.url();
            let fields = [("workspace", "main"), ("repo", repo), ("remote", &url)];
            self.act(op, name, "add-repo", &fields).await;
        }
    }

    async fn key(&self, s: &Session, org: &str, fields: &[(&str, &str)]) -> String {
        let mut all = vec![("name", "test")];
        all.extend(fields);
        let html = self.act(s, org, "create-key", &all).await;
        format!("rsk_{}", between(&html, "<code>rsk_", "</code>"))
    }

    async fn status(&self, key: &str) -> Value {
        let url = format!("{}/api/status", self.base);
        let r = self.http.get(url).bearer_auth(key).send().await.unwrap();
        r.json().await.unwrap()
    }

    /// Waits until every repository `key` sees finished `runs` syncs, all successful.
    async fn synced(&self, key: &str, runs: u64) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let status = self.status(key).await;
            let repos: Vec<&Value> = status["workspaces"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|w| w["repos"].as_array().unwrap())
                .collect();
            assert!(
                repos.iter().all(|r| r["sync"]["status"] != "failed"),
                "{status}"
            );
            let done = |r: &&Value| r["sync"]["status"] == "ok" && r["sync"]["runs"] == runs;
            if !repos.is_empty() && repos.iter().all(done) {
                return;
            }
            assert!(Instant::now() < deadline, "{status}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn rpc(&self, key: &str, path: &str, method: &str, params: Value) -> Response {
        self.http
            .post(format!("{}{path}", self.base))
            .bearer_auth(key)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
            .send()
            .await
            .unwrap()
    }

    /// Whether the tool refused, and all it answered.
    async fn tool(&self, key: &str, name: &str, arguments: Value) -> (bool, String) {
        let params = json!({"name": name, "arguments": arguments});
        let r = self.rpc(key, "/mcp", "tools/call", params).await;
        assert_eq!(r.status(), StatusCode::OK);
        let r: Value = r.json().await.unwrap();
        let texts: Vec<&str> = r["result"]["content"]
            .as_array()
            .unwrap_or_else(|| panic!("{r}"))
            .iter()
            .filter_map(|c| c["text"].as_str())
            .collect();
        (r["result"]["isError"] == true, texts.join("\n"))
    }

    async fn stop(mut self) {
        self.server.take().unwrap().stop().await;
    }
}

const API: &[(&str, &str)] = &[
    (
        "src/lib.rs",
        "pub fn charge_card(amount: u32) -> u32 {\n    apply_fee(amount)\n}\n\npub fn apply_fee(amount: u32) -> u32 {\n    amount + 7\n}\n",
    ),
    ("README", "x"),
];
const VAULT: &[(&str, &str)] = &[(
    "src/lib.rs",
    "pub fn open_vault() -> &'static str {\n    \"vault-combination\"\n}\n",
)];

#[tokio::test(flavor = "multi_thread")]
async fn mcp_over_http_shows_a_key_its_repositories_only() {
    let t = Test::start(|_| {}).await;
    let api = Origin::new(t.dir.path(), "api", API);
    let vault = Origin::new(t.dir.path(), "vault", VAULT);
    let other = Origin::new(
        t.dir.path(),
        "other",
        &[("a.py", "def globex_only():\n    return 1\n")],
    );
    let op = t.sign_in(OPERATOR).await;
    t.org(&op, "acme", "pro", &[("api", &api), ("vault", &vault)])
        .await;
    t.org(&op, "globex", "pro", &[("api", &other)]).await;
    let all = t.key(&op, "acme", &[("read", "on")]).await;
    let globex = t.key(&op, "globex", &[("read", "on")]).await;
    let scope = [("read", "on"), ("workspace", "main"), ("repos", "api")];
    let scoped = t.key(&op, "acme", &scope).await;
    let sync_only = t.key(&op, "acme", &[("sync", "on")]).await;
    t.synced(&all, 1).await;
    t.synced(&globex, 1).await;

    // The protocol, from the handshake to the source of a symbol.
    let hello = json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}});
    let r = t.rpc(&all, "/mcp", "initialize", hello).await;
    let r: Value = r.json().await.unwrap();
    assert_eq!(r["result"]["serverInfo"]["name"], "rustiphy", "{r}");
    let r = t.rpc(&all, "/mcp/main", "tools/list", json!({})).await;
    let r: Value = r.json().await.unwrap();
    assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 9, "{r}");
    let (_, source) = t
        .tool(&all, "get_symbol_source", json!({"symbol": "charge_card"}))
        .await;
    assert!(source.contains("apply_fee(amount)"), "{source}");
    assert!(source.contains("api:src/lib.rs:1-3"), "{source}");
    let vault_id = "vault:src/lib.rs::open_vault";
    let (_, source) = t
        .tool(&all, "get_symbol_source", json!({"symbol": vault_id}))
        .await;
    assert!(source.contains("vault-combination"), "{source}");

    // Neither the scoped key nor the other organization can tell that the vault exists.
    for key in [&scoped, &globex] {
        for (tool, arguments) in [
            ("get_symbol_source", json!({"symbol": vault_id})),
            ("get_symbol_source", json!({"symbol": "open_vault"})),
            ("get_file_skeleton", json!({"file": "vault:src/lib.rs"})),
            ("get_context_slice", json!({"symbols": ["open_vault"]})),
            ("find_callers", json!({"symbol": vault_id})),
            ("search_symbols", json!({"query": "open"})),
            ("get_architecture_map", json!({})),
            (
                "read_slice",
                json!({"file": "vault:src/lib.rs", "start": 1, "end": 9}),
            ),
            (
                "search_code",
                json!({"query": "open_vault", "repo": "vault"}),
            ),
            ("search_code", json!({"query": "combination"})),
            ("list_files", json!({})),
        ] {
            let (refused, text) = t.tool(key, tool, arguments.clone()).await;
            assert!(
                !text.contains("combination") && !text.contains("fn open"),
                "{text}"
            );
            // A search across the visible repositories succeeds and finds nothing.
            let finds_nothing =
                tool == "search_symbols" || arguments == json!({"query": "combination"});
            if arguments != json!({}) && !finds_nothing {
                assert!(refused, "{tool} {arguments}: {text}");
            } else {
                assert!(!text.contains("vault"), "{text}");
            }
        }
        assert!(!t.status(key).await.to_string().contains("vault"));
    }
    let (refused, _) = t
        .tool(&all, "get_symbol_source", json!({"symbol": "globex_only"}))
        .await;
    assert!(refused);
    let (_, found) = t
        .tool(
            &scoped,
            "get_file_skeleton",
            json!({"file": "api:src/lib.rs"}),
        )
        .await;
    assert!(found.contains("charge_card"), "{found}");

    // Paths stay inside their repository.
    let secret = t.config.data_dir.join("server.redb");
    for file in [
        "api:../vault/src/lib.rs",
        "api:../../../../server.redb",
        "api:src/../../vault/src/lib.rs",
        "../vault/src/lib.rs",
        &format!("api:{}", secret.display()),
        "api:.git/config",
    ] {
        let (refused, text) = t
            .tool(&scoped, "get_file_skeleton", json!({"file": file}))
            .await;
        assert!(refused && !text.contains("combination"), "{file}: {text}");
        let range = json!({"file": file, "start": 1, "end": 9});
        let (refused, text) = t.tool(&scoped, "read_slice", range).await;
        assert!(refused && !text.contains("combination"), "{file}: {text}");
    }
    let (_, found) = t
        .tool(&scoped, "search_code", json!({"query": "apply_fee\\("}))
        .await;
    assert!(found.contains("api:src/lib.rs:"), "{found}");
    for path in ["/mcp/..%2Fglobex", "/mcp/missing"] {
        let r = t.rpc(&all, path, "tools/list", json!({})).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{path}");
    }

    // Permissions do not imply one another.
    let r = t.rpc(&sync_only, "/mcp", "tools/list", json!({})).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let sync = |key: String, repo: &'static str| {
        let url = format!("{}/api/sync/main/{repo}", t.base);
        let request = t.http.post(url).bearer_auth(key);
        async move { request.send().await.unwrap().status() }
    };
    assert_eq!(sync(all.clone(), "api").await, StatusCode::FORBIDDEN);
    assert_eq!(sync(sync_only.clone(), "nope").await, StatusCode::NOT_FOUND);
    assert_eq!(sync(sync_only.clone(), "api").await, StatusCode::ACCEPTED);

    // No key, a wrong one, then a revoked one.
    for key in ["", "rsk_0_0", &format!("{all}0")] {
        let r = t.rpc(key, "/mcp", "tools/list", json!({})).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(r.headers()["www-authenticate"], "Bearer");
    }
    let id = all.split('_').nth(1).unwrap();
    t.act(&op, "acme", "revoke-key", &[("id", id)]).await;
    let r = t.rpc(&all, "/mcp", "tools/list", json!({})).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // Counted for the organization that asked.
    let html = t.html(&op, "acme").await;
    let calls: u64 = between(&html, "MCP calls</span><b>", "</b>")
        .parse()
        .unwrap();
    assert!(calls >= 10, "{calls}");
    assert!(html.contains("tokens saved"));
    t.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn signed_pushes_sync_once_per_burst() {
    let mut t = Test::start(|c| {
        c.sync_debounce_ms = 400;
        // Every sync compacts: it must not disturb the ones after it.
        c.compact_every = 1;
    })
    .await;
    let api = Origin::new(t.dir.path(), "api", API);
    let op = t.sign_in(OPERATOR).await;
    t.org(&op, "acme", "pro", &[("api", &api)]).await;
    t.org(&op, "globex", "pro", &[]).await;
    let key = t.key(&op, "acme", &[("read", "on")]).await;
    t.synced(&key, 1).await;

    let hook = |html: &str| {
        let url = between(html, "<code>http://localhost:7850", "</code>").to_owned();
        let rest = html.split("shown once</p>").nth(1).unwrap();
        (url, between(rest, "<code>", "</code>").to_owned())
    };
    let (github, secret) = hook(
        &t.act(&op, "acme", "add-webhook", &[("host", "github")])
            .await,
    );
    let (gitlab, token) = hook(
        &t.act(&op, "acme", "add-webhook", &[("host", "gitlab")])
            .await,
    );
    let (foreign, foreign_secret) = hook(
        &t.act(&op, "globex", "add-webhook", &[("host", "github")])
            .await,
    );

    api.push(&[("src/new.rs", "pub fn pushed_later() {}\n")]);
    let body =
        json!({"ref": "refs/heads/main", "after": "1", "repository": {"clone_url": api.url()}});
    let body = body.to_string();
    let send = |base: &str, path: &str, headers: &[(&str, &str)], body: &str| {
        let mut request = t.http.post(format!("{base}{path}")).body(body.to_owned());
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        async move {
            let r = request.send().await.unwrap();
            (r.status(), r.text().await.unwrap())
        }
    };
    let signature = format!("sha256={}", hmac_hex(&secret, &body));
    let signed = [
        ("x-github-event", "push"),
        ("x-hub-signature-256", signature.as_str()),
    ];
    for _ in 0..5 {
        let (status, answer) = send(&t.base, &github, &signed, &body).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(answer.contains("main/api"), "{answer}");
    }
    t.synced(&key, 2).await;
    let (_, found) = t
        .tool(&key, "get_symbol_source", json!({"symbol": "pushed_later"}))
        .await;
    assert!(found.contains("pub fn pushed_later"), "{found}");

    // Wrong signature, changed body, no signature, unknown sender, other host's route.
    let wrong = [
        ("x-github-event", "push"),
        ("x-hub-signature-256", "sha256=00"),
    ];
    let changed = body.replace("main", "main2");
    let gitlab_route = github.replace("github", "gitlab");
    for (path, headers, body) in [
        (github.as_str(), &wrong[..], body.as_str()),
        (&github, &signed[..], &changed),
        (&github, &signed[..1], &body),
        ("/webhooks/github?id=0", &signed[..], &body),
        ("/webhooks/github", &signed[..], &body),
        (&gitlab_route, &signed[..], &body),
        (
            &gitlab,
            &[("x-gitlab-event", "Push Hook"), ("x-gitlab-token", "no")][..],
            &body,
        ),
    ] {
        let (status, _) = send(&t.base, path, headers, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} {headers:?}");
    }

    // A valid sender of another organization cannot name this repository.
    let signature = format!("sha256={}", hmac_hex(&foreign_secret, &body));
    let headers = [
        ("x-github-event", "push"),
        ("x-hub-signature-256", signature.as_str()),
    ];
    let (status, answer) = send(&t.base, &foreign, &headers, &body).await;
    assert_eq!(
        (status, answer.contains("api")),
        (StatusCode::ACCEPTED, false)
    );

    // GitLab, on another branch, then on the right one.
    let headers = [
        ("x-gitlab-event", "Push Hook"),
        ("x-gitlab-token", token.as_str()),
    ];
    for (branch, queued) in [("dev", false), ("main", true)] {
        let body = json!({"ref": format!("refs/heads/{branch}"), "after": "1", "project": {"git_http_url": api.url()}});
        let (status, answer) = send(&t.base, &gitlab, &headers, &body.to_string()).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(answer.contains("main/api"), queued, "{answer}");
    }
    t.synced(&key, 3).await;

    // A stop leaves nothing behind that a start does not find again.
    t.restart().await;
    let (_, found) = t
        .tool(&key, "get_symbol_source", json!({"symbol": "pushed_later"}))
        .await;
    assert!(found.contains("pub fn pushed_later"), "{found}");
    let ws = t.config.data_dir.join("orgs/acme/main");
    assert!(ws.join(".rustiphy-workspace/links.redb").is_file());
    assert!(ws.join("api/.rustiphy/index.redb").is_file());

    // Accounts restored without the clones: one sync per repository repairs them.
    let op = t.sign_in(OPERATOR).await;
    let url = api.url();
    let second = [
        ("workspace", "main"),
        ("repo", "copy"),
        ("remote", url.as_str()),
    ];
    t.act(&op, "acme", "add-repo", &second).await;
    let deadline = Instant::now() + Duration::from_secs(60);
    while t.status(&key).await.to_string().matches("\"ok\"").count() < 2 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    t.server.take().unwrap().stop().await;
    std::fs::remove_dir_all(t.config.data_dir.join("orgs")).unwrap();
    let server = Server::start(t.config.clone()).await.unwrap();
    t.base = format!("http://{}", server.addr);
    t.server = Some(server);
    let r = t.rpc(&key, "/mcp", "tools/list", json!({})).await;
    assert_eq!(r.status(), StatusCode::CONFLICT);
    let op = t.sign_in(OPERATOR).await;
    t.act(
        &op,
        "acme",
        "sync",
        &[("workspace", "main"), ("repo", "api")],
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let r = t.rpc(&key, "/mcp", "tools/list", json!({})).await;
        if r.status() == StatusCode::OK {
            break;
        }
        assert!(Instant::now() < deadline, "{}", t.status(&key).await);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!t.status(&key).await.to_string().contains("failed"));
    t.stop().await;
}

/// `kb` kilobytes that do not compress, different for each `seed`.
fn noise(seed: &str, kb: usize) -> String {
    let digest = |n: usize| Sha256::digest(format!("{seed}{n}"));
    let bytes: Vec<u8> = (0..kb * 24).flat_map(digest).collect();
    STANDARD.encode(bytes)
}

#[tokio::test(flavor = "multi_thread")]
async fn repositories_stay_under_the_size_limit() {
    let t = Test::start(|c| c.max_repo_mb = 4).await;
    let api = Origin::new(t.dir.path(), "api", API);
    api.push(&[("big.bin", &noise("first", 6000))]);
    let op = t.sign_in(OPERATOR).await;
    t.org(&op, "acme", "pro", &[("api", &api)]).await;
    let key = t.key(&op, "acme", &[("read", "on")]).await;
    let clone = t.config.data_dir.join("orgs/acme/main/api");
    // The state of the repository once `runs` syncs have ended.
    let ended = async |runs: u64| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let status = t.status(&key).await;
            let sync = status["workspaces"][0]["repos"][0]["sync"].clone();
            if sync["runs"] == runs && (sync["status"] == "ok" || sync["status"] == "failed") {
                return sync;
            }
            assert!(Instant::now() < deadline, "{status}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let sync = [("workspace", "main"), ("repo", "api")];

    // A first clone that does not fit leaves nothing behind.
    let state = ended(1).await;
    assert!(
        state["detail"].as_str().unwrap().contains("4 MB"),
        "{state}"
    );
    assert!(!clone.exists());

    // The history alone would pass the limit after a few of these.
    for n in 2..8 {
        api.push(&[("big.bin", &noise(&n.to_string(), 700))]);
        t.act(&op, "acme", "sync", &sync).await;
        let state = ended(n).await;
        assert_eq!(state["status"], "ok", "{state}");
    }

    let locks = ["index.lock", "shallow.lock", "refs/rustiphy/head.lock"];
    // One that no longer fits keeps the previous files and their index.
    let before = std::fs::read(clone.join("big.bin")).unwrap();
    // Small once compressed: only the checkout passes the limit.
    let zeros = "0".repeat(8 << 20);
    for (n, text) in [(8, noise("last", 6000)), (9, zeros)] {
        api.push(&[
            ("big.bin", &text),
            ("src/late.rs", "pub fn too_late() {}\n"),
        ]);
        t.act(&op, "acme", "sync", &sync).await;
        let state = ended(n).await;
        assert!(
            state["detail"].as_str().unwrap().contains("4 MB"),
            "{state}"
        );
        for lock in locks {
            assert!(
                !clone.join(".git").join(lock).exists(),
                "{lock} left behind"
            );
        }
        assert_eq!(std::fs::read(clone.join("big.bin")).unwrap(), before);
        assert!(!clone.join("src/late.rs").exists());
        let (_, found) = t
            .tool(&key, "get_symbol_source", json!({"symbol": "apply_fee"}))
            .await;
        assert!(found.contains("amount + 7"), "{found}");
        // The operator reads the error next to the commit still served.
        let commit = state["commit"].as_str().unwrap();
        let html = t.page(&op, "/admin/orgs/acme").await.text().await.unwrap();
        let shown = format!("(queries still use {})", &commit[..12]);
        assert!(html.contains(&shown), "{html}");
    }

    // Back to a reasonable size, it syncs again.
    api.push(&[("big.bin", "small")]);
    t.act(&op, "acme", "sync", &sync).await;
    let state = ended(10).await;
    assert_eq!(state["status"], "ok", "{state}");
    assert!(clone.join("src/late.rs").exists());
    t.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_index_keeps_the_previous_commit_in_service() {
    let t = Test::start(|_| {}).await;
    let api = Origin::new(t.dir.path(), "api", API);
    let op = t.sign_in(OPERATOR).await;
    t.org(&op, "acme", "pro", &[("api", &api)]).await;
    let key = t.key(&op, "acme", &[("read", "on")]).await;
    t.synced(&key, 1).await;
    let sync = [("workspace", "main"), ("repo", "api")];
    let clone = t.config.data_dir.join("orgs/acme/main/api");
    let ws_dir = t.config.data_dir.join("orgs/acme/main");
    let before = t.status(&key).await["workspaces"][0]["repos"][0]["sync"]["commit"].clone();

    // apply_fee is at lines 5-7 of the served commit.
    let (refused, found) = t
        .tool(&key, "get_symbol_source", json!({"symbol": "apply_fee"}))
        .await;
    assert!(!refused, "{found}");
    assert!(found.contains("api:src/lib.rs:5-7"), "{found}");
    assert!(found.contains("amount + 7"), "{found}");

    // The next commit moves apply_fee down two lines, and the index cannot be
    // written: a directory where the workspace file goes makes the write fail.
    let moved = format!("// moved\n// twice\n{}", API[0].1);
    api.push(&[("src/lib.rs", &moved)]);
    std::fs::remove_file(ws_dir.join(FILE_NAME)).unwrap();
    std::fs::create_dir(ws_dir.join(FILE_NAME)).unwrap();
    t.act(&op, "acme", "sync", &sync).await;
    let deadline = Instant::now() + Duration::from_secs(60);
    let state = loop {
        let status = t.status(&key).await;
        let state = status["workspaces"][0]["repos"][0]["sync"].clone();
        if state["runs"] == 2_u64 && state["status"] == "failed" {
            break state;
        }
        assert!(Instant::now() < deadline, "{status}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(state["commit"], before, "{state}");
    assert!(
        state["detail"].as_str().is_some_and(|d| !d.is_empty()),
        "{state}"
    );

    // The files are back at the served commit, and so is the answer.
    let source = std::fs::read_to_string(clone.join("src/lib.rs")).unwrap();
    assert_eq!(source, API[0].1);
    let (refused, found) = t
        .tool(&key, "get_symbol_source", json!({"symbol": "apply_fee"}))
        .await;
    assert!(!refused, "{found}");
    assert!(found.contains("api:src/lib.rs:5-7"), "{found}");
    assert!(found.contains("amount + 7"), "{found}");

    // Once the index can be written, the next sync serves the new commit.
    std::fs::remove_dir(ws_dir.join(FILE_NAME)).unwrap();
    t.act(&op, "acme", "sync", &sync).await;
    t.synced(&key, 3).await;
    assert_ne!(
        t.status(&key).await["workspaces"][0]["repos"][0]["sync"]["commit"],
        before
    );
    let (refused, found) = t
        .tool(&key, "get_symbol_source", json!({"symbol": "apply_fee"}))
        .await;
    assert!(!refused, "{found}");
    assert!(found.contains("api:src/lib.rs:7-9"), "{found}");
    t.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hostile_repository_reads_nothing_outside_itself() {
    let t = Test::start(|_| {}).await;
    let vault = Origin::new(t.dir.path(), "vault", VAULT);
    let evil = Origin::new(t.dir.path(), "evil", API);
    // Links written straight in the index: Windows may not allow real ones.
    for (link, to) in [
        ("src/leak.rs", "../../vault/src/lib.rs"),
        ("rustiphy.toml", "../vault/src/lib.rs"),
        ("up", ".."),
    ] {
        let file = evil.0.join("target-of-link");
        std::fs::write(&file, to).unwrap();
        let blob = evil.git(&["hash-object", "-w", "target-of-link"]);
        std::fs::remove_file(file).unwrap();
        let entry = format!("120000,{blob},{link}");
        evil.git(&["update-index", "--add", "--cacheinfo", &entry]);
    }
    evil.git(&["commit", "-q", "-m", "links"]);
    let op = t.sign_in(OPERATOR).await;
    t.org(&op, "acme", "pro", &[("vault", &vault)]).await;
    let owner = t.key(&op, "acme", &[("read", "on")]).await;
    t.synced(&owner, 1).await;
    let url = evil.url();
    let fields = [
        ("workspace", "main"),
        ("repo", "evil"),
        ("remote", url.as_str()),
    ];
    t.act(&op, "acme", "add-repo", &fields).await;
    let scope = [("read", "on"), ("workspace", "main"), ("repos", "evil")];
    let key = t.key(&op, "acme", &scope).await;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let status = t.status(&key).await.to_string();
        assert!(!status.contains("combination"), "{status}");
        assert!(!status.contains("internal"), "{status}");
        if status.contains("\"ok\"") || status.contains("\"failed\"") {
            break;
        }
        assert!(Instant::now() < deadline, "{status}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for file in ["evil:src/leak.rs", "evil:up/vault/src/lib.rs"] {
        let r = t
            .rpc(
                &key,
                "/mcp",
                "tools/call",
                json!({"name": "get_file_skeleton", "arguments": {"file": file}}),
            )
            .await;
        let text = r.text().await.unwrap();
        assert!(!text.contains("open_vault"), "{file}: {text}");
    }
    t.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn quotas_and_plans_answer_with_clear_errors() {
    let mut t = Test::start(|_| {}).await;
    let op = t.sign_in(OPERATOR).await;
    t.org(&op, "solo", "free", &[]).await;
    t.org(&op, "acme", "pro", &[]).await;

    let api = Origin::new(t.dir.path(), "api", API);
    let url = api.url();
    let add = |repo| {
        [
            ("workspace", "main"),
            ("repo", repo),
            ("remote", url.as_str()),
        ]
    };
    t.act(&op, "solo", "add-repo", &add("one")).await;
    let (status, html) = t
        .submit(&op, "/admin/orgs/solo/add-repo", &add("two"))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(html.contains("1/1 repositories on the free plan"), "{html}");
    let fields = [("name", "k"), ("read", "on")];
    let (status, html) = t.submit(&op, "/admin/orgs/solo/create-key", &fields).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(html.contains("0/0 active API keys"), "{html}");
    let sync = [("workspace", "main"), ("repo", "one")];
    let (status, html) = t.submit(&op, "/admin/orgs/solo/sync", &sync).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(html.contains("free plan runs locally"), "{html}");

    // The tenth key fits, the eleventh does not, and the page says so.
    let mut last = String::new();
    for _ in 0..10 {
        last = t.key(&op, "acme", &[("read", "on")]).await;
    }
    let (status, _) = t.submit(&op, "/admin/orgs/acme/create-key", &fields).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(t.html(&op, "acme").await.contains("<b>10 / 10</b>"));

    // A downgrade closes the hosted service for keys that still exist.
    t.act(&op, "acme", "set-plan", &[("plan", "free")]).await;
    let r = t.rpc(&last, "/mcp", "tools/list", json!({})).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"]["code"], "plan_required");

    // The private edition lifts everything.
    t.config.edition = Edition::SelfHostedUnlimited;
    t.restart().await;
    let op = t.sign_in(OPERATOR).await;
    t.act(&op, "solo", "add-repo", &add("two")).await;
    let key = t.key(&op, "solo", &[("read", "on")]).await;
    t.act(&op, "solo", "sync", &sync).await;
    t.synced(&key, 1).await;
    t.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn admin_pages_need_a_session_a_role_and_a_csrf_token() {
    let t = Test::start(|_| {}).await;
    let op = t.sign_in(OPERATOR).await;
    t.org(&op, "acme", "pro", &[]).await;
    t.org(&op, "globex", "pro", &[]).await;

    let nobody = Session {
        cookie: "rustiphy_session=0".to_owned(),
        csrf: op.csrf.clone(),
    };
    let r = t.page(&nobody, "/admin/").await;
    assert_eq!(r.status(), StatusCode::PERMANENT_REDIRECT);
    assert_eq!(r.headers()["location"], "/admin");
    for path in ["/admin", "/admin/orgs/acme"] {
        let r = t.page(&nobody, path).await;
        assert_eq!(r.headers()["location"], "/admin/login");
    }
    let (status, _) = t.submit(&nobody, "/admin/orgs", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let forged = Session {
        cookie: op.cookie.clone(),
        csrf: "0".to_owned(),
    };
    let ws = [("workspace", "forged")];
    let (status, _) = t
        .submit(&forged, "/admin/orgs/acme/add-workspace", &ws)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!t.html(&op, "acme").await.contains("forged"));

    // A read key does not sign in; an admin key enters its organization only.
    let read = t.key(&op, "acme", &[("read", "on")]).await;
    let login = |token: String, site: &'static str| {
        let request = t
            .http
            .post(format!("{}/admin/login", t.base))
            .header("sec-fetch-site", site)
            .form(&[("token", token)]);
        async move { request.send().await.unwrap().status() }
    };
    assert_eq!(login(read, "same-origin").await, StatusCode::FORBIDDEN);
    assert_eq!(
        login("x".to_owned(), "none").await,
        StatusCode::UNAUTHORIZED
    );
    let cross = login(OPERATOR.to_owned(), "cross-site").await;
    assert_eq!(cross, StatusCode::FORBIDDEN);
    let admin = t.key(&op, "acme", &[("admin", "on")]).await;
    let session = t.sign_in(&admin).await;
    let r = t.page(&session, "/admin/orgs/globex").await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    for (path, fields) in [
        ("/admin/orgs/globex/add-workspace", vec![("workspace", "x")]),
        ("/admin/orgs/acme/set-plan", vec![("plan", "team")]),
        ("/admin/orgs", vec![("name", "x")]),
        (
            "/admin/orgs/acme/set-member",
            vec![("email", "me@acme.test"), ("role", "owner")],
        ),
    ] {
        let (status, _) = t.submit(&session, path, &fields).await;
        assert!(status.is_client_error(), "{path}: {status}");
    }

    // What users type is text, never markup.
    let name = "<script>alert(1)</script>";
    t.act(
        &session,
        "acme",
        "create-key",
        &[("name", name), ("read", "on")],
    )
    .await;
    let page = t.page(&session, "/admin/orgs/acme").await;
    let csp = page.headers()["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("default-src 'none'"));
    let html = page.text().await.unwrap();
    assert!(!html.contains("<script>") && html.contains("&lt;script&gt;"));

    // Revoking the key ends the session it opened.
    let id = admin.split('_').nth(1).unwrap();
    t.act(&op, "acme", "revoke-key", &[("id", id)]).await;
    let r = t.page(&session, "/admin/orgs/acme").await;
    assert_eq!(r.headers()["location"], "/admin/login");
    t.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn new_secrets_are_shown_once_after_a_redirect() {
    let t = Test::start(|_| {}).await;
    let op = t.sign_in(OPERATOR).await;
    let other = t.sign_in(OPERATOR).await;
    t.org(&op, "acme", "pro", &[]).await;
    t.org(&op, "globex", "pro", &[]).await;

    let key = t.key(&op, "acme", &[("read", "on")]).await;
    let id = key.split('_').nth(1).unwrap();
    let shown = |html: &str| html.contains("class=\"secret\"");
    for (action, fields) in [
        ("create-key", vec![("name", "k"), ("read", "on")]),
        ("rotate-key", vec![("id", id)]),
        ("add-webhook", vec![("host", "github")]),
    ] {
        let mut form = vec![("csrf", op.csrf.as_str())];
        form.extend(fields);
        let r = t
            .http
            .post(format!("{}/admin/orgs/acme/{action}", t.base))
            .header("cookie", &op.cookie)
            .form(&form)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SEE_OTHER, "{action}");
        assert_eq!(r.headers()["location"], "/admin/orgs/acme");
        assert_eq!(r.text().await.unwrap(), "");
        // Neither another session nor the page of another organization shows it.
        assert!(!shown(&t.html(&other, "acme").await), "{action}");
        assert!(!shown(&t.html(&op, "globex").await), "{action}");
        assert!(shown(&t.html(&op, "acme").await), "{action}");
        assert!(!shown(&t.html(&op, "acme").await), "{action}");
    }
    let html = t.html(&op, "acme").await;
    assert_eq!(html.matches("/webhooks/github?id=").count(), 1);
    assert!(html.contains("<b>1 / 10</b>"), "{html}");

    // After a downgrade the plan allows no webhook, and one is still there.
    let html = t.act(&op, "acme", "set-plan", &[("plan", "free")]).await;
    let gauge = between(&html, "<span>webhook integrations</span>", "</div>");
    assert!(gauge.contains("<b class=\"failed\">1 / 0</b>"), "{gauge}");
    assert!(
        gauge.contains("max=\"1\"") && gauge.contains("optimum=\"0\" value=\"1\""),
        "{gauge}"
    );
    let within = between(&html, "<span>workspaces</span>", "</div>");
    assert!(within.contains("<b>1 / 1</b>"), "{within}");
    t.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn billing_events_are_signed_applied_once_and_suspend_cleanly() {
    let t = Test::start(|c| {
        c.billing = Some(BillingConfig {
            provider: "mock".to_owned(),
            mode: BillingMode::Sandbox,
            webhook_secret_env: String::new(),
            webhook_secret: Secret::new(BILLING.to_owned()),
            products: Products::default(),
            access_token: Secret::default(),
            api_url: None,
        });
    })
    .await;
    let api = Origin::new(t.dir.path(), "api", API);
    let op = t.sign_in(OPERATOR).await;
    t.org(&op, "acme", "pro", &[("api", &api)]).await;
    let key = t.key(&op, "acme", &[("read", "on")]).await;
    t.synced(&key, 1).await;
    let send = |event: Value, secret: &'static str| {
        let body = event.to_string();
        let request = t
            .http
            .post(format!("{}/webhooks/billing/mock", t.base))
            .header("x-mock-signature", hmac_hex(secret, &body))
            .body(body);
        async move {
            let r = request.send().await.unwrap();
            (r.status(), r.text().await.unwrap())
        }
    };
    let team = json!({"id": "1", "org": "acme", "at": 10, "status": "active", "plan": "team"});
    assert_eq!(
        send(team.clone(), "wrong").await.0,
        StatusCode::UNAUTHORIZED
    );
    assert!(t.html(&op, "acme").await.contains("/ 10</b>"));
    assert!(send(team.clone(), BILLING).await.1.contains("applied"));
    assert!(send(team, BILLING).await.1.contains("duplicate"));
    assert!(t.html(&op, "acme").await.contains("/ 100</b>"));

    let failed = json!({"id": "2", "org": "acme", "at": 20, "status": "payment_failed"});
    send(failed, BILLING).await;
    let r = t.rpc(&key, "/mcp", "tools/list", json!({})).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"]["code"], "suspended");

    // Paying again finds everything as it was.
    let paid = json!({"id": "3", "org": "acme", "at": 30, "status": "active", "plan": "pro"});
    send(paid, BILLING).await;
    let (refused, _) = t
        .tool(&key, "get_symbol_source", json!({"symbol": "apply_fee"}))
        .await;
    assert!(!refused);
    let r = t.http.post(format!("{}/webhooks/billing/paddle", t.base));
    assert_eq!(r.send().await.unwrap().status(), StatusCode::NOT_FOUND);
    t.stop().await;
}

/// What Polar would send, signed with `key` as if at `sent`.
async fn polar(t: &Test, key: &[u8], id: &str, sent: u64, body: &Value) -> (StatusCode, String) {
    let body = body.to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(key).unwrap();
    mac.update(format!("{id}.{sent}.{body}").as_bytes());
    let signature = STANDARD.encode(mac.finalize().into_bytes());
    let r = t
        .http
        .post(format!("{}/webhooks/billing/polar", t.base))
        .header("webhook-id", id)
        .header("webhook-timestamp", sent)
        // An unknown signature first, as while a secret is being replaced.
        .header("webhook-signature", format!("v1,AAAA v1,{signature}"))
        .body(body)
        .send()
        .await
        .unwrap();
    (r.status(), r.text().await.unwrap())
}

fn unix_now() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.unwrap().as_secs()
}

fn polar_config(secret: &str) -> BillingConfig {
    BillingConfig {
        provider: "polar".to_owned(),
        mode: BillingMode::Sandbox,
        webhook_secret_env: String::new(),
        webhook_secret: Secret::new(secret.to_owned()),
        products: Products {
            pro: "prod-pro".to_owned(),
            team: "prod-team".to_owned(),
        },
        access_token: Secret::new("polar-token".to_owned()),
        // Nothing listens there: a test that forgets its mock reaches no one.
        api_url: Some("http://127.0.0.1:9".to_owned()),
    }
}

/// An event of the subscription of acme, `second` seconds into the test.
fn subscription(kind: &str, second: u32, status: &str, product: &str) -> Value {
    json!({
        "type": format!("subscription.{kind}"),
        "timestamp": format!("2026-12-01T10:00:{second:02}.123456Z"),
        "data": {
            "id": "sub-1",
            "status": status,
            "product_id": product,
            "metadata": { "org_id": "acme" },
            "customer": { "external_id": null },
        },
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn polar_signatures_follow_standard_webhooks() {
    let raw = [7u8; 32];
    let encoded = STANDARD.encode(raw);
    let prefixed = format!("whsec_{encoded}");
    let event = subscription("active", 1, "active", "prod-pro");
    for (secret, key) in [
        (prefixed.as_str(), &raw[..]),
        (encoded.as_str(), &raw[..]),
        // Older secrets, and those chosen by hand, are the key themselves.
        (prefixed.as_str(), prefixed.as_bytes()),
        (
            "a secret chosen by hand, not base64",
            b"a secret chosen by hand, not base64",
        ),
    ] {
        let t = Test::start(|c| c.billing = Some(polar_config(secret))).await;
        let op = t.sign_in(OPERATOR).await;
        t.org(&op, "acme", "free", &[]).await;
        let now = unix_now();
        for (key, sent) in [
            (&b"another key"[..], now),
            (key, now - 600),
            (key, now + 600),
        ] {
            let (status, _) = polar(&t, key, "evt", sent, &event).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        let unsigned = t.http.post(format!("{}/webhooks/billing/polar", t.base));
        let r = unsigned.body(event.to_string()).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert!(t.html(&op, "acme").await.contains("<p>free,"));

        let (status, answer) = polar(&t, key, "evt", now, &event).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert!(t.html(&op, "acme").await.contains("<p>pro,"));
        t.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn polar_subscriptions_change_plans_and_keep_the_data() {
    let key = [9u8; 32];
    let secret = format!("whsec_{}", STANDARD.encode(key));
    let mut t = Test::start(|c| c.billing = Some(polar_config(&secret))).await;
    let api = Origin::new(t.dir.path(), "api", API);
    let op = t.sign_in(OPERATOR).await;
    t.org(&op, "acme", "free", &[]).await;
    let mut count = 0;
    let mut send = async |t: &Test, event: &Value| {
        count += 1;
        polar(t, &key, &format!("evt-{count}"), unix_now(), event).await
    };
    let plan = async |t: &Test, op: &Session| {
        let html = t.html(op, "acme").await;
        let plan = between(&html, "<h2>Plan</h2><p>", ",").to_owned();
        (plan, html.contains("Suspended: queries"))
    };
    let is = |plan: &str, suspended| (plan.to_owned(), suspended);

    // Not paid yet: nothing changes.
    let event = subscription("created", 1, "incomplete", "prod-pro");
    assert!(send(&t, &event).await.1.contains("ignored"));
    assert_eq!(plan(&t, &op).await, is("free", false));

    send(&t, &subscription("active", 2, "active", "prod-pro")).await;
    assert_eq!(plan(&t, &op).await, is("pro", false));
    let url = api.url();
    let fields = [("workspace", "main"), ("repo", "api"), ("remote", &url)];
    t.act(&op, "acme", "add-repo", &fields).await;
    let read = t.key(&op, "acme", &[("read", "on")]).await;
    t.synced(&read, 1).await;

    send(&t, &subscription("updated", 3, "active", "prod-team")).await;
    assert_eq!(plan(&t, &op).await, is("team", false));

    // Signed but wrong: refused, and nothing changes.
    let mut stranger = subscription("active", 4, "active", "prod-pro");
    stranger["data"]["metadata"]["org_id"] = json!("nobody");
    let mut anonymous = stranger.clone();
    anonymous["data"]["metadata"] = json!({ "reference_id": "acme" });
    for (event, expected) in [
        (
            subscription("active", 4, "active", "prod-other"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            subscription("updated", 4, "surprise", "prod-pro"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (anonymous, StatusCode::UNPROCESSABLE_ENTITY),
        (stranger, StatusCode::NOT_FOUND),
    ] {
        assert_eq!(send(&t, &event).await.0, expected, "{event}");
        assert_eq!(plan(&t, &op).await, is("team", false));
    }
    let order = json!({"type": "order.paid", "timestamp": "2026-12-01T10:00:04Z", "data": {}});
    assert!(send(&t, &order).await.1.contains("ignored"));

    // A failed payment stops the service, a recovered one brings it back.
    send(&t, &subscription("past_due", 5, "past_due", "prod-team")).await;
    assert_eq!(plan(&t, &op).await, is("team", true));
    let r = t.rpc(&read, "/mcp", "tools/list", json!({})).await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    send(&t, &subscription("active", 6, "active", "prod-team")).await;
    assert_eq!(plan(&t, &op).await, is("team", false));

    // The end is planned: the period already paid goes on.
    send(&t, &subscription("canceled", 7, "active", "prod-team")).await;
    assert_eq!(plan(&t, &op).await, is("team", false));
    // The status can still say active when access is revoked.
    let revoked = subscription("revoked", 8, "active", "prod-team");
    assert!(
        polar(&t, &key, "revoked", unix_now(), &revoked)
            .await
            .1
            .contains("applied")
    );
    assert_eq!(plan(&t, &op).await, is("free", false));

    // The same delivery again changes nothing, even after a restart.
    t.act(&op, "acme", "set-plan", &[("plan", "pro")]).await;
    t.restart().await;
    let op = t.sign_in(OPERATOR).await;
    let (status, answer) = polar(&t, &key, "revoked", unix_now(), &revoked).await;
    assert_eq!(status, StatusCode::OK);
    assert!(answer.contains("duplicate"), "{answer}");
    assert_eq!(plan(&t, &op).await, is("pro", false));
    send(&t, &subscription("updated", 9, "unpaid", "prod-team")).await;
    assert_eq!(plan(&t, &op).await, is("free", false));

    // Subscribing again, known by the external id this time, finds everything.
    let mut back = subscription("active", 10, "active", "prod-pro");
    back["data"]["metadata"] = json!({});
    back["data"]["customer"]["external_id"] = json!("acme");
    send(&t, &back).await;
    let (refused, _) = t
        .tool(&read, "get_symbol_source", json!({"symbol": "apply_fee"}))
        .await;
    assert!(!refused);
    t.stop().await;
}

/// Headers and bodies the stand-in for the API of Polar received.
type Bought = Arc<Mutex<Vec<(HeaderMap, Value)>>>;

/// Answers as Polar does, or refuses the token when `status` is an error.
async fn polar_api(status: StatusCode) -> (String, Bought) {
    let bought = Bought::default();
    let create =
        move |State(bought): State<Bought>, headers: HeaderMap, Json(body): Json<Value>| {
            bought.lock().unwrap().push((headers, body));
            async move {
                let answer = json!({
                    "id": "co-1",
                    "url": "https://polar.test/co-1",
                    "client_secret": "leak-me-not",
                });
                (status, Json(answer))
            }
        };
    let router = Router::new()
        .route("/v1/checkouts/", post(create))
        .with_state(bought.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    (url, bought)
}

impl Test {
    /// Asks for a checkout with a key, a session, or nothing.
    async fn buy(&self, key: Option<&str>, s: Option<&Session>, body: Value) -> (u16, Value) {
        let mut body = body;
        let url = format!("{}/api/billing/checkout", self.base);
        let mut request = self.http.post(url);
        if let Some(key) = key {
            request = request.bearer_auth(key);
        }
        if let Some(s) = s {
            request = request.header("cookie", &s.cookie);
            body["csrf"] = json!(s.csrf);
        }
        let r = request.json(&body).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn checkouts_carry_the_organization_of_who_asks() {
    let (api, bought) = polar_api(StatusCode::CREATED).await;
    let t = Test::start(|c| {
        let mut billing = polar_config(BILLING);
        billing.api_url = Some(api);
        c.billing = Some(billing);
        c.public_url = "https://api.example.test".to_owned();
    })
    .await;
    let op = t.sign_in(OPERATOR).await;
    t.org(&op, "acme", "pro", &[]).await;
    t.org(&op, "globex", "free", &[]).await;
    let admin = t.key(&op, "acme", &[("admin", "on")]).await;
    let read = t.key(&op, "acme", &[("read", "on")]).await;
    let manager = t.sign_in(&admin).await;
    let want = |org: &str, plan: &str| json!({"org_id": org, "plan": plan});

    // Refused before anything reaches Polar.
    let nobody = Session {
        cookie: "rustiphy_session=0".to_owned(),
        csrf: op.csrf.clone(),
    };
    let forged = Session {
        cookie: op.cookie.clone(),
        csrf: "0".to_owned(),
    };
    for (key, session, body, expected) in [
        (None, None, want("acme", "pro"), 401),
        (Some("rsk_wrong"), None, want("acme", "pro"), 401),
        (None, Some(&nobody), want("acme", "pro"), 401),
        (None, Some(&forged), want("acme", "pro"), 403),
        // An admin of the organization is not its owner.
        (None, Some(&manager), want("acme", "pro"), 403),
        (Some(read.as_str()), None, want("acme", "pro"), 403),
        // Another organization, real or not, gets the same answer.
        (Some(admin.as_str()), None, want("globex", "pro"), 403),
        (Some(admin.as_str()), None, want("nobody", "pro"), 403),
        (Some(admin.as_str()), None, want("acme", "free"), 400),
        (Some(admin.as_str()), None, want("acme", "Pro"), 400),
        (Some(admin.as_str()), None, want("acme", "prod-pro"), 400),
        (Some(admin.as_str()), None, json!({"org_id": "acme"}), 400),
        (Some(admin.as_str()), None, json!({"plan": "pro"}), 400),
        (Some(admin.as_str()), None, json!([]), 400),
        (None, Some(&op), want("nobody", "pro"), 404),
    ] {
        let (status, answer) = t.buy(key, session, body.clone()).await;
        assert_eq!(status, expected, "{body}: {answer}");
    }
    let r = t.http.post(format!("{}/api/billing/checkout", t.base));
    let r = r.send().await.unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    assert!(bought.lock().unwrap().is_empty());

    // What the caller adds is not passed on.
    let mut asked = want("acme", "team");
    asked["success_url"] = json!("https://evil.test");
    let (status, answer) = t.buy(Some(&admin), None, asked).await;
    let expected = json!({"checkout_id": "co-1", "url": "https://polar.test/co-1"});
    assert_eq!((status, answer), (200, expected));
    // The operator buys for a free organization.
    let (status, _) = t.buy(None, Some(&op), want("globex", "pro")).await;
    assert_eq!(status, 200);
    // A downgraded organization can still pay, with the key it has left.
    t.act(&op, "acme", "set-plan", &[("plan", "free")]).await;
    let (status, _) = t.buy(Some(&admin), None, want("acme", "pro")).await;
    assert_eq!(status, 200);
    {
        let bought = bought.lock().unwrap();
        let sent = |org: &str, product: &str| {
            json!({
                "products": [product],
                "metadata": { "org_id": org },
                "success_url":
                    "https://api.example.test/billing/success?checkout_id={CHECKOUT_ID}",
            })
        };
        let bodies: Vec<&Value> = bought.iter().map(|(_, body)| body).collect();
        assert_eq!(
            bodies,
            [
                &sent("acme", "prod-team"),
                &sent("globex", "prod-pro"),
                &sent("acme", "prod-pro")
            ]
        );
        let headers = &bought[0].0;
        assert_eq!(headers["authorization"], "Bearer polar-token");
        assert_eq!(headers["polar-version"], "2026-10");
    }
    t.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn checkouts_fail_without_details() {
    let (refusing, _) = polar_api(StatusCode::UNAUTHORIZED).await;
    let without = |change: fn(&mut BillingConfig)| {
        let mut billing = polar_config(BILLING);
        change(&mut billing);
        Some(billing)
    };
    let mut refused = polar_config(BILLING);
    refused.api_url = Some(refusing);
    for (billing, expected) in [
        (None, 503),
        (without(|b| b.provider = "mock".to_owned()), 503),
        (without(|b| b.access_token = Secret::default()), 503),
        (without(|b| b.products.pro.clear()), 503),
        // Unreachable, then refusing the token.
        (without(|_| {}), 500),
        (Some(refused), 500),
    ] {
        let t = Test::start(|c| c.billing = billing).await;
        let op = t.sign_in(OPERATOR).await;
        t.org(&op, "acme", "free", &[]).await;
        let body = json!({"org_id": "acme", "plan": "pro"});
        let (status, answer) = t.buy(None, Some(&op), body).await;
        assert_eq!(status, expected, "{answer}");
        let answer = answer.to_string().to_lowercase();
        for detail in ["polar", "token", "127.0.0.1", "leak"] {
            assert!(!answer.contains(detail), "{answer}");
        }
        t.stop().await;
    }
}

/// `html` with each `12 s ago` as `N ago`: the clock moves between two renders.
fn without_ages(html: &str) -> String {
    let mut out = String::new();
    let mut parts = html.split(" ago");
    let mut part = parts.next().unwrap_or_default();
    for next in parts {
        let age = [" s", " min", " h", " d"].iter().find_map(|unit| {
            let number = part.strip_suffix(unit)?;
            let kept = number.trim_end_matches(|c: char| c.is_ascii_digit());
            (kept.len() < number.len()).then_some(kept)
        });
        match age {
            Some(kept) => out.extend([kept, "N"]),
            None => out.push_str(part),
        }
        out.push_str(" ago");
        part = next;
    }
    out + part
}

#[tokio::test(flavor = "multi_thread")]
async fn checkout_pages_are_static_and_change_nothing() {
    let t = Test::start(|c| c.billing = Some(polar_config(BILLING))).await;
    let op = t.sign_in(OPERATOR).await;
    t.org(&op, "acme", "free", &[]).await;
    let before = t.html(&op, "acme").await;
    assert!(before.contains("team, 25 EUR per month"), "{before}");

    let long = "a".repeat(65);
    for (path, id, shown) in [
        ("success", "", false),
        ("success", "4b1f0c9e-77aa_X", true),
        ("success", "<script>alert(1)</script>", false),
        ("success", "\"><img src=x onerror=alert(1)>", false),
        ("success", long.as_str(), false),
        ("cancel", "4b1f0c9e-77aa_X", false),
    ] {
        let mut url = Url::parse(&format!("{}/billing/{path}", t.base)).unwrap();
        // The other names are what someone could hope to change a plan with.
        url.query_pairs_mut().extend_pairs([
            ("checkout_id", id),
            ("org_id", "acme"),
            ("plan", "team"),
        ]);
        let r = t.http.get(url).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let header = |name: &str| r.headers()[name].to_str().unwrap().to_owned();
        assert_eq!(header("cache-control"), "no-store");
        assert_eq!(header("x-content-type-options"), "nosniff");
        assert_eq!(header("referrer-policy"), "no-referrer");
        assert!(header("content-security-policy").contains("default-src 'none'"));
        assert!(r.headers().get("set-cookie").is_none());
        let html = r.text().await.unwrap();
        assert!(
            !html.contains("<script") && !html.contains("<img"),
            "{html}"
        );
        assert_eq!(html.contains("<code>"), shown, "{id}: {html}");
        assert_eq!(shown, html.contains(&format!("<code>{id}</code>")));
    }
    let r = t.http.post(format!("{}/billing/success", t.base));
    let r = r.send().await.unwrap();
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);

    // Plan, quotas and audit log are as they were.
    let after = t.html(&op, "acme").await;
    assert_eq!(without_ages(&after), without_ages(&before));
    t.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn client_addresses_are_read_from_a_trusted_proxy_only() {
    for (trust_proxy, headers, limited) in [
        (true, ["cf-connecting-ip", "cf-connecting-ip"], false),
        (true, ["x-forwarded-for", "x-forwarded-for"], false),
        // Anyone can write these when no proxy is declared.
        (false, ["cf-connecting-ip", "x-forwarded-for"], true),
    ] {
        let t = Test::start(|c| {
            c.trust_proxy = trust_proxy;
            c.requests_per_minute_per_ip = 1;
        })
        .await;
        let get = async |headers: &[(&str, &str)]| {
            let mut request = t.http.get(format!("{}/admin/login", t.base));
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            request.send().await.unwrap().status() == StatusCode::TOO_MANY_REQUESTS
        };
        assert!(!get(&[(headers[0], "203.0.113.1")]).await);
        assert_eq!(get(&[(headers[1], "203.0.113.2")]).await, limited);
        if trust_proxy {
            // A made-up Cloudflare header does not hide the address the proxy saw.
            let forged = [
                ("cf-connecting-ip", "203.0.113.9"),
                ("x-forwarded-for", "203.0.113.2"),
            ];
            assert!(get(&forged).await);
        }
        t.stop().await;
    }
}

/// What the browser was sent to the identity provider with.
type Asked = Arc<Mutex<HashMap<String, String>>>;

/// An identity provider that vouches for `email`.
async fn identity_provider(email: &'static str) -> (String, Asked) {
    async fn token(
        State((issuer, email, asked)): State<(String, &'static str, Asked)>,
        headers: HeaderMap,
        Form(form): Form<HashMap<String, String>>,
    ) -> Result<Json<Value>, axum::http::StatusCode> {
        let asked = asked.lock().unwrap();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&form["code_verifier"]));
        let basic = format!("Basic {}", STANDARD.encode("rustiphy:client-secret"));
        let valid = form["code"] == "good"
            && asked["code_challenge"] == challenge
            && asked["code_challenge_method"] == "S256"
            && asked["redirect_uri"] == form["redirect_uri"]
            && headers["authorization"] == basic.as_str();
        if !valid {
            return Err(axum::http::StatusCode::BAD_REQUEST);
        }
        let claims = json!({
            "iss": issuer, "aud": "rustiphy", "exp": 4_000_000_000u64,
            "nonce": asked["nonce"], "email": email, "email_verified": true,
        });
        let token = format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()));
        Ok(Json(json!({"id_token": token, "access_token": "a"})))
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let asked = Asked::default();
    let discovery = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
    });
    let router = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || async move { Json(discovery) }),
        )
        .route("/token", post(token))
        .with_state((issuer.clone(), email, asked.clone()));
    tokio::spawn(async move { axum::serve(listener, router).await });
    (issuer, asked)
}

#[tokio::test(flavor = "multi_thread")]
async fn sso_signs_in_verified_emails_of_a_mapped_domain() {
    for (email, accepted) in [("ada@acme.test", true), ("eve@evil.test", false)] {
        let (issuer, asked) = identity_provider(email).await;
        let t = Test::start(|c| {
            c.oidc = Some(OidcConfig {
                issuer,
                client_id: "rustiphy".to_owned(),
                client_secret_env: String::new(),
                client_secret: Secret::new("client-secret".to_owned()),
                domains: vec![DomainRule {
                    domain: "acme.test".to_owned(),
                    org: "acme".to_owned(),
                    role: Role::Developer,
                }],
            });
        })
        .await;
        let op = t.sign_in(OPERATOR).await;
        t.org(&op, "acme", "pro", &[]).await;

        let begin = || async {
            let r = t.http.get(format!("{}/auth/oidc/login", t.base));
            let r = r.send().await.unwrap();
            let to = Url::parse(r.headers()["location"].to_str().unwrap()).unwrap();
            *asked.lock().unwrap() = to.query_pairs().into_owned().collect();
            let cookie = r.headers()["set-cookie"].to_str().unwrap();
            cookie.split(';').next().unwrap().to_owned()
        };
        let back = |state: String, code: &'static str, cookie: String| {
            let request = t
                .http
                .get(format!(
                    "{}/auth/oidc/callback?state={state}&code={code}",
                    t.base
                ))
                .header("cookie", cookie);
            async move { request.send().await.unwrap() }
        };
        let cookie = begin().await;
        let state = asked.lock().unwrap()["state"].clone();
        // Another browser, then a wrong code; each spends or refuses the attempt.
        let r = back(state.clone(), "good", "rustiphy_sso=0".to_owned()).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let r = back(state.clone(), "bad", cookie.clone()).await;
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        let r = back(state, "good", cookie).await;
        assert_eq!(
            r.status(),
            StatusCode::UNAUTHORIZED,
            "an attempt serves once"
        );

        let cookie = begin().await;
        let state = asked.lock().unwrap()["state"].clone();
        let r = back(state, "good", cookie).await;
        if !accepted {
            assert_eq!(r.status(), StatusCode::FORBIDDEN);
            assert!(!t.html(&op, "acme").await.contains(email));
            t.stop().await;
            continue;
        }
        assert_eq!(r.status(), StatusCode::SEE_OTHER);
        let session = t.session(&r).await;
        let html = t.html(&session, "acme").await;
        assert!(html.contains(email) && !html.contains("Create key"));
        // A developer manages nothing, and is out as soon as they are removed.
        let ws = [("workspace", "x")];
        let (status, _) = t
            .submit(&session, "/admin/orgs/acme/add-workspace", &ws)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        t.act(&op, "acme", "remove-member", &[("email", email)])
            .await;
        let r = t.page(&session, "/admin/orgs/acme").await;
        assert_eq!(r.headers()["location"], "/admin/login");
        t.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sizes_and_rates_are_limited_but_probes_are_not() {
    let t = Test::start(|c| {
        c.max_mcp_request_bytes = 2000;
        c.max_mcp_response_bytes = 200;
        c.requests_per_minute_per_key = 8;
        c.auth_failures_per_minute_per_ip = 3;
    })
    .await;
    let api = Origin::new(t.dir.path(), "api", API);
    let op = t.sign_in(OPERATOR).await;
    t.org(&op, "acme", "pro", &[("api", &api)]).await;
    let watcher = t.key(&op, "acme", &[("read", "on")]).await;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !t.html(&op, "acme").await.contains("class=\"ok\"") {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (refused, text) = t
        .tool(
            &watcher,
            "get_file_skeleton",
            json!({"file": "api:src/lib.rs"}),
        )
        .await;
    assert!(refused && text.contains("larger than"), "{text}");
    let big = json!({"name": "search_symbols", "arguments": {"query": "x".repeat(3000)}});
    let r = t.rpc(&watcher, "/mcp", "tools/call", big).await;
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let mut limited = None;
    for _ in 0..10 {
        let r = t.rpc(&watcher, "/mcp", "tools/list", json!({})).await;
        if r.status() == StatusCode::TOO_MANY_REQUESTS {
            limited = Some(r.headers()["retry-after"].to_str().unwrap().to_owned());
            break;
        }
    }
    assert!(limited.unwrap().parse::<u64>().unwrap() > 0);
    // Guessing is slowed down apart from normal use.
    let mut last = StatusCode::OK;
    for _ in 0..5 {
        last = t.rpc("rsk_0_0", "/mcp", "x", json!({})).await.status();
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    for probe in ["/healthz", "/readyz"] {
        let r = t.http.get(format!("{}{probe}", t.base)).send().await;
        assert_eq!(r.unwrap().status(), StatusCode::OK);
    }
    t.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_server_has_closed_its_store() {
    let mut t = Test::start(|_| {}).await;
    for _ in 0..50 {
        // Leaves a connection open, which the stop has to end.
        let r = t.http.get(format!("{}/healthz", t.base)).send().await;
        assert_eq!(r.unwrap().status(), StatusCode::OK);
        t.restart().await;
    }
    t.stop().await;
}
