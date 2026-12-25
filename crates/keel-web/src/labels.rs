//! The labels page, and setting the labels and assignees of an issue or
//! pull request.

use askama::Template;
use axum::extract::{RawForm, State};
use axum::response::{IntoResponse, Redirect};
use keel_core::{Access, Chosen, LABEL_COLORS, Label, Repo};

use crate::error::{AppResult, html, why};
use crate::extract::Path;
use crate::issues::{issue_url, load_issue};
use crate::repo::{RepoView, encode_path, load};
use crate::session::{SignedIn, Viewer};
use crate::{AppError, AppState, Page};

/// A label as shown on a chip that links to the issues carrying it.
pub(crate) struct LabelView {
    pub id: i64,
    pub name: String,
    pub color: String,
    pub description: String,
    pub url: String,
}

impl LabelView {
    pub(crate) fn new(repo: &Repo, l: &Label, pulls: bool) -> Self {
        Self::at(&repo.owner, &repo.name, l, pulls)
    }

    /// A label of repository `owner/name`.
    pub(crate) fn at(owner: &str, name: &str, l: &Label, pulls: bool) -> Self {
        Self {
            id: l.id,
            url: label_url_at(owner, name, &l.name, pulls),
            name: l.name.clone(),
            color: l.color.clone(),
            description: l.description.clone(),
        }
    }
}

pub(crate) fn label_url(repo: &Repo, name: &str, pulls: bool) -> String {
    label_url_at(&repo.owner, &repo.name, name, pulls)
}

fn label_url_at(owner: &str, repo: &str, name: &str, pulls: bool) -> String {
    let kind = if pulls { "pulls" } else { "issues" };
    format!("/{owner}/{repo}/{kind}?label={}", encode_path(name).replace('/', "%2F"))
}

/// The values of every `key` in a form body (for checkbox lists, which
/// send one pair per checked box).
pub(crate) fn form_values(body: &[u8], key: &str) -> Vec<String> {
    form_urlencoded::parse(body)
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .collect()
}

fn form_ids(body: &[u8], key: &str) -> Vec<i64> {
    form_values(body, key).iter().filter_map(|v| v.parse().ok()).collect()
}

/// What was ticked in a form of the sidebar, and what was when they got it
/// (`had`: those, or one that's empty), so that what others changed in the
/// meantime stays.
struct Ticked {
    ids: Vec<i64>,
    had: Option<Vec<i64>>,
}

impl Ticked {
    fn new(body: &[u8], key: &str) -> Self {
        let had = !form_values(body, "had").is_empty();
        Self { ids: form_ids(body, key), had: had.then(|| form_ids(body, "had")) }
    }

    fn chosen(&self) -> Chosen<'_> {
        Chosen { ids: &self.ids, before: self.had.as_deref() }
    }
}

// ---------------------------------------------------------------------------
// Labels page
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "labels.html")]
struct LabelsPage {
    page: Page,
    repo: RepoView,
    labels: Vec<LabelRow>,
    colors: &'static [&'static str],
    can_edit: bool,
    /// The form for a new one.
    new: LabelForm,
}

struct LabelRow {
    label: LabelView,
    /// How many open ones have it.
    issues: i64,
    pulls: i64,
    pulls_url: String,
    form: LabelForm,
}

/// What the form for a label says, and why that couldn't be saved.
struct LabelForm {
    name: String,
    color: String,
    description: String,
    error: Option<String>,
}

impl LabelForm {
    fn new(name: &str, color: &str, description: &str) -> Self {
        Self { name: name.into(), color: color.into(), description: description.into(), error: None }
    }

    fn parse(body: &[u8]) -> Self {
        Self::new(&field(body, "name"), &field(body, "color"), &field(body, "description"))
    }
}

pub async fn index(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name)): Path<(String, String)>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    labels_page(&state, viewer, &repo, access, None).await
}

/// The page; if the form for a new label or for one with this id was
/// `refused`, with what it said.
async fn labels_page(
    state: &AppState,
    viewer: Option<keel_core::User>,
    repo: &Repo,
    access: Access,
    refused: Option<(Option<i64>, LabelForm)>,
) -> AppResult {
    let labels = state.core.labels(repo.id).await?;
    let counts = state.core.label_counts(repo.id).await?;
    let (mut new, mut changed) = (LabelForm::new("", "blue", ""), None);
    match refused {
        Some((None, form)) => new = form,
        Some((Some(id), form)) => changed = Some((id, form)),
        None => {}
    }
    html(LabelsPage {
        repo: RepoView::new(state, repo, access, viewer.as_ref(), "labels", "").await?,
        page: Page::new(state, viewer, format!("Labels · {}/{}", repo.owner, repo.name)),
        labels: labels
            .iter()
            .map(|l| {
                let (issues, pulls) = counts.get(&l.id).copied().unwrap_or_default();
                LabelRow {
                    label: LabelView::new(repo, l, false),
                    issues,
                    pulls,
                    pulls_url: label_url(repo, &l.name, true),
                    form: match changed.take_if(|(id, _)| *id == l.id) {
                        Some((_, form)) => form,
                        None => LabelForm::new(&l.name, &l.color, &l.description),
                    },
                }
            })
            .collect(),
        colors: LABEL_COLORS,
        can_edit: access >= Access::Write,
        new,
    })
}

/// The repository, if `user` may manage its labels and triage its issues.
async fn triage(state: &AppState, user: &keel_core::User, owner: &str, name: &str) -> AppResult<(Repo, Access)> {
    let (repo, access) = load(state, Some(user), owner, name).await?;
    if access < Access::Write {
        return Err(AppError::Forbidden);
    }
    Ok((repo, access))
}

fn field(body: &[u8], key: &str) -> String {
    form_values(body, key).into_iter().next().unwrap_or_default()
}

async fn save(state: &AppState, user: keel_core::User, repo: &Repo, access: Access, id: Option<i64>, body: &[u8]) -> AppResult {
    let f = LabelForm::parse(body);
    match state.core.save_label(repo.id, id, &f.name, &f.color, &f.description).await {
        Ok(()) => Ok(Redirect::to(&format!("/{}/{}/labels", repo.owner, repo.name)).into_response()),
        Err(e) => {
            let refused = LabelForm { error: Some(why(e)?), ..f };
            labels_page(state, Some(user), repo, access, Some((id, refused))).await
        }
    }
}

pub async fn create(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    RawForm(body): RawForm,
) -> AppResult {
    let (repo, access) = triage(&state, &user, &owner, &name).await?;
    save(&state, user, &repo, access, None, &body).await
}

pub async fn update(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
    RawForm(body): RawForm,
) -> AppResult {
    let (repo, access) = triage(&state, &user, &owner, &name).await?;
    save(&state, user, &repo, access, Some(id), &body).await
}

pub async fn delete(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, id)): Path<(String, String, i64)>,
) -> AppResult {
    let (repo, _) = triage(&state, &user, &owner, &name).await?;
    state.core.delete_label(repo.id, id).await?;
    Ok(Redirect::to(&format!("/{}/{}/labels", repo.owner, repo.name)).into_response())
}

// ---------------------------------------------------------------------------
// An issue's labels and assignees
// ---------------------------------------------------------------------------

pub async fn set_issue_labels(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    RawForm(body): RawForm,
) -> AppResult {
    let (repo, _) = triage(&state, &user, &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    state.core.set_issue_labels(&issue, &user, Ticked::new(&body, "label").chosen()).await?;
    Ok(Redirect::to(&issue_url(&repo, &issue)).into_response())
}

pub async fn set_assignees(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    RawForm(body): RawForm,
) -> AppResult {
    let (repo, _) = triage(&state, &user, &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    state.core.set_assignees(&repo, &issue, &user, Ticked::new(&body, "user").chosen()).await?;
    Ok(Redirect::to(&issue_url(&repo, &issue)).into_response())
}

/// Asks people to review a pull request (writers and its author may).
pub async fn set_reviewers(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    RawForm(body): RawForm,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    if access < Access::Write && !issue.is_author(&user) {
        return Err(AppError::Forbidden);
    }
    state.core.set_review_requests(&repo, &issue, &user, Ticked::new(&body, "user").chosen()).await?;
    Ok(Redirect::to(&issue_url(&repo, &issue)).into_response())
}
