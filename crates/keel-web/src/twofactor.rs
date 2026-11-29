//! Two-factor authentication: the second sign-in step, and turning it on
//! and off in the settings.

use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Redirect};
use base64::Engine;
use keel_core::{SecondStep, User, totp_uri};
use serde::Deserialize;

use crate::error::{AppResult, html};
use crate::session::{SignedIn, cookie, cookie_name, safe_next, set_cookie, site_cookie};
use crate::{AppState, Page};

const COOKIE: &str = "keel_2fa";

fn challenge_cookie(state: &AppState, token: &str, max_age: i64) -> HeaderValue {
    site_cookie(state, COOKIE, token, max_age)
}

fn challenge_token<'a>(state: &AppState, headers: &'a HeaderMap) -> Option<&'a str> {
    cookie(headers, &cookie_name(state, COOKIE))
}

/// After the password was right: signs in, or asks for the second factor.
pub(crate) async fn sign_in(state: &AppState, user: &User, next: &str) -> AppResult {
    if !user.totp_enabled {
        let token = state.core.create_session(user.id).await?;
        return Ok(([(header::SET_COOKIE, set_cookie(state, &token))], Redirect::to(next)).into_response());
    }
    let token = state.core.start_login_challenge(user.id).await?;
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
    let valid = match challenge_token(&state, &headers) {
        Some(t) => state.core.login_challenge_valid(t).await?,
        None => false,
    };
    if !valid {
        return Ok(Redirect::to("/login").into_response());
    }
    html(SecondStepPage {
        page: Page::new(&state, None, "Two-factor authentication"),
        next: safe_next(q.next.as_deref()),
        error: None,
    })
}

#[derive(Deserialize)]
pub struct CodeForm {
    code: String,
    next: Option<String>,
}

pub async fn second(State(state): State<AppState>, headers: HeaderMap, Form(f): Form<CodeForm>) -> AppResult {
    let next = safe_next(f.next.as_deref());
    let Some(token) = challenge_token(&state, &headers) else {
        return Ok(Redirect::to("/login").into_response());
    };
    let error = match state.core.complete_login_challenge(token, &f.code).await? {
        SecondStep::SignedIn(user) => {
            let session = state.core.create_session(user.id).await?;
            let mut res = Redirect::to(&next).into_response();
            res.headers_mut().append(header::SET_COOKIE, set_cookie(&state, &session));
            res.headers_mut().append(header::SET_COOKIE, challenge_cookie(&state, "", 0));
            return Ok(res);
        }
        SecondStep::Expired => return Ok(Redirect::to("/login").into_response()),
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
    /// With single sign-on: the provider, and how the account is connected.
    sso: Option<SsoView>,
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

async fn security_page(state: &AppState, user: User, codes: Vec<String>, error: Option<String>) -> AppResult {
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
        page: Page::new(state, Some(fresh), "Security"),
        nav: "security",
        setup,
        codes,
        error,
    })
}

pub async fn security(State(state): State<AppState>, SignedIn(user): SignedIn) -> AppResult {
    security_page(&state, user, Vec::new(), None).await
}

#[derive(Deserialize)]
pub struct SetupForm {
    #[serde(default)]
    password: String,
    #[serde(default)]
    code: String,
}

pub async fn setup(State(state): State<AppState>, SignedIn(user): SignedIn, headers: HeaderMap, Form(f): Form<SetupForm>) -> AppResult {
    if let Some(refused) = confirmed_strong(&state, &user, &headers, &f.password, &f.code).await? {
        return Ok(refused);
    }
    if !user.totp_enabled {
        match state.core.begin_totp_setup(&user).await {
            // Invalid: it was turned on in the meantime.
            Ok(_) | Err(keel_core::Error::Invalid(_)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Redirect::to("/settings/security").into_response())
}

#[derive(Deserialize)]
pub struct EnableForm {
    #[serde(default)]
    password: String,
    code: String,
}

pub async fn enable(State(state): State<AppState>, SignedIn(user): SignedIn, headers: HeaderMap, Form(f): Form<EnableForm>) -> AppResult {
    // `f.code` is the new TOTP code being enrolled, so pass `""` here; if 2FA
    // were somehow already active, this rejects before reaching `enable_totp`.
    if let Some(refused) = confirmed_strong(&state, &user, &headers, &f.password, "").await? {
        return Ok(refused);
    }
    match state.core.enable_totp(&user, &f.code).await {
        Ok(codes) => security_page(&state, user, codes, None).await,
        Err(keel_core::Error::Invalid(msg)) => security_page(&state, user, Vec::new(), Some(msg)).await,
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

/// [`confirmed`], and a code from the authenticator app or a recovery code.
async fn confirmed_both(state: &AppState, user: &User, headers: &HeaderMap, f: &SecondFactorForm) -> AppResult<Option<axum::response::Response>> {
    confirmed_strong(state, user, headers, &f.password, &f.code).await
}

/// Confirms a sensitive security-page change using [`session::confirm_strong`],
/// returning `Some(security_page_with_error)` when confirmation fails.
pub(crate) async fn confirmed_strong(
    state: &AppState,
    user: &User,
    headers: &HeaderMap,
    password: &str,
    code: &str,
) -> AppResult<Option<axum::response::Response>> {
    match crate::session::confirm_strong(state, user, headers, password, code).await {
        Ok(()) => Ok(None),
        Err(keel_core::Error::Invalid(msg)) => Ok(Some(security_page(state, user.clone(), Vec::new(), Some(msg)).await?)),
        Err(e) => Err(e.into()),
    }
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
    if let Some(refused) = confirmed_both(&state, &user, &headers, &f).await? {
        return Ok(refused);
    }
    state.core.disable_totp(user.id).await?;
    Ok(Redirect::to("/settings/security").into_response())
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
    if let Some(refused) = confirmed_both(&state, &user, &headers, &f).await? {
        return Ok(refused);
    }
    let codes = state.core.new_recovery_codes(user.id).await?;
    security_page(&state, user, codes, None).await
}
