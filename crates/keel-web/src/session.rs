//! Who is making the request: session cookies for browsers, HTTP Basic auth
//! for git clients.

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, header};
use axum::response::{IntoResponse, Redirect, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use keel_core::{Error, UsedCode, User};

use crate::error::AppResult;
use crate::{AppError, AppState};

const COOKIE: &str = "keel_session";
/// Tells keel that this browser signed in before, so that strangers giving
/// wrong passwords for the account don't keep its owner out.
const KNOWN_COOKIE: &str = "keel_known";
const KNOWN_SECS: i64 = 365 * 24 * 3600;

/// Whether the site is served over `https://`. Cookies are then `Secure`
/// and named `__Host-…`, which only this host can set: other sites under
/// the same domain (and anyone on plain HTTP) can't plant a session or
/// sign-in attempt of their own.
pub(crate) fn secure(state: &AppState) -> bool {
    state.core.config.base_url.starts_with("https://")
}

/// The name of keel's cookie `name` (see [`secure`]).
pub(crate) fn cookie_name(state: &AppState, name: &str) -> String {
    if secure(state) { format!("__Host-{name}") } else { name.to_owned() }
}

/// The value of cookie `name` in a request. Only that one has to be text:
/// other sites under the same domain can have any bytes in theirs.
pub(crate) fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let value = headers
        .get_all(header::COOKIE)
        .iter()
        .flat_map(|v| v.as_bytes().split(|&b| b == b';'))
        .find_map(|c| c.trim_ascii().strip_prefix(name.as_bytes())?.strip_prefix(b"="))?;
    std::str::from_utf8(value).ok()
}

fn session_token<'a>(state: &AppState, headers: &'a HeaderMap) -> Option<&'a str> {
    cookie(headers, &cookie_name(state, COOKIE))
}

/// The signed-in user, if any.
#[derive(Clone)]
pub struct Viewer(pub Option<User>);

impl FromRequestParts<AppState> for Viewer {
    type Rejection = AppError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, AppError> {
        if let Some(v) = parts.extensions.get::<Viewer>() {
            return Ok(v.clone());
        }
        let user = match session_token(state, &parts.headers) {
            Some(token) => state.core.session_user(token).await?,
            None => None,
        };
        if let Some(u) = &user {
            state.refresh_unread(u.id).await?;
        }
        let viewer = Viewer(user);
        parts.extensions.insert(viewer.clone());
        Ok(viewer)
    }
}

/// A signed-in user. Others go to the login page, and from there back to
/// this one; those who sent a form get what they wrote back (`unsaved`).
pub struct SignedIn(pub User);

impl FromRequestParts<AppState> for SignedIn {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Response> {
        let Viewer(user) = Viewer::from_request_parts(parts, state)
            .await
            .map_err(IntoResponse::into_response)?;
        match user {
            Some(u) => Ok(SignedIn(u)),
            None if parts.method == Method::GET || parts.method == Method::HEAD => {
                let next = parts.uri.path_and_query().map_or("/", |p| p.as_str());
                Err(Redirect::to(&login_url(next)).into_response())
            }
            None => Err(crate::unsaved::refused()),
        }
    }
}

/// The signed-in `user` as they are now, after a request took a while (an
/// upload can take minutes): `Forbidden` if they were signed out meanwhile,
/// say because the account was disabled.
pub(crate) async fn still_signed_in(state: &AppState, headers: &HeaderMap, user: &User) -> AppResult<User> {
    let now = match session_token(state, headers) {
        Some(token) => state.core.session_user(token).await?,
        None => None,
    };
    now.filter(|now| now.id == user.id).ok_or(AppError::Forbidden)
}

/// A cookie for the whole site (`__Host-` ones must be), `Secure` behind
/// `https://`.
pub(crate) fn site_cookie(state: &AppState, name: &str, value: &str, max_age: i64) -> HeaderValue {
    let secure = if secure(state) { "; Secure" } else { "" };
    HeaderValue::from_str(&format!(
        "{}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}",
        cookie_name(state, name)
    ))
    .expect("cookies are ASCII")
}

pub fn set_cookie(state: &AppState, token: &str) -> HeaderValue {
    site_cookie(state, COOKIE, token, 30 * 24 * 3600)
}

pub fn clear_cookie(state: &AppState) -> HeaderValue {
    site_cookie(state, COOKIE, "", 0)
}

pub fn token_from<'a>(state: &AppState, headers: &'a HeaderMap) -> Option<&'a str> {
    session_token(state, headers)
}

/// Starts a session for `user` in this browser, and goes to `to`.
/// `confirmed` is when they showed that they're the account's owner.
pub(crate) async fn start(state: &AppState, user: &User, confirmed: Option<i64>, to: &str) -> keel_core::Result<Response> {
    let token = state.core.create_session(user, confirmed).await?;
    let mut res = Redirect::to(to).into_response();
    res.headers_mut().append(header::SET_COOKIE, set_cookie(state, &token));
    if user.has_password() {
        let known = site_cookie(state, KNOWN_COOKIE, &state.core.device_token(user)?, KNOWN_SECS);
        res.headers_mut().append(header::SET_COOKIE, known);
    }
    Ok(res)
}

/// What this browser got when somebody signed in with it before.
pub(crate) fn known_from<'a>(state: &AppState, headers: &'a HeaderMap) -> Option<&'a str> {
    cookie(headers, &cookie_name(state, KNOWN_COOKIE))
}

/// How long it counts that somebody showed they're the account's owner: for
/// changes that ask only if it's been longer, and for accounts without a
/// password, which can't show it any other way.
pub(crate) const CONFIRMED_SECS: i64 = 600;

/// Whether that was in the last ten minutes, in this session.
pub(crate) async fn recently_confirmed(state: &AppState, headers: &HeaderMap) -> keel_core::Result<bool> {
    let at = match token_from(state, headers) {
        Some(token) => state.core.confirmed_at(token).await?,
        None => None,
    };
    Ok(at.is_some_and(|at| crate::now() - at <= CONFIRMED_SECS))
}

/// Makes a sensitive `change` (adding a key, say) if it's really the owner
/// of the signed-in account who asks for it: with their password, and a code
/// from the authenticator or a recovery code if two-factor authentication is
/// on. Fails with [`Error::Invalid`], saying what to do, otherwise.
///
/// Should the change fail, their code can be used again.
pub(crate) async fn confirmed<T>(
    state: &AppState,
    user: &User,
    headers: &HeaderMap,
    password: &str,
    code: &str,
    change: impl Future<Output = keel_core::Result<T>>,
) -> keel_core::Result<T> {
    let used = confirm(state, user, headers, password, code).await?;
    let result = change.await;
    if let Some(code) = used.filter(|_| result.is_err()) {
        state.core.give_code_back(user.id, code).await?;
    }
    result
}

/// See [`confirmed`]. Returns the code that this used up.
pub(crate) async fn confirm(
    state: &AppState,
    user: &User,
    headers: &HeaderMap,
    password: &str,
    code: &str,
) -> keel_core::Result<Option<UsedCode>> {
    let session = token_from(state, headers).unwrap_or_default();
    if user.has_password() {
        if password.is_empty() {
            return Err(Error::Invalid("Enter your password.".into()));
        }
        if !state.core.confirm_password(user, session, password).await? {
            return Err(Error::Invalid("Your password is incorrect.".into()));
        }
    } else if !recently_confirmed(state, headers).await? {
        let why = match &state.core.config.oidc {
            Some(o) => format!("Sign in with {} again first: changes like this work for ten minutes after that.", o.name),
            None => "Your account has no password yet. Choose one with “Forgot your password?” on the sign-in page first.".into(),
        };
        return Err(Error::Invalid(why));
    }
    let used = state.core.confirm_second_factor(user.id, session, code).await?;
    if user.has_password() {
        state.core.session_confirmed(session).await?;
    }
    Ok(used)
}

/// Credentials from an `Authorization: Basic` header.
pub fn basic_auth(headers: &HeaderMap) -> Option<(String, String)> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = String::from_utf8(STANDARD.decode(encoded.trim()).ok()?).ok()?;
    let (user, pass) = decoded.split_once(':')?;
    Some((user.to_owned(), pass.to_owned()))
}

/// Only allow redirects to local paths: not `//evil.example`, nor what
/// browsers turn into that (they drop tabs and newlines, and read `\` as
/// `/`). Non-ASCII characters are percent-encoded, since header values
/// can't have them.
pub fn safe_next(next: Option<&str>) -> String {
    match next {
        Some(n)
            if n.starts_with('/')
                && !n.starts_with("//")
                && !n.chars().any(|c| c.is_control() || c == ' ' || c == '\\') =>
        {
            let mut out = String::with_capacity(n.len());
            for c in n.chars() {
                if c.is_ascii() {
                    out.push(c);
                } else {
                    for b in c.encode_utf8(&mut [0; 4]).bytes() {
                        out.push_str(&format!("%{b:02X}"));
                    }
                }
            }
            out
        }
        _ => "/".to_owned(),
    }
}

/// The path (and query) of the page of this site that a request came from.
pub(crate) fn referring_page<'a>(state: &AppState, headers: &'a HeaderMap) -> Option<&'a str> {
    let url = headers.get(header::REFERER)?.to_str().ok()?;
    url.strip_prefix(state.core.config.base_url.trim_end_matches('/')).filter(|path| path.starts_with('/'))
}

/// Where to go after signing in: to `next`, or back to the page that led
/// here, unless that's one for signing in too.
pub(crate) fn next_or_back(state: &AppState, headers: &HeaderMap, next: Option<&str>) -> String {
    let back = || {
        referring_page(state, headers).filter(|page| {
            let first = page[1..].split(['/', '?']).next().unwrap_or_default();
            !["login", "logout", "register", "password"].contains(&first)
        })
    };
    shortened(&safe_next(next.or_else(back)), |next| next.len() <= MAX_LOCATION).to_owned()
}

/// Proxies limit the headers of a response, to 4 KB in nginx: this leaves
/// room for the others.
const MAX_LOCATION: usize = 3000;

/// `next`, or its path without the query, or `/`: the first that `fits`.
pub(crate) fn shortened(next: &str, fits: impl Fn(&str) -> bool) -> &str {
    let path = next.split('?').next().unwrap_or_default();
    [next, path].into_iter().find(|next| fits(next)).unwrap_or("/")
}

/// The login page, going on to `next` from there.
pub(crate) fn login_url(next: &str) -> String {
    let next = shortened(next, |next| encode_component(next).len() <= MAX_LOCATION);
    format!("/login?next={}", encode_component(next))
}

fn encode_component(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Site;

    #[test]
    fn parses_cookie_and_basic_auth() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_static("a=b; keel_session=tok123; c=d"));
        assert_eq!(cookie(&h, COOKIE), Some("tok123"));
        // Other sites under the same domain can set a `keel_session`
        // cookie, but not a `__Host-` one: behind https, only that counts.
        h.insert(header::COOKIE, HeaderValue::from_static("keel_session=theirs; __Host-keel_session=ours"));
        assert_eq!(cookie(&h, "__Host-keel_session"), Some("ours"));

        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic YWRhOnB3OmQ="));
        assert_eq!(basic_auth(&h), Some(("ada".into(), "pw:d".into())));
    }

    /// Other sites under the same domain can set cookies with any bytes.
    #[test]
    fn cookies_from_elsewhere() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_bytes(b"a=\xff\xfe; keel_session=tok123;b=\xe9").unwrap());
        h.append(header::COOKIE, HeaderValue::from_bytes(b"keel_known=\xff").unwrap());
        assert_eq!(cookie(&h, COOKIE), Some("tok123"));
        assert_eq!(cookie(&h, KNOWN_COOKIE), None);
        assert_eq!(cookie(&h, "keel_sess"), None);
    }

    #[test]
    fn where_to_go_on() {
        assert_eq!(login_url("/ada/x/issues?q=a b&state=open"), "/login?next=/ada/x/issues%3Fq%3Da%20b%26state%3Dopen");
        // What's too long for a header goes without its query, or not at all.
        let long = "x".repeat(MAX_LOCATION);
        assert_eq!(login_url(&format!("/ada/x?q={long}")), "/login?next=/ada/x");
        assert_eq!(login_url(&format!("/{long}")), "/login?next=/");
        assert_eq!(login_url(&format!("/ada/x?q={}", "é".repeat(MAX_LOCATION / 5))), "/login?next=/ada/x");
    }

    #[tokio::test]
    async fn back_after_signing_in() {
        let site = Site::start("back", |_| ()).await;
        site.state.core.create_repo(&site.user("ada").await, "x", "", false).await.unwrap();
        let mut browser = site.browser();
        // A page that needs an account comes back with its query.
        let to = browser.get("/ada/x/issues/new?title=Broken&body=a+b").await;
        assert_eq!((to.status, to.to()), (303, "/login?next=/ada/x/issues/new%3Ftitle%3DBroken%26body%3Da%2Bb"));
        browser.get(to.to()).await.has(&[r#"name="next" value="/ada/x/issues/new?title=Broken&#38;body=a+b""#]);

        // So does the one that the link to sign in was on, unless it's one
        // for signing in too.
        for (on, next) in [
            ("/ada/x", "/ada/x"),
            ("/ada/x/issues?q=y", "/ada/x/issues?q=y"),
            ("/ada-lovelace/login", "/ada-lovelace/login"),
            ("/", "/"),
            ("/login?next=/ada", "/"),
            ("/register", "/"),
            ("/password/forgot", "/"),
            ("/logout", "/"),
        ] {
            browser.on = on.into();
            for form in ["/login", "/register"] {
                browser.get(form).await.has(&[&format!(r#"name="next" value="{next}""#)]);
            }
            browser.get("/login?next=/bob").await.has(&[r#"name="next" value="/bob""#]);
        }
        browser.on = "http://elsewhere.example/ada/x".into();
        browser.get("/login").await.has(&[r#"name="next" value="/""#]);

        let form = |password| [("login", "ada"), ("password", password), ("next", "/ada/x?a=1")];
        browser.post("/login", &form("wrong")).await.has(&["Incorrect username or password.", r#"value="/ada/x?a=1""#]);
        let done = browser.post("/login", &form("password1")).await;
        assert_eq!((done.status, done.to()), (303, "/ada/x?a=1"));
        assert_eq!(browser.get("/login?next=/ada/x").await.to(), "/ada/x", "signed in already");
        // Also with a new account.
        let form = [("username", "eve"), ("email", "eve@example.com"), ("password", "password1"), ("next", "/ada/x")];
        assert_eq!(site.browser().post("/register", &form).await.to(), "/ada/x");
        let form = [("login", "ada"), ("password", "password1"), ("next", "//evil.example")];
        assert_eq!(site.browser().post("/login", &form).await.to(), "/");
    }

    /// Wrong passwords from elsewhere don't keep somebody from signing in
    /// with a browser that they've used before.
    #[tokio::test]
    async fn browsers_that_signed_in_before() {
        let site = Site::start("known", |_| ()).await;
        let form = |password| [("login", "ada"), ("password", password)];
        let mut hers = site.browser();
        assert_eq!(hers.post("/login", &form("password1")).await.status, 303);
        assert_eq!(hers.post("/logout", &[]).await.to(), "/");
        assert_eq!(hers.cookies.keys().collect::<Vec<_>>(), [KNOWN_COOKIE]);
        let mut others = site.browser();
        for _ in 0..12 {
            others.post("/login", &form("a guess")).await;
        }
        others.post("/login", &form("password1")).await.has(&["Too many"]);
        assert_eq!(hers.post("/login", &form("password1")).await.status, 303);
        // It's of no use for another account, or for guessing forever.
        let hers = hers.cookies[KNOWN_COOKIE].clone();
        others.cookies.insert(KNOWN_COOKIE.into(), hers.replacen("1.", "2.", 1));
        others.post("/login", &form("password1")).await.has(&["Too many"]);
        others.cookies.insert(KNOWN_COOKIE.into(), hers);
        for _ in 0..12 {
            others.post("/login", &form("a guess")).await;
        }
        others.post("/login", &form("password1")).await.has(&["Too many"]);
    }

    #[test]
    fn next_redirects_stay_local() {
        assert_eq!(safe_next(Some("/ada/engine")), "/ada/engine");
        assert_eq!(safe_next(Some("//evil.example")), "/");
        assert_eq!(safe_next(Some("https://evil.example")), "/");
        assert_eq!(safe_next(Some("/\\evil.example")), "/");
        assert_eq!(safe_next(Some("/a\\b")), "/");
        assert_eq!(safe_next(Some("/\t/evil.example")), "/");
        assert_eq!(safe_next(Some("/\n/evil.example")), "/");
        assert_eq!(safe_next(Some("/\r/evil.example")), "/");
        assert_eq!(safe_next(Some("/\u{7f}/x")), "/");
        assert_eq!(safe_next(Some("/ /x")), "/");
        assert_eq!(safe_next(Some("/ada/é")), "/ada/%C3%A9");
        assert_eq!(safe_next(Some("/ada/engine?tab=1#x")), "/ada/engine?tab=1#x");
        assert_eq!(safe_next(None), "/");
    }
}
