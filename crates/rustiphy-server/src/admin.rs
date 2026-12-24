//! Admin pages, rendered here and usable without JavaScript. The operator signs
//! in with the server's token and sees every organization; anyone else sees
//! their own, through an admin API key or SSO.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{AppendHeaders, Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use serde::Deserialize;

use crate::crypto::{random_hex, same, sha256};
use crate::error::AppError;
use crate::http::{Client, authenticate};
use crate::plan::{Edition, Plan};
use crate::tenant::{GitHost, Grant, Org, Permission, RepoKey, Role, SyncStatus, now};
use crate::{App, git, sync, webhook};

const SESSION: &str = "rustiphy_session";
const SSO_STATE: &str = "rustiphy_sso";
/// The only page outside `/admin` that reads the session.
const CHECKOUT: &str = "/api/billing/checkout";
const SESSION_LIFE: Duration = Duration::from_secs(12 * 3600);
const MAX_SESSIONS: usize = 10_000;
/// Sessions one identity may hold at once. Its own oldest make way for a new
/// one, so signing in often cannot push out anyone else's session.
const MAX_SESSIONS_PER_WHO: usize = 100;
/// How long a new secret waits for the page that shows it.
const FLASH_LIFE: Duration = Duration::from_secs(60);
const AUDIT_SHOWN: usize = 50;
const CSP: &str = "default-src 'none'; style-src 'self'; form-action 'self'; \
                   base-uri 'none'; frame-ancestors 'none'";

type Fields = HashMap<String, String>;

/// Who signed in. Their rights are read again at each request, so removing a
/// member or revoking a key also ends their sessions.
#[derive(Clone)]
enum Who {
    Operator,
    Key(String),
    Member { org: String, email: String },
}

impl Who {
    /// Whether both name the same identity, for counting its sessions.
    fn same_as(&self, other: &Who) -> bool {
        match (self, other) {
            (Who::Operator, Who::Operator) => true,
            (Who::Key(a), Who::Key(b)) => a == b,
            (Who::Member { org: a, email: x }, Who::Member { org: b, email: y }) => {
                a == b && x == y
            }
            _ => false,
        }
    }
}

#[derive(Clone)]
struct Session {
    who: Who,
    csrf: String,
    since: Instant,
}

/// A session, by digest of its cookie, and an organization.
type FlashId = ([u8; 32], String);

/// By digest of the cookie. In memory: a restart signs everyone out.
#[derive(Default)]
pub struct Sessions {
    open: Mutex<HashMap<[u8; 32], Session>>,
    /// New secrets, as HTML, by session and organization. Each is shown once.
    flashes: Mutex<HashMap<FlashId, (String, Instant)>>,
}

impl Sessions {
    fn open(&self, who: Who) -> String {
        let token = random_hex::<32>();
        let mut all = self.open.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|_, s| s.since.elapsed() < SESSION_LIFE);
        let mut mine: Vec<(Instant, [u8; 32])> = all
            .iter()
            .filter(|(_, s)| s.who.same_as(&who))
            .map(|(digest, s)| (s.since, *digest))
            .collect();
        mine.sort_unstable();
        let excess = (mine.len() + 1).saturating_sub(MAX_SESSIONS_PER_WHO);
        for (_, digest) in mine.iter().take(excess) {
            all.remove(digest);
        }
        // Only when the table is full, across all identities, does the oldest go.
        while all.len() >= MAX_SESSIONS {
            let Some(oldest) = all
                .iter()
                .min_by_key(|(_, s)| s.since)
                .map(|(digest, _)| *digest)
            else {
                break;
            };
            all.remove(&oldest);
        }
        let session = Session {
            who,
            csrf: random_hex::<32>(),
            since: Instant::now(),
        };
        all.insert(sha256(token.as_bytes()), session);
        token
    }

    fn get(&self, token: &str) -> Option<Session> {
        let all = self.open.lock().unwrap_or_else(|e| e.into_inner());
        all.get(&sha256(token.as_bytes()))
            .filter(|s| s.since.elapsed() < SESSION_LIFE)
            .cloned()
    }

    fn close(&self, token: &str) {
        let mut all = self.open.lock().unwrap_or_else(|e| e.into_inner());
        all.remove(&sha256(token.as_bytes()));
    }

    /// Keeps a secret for the page the browser is redirected to.
    fn flash(&self, token: &str, org: &str, secret: String) {
        let mut all = self.flashes.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|_, (_, at)| at.elapsed() < FLASH_LIFE);
        let id = (sha256(token.as_bytes()), org.to_owned());
        all.insert(id, (secret, Instant::now()));
    }

    fn take_flash(&self, token: &str, org: &str) -> Option<String> {
        let mut all = self.flashes.lock().unwrap_or_else(|e| e.into_inner());
        all.remove(&(sha256(token.as_bytes()), org.to_owned()))
            .filter(|(_, at)| at.elapsed() < FLASH_LIFE)
            .map(|(secret, _)| secret)
    }
}

/// Someone signed in, with the rights they have now.
pub struct User {
    /// `None` for the operator, who enters every organization.
    pub org: Option<String>,
    pub role: Role,
    /// Name in the audit log.
    actor: String,
    csrf: String,
}

impl User {
    fn is_operator(&self) -> bool {
        self.org.is_none()
    }

    /// The organization, if it is theirs to see.
    fn enter(&self, app: &App, org: &str) -> Result<Org, AppError> {
        if self.org.as_deref().is_some_and(|own| own != org) {
            return Err(AppError::NotFound("organization"));
        }
        app.store.org(org)
    }
}

pub fn router() -> Router<Arc<App>> {
    Router::new()
        .route("/admin", get(home))
        .route("/admin/", get(|| async { Redirect::permanent("/admin") }))
        .route("/admin/login", get(login_page).post(login))
        .route("/admin/logout", post(logout))
        .route("/admin/orgs", post(create_org))
        .route("/admin/orgs/{org}", get(org_page))
        .route("/admin/orgs/{org}/{action}", post(act))
        .route("/admin/style.css", get(style))
        .route("/auth/oidc/login", get(sso_begin))
        .route("/auth/oidc/callback", get(sso_finish))
}

async fn style() -> impl IntoResponse {
    let headers = [
        (header::CONTENT_TYPE, "text/css; charset=utf-8"),
        (header::CACHE_CONTROL, "public, max-age=3600"),
    ];
    (headers, include_str!("../assets/admin.css"))
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|c| c.trim().strip_prefix(name)?.strip_prefix('='))
}

fn set_cookie(
    app: &App,
    name: &str,
    value: &str,
    path: &str,
    life: Duration,
) -> AppendHeaders<[(header::HeaderName, String); 1]> {
    let secure = if app.config.secure_cookies {
        "; Secure"
    } else {
        ""
    };
    let life = life.as_secs();
    AppendHeaders([(
        header::SET_COOKIE,
        format!("{name}={value}; Path={path}; Max-Age={life}; HttpOnly; SameSite=Lax{secure}"),
    )])
}

pub fn user(app: &App, headers: &HeaderMap) -> Result<User, AppError> {
    let session = cookie(headers, SESSION)
        .and_then(|token| app.sessions.get(token))
        .ok_or(AppError::Unauthorized)?;
    let (org, role, actor) = match session.who {
        Who::Operator => (None, Role::Owner, "operator".to_owned()),
        Who::Key(id) => {
            let key = app.store.key(&id)?;
            let key = key
                .filter(|k| k.is_active() && k.grant.permissions.contains(&Permission::Admin))
                .ok_or(AppError::Unauthorized)?;
            (Some(key.org), Role::Admin, format!("key {id}"))
        }
        Who::Member { org, email } => {
            let found = app.store.org(&org)?;
            let role = found.members.get(&email).ok_or(AppError::Unauthorized)?;
            (Some(org), *role, email)
        }
    };
    Ok(User {
        org,
        role,
        actor,
        csrf: session.csrf,
    })
}

/// Checks the hidden field every form of these pages carries.
pub fn check_csrf(user: &User, fields: &Fields) -> Result<(), AppError> {
    if fields.get("csrf").is_some_and(|t| same(t, &user.csrf)) {
        return Ok(());
    }
    Err(AppError::Forbidden(
        "this form has expired: reload the page and try again",
    ))
}

fn to_login() -> Response {
    Redirect::to("/admin/login").into_response()
}

// Sign-in

async fn login_page(State(app): State<Arc<App>>) -> Response {
    login_form(&app, None)
}

fn login_form(app: &App, error: Option<&AppError>) -> Response {
    let mut body = String::from(
        "<main class=\"narrow\"><h1>rustiphy server</h1>\
         <form method=\"post\" action=\"/admin/login\">\
         <label>Operator token or admin API key\
         <input type=\"password\" name=\"token\" autocomplete=\"current-password\" required autofocus></label>\
         <button>Sign in</button></form>",
    );
    if app.sso.is_some() {
        body.push_str("<p><a href=\"/auth/oidc/login\">Sign in with SSO</a></p>");
    }
    body.push_str("</main>");
    page("Sign in", error, &body)
}

async fn login(
    State(app): State<Arc<App>>,
    Extension(client): Extension<Client>,
    headers: HeaderMap,
    Form(fields): Form<Fields>,
) -> Response {
    let who = (|| {
        // Another site must not sign a visitor in to an account of its choice.
        if headers
            .get("sec-fetch-site")
            .is_some_and(|v| v == "cross-site")
        {
            return Err(AppError::Forbidden("sign in from this page"));
        }
        let token = fields.get("token").map_or("", |t| t.trim());
        if same(token, app.config.secrets.admin_token.expose()) {
            return Ok(Who::Operator);
        }
        let key = authenticate(&app, &client, token)?;
        if !key.grant.permissions.contains(&Permission::Admin) {
            return Err(AppError::Forbidden(
                "this key does not have the admin permission",
            ));
        }
        Ok(Who::Key(key.id))
    })();
    match who {
        Ok(who) => signed_in(&app, who),
        Err(e) => login_form(&app, Some(&e)),
    }
}

fn signed_in(app: &App, who: Who) -> Response {
    let token = app.sessions.open(who);
    let cookie = |path| set_cookie(app, SESSION, &token, path, SESSION_LIFE);
    let cookies = (cookie("/admin"), cookie(CHECKOUT));
    (cookies, Redirect::to("/admin")).into_response()
}

async fn logout(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Form(fields): Form<Fields>,
) -> Response {
    if let Ok(user) = user(&app, &headers) {
        if let Err(e) = check_csrf(&user, &fields) {
            return login_form(&app, Some(&e));
        }
        app.sessions
            .close(cookie(&headers, SESSION).unwrap_or_default());
    }
    let gone = |path| set_cookie(&app, SESSION, "", path, Duration::ZERO);
    ((gone("/admin"), gone(CHECKOUT)), to_login()).into_response()
}

async fn sso_begin(State(app): State<Arc<App>>) -> Result<Response, AppError> {
    let sso = app.sso.as_ref().ok_or(AppError::NotFound("page"))?;
    let (state, url) = sso.begin().await?;
    let life = Duration::from_secs(600);
    let cookie = set_cookie(&app, SSO_STATE, &state, "/auth", life);
    Ok((cookie, Redirect::to(&url)).into_response())
}

#[derive(Deserialize)]
struct Callback {
    #[serde(default)]
    state: String,
    #[serde(default)]
    code: String,
}

async fn sso_finish(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Query(back): Query<Callback>,
) -> Response {
    let who = async {
        let sso = app.sso.as_ref().ok_or(AppError::NotFound("page"))?;
        let state = cookie(&headers, SSO_STATE).unwrap_or_default();
        let (email, rule) = sso.finish(&back.state, state, &back.code).await?;
        app.store.sign_in(&rule.org, &email, rule.role)?;
        Ok(Who::Member {
            org: rule.org.clone(),
            email,
        })
    };
    match who.await {
        Ok(who) => signed_in(&app, who),
        Err(e) => {
            if let AppError::Internal(cause) = &e {
                crate::log("error", serde_json::json!({ "cause": cause }));
            }
            login_form(&app, Some(&e))
        }
    }
}

// Pages

async fn home(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    match user(&app, &headers) {
        Ok(User { org: Some(org), .. }) => {
            Redirect::to(&format!("/admin/orgs/{org}")).into_response()
        }
        Ok(user) => operator_page(&app, &user, None),
        Err(AppError::Unauthorized) => to_login(),
        Err(e) => e.into_response(),
    }
}

async fn create_org(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Form(fields): Form<Fields>,
) -> Response {
    let user = match user(&app, &headers) {
        Ok(user) if user.is_operator() => user,
        Ok(_) => return AppError::Forbidden("only the operator does this").into_response(),
        Err(_) => return to_login(),
    };
    let name = text(&fields, "name");
    let done = check_csrf(&user, &fields).and_then(|()| {
        app.store
            .create_org(name, text(&fields, "owner"), plan(&fields)?)
    });
    match done {
        Ok(()) => Redirect::to(&format!("/admin/orgs/{name}")).into_response(),
        Err(e) => operator_page(&app, &user, Some(&e)),
    }
}

async fn org_page(
    State(app): State<Arc<App>>,
    Path(org): Path<String>,
    headers: HeaderMap,
) -> Response {
    match user(&app, &headers) {
        Ok(user) => {
            let token = cookie(&headers, SESSION).unwrap_or_default();
            let secret = app.sessions.take_flash(token, &org);
            show_org(&app, &user, &org, None, secret.as_deref())
        }
        Err(AppError::Unauthorized) => to_login(),
        Err(e) => e.into_response(),
    }
}

/// Every change of an organization: one form, one action.
async fn act(
    State(app): State<Arc<App>>,
    Path((org, action)): Path<(String, String)>,
    headers: HeaderMap,
    Form(fields): Form<Fields>,
) -> Response {
    let user = match user(&app, &headers) {
        Ok(user) => user,
        Err(AppError::Unauthorized) => return to_login(),
        Err(e) => return e.into_response(),
    };
    match apply(&app, &user, &org, &action, &fields) {
        Ok(secret) => {
            // Shown by the next page: reloading an answer would repeat the action.
            if let Some(secret) = secret {
                let token = cookie(&headers, SESSION).unwrap_or_default();
                app.sessions.flash(token, &org, secret);
            }
            Redirect::to(&format!("/admin/orgs/{org}")).into_response()
        }
        Err(e) => show_org(&app, &user, &org, Some(&e), None),
    }
}

fn text<'a>(fields: &'a Fields, name: &str) -> &'a str {
    fields.get(name).map_or("", |v| v.trim())
}

fn plan(fields: &Fields) -> Result<Plan, AppError> {
    Plan::parse(text(fields, "plan")).ok_or_else(|| AppError::invalid("unknown plan"))
}

/// Performs an action and returns what must be shown once, as HTML.
fn apply(
    app: &Arc<App>,
    user: &User,
    org: &str,
    action: &str,
    fields: &Fields,
) -> Result<Option<String>, AppError> {
    check_csrf(user, fields)?;
    user.enter(app, org)?;
    let needed = match action {
        "sync" => Role::Developer,
        "set-plan" => Role::Owner,
        _ => Role::Admin,
    };
    if user.role < needed || action == "set-plan" && !user.is_operator() {
        return Err(AppError::Forbidden("your role does not allow this"));
    }
    let (store, actor) = (&app.store, user.actor.as_str());
    let field = |name| text(fields, name);
    let repo = || RepoKey {
        org: org.to_owned(),
        workspace: field("workspace").to_owned(),
        repo: field("repo").to_owned(),
    };
    match action {
        "sync" => drop(sync::enqueue(app, repo(), actor)?),
        "set-plan" => {
            let suspended = fields.contains_key("suspended");
            store.set_plan(org, actor, plan(fields)?, suspended)?;
        }
        "add-workspace" => store.add_workspace(org, actor, field("workspace"))?,
        "remove-workspace" => {
            let workspace = field("workspace");
            store.remove_workspace(org, actor, workspace)?;
            sync::clean_up(app, org.to_owned(), workspace.to_owned(), None);
        }
        "add-repo" => {
            let remote = git::check_remote(&app.config, field("remote"))?;
            let branch = Some(field("branch"))
                .filter(|b| !b.is_empty())
                .unwrap_or("main");
            git::check_branch(branch)?;
            store.add_repo(&repo(), actor, &remote, branch)?;
            // On a plan without hosted syncs the repository is only declared.
            match sync::enqueue(app, repo(), actor) {
                Ok(_) | Err(AppError::PlanRequired | AppError::Suspended | AppError::Quota(_)) => {}
                Err(e) => return Err(e),
            }
        }
        "remove-repo" => {
            let key = repo();
            store.remove_repo(&key, actor)?;
            sync::clean_up(app, key.org, key.workspace, Some(key.repo));
        }
        "set-member" => {
            let role =
                Role::parse(field("role")).ok_or_else(|| AppError::invalid("unknown role"))?;
            store.set_member(org, actor, user.role, field("email"), role)?;
        }
        "remove-member" => store.remove_member(org, actor, user.role, field("email"))?,
        "create-key" => {
            let days = match field("days") {
                "" => None,
                days => Some(
                    days.parse()
                        .map_err(|_| AppError::invalid("the lifetime is a number of days"))?,
                ),
            };
            let token = store.create_key(org, actor, grant(fields), days)?;
            return Ok(Some(new_key(&token)));
        }
        "rotate-key" => {
            let token = store.rotate_key(org, actor, field("id"))?;
            return Ok(Some(new_key(&token)));
        }
        "revoke-key" => store.revoke_key(org, actor, field("id"))?,
        "add-webhook" => {
            let host = GitHost::parse(field("host"))
                .ok_or_else(|| AppError::invalid("unknown git host"))?;
            let new = store.add_integration(org, actor, host)?;
            return Ok(Some(format!(
                "<p>Payload URL</p><code>{}/webhooks/{}?id={}</code>\
                 <p>Secret, shown once</p><code>{}</code>\
                 <p>Content type application/json, push events only.</p>",
                esc(&app.config.public_url),
                host.as_str(),
                new.id,
                webhook::secret(app, &new.id),
            )));
        }
        "remove-webhook" => store.remove_integration(org, actor, field("id"))?,
        _ => return Err(AppError::NotFound("action")),
    }
    Ok(None)
}

fn grant(fields: &Fields) -> Grant {
    let repos: BTreeSet<String> = text(fields, "repos")
        .split([',', ' '])
        .filter(|r| !r.is_empty())
        .map(str::to_owned)
        .collect();
    Grant {
        name: text(fields, "name").to_owned(),
        permissions: Permission::ALL
            .into_iter()
            .filter(|p| fields.contains_key(p.as_str()))
            .collect(),
        workspace: Some(text(fields, "workspace").to_owned()).filter(|w| !w.is_empty()),
        repos: Some(repos).filter(|r| !r.is_empty()),
    }
}

fn new_key(token: &str) -> String {
    format!("<p>API key, shown once: store it now.</p><code>{token}</code>")
}

// HTML

fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

pub fn page(title: &str, error: Option<&AppError>, body: &str) -> Response {
    let status = error.map_or(StatusCode::OK, AppError::status);
    let alert = error.map_or(String::new(), |e| {
        format!(
            "<p class=\"alert\" role=\"alert\">{}</p>",
            esc(&e.to_string())
        )
    });
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{} | rustiphy</title><link rel=\"stylesheet\" href=\"/admin/style.css\">\
         </head><body>{alert}{body}</body></html>",
        esc(title)
    );
    let csp = [(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    )];
    (status, csp, Html(html)).into_response()
}

/// Forms of one organization, or of the server when `org` is empty.
struct Forms<'a> {
    org: &'a str,
    csrf: &'a str,
}

impl Forms<'_> {
    fn form(&self, action: &str, inner: &str) -> String {
        format!(
            "<form method=\"post\" action=\"/admin/orgs/{}/{action}\">\
             <input type=\"hidden\" name=\"csrf\" value=\"{}\">{inner}</form>",
            self.org, self.csrf
        )
    }

    /// A button carrying its target in hidden fields.
    fn button(&self, action: &str, label: &str, target: &[(&str, &str)]) -> String {
        let mut inner = String::new();
        for (name, value) in target {
            let _ = write!(
                inner,
                "<input type=\"hidden\" name=\"{name}\" value=\"{}\">",
                esc(value)
            );
        }
        let subject = target.last().map_or("", |(_, v)| v);
        let _ = write!(
            inner,
            "<button class=\"small\" aria-label=\"{label} {}\">{label}</button>",
            esc(subject)
        );
        self.form(action, &inner)
    }
}

fn header_bar(user: &User, title: &str) -> String {
    let back = if user.is_operator() {
        "<a href=\"/admin\">All organizations</a>"
    } else {
        ""
    };
    format!(
        "<header><h1>{}</h1>{back}<span>{}, {}</span>\
         <form method=\"post\" action=\"/admin/logout\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <button class=\"small\">Sign out</button></form></header>",
        esc(title),
        esc(&user.actor),
        user.role.as_str(),
        user.csrf
    )
}

fn table(caption: &str, heads: &[&str], rows: &str) -> String {
    if rows.is_empty() {
        return "<p class=\"muted\">None yet.</p>".to_owned();
    }
    let heads: String = heads
        .iter()
        .map(|h| format!("<th scope=\"col\">{h}</th>"))
        .collect();
    format!(
        "<div class=\"scroll\"><table><caption>{caption}</caption>\
         <thead><tr>{heads}</tr></thead><tbody>{rows}</tbody></table></div>"
    )
}

fn plan_options(current: Plan) -> String {
    let option = |p: Plan| {
        format!(
            "<option value=\"{0}\"{1}>{0}, {2} EUR per month</option>",
            p.as_str(),
            if p == current { " selected" } else { "" },
            p.euros_per_month()
        )
    };
    Plan::ALL.map(option).concat()
}

fn ago(at: u64) -> String {
    match now().saturating_sub(at) {
        _ if at == 0 => "never".to_owned(),
        s @ 0..60 => format!("{s} s ago"),
        s @ 60..3600 => format!("{} min ago", s / 60),
        s @ 3600..86_400 => format!("{} h ago", s / 3600),
        s => format!("{} d ago", s / 86_400),
    }
}

fn operator_page(app: &App, user: &User, error: Option<&AppError>) -> Response {
    let orgs = match app.store.orgs() {
        Ok(orgs) => orgs,
        Err(e) => return e.into_response(),
    };
    let rows: String = orgs
        .iter()
        .map(|o| {
            let repos: usize = o.workspaces.values().map(|w| w.repos.len()).sum();
            format!(
                "<tr><td><a href=\"/admin/orgs/{0}\">{0}</a></td><td>{1}{2}</td><td>{3}</td><td>{4}</td></tr>",
                o.slug,
                o.plan.as_str(),
                if o.suspended { ", suspended" } else { "" },
                o.members.len(),
                repos
            )
        })
        .collect();
    let body = format!(
        "{}<main><section><h2>Organizations</h2>{}</section>\
         <section><h2>New organization</h2><form method=\"post\" action=\"/admin/orgs\">\
         <input type=\"hidden\" name=\"csrf\" value=\"{}\">\
         <label>Name <input name=\"name\" pattern=\"[a-z0-9][a-z0-9_\\-]*\" maxlength=\"64\" required></label>\
         <label>Owner email <input type=\"email\" name=\"owner\" required></label>\
         <label>Plan <select name=\"plan\">{}</select></label>\
         <button>Create</button></form></section></main>",
        header_bar(user, "rustiphy server"),
        table(
            "Organizations of this server",
            &["Name", "Plan", "Members", "Repositories"],
            &rows
        ),
        user.csrf,
        plan_options(Plan::Pro)
    );
    page("Organizations", error, &body)
}

fn show_org(
    app: &App,
    user: &User,
    name: &str,
    error: Option<&AppError>,
    secret: Option<&str>,
) -> Response {
    let html = user
        .enter(app, name)
        .and_then(|org| org_html(app, user, &org, secret));
    match html {
        Ok(body) => page(name, error, &body),
        Err(e) => page("Error", Some(&e), "<p><a href=\"/admin\">Back</a></p>"),
    }
}

fn org_html(app: &App, user: &User, org: &Org, secret: Option<&str>) -> Result<String, AppError> {
    let forms = Forms {
        org: &org.slug,
        csrf: &user.csrf,
    };
    let admin = user.role >= Role::Admin;
    let mut body = header_bar(user, &org.slug);
    body.push_str("<main>");
    if let Some(secret) = secret {
        let _ = write!(
            body,
            "<section class=\"secret\" role=\"status\">{secret}</section>"
        );
    }

    // Plan and quotas
    let _ = write!(
        body,
        "<section><h2>Plan</h2><p>{}, {} EUR per month{}{}</p>",
        org.plan.as_str(),
        org.plan.euros_per_month(),
        if org.suspended {
            ". <strong>Suspended: queries and syncs are stopped.</strong>"
        } else {
            ""
        },
        if app.config.edition == Edition::SelfHostedUnlimited {
            ". This server applies no limit."
        } else {
            ""
        }
    );
    body.push_str("<div class=\"gauges\">");
    for u in app.store.used(org)? {
        let label = u.resource.label();
        let over = u.limit.is_some_and(|limit| u.used > limit);
        let (shown, meter) = match u.limit {
            // Only an `optimum` below `low` makes browsers draw a full bar as bad.
            Some(limit) if over => (
                format!("{} / {limit}", u.used),
                format!(
                    "<meter aria-label=\"{label}, over the limit\" min=\"0\" max=\"1\" \
                     low=\"0.1\" high=\"0.2\" optimum=\"0\" value=\"1\"></meter>"
                ),
            ),
            Some(limit) => (
                format!("{} / {limit}", u.used),
                format!(
                    "<meter aria-label=\"{label}\" min=\"0\" max=\"{0}\" high=\"{1}\" value=\"{2}\"></meter>",
                    limit.max(1),
                    limit as f64 * 0.8,
                    u.used
                ),
            ),
            None => (format!("{} / no limit", u.used), String::new()),
        };
        let class = if over { " class=\"failed\"" } else { "" };
        let _ = write!(
            body,
            "<div><span>{label}</span><b{class}>{shown}</b>{meter}</div>"
        );
    }
    app.flush_usage();
    let usage = app.store.usage(&org.slug)?;
    let _ = write!(
        body,
        "<div><span>MCP calls</span><b>{}</b></div>\
         <div><span>tokens saved, estimate</span><b>{}</b></div></div>",
        usage.mcp_calls, usage.tokens_saved
    );
    if user.is_operator() {
        let inner = format!(
            "<label>Plan <select name=\"plan\">{}</select></label>\
             <label class=\"check\"><input type=\"checkbox\" name=\"suspended\"{}> Suspended</label>\
             <button>Change plan</button>",
            plan_options(org.plan),
            if org.suspended { " checked" } else { "" }
        );
        body.push_str(&forms.form("set-plan", &inner));
    }
    body.push_str("</section>");

    repositories(&mut body, &forms, org, user);
    members(&mut body, &forms, org, admin);
    if admin {
        keys(&mut body, &forms, app, org)?;
        webhooks(&mut body, &forms, app, org)?;
    }

    let mut rows = String::new();
    for a in app.store.audit_log(&org.slug, AUDIT_SHOWN)? {
        let _ = write!(
            rows,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            ago(a.at),
            esc(&a.actor),
            esc(&a.action),
            esc(&a.target),
            esc(&a.outcome)
        );
    }
    let _ = write!(
        body,
        "<section><h2>Activity</h2>{}</section></main>",
        table(
            "Latest changes and syncs",
            &["When", "Who", "Action", "Target", "Result"],
            &rows
        )
    );
    Ok(body)
}

fn workspace_options(org: &Org, all: &str) -> String {
    let names = org
        .workspaces
        .keys()
        .map(|w| format!("<option value=\"{w}\">{w}</option>"));
    std::iter::once(all.to_owned()).chain(names).collect()
}

fn repositories(body: &mut String, forms: &Forms<'_>, org: &Org, user: &User) {
    let admin = user.role >= Role::Admin;
    body.push_str("<section><h2>Workspaces</h2>");
    for (name, ws) in &org.workspaces {
        let mut rows = String::new();
        for (repo, r) in &ws.repos {
            let target = [("workspace", name.as_str()), ("repo", repo.as_str())];
            let mut actions = String::new();
            if user.role >= Role::Developer {
                actions.push_str(&forms.button("sync", "Sync", &target));
            }
            if admin {
                actions.push_str(&forms.button("remove-repo", "Remove", &target));
            }
            let class = match r.sync.status {
                SyncStatus::Ok => "ok",
                SyncStatus::Failed => "failed",
                _ => "muted",
            };
            // On success, `detail` already is the commit.
            let serving = match (r.sync.status, &r.sync.commit) {
                (SyncStatus::Failed, Some(commit)) => {
                    let short: String = commit.chars().take(12).collect();
                    format!(" (queries still use {})", esc(&short))
                }
                _ => String::new(),
            };
            let _ = write!(
                rows,
                "<tr><td>{repo}</td><td>{}</td><td>{}</td>\
                 <td><span class=\"{class}\">{}</span> {}{serving}</td><td>{}</td><td>{actions}</td></tr>",
                esc(&r.remote),
                esc(&r.branch),
                r.sync.status.as_str(),
                esc(&r.sync.detail),
                ago(r.sync.at)
            );
        }
        let remove = if admin {
            forms.button("remove-workspace", "Remove", &[("workspace", name)])
        } else {
            String::new()
        };
        let _ = write!(
            body,
            "<h3>{name}{remove}</h3>{}",
            table(
                &format!("Repositories of {name}"),
                &["Name", "Remote", "Branch", "Last sync", "When", "Actions"],
                &rows
            )
        );
    }
    if admin {
        body.push_str(&forms.form(
            "add-workspace",
            "<label>New workspace <input name=\"workspace\" pattern=\"[a-z0-9][a-z0-9_\\-]*\" maxlength=\"64\" required></label>\
             <button>Add workspace</button>",
        ));
        if !org.workspaces.is_empty() {
            let inner = format!(
                "<label>Workspace <select name=\"workspace\">{}</select></label>\
                 <label>Repository name <input name=\"repo\" pattern=\"[a-z0-9][a-z0-9_\\-]*\" maxlength=\"64\" required></label>\
                 <label>Remote <input name=\"remote\" placeholder=\"https://github.com/acme/api\" required></label>\
                 <label>Branch <input name=\"branch\" value=\"main\"></label>\
                 <button>Add repository</button>",
                workspace_options(org, "")
            );
            body.push_str(&forms.form("add-repo", &inner));
        }
    }
    body.push_str("</section>");
}

fn members(body: &mut String, forms: &Forms<'_>, org: &Org, admin: bool) {
    let mut rows = String::new();
    for (email, role) in &org.members {
        let remove = if admin {
            forms.button("remove-member", "Remove", &[("email", email)])
        } else {
            String::new()
        };
        let _ = write!(
            rows,
            "<tr><td>{}</td><td>{}</td><td>{remove}</td></tr>",
            esc(email),
            role.as_str()
        );
    }
    let _ = write!(
        body,
        "<section><h2>Members</h2>{}",
        table("Members", &["Email", "Role", "Actions"], &rows)
    );
    if admin {
        let roles: String = Role::ALL
            .map(|r| format!("<option>{}</option>", r.as_str()))
            .concat();
        let inner = format!(
            "<label>Email <input type=\"email\" name=\"email\" required></label>\
             <label>Role <select name=\"role\">{roles}</select></label>\
             <button>Add or change</button>"
        );
        body.push_str(&forms.form("set-member", &inner));
    }
    body.push_str("</section>");
}

fn keys(body: &mut String, forms: &Forms<'_>, app: &App, org: &Org) -> Result<(), AppError> {
    let mut rows = String::new();
    for k in app.store.keys(&org.slug)? {
        let rights: Vec<&str> = k.grant.permissions.iter().map(|p| p.as_str()).collect();
        let scope = match (&k.grant.workspace, &k.grant.repos) {
            (None, _) => "every workspace".to_owned(),
            (Some(w), None) => w.clone(),
            (Some(w), Some(repos)) => {
                let repos: Vec<&str> = repos.iter().map(String::as_str).collect();
                format!("{w}: {}", repos.join(", "))
            }
        };
        let expires = match k.expires {
            None => "never".to_owned(),
            Some(_) if !k.is_active() => "expired".to_owned(),
            Some(at) => format!("in {} d", (at - now()).div_ceil(86_400)),
        };
        let target = [("id", k.id.as_str())];
        let _ = write!(
            rows,
            "<tr><td>{}</td><td><code>{}</code></td><td>{}</td><td>{}</td><td>{expires}</td><td>{}{}</td></tr>",
            esc(&k.grant.name),
            k.id,
            rights.join(", "),
            esc(&scope),
            forms.button("rotate-key", "Rotate", &target),
            forms.button("revoke-key", "Revoke", &target)
        );
    }
    let checks: String = Permission::ALL
        .map(|p| {
            format!(
                "<label class=\"check\"><input type=\"checkbox\" name=\"{0}\"{1}> {0}</label>",
                p.as_str(),
                if p == Permission::Read {
                    " checked"
                } else {
                    ""
                }
            )
        })
        .concat();
    let inner = format!(
        "<label>Name <input name=\"name\" maxlength=\"100\" required></label>{checks}\
         <label>Workspace <select name=\"workspace\">{}</select></label>\
         <label>Repositories, all if empty <input name=\"repos\" placeholder=\"api, web\"></label>\
         <label>Days before it expires, never if empty <input name=\"days\" inputmode=\"numeric\"></label>\
         <button>Create key</button>",
        workspace_options(org, "<option value=\"\">every workspace</option>")
    );
    let _ = write!(
        body,
        "<section><h2>API keys</h2>{}{}</section>",
        table(
            "API keys",
            &["Name", "Id", "Permissions", "Scope", "Expires", "Actions"],
            &rows
        ),
        forms.form("create-key", &inner)
    );
    Ok(())
}

fn webhooks(body: &mut String, forms: &Forms<'_>, app: &App, org: &Org) -> Result<(), AppError> {
    let mut rows = String::new();
    for i in app.store.integrations(&org.slug)? {
        let _ = write!(
            rows,
            "<tr><td>{0}</td><td><code>/webhooks/{0}?id={1}</code></td><td>{2}</td></tr>",
            i.host.as_str(),
            i.id,
            forms.button("remove-webhook", "Remove", &[("id", &i.id)])
        );
    }
    let _ = write!(
        body,
        "<section><h2>Webhooks</h2>{}{}</section>",
        table("Webhooks", &["Host", "Path", "Actions"], &rows),
        forms.form(
            "add-webhook",
            "<label>Host <select name=\"host\"><option>github</option><option>gitlab</option></select></label>\
             <button>Add webhook</button>"
        )
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_identity_signing_in_often_does_not_sign_out_the_operator() {
        let sessions = Sessions::default();
        let operator = sessions.open(Who::Operator);
        let attacker = || Who::Key("key-a".to_owned());
        for _ in 0..MAX_SESSIONS + 1 {
            sessions.open(attacker());
        }
        assert!(sessions.get(&operator).is_some());
        let all = sessions.open.lock().unwrap();
        assert!(all.len() <= MAX_SESSIONS);
        let held = all.values().filter(|s| s.who.same_as(&attacker())).count();
        assert_eq!(held, MAX_SESSIONS_PER_WHO);
    }

    #[test]
    fn a_full_table_drops_only_its_oldest_session() {
        let sessions = Sessions::default();
        let first = sessions.open(Who::Key("key-0".to_owned()));
        for i in 1..MAX_SESSIONS {
            sessions.open(Who::Key(format!("key-{i}")));
        }
        assert_eq!(sessions.open.lock().unwrap().len(), MAX_SESSIONS);

        // Sessions opened within one clock tick share an instant, so make the
        // first one clearly the oldest. A fresh machine may have no such instant.
        if let Some(old) = Instant::now().checked_sub(Duration::from_secs(60)) {
            let digest = sha256(first.as_bytes());
            sessions.open.lock().unwrap().get_mut(&digest).unwrap().since = old;
            sessions.open(Who::Key("key-new".to_owned()));
            assert!(sessions.get(&first).is_none());
            assert_eq!(sessions.open.lock().unwrap().len(), MAX_SESSIONS);
        }
    }

    #[test]
    fn a_flash_is_shown_once_soon_and_to_its_session_and_organization() {
        let sessions = Sessions::default();
        sessions.flash("one", "acme", "secret".to_owned());
        assert_eq!(sessions.take_flash("two", "acme"), None);
        assert_eq!(sessions.take_flash("one", "globex"), None);
        assert_eq!(sessions.take_flash("one", "acme").unwrap(), "secret");
        assert_eq!(sessions.take_flash("one", "acme"), None);

        // A fresh machine has no instant that far back: nothing to check then.
        if let Some(old) = Instant::now().checked_sub(FLASH_LIFE) {
            sessions.flash("one", "acme", "secret".to_owned());
            for (_, at) in sessions.flashes.lock().unwrap().values_mut() {
                *at = old;
            }
            assert_eq!(sessions.take_flash("one", "acme"), None);
        }
    }
}
