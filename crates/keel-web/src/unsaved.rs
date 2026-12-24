//! Forms that came without a session: it ended while somebody was writing.
//! The browser can't bring back what they wrote, as keel has it keep no
//! pages, so they get to see it, to copy.

use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use askama::Template;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http_body::{Frame, SizeHint};

use crate::error::html;
use crate::session::{login_url, next_or_back};
use crate::{AppState, Page};

/// The fields that people write in, and what they're called.
const TEXTS: [(&str, &str); 9] = [
    ("title", "Title"),
    ("summary", "Summary"),
    ("message", "Message"),
    ("description", "Description"),
    ("body", "Text"),
    ("text", "Text"),
    ("notes", "Notes"),
    ("note", "Note"),
    ("bio", "Bio"),
];
/// As much as forms can have at all (axum's default limit).
const MAX_FORM: usize = 2 * 1024 * 1024;
/// How long to wait for the rest of the form.
const PATIENCE: Duration = Duration::from_secs(30);

/// Marks the answer that [`run`] replaces.
#[derive(Clone)]
struct Refused;

/// For a form that somebody has to be signed in for.
pub(crate) fn refused() -> Response {
    let mut res = StatusCode::FORBIDDEN.into_response();
    res.extensions_mut().insert(Refused);
    res
}

/// A request's body, to be read by the page it's for or, if that didn't, by
/// [`run`].
#[derive(Clone)]
struct Shared(Arc<Mutex<Body>>);

impl Shared {
    fn body(&self) -> MutexGuard<'_, Body> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl http_body::Body for Shared {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        Pin::new(&mut *self.body()).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.body().is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body().size_hint()
    }
}

#[derive(Template)]
#[template(path = "unsaved.html")]
struct UnsavedPage {
    page: Page,
    /// What the fields are called, what's in them, and how many lines to
    /// show.
    written: Vec<(&'static str, String, usize)>,
    login_url: String,
}

/// Handles a request; if that takes a form but nobody is signed in, answers
/// with what was in it.
pub(crate) async fn run(state: &AppState, req: Request, next: Next) -> Response {
    if req.method() == Method::GET || req.method() == Method::HEAD {
        return next.run(req).await;
    }
    let (parts, body) = req.into_parts();
    let back = next_or_back(state, &parts.headers, None);
    let kind = parts.headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let readable = kind.starts_with("application/x-www-form-urlencoded");
    let body = Shared(Arc::new(Mutex::new(body)));
    let res = next.run(Request::from_parts(parts, Body::new(body.clone()))).await;
    if res.extensions().get::<Refused>().is_none() {
        return res;
    }
    let written = if readable { written(body).await } else { Vec::new() };
    let page = UnsavedPage { page: Page::new(state, None, "You’re signed out"), written, login_url: login_url(&back) };
    let mut res = html(page).into_response();
    if res.status().is_success() {
        *res.status_mut() = StatusCode::FORBIDDEN;
    }
    res
}

async fn written(body: Shared) -> Vec<(&'static str, String, usize)> {
    let read = axum::body::to_bytes(Body::new(body), MAX_FORM);
    let Ok(Ok(form)) = tokio::time::timeout(PATIENCE, read).await else { return Vec::new() };
    let mut written = Vec::new();
    for (name, text) in form_urlencoded::parse(&form) {
        if let Some((_, label)) = TEXTS.iter().find(|(n, _)| *n == name)
            && !text.trim().is_empty()
        {
            written.push((*label, text.clone().into_owned(), text.lines().count().clamp(1, 20)));
        }
    }
    written
}

#[cfg(test)]
mod tests {
    use crate::tests::Site;

    #[tokio::test]
    async fn forms_sent_signed_out() {
        let site = Site::start("unsaved", |_| ()).await;
        site.state.core.create_repo(&site.user("ada").await, "x", "", false).await.unwrap();
        let mut browser = site.browser();
        browser.on = "/ada/x/issues/new?title=y".into();
        let form = [("title", "It <crashes>"), ("body", "First\n\nSecond"), ("milestone", "123454321"), ("description", " ")];
        let page = browser.post("/ada/x/issues", &form).await;
        assert_eq!(page.status, 403);
        page.has(&[
            "You’re signed out",
            r#"Title <textarea rows="1" readonly>It &#60;crashes&#62;</textarea>"#,
            "Text <textarea rows=\"3\" readonly>First\n\nSecond</textarea>",
            r#"href="/login?next=/ada/x/issues/new%3Ftitle%3Dy" target="_blank""#,
        ]);
        assert!(!page.text.contains("Description") && !page.text.contains("123454321"), "{}", page.text);
        let repo = site.state.core.repo("ada", "x").await.unwrap().unwrap().id;
        assert!(site.state.core.issue(repo, 1).await.unwrap().is_none());

        // Never passwords, or what was in other fields.
        browser.on = "/settings/account".into();
        let form = [("current", "password1"), ("new", "password2"), ("confirm", "password2")];
        let page = browser.post("/settings/account/password", &form).await;
        assert_eq!(page.status, 403);
        page.has(&["nothing was saved", r#"href="/login?next=/settings/account">Sign in</a>"#]);
        assert!(!page.text.contains("password1") && !page.text.contains("password2"));

        // The form goes to the page if somebody is signed in, whole.
        let long = "words".repeat(10_000);
        let form = [("title", "Long"), ("body", long.as_str())];
        browser.post("/ada/x/issues", &form).await.has(&["You’re signed out", &long]);
        let mut ada = site.signed_in("ada", 0).await;
        assert_eq!(ada.post("/ada/x/issues", &form).await.to(), "/ada/x/issues/1");
        assert_eq!(site.state.core.issue(repo, 1).await.unwrap().unwrap().body, long);
        // Not for a sign-in that ended while the form was open elsewhere,
        // or refusals of another kind.
        ada.on = "/ada/x/issues/1".into();
        ada.cookies.insert("keel_session".into(), "ended".into());
        ada.post("/ada/x/issues/1/comments", &[("body", "Fixed it"), ("action", "comment")]).await.has(&["Fixed it</textarea>"]);
        let refused = site.signed_in("bob", 0).await.post("/ada/x/settings", &[("description", "Mine")]).await;
        assert_eq!(refused.status, 403);
        assert!(!refused.text.contains("Mine"));
    }
}
