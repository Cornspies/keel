//! Single sign-on with an OpenID Connect provider (`--oidc-issuer`): the
//! authorization code flow with PKCE, for a confidential client.
//!
//! `/login/oidc` sends the browser to the provider with a fresh `state`,
//! `nonce` and PKCE challenge, kept in a signed cookie for ten minutes (no
//! server-side storage for anonymous visitors to fill up). The provider
//! sends it back to `/login/oidc/callback` with a code, which keel exchanges
//! for an ID token directly with the provider's token endpoint, over HTTPS.
//! The ID token's issuer, audience, expiry and nonce are checked; its
//! signature isn't, which OpenID Connect allows for a token received this
//! way, from the provider's own endpoint over TLS (Core 1.0, section
//! 3.1.3.7, step 6). keel-core decides which account it signs in to.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use askama::Template;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use keel_core::{Claims, OidcConfig, SsoOutcome};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{AppResult, html};
use crate::extract::Query;
use crate::session::{SignedIn, Viewer, confirm, confirmed, cookie, cookie_name, login_url, next_or_back, shortened, site_cookie};
use crate::{AppState, Page};

const COOKIE: &str = "keel_oidc";
/// How long a sign-in at the provider may take.
const FLOW_SECS: i64 = 600;
/// How long the provider's configuration is used before it's fetched again.
const DISCOVERY_TTL: Duration = Duration::from_secs(3600);
/// How long fetching it may take, and how long to wait after that didn't
/// work before trying again.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const DISCOVERY_RETRY: Duration = Duration::from_secs(10);
/// How long the address to go on to may be: it's in the cookie, and nginx
/// takes no more than 4 KB of headers.
const MAX_NEXT: usize = 1500;
/// Clock difference with the provider that's tolerated.
const SKEW_SECS: i64 = 60;

/// The provider's configuration (`.well-known/openid-configuration`).
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    userinfo_endpoint: Option<String>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
}

/// The provider, with its configuration once fetched.
pub(crate) struct Provider {
    pub config: OidcConfig,
    client: reqwest::Client,
    known: Mutex<Known>,
    /// Held while fetching the configuration.
    fetching: tokio::sync::Mutex<()>,
}

/// What's known of the provider's configuration.
#[derive(Default)]
struct Known {
    /// The latest one, and when it was fetched.
    latest: Option<(Arc<Discovery>, Instant)>,
    /// Why it couldn't be fetched after that, and when.
    failed: Option<(String, Instant)>,
}

impl Provider {
    pub(crate) fn new(config: OidcConfig) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(concat!("keel/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .expect("valid HTTP client configuration");
        Self { config, client, known: Mutex::default(), fetching: tokio::sync::Mutex::default() }
    }

    /// What there's no need to fetch: the configuration, or why there's none.
    /// An old one does while the provider doesn't answer.
    fn known(&self, or_old: bool) -> Option<Result<Arc<Discovery>, String>> {
        let known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        let failed = known.failed.as_ref().filter(|(_, at)| at.elapsed() < DISCOVERY_RETRY);
        match (&known.latest, failed) {
            (Some((d, at)), failed) if at.elapsed() < DISCOVERY_TTL || failed.is_some() || or_old => Some(Ok(d.clone())),
            (None, Some((why, _))) => Some(Err(why.clone())),
            _ => None,
        }
    }

    /// The provider's configuration. Fetched by one request at a time: the
    /// others use what they have, or wait for what that one gets.
    async fn discovery(&self) -> Result<Arc<Discovery>, String> {
        if let Some(known) = self.known(false) {
            return known;
        }
        let _fetching = match self.fetching.try_lock() {
            Ok(turn) => turn,
            Err(_) => {
                if let Some(old) = self.known(true) {
                    return old;
                }
                self.fetching.lock().await
            }
        };
        if let Some(known) = self.known(false) {
            return known;
        }
        let fetched = self.fetch_discovery().await;
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        match fetched {
            Ok(d) => {
                let d = Arc::new(d);
                *known = Known { latest: Some((d.clone(), Instant::now())), failed: None };
                Ok(d)
            }
            Err(why) => {
                known.failed = Some((why.clone(), Instant::now()));
                match &known.latest {
                    Some((old, _)) => {
                        tracing::warn!("oidc: {why}; using the configuration from before");
                        Ok(old.clone())
                    }
                    None => Err(why),
                }
            }
        }
    }

    async fn fetch_discovery(&self) -> Result<Discovery, String> {
        let url = format!("{}/.well-known/openid-configuration", self.config.issuer);
        let res = self.client.get(&url).timeout(DISCOVERY_TIMEOUT).send().await.map_err(|e| format!("fetching {url}: {e}"))?;
        if !res.status().is_success() {
            return Err(format!("fetching {url}: HTTP {}", res.status()));
        }
        let d: Discovery = res.json().await.map_err(|e| format!("reading {url}: {e}"))?;
        if d.issuer.trim_end_matches('/') != self.config.issuer {
            return Err(format!("the provider calls itself {}, not {}", d.issuer, self.config.issuer));
        }
        for endpoint in [&d.authorization_endpoint, &d.token_endpoint].into_iter().chain(d.userinfo_endpoint.as_ref()) {
            if !endpoint_ok(&self.config.issuer, endpoint) {
                return Err(format!("{endpoint} isn't https://"));
            }
        }
        Ok(d)
    }
}

/// Whether `url` is https, or http to this machine (for trying things out).
pub fn secure_url(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else { return false };
    let host = u.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']');
    match u.scheme() {
        "https" => true,
        "http" => host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()),
        _ => false,
    }
}

/// Whether a provider's `endpoint` may be used: https, like its issuer, or
/// plain http to this machine only if the issuer is too (trying it out).
/// The token endpoint gets the client secret and hands out the ID tokens
/// keel trusts without checking their signature.
fn endpoint_ok(issuer: &str, endpoint: &str) -> bool {
    secure_url(endpoint) && (endpoint.starts_with("https://") || !issuer.starts_with("https://"))
}

/// What the browser carries to the provider and back, signed.
#[derive(Serialize, Deserialize)]
struct Flow {
    state: String,
    nonce: String,
    verifier: String,
    next: String,
    /// Connecting to this signed-in account rather than signing in.
    link: Option<i64>,
    /// To show that whoever is signed in is the account's owner, for which
    /// the provider has to ask them again.
    #[serde(default)]
    confirm: bool,
    expires: i64,
}

fn random(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("system randomness");
    URL_SAFE_NO_PAD.encode(buf)
}

fn mac(state: &AppState, payload: &str) -> String {
    let full = keel_core::sign(&state.core.derived_secret("oidc flow"), payload.as_bytes());
    full.trim_start_matches("sha256=").to_owned()
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn flow_cookie(state: &AppState, value: &str, max_age: i64) -> HeaderValue {
    site_cookie(state, COOKIE, value, max_age)
}

fn read_flow(state: &AppState, headers: &HeaderMap) -> Option<Flow> {
    let value = cookie(headers, &cookie_name(state, COOKIE))?;
    let (payload, sig) = value.rsplit_once('.')?;
    if !same(&mac(state, payload), sig) {
        return None;
    }
    let flow: Flow = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
    (flow.expires > crate::now()).then_some(flow)
}

#[derive(Template)]
#[template(path = "message.html")]
struct MessagePage {
    page: Page,
    heading: String,
    message: String,
    link: (String, String),
}

/// `next` is where it would have gone on to.
fn failed(state: &AppState, viewer: Option<keel_core::User>, message: String, next: &str) -> Response {
    let link = match &viewer {
        Some(_) => (next.to_owned(), "Go back".into()),
        None => (login_url(next), "Back to sign in".into()),
    };
    let page = MessagePage {
        page: Page::new(state, viewer, "Signing in didn't work"),
        heading: "Signing in didn't work".into(),
        message,
        link,
    };
    match html(page) {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

fn provider(state: &AppState) -> Result<&Provider, crate::AppError> {
    state.oidc.as_ref().ok_or(crate::AppError::NotFound)
}

#[derive(Deserialize)]
pub struct StartQuery {
    next: Option<String>,
    /// To show again who it is, for a change that needs that (`session`).
    confirm: Option<String>,
}

/// `GET /login/oidc`: off to the provider.
pub async fn start(State(state): State<AppState>, Viewer(viewer): Viewer, headers: HeaderMap, Query(q): Query<StartQuery>) -> AppResult {
    let provider = provider(&state)?;
    let next = next_or_back(&state, &headers, q.next.as_deref());
    Ok(match provider.discovery().await {
        Ok(d) => {
            let (to, cookie) = off(&state, provider, &d, &next, None, q.confirm.is_some());
            ([(header::SET_COOKIE, cookie)], Redirect::to(&to)).into_response()
        }
        Err(e) => unreachable(&state, provider, viewer, &e, &next),
    })
}

#[derive(Deserialize)]
pub struct LinkForm {
    #[serde(default)]
    password: String,
    #[serde(default)]
    code: String,
}

/// `POST /settings/security/sso`: connects the provider to this account.
/// A new way to sign in, so confirmed like adding a key: otherwise a few
/// minutes at someone's signed-in browser would be enough to keep signing
/// in as them, past a password change.
pub async fn link(State(state): State<AppState>, SignedIn(user): SignedIn, headers: HeaderMap, Form(f): Form<LinkForm>) -> AppResult {
    let provider = provider(&state)?;
    let next = "/settings/security";
    // Before confirming it: that uses up a code.
    let d = match provider.discovery().await {
        Ok(d) => d,
        Err(e) => return Ok(unreachable(&state, provider, Some(user), &e, next)),
    };
    match confirm(&state, &user, &headers, &f.password, &f.code).await {
        Ok(_) => {}
        Err(keel_core::Error::Invalid(msg)) => return crate::twofactor::refused(&state, user, msg).await,
        Err(e) => return Err(e.into()),
    }
    let (to, cookie) = off(&state, provider, &d, next, Some(user.id), false);
    // Not a redirect, which some browsers refuse to follow from a form to
    // another site: keel's pages say that their forms only go to this one
    // (`form-action`).
    let refresh = HeaderValue::from_str(&format!("0; url={to}")).map_err(anyhow::Error::from)?;
    let name = &provider.config.name;
    let page = html(MessagePage {
        page: Page::new(&state, Some(user), format!("Connect {name}")),
        heading: format!("Connect {name}"),
        message: format!("Going on to {name}…"),
        link: (to, "Go on".into()),
    })?;
    Ok(([(header::SET_COOKIE, cookie), (header::REFRESH, refresh)], page).into_response())
}

fn unreachable(state: &AppState, provider: &Provider, viewer: Option<keel_core::User>, why: &str, next: &str) -> Response {
    tracing::warn!("oidc: {why}");
    failed(state, viewer, format!("{} can't be reached right now. Try again in a minute.", provider.config.name), next)
}

/// Where to send the browser for the provider to say who it is and send it
/// back to [`callback`], and the cookie that it needs there.
fn off(state: &AppState, provider: &Provider, d: &Discovery, next: &str, link: Option<i64>, confirm: bool) -> (String, HeaderValue) {
    let flow = Flow {
        state: random(24),
        nonce: random(24),
        verifier: random(48),
        next: shortened(next, |next| next.len() <= MAX_NEXT).to_owned(),
        link,
        confirm,
        expires: crate::now() + FLOW_SECS,
    };
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(flow.verifier.as_bytes()));
    let mut query = form_urlencoded::Serializer::new(String::new());
    query
        .append_pair("response_type", "code")
        .append_pair("client_id", &provider.config.client_id)
        .append_pair("redirect_uri", &redirect_uri(state))
        .append_pair("scope", "openid email profile")
        .append_pair("state", &flow.state)
        .append_pair("nonce", &flow.nonce)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");
    if confirm {
        // Not only that they signed in there some time today.
        query.append_pair("prompt", "login").append_pair("max_age", "0");
    }
    let query = query.finish();
    let sep = if d.authorization_endpoint.contains('?') { '&' } else { '?' };
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&flow).expect("serializable"));
    let cookie = format!("{payload}.{}", mac(state, &payload));
    (format!("{}{sep}{query}", d.authorization_endpoint), flow_cookie(state, &cookie, FLOW_SECS))
}

fn redirect_uri(state: &AppState) -> String {
    format!("{}/login/oidc/callback", state.core.config.base_url)
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// `GET /login/oidc/callback`: back from the provider.
pub async fn callback(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> AppResult {
    let provider = provider(&state)?;
    let clear = (header::SET_COOKIE, flow_cookie(&state, "", 0));
    let flow = read_flow(&state, &headers);
    let next = flow.as_ref().map_or("/", |f| f.next.as_str());
    let fail = |viewer, msg: String| ([clear.clone()], failed(&state, viewer, msg, next)).into_response();
    let Some(flow) = &flow else {
        return Ok(fail(viewer, "This sign-in took too long or was started in another browser. Try again.".into()));
    };
    // Before anything else, errors included (they carry `state` too, RFC
    // 6749 4.1.2.1): otherwise any page could send a visitor here with an
    // error message of its own, shown as the provider's.
    if !q.state.as_deref().is_some_and(|s| same(s, &flow.state)) {
        return Ok(fail(viewer, "This sign-in doesn't match the one started here. Try again.".into()));
    }
    if let Some(e) = q.error {
        let why = q.error_description.unwrap_or(e);
        return Ok(fail(viewer, format!("{} said: {why}", provider.config.name)));
    }
    let Some(code) = q.code else {
        return Ok(fail(viewer, "The provider sent back no code.".into()));
    };
    let (claims, auth_time) = match exchange(&state, provider, &code, flow).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("oidc: {e}");
            return Ok(fail(viewer, format!("{} didn't confirm the sign-in. Try again, or contact your site administrator.", provider.config.name)));
        }
    };
    if let Some(user_id) = flow.link {
        // Only for the account that started it, still signed in.
        let Some(user) = viewer.as_ref().filter(|v| v.id == user_id) else {
            return Ok(fail(viewer, "Sign in to keel first, then connect your account.".into()));
        };
        return Ok(match state.core.link_identity(user, &claims).await {
            Ok(()) => ([clear], Redirect::to("/settings/security?saved=sso")).into_response(),
            Err(keel_core::Error::Invalid(msg)) => fail(viewer, msg),
            Err(e) => return Err(e.into()),
        });
    }
    // When they last had to show the provider who they are.
    let now = crate::now();
    let mut confirmed = auth_time.map(|at| at.min(now));
    if flow.confirm {
        if confirmed.is_some_and(|at| at < flow.expires - FLOW_SECS - SKEW_SECS) {
            let why = format!("{} didn't ask you to sign in again, so this doesn't show that it's you. Sign out there first.", provider.config.name);
            return Ok(fail(viewer, why));
        }
        // Providers have to say when, but not all do.
        confirmed = Some(now);
        if let Some(user) = &viewer {
            let same = state.core.identity_user(&claims.issuer, &claims.subject).await?.is_some_and(|u| u.id == user.id);
            if !same {
                let why = format!("That isn't who your account {} is connected to. Sign in to {} as the one you usually use.", user.username, provider.config.name);
                return Ok(fail(viewer, why));
            }
        }
    }
    match state.core.sso_sign_in(&claims, provider.config.allow_signup, provider.config.link_by_email).await {
        Ok(outcome) => {
            let user = outcome.user();
            match &outcome {
                SsoOutcome::Created(u) => {
                    tracing::info!(user = %u.username, "account created with single sign-on");
                    // Unless the provider vouches for the address.
                    state.core.send_verification(u).await?;
                }
                SsoOutcome::LinkedByEmail(u) => tracing::info!(user = %u.username, "single sign-on connected by email"),
                SsoOutcome::Linked(_) => {}
            }
            let mut res = crate::twofactor::sign_in(&state, user, confirmed, &flow.next).await?;
            res.headers_mut().append(clear.0, clear.1);
            Ok(res)
        }
        Err(keel_core::Error::Invalid(msg)) => Ok(fail(viewer, msg)),
        Err(e) => Err(e.into()),
    }
}

/// Exchanges the code for an ID token and checks it. Returns who it is, and
/// when they had to show that, if the provider says so.
async fn exchange(state: &AppState, provider: &Provider, code: &str, flow: &Flow) -> Result<(Claims, Option<i64>), String> {
    let d = provider.discovery().await?;
    let cfg = &provider.config;
    let mut form = vec![
        ("grant_type", "authorization_code".to_owned()),
        ("code", code.to_owned()),
        ("redirect_uri", redirect_uri(state)),
        ("code_verifier", flow.verifier.clone()),
    ];
    let methods = &d.token_endpoint_auth_methods_supported;
    let basic = methods.is_empty() || methods.iter().any(|m| m == "client_secret_basic");
    let mut req = provider.client.post(&d.token_endpoint).header(header::ACCEPT, "application/json");
    if basic {
        // The ID and secret are form-encoded first (RFC 6749, 2.3.1).
        let enc = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        req = req.basic_auth(enc(&cfg.client_id), Some(enc(&cfg.client_secret)));
    } else if methods.iter().any(|m| m == "client_secret_post") {
        form.push(("client_id", cfg.client_id.clone()));
        form.push(("client_secret", cfg.client_secret.clone()));
    } else {
        return Err("the provider supports neither client_secret_basic nor client_secret_post".into());
    }
    let res = req.form(&form).send().await.map_err(|e| format!("token request: {e}"))?;
    let status = res.status();
    let body: Value = res.json().await.map_err(|e| format!("token response: {e}"))?;
    if !status.is_success() {
        let why = body["error_description"].as_str().or(body["error"].as_str()).unwrap_or("refused");
        return Err(format!("token request: {why}"));
    }
    let id_token = body["id_token"].as_str().ok_or("no ID token")?;
    let (mut claims, auth_time) = id_token_claims(id_token, &d.issuer, &cfg.client_id, &flow.nonce, crate::now())?;
    // Some providers only tell the address through userinfo.
    if claims.email.is_empty()
        && let (Some(url), Some(access)) = (&d.userinfo_endpoint, body["access_token"].as_str())
    {
        let info: Value = provider
            .client
            .get(url)
            .bearer_auth(access)
            .send()
            .await
            .map_err(|e| format!("userinfo: {e}"))?
            .json()
            .await
            .map_err(|e| format!("userinfo: {e}"))?;
        if info["sub"].as_str() == Some(claims.subject.as_str()) {
            merge_profile(&mut claims, &info);
        }
    }
    Ok((claims, auth_time))
}

/// The claims of an ID token from the token endpoint and its `auth_time`,
/// after checking the issuer, audience, expiry and nonce.
fn id_token_claims(token: &str, issuer: &str, client_id: &str, nonce: &str, now: i64) -> Result<(Claims, Option<i64>), String> {
    let mut parts = token.split('.');
    let (Some(_header), Some(payload), Some(_signature), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err("the ID token isn't a JWT".into());
    };
    let bytes = URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .or_else(|_| URL_SAFE.decode(payload))
        .map_err(|_| "the ID token can't be read")?;
    let c: Value = serde_json::from_slice(&bytes).map_err(|_| "the ID token can't be read")?;
    if c["iss"].as_str().map(|i| i.trim_end_matches('/')) != Some(issuer.trim_end_matches('/')) {
        return Err("the ID token is from another issuer".into());
    }
    let audiences: Vec<&str> = match &c["aud"] {
        Value::String(a) => vec![a.as_str()],
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    let azp_bad = match c.get("azp").filter(|v| !v.is_null()) {
        Some(v) => v.as_str() != Some(client_id),
        None => audiences.len() > 1,
    };
    if !audiences.contains(&client_id) || azp_bad {
        return Err("the ID token is for another client".into());
    }
    if c["exp"].as_i64().is_none_or(|exp| exp + SKEW_SECS < now) {
        return Err("the ID token has expired".into());
    }
    if c["nonce"].as_str().is_none_or(|n| !same(n, nonce)) {
        return Err("the ID token is for another sign-in".into());
    }
    let subject = c["sub"].as_str().filter(|s| !s.is_empty()).ok_or("the ID token names nobody")?;
    let mut claims = Claims { issuer: issuer.trim_end_matches('/').to_owned(), subject: subject.to_owned(), ..Claims::default() };
    merge_profile(&mut claims, &c);
    Ok((claims, c["auth_time"].as_i64()))
}

/// Takes the address and a username from ID token claims or userinfo.
fn merge_profile(claims: &mut Claims, c: &Value) {
    if let Some(email) = c["email"].as_str() {
        claims.email = email.to_owned();
        // Some providers send it as a string.
        claims.email_verified = c["email_verified"].as_bool().unwrap_or(c["email_verified"].as_str() == Some("true"));
    }
    if claims.username.is_empty() {
        claims.username = c["preferred_username"].as_str().or(c["nickname"].as_str()).or(c["name"].as_str()).unwrap_or("").to_owned();
    }
}

/// `POST /settings/security/sso/{n}/delete`: disconnects the provider.
pub async fn unlink(State(state): State<AppState>, SignedIn(user): SignedIn, headers: HeaderMap, Form(f): Form<LinkForm>) -> AppResult {
    let provider = provider(&state)?;
    let unlink = state.core.unlink_identity(&user, &provider.config.issuer);
    match confirmed(&state, &user, &headers, &f.password, &f.code, unlink).await {
        Ok(()) => Ok(Redirect::to("/settings/security?saved=sso-off").into_response()),
        Err(keel_core::Error::Invalid(msg)) => crate::twofactor::refused(&state, user, msg).await,
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::routing::{get, post};

    use super::*;
    use crate::tests::{Answer, Browser, Site};

    fn token(claims: Value) -> String {
        format!("eyJhbGciOiJSUzI1NiJ9.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()))
    }

    /// A provider on this machine.
    #[derive(Clone)]
    struct Example {
        issuer: String,
        /// How often its configuration was fetched, and how it answers that:
        /// not at all, with an error, or as it should.
        fetched: Arc<AtomicUsize>,
        answers: Arc<Mutex<&'static str>>,
        /// Who signs in with it.
        claims: Arc<Mutex<Value>>,
    }

    impl Example {
        async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let issuer = format!("http://{}", listener.local_addr().unwrap());
            let this = Self { issuer, fetched: Arc::default(), answers: Arc::new(Mutex::new("well")), claims: Arc::default() };
            let (config, id) = (this.clone(), this.clone());
            let app = Router::new()
                .route(
                    "/.well-known/openid-configuration",
                    get(|| async move {
                        config.fetched.fetch_add(1, Ordering::Relaxed);
                        // Long enough for others to come and wait.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        let how = *config.answers.lock().unwrap();
                        let i = &config.issuer;
                        match how {
                            "badly" => axum::http::StatusCode::BAD_GATEWAY.into_response(),
                            _ => axum::Json(serde_json::json!({
                                "issuer": i, "authorization_endpoint": format!("{i}/authorize"), "token_endpoint": format!("{i}/token"),
                            }))
                            .into_response(),
                        }
                    }),
                )
                .route(
                    "/token",
                    post(|| async move { axum::Json(serde_json::json!({ "id_token": token(id.claims.lock().unwrap().clone()) })) }),
                );
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            this
        }

        fn config(&self) -> OidcConfig {
            OidcConfig {
                issuer: self.issuer.clone(),
                client_id: "keel".into(),
                client_secret: "secret".into(),
                name: "Example ID".into(),
                allow_signup: true,
                link_by_email: false,
            }
        }

        /// Signs in there, after keel sent the browser with `sent`, as the
        /// one called `sub`, who had to show that `ago` seconds ago.
        async fn sign_in(&self, browser: &mut Browser, sent: &Answer, sub: &str, ago: Option<i64>) -> Answer {
            let to = match sent.headers.get(header::REFRESH) {
                Some(refresh) => refresh.to_str().unwrap().strip_prefix("0; url=").unwrap(),
                None => sent.to(),
            };
            let query = to.strip_prefix(&format!("{}/authorize?", self.issuer)).unwrap_or_else(|| panic!("{to} {}", sent.text));
            let query: std::collections::HashMap<String, String> = form_urlencoded::parse(query.as_bytes()).into_owned().collect();
            let now = crate::now();
            *self.claims.lock().unwrap() = serde_json::json!({
                "iss": self.issuer, "aud": "keel", "exp": now + 60, "nonce": query["nonce"], "sub": sub,
                "email": format!("{sub}@example.com"), "preferred_username": sub, "auth_time": ago.map(|ago| now - ago),
            });
            browser.get(&format!("/login/oidc/callback?code=x&state={}", query["state"])).await
        }
    }

    /// Many who want to sign in at once don't each ask the provider, and it
    /// not answering doesn't keep keel from what it knows.
    #[tokio::test]
    async fn configuration_of_the_provider() {
        let example = Example::start().await;
        let fetched = || example.fetched.load(Ordering::Relaxed);
        let answers = |how| *example.answers.lock().unwrap() = how;
        let provider = Provider::new(example.config());
        let twenty = async || {
            let all = futures_util::future::join_all((0..20).map(|_| provider.discovery())).await;
            all.iter().filter(|d| d.is_ok()).count()
        };
        answers("badly");
        assert_eq!((twenty().await, fetched()), (0, 1), "one asks, for all of them");
        answers("well");
        assert_eq!((twenty().await, fetched()), (0, 1), "not again right away");
        let earlier = |at: &mut Instant, by| *at = at.checked_sub(by).unwrap();
        let known = || provider.known.lock().unwrap();
        earlier(&mut known().failed.as_mut().unwrap().1, DISCOVERY_RETRY);
        assert_eq!((twenty().await, fetched()), (20, 2));
        assert_eq!((twenty().await, fetched()), (20, 2), "for an hour");
        // After that, the old one does while there's no new one.
        earlier(&mut known().latest.as_mut().unwrap().1, DISCOVERY_TTL);
        answers("badly");
        assert_eq!((twenty().await, fetched()), (20, 3));
        assert_eq!((twenty().await, fetched()), (20, 3));
        assert!(known().failed.is_some());
        answers("well");
        earlier(&mut known().failed.as_mut().unwrap().1, DISCOVERY_RETRY);
        assert_eq!((twenty().await, fetched()), (20, 4));
        assert!(known().failed.is_none());
    }

    #[tokio::test]
    async fn signing_in_again_to_confirm() {
        let example = Example::start().await;
        let site = Site::start("sso-again", |config| config.oidc = Some(example.config())).await;
        let mut browser = site.browser();
        browser.on = "/explore?q=x".into();
        let off = browser.get("/login/oidc").await;
        assert!(!off.to().contains("prompt=") && !off.to().contains("max_age="), "{}", off.to());
        let back = example.sign_in(&mut browser, &off, "sam", Some(3600)).await;
        assert_eq!((back.status, back.to()), (303, "/explore?q=x"), "{}", back.text);
        // They signed in there an hour ago, on another site perhaps: that
        // doesn't show that it's them now.
        browser.on = "/settings/tokens".into();
        let new_token = [("name", "ci"), ("expires", "30")];
        browser.post("/settings/tokens", &new_token).await.has(&["Sign in with Example ID again first"]);
        let off = browser.get("/login/oidc?confirm=1").await;
        assert!(off.to().contains("prompt=login") && off.to().contains("max_age=0"), "{}", off.to());
        // So it mustn't count that the provider didn't ask...
        example.sign_in(&mut browser, &off, "sam", Some(3600)).await.has(&["ask you to sign in again, so this", r#"href="/settings/tokens">Go back"#]);
        browser.post("/settings/tokens", &new_token).await.has(&["Sign in with Example ID again first"]);
        // ...or somebody else's account there.
        let off = browser.get("/login/oidc?confirm=1").await;
        example.sign_in(&mut browser, &off, "eve", Some(0)).await.has(&["who your account sam is connected to"]);
        assert!(site.state.core.user_by_name("eve").await.unwrap().is_none());
        // Providers have to say when, but if they don't, it's now.
        for ago in [Some(0), None] {
            let off = browser.get("/login/oidc?confirm=1").await;
            let back = example.sign_in(&mut browser, &off, "sam", ago).await;
            assert_eq!((back.status, back.to()), (303, "/settings/tokens"), "{}", back.text);
            browser.post("/settings/tokens", &new_token).await.has(&["Your new token"]);
        }
        // An answer counts for the browser that asked, and once.
        let off = browser.get("/login/oidc").await;
        example.sign_in(&mut site.browser(), &off, "sam", None).await.has(&["was started in another browser"]);
        assert_eq!(example.sign_in(&mut browser, &off, "sam", None).await.status, 303);
        example.sign_in(&mut browser, &off, "sam", None).await.has(&["was started in another browser"]);
    }

    #[tokio::test]
    async fn connecting() {
        let example = Example::start().await;
        let site = Site::start("sso-connect", |config| config.oidc = Some(example.config())).await;
        let mut browser = site.signed_in("bob", 0).await;
        browser.on = "/settings/security".into();
        browser.post("/settings/security/sso", &[("password", "wrong")]).await.has(&["Your password is incorrect."]);
        let page = browser.post("/settings/security/sso", &[("password", "password1")]).await;
        // Chrome doesn't follow redirects from a form to another site.
        assert_eq!((page.status, page.to()), (200, ""));
        page.has(&["Going on to Example ID", "Go on</a>"]);
        let back = example.sign_in(&mut browser, &page, "robert", None).await;
        assert_eq!((back.status, back.to()), (303, "/settings/security?saved=sso"), "{}", back.text);
        browser.get(back.to()).await.has(&["connected to Example ID as <strong>robert@example.com</strong>"]);
        // From now on that signs in to bob's account.
        let mut other = site.browser();
        let off = other.get("/login/oidc").await;
        assert_eq!(example.sign_in(&mut other, &off, "robert", None).await.to(), "/");
        other.get("/settings/account").await.has(&["bob@example.com"]);
    }

    /// It's the cookie that has the address to go on to.
    #[tokio::test]
    async fn long_addresses_fit_the_cookie() {
        let example = Example::start().await;
        let site = Site::start("sso-long", |config| config.oidc = Some(example.config())).await;
        for (next, to) in [
            (format!("/ada/x/issues?q={}", "y".repeat(1000)), None),
            (format!("/ada/x/issues?q={}", "y".repeat(5000)), Some("/ada/x/issues")),
            (format!("/{}", "y".repeat(5000)), Some("/")),
        ] {
            let mut browser = site.browser();
            let off = browser.get(&format!("/login/oidc?next={}", form_urlencoded::byte_serialize(next.as_bytes()).collect::<String>())).await;
            let size: usize = off.headers.iter().map(|(name, value)| name.as_str().len() + value.len() + 4).sum();
            assert!(size < 4096 && browser.cookies[COOKIE].len() < 3500, "{size}");
            assert_eq!(example.sign_in(&mut browser, &off, "sam", None).await.to(), to.unwrap_or(&next));
        }
    }

    #[test]
    fn checks_id_tokens() {
        let good = serde_json::json!({
            "iss": "https://id.example.com/", "aud": "keel", "exp": 1000, "nonce": "n1", "sub": "42",
            "email": "sam@example.com", "email_verified": "true", "preferred_username": "sam", "auth_time": 890,
        });
        let (c, auth_time) = id_token_claims(&token(good.clone()), "https://id.example.com", "keel", "n1", 900).unwrap();
        assert_eq!(auth_time, Some(890));
        assert_eq!((c.subject.as_str(), c.email.as_str(), c.email_verified, c.username.as_str()), ("42", "sam@example.com", true, "sam"));
        assert_eq!(c.issuer, "https://id.example.com");
        let with = |k: &str, v: Value| {
            let mut t = good.clone();
            t[k] = v;
            id_token_claims(&token(t), "https://id.example.com", "keel", "n1", 900)
        };
        assert!(with("iss", "https://evil.example.com".into()).is_err());
        assert!(with("aud", "someone-else".into()).is_err());
        assert!(with("aud", serde_json::json!(["keel", "other"])).is_err(), "several audiences need azp");
        assert!(with("aud", serde_json::json!(["keel"])).is_ok());
        assert!(with("azp", "other".into()).is_err(), "azp must match even for a single audience");
        assert!(with("azp", Value::Null).is_ok());
        assert!(with("azp", "keel".into()).is_ok());
        assert!(with("exp", 800.into()).is_err());
        assert!(with("exp", 850.into()).is_ok(), "within the allowed skew");
        assert!(with("nonce", "n2".into()).is_err());
        assert!(with("sub", "".into()).is_err());
        assert_eq!(with("auth_time", Value::Null).unwrap().1, None);
        assert!(id_token_claims("nonsense", "https://id.example.com", "keel", "n1", 900).is_err());
    }

    #[test]
    fn only_secure_urls() {
        assert!(secure_url("https://id.example.com"));
        assert!(secure_url("http://127.0.0.1:8080/realms/x"));
        assert!(secure_url("http://localhost:8080"));
        assert!(!secure_url("http://id.example.com"));
        assert!(!secure_url("ftp://id.example.com"));
        assert!(endpoint_ok("https://id.example.com", "https://id.example.com/token"));
        assert!(!endpoint_ok("https://id.example.com", "http://localhost:8080/token"), "not below an https issuer");
        assert!(endpoint_ok("http://localhost:8080", "http://localhost:8080/token"));
        assert!(!endpoint_ok("http://localhost:8080", "http://id.example.com/token"));
    }
}
