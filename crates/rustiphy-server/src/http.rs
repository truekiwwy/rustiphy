//! Routes, authorization and what every request goes through.

use std::collections::{BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::error::AppError;
use crate::limit::client_id;
use crate::mcp::{Call, McpService};
use crate::plan::Plan;
use crate::tenant::{ApiKey, GitHost, Org, Permission, RepoKey, Role};
use crate::{App, admin, mcp, sync, webhook};

/// Forms and small JSON bodies.
const MAX_FORM_BYTES: usize = 64 * 1024;
/// Public site, linked from the pages buyers come back to.
const SITE: &str = "https://rustiphy.xyz";

/// Address the limits of a request count against.
#[derive(Clone)]
pub struct Client(pub String);

pub fn router(app: &Arc<App>) -> Router {
    let webhooks = Router::new()
        .route("/webhooks/github", post(github))
        .route("/webhooks/gitlab", post(gitlab))
        .route("/webhooks/billing/{provider}", post(billing))
        .layer(DefaultBodyLimit::max(app.config.max_webhook_bytes));
    let mcp = Router::new()
        .route("/mcp", any(mcp_default))
        .route("/mcp/{workspace}", any(mcp_named))
        .layer(Extension(mcp::service(app)));
    Router::new()
        .route("/api/status", get(status))
        .route("/api/sync/{workspace}/{repo}", post(start_sync))
        .route("/api/billing/checkout", post(start_checkout))
        .route("/billing/success", get(checkout_done))
        .route("/billing/cancel", get(checkout_left))
        .merge(admin::router())
        .layer(DefaultBodyLimit::max(MAX_FORM_BYTES))
        .merge(webhooks)
        .merge(mcp)
        .layer(from_fn_with_state(app.clone(), guard))
        // Probes are outside the limits and the log.
        .route("/healthz", get(|| async { "ok" }))
        .route("/readyz", get(ready))
        .with_state(app.clone())
}

async fn ready(State(app): State<Arc<App>>) -> (StatusCode, &'static str) {
    if app.stop.is_cancelled() || !app.store.is_ready() {
        return (StatusCode::SERVICE_UNAVAILABLE, "not ready");
    }
    (StatusCode::OK, "ready")
}

/// Client address as told by a reverse proxy.
fn forwarded(headers: &HeaderMap) -> Option<IpAddr> {
    let last = |name| {
        let value = headers.get_all(name).iter().next_back()?;
        value.to_str().ok()?.rsplit(',').next()?.trim().parse().ok()
    };
    // `CF-Connecting-IP` only counts without `X-Forwarded-For`: a proxy other
    // than Cloudflare passes on the one a client made up.
    if headers.contains_key("x-forwarded-for") {
        last("x-forwarded-for")
    } else {
        last("cf-connecting-ip")
    }
}

/// Limits, logs and hardens every request.
async fn guard(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let forwarded = forwarded(request.headers()).filter(|_| app.config.trust_proxy);
    let client = client_id(forwarded.unwrap_or(peer.ip()));
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    request.extensions_mut().insert(Client(client.clone()));
    let mut response = match app.per_client.take(&client) {
        Ok(()) => next.run(request).await,
        Err(e) => e.into_response(),
    };
    let headers = response.headers_mut();
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    // The query string is left out: it can hold sign-in codes.
    crate::log(
        "http",
        json!({
            "method": method.as_str(),
            "path": path,
            "status": response.status().as_u16(),
            "ms": started.elapsed().as_millis() as u64,
            "client": client,
        }),
    );
    response
}

/// A key and its organization, once the key is known to hold a permission.
pub struct Access {
    pub key: ApiKey,
    pub org: Org,
}

impl Access {
    fn visible(&self, workspace: &str) -> BTreeSet<String> {
        let ws = self.org.workspaces.get(workspace);
        ws.into_iter()
            .flat_map(|w| w.repos.keys())
            .filter(|r| self.key.sees(workspace, r))
            .cloned()
            .collect()
    }

    /// Workspaces holding something the key sees.
    fn workspaces(&self) -> impl Iterator<Item = &String> {
        self.org
            .workspaces
            .keys()
            .filter(|w| !self.visible(w).is_empty())
    }
}

/// The key behind a token. Failures are counted per client.
pub fn authenticate(app: &App, client: &Client, token: &str) -> Result<ApiKey, AppError> {
    let found = app.store.authenticate(token);
    if matches!(found, Err(AppError::Unauthorized)) {
        app.failures.take(&client.0)?;
    }
    found
}

/// The key of a request, known to hold a permission.
fn permitted(
    app: &App,
    client: &Client,
    headers: &HeaderMap,
    permission: Permission,
) -> Result<ApiKey, AppError> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map_or("", |(_, token)| token.trim());
    let key = authenticate(app, client, token)?;
    app.per_key.take(&key.id)?;
    if !key.grant.permissions.contains(&permission) {
        return Err(AppError::Forbidden(match permission {
            Permission::Read => "this key does not have the read permission",
            Permission::Sync => "this key does not have the sync permission",
            Permission::Admin => "this key does not have the admin permission",
        }));
    }
    Ok(key)
}

fn authorize(
    app: &App,
    client: &Client,
    headers: &HeaderMap,
    permission: Permission,
) -> Result<Access, AppError> {
    let key = permitted(app, client, headers, permission)?;
    let org = app.store.org(&key.org)?;
    org.check_service(app.config.edition)?;
    Ok(Access { key, org })
}

async fn mcp_default(
    State(app): State<Arc<App>>,
    Extension(client): Extension<Client>,
    Extension(service): Extension<McpService>,
    request: Request,
) -> Result<Response, AppError> {
    let access = authorize(&app, &client, request.headers(), Permission::Read)?;
    let mut all = access.workspaces();
    let workspace = match (all.next(), all.next()) {
        (Some(one), None) => one.clone(),
        (None, _) => return Err(AppError::NotFound("workspace")),
        _ => {
            return Err(AppError::invalid(
                "this key opens several workspaces: use /mcp/{workspace}",
            ));
        }
    };
    drop(all);
    call_mcp(&app, &service, &access, &workspace, request).await
}

async fn mcp_named(
    State(app): State<Arc<App>>,
    Extension(client): Extension<Client>,
    Extension(service): Extension<McpService>,
    Path(workspace): Path<String>,
    request: Request,
) -> Result<Response, AppError> {
    let access = authorize(&app, &client, request.headers(), Permission::Read)?;
    call_mcp(&app, &service, &access, &workspace, request).await
}

async fn call_mcp(
    app: &App,
    service: &McpService,
    access: &Access,
    workspace: &str,
    mut request: Request,
) -> Result<Response, AppError> {
    let visible = access.visible(workspace);
    if visible.is_empty() {
        return Err(AppError::NotFound("workspace"));
    }
    let view = app.views.get(&access.org, workspace, visible).await?;
    request.extensions_mut().insert(Call {
        org: access.org.slug.clone(),
        key_id: access.key.id.clone(),
        view,
    });
    Ok(service.handle(request).await.map(Body::new))
}

async fn status(
    State(app): State<Arc<App>>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
) -> Result<Json<Value>, AppError> {
    let access = authorize(&app, &client, &headers, Permission::Read)?;
    let workspaces: Vec<Value> = access
        .workspaces()
        .map(|name| {
            let repos: Vec<Value> = access.org.workspaces[name]
                .repos
                .iter()
                .filter(|(id, _)| access.key.sees(name, id))
                .map(|(id, r)| json!({ "name": id, "branch": r.branch, "sync": r.sync }))
                .collect();
            json!({ "name": name, "repos": repos })
        })
        .collect();
    Ok(Json(json!({
        "org": access.org.slug,
        "plan": access.org.plan,
        "workspaces": workspaces,
    })))
}

async fn start_sync(
    State(app): State<Arc<App>>,
    Extension(client): Extension<Client>,
    Path((workspace, repo)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let access = authorize(&app, &client, &headers, Permission::Sync)?;
    if !access.key.sees(&workspace, &repo) {
        return Err(AppError::NotFound("repository"));
    }
    let key = RepoKey {
        org: access.org.slug,
        workspace,
        repo,
    };
    let new = sync::enqueue(&app, key, &format!("key {}", access.key.id))?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "queued": new }))))
}

#[derive(Deserialize)]
struct Hook {
    #[serde(default)]
    id: String,
}

async fn github(
    app: State<Arc<App>>,
    client: Extension<Client>,
    hook: Query<Hook>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), AppError> {
    push(&app, &client, GitHost::Github, &hook.id, &headers, &body)
}

async fn gitlab(
    app: State<Arc<App>>,
    client: Extension<Client>,
    hook: Query<Hook>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<Value>), AppError> {
    push(&app, &client, GitHost::Gitlab, &hook.id, &headers, &body)
}

fn push(
    app: &Arc<App>,
    client: &Client,
    host: GitHost,
    id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(StatusCode, Json<Value>), AppError> {
    let done = webhook::receive(app, host, id, headers, body);
    if matches!(done, Err(AppError::Unauthorized)) {
        app.failures.take(&client.0)?;
    }
    Ok((StatusCode::ACCEPTED, Json(done?)))
}

/// Opens a payment page for an organization, on behalf of its owner, the
/// operator or an admin key. Free and suspended organizations are the ones that
/// pay, so the state of the service is not checked.
async fn start_checkout(
    State(app): State<Arc<App>>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, AppError> {
    let (own, user) = if headers.contains_key(header::AUTHORIZATION) {
        let key = permitted(&app, &client, &headers, Permission::Admin)?;
        (Some(key.org), None)
    } else {
        let user = admin::user(&app, &headers)?;
        if user.role < Role::Owner {
            return Err(AppError::Forbidden("only an owner buys a plan"));
        }
        (user.org.clone(), Some(user))
    };
    let fields: HashMap<String, String> = serde_json::from_slice(&body)
        .map_err(|_| AppError::BadRequest("send a JSON object with org_id and plan as texts"))?;
    if let Some(user) = &user {
        admin::check_csrf(user, &fields)?;
    }
    let org = fields
        .get("org_id")
        .ok_or(AppError::BadRequest("org_id is missing"))?;
    // The same answer whether the other organization exists or not.
    if own.is_some_and(|own| own != *org) {
        return Err(AppError::Forbidden("this organization is not yours"));
    }
    let plan = fields
        .get("plan")
        .and_then(|p| Plan::parse(p))
        .filter(|p| *p != Plan::Free)
        .ok_or(AppError::BadRequest("plan must be pro or team"))?;
    let org = app.store.org(org)?.slug;
    let provider = app
        .billing
        .as_ref()
        .ok_or(AppError::Unavailable("checkout"))?;
    let success_url = format!(
        "{}/billing/success?checkout_id={{CHECKOUT_ID}}",
        app.config.public_url
    );
    let checkout = provider.checkout(&org, plan, &success_url).await?;
    crate::log(
        "billing",
        json!({ "provider": provider.name(), "org": org, "plan": plan, "checkout": checkout.id }),
    );
    Ok(Json(
        json!({ "checkout_id": checkout.id, "url": checkout.url }),
    ))
}

/// Where Polar sends the buyer back. Anyone can open this address: it changes
/// nothing, only the signed webhook does.
async fn checkout_done(Query(query): Query<HashMap<String, String>>) -> Response {
    let is_id = |id: &&String| {
        (1..=64).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    };
    let reference = query
        .get("checkout_id")
        .filter(is_id)
        .map_or(String::new(), |id| {
            format!("<p>Checkout reference: <code>{id}</code></p>")
        });
    let body = format!(
        "<main class=\"narrow\"><h1>Payment received</h1>\
         <p>Thank you. Your plan is activated automatically once the payment provider \
         confirms it to this server, usually within a minute. You can close this page.</p>\
         <p>If the plan is still not active later, contact support with the reference \
         of your checkout.</p>{reference}\
         <p><a href=\"{SITE}\">Back to rustiphy</a></p></main>"
    );
    admin::page("Payment received", None, &body)
}

async fn checkout_left() -> Response {
    let body = format!(
        "<main class=\"narrow\"><h1>Checkout canceled</h1>\
         <p>No payment was made and your plan has not changed.</p>\
         <p><a href=\"{SITE}\">Back to rustiphy</a></p></main>"
    );
    admin::page("Checkout canceled", None, &body)
}

async fn billing(
    State(app): State<Arc<App>>,
    Extension(client): Extension<Client>,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, AppError> {
    let provider = app
        .billing
        .as_ref()
        .filter(|p| p.name() == name)
        .ok_or(AppError::NotFound("billing provider"))?;
    let mode = app.config.billing.as_ref().map(|b| b.mode);
    let applied = provider.event(&headers, &body).and_then(|event| {
        let Some(event) = event else {
            return Ok("ignored".to_owned());
        };
        let outcome = app.store.apply_billing(provider.name(), &event)?;
        let outcome = format!("{outcome:?}").to_lowercase();
        crate::log(
            "billing",
            json!({ "provider": name, "mode": mode, "org": event.org, "outcome": outcome }),
        );
        Ok(outcome)
    });
    match &applied {
        Err(AppError::Unauthorized) => app.failures.take(&client.0)?,
        // Signed, yet not applied: someone may have paid for nothing.
        Err(e) => crate::log(
            "billing",
            json!({ "provider": name, "mode": mode, "error": e.to_string() }),
        ),
        Ok(_) => {}
    }
    Ok(Json(json!({ "outcome": applied? })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_client_cannot_pick_its_own_address() {
        let mut headers = HeaderMap::new();
        let made_up = HeaderValue::from_static("198.51.100.7");
        headers.insert("cf-connecting-ip", made_up.clone());
        assert_eq!(forwarded(&headers), "198.51.100.7".parse().ok());
        headers.insert("x-forwarded-for", HeaderValue::from_static("unknown"));
        assert_eq!(forwarded(&headers), None);
        headers.insert("x-forwarded-for", made_up);
        headers.append("x-forwarded-for", HeaderValue::from_static("203.0.113.1"));
        assert_eq!(forwarded(&headers), "203.0.113.1".parse().ok());

        // Behind Cloudflare both arrive: the edge sets its own header and
        // appends the same address to whatever list the client sent.
        headers.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.9"));
        let sent = HeaderValue::from_static("198.51.100.7, 203.0.113.9");
        headers.insert("x-forwarded-for", sent);
        assert_eq!(forwarded(&headers), "203.0.113.9".parse().ok());
    }
}
