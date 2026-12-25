//! Two-factor authentication: the second sign-in step, and turning it on
//! and off in the settings.

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Redirect};
use base64::Engine;
use keel_core::{OtherAccess, SecondStep, User, totp_uri};
use serde::Deserialize;

use crate::confirm::Confirmed;
use crate::error::{AppResult, html};
use crate::extract::Query;
use crate::session::{SignedIn, confirmed, cookie, cookie_name, login_url, safe_next, site_cookie};
use crate::{AppState, Page, session};

const COOKIE: &str = "keel_2fa";

fn challenge_cookie(state: &AppState, token: &str, max_age: i64) -> HeaderValue {
    site_cookie(state, COOKIE, token, max_age)
}

fn challenge_token<'a>(state: &AppState, headers: &'a HeaderMap) -> Option<&'a str> {
    cookie(headers, &cookie_name(state, COOKIE))
}

/// After the first step (the password, or single sign-on): signs in, or
/// asks for the second factor. `confirmed` is when they showed at it that
/// they're the account's owner, if that's known.
pub(crate) async fn sign_in(state: &AppState, user: &User, confirmed: Option<i64>, next: &str) -> AppResult {
    if !user.totp_enabled {
        return Ok(session::start(state, user, confirmed, next).await?);
    }
    let token = state.core.start_login_challenge(user, confirmed).await?;
    let to = format!("/login/2fa?next={}", form_urlencoded::byte_serialize(next.as_bytes()).collect::<String>());
    Ok(([(header::SET_COOKIE, challenge_cookie(state, &token, 600))], Redirect::to(&to)).into_response())
}

// ---------------------------------------------------------------------------
// The second step of signing in
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "login_2fa.html")]
struct SecondStepPage {
    page: Page,
    next: String,
    error: Option<String>,
}

#[derive(Deserialize)]
pub struct NextQuery {
    next: Option<String>,
}

pub async fn second_form(State(state): State<AppState>, headers: HeaderMap, Query(q): Query<NextQuery>) -> AppResult {
    let next = safe_next(q.next.as_deref());
    let valid = match challenge_token(&state, &headers) {
        Some(t) => state.core.login_challenge_valid(t).await?,
        None => false,
    };
    if !valid {
        return Ok(Redirect::to(&login_url(&next)).into_response());
    }
    html(SecondStepPage { page: Page::new(&state, None, "Two-factor authentication"), next, error: None })
}

#[derive(Deserialize)]
pub struct CodeForm {
    code: String,
    next: Option<String>,
}

pub async fn second(State(state): State<AppState>, headers: HeaderMap, Form(f): Form<CodeForm>) -> AppResult {
    let next = safe_next(f.next.as_deref());
    let Some(token) = challenge_token(&state, &headers) else {
        return Ok(Redirect::to(&login_url(&next)).into_response());
    };
    let error = match state.core.complete_login_challenge(token, &f.code).await? {
        SecondStep::SignedIn(user, confirmed) => {
            let mut res = session::start(&state, &user, confirmed, &next).await?;
            res.headers_mut().append(header::SET_COOKIE, challenge_cookie(&state, "", 0));
            return Ok(res);
        }
        SecondStep::Expired => return Ok(Redirect::to(&login_url(&next)).into_response()),
        SecondStep::WrongCode => "That code isn't right. Try the current one from your app, or a recovery code.",
        SecondStep::Locked => "Too many wrong codes. Wait 15 minutes and try again.",
    };
    html(SecondStepPage {
        page: Page::new(&state, None, "Two-factor authentication"),
        next,
        error: Some(error.into()),
    })
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "settings/security.html")]
struct SecurityPage {
    page: Page,
    nav: &'static str,
    enabled: bool,
    /// Setting up: the secret and its QR code (an SVG data URI).
    setup: Option<(String, String)>,
    /// Recovery codes, shown once after they're made.
    codes: Vec<String>,
    codes_left: i64,
    error: Option<String>,
    notice: Option<&'static str>,
    /// With single sign-on: the provider, and how the account is connected.
    sso: Option<SsoView>,
    other: OtherAccess,
}

pub(crate) struct SsoView {
    pub name: String,
    /// The provider's email for the account and since when, if connected.
    pub connected: Option<(String, String)>,
}

fn qr_data_uri(text: &str) -> String {
    let svg = qrcode::QrCode::new(text.as_bytes())
        .map(|code| {
            code.render::<qrcode::render::svg::Color<'_>>()
                .min_dimensions(200, 200)
                .dark_color(qrcode::render::svg::Color("#000000"))
                .light_color(qrcode::render::svg::Color("#ffffff"))
                .build()
        })
        .unwrap_or_default();
    format!("data:image/svg+xml;base64,{}", base64::engine::general_purpose::STANDARD.encode(svg))
}

/// What the security page says about what just happened.
#[derive(Default)]
struct Said {
    codes: Vec<String>,
    error: Option<String>,
    notice: Option<&'static str>,
}

async fn security_page(state: &AppState, user: User, said: Said) -> AppResult {
    // The user's flag may predate what just happened.
    let fresh = state.core.user_by_id(user.id).await?.unwrap_or(user);
    let setup = if fresh.totp_enabled {
        None
    } else {
        state.core.pending_totp(fresh.id).await?.map(|secret| {
            let uri = totp_uri(&state.core.config.site_name, &fresh.username, &secret);
            // Grouped for typing it in by hand.
            let spaced = secret.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join(" ");
            (spaced, qr_data_uri(&uri))
        })
    };
    let sso = match &state.core.config.oidc {
        Some(o) => {
            let ids = state.core.identities(fresh.id).await?;
            let connected = ids.into_iter().find(|i| i.issuer == o.issuer).map(|i| (i.email, crate::render::date(i.created_at)));
            Some(SsoView { name: o.name.clone(), connected })
        }
        None => None,
    };
    html(SecurityPage {
        sso,
        enabled: fresh.totp_enabled,
        codes_left: state.core.recovery_codes_left(fresh.id).await?,
        other: state.core.other_access(fresh.id).await?,
        page: Page::new(state, Some(fresh), "Security"),
        nav: "security",
        setup,
        codes: said.codes,
        error: said.error,
        notice: said.notice,
    })
}

#[derive(Deserialize)]
pub struct SavedQuery {
    saved: Option<String>,
}

pub async fn security(State(state): State<AppState>, SignedIn(user): SignedIn, Query(q): Query<SavedQuery>) -> AppResult {
    let notice = match q.saved.as_deref() {
        Some("reset") => Some(
            "Your password was changed. The access tokens, keys and connected sign-ins below still work: if you chose a new \
             password because somebody else may have been in your account, remove those that you don't know.",
        ),
        Some("reset-removed") => Some(
            "Your password was set. Nobody had shown before that this email address is theirs, so the access tokens, keys, \
             connected sign-ins and two-factor authentication that the account had were removed.",
        ),
        Some("removed") => Some("All access tokens, SSH keys and GPG keys were removed."),
        Some("removed-sso") => Some("All access tokens, SSH keys and GPG keys were removed, and your account isn't connected any more."),
        Some("sso") => Some("Your account is connected: you can sign in with it now."),
        Some("sso-off") => Some("Your account isn't connected any more."),
        _ => None,
    };
    security_page(&state, user, Said { notice, ..Said::default() }).await
}

/// `POST /settings/security/remove-access`: removes all access tokens and
/// keys, and disconnects the account from the single sign-on provider if it
/// has a password.
pub async fn remove_access(State(state): State<AppState>, Confirmed(user, _): Confirmed<axum::body::Bytes>) -> AppResult {
    let connected = state.core.other_access(user.id).await?.sign_ins > 0 && user.has_password();
    state.core.remove_other_access(user.id).await?;
    let saved = if connected { "removed-sso" } else { "removed" };
    Ok(Redirect::to(&format!("/settings/security?saved={saved}")).into_response())
}

/// Back to the security page, or what's wrong.
async fn done(state: &AppState, user: User, result: keel_core::Result<()>) -> AppResult {
    match result {
        Ok(()) => Ok(Redirect::to("/settings/security").into_response()),
        Err(keel_core::Error::Invalid(msg)) => refused(state, user, msg).await,
        Err(e) => Err(e.into()),
    }
}

/// The security page saying why a change to it wasn't made.
pub(crate) async fn refused(state: &AppState, user: User, why: String) -> AppResult {
    security_page(state, user, Said { error: Some(why), ..Said::default() }).await
}

#[derive(Deserialize)]
pub struct SetupForm {
    #[serde(default)]
    password: String,
    #[serde(default)]
    code: String,
}

pub async fn setup(State(state): State<AppState>, SignedIn(user): SignedIn, headers: HeaderMap, Form(f): Form<SetupForm>) -> AppResult {
    let begun = confirmed(&state, &user, &headers, &f.password, &f.code, state.core.begin_totp_setup(&user)).await;
    done(&state, user, begun.map(drop)).await
}

#[derive(Deserialize)]
pub struct EnableForm {
    #[serde(default)]
    password: String,
    code: String,
}

pub async fn enable(State(state): State<AppState>, SignedIn(user): SignedIn, headers: HeaderMap, Form(f): Form<EnableForm>) -> AppResult {
    // `f.code` is the new authenticator's, so there's none to confirm this
    // with: refused if two-factor authentication is on after all.
    show_codes(&state, &user, confirmed(&state, &user, &headers, &f.password, "", state.core.enable_totp(&user, &f.code)).await).await
}

/// The security page with new recovery codes, which are shown only once.
async fn show_codes(state: &AppState, user: &User, codes: keel_core::Result<Vec<String>>) -> AppResult {
    match codes {
        Ok(codes) => security_page(state, user.clone(), Said { codes, ..Said::default() }).await,
        Err(keel_core::Error::Invalid(msg)) => refused(state, user.clone(), msg).await,
        Err(e) => Err(e.into()),
    }
}

/// Turning two-factor authentication off, or making new recovery codes:
/// the password and a second factor.
#[derive(Deserialize)]
pub struct SecondFactorForm {
    #[serde(default)]
    password: String,
    #[serde(default)]
    code: String,
}

pub async fn disable(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    headers: HeaderMap,
    Form(f): Form<SecondFactorForm>,
) -> AppResult {
    if !user.totp_enabled {
        return Ok(Redirect::to("/settings/security").into_response());
    }
    let off = confirmed(&state, &user, &headers, &f.password, &f.code, state.core.disable_totp(user.id)).await;
    done(&state, user, off).await
}

pub async fn recovery(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    headers: HeaderMap,
    Form(f): Form<SecondFactorForm>,
) -> AppResult {
    if !user.totp_enabled {
        return Ok(Redirect::to("/settings/security").into_response());
    }
    show_codes(&state, &user, confirmed(&state, &user, &headers, &f.password, &f.code, state.core.new_recovery_codes(user.id)).await).await
}

#[cfg(test)]
mod tests {
    use crate::tests::Site;

    #[tokio::test]
    async fn access_besides_the_password() {
        let site = Site::start("other-access", |_| ()).await;
        let (core, bob) = (&site.state.core, site.user("bob").await);
        let mut browser = site.signed_in("bob", 9999).await;
        browser.get("/settings/security").await.has(&["You have none."]);
        let mut tokens = Vec::new();
        for name in ["a", "b"] {
            tokens.push(core.create_token(bob.id, name, true, false, false, None).await.unwrap().1);
        }
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICfostx/oKp+O+xjcX255z9zQFvnoQ+vdTuFIYxBV87f";
        core.add_ssh_key(bob.id, "laptop", key).await.unwrap();
        browser.get("/settings/security?saved=reset").await.has(&["2 access tokens</a>", "1 SSH key</a>", "0 GPG keys</a>", "still work"]);
        browser.post("/settings/security/remove-access", &[]).await.has(&["Confirm it’s you"]);
        let removed = browser.post("/settings/security/remove-access", &[("confirm_password", "password1")]).await;
        assert_eq!(removed.to(), "/settings/security?saved=removed");
        browser.get("/settings/security?saved=removed").await.has(&["You have none.", "were removed."]);
        assert_eq!(core.other_access(bob.id).await.unwrap(), Default::default());
        for token in tokens {
            assert!(core.authenticate_token(&token).await.unwrap().is_none());
        }
    }
}
