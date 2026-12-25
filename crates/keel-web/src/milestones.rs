//! Milestone pages, and setting the milestone of an issue or pull request.

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect};
use keel_core::{Access, Milestone, Repo, User, parse_due_date};
use serde::Deserialize;

use crate::error::{AppResult, html};
use crate::issues::{issue_url, load_issue};
use crate::render::{date, relative_time};
use crate::repo::{RepoView, load};
use crate::session::{SignedIn, Viewer};
use crate::texts::{Listed, Renderer};
use crate::unsaved::{Editing, Written};
use crate::{AppError, AppState, Page};

const PER_PAGE: i64 = 25;

pub(crate) struct MilestoneView {
    pub id: i64,
    pub title: String,
    pub description: Listed,
    pub is_open: bool,
    /// "Due by 2026-11-01", "Overdue by …", "Closed 3 days ago" or empty.
    pub due: String,
    pub overdue: bool,
    pub open_items: i64,
    pub closed_items: i64,
    pub progress: i64,
    /// The issues and pull requests in it.
    pub issues_url: String,
    pub pulls_url: String,
}

impl MilestoneView {
    pub(crate) fn new(repo: &Repo, m: &Milestone, description: Listed) -> Self {
        let now = crate::now();
        let due = match (m.is_open(), m.due_on, m.closed_at) {
            (false, _, Some(closed)) => format!("Closed {}", relative_time(closed)),
            (true, Some(d), _) if m.is_overdue(now) => format!("Past due by {}", ago(now - d - 86_400)),
            (true, Some(d), _) => format!("Due by {}", date(d)),
            _ => String::new(),
        };
        Self {
            id: m.id,
            title: m.title.clone(),
            description,
            is_open: m.is_open(),
            overdue: m.is_overdue(now),
            due,
            open_items: m.open_items,
            closed_items: m.closed_items,
            progress: m.progress(),
            issues_url: milestone_url(repo, &m.title, false),
            pulls_url: milestone_url(repo, &m.title, true),
        }
    }
}

/// "3 days", for overdue milestones.
fn ago(secs: i64) -> String {
    match secs / 86_400 {
        0 => "less than a day".into(),
        1 => "1 day".into(),
        n => format!("{n} days"),
    }
}

pub(crate) fn milestone_url(repo: &Repo, title: &str, pulls: bool) -> String {
    let kind = if pulls { "pulls" } else { "issues" };
    let q = form_urlencoded::Serializer::new(String::new()).append_pair("milestone", title).finish();
    format!("/{}/{}/{kind}?{q}", repo.owner, repo.name)
}

// ---------------------------------------------------------------------------
// List
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "milestones.html")]
struct ListPage {
    page: Page,
    repo: RepoView,
    milestones: Vec<MilestoneView>,
    show_open: bool,
    open_count: i64,
    closed_count: i64,
    can_edit: bool,
    previous_url: Option<String>,
    next_url: Option<String>,
}

#[derive(Deserialize)]
pub struct ListQuery {
    state: Option<String>,
    page: Option<i64>,
}

pub async fn index(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<ListQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let show_open = q.state.as_deref() != Some("closed");
    let page_no = q.page.unwrap_or(1).clamp(1, 100_000);
    let mut milestones = state.core.milestones(repo.id, Some(show_open), (page_no - 1) * PER_PAGE, PER_PAGE + 1).await?;
    let more = milestones.len() as i64 > PER_PAGE;
    milestones.truncate(PER_PAGE as usize);
    let (open_count, closed_count) = state.core.milestone_counts(repo.id).await?;
    let descriptions = milestones.iter().map(|m| (m.id, m.description.clone())).collect();
    let descriptions = Renderer::new(&state, &repo).await?.list(&state, descriptions).await?;
    let url = |page: i64| format!("/{}/{}/milestones?state={}&page={page}", repo.owner, repo.name, if show_open { "open" } else { "closed" });
    html(ListPage {
        repo: RepoView::new(&state, &repo, access, viewer.as_ref(), "milestones", "").await?,
        page: Page::new(&state, viewer, format!("Milestones · {}/{}", repo.owner, repo.name)),
        milestones: milestones.iter().zip(descriptions).map(|(m, description)| MilestoneView::new(&repo, m, description)).collect(),
        show_open,
        open_count,
        closed_count,
        can_edit: access >= Access::Write,
        previous_url: (page_no > 1).then(|| url(page_no - 1)),
        next_url: more.then(|| url(page_no + 1)),
    })
}

// ---------------------------------------------------------------------------
// New and edit
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "milestone_form.html")]
struct FormPage {
    page: Page,
    repo: RepoView,
    heading: String,
    action: String,
    title: String,
    description: String,
    due_on: String,
    edit: Editing,
}

async fn writer_repo(state: &AppState, user: &User, owner: &str, name: &str) -> AppResult<Repo> {
    let (repo, access) = load(state, Some(user), owner, name).await?;
    if access < Access::Write {
        return Err(AppError::Forbidden);
    }
    Ok(repo)
}

/// The form for a new milestone, or for changing one. If that was refused:
/// what was `typed`, and why.
async fn form_page(
    state: &AppState,
    user: User,
    repo: &Repo,
    milestone: Option<&Milestone>,
    typed: Option<(MilestoneForm, keel_core::Error)>,
) -> AppResult {
    let base = format!("/{}/{}/milestones", repo.owner, repo.name);
    let (heading, action) = match milestone {
        Some(m) => ("Edit milestone".to_owned(), format!("{base}/{}/edit", m.id)),
        None => ("New milestone".to_owned(), base),
    };
    let now = milestone.map(|m| MilestoneForm {
        title: m.title.clone(),
        description: m.description.clone(),
        due_on: m.due_on.map(date).unwrap_or_default(),
        was: m.digest(),
    });
    let now = now.unwrap_or_default();
    let (typed, refused) = typed.map(|(f, e)| ((f.title, f.description, f.due_on), (f.was, e))).unzip();
    let edit = Editing::new(now.was.clone(), refused, || {
        vec![Written::new("Title", &now.title), Written::new("Due date", &now.due_on), Written::new("Description", &now.description)]
    })?;
    let (title, description, due_on) = typed.unwrap_or((now.title, now.description, now.due_on));
    html(FormPage {
        repo: RepoView::new(state, repo, state.core.access(repo, Some(&user)).await?, Some(&user), "milestones", "").await?,
        page: Page::new(state, Some(user), format!("{heading} · {}/{}", repo.owner, repo.name)),
        heading,
        action,
        title,
        description,
        due_on,
        edit,
    })
}

pub async fn new_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
) -> AppResult {
    let repo = writer_repo(&state, &user, &owner, &name).await?;
    form_page(&state, user, &repo, None, None).await
}

pub async fn edit_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> AppResult {
    let repo = writer_repo(&state, &user, &owner, &name).await?;
    let m = state.core.milestone(repo.id, id).await?.ok_or(AppError::NotFound)?;
    form_page(&state, user, &repo, Some(&m), None).await
}

#[derive(Default, Deserialize)]
pub struct MilestoneForm {
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    due_on: String,
    /// See [`Editing::was`].
    #[serde(default)]
    was: String,
}

async fn save(state: AppState, user: User, owner: String, name: String, id: Option<i64>, f: MilestoneForm) -> AppResult {
    let repo = writer_repo(&state, &user, &owner, &name).await?;
    let before = match id {
        Some(id) => Some(state.core.milestone(repo.id, id).await?.ok_or(AppError::NotFound)?),
        None => None,
    };
    let result = async {
        if let Some(m) = &before {
            keel_core::unchanged(Some(&f.was), &m.digest())?;
        }
        state.core.save_milestone(repo.id, id, &f.title, &f.description, parse_due_date(&f.due_on)?).await
    };
    match result.await {
        Ok(_) => Ok(Redirect::to(&format!("/{}/{}/milestones", repo.owner, repo.name)).into_response()),
        Err(e) => form_page(&state, user, &repo, before.as_ref(), Some((f, e))).await,
    }
}

pub async fn create(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    Form(f): Form<MilestoneForm>,
) -> AppResult {
    save(state, user, owner, name, None, f).await
}

pub async fn update(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
    Form(f): Form<MilestoneForm>,
) -> AppResult {
    save(state, user, owner, name, Some(id), f).await
}

#[derive(Deserialize)]
pub struct StateForm {
    /// `open` or `closed`.
    to: String,
}

pub async fn set_state(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
    Form(f): Form<StateForm>,
) -> AppResult {
    let repo = writer_repo(&state, &user, &owner, &name).await?;
    let open = f.to == "open";
    state.core.set_milestone_open(repo.id, id, open).await?;
    let back = if open { "" } else { "?state=closed" };
    Ok(Redirect::to(&format!("/{}/{}/milestones{back}", repo.owner, repo.name)).into_response())
}

pub async fn delete(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> AppResult {
    let repo = writer_repo(&state, &user, &owner, &name).await?;
    state.core.delete_milestone(repo.id, id).await?;
    Ok(Redirect::to(&format!("/{}/{}/milestones", repo.owner, repo.name)).into_response())
}

// ---------------------------------------------------------------------------
// An issue's milestone
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct IssueMilestoneForm {
    /// A milestone id, or empty for none.
    #[serde(default)]
    milestone: String,
    /// The same, as it was when they got the form.
    had: Option<String>,
}

pub async fn set_issue_milestone(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Form(f): Form<IssueMilestoneForm>,
) -> AppResult {
    let repo = writer_repo(&state, &user, &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    // If they didn't change it, somebody else may have.
    if f.had.as_ref() != Some(&f.milestone) {
        state.core.set_issue_milestone(&issue, &user, f.milestone.trim().parse().ok()).await?;
    }
    Ok(Redirect::to(&issue_url(&repo, &issue)).into_response())
}
