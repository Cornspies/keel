//! Changes that a signed-in browser alone isn't enough for, because they
//! last longer than its session, or can't be undone: giving others access to
//! a repository, say, or deleting it. Unless somebody just showed that
//! they're the account's owner, they're asked for their password first.
//! (The settings for the account itself always ask for it; see
//! [`confirmed`](crate::session::confirmed).)

use askama::Template;
use axum::body::Body;
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use keel_core::User;

use crate::error::html;
use crate::session::{SignedIn, confirm, next_or_back, recently_confirmed, safe_next};
use crate::{AppError, AppState, Page};

const PASSWORD: &str = "confirm_password";
const CODE: &str = "confirm_code";
/// The page to go back to instead.
const BACK: &str = "confirm_back";

/// The signed-in user, and what they sent (`Form`, say).
pub struct Confirmed<T>(pub User, pub T);

impl<T: FromRequest<AppState>> FromRequest<AppState> for Confirmed<T> {
    type Rejection = Response;

    async fn from_request(req: Request, state: &AppState) -> Result<Self, Response> {
        let (mut parts, body) = req.into_parts();
        let SignedIn(user) = SignedIn::from_request_parts(&mut parts, state).await?;
        let sent = Bytes::from_request(Request::from_parts(parts.clone(), body), state).await.map_err(IntoResponse::into_response)?;
        if let Some(page) = ask(state, &user, &parts.headers, parts.uri.path(), &sent).await.map_err(IntoResponse::into_response)? {
            return Err(page);
        }
        let sent = T::from_request(Request::from_parts(parts, Body::from(sent)), state).await.map_err(IntoResponse::into_response)?;
        Ok(Self(user, sent))
    }
}

#[derive(Template)]
#[template(path = "confirm.html")]
struct ConfirmPage {
    page: Page,
    error: Option<String>,
    username: String,
    /// The form, to send it again with the password.
    action: String,
    fields: Vec<(String, String)>,
    back: String,
}

/// The page that asks for the password, unless that's not needed or the form
/// has it.
async fn ask(state: &AppState, user: &User, headers: &HeaderMap, action: &str, form: &[u8]) -> Result<Option<Response>, AppError> {
    if recently_confirmed(state, headers).await? {
        return Ok(None);
    }
    let (mut password, mut code, mut back, mut fields) = (None, String::new(), None, Vec::new());
    for (name, value) in form_urlencoded::parse(form).into_owned() {
        match name.as_str() {
            PASSWORD => password = Some(value),
            CODE => code = value,
            BACK => back = Some(value),
            _ => fields.push((name, value)),
        }
    }
    let error = match password {
        None => None,
        Some(password) => match confirm(state, user, headers, &password, &code).await {
            Ok(_) => return Ok(None),
            Err(keel_core::Error::Invalid(why)) => Some(why),
            Err(e) => return Err(e.into()),
        },
    };
    let back = match back {
        Some(back) => safe_next(Some(&back)),
        None => next_or_back(state, headers, None),
    };
    let page = Page::new(state, Some(user.clone()), "Confirm it’s you");
    html(ConfirmPage { page, error, username: user.username.clone(), action: action.to_owned(), fields, back }).map(Some)
}

#[cfg(test)]
mod tests {
    use crate::session::CONFIRMED_SECS;
    use crate::tests::Site;

    #[tokio::test]
    async fn changes_that_ask_for_the_password() {
        let site = Site::start("confirm", |_| ()).await;
        let core = &site.state.core;
        let ada = site.user("ada").await;
        let repo = core.create_repo(&ada, "x", "", false).await.unwrap();
        let org = core.create_org(&ada, "acme").await.unwrap();
        let bobs = async || core.invitations_to(keel_core::Place::Repo(repo.id)).await.unwrap().len();
        let bob = [("username", "bob"), ("role", "write\"><b>")];

        let mut browser = site.signed_in("ada", CONFIRMED_SECS + 1).await;
        browser.on = "/ada/x/settings".into();
        let ask = browser.post("/ada/x/collaborators", &bob).await;
        assert_eq!((ask.status, bobs().await), (200, 0));
        // The page has the form, to send again.
        ask.has(&[
            "Confirm it’s you",
            r#"action="/ada/x/collaborators""#,
            r#"name="username" value="bob""#,
            r#"name="role" value="write&#34;&#62;&#60;b&#62;""#,
            r#"name="confirm_back" value="/ada/x/settings""#,
            r#"<a href="/ada/x/settings">Cancel</a>"#,
        ]);
        browser.on = "/ada/x/collaborators".into();
        let with = |password| [("username", "bob"), ("role", "write"), ("confirm_back", "/ada/x/settings"), ("confirm_password", password)];
        for (password, why) in [("", "Enter your password."), ("wrong", "Your password is incorrect.")] {
            let ask = browser.post("/ada/x/collaborators", &with(password)).await;
            ask.has(&[why, r#"name="username" value="bob""#, r#"<a href="/ada/x/settings">Cancel</a>"#]);
            assert_eq!(ask.text.matches("confirm_password").count(), 1, "the wrong one isn't sent again");
        }
        assert_eq!(bobs().await, 0);
        let done = browser.post("/ada/x/collaborators", &with("password1")).await;
        assert_eq!((done.status, done.to(), bobs().await), (303, "/ada/x/settings#collaborators", 1));

        // That does for ten minutes, for all of them, in this browser.
        assert_eq!(browser.post("/org/acme/members", &[("username", "bob"), ("role", "member")]).await.to(), "/org/acme/settings#invitations");
        assert_eq!(core.invitations_to(keel_core::Place::Org(org.id)).await.unwrap().len(), 1);
        let mut other = site.signed_in("ada", CONFIRMED_SECS + 1).await;
        let deploy_key = [("title", "ci"), ("key", "nonsense")];
        for (path, form) in [
            ("/ada/x/settings/keys", &deploy_key[..]),
            ("/ada/x/settings/push-mirrors", &[("url", "https://example.com/x.git")]),
            ("/ada/x/settings/hooks", &[("url", "https://example.com/hook")]),
            ("/org/acme/settings/hooks", &[("url", "https://example.com/hook")]),
            ("/ada/x/transfer", &[("new_owner", "acme"), ("confirm", "ada/x")]),
            ("/ada/x/delete", &[("confirm", "ada/x")]),
            ("/ada/x/settings/unused", &[]),
            ("/ada/x/pull/1/delete", &[]),
            ("/org/acme/members", &[("username", "bob"), ("role", "owner")]),
            ("/org/acme/delete", &[]),
        ] {
            other.post(path, form).await.has(&["Confirm it’s you"]);
        }
        assert!(core.repo("ada", "x").await.unwrap().is_some() && core.user_by_name("acme").await.unwrap().is_some());
        other.on = "http://elsewhere.example/".into();
        other.post("/org/acme/delete", &[]).await.has(&[r#"<a href="/">Cancel</a>"#]);
        // Forms without fields work too.
        let done = other.post("/org/acme/delete", &[("confirm_password", "password1")]).await;
        assert_eq!((done.status, done.to()), (303, "/"));
        assert!(core.user_by_name("acme").await.unwrap().is_none());
        // It doesn't give rights, nor tell of what there is.
        let mut bobs = site.signed_in("bob", 0).await;
        assert_eq!(bobs.post("/ada/x/delete", &[("confirm", "ada/x")]).await.status, 403);
        assert_eq!(bobs.post("/ada/y/delete", &[("confirm", "ada/y")]).await.status, 404);
        assert_eq!(site.browser().post("/ada/x/delete", &[("confirm", "ada/x")]).await.status, 403);
        assert!(core.repo("ada", "x").await.unwrap().is_some());
        // Taking rights away is no reason to ask.
        let mut other = site.signed_in("ada", CONFIRMED_SECS + 1).await;
        let bob = site.user("bob").await.id;
        assert_eq!(other.post(&format!("/ada/x/collaborators/{bob}/remove"), &[]).await.to(), "/ada/x/settings#collaborators");
    }

    /// Accounts made with single sign-on have none.
    #[tokio::test]
    async fn without_a_password() {
        let site = Site::start("no-password", |config| {
            config.oidc = Some(keel_core::OidcConfig {
                issuer: "http://127.0.0.1:9".into(),
                client_id: "keel".into(),
                client_secret: "secret".into(),
                name: "Example ID".into(),
                allow_signup: true,
                link_by_email: false,
            });
        })
        .await;
        let core = &site.state.core;
        let claims = keel_core::Claims { issuer: "http://127.0.0.1:9".into(), subject: "1".into(), email: "sam@example.com".into(), username: "sam".into(), ..Default::default() };
        core.sso_sign_in(&claims, true, false).await.unwrap();
        core.create_repo(&site.user("sam").await, "x", "", false).await.unwrap();
        let form = [("confirm", "sam/x")];
        let mut browser = site.signed_in("sam", CONFIRMED_SECS + 1).await;
        browser.on = "/sam/x/settings".into();
        let ask = browser.post("/sam/x/delete", &form).await;
        ask.has(&[r#"href="/login/oidc?confirm=1&amp;next=/sam/x/settings">Sign in with Example ID again"#]);
        assert!(!ask.text.contains("confirm_password"));
        browser.post("/sam/x/delete", &[("confirm", "sam/x"), ("confirm_password", "")]).await.has(&["Sign in with Example ID again first"]);
        assert!(core.repo("sam", "x").await.unwrap().is_some());
        assert_eq!(site.signed_in("sam", 5).await.post("/sam/x/delete", &form).await.to(), "/sam");
        assert!(core.repo("sam", "x").await.unwrap().is_none());
    }
}
