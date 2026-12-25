//! What somebody wrote in a form that wasn't taken: their session ended
//! while they were writing, or the answer is an error page. They get to see
//! it there, to copy. (Most forms say themselves what's wrong with what was
//! typed, and have it in their fields again; see [`Editing`] too.)

use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use askama::Template;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http_body::{Frame, SizeHint};

use crate::error::{AppResult, ErrorPage, html, why};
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

/// Text from a form.
pub(crate) struct Written {
    /// What the field is called.
    pub label: &'static str,
    pub text: String,
    /// How many of its lines to show.
    pub lines: usize,
}

impl Written {
    pub(crate) fn new(label: &'static str, text: impl Into<String>) -> Self {
        let text = text.into();
        Self { label, lines: text.lines().count().clamp(1, 20), text }
    }
}

/// What a form for changing a text has besides that text.
#[derive(Default)]
pub(crate) struct Editing {
    /// The digest of the text that they saw when they began.
    pub was: String,
    /// Why the change was refused.
    pub error: Option<String>,
    /// What it says now, if somebody else changed it in the meantime.
    pub now: Vec<Written>,
}

impl Editing {
    /// `digest` is that of the text as it is now. After a `refused` change:
    /// what the form had as [`was`](Self::was), and why.
    pub(crate) fn new(digest: String, refused: Option<(String, keel_core::Error)>, now: impl FnOnce() -> Vec<Written>) -> AppResult<Self> {
        let Some((was, e)) = refused else { return Ok(Self { was: digest, ..Self::default() }) };
        let stale = matches!(e, keel_core::Error::Conflict(_));
        let why = why(e)?;
        Ok(if stale {
            let error = Some(format!("{why} What it says now is below, and saving again replaces that."));
            Self { was: digest, error, now: now() }
        } else {
            Self { was, error: Some(why), now: Vec::new() }
        })
    }
}

/// Marks the answer that [`run`] replaces.
#[derive(Clone)]
struct Refused;

/// For a form that somebody has to be signed in for.
pub(crate) fn refused() -> Response {
    let mut res = StatusCode::FORBIDDEN.into_response();
    res.extensions_mut().insert(Refused);
    res
}

/// A form on its way to the page that it's for: what was read of it stays
/// here, up to [`MAX_FORM`] bytes.
struct Form {
    body: Body,
    ended: bool,
    read: Vec<Bytes>,
    len: usize,
}

/// The same form for the page and for [`run`].
#[derive(Clone)]
struct Shared(Arc<Mutex<Form>>);

impl Shared {
    fn new(body: Body) -> Self {
        Self(Arc::new(Mutex::new(Form { body, ended: false, read: Vec::new(), len: 0 })))
    }

    fn form(&self) -> MutexGuard<'_, Form> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl http_body::Body for Shared {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let form = &mut *self.form();
        if form.ended {
            return Poll::Ready(None);
        }
        let frame = ready!(Pin::new(&mut form.body).poll_frame(cx));
        match &frame {
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    form.len += data.len();
                    if form.len <= MAX_FORM {
                        form.read.push(data.clone());
                    }
                }
            }
            _ => form.ended = true,
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        let form = self.form();
        form.ended || form.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let form = self.form();
        if form.ended { SizeHint::with_exact(0) } else { form.body.size_hint() }
    }
}

#[derive(Template)]
#[template(path = "unsaved.html")]
struct UnsavedPage {
    page: Page,
    written: Vec<Written>,
    login_url: String,
}

/// Handles a request; if that takes a form but nobody is signed in, or if
/// the answer is an error page, it says what was written in the form.
pub(crate) async fn run(state: &AppState, req: Request, next: Next) -> Response {
    if req.method() == Method::GET || req.method() == Method::HEAD {
        return next.run(req).await;
    }
    let (parts, body) = req.into_parts();
    let back = next_or_back(state, &parts.headers, None);
    let kind = parts.headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default();
    // Not one with files.
    let (form, body) = if kind.starts_with("application/x-www-form-urlencoded") {
        let form = Shared::new(body);
        (Some(form.clone()), Body::new(form))
    } else {
        (None, body)
    };
    let mut res = next.run(Request::from_parts(parts, body)).await;
    let error = res.extensions_mut().remove::<ErrorPage>();
    if error.is_none() && res.extensions().get::<Refused>().is_none() {
        return res;
    }
    let written = match form {
        Some(form) => written(form).await,
        None => Vec::new(),
    };
    if let Some(error) = error {
        if !written.is_empty() && let Some(page) = error.with(written) {
            *res.body_mut() = page.into();
        }
        return res;
    }
    let page = UnsavedPage { page: Page::new(state, None, "You’re signed out"), written, login_url: login_url(&back) };
    let mut res = html(page).into_response();
    if res.status().is_success() {
        *res.status_mut() = StatusCode::FORBIDDEN;
    }
    res
}

async fn written(form: Shared) -> Vec<Written> {
    // The page needn't have read all of it, or anything.
    let rest = axum::body::to_bytes(Body::new(form.clone()), MAX_FORM);
    let Ok(Ok(_)) = tokio::time::timeout(PATIENCE, rest).await else { return Vec::new() };
    let form = form.form();
    if form.len > MAX_FORM {
        return Vec::new();
    }
    let mut written = Vec::new();
    for (name, text) in form_urlencoded::parse(&form.read.concat()) {
        if let Some((_, label)) = TEXTS.iter().find(|(n, _)| *n == name)
            && !text.trim().is_empty()
        {
            written.push(Written::new(label, text));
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
            "Title <textarea rows=\"1\" readonly>\nIt &#60;crashes&#62;</textarea>",
            "Text <textarea rows=\"3\" readonly>\nFirst\n\nSecond</textarea>",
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
        // Also if the sign-in ended while the form was open.
        ada.on = "/ada/x/issues/1".into();
        ada.cookies.insert("keel_session".into(), "ended".into());
        ada.post("/ada/x/issues/1/comments", &[("body", "Fixed it"), ("action", "comment")]).await.has(&["Fixed it</textarea>"]);
    }

    #[tokio::test]
    async fn error_pages_say_what_was_written() {
        let site = Site::start("written", |_| ()).await;
        let core = &site.state.core;
        core.create_repo(&site.user("ada").await, "x", "", false).await.unwrap();
        let mut bob = site.signed_in("bob", 0).await;
        // Refused before the page looked at the form, and after.
        let page = bob.post("/ada/x/settings", &[("description", "Mine & more"), ("confirm_password", "password1")]).await;
        assert_eq!(page.status, 403);
        page.has(&["Here’s what you wrote, to copy before you go on:", "Description <textarea rows=\"1\" readonly>\nMine &#38; more</textarea>"]);
        assert!(!page.text.contains("password1"));
        let page = bob.post("/ada/x/issues/7/comments", &[("body", "One\ntwo\nthree"), ("action", "comment")]).await;
        assert_eq!(page.status, 404);
        page.has(&["This page doesn’t exist", "Text <textarea rows=\"3\" readonly>\nOne\ntwo\nthree</textarea>"]);
        // Nothing was written, or it's no form.
        assert!(!bob.post("/ada/x/issues/7/comments", &[("body", "\n")]).await.text.contains("what you wrote"));
        assert!(!bob.upload("/ada/x/releases/1/assets", "body", b"text").await.text.contains("what you wrote"));
        assert!(!bob.get("/ada/x/issues/7?body=text").await.text.contains("what you wrote"));
    }

    /// Refused forms have what was typed in their fields again.
    #[tokio::test]
    async fn forms_keep_what_was_typed() {
        let site = Site::start("kept-fields", |c| c.webhook_allow_private = true).await;
        let core = &site.state.core;
        let ada = site.user("ada").await;
        let repo = core.create_repo(&ada, "x", "", false).await.unwrap();
        core.create_org(&ada, "acme").await.unwrap();
        let mut browser = site.signed_in("ada", 0).await;

        let form = [("name", ""), ("write", "on"), ("expires", "365"), ("password", "password1")];
        let page = browser.post("/settings/tokens", &form).await;
        page.has(&["flash-error", "name=\"write\" checked", "<option value=\"365\" selected>"]);
        assert!(!page.text.contains("password1"));
        let page = browser.post("/org/acme/members", &[("username", "no-one"), ("role", "owner")]).await;
        page.has(&["flash-error", "value=\"no-one\"", "<option value=\"owner\" selected>"]);
        let form = [("name", "m"), ("mirror_url", "nowhere"), ("mirror_username", "me"), ("mirror_password", "secret-1"), ("mirror_interval", "86400")];
        let page = browser.post("/new", &form).await;
        page.has(&["flash-error", "<details class=\"mirror-options\" open>", "value=\"nowhere\"", "value=\"me\"", "<option value=\"86400\" selected>"]);
        assert!(!page.text.contains("secret-1"));

        // The menu for the label that it was is open.
        let labels = core.labels(repo.id).await.unwrap();
        let bug = labels.iter().find(|l| l.name == "bug").unwrap().id;
        let page = browser.post(&format!("/ada/x/labels/{bug}"), &[("name", "Question"), ("color", "teal"), ("description", "Why?")]).await;
        page.has(&["label-edit\" open>", "value=\"Question\"", "<option value=\"teal\" selected>", "value=\"Why?\""]);
        assert_eq!(page.text.matches(" open>").count(), 1);

        // Webhooks. A secret isn't shown again, but asked for.
        let hooks = "/ada/x/settings/hooks";
        let form = [("url", "ftp://example.com"), ("secret", "secret-1"), ("events", "issues")];
        let page = browser.post(hooks, &form).await;
        page.has(&["flash-error", "value=\"ftp://example.com\"", "Enter it again.", "value=\"issues\" checked"]);
        assert!(!page.text.contains("secret-1") && !page.text.contains("name=\"active\" checked"));
        let hook = core.create_webhook(keel_core::HookOwner::Repo(repo.id), "http://127.0.0.1:9/a", "", &["push".into()], true).await.unwrap();
        let page = browser.post(&format!("{hooks}/{}", hook.id), &form).await;
        page.has(&["flash-error", "hook-title\">http://127.0.0.1:9/a</h2>", "value=\"ftp://example.com\"", "Enter the new one again."]);
        page.has(&["value=\"issues\" checked"]);
        assert!(!page.text.contains("value=\"push\" checked") && !page.text.contains("name=\"active\" checked"));

        // Cards of a board.
        let board = core.create_project(keel_core::ProjectOwner::Repo(repo.id), &ada, "Plan", "", true).await.unwrap();
        let columns = core.project_columns(board.id).await.unwrap();
        let second = columns[1].id.to_string();
        let long = format!("{}<end>", "x".repeat(2000));
        let page = browser.post("/ada/x/projects/1/cards", &[("column", &second), ("text", &long)]).await;
        page.has(&["Notes can be at most 2000 characters.", "x&#60;end&#62;</textarea>"]);
        let open = page.text.split_once("<details class=\"board-add\" open>").unwrap().1;
        assert!(open.contains(&format!("data-for=\"{second}\"")) && !open.contains("board-add\" open"));
        browser.post("/ada/x/projects/1/cards", &[("column", &second), ("text", "#9")]).await.has(&["There&#39;s no issue or pull request #9.", "\n#9</textarea>"]);
        browser.post("/ada/x/projects/1/cards", &[("column", &second), ("text", "Tea")]).await.to();
        let card = core.project_cards(board.id).await.unwrap()[0].clone();
        let note = format!("/ada/x/projects/1/cards/{}/note", card.id);
        let page = browser.post(&note, &[("note", &long), ("was", &card.digest())]).await;
        page.has(&["Notes need 1 to 2000 characters.", "card-menu\" open>", "x&#60;end&#62;</textarea>"]);
        assert_eq!(page.field("was"), card.digest());
    }

    /// Texts that several people change: nobody's changes are replaced
    /// unseen.
    #[tokio::test]
    async fn older_texts() {
        let site = Site::start("older-texts", |_| ()).await;
        let core = &site.state.core;
        let ada = site.user("ada").await;
        let repo = core.create_repo(&ada, "x", "", false).await.unwrap();
        let mut browser = site.signed_in("ada", 0).await;
        let stale = ["This was changed while you were writing. What it says now is below", "What it says now</h3>"];

        let id = core.create_milestone(repo.id, "v1", "Soon", None).await.unwrap();
        let edit = format!("/ada/x/milestones/{id}/edit");
        let was = browser.get(&edit).await.field("was").to_owned();
        core.edit_milestone(repo.id, id, "v1", "Later", Some(1_800_000_000), None).await.unwrap();
        let mine = |was| [("title", "v1.0"), ("description", "Now"), ("due_on", ""), ("was", was)];
        let page = browser.post(&edit, &mine(&was)).await;
        page.has(&stale);
        page.has(&["value=\"v1.0\"", "Now</textarea>", "Later</textarea>", "2027-01-15</textarea>"]);
        let now = page.field("was").to_owned();
        assert_eq!(browser.post(&edit, &mine(&now)).await.to(), "/ada/x/milestones");
        assert_eq!(core.milestone(repo.id, id).await.unwrap().unwrap().description, "Now");
        let page = browser.post(&edit, &[("title", "v1.1"), ("due_on", "soon"), ("was", "")]).await;
        page.has(&["flash-error", "value=\"soon\"", "value=\"v1.1\""]);

        let board = core.create_project(keel_core::ProjectOwner::Repo(repo.id), &ada, "Plan", "A", true).await.unwrap();
        let was = browser.get("/ada/x/projects/1/edit").await.field("was").to_owned();
        core.edit_project(&board, "Plan", "B", &ada, None).await.unwrap();
        let mine = |was| [("title", "Plan"), ("description", "C"), ("was", was)];
        let page = browser.post("/ada/x/projects/1/edit", &mine(&was)).await;
        page.has(&stale);
        page.has(&["\nC</textarea>", "\nB</textarea>"]);
        let now = page.field("was").to_owned();
        assert_eq!(browser.post("/ada/x/projects/1/edit", &mine(&now)).await.to(), "/ada/x/projects/1");

        // A note is on its card.
        let column = core.project_columns(board.id).await.unwrap()[0].id;
        let card = core.add_note_card(&board, column, "Tea", &ada).await.unwrap();
        let was = browser.get("/ada/x/projects/1").await.field("was").to_owned();
        core.edit_note_card(&board, card, "Coffee", &ada, None).await.unwrap();
        let note = format!("/ada/x/projects/1/cards/{card}/note");
        let page = browser.post(&note, &[("note", "Water"), ("was", &was)]).await;
        page.has(&["What it says now is on its card", "Coffee", "card-menu\" open>", "\nWater</textarea>"]);
        let now = page.field("was").to_owned();
        assert_eq!(browser.post(&note, &[("note", "Water"), ("was", &now)]).await.to(), "/ada/x/projects/1");

        // A release. If it can't be published, its text is saved anyway.
        crate::repo::with_git(&site.state, &repo, |g| {
            Ok(g.commit_files("main", None, &[("a", Some(b"a"))], "x", &keel_git::Identity::new("Ada", "ada@example.com"))?)
        })
        .await
        .unwrap();
        let release = core.create_release(&repo, &ada, "v1", "main", "One", "Old", true, false).await.unwrap();
        let edit = format!("/ada/x/releases/{}/edit", release.id);
        let was = browser.get(&edit).await.field("was").to_owned();
        core.edit_release(&release, &ada, None, Some("Newer"), Some(true), None).await.unwrap();
        let mine = |was, action| [("title", "One"), ("notes", "Mine"), ("was", was), ("action", action)];
        let page = browser.post(&edit, &mine(&was, "publish")).await;
        page.has(&stale);
        page.has(&["\nMine</textarea>", "\nNewer</textarea>", "\nPre-release</textarea>"]);
        assert!(core.release(repo.id, release.id).await.unwrap().unwrap().draft);
        let now = page.field("was").to_owned();
        crate::tests::git(&core.repo_path(&repo), &["update-ref", "-d", "refs/heads/main"], "");
        let page = browser.post(&edit, &mine(&now, "publish")).await;
        page.has(&["flash-error", "\nMine</textarea>"]);
        assert!(!page.text.contains("What it says now"));
        let saved = core.release(repo.id, release.id).await.unwrap().unwrap();
        assert_eq!((saved.notes.as_str(), page.field("was")), ("Mine", saved.digest().as_str()));
    }
}
