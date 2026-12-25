//! rustiphy-server: `rustiphy serve`, the MCP tools over authenticated HTTP for
//! several organizations, with repositories synced on push. The local CLI and
//! its stdio server use [`tools`] only and need nothing else from here.
//!
//! Part of [rustiphy](https://rustiphy.xyz/), spelled with "ph": a live code graph for AI coding
//! agents, served over MCP. Source: <https://github.com/truekiwwy/rustiphy>.
//! Not related to the `rustify` HTTP crate.

mod admin;
mod billing;
pub mod config;
mod crypto;
mod error;
mod files;
mod git;
mod http;
mod limit;
mod mcp;
mod oidc;
pub mod plan;
mod polar;
mod sync;
pub mod tenant;
pub mod tools;
mod views;
mod webhook;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

use config::Config;
use limit::Limiter;
use plan::Edition;
use tenant::{Store, Usage, now};

/// Usage is written this often: one disk commit per query would cost more than the query.
const USAGE_FLUSH: Duration = Duration::from_secs(30);
/// How long requests and syncs under way may take to end at shutdown.
const DRAIN: Duration = Duration::from_secs(20);

/// One JSON line on stderr. Callers pass ids and counts, never a token, a
/// secret, a query string or source code.
fn log(event: &str, fields: Value) {
    let mut line = json!({ "ts": now(), "event": event });
    if let (Some(line), Value::Object(fields)) = (line.as_object_mut(), fields) {
        line.extend(fields.into_iter().filter(|(_, v)| !v.is_null()));
    }
    eprintln!("{line}");
}

struct App {
    config: Config,
    store: Store,
    views: views::Views,
    queue: sync::Queue,
    per_key: Limiter,
    per_client: Limiter,
    failures: Limiter,
    sessions: admin::Sessions,
    sso: Option<oidc::Sso>,
    billing: Option<Box<dyn billing::BillingProvider>>,
    usage: Mutex<HashMap<String, Usage>>,
    tasks: TaskTracker,
    stop: CancellationToken,
    /// Dropped last, so that whoever waits for it finds the store closed.
    _closed: DropGuard,
}

impl App {
    /// Adds to what the next flush writes.
    fn count(&self, org: &str, more: Usage) {
        let mut usage = self.usage.lock().unwrap_or_else(|e| e.into_inner());
        let total = usage.entry(org.to_owned()).or_default();
        total.mcp_calls += more.mcp_calls;
        total.tokens_saved += more.tokens_saved;
    }

    fn flush_usage(&self) {
        let counts = std::mem::take(&mut *self.usage.lock().unwrap_or_else(|e| e.into_inner()));
        if counts.is_empty() {
            return;
        }
        if let Err(e) = self.store.add_usage(&counts) {
            log(
                "error",
                json!({ "cause": format!("usage not saved: {e:?}") }),
            );
            // Kept for the next attempt.
            for (org, usage) in counts {
                self.count(&org, usage);
            }
        }
    }
}

/// A running server. Dropping it does not stop it; call [`Server::stop`].
pub struct Server {
    pub addr: SocketAddr,
    app: Arc<App>,
    serving: JoinHandle<std::io::Result<()>>,
    closed: CancellationToken,
}

impl Server {
    pub async fn start(config: Config) -> Result<Self> {
        std::fs::create_dir_all(&config.data_dir)
            .with_context(|| format!("cannot create {}", config.data_dir.display()))?;
        let db = config.data_dir.join("server.redb");
        let store = Store::open(&db, config.edition)
            .map_err(|e| anyhow::anyhow!("cannot open {}: {e:?}", db.display()))?;
        let sso = match &config.oidc {
            Some(oidc) => Some(oidc::Sso::new(oidc, &config.public_url)?),
            None => None,
        };
        let billing = config.billing.as_ref().map(billing::provider).transpose()?;
        let closed = CancellationToken::new();
        let app = Arc::new(App {
            store,
            views: views::Views::new(&config),
            queue: sync::Queue::new(config.parallel_syncs),
            per_key: Limiter::new(config.requests_per_minute_per_key),
            per_client: Limiter::new(config.requests_per_minute_per_ip),
            failures: Limiter::new(config.auth_failures_per_minute_per_ip),
            sessions: admin::Sessions::default(),
            sso,
            billing,
            usage: Mutex::default(),
            tasks: TaskTracker::new(),
            stop: CancellationToken::new(),
            _closed: closed.clone().drop_guard(),
            config,
        });
        let listener = TcpListener::bind((app.config.host, app.config.port))
            .await
            .with_context(|| format!("cannot listen on port {}", app.config.port))?;
        let addr = listener.local_addr()?;
        for key in app.store.unfinished_syncs().map_err(debug)? {
            // A suspended or downgraded organization keeps its last state.
            if let Err(e) = sync::enqueue(&app, key.clone(), "restart") {
                log(
                    "sync",
                    json!({ "repo": key.to_string(), "detail": e.to_string() }),
                );
            }
        }
        app.tasks.spawn(flush_periodically(app.clone()));
        let router = http::router(&app).into_make_service_with_connect_info::<SocketAddr>();
        let serve = axum::serve(listener, router)
            .with_graceful_shutdown(app.stop.clone().cancelled_owned());
        let serving = tokio::spawn(async move { serve.await });
        log(
            "start",
            json!({
                "address": addr.to_string(),
                "version": env!("CARGO_PKG_VERSION"),
                "edition": match app.config.edition {
                    Edition::Cloud => "cloud",
                    Edition::SelfHostedUnlimited => "self-hosted-unlimited",
                },
                "sso": app.sso.is_some(),
                "billing": app.billing.as_ref().map(|b| b.name()),
                "billing_mode": app.config.billing.as_ref().map(|b| b.mode),
            }),
        );
        Ok(Self {
            addr,
            app,
            serving,
            closed,
        })
    }

    /// Stops accepting, lets what is under way end, and saves the counters.
    pub async fn stop(self) {
        let Self {
            app,
            serving,
            closed,
            ..
        } = self;
        app.stop.cancel();
        app.tasks.close();
        let deadline = Instant::now() + DRAIN;
        let ended = timeout_at(deadline, async {
            let _ = serving.await;
            app.tasks.wait().await;
        })
        .await;
        app.flush_usage();
        // Connection tasks outlive `serving` for a moment and still hold the store.
        drop(app);
        let released = timeout_at(deadline, closed.cancelled()).await;
        log(
            "stop",
            json!({ "drained": ended.is_ok() && released.is_ok() }),
        );
    }
}

fn debug(e: error::AppError) -> anyhow::Error {
    anyhow::anyhow!("{e:?}")
}

async fn flush_periodically(app: Arc<App>) {
    loop {
        tokio::select! {
            () = app.stop.cancelled() => return,
            () = tokio::time::sleep(USAGE_FLUSH) => app.flush_usage(),
        }
    }
}

/// Serves until Ctrl+C or, on Unix, SIGTERM.
pub async fn run(config: Config) -> Result<()> {
    let mut server = Server::start(config).await?;
    tokio::select! {
        signal = shutdown_signal() => signal?,
        ended = &mut server.serving => return Ok(ended??),
    }
    server.stop().await;
    Ok(())
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = term.recv() => Ok(()),
            done = tokio::signal::ctrl_c() => done,
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
