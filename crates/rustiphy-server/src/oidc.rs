//! Single sign-on: OpenID Connect authorization code flow with PKCE.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::Url;
use serde::Deserialize;

use crate::config::{DomainRule, OidcConfig, is_safe_endpoint};
use crate::crypto::{random_hex, same, sha256};
use crate::error::AppError;
use crate::tenant::now;

/// How long someone has to sign in at the provider.
const PENDING: Duration = Duration::from_secs(600);
const MAX_PENDING: usize = 1000;
/// Attempts one client may have pending.
const MAX_PER_CLIENT: usize = 20;
/// How long the provider's description of itself is reused.
const DISCOVERY_LIFE: Duration = Duration::from_secs(300);
/// Tolerated difference between the clocks, in seconds.
const SKEW: u64 = 60;

pub type Pending<'a, T> = Pin<Box<dyn Future<Output = Result<T, AppError>> + Send + 'a>>;

/// What one sign-in attempt must prove when it comes back.
#[derive(Clone)]
pub struct Attempt {
    pub nonce: String,
    /// PKCE secret: a stolen code is worthless without it.
    pub verifier: String,
}

/// Someone who proves email addresses.
pub trait IdentityProvider: Send + Sync {
    /// Where to send the browser.
    fn authorize_url<'a>(
        &'a self,
        state: &'a str,
        attempt: &'a Attempt,
        redirect_uri: &'a str,
    ) -> Pending<'a, String>;

    /// The verified email address behind an authorization code.
    fn email<'a>(
        &'a self,
        code: &'a str,
        attempt: &'a Attempt,
        redirect_uri: &'a str,
    ) -> Pending<'a, String>;
}

pub struct Sso {
    provider: Box<dyn IdentityProvider>,
    domains: Vec<DomainRule>,
    redirect_uri: String,
    /// By state: the attempt, when it began and which client asked.
    attempts: Mutex<HashMap<String, (Attempt, Instant, String)>>,
}

impl Sso {
    pub fn new(config: &OidcConfig, public_url: &str) -> anyhow::Result<Self> {
        Ok(Self {
            provider: Box::new(Oidc::new(config)?),
            domains: config.domains.clone(),
            redirect_uri: format!("{public_url}/auth/oidc/callback"),
            attempts: Mutex::default(),
        })
    }

    /// Starts a sign-in: the state to keep in a cookie, and where to go.
    pub async fn begin(&self, client: &str) -> Result<(String, String), AppError> {
        let state = random_hex::<32>();
        let attempt = Attempt {
            nonce: random_hex::<32>(),
            verifier: random_hex::<32>(),
        };
        let url = self
            .provider
            .authorize_url(&state, &attempt, &self.redirect_uri)
            .await?;
        let mut attempts = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
        attempts.retain(|_, (_, at, _)| at.elapsed() < PENDING);
        // Refusing would let one client lock everyone out: the oldest attempt
        // makes room instead, of this client first.
        let own = attempts.values().filter(|a| a.2 == client).count();
        if own >= MAX_PER_CLIENT || attempts.len() >= MAX_PENDING {
            let oldest = attempts
                .iter()
                .filter(|(_, a)| own < MAX_PER_CLIENT || a.2 == client)
                .min_by_key(|(_, a)| a.1)
                .map(|(state, _)| state.clone());
            if let Some(oldest) = oldest {
                attempts.remove(&oldest);
            }
        }
        let pending = (attempt, Instant::now(), client.to_owned());
        attempts.insert(state.clone(), pending);
        Ok((state, url))
    }

    /// Ends a sign-in. `cookie` ties it to the browser that began it.
    pub async fn finish(
        &self,
        state: &str,
        cookie: &str,
        code: &str,
    ) -> Result<(String, &DomainRule), AppError> {
        if !same(state, cookie) {
            return Err(AppError::Unauthorized);
        }
        let found = self
            .attempts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(state);
        let (attempt, ..) = found
            .filter(|(_, at, _)| at.elapsed() < PENDING)
            .ok_or(AppError::Unauthorized)?;
        let email = self
            .provider
            .email(code, &attempt, &self.redirect_uri)
            .await?;
        let rule = email
            .rsplit_once('@')
            .and_then(|(_, d)| {
                self.domains
                    .iter()
                    .find(|r| r.domain.eq_ignore_ascii_case(d))
            })
            .ok_or(AppError::Forbidden(
                "no organization accepts this email domain",
            ))?;
        Ok((email, rule))
    }
}

struct Oidc {
    config: OidcConfig,
    http: reqwest::Client,
    discovered: Mutex<Option<(Instant, Discovery)>>,
}

#[derive(Clone, Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
}

#[derive(Deserialize)]
struct Tokens {
    id_token: String,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: Audience,
    azp: Option<String>,
    exp: u64,
    nonce: Option<String>,
    email: Option<String>,
    #[serde(default)]
    email_verified: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

fn unreachable(e: impl std::fmt::Display) -> AppError {
    AppError::Internal(format!("identity provider: {e}"))
}

impl Oidc {
    fn new(config: &OidcConfig) -> anyhow::Result<Self> {
        Ok(Self {
            config: config.clone(),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()?,
            discovered: Mutex::default(),
        })
    }

    async fn discover(&self) -> Result<Discovery, AppError> {
        let fresh = self
            .discovered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .filter(|(at, _)| at.elapsed() < DISCOVERY_LIFE)
            .map(|(_, found)| found.clone());
        if let Some(found) = fresh {
            return Ok(found);
        }
        let issuer = &self.config.issuer;
        let url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let found: Discovery = self
            .http
            .get(url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(unreachable)?
            .json()
            .await
            .map_err(unreachable)?;
        if found.issuer != *issuer {
            return Err(unreachable("it announces another issuer"));
        }
        if !is_safe_endpoint(&found.token_endpoint)
            || !is_safe_endpoint(&found.authorization_endpoint)
        {
            return Err(unreachable("its endpoints do not use https"));
        }
        let mut cached = self.discovered.lock().unwrap_or_else(|e| e.into_inner());
        *cached = Some((Instant::now(), found.clone()));
        Ok(found)
    }

    async fn exchange(
        &self,
        code: &str,
        attempt: &Attempt,
        redirect_uri: &str,
    ) -> Result<String, AppError> {
        let endpoints = self.discover().await?;
        let (id, secret) = (
            self.config.client_id.as_str(),
            self.config.client_secret.expose(),
        );
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", id),
            ("code_verifier", &attempt.verifier),
        ];
        // The specification's default is `client_secret_basic`.
        let methods = &endpoints.token_endpoint_auth_methods_supported;
        let basic = methods.is_empty() || methods.iter().any(|m| m == "client_secret_basic");
        let mut request = self.http.post(&endpoints.token_endpoint);
        if basic {
            request = request.basic_auth(id, Some(secret));
        } else {
            form.push(("client_secret", secret));
        }
        let response = request.form(&form).send().await.map_err(unreachable)?;
        if response.status().is_client_error() {
            return Err(AppError::Unauthorized);
        }
        let tokens: Tokens = response
            .error_for_status()
            .map_err(unreachable)?
            .json()
            .await
            .map_err(unreachable)?;
        let claims = claims(&tokens.id_token)
            .ok_or_else(|| unreachable("its identity token is not readable"))?;
        check(claims, &self.config, &attempt.nonce)
    }
}

/// Content of an identity token. Its signature is not checked: the token comes
/// straight from the token endpoint over TLS, which OpenID Connect Core
/// 3.1.3.7 accepts as proof of its origin. Never use this on a token received
/// any other way.
fn claims(token: &str) -> Option<Claims> {
    let payload = token.split('.').nth(1)?;
    let payload = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&payload).ok()
}

fn check(claims: Claims, config: &OidcConfig, nonce: &str) -> Result<String, AppError> {
    let id = &config.client_id;
    let for_us = match &claims.aud {
        Audience::One(aud) => aud == id,
        Audience::Many(all) => {
            all.contains(id) && (all.len() == 1 || claims.azp.as_ref() == Some(id))
        }
    };
    let valid = claims.iss == config.issuer
        && for_us
        && claims.exp + SKEW > now()
        && claims.nonce.is_some_and(|n| same(&n, nonce));
    if !valid {
        return Err(AppError::Unauthorized);
    }
    claims
        .email
        .filter(|_| claims.email_verified)
        .map(|e| e.to_lowercase())
        .ok_or(AppError::Forbidden(
            "the identity provider does not vouch for an email address",
        ))
}

impl IdentityProvider for Oidc {
    fn authorize_url<'a>(
        &'a self,
        state: &'a str,
        attempt: &'a Attempt,
        redirect_uri: &'a str,
    ) -> Pending<'a, String> {
        Box::pin(async move {
            let endpoints = self.discover().await?;
            let challenge = URL_SAFE_NO_PAD.encode(sha256(attempt.verifier.as_bytes()));
            let mut url = Url::parse(&endpoints.authorization_endpoint).map_err(unreachable)?;
            url.query_pairs_mut().extend_pairs([
                ("response_type", "code"),
                ("scope", "openid email"),
                ("client_id", &self.config.client_id),
                ("redirect_uri", redirect_uri),
                ("state", state),
                ("nonce", &attempt.nonce),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
            ]);
            Ok(url.into())
        })
    }

    fn email<'a>(
        &'a self,
        code: &'a str,
        attempt: &'a Attempt,
        redirect_uri: &'a str,
    ) -> Pending<'a, String> {
        Box::pin(self.exchange(code, attempt, redirect_uri))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::Secret;

    struct Nobody;

    impl IdentityProvider for Nobody {
        fn authorize_url<'a>(
            &'a self,
            _: &'a str,
            _: &'a Attempt,
            _: &'a str,
        ) -> Pending<'a, String> {
            Box::pin(async { Ok(String::new()) })
        }

        fn email<'a>(&'a self, _: &'a str, _: &'a Attempt, _: &'a str) -> Pending<'a, String> {
            Box::pin(async { Err(AppError::Unauthorized) })
        }
    }

    #[tokio::test]
    async fn one_client_cannot_crowd_out_the_others() {
        let sso = Sso {
            provider: Box::new(Nobody),
            domains: Vec::new(),
            redirect_uri: String::new(),
            attempts: Mutex::default(),
        };
        let (victim, _) = sso.begin("a").await.unwrap();
        for _ in 0..MAX_PENDING + 10 {
            sso.begin("b").await.unwrap();
        }
        let attempts = sso.attempts.lock().unwrap();
        assert!(attempts.contains_key(&victim));
        assert_eq!(attempts.len(), MAX_PER_CLIENT + 1);
    }

    #[test]
    fn a_token_for_someone_else_or_another_attempt_is_refused() {
        let config = OidcConfig {
            issuer: "https://id.example".to_owned(),
            client_id: "rustiphy".to_owned(),
            client_secret_env: String::new(),
            client_secret: Secret::default(),
            domains: Vec::new(),
        };
        let good = json!({
            "iss": "https://id.example", "aud": "rustiphy", "exp": now() + 60, "nonce": "n",
            "email": "Ada@Acme.test", "email_verified": true,
        });
        let try_with = |field: &str, value: serde_json::Value| {
            let mut c = good.clone();
            c[field] = value;
            let token = format!("h.{}.s", URL_SAFE_NO_PAD.encode(c.to_string()));
            check(claims(&token).unwrap(), &config, "n")
        };
        assert_eq!(try_with("azp", json!("rustiphy")).unwrap(), "ada@acme.test");
        for (field, value) in [
            ("iss", json!("https://evil.example")),
            ("aud", json!("other")),
            ("aud", json!(["rustiphy", "other"])),
            ("exp", json!(now() - 120)),
            ("nonce", json!("m")),
            ("nonce", json!(null)),
            ("email_verified", json!(false)),
            ("email", json!(null)),
        ] {
            assert!(try_with(field, value.clone()).is_err(), "{field}={value}");
        }
    }
}
