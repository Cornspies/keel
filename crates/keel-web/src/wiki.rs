//! Wiki pages: reading them, the page list, a page's history, and
//! creating, editing and deleting pages on the web.

use std::sync::Arc;

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Redirect};
use keel_core::{Access, Repo, User, WikiContent, WikiEdit};
use keel_git::Oid;
use serde::Deserialize;

use crate::error::{AppResult, html, why};
use crate::extract::{Path, Query};
use crate::render::{datetime, relative_time};
use crate::repo::{RAW_CSP, RepoView, encode_path, file_response, load};
use crate::session::{SignedIn, Viewer};
use crate::texts::Renderer;
use crate::unsaved::{Editing, Written};
use crate::{AppError, AppState, Page};

const HISTORY_PAGE: usize = 30;
/// The largest form with a page: most characters take three times as much.
pub(crate) const MAX_FORM: usize = 6 * 1024 * 1024 + 64 * 1024;
/// Pages listed beside a page; all of them are on `_pages`.
const SIDE_PAGES: usize = 25;

fn base(repo: &Repo) -> String {
    format!("/{}/{}/wiki", repo.owner, repo.name)
}

fn page_url(repo: &Repo, name: &str) -> String {
    format!("{}/{}", base(repo), encode_path(name))
}

pub(crate) struct PageLink {
    pub title: String,
    pub url: String,
    pub current: bool,
}

/// What's around every wiki page: the page list and clone URLs.
pub(crate) struct WikiNav {
    pub base: String,
    pub pages: Vec<PageLink>,
    /// Pages beyond those listed.
    pub more: usize,
    pub http_url: String,
    pub ssh_url: Option<String>,
    pub can_write: bool,
}

async fn nav(state: &AppState, repo: &Repo, access: Access, current: &str) -> AppResult<WikiNav> {
    let all: Vec<_> = state.core.wiki_pages(repo.id).await?.into_iter().filter(|p| !p.is_special()).collect();
    let cfg = &state.core.config;
    let wiki = format!("{}.wiki", repo.name);
    Ok(WikiNav {
        more: all.len().saturating_sub(SIDE_PAGES),
        pages: all
            .iter()
            .take(SIDE_PAGES)
            .map(|p| PageLink { title: p.title(), url: page_url(repo, &p.name), current: p.name.eq_ignore_ascii_case(current) })
            .collect(),
        base: base(repo),
        http_url: cfg.http_clone_url(&repo.owner, &wiki),
        ssh_url: cfg.ssh_clone_url(&repo.owner, &wiki),
        can_write: access >= Access::Write,
    })
}

async fn repo_view(state: &AppState, repo: &Repo, access: Access, viewer: Option<&User>) -> AppResult<RepoView> {
    RepoView::new(state, repo, access, viewer, "wiki", "").await
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "wiki/page.html")]
struct PageView {
    page: Page,
    repo: RepoView,
    wiki: WikiNav,
    title: String,
    html: Arc<str>,
    /// Empty without one.
    sidebar: Arc<str>,
    footer: Arc<str>,
    edited_by: String,
    edited: String,
    edited_full: String,
    /// The commit shown, when it isn't the current version.
    old_rev: Option<String>,
    url: String,
}

#[derive(Template)]
#[template(path = "wiki/empty.html")]
struct EmptyView {
    page: Page,
    repo: RepoView,
    wiki: WikiNav,
}

#[derive(Deserialize)]
pub struct RevQuery {
    rev: Option<String>,
}

pub async fn index(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name)): Path<(String, String)>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    if let Some(home) = state.core.wiki_page(repo.id, "Home", None).await? {
        return show_page(&state, viewer, &repo, access, home, false).await;
    }
    if !state.core.wiki_pages(repo.id).await?.is_empty() {
        return Ok(Redirect::to(&format!("{}/_pages", base(&repo))).into_response());
    }
    html(EmptyView {
        wiki: nav(&state, &repo, access, "").await?,
        repo: repo_view(&state, &repo, access, viewer.as_ref()).await?,
        page: Page::new(&state, viewer, format!("Wiki · {}/{}", repo.owner, repo.name)),
    })
}

pub async fn show(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, page)): Path<(String, String, String)>,
    Query(q): Query<RevQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let rev = match q.rev.as_deref().filter(|r| !r.is_empty()) {
        Some(r) => Some(Oid::from_str(r).map_err(|_| AppError::NotFound)?),
        None => None,
    };
    let Some(content) = state.core.wiki_page(repo.id, &page, rev).await? else {
        if rev.is_none()
            && access >= Access::Write
            && let Ok(name) = keel_core::page_name(&page)
        {
            let title: String = form_urlencoded::byte_serialize(keel_core::page_title(&name).as_bytes()).collect();
            return Ok(Redirect::to(&format!("{}/_new?title={title}", base(&repo))).into_response());
        }
        return Err(AppError::NotFound);
    };
    // One address per page.
    if content.page.name != page {
        let query = rev.map(|r| format!("?rev={r}")).unwrap_or_default();
        return Ok(Redirect::to(&format!("{}{query}", page_url(&repo, &content.page.name))).into_response());
    }
    show_page(&state, viewer, &repo, access, content, rev.is_some()).await
}

async fn show_page(state: &AppState, viewer: Option<User>, repo: &Repo, access: Access, content: WikiContent, old: bool) -> AppResult {
    let b = base(repo);
    let renderer = Renderer::wiki(b.clone(), format!("{b}/_raw"));
    let rev = old.then_some(content.commit);
    let mut around: [Arc<str>; 2] = Default::default();
    if !content.page.is_special() {
        for ((slot, special), number) in around.iter_mut().zip(keel_core::WIKI_SPECIAL).zip(1..) {
            if let Some(c) = state.core.wiki_page(repo.id, special, rev).await? {
                *slot = renderer.numbered(state, number, c.text).await?;
            }
        }
    }
    let [sidebar, footer] = around;
    let title = content.page.title();
    let (edited_by, edited, edited_full) = match &content.last {
        Some(c) => (c.author.name.clone(), relative_time(c.author.time), datetime(c.author.time)),
        None => Default::default(),
    };
    html(PageView {
        wiki: nav(state, repo, access, &content.page.name).await?,
        repo: repo_view(state, repo, access, viewer.as_ref()).await?,
        page: Page::new(state, viewer, format!("{title} · {}/{} wiki", repo.owner, repo.name)),
        html: renderer.one(state, content.text).await?,
        url: page_url(repo, &content.page.name),
        old_rev: rev.map(|r| r.to_string()[..7].to_owned()),
        title,
        sidebar,
        footer,
        edited_by,
        edited,
        edited_full,
    })
}

#[derive(Template)]
#[template(path = "wiki/pages.html")]
struct PagesView {
    page: Page,
    repo: RepoView,
    wiki: WikiNav,
    all: Vec<PageLink>,
}

pub async fn pages(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name)): Path<(String, String)>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let all = state
        .core
        .wiki_pages(repo.id)
        .await?
        .into_iter()
        .filter(|p| !p.is_special())
        .map(|p| PageLink { title: p.title(), url: page_url(&repo, &p.name), current: false })
        .collect();
    html(PagesView {
        wiki: nav(&state, &repo, access, "").await?,
        repo: repo_view(&state, &repo, access, viewer.as_ref()).await?,
        page: Page::new(&state, viewer, format!("Pages · {}/{} wiki", repo.owner, repo.name)),
        all,
    })
}

pub(crate) struct RevisionView {
    pub summary: String,
    pub author: String,
    pub when: String,
    pub when_full: String,
    pub short: String,
    pub url: String,
}

#[derive(Template)]
#[template(path = "wiki/history.html")]
struct HistoryView {
    page: Page,
    repo: RepoView,
    wiki: WikiNav,
    title: String,
    url: String,
    revisions: Vec<RevisionView>,
    newer_url: Option<String>,
    older_url: Option<String>,
}

#[derive(Deserialize)]
pub struct HistoryQuery {
    page: Option<usize>,
}

pub async fn history(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, page)): Path<(String, String, String)>,
    Query(q): Query<HistoryQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let page_no = q.page.unwrap_or(1).clamp(1, 100_000);
    let (found, mut log) = state
        .core
        .wiki_history(repo.id, &page, page_no.saturating_sub(1).saturating_mul(HISTORY_PAGE), HISTORY_PAGE + 1)
        .await?
        .ok_or(AppError::NotFound)?;
    let more = log.len() > HISTORY_PAGE;
    log.truncate(HISTORY_PAGE);
    let url = page_url(&repo, &found.name);
    let revisions = log
        .iter()
        .map(|c| RevisionView {
            summary: c.summary.clone(),
            author: c.author.name.clone(),
            when: relative_time(c.author.time),
            when_full: datetime(c.author.time),
            short: c.short_id(),
            url: format!("{url}?rev={}", c.id),
        })
        .collect();
    html(HistoryView {
        wiki: nav(&state, &repo, access, &found.name).await?,
        repo: repo_view(&state, &repo, access, viewer.as_ref()).await?,
        page: Page::new(&state, viewer, format!("History of {} · {}/{} wiki", found.title(), repo.owner, repo.name)),
        title: found.title(),
        newer_url: (page_no > 1).then(|| format!("{url}/history?page={}", page_no - 1)),
        older_url: more.then(|| format!("{url}/history?page={}", page_no + 1)),
        url,
        revisions,
    })
}

/// Files of the wiki, e.g. images pages show.
pub async fn raw(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, path)): Path<(String, String, String)>,
) -> AppResult {
    let (repo, _) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let file = state.core.wiki_file(repo.id, &path).await?.ok_or(AppError::NotFound)?;
    let mut res = file_response(state.core.wiki_path(repo.id), file, &path, viewer.as_ref()).await?;
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(if repo.is_private { "private, no-cache" } else { "public, no-cache" }));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(RAW_CSP));
    Ok(res)
}

// ---------------------------------------------------------------------------
// Editing
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "wiki/edit.html")]
struct EditView {
    page: Page,
    repo: RepoView,
    wiki: WikiNav,
    /// The address of the page being edited; `None` for a new one.
    editing: Option<String>,
    action: String,
    title: String,
    text: String,
    message: String,
    /// [`Editing::was`] is the commit that the editor began with.
    edit: Editing,
    /// Why the page can't be edited here, if it can't.
    fixed: Option<&'static str>,
}

async fn writer_repo(state: &AppState, user: &User, owner: &str, name: &str) -> AppResult<(Repo, Access)> {
    let (repo, access) = load(state, Some(user), owner, name).await?;
    if access < Access::Write {
        return Err(AppError::Forbidden);
    }
    Ok((repo, access))
}

#[derive(Default)]
struct Draft {
    title: String,
    text: String,
    message: String,
    edit: Editing,
    fixed: Option<&'static str>,
}

async fn edit_page(state: &AppState, user: User, repo: &Repo, access: Access, editing: Option<String>, d: Draft) -> AppResult {
    let url = editing.as_deref().map(|name| page_url(repo, name));
    let action = url.as_ref().map_or_else(|| base(repo), |url| format!("{url}/edit"));
    let heading = match &editing {
        Some(name) => format!("Edit {}", keel_core::page_title(name)),
        None => "New page".into(),
    };
    html(EditView {
        wiki: nav(state, repo, access, editing.as_deref().unwrap_or_default()).await?,
        repo: repo_view(state, repo, access, Some(&user)).await?,
        page: Page::new(state, Some(user), format!("{heading} · {}/{} wiki", repo.owner, repo.name)),
        editing: url,
        action,
        title: d.title,
        text: d.text,
        message: d.message,
        edit: d.edit,
        fixed: d.fixed,
    })
}

#[derive(Deserialize)]
pub struct NewQuery {
    title: Option<String>,
}

pub async fn new_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<NewQuery>,
) -> AppResult {
    let (repo, access) = writer_repo(&state, &user, &owner, &name).await?;
    // The first page is the front page.
    let first = state.core.wiki_pages(repo.id).await?.is_empty();
    let title = q.title.unwrap_or_else(|| if first { "Home".into() } else { String::new() });
    edit_page(&state, user, &repo, access, None, Draft { title, ..Draft::default() }).await
}

#[derive(Deserialize)]
pub struct PageForm {
    title: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    base: String,
}

pub async fn create(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    Form(f): Form<PageForm>,
) -> AppResult {
    let (repo, access) = writer_repo(&state, &user, &owner, &name).await?;
    save(&state, user, &repo, access, None, f).await
}

pub async fn edit_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, page)): Path<(String, String, String)>,
) -> AppResult {
    let (repo, access) = writer_repo(&state, &user, &owner, &name).await?;
    let content = state.core.wiki_page(repo.id, &page, None).await?.ok_or(AppError::NotFound)?;
    let edit = Editing { was: content.commit.to_string(), ..Editing::default() };
    let d = Draft { title: content.page.title(), text: content.text, message: String::new(), edit, fixed: content.fixed };
    edit_page(&state, user, &repo, access, Some(content.page.name), d).await
}

pub async fn update(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, page)): Path<(String, String, String)>,
    Form(f): Form<PageForm>,
) -> AppResult {
    let (repo, access) = writer_repo(&state, &user, &owner, &name).await?;
    save(&state, user, &repo, access, Some(page), f).await
}

async fn save(state: &AppState, user: User, repo: &Repo, access: Access, editing: Option<String>, f: PageForm) -> AppResult {
    let edit = WikiEdit {
        page: editing.as_deref(),
        title: &f.title,
        text: &f.text,
        message: &f.message,
        base: Oid::from_str(&f.base).ok(),
    };
    match state.core.save_wiki_page(repo, &user, edit).await {
        Ok(saved) => Ok(Redirect::to(&page_url(repo, &saved)).into_response()),
        Err(e) => {
            // Someone else changed it, or it's gone.
            let changed = matches!(e, keel_core::Error::Conflict(_));
            let now = match &editing {
                Some(name) if changed => state.core.wiki_page(repo.id, name, None).await?.filter(|now| now.page.name.eq_ignore_ascii_case(name)),
                _ => None,
            };
            let (editing, edit) = match now {
                Some(now) => {
                    let edit = Editing::new(now.commit.to_string(), Some((f.base, e)), || vec![Written::new("Content", now.text)])?;
                    (editing, edit)
                }
                None if changed => (None, Editing { error: Some(format!("{} Saving makes it a new page.", why(e)?)), ..Editing::default() }),
                None => (editing, Editing { was: f.base, error: Some(why(e)?), now: Vec::new() }),
            };
            let d = Draft { title: f.title, text: f.text, message: f.message, edit, fixed: None };
            edit_page(state, user, repo, access, editing, d).await
        }
    }
}

pub async fn delete(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, page)): Path<(String, String, String)>,
) -> AppResult {
    let (repo, _) = writer_repo(&state, &user, &owner, &name).await?;
    state.core.delete_wiki_page(&repo, &user, &page).await?;
    Ok(Redirect::to(&base(&repo)).into_response())
}

#[cfg(test)]
mod tests {
    use crate::tests::{Site, git};

    /// Someone else changes a page while somebody is changing it, who is told
    /// what it says now and can go on from there.
    #[tokio::test]
    async fn changed_by_someone_else() {
        let site = Site::start("wiki-both-change-it", |_| {}).await;
        let core = &site.state.core;
        let repo = core.create_repo(&site.user("ada").await, "x", "", false).await.unwrap();
        let path = core.wiki_path(repo.id);
        let mut ada = site.signed_in("ada", 0).await;
        let tip = || git(&path, &["rev-parse", "main"], "");
        let text = || git(&path, &["show", "main:Home.md"], "");
        ada.post("/ada/x/wiki", &[("title", "Home"), ("text", "one")]).await;

        let edit = "/ada/x/wiki/Home/edit";
        let base = ada.get(edit).await.field("base").to_owned();
        assert_eq!(base, tip());
        // It's still what they began with if the attempt fails for a reason of its own.
        let page = ada.post(edit, &[("title", "a/b"), ("text", "mine"), ("base", &base)]).await;
        page.has(&["Page titles can&#39;t start with", "\nmine</textarea>", "action=\"/ada/x/wiki/Home/edit\""]);
        assert_eq!((page.field("base"), page.text.contains("What it says now")), (base.as_str(), false));
        ada.post(edit, &[("title", "Home"), ("text", "<theirs>")]).await;
        let page = ada.post(edit, &[("title", "Home"), ("text", "mine"), ("base", &base), ("message", "Better")]).await;
        page.has(&[
            "Someone else changed this page while you were editing it. What it says now is below, and saving again replaces that.",
            "\nmine</textarea>",
            "What it says now</h3>",
            "readonly>\n&#60;theirs&#62;</textarea>",
            "name=\"message\" value=\"Better\"",
        ]);
        assert_eq!((page.status, page.field("base"), text().as_str()), (200, tip().as_str(), "<theirs>"));
        let base = page.field("base").to_owned();
        assert_eq!(ada.post(edit, &[("title", "Home"), ("text", "mine"), ("base", &base)]).await.to(), "/ada/x/wiki/Home");
        assert_eq!(text(), "mine");

        // Deleted meanwhile: what they wrote can become a new page.
        let base = tip();
        ada.post("/ada/x/wiki/Home/delete", &[]).await;
        let page = ada.post(edit, &[("title", "Home"), ("text", "mine again"), ("base", &base)]).await;
        page.has(&[
            "Someone deleted or renamed this page while you were editing it. Saving makes it a new page.",
            "action=\"/ada/x/wiki\"",
            "\nmine again</textarea>",
        ]);
        let base = page.field("base").to_owned();
        assert_eq!(ada.post("/ada/x/wiki", &[("title", "Home"), ("text", "mine again"), ("base", &base)]).await.to(), "/ada/x/wiki/Home");
        assert_eq!(text(), "mine again");

        // What only git can change says so, and can still be deleted.
        let latin = path.join("latin");
        std::fs::write(&latin, b"gr\xfcn").unwrap();
        let blob = git(&path, &["hash-object", "-w", latin.to_str().unwrap()], "");
        let top = git(&path, &["mktree"], &format!("100644 blob {blob}\tLatin.md\n"));
        let commit = git(&path, &["commit-tree", "-m", "latin", &top], "");
        git(&path, &["update-ref", "refs/heads/main", &commit], "");
        let page = ada.get("/ada/x/wiki/Latin/edit").await;
        page.has(&["This page can't be edited in the browser: its text isn&#39;t in UTF-8, and would be changed.", "action=\"/ada/x/wiki/Latin/delete\""]);
        assert!(!page.text.contains("name=\"text\""));
        let page = ada.post("/ada/x/wiki/Latin/edit", &[("title", "Latin"), ("text", "green"), ("base", &commit)]).await;
        page.has(&["This page can&#39;t be edited in the browser", "\ngreen</textarea>"]);
        assert_eq!(tip(), commit);
        assert_eq!(ada.post("/ada/x/wiki/Latin/delete", &[]).await.to(), "/ada/x/wiki");
    }
}
