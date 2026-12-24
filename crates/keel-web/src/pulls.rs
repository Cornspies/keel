//! Pull request pages: comparing branches, opening, reviewing and merging.

use std::collections::HashMap;
use std::sync::Arc;

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect};
use keel_core::{Access, Comment, InlineAnchor, Issue, PullRequest, PullTips, Repo, User, Verdict, pull_ref};
use keel_git::{CommitDiff, Conflicts, DiffLineKind, MergeStyle, Mergeability, Oid};
use serde::Deserialize;

use crate::changes::{self, Commits, DiffView, find_line};
use crate::error::{AppResult, html};
use crate::issues::{Conversation, ListQuery, Renderer, conversation, conversation_head, issue_url, list_page, load_issue};
use crate::render::{datetime, escape, relative_time};
use crate::repo::{CommitView, RepoView, encode_path, load, with_git};
use crate::session::{SignedIn, Viewer};
use crate::{AppError, AppState, Page};

/// Lines of diff kept with an inline comment for showing it in the
/// conversation.
const HUNK_CONTEXT: usize = 4;
/// Suggested changes shown as such in one comment. Each repeats the line
/// commented on.
const MAX_SUGGESTIONS: usize = 20;

pub async fn list(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<ListQuery>,
) -> AppResult {
    list_page(state, viewer, owner, name, q, true).await
}

/// The commits of a pull request or comparison for a list of them. They can
/// be read in `head_repo`.
async fn commit_views(state: &AppState, head_repo: &Repo, commits: &Commits, head: Oid) -> AppResult<Vec<CommitView>> {
    let url = format!("/{}/{}", head_repo.owner, head_repo.name);
    let mut views: Vec<CommitView> = commits.newest.iter().map(|c| CommitView::new(&url, c)).collect();
    crate::signatures::attach(state, head_repo, &mut views.iter_mut().collect::<Vec<_>>()).await?;
    crate::repo::link_authors(state, &format!("{url}/commits/{head}"), &mut views.iter_mut().collect::<Vec<_>>()).await?;
    Ok(views)
}

// ---------------------------------------------------------------------------
// Branches across forks
// ---------------------------------------------------------------------------

fn full_name(r: &Repo) -> String {
    format!("{}/{}", r.owner, r.name)
}

/// How compare URLs of `base` refer to `branch` of `head`: `branch`, or
/// `owner/name:branch` in another repository (`:` can't occur in branch
/// names).
fn head_spec(base: &Repo, head: &Repo, branch: &str) -> String {
    if base.id == head.id {
        branch.to_owned()
    } else {
        format!("{}:{branch}", full_name(head))
    }
}

/// The repositories pull requests into `base` can come from, as visible to
/// `viewer`: `base` itself, its parent and its forks.
pub(crate) async fn related_repos(state: &AppState, base: &Repo, viewer: Option<&User>) -> AppResult<Vec<Repo>> {
    let mut out = vec![base.clone()];
    if let Some(parent) = base.forked_from
        && let Some(parent) = state.core.repo_by_id(parent).await?
        && state.core.access(&parent, viewer).await? >= Access::Read
    {
        out.push(parent);
    }
    out.extend(state.core.forks_of(base.id, viewer).await?);
    Ok(out)
}

/// Parses a head spec (see [`head_spec`]); `owner:branch` picks that
/// owner's repository among `related`.
pub(crate) fn resolve_head(related: &[Repo], spec: &str) -> Option<(Repo, String)> {
    let Some((repo, branch)) = spec.split_once(':') else {
        return Some((related[0].clone(), spec.to_owned()));
    };
    let found = match repo.split_once('/') {
        Some((owner, name)) => related
            .iter()
            .find(|r| r.owner.eq_ignore_ascii_case(owner) && r.name.eq_ignore_ascii_case(name)),
        None => related.iter().find(|r| r.owner.eq_ignore_ascii_case(repo)),
    };
    found.map(|r| (r.clone(), branch.to_owned()))
}

// ---------------------------------------------------------------------------
// Compare and create
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "pulls/compare.html")]
struct ComparePage<'a> {
    page: Page,
    repo: RepoView,
    /// Repositories that can be the base (this one or its parent) and the
    /// head (also forks), by full name.
    base_repos: Vec<String>,
    head_repos: Vec<String>,
    base_repo: String,
    head_repo: String,
    branches: Vec<String>,
    head_branches: Vec<String>,
    base: String,
    head: String,
    /// What the create form posts as the head.
    head_label: String,
    /// Why nothing can be compared, if so.
    notice: Option<String>,
    /// How many commits there are, and the newest of them.
    commit_count: String,
    commits: Vec<CommitView>,
    diff: Option<DiffView<'a>>,
    existing: Option<(i64, String)>,
    /// Why no pull request can be opened for these, if none can.
    refused: Option<String>,
    can_open: bool,
    title: String,
    body: String,
    error: Option<String>,
}

#[derive(Deserialize)]
pub struct CompareQuery {
    base_repo: Option<String>,
    base: Option<String>,
    head_repo: Option<String>,
    head: Option<String>,
}

/// `/compare`: picks sensible branches (or those from the form) and
/// redirects to `/compare/<base>...<head>`.
pub async fn compare_index(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<CompareQuery>,
) -> AppResult {
    let (repo, _) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let related = related_repos(&state, &repo, viewer.as_ref()).await?;
    // Switching the base repository (to this one's parent) means comparing
    // over there.
    if let Some(base_repo) = &q.base_repo
        && let Some(other) = related.iter().find(|r| full_name(r) == *base_repo && r.id != repo.id)
        && repo.forked_from == Some(other.id)
    {
        let mut query = form_urlencoded::Serializer::new(String::new());
        query.append_pair("head_repo", q.head_repo.as_deref().unwrap_or(&full_name(&repo)));
        if let Some(h) = &q.head {
            query.append_pair("head", h);
        }
        return Ok(Redirect::to(&format!("/{base_repo}/compare?{}", query.finish())).into_response());
    }
    let head_repo = q
        .head_repo
        .as_deref()
        .and_then(|h| related.iter().find(|r| full_name(r) == h))
        .unwrap_or(&repo)
        .clone();
    let (default, branches) = with_git(&state, &repo, |g| {
        Ok((g.default_branch()?.unwrap_or_default(), g.branches()?))
    })
    .await?;
    let base = q.base.filter(|b| branches.iter().any(|x| x.name == *b)).unwrap_or_else(|| default.clone());
    let head = match q.head {
        Some(h) => h,
        // Default head: the most recently updated other branch here, or
        // the default branch of a fork.
        None if head_repo.id == repo.id => branches
            .iter()
            .find(|b| b.name != base)
            .map(|b| b.name.clone())
            .unwrap_or_else(|| base.clone()),
        None => with_git(&state, &head_repo, |g| Ok(g.default_branch()?.unwrap_or_default())).await?,
    };
    Ok(Redirect::to(&format!(
        "/{}/{}/compare/{}...{}",
        repo.owner,
        repo.name,
        encode_path(&base),
        encode_path(&head_spec(&repo, &head_repo, &head))
    ))
    .into_response())
}

pub async fn compare(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, spec)): Path<(String, String, String)>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let (base, head) = match spec.split_once("...") {
        Some((b, h)) => (b.to_owned(), h.to_owned()),
        None => {
            let default = with_git(&state, &repo, |g| Ok(g.default_branch()?.unwrap_or_default())).await?;
            (default, spec)
        }
    };
    // New pull requests start with the repository's template.
    let body = state.core.pull_template(repo.id).await?.unwrap_or_default();
    compare_page(&state, viewer, &repo, access, base, head, String::new(), body, None).await
}

#[allow(clippy::too_many_arguments)]
async fn compare_page(
    state: &AppState,
    viewer: Option<User>,
    repo: &Repo,
    access: Access,
    base: String,
    head_label: String,
    title: String,
    body: String,
    error: Option<String>,
) -> AppResult {
    let related = related_repos(state, repo, viewer.as_ref()).await?;
    let (head_repo, head) = resolve_head(&related, &head_label).ok_or(AppError::NotFound)?;
    let (b, st) = (base.clone(), state.clone());
    let (default, branches, base_tip) = with_git(state, repo, move |g| {
        Ok((g.default_branch()?.unwrap_or_default(), crate::repo::ref_names(&st, g)?.branches.clone(), g.branch_tip(&b)))
    })
    .await?;
    let (h, st) = (head.clone(), state.clone());
    let (head_branches, head_tip) = with_git(state, &head_repo, move |g| {
        Ok((crate::repo::ref_names(&st, g)?.branches.clone(), g.branch_tip(&h)))
    })
    .await?;

    // What there is to compare, or why there's nothing.
    let compared = match (base_tip, head_tip) {
        _ if base == head && repo.id == head_repo.id => Err("Choose two different branches to compare.".to_owned()),
        (Some(base_tip), Some(head_tip)) => match changes::merge_bases(state, repo, &head_repo, base_tip, head_tip).await? {
            Some(bases) if *bases == [head_tip] => Err(format!("{base} is up to date with all commits from {head_label}.")),
            Some(bases) => Ok((bases, head_tip)),
            None => Err("These branches couldn’t be compared.".to_owned()),
        },
        _ => Err("One of these branches doesn't exist.".to_owned()),
    };
    let (mut commits, mut diff) = (None, None);
    if let Ok((bases, head_tip)) = &compared {
        commits = changes::commits(state, repo, &head_repo, bases, *head_tip).await?;
        diff = changes::diff(state, repo, &head_repo, bases, *head_tip).await?;
    }
    let existing = state
        .core
        .open_pull_between(repo.id, &base, head_repo.id, &head)
        .await?
        .map(|n| (n, format!("/{}/{}/pull/{n}", repo.owner, repo.name)));
    let refused = match &compared {
        Ok((bases, _)) if bases.is_empty() => {
            Some(format!("{base} and {head_label} have no commit in common, so they can’t be merged."))
        }
        _ => state.core.why_no_pull(repo, &head_repo, &head, viewer.as_ref()).await?,
    };
    let title = match commits.as_deref().map(|c| c.newest.as_slice()) {
        _ if !title.is_empty() => title,
        Some([only]) => only.summary.clone(),
        _ => head.replace(['-', '_', '/'], " "),
    };
    let head_url = format!("/{}/{}", head_repo.owner, head_repo.name);
    let mut base_repos = vec![full_name(repo)];
    base_repos.extend(related.iter().filter(|r| repo.forked_from == Some(r.id)).map(full_name));
    html(ComparePage {
        repo: RepoView::new(state, repo, access, viewer.as_ref(), "pulls", &default).await?,
        refused,
        can_open: viewer.is_some() && existing.is_none(),
        page: Page::new(state, viewer, format!("Compare {base}...{head_label} · {}/{}", repo.owner, repo.name)),
        base_repos,
        head_repos: related.iter().map(full_name).collect(),
        base_repo: full_name(repo),
        head_repo: full_name(&head_repo),
        branches,
        head_branches,
        base,
        head,
        head_label,
        commit_count: commits.as_ref().map_or_else(String::new, |c| c.count()),
        commits: match (&commits, &compared) {
            (Some(commits), Ok((_, tip))) => commit_views(state, &head_repo, commits, *tip).await?,
            _ => Vec::new(),
        },
        diff: match (&diff, &compared) {
            (Some(diff), Ok((_, tip))) => Some(DiffView::new(&head_url, &tip.to_string(), diff)),
            _ => None,
        },
        notice: compared.err(),
        existing,
        title,
        body,
        error,
    })
}

#[derive(Deserialize)]
pub struct CreateForm {
    base: String,
    /// A head spec, see [`head_spec`].
    head: String,
    title: String,
    #[serde(default)]
    body: String,
    /// Present for "Create draft".
    draft: Option<String>,
}

pub async fn create(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    Form(f): Form<CreateForm>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let related = related_repos(&state, &repo, Some(&user)).await?;
    let (head_repo, head) = resolve_head(&related, &f.head).ok_or(AppError::NotFound)?;
    match state.core.create_pull(&repo, &user, &f.title, &f.body, &f.base, &head_repo, &head, f.draft.is_some()).await {
        Ok(issue) => Ok(Redirect::to(&issue_url(&repo, &issue)).into_response()),
        Err(keel_core::Error::Invalid(msg) | keel_core::Error::Conflict(msg)) => {
            compare_page(&state, Some(user), &repo, access, f.base, f.head, f.title, f.body, Some(msg)).await
        }
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------
// Pull request pages
// ---------------------------------------------------------------------------

/// What the merge box shows for an open pull request.
pub(crate) enum MergeStatus {
    Ready,
    Conflicts(Conflicts),
    /// The base already contains the branch; it'll be marked merged.
    AlreadyMerged,
    BranchMissing,
    /// The branches have no commit in common.
    Unrelated,
    /// It's being worked out, or waits for its turn.
    Checking,
    /// It couldn't be worked out.
    Unknown,
}

/// Shared by the three tabs.
pub(crate) struct PullHeader {
    pub base_ref: String,
    /// `topic`, or `owner:topic` for a branch in a fork.
    pub head_label: String,
    /// The head branch in its repository, if that still exists.
    pub head_url: Option<String>,
    /// How many there are, or at least (`250+`).
    pub commit_count: String,
    pub file_count: String,
    /// Why what's shown isn't all or the newest, if so.
    pub notice: Option<String>,
    pub tab: &'static str,
    pub url: String,
    pub merged_by: Option<String>,
    pub merge_commit: Option<(String, String)>,
}

struct Loaded {
    issue: Issue,
    pull: PullRequest,
    /// Where its branches are, while it's open.
    tips: Option<PullTips>,
    /// Its newest commit.
    head: Option<Oid>,
    /// The merge bases of its branches: none if they have nothing in common,
    /// `None` if it isn't known.
    bases: Option<Arc<Vec<Oid>>>,
    /// What it changes, if that's known and could be worked out.
    commits: Option<Arc<Commits>>,
    diff: Option<Arc<CommitDiff>>,
}

/// Loads a pull request and what it changes: for an open one, as its
/// branches are now, and otherwise as they were when it was closed.
async fn load_pull(state: &AppState, repo: &Repo, issue: Issue) -> AppResult<Loaded> {
    let pull = state.core.pull(issue.id).await?.ok_or(AppError::NotFound)?;
    let tips = if issue.is_open() { Some(state.core.pull_tips(&issue, &pull).await?) } else { None };
    // Kept also if the branch was deleted.
    let number = issue.number;
    let kept = with_git(state, repo, move |g| Ok(g.ref_tip(&pull_ref(number)))).await?;
    let head = match &tips {
        Some(tips) => tips.head.or(kept),
        None => pull.head_commit.as_deref().and_then(|c| Oid::from_str(c).ok()).or(kept),
    };
    let bases = match (&tips, head) {
        (Some(PullTips { base: Some(base), .. }), Some(head)) => changes::merge_bases(state, repo, repo, *base, head).await?,
        _ => Some(Arc::new(pull.merge_bases())).filter(|b| !b.is_empty()),
    };
    let (mut commits, mut diff) = (None, None);
    if let (Some(bases), Some(head)) = (&bases, head) {
        // An imported one's can be missing.
        let needed: Vec<Oid> = bases.iter().copied().chain([head]).collect();
        if with_git(state, repo, move |g| Ok(needed.iter().all(|c| g.has_commit(*c)))).await? {
            commits = changes::commits(state, repo, repo, bases, head).await?;
            diff = changes::diff(state, repo, repo, bases, head).await?;
        }
    }
    Ok(Loaded { issue, pull, tips, head, bases, commits, diff })
}

async fn header(state: &AppState, repo: &Repo, viewer: Option<&User>, l: &Loaded, tab: &'static str) -> AppResult<PullHeader> {
    let url = format!("/{}/{}", repo.owner, repo.name);
    // A fork made private since stays unnamed to those who can't see it.
    let head_visible = match l.pull.head_repo_id {
        Some(id) if id == repo.id => true,
        Some(id) => match state.core.repo_by_id(id).await? {
            Some(head) => state.core.access(&head, viewer).await? > Access::None,
            None => false,
        },
        None => false,
    };
    let behind = l.tips.as_ref().and_then(|t| t.behind.as_ref());
    Ok(PullHeader {
        base_ref: l.pull.base_ref.clone(),
        head_label: l.pull.head_label(&l.issue),
        head_url: l
            .pull
            .head_repo
            .as_ref()
            .filter(|_| head_visible)
            .map(|r| format!("/{r}/tree/{}", encode_path(&l.pull.head_ref))),
        commit_count: l.commits.as_ref().map_or_else(|| "0".into(), |c| c.count()),
        file_count: l
            .diff
            .as_ref()
            .map_or_else(|| "0".into(), |d| format!("{}{}", d.files.len(), if d.truncated { "+" } else { "" })),
        notice: match behind {
            Some(behind) => Some(behind.message()),
            None if l.diff.is_none() => Some("The changes of this pull request can’t be shown: its commits are missing here, or comparing them failed.".into()),
            None => None,
        },
        tab,
        url: issue_url(repo, &l.issue),
        merged_by: l.pull.merged_by.clone(),
        merge_commit: l
            .pull
            .merge_commit
            .as_ref()
            .map(|c| (c.chars().take(10).collect(), format!("{url}/commit/{c}"))),
    })
}

#[derive(Template)]
#[template(path = "pulls/show.html")]
struct PullPage {
    page: Page,
    repo: RepoView,
    pr: PullHeader,
    conv: Conversation,
    merge: Option<MergeStatus>,
    can_merge: bool,
    /// May delete the head branch after merging.
    can_delete_branch: bool,
    /// What the base branch's protection rule requires, if one applies.
    protection: Option<MergeChecks>,
    merge_blocked: bool,
    /// Statuses of the head commit, and required ones not reported yet.
    checks: Vec<crate::statuses::CheckView>,
    /// May mark it ready for review or a draft (the author and writers).
    can_set_draft: bool,
    /// Who turned auto-merge on and how it will merge, if it's on.
    auto_merge: Option<(String, &'static str)>,
    /// The merge method picked in the merge box.
    merge_style: &'static str,
    /// May turn auto-merge off.
    can_stop_auto_merge: bool,
    /// Head commit SHA displayed to guard merge and auto-merge submits.
    head_sha: String,
    error: Option<String>,
}

/// Branch protection requirements shown in the merge box.
pub(crate) struct MergeChecks {
    pub pattern: String,
    pub required: i64,
    pub approvals: i64,
    /// Why merging is blocked, if it is.
    pub blocked: Option<String>,
}

pub async fn show(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, number)): Path<(String, String, i64)>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    show_page(&state, viewer, &repo, access, number, None).await
}

async fn show_page(
    state: &AppState,
    viewer: Option<User>,
    repo: &Repo,
    access: Access,
    number: i64,
    error: Option<String>,
) -> AppResult {
    let issue = load_issue(state, repo, number).await?;
    if !issue.is_pull {
        return Ok(Redirect::to(&issue_url(repo, &issue)).into_response());
    }
    let l = load_pull(state, repo, issue).await?;
    let pr = header(state, repo, viewer.as_ref(), &l, "conversation").await?;
    let merge = match &l.tips {
        Some(tips) => Some(merge_status(state, repo, &l, tips).await?),
        None => None,
    };
    let comments = state.core.comments(l.issue.id).await?;
    let shown = Shown { placed: placed_threads(l.diff.as_deref(), &comments), head: l.head.map(|h| h.to_string()) };
    let conv = conversation(state, repo, access, &l.issue, viewer.as_ref(), Some(&shown)).await?;
    let can_delete_branch = match &viewer {
        Some(user) if l.issue.is_open() => state.core.head_to_delete(&l.issue, &l.pull, user).await?.is_some(),
        _ => false,
    };
    let rule = state.core.branch_rule(repo.id, &l.pull.base_ref).await?;
    let statuses = match l.head {
        Some(head) => state.core.statuses(repo.id, &head.to_string()).await?,
        None => Vec::new(),
    };
    let protection = if l.issue.is_open() {
        merge_checks(state, repo, &l, rule.clone(), &statuses).await?
    } else {
        None
    };
    let checks = head_checks(&l, rule.as_ref(), &statuses);
    // Archived repositories are read-only for authors too.
    let is_author = !repo.is_archived() && viewer.as_ref().is_some_and(|v| l.issue.is_author(v));
    let auto_merge = l.pull.auto_merge_by.clone().filter(|_| l.issue.is_open()).map(|by| {
        let how = match l.pull.auto_merge_style.as_str() {
            "squash" => "squash and merge",
            "rebase" => "rebase and merge",
            _ => "merge",
        };
        (by, how)
    });
    let merge_style = match auto_merge {
        Some(_) => keel_core::parse_style(&l.pull.auto_merge_style).map_or("merge", keel_core::style_name),
        None => "merge",
    };
    let can_stop_auto_merge = auto_merge.as_ref().is_some_and(|(by, _)| {
        is_author || access >= Access::Write || viewer.as_ref().is_some_and(|v| &v.username == by)
    });
    html(PullPage {
        repo: RepoView::new(state, repo, access, viewer.as_ref(), "pulls", "").await?,
        page: Page::new(
            state,
            viewer,
            format!("{} · Pull request #{} · {}/{}", l.issue.title, number, repo.owner, repo.name),
        ),
        can_merge: access >= Access::Write,
        can_set_draft: l.issue.is_open() && (is_author || access >= Access::Write),
        auto_merge,
        merge_style,
        can_stop_auto_merge,
        can_delete_branch,
        merge_blocked: protection.as_ref().is_some_and(|c| c.blocked.is_some()),
        protection,
        checks,
        head_sha: l.head.map_or_else(String::new, |h| h.to_string()),
        pr,
        conv,
        merge,
        error,
    })
}

/// Whether `user` may apply suggested changes: commit to the head branch.
pub(crate) async fn can_apply_suggestions(state: &AppState, repo: &Repo, issue: &Issue, user: Option<&User>) -> AppResult<bool> {
    if !issue.is_pull || !issue.is_open() || user.is_none() {
        return Ok(false);
    }
    let Some(pull) = state.core.pull(issue.id).await? else { return Ok(false) };
    let head_repo = match pull.head_repo_id {
        Some(id) if id == repo.id => repo.clone(),
        Some(id) => match state.core.repo_by_id(id).await? {
            Some(r) => r,
            None => return Ok(false),
        },
        None => return Ok(false),
    };
    Ok(state.core.access(&head_repo, user).await? >= Access::Write
        && state.core.may_update_branch(head_repo.id, &pull.head_ref, false, false).await?)
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ApplySuggestionForm {
    expected: String,
}

/// Commits a suggested change to the head branch.
pub async fn apply_suggestion(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number, id)): Path<(String, String, i64, i64)>,
    Form(f): Form<ApplySuggestionForm>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    let comment = state.core.comment(issue.id, id).await?.ok_or(AppError::NotFound)?;
    match state.core.apply_suggestion(&issue, &comment, &user, Some(&f.expected)).await {
        Ok(_) => Ok(Redirect::to(&format!("{}/files", issue_url(&repo, &issue))).into_response()),
        Err(keel_core::Error::Conflict(msg)) => show_page(&state, Some(user), &repo, access, number, Some(msg)).await,
        Err(keel_core::Error::Invalid(msg)) => Err(AppError::BadRequest(msg)),
        Err(e) => Err(e.into()),
    }
}

/// The statuses of the pull request's head commit, with the base branch's
/// required checks first (including those that haven't reported).
fn head_checks(l: &Loaded, rule: Option<&keel_core::BranchRule>, statuses: &[keel_core::CommitStatus]) -> Vec<crate::statuses::CheckView> {
    if l.head.is_none() {
        return Vec::new();
    }
    let required: Vec<String> = match rule {
        Some(rule) if l.issue.is_open() => rule.checks().into_iter().map(str::to_owned).collect(),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for context in &required {
        out.push(match statuses.iter().find(|s| &s.context == context) {
            Some(s) => crate::statuses::CheckView::new(s, true),
            None => crate::statuses::CheckView {
                context: context.clone(),
                state: "expected".into(),
                description: "Waiting for this check to report".into(),
                url: None,
                when: String::new(),
                when_full: String::new(),
                required: true,
            },
        });
    }
    out.extend(statuses.iter().filter(|s| !required.contains(&s.context)).map(|s| crate::statuses::CheckView::new(s, false)));
    out
}

/// The base branch's protection requirements, if a rule applies.
async fn merge_checks(
    state: &AppState,
    repo: &Repo,
    l: &Loaded,
    rule: Option<keel_core::BranchRule>,
    statuses: &[keel_core::CommitStatus],
) -> AppResult<Option<MergeChecks>> {
    let head = l.tips.as_ref().and_then(|t| t.head).map(|h| h.to_string());
    let check = state
        .core
        .merge_check_with(repo, &l.issue, head.as_deref(), rule, Some(statuses))
        .await?;
    Ok(check.rule.as_ref().map(|rule| MergeChecks {
        pattern: rule.pattern.clone(),
        required: check.required(),
        approvals: check.approvals,
        blocked: check.blocked(),
    }))
}

async fn merge_status(state: &AppState, repo: &Repo, l: &Loaded, tips: &PullTips) -> AppResult<MergeStatus> {
    let (Some(base), Some(head)) = (tips.base, tips.head) else {
        return Ok(MergeStatus::BranchMissing);
    };
    match &l.bases {
        None => return Ok(MergeStatus::Unknown),
        Some(bases) if bases.is_empty() => return Ok(MergeStatus::Unrelated),
        Some(bases) if **bases == [head] => return Ok(MergeStatus::AlreadyMerged),
        Some(_) => {}
    }
    Ok(match changes::mergeability(state, repo, base, head).await? {
        Err(changes::NotYet) => MergeStatus::Checking,
        Ok(None) => MergeStatus::Unknown,
        Ok(Some(Mergeability::Clean(_))) => MergeStatus::Ready,
        Ok(Some(Mergeability::Conflicts(files))) => MergeStatus::Conflicts(files),
        Ok(Some(Mergeability::Unrelated)) => MergeStatus::Unrelated,
    })
}

#[derive(Template)]
#[template(path = "pulls/commits.html")]
struct CommitsTab {
    page: Page,
    repo: RepoView,
    pr: PullHeader,
    conv: Conversation,
    commits: Vec<CommitView>,
    /// There are more.
    more: bool,
}

pub async fn commits(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, number)): Path<(String, String, i64)>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let l = load_pull(&state, &repo, load_issue(&state, &repo, number).await?).await?;
    let pr = header(&state, &repo, viewer.as_ref(), &l, "commits").await?;
    let conv = conversation_head(&state, &repo, access, &l.issue, viewer.as_ref()).await?;
    html(CommitsTab {
        repo: RepoView::new(&state, &repo, access, viewer.as_ref(), "pulls", "").await?,
        page: Page::new(&state, viewer, format!("Commits · Pull request #{number}")),
        pr,
        conv,
        commits: match (&l.commits, l.head) {
            (Some(commits), Some(head)) => commit_views(&state, &repo, commits, head).await?,
            _ => Vec::new(),
        },
        more: l.commits.is_some_and(|c| c.more),
    })
}

// ---------------------------------------------------------------------------
// Files changed and inline comments
// ---------------------------------------------------------------------------

/// What the diff partial needs to offer inline comments.
pub(crate) struct InlineCtx {
    pub post_url: String,
    /// The head commit the diff shows; comments are made against it.
    pub head: String,
    /// Signed in, so lines get a comment button.
    pub can_comment: bool,
    /// Row to show a new-comment form below (without JavaScript).
    pub form_at: String,
}

pub(crate) struct InlineView {
    pub id: i64,
    pub author: String,
    pub author_url: String,
    pub avatar_url: String,
    pub when: String,
    pub when_full: String,
    pub body_html: String,
    pub edited: bool,
    pub edit_url: Option<String>,
    pub delete_url: Option<String>,
    /// Applies the change the comment suggests.
    pub apply_url: Option<String>,
    pub suggestion_digest: String,
    pub reactions: crate::issues::ReactionsView,
}

/// An inline comment and its replies.
pub(crate) struct ThreadView {
    /// The first comment's id.
    pub id: i64,
    pub path: String,
    /// The diff lines the comment was made on: (row class, text).
    pub hunk: Vec<(&'static str, String)>,
    pub comments: Vec<InlineView>,
    pub reply_url: String,
    pub can_reply: bool,
    /// No longer attaches to the current diff.
    pub outdated: bool,
    /// Shown inside the diff (rather than in the conversation, with its
    /// diff context).
    pub in_diff: bool,
}

/// Renders a comment, showing each suggested change (a ```` ```suggestion ````
/// block) as a diff from `original`, the commented line: the first
/// [`MAX_SUGGESTIONS`], and the others as written.
pub(crate) fn render_with_suggestions(body: &str, original: Option<&str>, render: &dyn Fn(&str) -> String) -> String {
    if !body.contains("suggestion") {
        return render(body);
    }
    let mut suggestions = 0;
    let mut out = String::new();
    let mut text: Vec<&str> = Vec::new();
    let mut lines = body.lines().peekable();
    while let Some(line) = lines.next() {
        let t = line.trim_start();
        let ticks = t.len() - t.trim_start_matches('`').len();
        if ticks < 3 || t[ticks..].trim() != "suggestion" || suggestions == MAX_SUGGESTIONS {
            text.push(line);
            continue;
        }
        let fence = &t[..ticks];
        let mut block = Vec::new();
        let mut closed = false;
        for l in lines.by_ref() {
            if l.trim_start().starts_with(fence) && l.trim().trim_start_matches('`').is_empty() {
                closed = true;
                break;
            }
            block.push(l);
        }
        if !closed {
            // Not a suggestion after all; render it as written.
            text.push(line);
            text.extend(block);
            continue;
        }
        suggestions += 1;
        if !text.is_empty() {
            out.push_str(&render(&text.join("\n")));
            text.clear();
        }
        out.push_str("<div class=\"suggestion\"><div class=\"suggestion-head\">Suggested change</div><table class=\"code diff\"><tbody>");
        if let Some(o) = original {
            out.push_str(&format!("<tr class=\"del\"><td class=\"lc\">{}</td></tr>", escape(o)));
        }
        for l in &block {
            out.push_str(&format!("<tr class=\"add\"><td class=\"lc\">{}</td></tr>", escape(l)));
        }
        if block.is_empty() {
            out.push_str("<tr class=\"ctx\"><td class=\"lc muted\">(delete the line)</td></tr>");
        }
        out.push_str("</tbody></table></div>");
    }
    if !text.is_empty() {
        out.push_str(&render(&text.join("\n")));
    }
    out
}

/// Groups the inline comments of a pull request into threads, oldest first.
/// `can_apply`: the viewer may apply suggested changes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn inline_threads(
    repo: &Repo,
    issue: &Issue,
    comments: &[Comment],
    viewer: Option<&User>,
    access: Access,
    can_apply: bool,
    render: &dyn Fn(&str) -> String,
    reactions: &crate::issues::Reactions,
) -> Vec<ThreadView> {
    let issue_base = format!("/{}/{}/issues/{}", repo.owner, repo.name, issue.number);
    let pull_base = format!("/{}/{}/pull/{}", repo.owner, repo.name, issue.number);
    let view = |c: &Comment, original: Option<&str>| {
        let mine = viewer.is_some_and(|v| c.author_id == Some(v.id));
        let editable = mine || access >= Access::Write;
        let digest = if can_apply && c.side.as_deref() == Some("new") {
            keel_core::suggestion_digest(&c.body)
        } else {
            None
        };
        let who = crate::issues::person(&c.author, &c.original_author);
        InlineView {
            id: c.id,
            author: who.name,
            author_url: who.url,
            avatar_url: who.avatar,
            when: relative_time(c.created_at),
            when_full: datetime(c.created_at),
            body_html: render_with_suggestions(&c.body, original, render),
            edited: c.updated_at > c.created_at,
            edit_url: editable.then(|| format!("{issue_base}/comments/{}/edit", c.id)),
            delete_url: editable.then(|| format!("{issue_base}/comments/{}/delete", c.id)),
            apply_url: digest.is_some().then(|| format!("{pull_base}/comments/{}/apply", c.id)),
            suggestion_digest: digest.unwrap_or_default(),
            reactions: reactions.view(Some(c.id)),
        }
    };
    comments
        .iter()
        .filter(|c| c.kind == "inline" && c.reply_to.is_none())
        .map(|root| {
            let hunk: Vec<(&'static str, String)> = root
                .hunk
                .as_deref()
                .unwrap_or_default()
                .lines()
                .map(|l| match l.as_bytes().first() {
                    Some(b'+') => ("add", l[1..].to_owned()),
                    Some(b'-') => ("del", l[1..].to_owned()),
                    Some(b'@') => ("hunk", l.to_owned()),
                    _ => ("ctx", l.get(1..).unwrap_or_default().to_owned()),
                })
                .collect();
            // The commented line is the last of the hunk.
            let original = match hunk.last() {
                Some((class, text)) if *class != "del" && *class != "hunk" => Some(text.as_str()),
                _ => None,
            };
            ThreadView {
                id: root.id,
                path: root.path.clone().unwrap_or_default(),
                comments: std::iter::once(root)
                    .chain(comments.iter().filter(|c| c.reply_to == Some(root.id)))
                    .map(|c| view(c, original))
                    .collect(),
                hunk,
                reply_url: format!("{pull_base}/comments/{}/reply", root.id),
                can_reply: viewer.is_some() && !repo.is_archived(),
                outdated: false,
                in_diff: false,
            }
        })
        .collect()
}

/// Where a line of a diff is: the indexes of its file, the hunk in that and
/// the line in that.
type Place = (usize, usize, usize);

/// What the conversation of a pull request says about its comments and
/// reviews.
pub(crate) struct Shown {
    /// The threads on lines that are still in the diff.
    pub placed: HashMap<i64, Place>,
    /// The newest commit. Reviews of others are outdated.
    pub head: Option<String>,
}

/// Where the inline threads show in `diff`, by the ids of their first
/// comments. Only those on a version of a file that's still the same, so that
/// the line still says the same thing.
fn placed_threads(diff: Option<&CommitDiff>, comments: &[Comment]) -> HashMap<i64, Place> {
    let Some(diff) = diff else { return HashMap::new() };
    let place = |c: &Comment| {
        let new = c.side.as_deref() == Some("new");
        let fi = diff.position(c.path.as_deref()?, new)?;
        let file = &diff.files[fi];
        if c.blob_id != file.side(new).map(|id| id.to_string()) {
            return None;
        }
        let (hi, li) = find_line(file, new, u32::try_from(c.line?).ok()?)?;
        Some((c.id, (fi, hi, li)))
    };
    comments.iter().filter(|c| c.kind == "inline" && c.reply_to.is_none()).filter_map(place).collect()
}

#[derive(Template)]
#[template(path = "pulls/files.html")]
struct FilesTab<'a> {
    page: Page,
    repo: RepoView,
    pr: PullHeader,
    conv: Conversation,
    diff: Option<DiffView<'a>>,
    /// Threads that no longer attach to the diff.
    outdated: usize,
    /// Signed in and not the author: may approve or request changes.
    can_review: bool,
    signed_in: bool,
    head_sha: String,
}

#[derive(Deserialize)]
pub struct FilesQuery {
    /// Row anchor to open a comment form at.
    comment: Option<String>,
}

pub async fn files(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Query(q): Query<FilesQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let l = load_pull(&state, &repo, load_issue(&state, &repo, number).await?).await?;
    let pr = header(&state, &repo, viewer.as_ref(), &l, "files").await?;
    let conv = conversation_head(&state, &repo, access, &l.issue, viewer.as_ref()).await?;
    let signed_in = viewer.is_some();
    let head = l.head.map_or_else(String::new, |h| h.to_string());
    let mut diff = l.diff.as_deref().map(|d| DiffView::new(&format!("/{}/{}", repo.owner, repo.name), &head, d));

    let comments = state.core.comments(l.issue.id).await?;
    let placed = placed_threads(l.diff.as_deref(), &comments);
    let renderer = Renderer::new(&state, &repo).await?;
    let render = |body: &str| renderer.render(body);
    let can_apply = can_apply_suggestions(&state, &repo, &l.issue, viewer.as_ref()).await?;
    let mut outdated = 0;
    let reactions = crate::issues::Reactions::load(&state, &repo, &l.issue, viewer.as_ref()).await?;
    for mut t in inline_threads(&repo, &l.issue, &comments, viewer.as_ref(), access, can_apply, &render, &reactions) {
        match (&mut diff, placed.get(&t.id)) {
            (Some(diff), Some(&(fi, hi, li))) => {
                t.in_diff = true;
                for c in &mut t.comments {
                    c.reactions.back = "files";
                }
                diff.files[fi].hunks[hi].lines[li].threads.push(t);
            }
            _ => outdated += 1,
        }
    }
    if let Some(diff) = &mut diff {
        diff.inline = Some(InlineCtx {
            post_url: format!("{}/comments", pr.url),
            head: head.clone(),
            can_comment: signed_in && !repo.is_archived(),
            form_at: q.comment.unwrap_or_default(),
        });
    }
    html(FilesTab {
        repo: RepoView::new(&state, &repo, access, viewer.as_ref(), "pulls", "").await?,
        can_review: viewer.as_ref().is_some_and(|v| !l.issue.is_author(v)) && l.issue.is_open() && !repo.is_archived(),
        signed_in,
        head_sha: head,
        page: Page::new(&state, viewer, format!("Files changed · Pull request #{number}")),
        diff,
        pr,
        conv,
        outdated,
    })
}

#[derive(Deserialize)]
pub struct InlineForm {
    path: String,
    side: String,
    line: u32,
    /// The head commit the commenter saw.
    head: String,
    body: String,
}

/// Adds a comment on a line of the diff.
pub async fn inline_comment(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Form(f): Form<InlineForm>,
) -> AppResult {
    let (repo, _) = load(&state, Some(&user), &owner, &name).await?;
    let l = load_pull(&state, &repo, load_issue(&state, &repo, number).await?).await?;
    let Some(head) = l.head else {
        return Err(AppError::NotFound);
    };
    if head.to_string() != f.head {
        return Err(AppError::BadRequest(
            "The pull request changed since you loaded it. Go back, reload and comment again.".into(),
        ));
    }
    let new_side = match f.side.as_str() {
        "new" => true,
        "old" => false,
        _ => return Err(AppError::BadRequest("Unknown side".into())),
    };
    let anchor = l.diff.as_deref().and_then(|diff| {
        let file = &diff.files[diff.position(&f.path, new_side)?];
        let (hunk, at) = find_line(file, new_side, f.line)?;
        let hunk = &file.hunks[hunk];
        let mut excerpt = vec![hunk.header.clone()];
        excerpt.extend(hunk.lines[at.saturating_sub(HUNK_CONTEXT - 1)..=at].iter().map(|l| {
            let mark = match l.kind {
                DiffLineKind::Added => '+',
                DiffLineKind::Removed => '-',
                _ => ' ',
            };
            format!("{mark}{}", l.content)
        }));
        Some((file.side(new_side)?, excerpt.join("\n")))
    });
    let Some((blob_id, hunk)) = anchor else {
        return Err(AppError::BadRequest("That line isn't part of this pull request's changes.".into()));
    };
    let anchor = InlineAnchor { path: f.path, new_side, line: i64::from(f.line), commit_id: head, blob_id, hunk };
    match state.core.add_inline_comment(&l.issue, &user, &anchor, &f.body).await {
        Ok(id) => Ok(Redirect::to(&format!("{}/files#comment-{id}", issue_url(&repo, &l.issue))).into_response()),
        Err(keel_core::Error::Invalid(msg)) => Err(AppError::BadRequest(msg)),
        Err(e) => Err(e.into()),
    }
}

#[derive(Deserialize)]
pub struct ReplyForm {
    body: String,
    /// `files` to return to the diff, otherwise the conversation.
    #[serde(default)]
    back: String,
}

pub async fn reply(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number, id)): Path<(String, String, i64, i64)>,
    Form(f): Form<ReplyForm>,
) -> AppResult {
    let (repo, _) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    let to = state.core.comment(issue.id, id).await?.ok_or(AppError::NotFound)?;
    match state.core.reply_inline(&issue, &to, &user, &f.body).await {
        Ok(id) => {
            let tab = if f.back == "files" { "/files" } else { "" };
            Ok(Redirect::to(&format!("{}{tab}#comment-{id}", issue_url(&repo, &issue))).into_response())
        }
        Err(keel_core::Error::Invalid(msg)) => Err(AppError::BadRequest(msg)),
        Err(e) => Err(e.into()),
    }
}

#[derive(Deserialize)]
pub struct ReviewForm {
    #[serde(default)]
    body: String,
    /// `comment`, `approve` or `request_changes`.
    verdict: String,
    #[serde(default)]
    head: Option<String>,
}

pub async fn review(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Form(f): Form<ReviewForm>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    let result = match Verdict::parse(&f.verdict) {
        Some(verdict) => state.core.add_review(&issue, &user, verdict, &f.body, f.head.as_deref()).await,
        None => state.core.add_comment(&issue, &user, &f.body).await,
    };
    match result {
        Ok(id) => Ok(Redirect::to(&format!("{}#comment-{id}", issue_url(&repo, &issue))).into_response()),
        Err(keel_core::Error::Conflict(msg)) => show_page(&state, Some(user), &repo, access, number, Some(msg)).await,
        Err(keel_core::Error::Invalid(msg)) => Err(AppError::BadRequest(msg)),
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------
// Merging
// ---------------------------------------------------------------------------

/// The merge box's methods.
const MERGE_STYLES: [(&str, &str); 3] = [
    ("merge", "Create a merge commit"),
    ("squash", "Squash and merge"),
    ("rebase", "Rebase and merge"),
];

#[derive(Deserialize)]
pub struct MergeForm {
    style: String,
    delete_branch: Option<String>,
    #[serde(default)]
    head: Option<String>,
}

pub async fn merge(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Form(f): Form<MergeForm>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    if access < Access::Write {
        return Err(AppError::Forbidden);
    }
    let issue = load_issue(&state, &repo, number).await?;
    if !issue.is_open() {
        return Err(AppError::BadRequest("This pull request is not open.".into()));
    }
    let style = keel_core::parse_style(&f.style).unwrap_or(MergeStyle::Merge);
    match state.core.merge_pull(&repo, &issue, &user, style, f.delete_branch.is_some(), f.head.as_deref()).await {
        Ok(_) => Ok(Redirect::to(&issue_url(&repo, &issue)).into_response()),
        Err(keel_core::Error::Invalid(msg) | keel_core::Error::Conflict(msg)) => {
            show_page(&state, Some(user), &repo, access, number, Some(msg)).await
        }
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------
// Drafts and auto-merge
// ---------------------------------------------------------------------------

async fn set_draft(state: AppState, user: User, owner: String, name: String, number: i64, draft: bool) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    match state.core.set_draft(&repo, &issue, &user, draft).await {
        Ok(()) => Ok(Redirect::to(&issue_url(&repo, &issue)).into_response()),
        Err(keel_core::Error::Invalid(msg)) => show_page(&state, Some(user), &repo, access, number, Some(msg)).await,
        Err(e) => Err(e.into()),
    }
}

pub async fn ready(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
) -> AppResult {
    set_draft(state, user, owner, name, number, false).await
}

pub async fn to_draft(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
) -> AppResult {
    set_draft(state, user, owner, name, number, true).await
}

/// Turns auto-merge on, with the merge form's choices.
pub async fn auto_merge(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Form(f): Form<MergeForm>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    let style = keel_core::parse_style(&f.style).unwrap_or(MergeStyle::Merge);
    match state.core.enable_auto_merge(&repo, &issue, &user, style, f.delete_branch.is_some(), f.head.as_deref()).await {
        Ok(()) => Ok(Redirect::to(&issue_url(&repo, &issue)).into_response()),
        Err(keel_core::Error::Invalid(msg) | keel_core::Error::Conflict(msg)) => {
            show_page(&state, Some(user), &repo, access, number, Some(msg)).await
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn stop_auto_merge(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    match state.core.disable_auto_merge(&repo, &issue, &user).await {
        Ok(()) => Ok(Redirect::to(&issue_url(&repo, &issue)).into_response()),
        Err(keel_core::Error::Invalid(msg)) => show_page(&state, Some(user), &repo, access, number, Some(msg)).await,
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggestions() {
        let render = |text: &str| format!("<p>{text}</p>");
        let html = |body: &str| render_with_suggestions(body, Some("<old>"), &render);
        assert_eq!(html("A suggestion"), "<p>A suggestion</p>");
        let one = html("Faster:\n```suggestion\nnew\n```\nOr not.");
        assert!(one.starts_with("<p>Faster:</p><div class=\"suggestion\">") && one.ends_with("</div><p>Or not.</p>"), "{one}");
        assert!(one.contains("&lt;old&gt;") && one.contains("\"lc\">new</td>"), "{one}");
        // The line isn't repeated any number of times.
        let many = html(&"```suggestion\nnew\n```\n".repeat(MAX_SUGGESTIONS + 5));
        assert_eq!(many.matches("&lt;old&gt;").count(), MAX_SUGGESTIONS);
        assert_eq!(many.matches("```suggestion").count(), 5);
    }

    #[tokio::test]
    async fn comments_on_lines() {
        let files = [("a", "1\n2\n3\n"), ("b", "text\n")];
        let (state, repo, _dir) = crate::tests::scratch_state("comments", &files).await;
        // Commits files, on main, and returns the diff with `since`.
        let diff = async |since: Option<Oid>, files: &'static [(&'static str, Option<&'static [u8]>)]| {
            with_git(&state, &repo, move |g| {
                let who = keel_git::Identity::new("Ada", "ada@example.com");
                let before = g.branch_tip("main").unwrap();
                let tip = g.commit_files("main", Some(before), files, "x", &who)?;
                Ok((before, g.diff_since(&[since.unwrap_or(before)], tip, 10, 1000)?))
            })
            .await
            .unwrap()
        };
        let (first, seen) = diff(None, &[("a", Some(b"1\ntwo\n3\n")), ("b", None)]).await;
        let id = |diff: &CommitDiff, path, new| diff.files[diff.position(path, new).unwrap()].side(new).unwrap();
        let comment = |id, path: &str, side: &str, line, blob: Oid| Comment {
            id,
            issue_id: 1,
            author_id: None,
            author: None,
            kind: "inline".into(),
            body: "Hm".into(),
            created_at: 0,
            updated_at: 0,
            path: Some(path.into()),
            side: Some(side.into()),
            line: Some(line),
            commit_id: None,
            blob_id: Some(blob.to_string()),
            hunk: None,
            reply_to: None,
            original_author: None,
        };
        let comments = [
            comment(1, "a", "new", 2, id(&seen, "a", true)),
            comment(2, "a", "old", 2, id(&seen, "a", false)),
            comment(3, "a", "new", 3, id(&seen, "a", true)),
            comment(4, "b", "old", 1, id(&seen, "b", false)),
            // Lines around a change are commented on in the new version.
            comment(5, "a", "old", 3, id(&seen, "a", false)),
            comment(6, "a", "new", 9, id(&seen, "a", true)),
            comment(7, "c", "new", 1, id(&seen, "a", true)),
            Comment { reply_to: Some(1), ..comment(8, "a", "new", 2, id(&seen, "a", true)) },
        ];
        let placed = |diff: &CommitDiff| {
            let mut placed: Vec<_> = placed_threads(Some(diff), &comments).into_iter().collect();
            placed.sort();
            placed
        };
        assert_eq!(placed(&seen), [(1, (0, 0, 2)), (2, (0, 0, 1)), (3, (0, 0, 3)), (4, (1, 0, 0))]);
        // Now `a` says something else, but its old version is the same, and
        // `b` is there again.
        let (_, later) = diff(Some(first), &[("a", Some(b"1\nzwei\n3\n")), ("b", Some(b"text\n"))]).await;
        assert_eq!(placed(&later), [(2, (0, 0, 1))]);
        assert!(placed_threads(None, &comments).is_empty());
    }
}
