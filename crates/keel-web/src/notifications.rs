//! The notification inbox, watching repositories and subscribing to issues.

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Redirect, Response};
use keel_core::User;
use serde::Deserialize;

use crate::error::{AppResult, html};
use crate::extract::{Path, Query};
use crate::invitations::InvitationView;
use crate::issues::{issue_url, load_issue};
use crate::render::{datetime, relative_time};
use crate::repo::load;
use crate::session::{SignedIn, referring_page};
use crate::{AppState, Page};

const PER_PAGE: i64 = 50;
/// They're above the notifications, so it's fewer.
const INVITATIONS_PER_PAGE: i64 = 10;

pub(crate) struct NotificationView {
    pub issue_id: i64,
    pub repo: String,
    pub url: String,
    pub number: i64,
    pub title: String,
    pub is_pull: bool,
    pub state: String,
    pub reason: &'static str,
    pub summary: String,
    pub when: String,
    pub when_full: String,
    pub unread: bool,
}

fn reason_label(reason: &str) -> &'static str {
    match reason {
        "assigned" => "Assigned",
        "review_requested" => "Review requested",
        "mentioned" => "Mentioned",
        "author" => "Author",
        "participating" => "Participating",
        "auto_merge" => "Auto-merge",
        "subscribed" => "Subscribed",
        _ => "Watching",
    }
}

#[derive(Template)]
#[template(path = "notifications.html")]
struct InboxPage {
    page: Page,
    /// Why an invitation couldn't be answered.
    error: Option<String>,
    /// Those that wait for an answer.
    invitations: Vec<InvitationView>,
    /// Those declined, among all. They're below the rest: strangers could
    /// take the top of the page for 30 days otherwise.
    declined: Vec<InvitationView>,
    /// How many wait for an answer.
    waiting: i64,
    /// More than this page shows.
    decline_all: bool,
    items: Vec<NotificationView>,
    show_all: bool,
    /// Without the invitations.
    unread: i64,
    newer_url: Option<String>,
    older_url: Option<String>,
}

#[derive(Default, Deserialize)]
pub struct InboxQuery {
    all: Option<String>,
    page: Option<i64>,
}

pub async fn inbox(State(state): State<AppState>, SignedIn(user): SignedIn, Query(q): Query<InboxQuery>) -> AppResult {
    inbox_page(&state, user, q, None).await
}

pub(crate) async fn inbox_page(state: &AppState, user: User, q: InboxQuery, error: Option<String>) -> AppResult {
    let show_all = q.all.is_some();
    let page_no = q.page.unwrap_or(1).clamp(1, 100_000);
    let (unread, waiting) = state.core.inbox_counts(user.id).await?;
    let last = ((unread - 1).max(0) / PER_PAGE).max((waiting - 1).max(0) / INVITATIONS_PER_PAGE) + 1;
    if !show_all && page_no > last {
        // The last one on the page was read, or answered.
        return Ok(Redirect::to(&format!("/notifications?page={last}")).into_response());
    }
    let mut rows = state.core.notifications(user.id, !show_all, (page_no - 1) * PER_PAGE, PER_PAGE + 1).await?;
    let mut invitations =
        state.core.invitations_of(user.id, show_all, (page_no - 1) * INVITATIONS_PER_PAGE, INVITATIONS_PER_PAGE + 1).await?;
    let has_more = rows.len() as i64 > PER_PAGE || invitations.len() as i64 > INVITATIONS_PER_PAGE;
    rows.truncate(PER_PAGE as usize);
    invitations.truncate(INVITATIONS_PER_PAGE as usize);
    let (declined, invitations): (Vec<_>, Vec<_>) = invitations.into_iter().map(InvitationView::from).partition(|i| i.declined);
    let here = if show_all { "/notifications?all=1&" } else { "/notifications?" };
    let items = rows
        .into_iter()
        .map(|n| {
            let kind = if n.is_pull { "pull" } else { "issues" };
            NotificationView {
                url: format!("/{}/{}/{kind}/{}", n.owner, n.repo, n.number),
                repo: format!("{}/{}", n.owner, n.repo),
                issue_id: n.issue_id,
                number: n.number,
                title: n.title,
                is_pull: n.is_pull,
                state: n.state,
                reason: reason_label(&n.reason),
                summary: match n.actor {
                    Some(actor) => format!("{actor} {}", n.activity),
                    None => n.activity,
                },
                when: relative_time(n.updated_at),
                when_full: datetime(n.updated_at),
                unread: n.unread,
            }
        })
        .collect();
    html(InboxPage {
        page: Page::new(state, Some(user), "Notifications"),
        error,
        decline_all: waiting > invitations.len() as i64,
        invitations,
        declined,
        waiting,
        items,
        show_all,
        unread,
        newer_url: (page_no > 1).then(|| format!("{here}page={}", page_no - 1)),
        older_url: has_more.then(|| format!("{here}page={}", page_no + 1)),
    })
}

pub async fn mark_all_read(State(state): State<AppState>, SignedIn(user): SignedIn) -> AppResult {
    state.core.mark_all_read(user.id).await?;
    state.refresh_unread(user.id).await?;
    Ok(Redirect::to("/notifications").into_response())
}

pub async fn mark_read(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path(issue_id): Path<i64>,
    headers: HeaderMap,
) -> AppResult {
    state.core.mark_issue_read(user.id, issue_id).await?;
    state.refresh_unread(user.id).await?;
    Ok(on_with_inbox(&state, &headers))
}

/// On with the page that they're working through.
pub(crate) fn on_with_inbox(state: &AppState, headers: &HeaderMap) -> Response {
    let page = referring_page(state, headers).filter(|page| page.split('?').next() == Some("/notifications"));
    Redirect::to(page.unwrap_or("/notifications")).into_response()
}

#[derive(Deserialize)]
pub struct ToggleForm {
    /// `on` or `off`.
    to: String,
}

pub async fn watch(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    Form(f): Form<ToggleForm>,
) -> AppResult {
    let (repo, _) = load(&state, Some(&user), &owner, &name).await?;
    let on = f.to == "on";
    state.core.set_watching(user.id, repo.id, on).await?;
    if crate::stars::wants_json(&headers) {
        return Ok(crate::stars::toggled(on, state.core.watcher_count(repo.id).await?));
    }
    Ok(Redirect::to(&format!("/{}/{}", repo.owner, repo.name)).into_response())
}

pub async fn subscribe(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    headers: axum::http::HeaderMap,
    Form(f): Form<ToggleForm>,
) -> AppResult {
    let (repo, _) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    let on = f.to == "on";
    state.core.set_subscription(user.id, issue.id, on).await?;
    if crate::stars::wants_json(&headers) {
        return Ok(crate::stars::toggled(on, 0));
    }
    Ok(Redirect::to(&issue_url(&repo, &issue)).into_response())
}

#[cfg(test)]
mod tests {
    use super::PER_PAGE;
    use crate::tests::Site;

    /// Whoever goes through the list stays where they are.
    #[tokio::test]
    async fn done_stays_on_the_page() {
        let site = Site::start("inbox", |_| {}).await;
        let core = &site.state.core;
        let (ada, bob) = (site.user("ada").await, site.user("bob").await);
        let repo = core.create_repo(&ada, "x", "", false).await.unwrap();
        core.create_issue(repo.id, &ada, "Before", "").await.unwrap();
        core.set_watching(bob.id, repo.id, true).await.unwrap();
        for i in 0..PER_PAGE + 2 {
            core.create_issue(repo.id, &ada, &format!("Issue {i}"), "").await.unwrap();
        }
        let mut browser = site.signed_in("bob", 0).await;
        browser.get("/notifications").await.has(&["Issue 2<", "page=2"]);
        browser.get("/notifications?page=2").await.has(&["Issue 1<", "Issue 0<"]);
        let mut ids: Vec<i64> = core.notifications(bob.id, true, 0, 100).await.unwrap().iter().map(|n| n.issue_id).collect();
        assert_eq!(ids.len() as i64, PER_PAGE + 2);
        browser.get("/notifications").await.has(&[&format!("action=\"/notifications/issues/{}/read\"", ids[0])]);
        let mut done = async |on: &str| {
            browser.on = on.into();
            let answer = browser.post(&format!("/notifications/issues/{}/read", ids.pop().unwrap()), &[]).await;
            let to = answer.to().to_owned();
            (browser.get(&to).await, to)
        };
        let (page, to) = done("/notifications?all=1&page=2").await;
        assert_eq!((page.status, to.as_str()), (200, "/notifications?all=1&page=2"));
        let (page, to) = done("/notifications?page=2").await;
        // That was the last one there.
        assert_eq!((page.to(), to.as_str()), ("/notifications?page=1", "/notifications?page=2"));
        for elsewhere in ["/ada/x", "/notifications/elsewhere", "https://example.com/notifications?page=2"] {
            assert_eq!(done(elsewhere).await.1, "/notifications", "{elsewhere}");
        }
        assert_eq!(core.unread_notifications(bob.id).await.unwrap(), PER_PAGE - 3);
        assert_eq!(browser.get("/notifications?page=100000").await.to(), "/notifications?page=1");
    }
}
