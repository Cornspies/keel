//! Account settings: email and password, SSH keys, access tokens.

use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect};
use keel_core::{AccessToken, GpgKey, SshKey, User};
use serde::Deserialize;

use crate::error::{AppResult, html};
use crate::render::{date, relative_time};
use crate::session::{self, SignedIn, confirmed};
use crate::{AppState, Page};

pub async fn index() -> Redirect {
    Redirect::to("/settings/account")
}

// ---------------------------------------------------------------------------
// Account
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "settings/account.html")]
struct AccountPage {
    page: Page,
    nav: &'static str,
    email: String,
    verified: bool,
    mail_enabled: bool,
    /// Commits made here carry `email`, not `given_email`.
    show_email: bool,
    given_email: String,
    email_error: Option<String>,
    password_error: Option<String>,
    notice: Option<&'static str>,
}

fn account_page(
    state: &AppState,
    user: User,
    email_error: Option<String>,
    password_error: Option<String>,
    notice: Option<&'static str>,
) -> AppResult {
    html(AccountPage {
        email: user.email.clone(),
        verified: user.email_verified,
        mail_enabled: state.core.mail_enabled(),
        show_email: user.show_email,
        given_email: state.core.given_email(&user),
        page: Page::new(state, Some(user), "Account settings"),
        nav: "account",
        email_error,
        password_error,
        notice,
    })
}

#[derive(Deserialize)]
pub struct NoticeQuery {
    saved: Option<String>,
}

pub async fn account(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    axum::extract::Query(q): axum::extract::Query<NoticeQuery>,
) -> AppResult {
    let notice = match q.saved.as_deref() {
        Some("email") => Some("Your email address was updated."),
        Some("email-link") => Some("Your email address was updated. We sent a link to it to verify it."),
        Some("email-wait") => Some(
            "Your email address was updated, but not verified: we've sent several links lately. Ask for another one later.",
        ),
        Some("verify") => Some("We sent a verification link to your email address. It works for 7 days."),
        Some("verify-wait") => Some(
            "We didn't send another link, as you got one a moment ago, or several lately: check your email (and spam folder), \
             or try again later.",
        ),
        Some("password") => Some("Your password was changed. Other sessions were signed out."),
        Some("commits") => Some("Saved."),
        _ => None,
    };
    account_page(&state, user, None, None, notice)
}

#[derive(Deserialize)]
pub struct EmailForm {
    email: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    code: String,
}

pub async fn change_email(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    headers: HeaderMap,
    Form(f): Form<EmailForm>,
) -> AppResult {
    match confirmed(&state, &user, &headers, &f.password, &f.code, state.core.set_email(&user, &f.email)).await {
        Ok(()) => {
            let saved = match state.core.user_by_id(user.id).await? {
                Some(user) if state.core.send_verification(&user).await? => "email-link",
                Some(user) if state.core.mail_enabled() && !user.email_verified => "email-wait",
                _ => "email",
            };
            Ok(Redirect::to(&format!("/settings/account?saved={saved}")).into_response())
        }
        Err(keel_core::Error::Invalid(msg)) => account_page(&state, user, Some(msg), None, None),
        Err(e) => Err(e.into()),
    }
}

#[derive(Deserialize)]
pub struct CommitsForm {
    /// There if commits may carry their address.
    show: Option<String>,
}

pub async fn commits(State(state): State<AppState>, SignedIn(user): SignedIn, Form(f): Form<CommitsForm>) -> AppResult {
    state.core.set_show_email(user.id, f.show.is_some()).await?;
    Ok(Redirect::to("/settings/account?saved=commits").into_response())
}

#[derive(Deserialize)]
pub struct PasswordForm {
    /// Empty for accounts without a password, which set their first one.
    #[serde(default)]
    current: String,
    new: String,
    confirm: String,
    #[serde(default)]
    code: String,
}

pub async fn change_password(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    headers: HeaderMap,
    Form(f): Form<PasswordForm>,
) -> AppResult {
    if f.new != f.confirm {
        let msg = "The new passwords don’t match.".to_owned();
        return account_page(&state, user, None, Some(msg), None);
    }
    match confirmed(&state, &user, &headers, &f.current, &f.code, state.core.set_password(user.id, &f.new)).await {
        // All sessions were revoked; keep this browser signed in.
        Ok(user) => Ok(session::start(&state, &user, Some(crate::now()), "/settings/account?saved=password").await?),
        Err(keel_core::Error::Invalid(msg)) => account_page(&state, user, None, Some(msg), None),
        Err(e) => Err(e.into()),
    }
}

pub async fn send_verification(State(state): State<AppState>, SignedIn(user): SignedIn) -> AppResult {
    let to = if state.core.send_verification(&user).await? { "verify" } else { "verify-wait" };
    Ok(Redirect::to(&format!("/settings/account?saved={to}")).into_response())
}

// ---------------------------------------------------------------------------
// Notifications
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "settings/notifications.html")]
struct NotificationsPage {
    page: Page,
    nav: &'static str,
    setting: String,
    email: String,
    verified: bool,
    mail_enabled: bool,
    notice: Option<&'static str>,
}

pub async fn notifications(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    axum::extract::Query(q): axum::extract::Query<NoticeQuery>,
) -> AppResult {
    html(NotificationsPage {
        setting: user.email_notifications.clone(),
        email: user.email.clone(),
        verified: user.email_verified,
        mail_enabled: state.core.mail_enabled(),
        notice: q.saved.is_some().then_some("Saved."),
        page: Page::new(&state, Some(user), "Notification settings"),
        nav: "notifications",
    })
}

#[derive(Deserialize)]
pub struct NotificationsForm {
    email: String,
}

pub async fn save_notifications(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Form(f): Form<NotificationsForm>,
) -> AppResult {
    state.core.set_email_notifications(user.id, &f.email).await?;
    Ok(Redirect::to("/settings/notifications?saved=1").into_response())
}

// ---------------------------------------------------------------------------
// SSH keys
// ---------------------------------------------------------------------------

struct KeyView {
    id: i64,
    name: String,
    fingerprint: String,
    added: String,
    last_used: Option<String>,
}

impl From<SshKey> for KeyView {
    fn from(k: SshKey) -> Self {
        Self {
            id: k.id,
            name: k.name,
            fingerprint: k.fingerprint,
            added: date(k.created_at),
            last_used: k.last_used_at.map(relative_time),
        }
    }
}

struct GpgKeyView {
    id: i64,
    key_id: String,
    emails: Vec<String>,
    added: String,
    expires: Option<String>,
}

impl From<GpgKey> for GpgKeyView {
    fn from(k: GpgKey) -> Self {
        Self {
            id: k.id,
            key_id: k.key_id().to_owned(),
            emails: k.emails().map(str::to_owned).collect(),
            added: date(k.created_at),
            expires: k.expires_at.map(date),
        }
    }
}

#[derive(Template)]
#[template(path = "settings/keys.html")]
struct KeysPage {
    page: Page,
    nav: &'static str,
    error: Option<String>,
    keys: Vec<KeyView>,
    name: String,
    key: String,
    ssh_enabled: bool,
    gpg_keys: Vec<GpgKeyView>,
    gpg_error: Option<String>,
    gpg_key: String,
}

/// What the forms held, to show them again with an error.
#[derive(Default)]
struct KeyForms {
    error: Option<String>,
    name: String,
    key: String,
    gpg_error: Option<String>,
    gpg_key: String,
}

async fn keys_page(state: &AppState, user: keel_core::User, forms: KeyForms) -> AppResult {
    let keys = state.core.ssh_keys(user.id).await?.into_iter().map(KeyView::from).collect();
    let gpg_keys = state.core.gpg_keys(user.id).await?.into_iter().map(GpgKeyView::from).collect();
    html(KeysPage {
        page: Page::new(state, Some(user), "SSH and GPG keys"),
        nav: "keys",
        error: forms.error,
        keys,
        name: forms.name,
        key: forms.key,
        ssh_enabled: state.core.config.ssh.is_some(),
        gpg_keys,
        gpg_error: forms.gpg_error,
        gpg_key: forms.gpg_key,
    })
}

pub async fn keys(State(state): State<AppState>, SignedIn(user): SignedIn) -> AppResult {
    keys_page(&state, user, KeyForms::default()).await
}

#[derive(Deserialize)]
pub struct GpgKeyForm {
    key: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    code: String,
}

// Adding keys and tokens needs to be `confirmed`: they grant access that
// outlasts a stolen session.

pub async fn add_gpg_key(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    headers: HeaderMap,
    Form(f): Form<GpgKeyForm>,
) -> AppResult {
    match confirmed(&state, &user, &headers, &f.password, &f.code, state.core.add_gpg_key(user.id, &f.key)).await {
        Ok(_) => Ok(Redirect::to("/settings/keys#gpg").into_response()),
        Err(keel_core::Error::Invalid(msg)) => {
            keys_page(&state, user, KeyForms { gpg_error: Some(msg), gpg_key: f.key, ..Default::default() }).await
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn delete_gpg_key(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path(id): Path<i64>,
) -> AppResult {
    state.core.delete_gpg_key(user.id, id).await?;
    Ok(Redirect::to("/settings/keys#gpg").into_response())
}

#[derive(Deserialize)]
pub struct KeyForm {
    #[serde(default)]
    name: String,
    key: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    code: String,
}

pub async fn add_key(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    headers: HeaderMap,
    Form(f): Form<KeyForm>,
) -> AppResult {
    match confirmed(&state, &user, &headers, &f.password, &f.code, state.core.add_ssh_key(user.id, &f.name, &f.key)).await {
        Ok(_) => Ok(Redirect::to("/settings/keys").into_response()),
        Err(keel_core::Error::Invalid(msg)) => {
            keys_page(&state, user, KeyForms { error: Some(msg), name: f.name, key: f.key, ..Default::default() }).await
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn delete_key(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path(id): Path<i64>,
) -> AppResult {
    state.core.delete_ssh_key(user.id, id).await?;
    Ok(Redirect::to("/settings/keys").into_response())
}

// ---------------------------------------------------------------------------
// Access tokens
// ---------------------------------------------------------------------------

struct TokenView {
    id: i64,
    name: String,
    hint: String,
    can_write: bool,
    site_admin: bool,
    manage_keys: bool,
    created: String,
    last_used: Option<String>,
    expires: Option<String>,
    expired: bool,
}

impl From<AccessToken> for TokenView {
    fn from(t: AccessToken) -> Self {
        Self {
            expired: t.is_expired(),
            id: t.id,
            name: t.name,
            hint: t.hint,
            can_write: t.can_write,
            site_admin: t.site_admin,
            manage_keys: t.manage_keys,
            created: date(t.created_at),
            last_used: t.last_used_at.map(relative_time),
            expires: t.expires_at.map(date),
        }
    }
}

#[derive(Template)]
#[template(path = "settings/tokens.html")]
struct TokensPage {
    page: Page,
    nav: &'static str,
    tokens: Vec<TokenView>,
    error: Option<String>,
    /// A token just created, shown once.
    created: Option<String>,
    username: String,
    clone_example: String,
    is_admin: bool,
    form: TokenForm,
}

/// The page with a token that was just `created`, or with what's wrong with
/// the form.
async fn tokens_page(state: &AppState, user: User, created: Option<String>, refused: Option<(String, TokenForm)>) -> AppResult {
    let (error, form) = refused.map_or_else(|| (None, TokenForm::default()), |(why, form)| (Some(why), form));
    let tokens = state.core.tokens(user.id).await?.into_iter().map(TokenView::from).collect();
    html(TokensPage {
        username: user.username.clone(),
        is_admin: user.is_admin,
        clone_example: state.core.config.http_clone_url(&user.username, "<repo>"),
        page: Page::new(state, Some(user), "Access tokens"),
        nav: "tokens",
        tokens,
        error,
        created,
        form,
    })
}

pub async fn tokens(State(state): State<AppState>, SignedIn(user): SignedIn) -> AppResult {
    tokens_page(&state, user, None, None).await
}

#[derive(Deserialize)]
#[serde(default)]
pub struct TokenForm {
    name: String,
    write: Option<String>,
    /// For administrators: the token may administer the site.
    admin: Option<String>,
    /// The token may add and remove SSH and GPG keys.
    keys: Option<String>,
    /// Days until expiry; empty for never.
    expires: String,
    password: String,
    code: String,
}

impl Default for TokenForm {
    fn default() -> Self {
        let empty = String::new;
        Self { name: empty(), write: None, admin: None, keys: None, expires: "90".into(), password: empty(), code: empty() }
    }
}

fn parse_token_expires(raw: &str) -> keel_core::Result<Option<i64>> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(None);
    }
    match s.parse::<i64>() {
        Ok(d) if (1..=3650).contains(&d) => Ok(Some(d)),
        _ => Err(keel_core::Error::Invalid(
            "Token expiration must be between 1 and 3650 days, or left blank.".into(),
        )),
    }
}

pub async fn create_token(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    headers: HeaderMap,
    Form(f): Form<TokenForm>,
) -> AppResult {
    let create = async {
        let expires = parse_token_expires(&f.expires)?;
        state.core.create_token(user.id, &f.name, f.write.is_some(), f.admin.is_some(), f.keys.is_some(), expires).await
    };
    match confirmed(&state, &user, &headers, &f.password, &f.code, create).await {
        // Rendered directly rather than redirecting: the secret must not
        // end up in a URL or be retrievable again.
        Ok((_, secret)) => tokens_page(&state, user, Some(secret), None).await,
        Err(keel_core::Error::Invalid(msg)) => tokens_page(&state, user, None, Some((msg, f))).await,
        Err(e) => Err(e.into()),
    }
}

pub async fn delete_token(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path(id): Path<i64>,
) -> AppResult {
    state.core.delete_token(user.id, id).await?;
    Ok(Redirect::to("/settings/tokens").into_response())
}

#[cfg(test)]
mod tests {
    use crate::tests::Site;

    /// Nobody's address is in commits made here unless they want that.
    #[tokio::test]
    async fn address_in_commits() {
        let site = Site::start("address-in-commits", |_| {}).await;
        let mut browser = site.signed_in("bob", 0).await;
        browser.on = "/settings/account".into();
        let bob = site.user("bob").await;
        let given = site.state.core.given_email(&bob);
        assert_eq!((given.as_str(), site.state.core.commit_email(&bob)), ("2+bob@users.noreply.127.0.0.1", given.clone()));
        browser.get("/settings/account").await.has(&[&given, r#"name="show">"#]);
        let saved = browser.post("/settings/account/commits", &[("show", "on")]).await;
        assert_eq!(saved.to(), "/settings/account?saved=commits");
        browser.get(saved.to()).await.has(&["Saved.", r#"name="show" checked>"#]);
        assert_eq!(site.state.core.commit_email(&site.user("bob").await), "bob@example.com");
        browser.post("/settings/account/commits", &[]).await;
        assert_eq!(site.state.core.commit_email(&site.user("bob").await), given);
    }
}
