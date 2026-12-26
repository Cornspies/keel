//! Pull request pages: comparing branches, opening, reviewing and merging.

use std::collections::HashMap;
use std::sync::Arc;

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::response::{IntoResponse, Redirect};
use keel_core::{
    Access, Comment, CommentPart, Entry, Gap, InlineAnchor, Issue, PullRequest, PullTips, Repo, ReviewState, Seen, ThreadPlace, User,
    Verdict, comment_parts, pull_ref,
};
use keel_git::{CommitDiff, Conflicts, DiffLineKind, FileDiff, MergeStyle, Mergeability, Oid, Range};
use serde::Deserialize;

use crate::changes::{self, DiffView, count, file_query, find_line};
use crate::confirm::Confirmed;
use crate::error::{AppResult, html, why};
use crate::extract::{Path, Query};
use crate::kept::Source;
use crate::issues::{
    AtQuery, Bodies, Body, Conversation, EditedView, ListQuery, NotSaved, Problem, Reactions, comment_url, conversation, conversation_head,
    issue_url, list_page, load_issue, own_issue,
};
use crate::render::{code, datetime, relative_time};
use crate::repo::{CommitView, RepoView, choices, encode_path, load, ref_names, with_git};
use crate::session::{SignedIn, Viewer};
use crate::texts::{Renderer, Text};
use crate::{AppError, AppState, Page};

/// Lines of diff kept with an inline comment for showing it in the
/// conversation.
const HUNK_CONTEXT: usize = 4;
/// Suggested changes shown as such in one comment. Each repeats the line
/// commented on.
const MAX_SUGGESTIONS: usize = 20;
/// Threads of inline comments shown in a diff.
const MAX_THREADS: usize = 100;
/// Versions of files compared with the newest for a page, to find the lines
/// again that were commented on.
const MAX_VERSIONS: usize = 200;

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
async fn commit_views(state: &AppState, head_repo: &Repo, commits: &Range, head: Oid) -> AppResult<Vec<CommitView>> {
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
    /// There are more.
    more: bool,
    diff: Option<DiffView<'a>>,
    existing: Option<(i64, String)>,
    /// Why no pull request can be opened for these, if none can.
    refused: Option<String>,
    can_open: bool,
    title: String,
    body: String,
    error: Option<String>,
    /// Title and description weren't saved, and there's no form for them any
    /// more.
    lost: bool,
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
    let st = state.clone();
    let (default, names) = with_git(&state, &repo, move |g| {
        Ok((g.default_branch()?.unwrap_or_default(), ref_names(&st, g)?))
    })
    .await?;
    let base = q.base.filter(|b| names.branches.contains(b)).unwrap_or_else(|| default.clone());
    let head = match q.head {
        Some(h) => h,
        // Default head: the most recently updated other branch here, or
        // the default branch of a fork.
        None if head_repo.id == repo.id => names.branches.iter().find(|b| **b != base).cloned().unwrap_or_else(|| base.clone()),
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

/// Which file's changes are asked for, if not all.
#[derive(Deserialize)]
pub struct FileQuery {
    pub file: Option<String>,
}

pub async fn compare(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, spec)): Path<(String, String, String)>,
    Query(q): Query<FileQuery>,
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
    compare_page(&state, viewer, &repo, access, base, head, q.file, String::new(), body, None).await
}

#[allow(clippy::too_many_arguments)]
async fn compare_page(
    state: &AppState,
    viewer: Option<User>,
    repo: &Repo,
    access: Access,
    base: String,
    head_label: String,
    file: Option<String>,
    title: String,
    body: String,
    error: Option<String>,
) -> AppResult {
    let related = related_repos(state, repo, viewer.as_ref()).await?;
    let (head_repo, head) = resolve_head(&related, &head_label).ok_or(AppError::NotFound)?;
    let (b, st) = (base.clone(), state.clone());
    let (default, branches, base_tip) = with_git(state, repo, move |g| {
        Ok((g.default_branch()?.unwrap_or_default(), choices(&ref_names(&st, g)?.branches, &b), g.branch_tip(&b)))
    })
    .await?;
    let (h, st) = (head.clone(), state.clone());
    let (head_branches, head_tip) = with_git(state, &head_repo, move |g| {
        Ok((choices(&ref_names(&st, g)?.branches, &h), g.branch_tip(&h)))
    })
    .await?;

    // What there is to compare, or why there's nothing.
    let source = Source::with(repo, &head_repo);
    let compared = match (base_tip, head_tip) {
        _ if base == head && repo.id == head_repo.id => Err("Choose two different branches to compare.".to_owned()),
        (Some(base_tip), Some(head_tip)) => match changes::merge_bases(state, source, base_tip, head_tip).await? {
            Some(bases) if *bases == [head_tip] => Err(format!("{base} is up to date with all commits from {head_label}.")),
            Some(bases) => Ok((bases, head_tip)),
            None => Err("These branches couldn’t be compared.".to_owned()),
        },
        _ => Err("One of these branches doesn't exist.".to_owned()),
    };
    let (mut commits, mut diff) = (None, None);
    if let Ok((bases, head_tip)) = &compared {
        commits = changes::commits(state, source, bases, *head_tip).await?;
        diff = changes::asked_for(state, source, bases, *head_tip, file.as_deref()).await?;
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
    let here = format!("/{}/{}/compare/{}...{}", repo.owner, repo.name, encode_path(&base), encode_path(&head_label));
    let mut base_repos = vec![full_name(repo)];
    base_repos.extend(related.iter().filter(|r| repo.forked_from == Some(r.id)).map(full_name));
    html(ComparePage {
        repo: RepoView::new(state, repo, access, viewer.as_ref(), "pulls", &default).await?,
        lost: error.is_some() && (compared.is_err() || existing.is_some() || refused.is_some()),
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
        commit_count: commits.as_ref().map_or_else(String::new, |c| count(c.total, c.more)),
        more: commits.as_ref().is_some_and(|c| c.total > c.newest.len()),
        commits: match (&commits, &compared) {
            (Some(commits), Ok((_, tip))) => commit_views(state, &head_repo, commits, *tip).await?,
            _ => Vec::new(),
        },
        diff: match (&diff, &compared) {
            (Some((whole, one)), Ok((_, tip))) => Some(DiffView::new(&head_url, &tip.to_string(), &here, whole, one.as_deref())),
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
            compare_page(&state, Some(user), &repo, access, f.base, f.head, None, f.title, f.body, Some(msg)).await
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
    /// The base has contained all of the branch's commits before.
    NothingToMerge,
    /// Its own branch was deleted, or the base branch.
    HeadMissing,
    BaseMissing,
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
    /// How many there are, or at least (`100,250+`), if that's known.
    pub commit_count: Option<String>,
    pub file_count: Option<String>,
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
    /// The account whose turn comparing takes; see [`whose`].
    whose: i64,
    /// Where its branches are, while it's open.
    tips: Option<PullTips>,
    /// Its newest commit.
    head: Option<Oid>,
    /// The merge bases of its branches: none if they have nothing in common,
    /// `None` if it isn't known.
    bases: Option<Arc<Vec<Oid>>>,
    /// What it changes, if that's known and could be worked out.
    commits: Option<Arc<Range>>,
    diff: Option<Arc<CommitDiff>>,
}

impl Loaded {
    /// Where its commits are: in `repo`, its repository, also if its branch
    /// is in a fork.
    fn source<'a>(&self, repo: &'a Repo) -> Source<'a> {
        Source { whose: self.whose, ..Source::of(repo) }
    }

    /// What it changes in the file shown as `path`; see
    /// [`changes::file_diff`].
    async fn file(&self, state: &AppState, repo: &Repo, path: &str) -> AppResult<Option<Arc<CommitDiff>>> {
        let (Some(bases), Some(head), Some(whole)) = (&self.bases, self.head, &self.diff) else { return Ok(None) };
        changes::file_diff(state, self.source(repo), bases, head, path, whole).await
    }
}

/// Whose content the commits of a pull request are: the repository's owner's,
/// or its author's if they come from elsewhere. Anybody can open those, but
/// only the owner imports some. Accounts that are gone count as one.
fn whose(repo: &Repo, issue: &Issue, pull: &PullRequest) -> i64 {
    let imported = issue.original_author.is_some();
    if pull.is_cross_repo(issue) && !imported { issue.author_id.unwrap_or(0) } else { repo.owner_id }
}

/// Where a commit is, and whose it is, if it's only in the pull request
/// `number` of `repo`, or in none.
pub(crate) async fn source_of<'a>(state: &AppState, repo: &'a Repo, number: Option<i64>) -> AppResult<Source<'a>> {
    let source = Source::of(repo);
    let Some(issue) = (match number {
        Some(number) => state.core.issue(repo.id, number).await?,
        None => None,
    }) else {
        return Ok(source);
    };
    let pull = state.core.pull(issue.id).await?;
    Ok(Source { whose: pull.map_or(repo.owner_id, |pull| whose(repo, &issue, &pull)), ..source })
}

/// Loads a pull request and what it changes: for an open one, as its
/// branches are now, and otherwise as they were when it was closed.
async fn load_pull(state: &AppState, repo: &Repo, issue: Issue) -> AppResult<Loaded> {
    let mut pull = state.core.pull(issue.id).await?.ok_or(AppError::NotFound)?;
    let whose = whose(repo, &issue, &pull);
    let source = Source { whose, ..Source::of(repo) };
    let tips = if issue.is_open() { Some(state.core.pull_tips(&issue, &pull).await?) } else { None };
    // None if it's closed, or if the base branch is gone.
    let base = tips.as_ref().and_then(|tips| tips.base);
    if base.is_none() && pull.base_commit.is_none() {
        find_beginning(state, source, &issue, &mut pull).await?;
    }
    // Kept also if the branch was deleted.
    let number = issue.number;
    let kept = with_git(state, repo, move |g| Ok(g.ref_tip(&pull_ref(number)))).await?;
    let head = match &tips {
        Some(tips) => tips.head.or(kept),
        None => pull.head().or(kept),
    };
    let bases = match (base, head) {
        (Some(base), Some(head)) => changes::merge_bases(state, source, base, head).await?,
        _ => Some(Arc::new(pull.merge_bases())).filter(|b| !b.is_empty()),
    };
    let (mut commits, mut diff) = (None, None);
    if let (Some(bases), Some(head)) = (&bases, head) {
        // An imported one's can be missing.
        let needed: Vec<Oid> = bases.iter().copied().chain([head]).collect();
        if with_git(state, repo, move |g| Ok(needed.iter().all(|c| g.has_commit(*c)))).await? {
            commits = changes::commits(state, source, bases, head).await?;
            diff = changes::diff(state, source, bases, head).await?;
        }
    }
    Ok(Loaded { issue, pull, whose, tips, head, bases, commits, diff })
}

/// Finds out where a pull request began, if nobody has looked yet, and
/// records it: see [`PullRequest::base_commit`].
async fn find_beginning(state: &AppState, source: Source<'_>, issue: &Issue, pull: &mut PullRequest) -> AppResult<()> {
    if let Some(traces) = state.core.traces_of(issue, pull).await? {
        let head = traces.0;
        if let Some(bases) = changes::branched_off(state, source, traces).await? {
            state.core.record_beginning(issue, pull, head, &bases).await;
        }
    }
    Ok(())
}

async fn header(state: &AppState, repo: &Repo, viewer: Option<&User>, l: &Loaded, tab: &'static str) -> AppResult<PullHeader> {
    let url = format!("/{}/{}", repo.owner, repo.name);
    // A fork made private since stays unnamed to those who can't see it.
    let head_repo = match l.pull.head_repo_id {
        Some(id) if id == repo.id => Some(repo.clone()),
        Some(id) => match state.core.repo_by_id(id).await? {
            Some(head) if state.core.access(&head, viewer).await? > Access::None => Some(head),
            _ => None,
        },
        None => None,
    };
    let head_url = match &head_repo {
        Some(head) => {
            let branch = l.pull.head_ref.clone();
            let there = with_git(state, head, move |g| Ok(g.branch_tip(&branch).is_some())).await.unwrap_or_default();
            there.then(|| format!("/{}/tree/{}", full_name(head), encode_path(&l.pull.head_ref)))
        }
        None => None,
    };
    let behind = l.tips.as_ref().and_then(|t| t.behind.as_ref());
    Ok(PullHeader {
        base_ref: l.pull.base_ref.clone(),
        head_label: l.pull.head_label_for(&l.issue, head_repo.is_some()),
        head_url,
        commit_count: l.commits.as_ref().map(|c| count(c.total, c.more)),
        file_count: l.diff.as_ref().map(|d| count(d.total, d.incomplete)),
        notice: match behind {
            Some(behind) => Some(behind.message()),
            None if l.diff.is_some() => None,
            None if l.pull.base_commit.as_deref() == Some("") => {
                Some("The changes of this pull request can’t be shown: it isn’t known which commit it branched off from.".into())
            }
            None => Some("The changes of this pull request can’t be shown: its commits are missing here, or comparing them failed.".into()),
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
    /// May delete it, now that it's closed.
    can_delete: bool,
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
    /// Only verified commits are accepted.
    pub signed: bool,
}

pub async fn show(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Query(q): Query<AtQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    show_page(&state, viewer, &repo, access, number, q.id(), None).await
}

pub(crate) async fn show_page(
    state: &AppState,
    viewer: Option<User>,
    repo: &Repo,
    access: Access,
    number: i64,
    at: Option<i64>,
    problem: Option<Problem>,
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
    let places = state.core.thread_places(l.issue.id).await?;
    let shown = Shown {
        spots: place_threads(state, l.source(repo), l.diff.as_deref(), &places).await?,
        head: l.head.map(|h| h.to_string()),
        reviews: state.core.review_states(repo, &l.issue).await?,
    };
    let mut conv = conversation(state, repo, access, &l.issue, viewer.as_ref(), at, Some(&shown)).await?;
    let error = conv.say(problem);
    let can_delete_branch = match &viewer {
        Some(user) if l.issue.is_open() => state.core.head_to_delete(&l.issue, &l.pull, user).await?.is_some(),
        _ => false,
    };
    let can_delete = match &viewer {
        Some(user) => state.core.may_delete_pull(repo, &l.issue, user).await?,
        None => false,
    };
    let rule = state.core.branch_rule(repo.id, &l.pull.base_ref).await?;
    let statuses = match l.head {
        Some(head) => state.core.statuses(repo.id, &head.to_string()).await?,
        None => Vec::new(),
    };
    let protection = if l.issue.is_open() {
        merge_checks(state, repo, &l, rule.clone(), &shown.reviews, &statuses).await?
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
        can_delete,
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
    /// See [`ThreadView::version`].
    version: String,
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
    let result = state.core.apply_suggestion(&issue, &comment, &user, Some((&f.expected, &f.version))).await;
    let done = result.map(|_| format!("{}/files", issue_url(&repo, &issue)));
    answer(&state, user, &repo, access, number, done).await
}

/// The answer to what somebody did to a pull request: on to the address, or
/// its page saying why not.
async fn answer(state: &AppState, user: User, repo: &Repo, access: Access, number: i64, done: keel_core::Result<String>) -> AppResult {
    match done {
        Ok(to) => Ok(Redirect::to(&to).into_response()),
        Err(e) => show_page(state, Some(user), repo, access, number, None, Some(Problem::Other(why(e)?))).await,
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
    reviews: &[ReviewState],
    statuses: &[keel_core::CommitStatus],
) -> AppResult<Option<MergeChecks>> {
    let head = l.tips.as_ref().and_then(|t| t.head).map(|h| h.to_string());
    let check = state.core.merge_check_with(repo, head.as_deref(), rule, reviews, Some(statuses)).await?;
    Ok(check.rule.as_ref().map(|rule| MergeChecks {
        pattern: rule.pattern.clone(),
        required: check.required(),
        approvals: check.approvals,
        blocked: check.blocked(),
        signed: rule.require_signed,
    }))
}

async fn merge_status(state: &AppState, repo: &Repo, l: &Loaded, tips: &PullTips) -> AppResult<MergeStatus> {
    let Some(head) = tips.head else { return Ok(MergeStatus::HeadMissing) };
    let Some(base) = tips.base else { return Ok(MergeStatus::BaseMissing) };
    match &l.bases {
        None => return Ok(MergeStatus::Unknown),
        Some(bases) if bases.is_empty() => return Ok(MergeStatus::Unrelated),
        Some(bases) if **bases == [head] && l.pull.was_merged(head) => return Ok(MergeStatus::AlreadyMerged),
        Some(bases) if **bases == [head] => return Ok(MergeStatus::NothingToMerge),
        Some(_) => {}
    }
    Ok(match changes::mergeability(state, l.source(repo), base, head).await? {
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
    let issue = load_issue(&state, &repo, number).await?;
    if !issue.is_pull {
        return Ok(Redirect::to(&issue_url(&repo, &issue)).into_response());
    }
    let l = load_pull(&state, &repo, issue).await?;
    let pr = header(&state, &repo, viewer.as_ref(), &l, "commits").await?;
    let conv = conversation_head(&state, &repo, access, &l.issue, viewer.as_ref()).await?;
    html(CommitsTab {
        repo: RepoView::new(&state, &repo, access, viewer.as_ref(), "pulls", "").await?,
        page: Page::new(&state, viewer, format!("Commits · Pull request #{number} · {}/{}", repo.owner, repo.name)),
        pr,
        conv,
        commits: match (&l.commits, l.head) {
            (Some(commits), Some(head)) => commit_views(&state, &repo, commits, head).await?,
            _ => Vec::new(),
        },
        more: l.commits.is_some_and(|c| c.total > c.newest.len()),
    })
}

// ---------------------------------------------------------------------------
// Files changed and inline comments
// ---------------------------------------------------------------------------

/// What the diff partial needs to offer inline comments.
pub(crate) struct InlineCtx {
    pub post_url: String,
    /// Which page it is: see [`tab_of`].
    pub back: &'static str,
    /// What its address asks for already: the file, if it's about one.
    pub query: String,
    /// The head commit the diff shows, and the base branch; comments are made
    /// against these.
    pub head: String,
    pub base: String,
    /// Signed in, so lines get a comment button.
    pub can_comment: bool,
    /// Row to show a new-comment form below (without JavaScript, or if it
    /// wasn't saved).
    pub form_at: String,
    pub not_saved: Option<NotSaved>,
}

pub(crate) struct InlineView {
    pub id: i64,
    pub author: crate::issues::Person,
    pub when: String,
    pub when_full: String,
    pub body: Body,
    pub edited: Option<EditedView>,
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
    /// Replies that aren't shown, after the first comment and at the end.
    pub earlier: Option<Gap>,
    pub later: Option<Gap>,
    pub reply_url: String,
    pub can_reply: bool,
    /// The line isn't the same any more, or isn't one of the changes.
    pub outdated: bool,
    /// The version of the file (its blob) that the line is shown in, which
    /// is what a suggestion can be applied to. `None` if there's another one
    /// now: in that, `file_url` shows where the line is.
    pub version: Option<String>,
    pub file_url: String,
    /// If it's shown inside the diff (rather than in the conversation, with
    /// its diff context): on which page, see [`tab_of`].
    pub in_diff: Option<&'static str>,
    /// What the page's address asks for already; see [`InlineCtx::query`].
    pub query: String,
}

/// The page of a pull request that a form on it is sent from, by what it
/// says in `back`: the tab with all changes (`files`), the one with those of
/// the file `path` only (`file`), or the conversation.
pub(crate) fn tab_of(back: &str, path: Option<&str>) -> String {
    match (back, path) {
        ("files", _) => "/files".into(),
        ("file", Some(path)) => format!("/files?{}", file_query(path)),
        _ => String::new(),
    }
}

/// Renders a comment to at most `max` bytes, showing each suggested change
/// (a ```` ```suggestion ```` block) as a diff from `original`, the
/// commented line: the first [`MAX_SUGGESTIONS`], and the others as
/// written. `None` if that's too little.
pub(crate) fn render_with_suggestions(
    body: &str,
    original: Option<&str>,
    max: usize,
    render: &dyn Fn(&str, usize) -> Option<String>,
) -> Option<String> {
    let parts = comment_parts(body, MAX_SUGGESTIONS);
    if let [] | [CommentPart::Text(_)] = parts[..] {
        return render(body, max);
    }
    let mut out = String::new();
    let row = |class: &str, line: &str| {
        // Without any text there would be nothing to see of the row.
        let text = if line.is_empty() { "<br>".into() } else { code(line) };
        format!("<tr class=\"{class}\"><td class=\"lc\">{text}</td></tr>")
    };
    for part in parts {
        let lines = match part {
            CommentPart::Text(lines) => {
                out.push_str(&render(&lines.join("\n"), max.checked_sub(out.len())?)?);
                continue;
            }
            CommentPart::Suggestion(lines) => lines,
        };
        out.push_str("<div class=\"suggestion\"><div class=\"suggestion-head\">Suggested change</div><table class=\"code diff\"><tbody>");
        out.extend(original.map(|line| row("del", line)));
        out.extend(lines.iter().map(|line| row("add", line)));
        if lines.is_empty() {
            out.push_str("<tr class=\"ctx\"><td class=\"lc muted\">(delete the line)</td></tr>");
        }
        out.push_str("</tbody></table></div>");
    }
    Some(out).filter(|out| out.len() <= max)
}

/// The lines of a comment's diff excerpt: (row class, text).
fn hunk_lines(hunk: &str) -> impl DoubleEndedIterator<Item = (&'static str, &str)> {
    hunk.lines().map(|l| match l.as_bytes().first() {
        Some(b'+') => ("add", &l[1..]),
        Some(b'-') => ("del", &l[1..]),
        Some(b'@') => ("hunk", l),
        _ => ("ctx", l.get(1..).unwrap_or_default()),
    })
}

/// The texts of a thread of inline comments, to be rendered.
pub(crate) fn thread_texts(thread: &Entry) -> impl Iterator<Item = (i64, Text)> {
    // The line that was commented on is the last of the excerpt.
    let line = match thread.comment.hunk.as_deref().and_then(|hunk| hunk_lines(hunk).next_back()) {
        Some(("add" | "ctx", text)) => Some(text.to_owned()),
        _ => None,
    };
    std::iter::once(&thread.comment)
        .chain(&thread.replies)
        .filter(|c| !c.text_left_out)
        .map(move |c| (c.id, Text::OnLine(c.body.clone(), line.clone())))
}

/// What the threads of inline comments on a page have in common.
pub(crate) struct Threads<'a> {
    pub repo: &'a Repo,
    pub issue: &'a Issue,
    pub viewer: Option<&'a User>,
    pub access: Access,
    /// The viewer may apply suggested changes.
    pub can_apply: bool,
    /// What [`thread_texts`] became.
    pub bodies: &'a Bodies,
    pub reactions: &'a Reactions,
}

impl Threads<'_> {
    /// The comment that starts a thread, and its replies.
    pub(crate) fn view(&self, thread: &Entry) -> ThreadView {
        let root = &thread.comment;
        ThreadView {
            id: root.id,
            path: root.path.clone().unwrap_or_default(),
            hunk: root.hunk.as_deref().map(|hunk| hunk_lines(hunk).map(|(class, text)| (class, text.to_owned())).collect()).unwrap_or_default(),
            comments: std::iter::once(root).chain(&thread.replies).map(|c| self.comment(c)).collect(),
            earlier: thread.earlier,
            later: thread.later,
            reply_url: format!("{}/comments/{}/reply", issue_url(self.repo, self.issue), root.id),
            can_reply: self.viewer.is_some() && !self.repo.is_archived(),
            outdated: false,
            version: None,
            file_url: format!("{}/files?{}", issue_url(self.repo, self.issue), file_query(root.path.as_deref().unwrap_or_default())),
            in_diff: None,
            query: String::new(),
        }
    }

    fn comment(&self, c: &Comment) -> InlineView {
        let issue_base = format!("/{}/{}/issues/{}", self.repo.owner, self.repo.name, self.issue.number);
        let mine = !self.repo.is_archived() && self.viewer.is_some_and(|v| c.author_id == Some(v.id));
        let editable = mine || self.access >= Access::Write;
        let digest = if self.can_apply && c.side.as_deref() == Some("new") {
            keel_core::suggestion_digest(&c.body)
        } else {
            None
        };
        InlineView {
            id: c.id,
            author: crate::issues::person(&c.author, &c.original_author),
            when: relative_time(c.created_at),
            when_full: datetime(c.created_at),
            body: if c.text_left_out { Body::LEFT_OUT } else { self.bodies.of(c.id) },
            edited: EditedView::new(c.edited(), c.updated_at),
            edit_url: editable.then(|| format!("{issue_base}/comments/{}/edit", c.id)),
            delete_url: editable.then(|| format!("{issue_base}/comments/{}/delete", c.id)),
            apply_url: digest.is_some().then(|| format!("{}/comments/{}/apply", issue_url(self.repo, self.issue), c.id)),
            suggestion_digest: digest.unwrap_or_default(),
            reactions: self.reactions.view(Some(c.id)),
        }
    }
}

/// Where the line is now that a thread is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Spot {
    /// In the diff: the indexes of its file, the hunk in that and the line
    /// in that.
    Shown(usize, usize, usize),
    /// Not among the lines that the diff shows: there are too many, or it's
    /// too far from any that changed.
    Hidden,
}

/// Where threads belong, by the ids of their first comments, and the version
/// of the file (its blob) that this is in, if it's one that the page shows.
/// Those that are missing are outdated: their line was changed since, or what
/// they were about is no change of the pull request any more.
type Spots = HashMap<i64, (Spot, Option<Oid>)>;

/// What the conversation of a pull request says about its comments and
/// reviews.
pub(crate) struct Shown {
    pub spots: Spots,
    /// The newest commit. Reviews of others are outdated.
    pub head: Option<String>,
    /// Each reviewer's latest verdict.
    pub reviews: Vec<ReviewState>,
}

/// Finds where the threads belong in `diff`, which shows the changes as they
/// are now. A file can have changed after somebody commented on a line of
/// it: then its line is where the same one is now.
async fn place_threads(state: &AppState, source: Source<'_>, diff: Option<&CommitDiff>, threads: &[ThreadPlace]) -> AppResult<Spots> {
    /// A thread on a file of the diff.
    struct OnFile<'a> {
        id: i64,
        line: u32,
        new: bool,
        at: usize,
        file: &'a FileDiff,
        /// The version there is now, and, if it was made on another, both.
        now: Oid,
        versions: Option<(Oid, Oid)>,
    }
    let mut spots = Spots::new();
    let mut found = Vec::new();
    for c in threads {
        let (Some(path), Some(line)) = (c.path.as_deref(), c.line.and_then(|line| u32::try_from(line).ok())) else { continue };
        let new = c.side.as_deref() == Some("new");
        let Some((diff, at)) = diff.and_then(|diff| Some((diff, diff.position(path, new)?))) else {
            // Its file isn't one of those shown, or is no change any more.
            if diff.is_none_or(|diff| !diff.covers(path)) {
                spots.insert(c.id, (Spot::Hidden, None));
            }
            continue;
        };
        let file = &diff.files[at];
        let (Some(was), Some(now)) = (c.blob_id.as_deref().and_then(|id| Oid::from_str(id).ok()), file.side(new)) else { continue };
        found.push(OnFile { id: c.id, line, new, at, file, now, versions: (was != now).then_some((was, now)) });
    }
    // The newest first, if there are too many.
    let mut versions = Vec::new();
    for pair in found.iter().rev().filter_map(|t| t.versions) {
        if versions.len() < MAX_VERSIONS && !versions.contains(&pair) {
            versions.push(pair);
        }
    }
    let maps = changes::line_maps(state, source, versions).await?;
    for t in found {
        let line = match t.versions {
            None => t.line,
            Some(versions) => match maps.get(&versions).and_then(|map| map.line(t.line)) {
                Some(line) => line,
                None => continue,
            },
        };
        let spot = match find_line(t.file, t.new, line) {
            Some((hunk, line)) => Spot::Shown(t.at, hunk, line),
            None if t.new || t.file.collapsed => Spot::Hidden,
            // If a line of the old version isn't shown as removed, it's
            // there again.
            None => continue,
        };
        spots.insert(t.id, (spot, Some(t.now)));
    }
    Ok(spots)
}

#[derive(Template)]
#[template(path = "pulls/files.html")]
struct FilesTab<'a> {
    page: Page,
    repo: RepoView,
    pr: PullHeader,
    conv: Conversation,
    diff: Option<DiffView<'a>>,
    /// Threads that aren't about these changes any more.
    outdated: usize,
    /// Other threads that aren't here: their lines aren't shown, or there
    /// are too many.
    more: usize,
    /// Signed in and not the author: may approve or request changes.
    can_review: bool,
    head_sha: String,
    /// A review that wasn't saved, and the verdict that was picked.
    review: Option<NotSaved>,
    verdict: String,
    /// Something that wasn't saved and that there's no form for any more:
    /// what it was, and its text.
    lost: Option<(String, NotSaved)>,
}

/// What wasn't saved on the page with the changes.
enum Unsaved {
    /// With the verdict that was picked.
    Review(NotSaved, String),
    /// On the line of the changes as they were when it was written, and
    /// whether they're others by now.
    Comment(NotSaved, ThreadPlace, bool),
}

#[derive(Default, Deserialize)]
pub struct FilesQuery {
    /// The file to show, if not all.
    file: Option<String>,
    /// Row anchor to open a comment form at.
    comment: Option<String>,
    /// See [`AtQuery`].
    #[serde(flatten)]
    at: AtQuery,
}

pub async fn files(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Query(q): Query<FilesQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    if !issue.is_pull {
        return Ok(Redirect::to(&issue_url(&repo, &issue)).into_response());
    }
    let l = load_pull(&state, &repo, issue).await?;
    files_page(&state, viewer, (&repo, access), &l, q, None).await
}

async fn files_page(
    state: &AppState,
    viewer: Option<User>,
    (repo, access): (&Repo, Access),
    l: &Loaded,
    q: FilesQuery,
    unsaved: Option<Unsaved>,
) -> AppResult {
    let pr = header(state, repo, viewer.as_ref(), l, "files").await?;
    let conv = conversation_head(state, repo, access, &l.issue, viewer.as_ref()).await?;
    let head = l.head.map_or_else(String::new, |h| h.to_string());
    let one = match &q.file {
        Some(file) => Some(l.file(state, repo, file).await?),
        None => None,
    };
    let shown = one.as_ref().map_or(l.diff.as_deref(), |one| one.as_deref());
    let files = format!("/{}/{}", repo.owner, repo.name);
    let mut diff = shown
        .zip(l.diff.as_deref())
        .map(|(shown, whole)| DiffView::new(&files, &head, &format!("{}/files", pr.url), whole, one.is_some().then_some(shown)));

    // What wasn't saved goes back to where it was written.
    let (mut review, mut verdict, mut lost) = (None, String::new(), None);
    let mut form = (q.comment.unwrap_or_default(), None);
    match unsaved {
        Some(Unsaved::Review(text, picked)) if conv.can_comment && l.issue.is_open() => (review, verdict) = (Some(text), picked),
        Some(Unsaved::Review(text, _)) => lost = Some(("Your review".into(), text)),
        Some(Unsaved::Comment(mut text, place, changed)) => {
            let spot = place_threads(state, l.source(repo), shown, std::slice::from_ref(&place)).await?.remove(&place.id);
            if changed {
                text.why += match spot {
                    Some((Spot::Shown(..), _)) if conv.can_comment => " Does it still fit? Then send it again.",
                    Some((Spot::Shown(..), _)) => "",
                    Some((Spot::Hidden, _)) => " Its line isn’t among those that are shown now.",
                    None => " Its line can’t be found in the changes as they are now.",
                };
            }
            match (spot, &diff) {
                (Some((Spot::Shown(file, hunk, line), _)), Some(diff)) if conv.can_comment => {
                    form = (diff.files[file].hunks[hunk].lines[line].anchor.clone(), Some(text));
                }
                _ => {
                    let what = format!("Your comment on line {} of {}", place.line.unwrap_or_default(), place.path.unwrap_or_default());
                    lost = Some((what, text));
                }
            }
        }
        None => {}
    }

    let mut places = state.core.thread_places(l.issue.id).await?;
    places.retain(|c| q.file.is_none() || c.path == q.file);
    let spots = place_threads(state, l.source(repo), shown, &places).await?;
    let outdated = places.len() - spots.len();
    // The first ones, and the one that's asked for.
    let at = q.at.id();
    let asked = match at {
        Some(id) => state.core.comment(l.issue.id, id).await?.map(|c| c.reply_to.unwrap_or(c.id)),
        None => None,
    };
    let mut ids: Vec<i64> = spots.iter().filter(|(_, (spot, _))| matches!(spot, Spot::Shown(..))).map(|(id, _)| *id).collect();
    ids.sort_by_key(|id| (asked != Some(*id), *id));
    ids.truncate(MAX_THREADS);
    let more = spots.len() - ids.len();
    let threads = state.core.with_replies(l.issue.id, &ids, at).await?;
    let ids: Vec<i64> = threads.iter().flat_map(|t| std::iter::once(&t.comment).chain(&t.replies)).map(|c| c.id).collect();
    let reactions = Reactions::load(state, repo, &l.issue, &ids, viewer.as_ref()).await?;
    let renderer = Renderer::new(state, repo).await?;
    let bodies = Bodies::render(state, &renderer, threads.iter().flat_map(thread_texts).collect(), at).await?;
    let can_apply = can_apply_suggestions(state, repo, &l.issue, viewer.as_ref()).await?;
    let views = Threads { repo, issue: &l.issue, viewer: viewer.as_ref(), access, can_apply, bodies: &bodies, reactions: &reactions };
    let back = if one.is_some() { "file" } else { "files" };
    let query = q.file.as_deref().map_or_else(String::new, |file| format!("{}&", file_query(file)));
    if let Some(diff) = &mut diff {
        for thread in &threads {
            let Some(&(Spot::Shown(file, hunk, line), version)) = spots.get(&thread.comment.id) else { continue };
            let mut t = views.view(thread);
            t.version = version.map(|id| id.to_string());
            t.in_diff = Some(back);
            t.query.clone_from(&query);
            for c in &mut t.comments {
                c.reactions.back = back;
            }
            diff.files[file].hunks[hunk].lines[line].threads.push(t);
        }
    }
    if let Some(diff) = &mut diff {
        diff.inline = Some(InlineCtx {
            post_url: format!("{}/comments", pr.url),
            back,
            query,
            head: head.clone(),
            base: pr.base_ref.clone(),
            can_comment: conv.can_comment,
            form_at: form.0,
            not_saved: form.1,
        });
    }
    html(FilesTab {
        repo: RepoView::new(state, repo, access, viewer.as_ref(), "pulls", "").await?,
        can_review: viewer.as_ref().is_some_and(|v| !l.issue.is_author(v)) && l.issue.is_open() && !repo.is_archived(),
        head_sha: head,
        page: Page::new(state, viewer, format!("Files changed · Pull request #{} · {}/{}", l.issue.number, repo.owner, repo.name)),
        review,
        verdict,
        lost,
        diff,
        pr,
        conv,
        outdated,
        more,
    })
}

#[derive(Deserialize)]
pub struct InlineForm {
    path: String,
    side: String,
    line: u32,
    /// The head commit the commenter saw, and the base branch.
    head: String,
    #[serde(default)]
    base: Option<String>,
    body: String,
    /// See [`tab_of`].
    #[serde(default)]
    back: String,
}

/// The version of a file that somebody commented on when `head` was the
/// newest commit, as its blob: the new one, or the one it had before.
async fn version_seen(state: &AppState, repo: &Repo, l: &Loaded, head: &str, path: &str, new: bool) -> AppResult<Option<Oid>> {
    let Ok(head) = Oid::from_str(head) else { return Ok(None) };
    let base = match (l.tips.as_ref().and_then(|tips| tips.base), l.bases.as_deref().map(Vec::as_slice)) {
        // If it was closed or merged meanwhile, where its last commits
        // branched off: older ones did there, or earlier.
        (Some(base), _) | (None, Some(&[base])) => Some(base),
        _ => None,
    };
    // Kept for a while, also if the branch was replaced.
    if !with_git(state, repo, move |g| Ok(g.has_commit(head) && base.is_none_or(|base| g.has_commit(base)))).await? {
        return Ok(None);
    }
    let source = l.source(repo);
    let bases = match base {
        Some(base) => changes::merge_bases(state, source, base, head).await?,
        None => l.bases.clone(),
    };
    let Some(bases) = bases else { return Ok(None) };
    let Some(whole) = changes::diff(state, source, &bases, head).await? else { return Ok(None) };
    let one = match whole.position(path, new) {
        Some(_) => Some(whole),
        None => match changes::file_diff(state, source, &bases, head, path, &whole).await {
            Err(AppError::NotFound) => None,
            one => one?,
        },
    };
    Ok(one.and_then(|diff| diff.files[diff.position(path, new)?].side(new)))
}

/// Adds a comment on a line of the diff.
pub async fn inline_comment(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Form(f): Form<InlineForm>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    if !issue.is_pull {
        return Err(AppError::NotFound);
    }
    let new_side = match f.side.as_str() {
        "new" => true,
        "old" => false,
        _ => return Err(AppError::BadRequest("Unknown side".into())),
    };
    let l = load_pull(&state, &repo, issue).await?;
    let one_file = f.back == "file";
    let mut place = ThreadPlace { id: 0, path: Some(f.path.clone()), side: Some(f.side), line: Some(f.line.into()), blob_id: None };
    // The page again, if it isn't saved. If that's the one with all files,
    // but it doesn't show this one's lines now, the file's own.
    let shown = |all: &CommitDiff| all.position(&f.path, new_side).is_some_and(|at| !all.files[at].collapsed);
    let refused = async |user: User, place: ThreadPlace, why: String, text: String, changed: bool| {
        let mut q = FilesQuery::default();
        if one_file || !l.diff.as_deref().is_some_and(shown) {
            q.file = match l.file(&state, &repo, &f.path).await {
                Ok(found) => found.map(|_| f.path.clone()),
                // It's no change any more.
                Err(AppError::NotFound) => None,
                Err(e) => return Err(e),
            };
        }
        files_page(&state, Some(user), (&repo, access), &l, q, Some(Unsaved::Comment(NotSaved { why, text }, place, changed))).await
    };
    let same_base = f.base.as_ref().is_none_or(|base| *base == l.pull.base_ref);
    let Some(head) = l.head.filter(|head| same_base && head.to_string() == f.head) else {
        // The old lines were those of the base branch then.
        if new_side || same_base {
            place.blob_id = version_seen(&state, &repo, &l, &f.head, &f.path, new_side).await?.map(|id| id.to_string());
        }
        let what = if same_base { "New commits were pushed" } else { "The base branch was changed" };
        let why = format!("{what} while you were writing, so this wasn’t saved.");
        return refused(user, place, why, f.body, true).await;
    };
    let one = if one_file { l.file(&state, &repo, &f.path).await? } else { None };
    let anchor = one.as_deref().or(l.diff.as_deref()).and_then(|diff| {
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
        let why = "That line isn’t part of this pull request’s changes, so this wasn’t saved.";
        return refused(user, place, why.into(), f.body, false).await;
    };
    place.blob_id = Some(blob_id.to_string());
    let anchor = InlineAnchor { path: f.path.clone(), new_side, line: i64::from(f.line), commit_id: head, blob_id, hunk };
    let tab = tab_of(if one_file { "file" } else { "files" }, Some(&anchor.path));
    match state.core.add_inline_comment(&l.issue, &user, &anchor, &f.body).await {
        Ok(id) => Ok(Redirect::to(&comment_url(&repo, &l.issue, &tab, id)).into_response()),
        Err(e) => refused(user, place, why(e)?, f.body, false).await,
    }
}

#[derive(Deserialize)]
pub struct ReplyForm {
    body: String,
    /// See [`tab_of`].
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
    let id = state.core.reply_inline(&issue, &to, &user, &f.body).await?;
    Ok(Redirect::to(&comment_url(&repo, &issue, &tab_of(&f.back, to.path.as_deref()), id)).into_response())
}

#[derive(Deserialize)]
pub struct ReviewForm {
    #[serde(default)]
    body: String,
    /// `comment`, `approve` or `request_changes`.
    verdict: String,
    /// What the reviewer saw.
    #[serde(default)]
    head: Option<String>,
    #[serde(default)]
    base: Option<String>,
}

pub async fn review(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Form(f): Form<ReviewForm>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    let seen = Seen { head: f.head.as_deref(), base: f.base.as_deref() };
    let result = match Verdict::parse(&f.verdict) {
        Some(verdict) => state.core.add_review(&issue, &user, verdict, &f.body, seen).await,
        None => state.core.add_comment(&issue, &user, &f.body).await,
    };
    match result {
        Ok(id) => Ok(Redirect::to(&comment_url(&repo, &issue, "", id)).into_response()),
        Err(e) => {
            let unsaved = Unsaved::Review(NotSaved { why: why(e)?, text: f.body }, f.verdict);
            let l = load_pull(&state, &repo, issue).await?;
            files_page(&state, Some(user), (&repo, access), &l, FilesQuery::default(), Some(unsaved)).await
        }
    }
}

/// Takes the verdict of a review back.
pub async fn dismiss_review(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number, id)): Path<(String, String, i64, i64)>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    let done = state.core.dismiss_review(&repo, &issue, &user, id).await;
    answer(&state, user, &repo, access, number, done.map(|()| issue_url(&repo, &issue))).await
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
    #[serde(default)]
    base: Option<String>,
}

impl MergeForm {
    fn seen(&self) -> Seen<'_> {
        Seen { head: self.head.as_deref(), base: self.base.as_deref() }
    }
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
    let style = keel_core::parse_style(&f.style).unwrap_or(MergeStyle::Merge);
    let done = state.core.merge_pull(&repo, &issue, &user, style, f.delete_branch.is_some(), f.seen()).await;
    answer(&state, user, &repo, access, number, done.map(|_| issue_url(&repo, &issue))).await
}

/// Deletes a closed pull request.
pub async fn delete(
    State(state): State<AppState>,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Confirmed(user, _): Confirmed<bytes::Bytes>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    let done = state.core.delete_pull(&repo, &issue, &user).await;
    let list = format!("/{}/{}/pulls?state=closed", repo.owner, repo.name);
    answer(&state, user, &repo, access, number, done.map(|()| list)).await
}

// ---------------------------------------------------------------------------
// The base branch
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "pulls/change_base.html")]
struct BasePage {
    page: Page,
    repo: RepoView,
    number: i64,
    title: String,
    url: String,
    base_ref: String,
    /// The newest branches, to choose from.
    branches: Vec<String>,
    /// What was typed, if that was refused, and why.
    typed: String,
    error: Option<String>,
}

/// The form for changing the base branch of a pull request. If that was
/// refused: what was `typed`, and why.
async fn base_page(
    state: &AppState,
    user: User,
    (repo, access): (&Repo, Access),
    issue: &Issue,
    typed: Option<(String, keel_core::Error)>,
) -> AppResult {
    let pull = state.core.pull(issue.id).await?.ok_or(AppError::NotFound)?;
    let (typed, refused) = typed.unzip();
    let st = state.clone();
    let mut branches = with_git(state, repo, move |g| {
        Ok(choices(&ref_names(&st, g)?.branches, &g.default_branch()?.unwrap_or_default()))
    })
    .await?;
    branches.retain(|b| *b != pull.base_ref && (pull.is_cross_repo(issue) || *b != pull.head_ref));
    html(BasePage {
        repo: RepoView::new(state, repo, access, Some(&user), "pulls", "").await?,
        page: Page::new(state, Some(user), format!("Change the base branch · Pull request #{} · {}/{}", issue.number, repo.owner, repo.name)),
        number: issue.number,
        title: issue.title.clone(),
        url: issue_url(repo, issue),
        base_ref: pull.base_ref,
        branches,
        typed: typed.unwrap_or_default(),
        error: refused.map(why).transpose()?,
    })
}

pub async fn base_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
) -> AppResult {
    let (repo, access, issue) = own_issue(&state, &user, &owner, &name, number).await?;
    if !issue.is_open() {
        return Ok(Redirect::to(&issue_url(&repo, &issue)).into_response());
    }
    base_page(&state, user, (&repo, access), &issue, None).await
}

#[derive(Deserialize)]
pub struct BaseForm {
    base: String,
}

pub async fn set_base(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Form(f): Form<BaseForm>,
) -> AppResult {
    let (repo, access, issue) = own_issue(&state, &user, &owner, &name, number).await?;
    match state.core.set_base(&repo, &issue, &user, f.base.trim()).await {
        Ok(()) => Ok(Redirect::to(&issue_url(&repo, &issue)).into_response()),
        Err(e) => base_page(&state, user, (&repo, access), &issue, Some((f.base, e))).await,
    }
}

// ---------------------------------------------------------------------------
// Drafts and auto-merge
// ---------------------------------------------------------------------------

async fn set_draft(state: AppState, user: User, owner: String, name: String, number: i64, draft: bool) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    let done = state.core.set_draft(&repo, &issue, &user, draft).await;
    answer(&state, user, &repo, access, number, done.map(|()| issue_url(&repo, &issue))).await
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
    let done = state.core.enable_auto_merge(&repo, &issue, &user, style, f.delete_branch.is_some(), f.seen()).await;
    answer(&state, user, &repo, access, number, done.map(|()| issue_url(&repo, &issue))).await
}

pub async fn stop_auto_merge(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    let done = state.core.disable_auto_merge(&repo, &issue, &user).await;
    answer(&state, user, &repo, access, number, done.map(|()| issue_url(&repo, &issue))).await
}

#[cfg(test)]
pub(crate) mod tests {
    use keel_core::{ImportedIssue, ImportedPull};
    use keel_git::GitRepo;

    use super::*;

    #[test]
    fn suggestions() {
        let render = |text: &str, max: usize| Some(format!("<p>{text}</p>")).filter(|html| html.len() <= max);
        let html = |body: &str| render_with_suggestions(body, Some("<old>"), 10_000, &render).unwrap();
        assert_eq!(html("A suggestion"), "<p>A suggestion</p>");
        let one = html("Faster:\n```suggestion\nnew\n```\nOr not.");
        assert!(one.starts_with("<p>Faster:</p><div class=\"suggestion\">") && one.ends_with("</div><p>Or not.</p>"), "{one}");
        assert!(one.contains("&lt;old&gt;") && one.contains("\"lc\">new</td>"), "{one}");
        // The line isn't repeated any number of times.
        let many = html(&"```suggestion\nnew\n```\n".repeat(MAX_SUGGESTIONS + 5));
        assert_eq!(many.matches("&lt;old&gt;").count(), MAX_SUGGESTIONS);
        assert_eq!(many.matches("```suggestion").count(), 5);
        // An empty line can be seen, and isn't the same as none.
        let row = |class: &str, text: &str| format!("<tr class=\"{class}\"><td class=\"lc\">{text}</td></tr>");
        for (block, rows) in [
            ("```suggestion\n```", "<tr class=\"ctx\"><td class=\"lc muted\">(delete the line)</td></tr>".to_owned()),
            ("```suggestion\n\n```", row("add", "<br>")),
            ("````suggestion\n```\n\n````", row("add", "```") + &row("add", "<br>")),
        ] {
            assert!(html(block).ends_with(&format!("{}{rows}</tbody></table></div>", row("del", "&lt;old&gt;"))), "{}", html(block));
        }
        // What only talks about one, or isn't closed, stays text.
        for text in ["```rust\n```suggestion\nx\n```", "```suggestion\nnew", "`suggestion`"] {
            assert_eq!(html(text), format!("<p>{text}</p>"));
        }
        // All of it counts towards the limit.
        let body = "Faster:\n```suggestion\nnew\n```\nOr not.";
        let whole = html(body).len();
        assert!(render_with_suggestions(body, Some("<old>"), whole, &render).is_some());
        for max in 0..whole {
            assert_eq!(render_with_suggestions(body, Some("<old>"), max, &render), None, "{max}");
        }
    }

    #[test]
    fn the_line_a_thread_is_about() {
        let entry = |hunk: Option<&str>| {
            let comment = Comment { hunk: hunk.map(str::to_owned), ..Comment::default() };
            Entry { gap: None, comment, replies: Vec::new(), earlier: None, later: None }
        };
        let line = |hunk: Option<&str>| match thread_texts(&entry(hunk)).next() {
            Some((_, Text::OnLine(_, line))) => line,
            other => panic!("{other:?}"),
        };
        assert_eq!(line(Some("@@ -1,2 +1,2 @@\n one\n+two")).as_deref(), Some("two"));
        assert_eq!(line(Some("@@ -1,2 +1,2 @@\n+two\n one")).as_deref(), Some("one"));
        assert_eq!(line(Some("@@ -1,2 +1,2 @@\n one\n-two")), None, "nothing can be suggested for a line that's gone");
        assert_eq!((line(Some("@@ -1 +1 @@")), line(Some("")), line(None)), (None, None, None));
        assert_eq!(hunk_lines("@@ -1 +1 @@\n-a\n+b\n\n c").collect::<Vec<_>>(), [("hunk", "@@ -1 +1 @@"), ("del", "a"), ("add", "b"), ("ctx", ""), ("ctx", "c")]);
    }

    #[tokio::test]
    async fn comments_follow_their_lines() {
        let files = [("a", "1\n2\n3\n4\n5\n6\n7\n8\n9\n"), ("b", "text\n"), ("c", "x\n")];
        let (state, repo, _dir) = crate::tests::scratch_state("comments", &files).await;
        let first = with_git(&state, &repo, |g| Ok(g.branch_tip("main").unwrap())).await.unwrap();
        // Commits files on main, and returns what changed since the first
        // commit: so many files and lines of it.
        let diff = async |files: &'static [(&'static str, Option<&'static str>)], max_files, max_lines| {
            with_git(&state, &repo, move |g| {
                let who = keel_git::Identity::new("Ada", "ada@example.com");
                let files: Vec<_> = files.iter().map(|(path, text)| (*path, text.map(str::as_bytes))).collect();
                let tip = match files[..] {
                    [] => g.branch_tip("main").unwrap(),
                    _ => g.commit_files("main", g.branch_tip("main"), &files, "x", &who)?,
                };
                Ok(g.diff_since(&[first], tip, max_files, max_lines)?)
            })
            .await
            .unwrap()
        };
        let seen = diff(&[("a", Some("1\ntwo\n3\n4\n5\n6\n7\n8\nnine\n")), ("b", None)], 10, 1000).await;
        let blob = |path, new| seen.files[seen.position(path, new).unwrap()].side(new).unwrap().to_string();
        let comment = |id, path: &str, side: &str, line| ThreadPlace {
            id,
            path: Some(path.into()),
            side: Some(side.into()),
            line,
            blob_id: Some(blob(if path == "b" { "b" } else { "a" }, side == "new")),
        };
        let comments = [
            comment(1, "a", "new", Some(2)),
            comment(2, "a", "old", Some(2)),
            comment(3, "a", "new", Some(3)),
            comment(4, "b", "old", Some(1)),
            comment(5, "a", "new", Some(9)),
            // Not one of the files that changed; and from elsewhere, where
            // it was outdated already.
            comment(6, "c", "new", Some(1)),
            comment(7, "a", "new", None),
        ];
        let spots = async |diff: Option<&CommitDiff>| {
            let found = place_threads(&state, Source::of(&repo), diff, &comments).await.unwrap();
            // What it's in is what the diff has.
            for (id, (_, version)) in &found {
                let c = &comments[*id as usize - 1];
                let now = diff.and_then(|d| d.files[d.position(c.path.as_deref()?, c.side.as_deref() == Some("new"))?].side(c.side.as_deref() == Some("new")));
                assert_eq!(*version, now, "{id}");
            }
            let mut spots: Vec<_> = found.into_iter().map(|(id, (spot, _))| (id, spot)).collect();
            spots.sort();
            spots
        };
        use Spot::{Hidden, Shown};
        let now = spots(Some(&seen)).await;
        assert_eq!(now, [(1, Shown(0, 0, 2)), (2, Shown(0, 0, 1)), (3, Shown(0, 0, 3)), (4, Shown(1, 0, 0)), (5, Shown(0, 0, 10))]);
        // With another line before it, and the last one changed.
        let later = diff(&[("a", Some("0\n1\ntwo\n3\n4\n5\n6\n7\n8\nneun\n"))], 10, 1000).await;
        let now = spots(Some(&later)).await;
        assert_eq!(now, [(1, Shown(0, 0, 3)), (2, Shown(0, 0, 2)), (3, Shown(0, 0, 4)), (4, Shown(1, 0, 0))]);
        // Without two of the changes: line 3 is still there, but not near
        // one, and `b` is as before.
        let later = diff(&[("a", Some("1\n2\n3\n4\n5\n6\n7\n8\nnine\n")), ("b", Some("text\n"))], 10, 1000).await;
        assert_eq!(spots(Some(&later)).await, [(3, Hidden), (5, Shown(0, 0, 4))]);
        // Where the lines aren't shown, only what's certain is outdated.
        let collapsed = diff(&[], 10, 2).await;
        assert_eq!(spots(Some(&collapsed)).await, [(2, Hidden), (3, Hidden), (5, Hidden)]);
        let named = diff(&[], 0, 1000).await;
        assert_eq!((named.files.len(), named.others.len()), (0, 1));
        assert_eq!(spots(Some(&named)).await, [(1, Hidden), (2, Hidden), (3, Hidden), (5, Hidden)]);
        assert_eq!(spots(None).await.len(), 6);
    }

    /// A pull request of ada's into `main` of `name`, which has the file
    /// `a.txt`, with `files` on the branch `topic`.
    pub(crate) async fn pull_with(site: &crate::tests::Site, name: &str, files: &[(String, String)]) -> (Repo, Issue) {
        let ada = site.user("ada").await;
        let repo = site.state.core.create_repo(&ada, name, "", false).await.unwrap();
        let files: Vec<(String, String)> = files.to_vec();
        let path = site.state.core.repo_path(&repo);
        with_git(&site.state, &repo, move |g| {
            let who = keel_git::Identity::new("Ada", "ada@example.com");
            let main = g.commit_files("main", None, &[("a.txt", Some(b"a\n"))], "first", &who)?;
            crate::tests::git(&path, &["branch", "topic", "main"], "");
            let files: Vec<_> = files.iter().map(|(path, text)| (path.as_str(), Some(text.as_bytes()))).collect();
            g.commit_files("topic", Some(main), &files, "second", &who)?;
            Ok(())
        })
        .await
        .unwrap();
        let issue = site.state.core.create_pull(&repo, &ada, "Topic", "", "main", &repo, "topic", false).await.unwrap();
        (repo, issue)
    }

    /// Archived repositories don't offer what they'd refuse, and nothing
    /// leads to what was deleted.
    #[tokio::test]
    async fn what_pages_offer() {
        let site = crate::tests::Site::start("offers", |_| ()).await;
        let core = &site.state.core;
        let (ada, bob) = (site.user("ada").await, site.user("bob").await);
        let (repo, issue) = pull_with(&site, "x", &[("b.txt".into(), "b\n".into())]).await;
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        core.add_comment(&issue, &bob, "Mine").await.unwrap();
        let board = core.create_project(keel_core::ProjectOwner::Repo(repo.id), &ada, "Plan", "", true).await.unwrap();
        let column = core.project_columns(board.id).await.unwrap()[0].id;
        core.add_issue_card(&board, column, &issue, &ada).await.unwrap();
        let mut browser = site.signed_in("bob", 0).await;
        let files = "/ada/x/pull/1/files";
        browser.get(files).await.has(&["action=\"/ada/x/pull/1/review\"", "class=\"add-comment\"", "<title>Files changed · Pull request #1 · ada/x · "]);
        browser.get("/ada/x/pull/1/commits").await.has(&["<title>Commits · Pull request #1 · ada/x · "]);
        browser.get("/ada/x/issues/1/edit").await.has(&["<title>Edit #1 · ada/x · ", "<h2>Edit #1</h2>"]);
        let page = browser.get("/ada/x/pull/1").await;
        page.has(&["/edit\">Edit</a>", "href=\"/ada/x/tree/topic\"", "href=\"/ada/x/projects/1\"><strong>Plan</strong>"]);

        core.delete_project(&board, &ada).await.unwrap();
        crate::tests::git(&core.repo_path(&repo), &["branch", "-D", "topic"], "");
        let page = browser.get("/ada/x/pull/1").await;
        page.has(&["<strong>Plan</strong>", "topic"]);
        assert!(!page.text.contains("/ada/x/tree/topic") && !page.text.contains("/ada/x/projects/1"), "{}", page.text);

        core.set_archived(repo.id, true, Some(ada.id)).await.unwrap();
        let page = browser.get(files).await;
        page.has(&["b.txt"]);
        assert!(!page.text.contains("/pull/1/review\"") && !page.text.contains("add-comment"));
        let page = browser.get("/ada/x/pull/1").await;
        page.has(&["Mine"]);
        for form in ["/edit\"", "/delete\"", "/reactions\"", "/comments\""] {
            assert!(!page.text.contains(form), "{form}");
        }
    }

    #[tokio::test]
    async fn changes_of_one_file() {
        let site = crate::tests::Site::start("one-file", |_| ()).await;
        let mut files: Vec<(String, String)> = (0..301).map(|i| (format!("f{i:03}"), format!("{i}\n"))).collect();
        files.push(("long & wide.txt".into(), (1..=11_000).map(|i| format!("line {i}\n")).collect()));
        let (repo, issue) = pull_with(&site, "large", &files).await;
        let mut ada = site.signed_in("ada", 0).await;

        let page = ada.get("/ada/large/pull/1/files").await;
        page.has(&["Showing <strong>300 of 302 changed files</strong>", "300 additions</span> and <span class=\"deletions\">0 deletions</span> in them."]);
        page.has(&["Files changed <span class=\"count\">302</span>", "Other files that changed <span class=\"count\">2</span>", "href=\"/ada/large/pull/1/files?file=f300#changes\""]);
        let one = "/ada/large/pull/1/files?file=long+%26+wide.txt";
        page.has(&[&format!("href=\"{one}#changes\">long &#38; wide.txt</a>")]);
        assert!(!page.text.contains("aren’t listed here"));

        // On its own page it's shown, and can be commented on.
        let page = ada.get(one).await;
        page.has(&["Showing <strong>1 of 302 changed files</strong>", "11,000 additions", "in it.", "<a href=\"/ada/large/pull/1/files\">Show all changes</a>"]);
        page.has(&["line 11000", "data-path=\"long &#38; wide.txt\"", "?file=long+%26+wide.txt&#38;comment=file-0-n10500#file-0-n10500"]);
        page.has(&["Files changed <span class=\"count\">302</span>"]);
        assert!(!page.text.contains("Other files that changed"));
        for missing in ["a.txt", "nothing", ""] {
            assert_eq!(ada.get(&format!("/ada/large/pull/1/files?file={missing}")).await.status, 404, "{missing}");
        }
        let page = ada.get(&format!("{one}&comment=file-0-n10500")).await;
        page.has(&["<input type=\"hidden\" name=\"line\" value=\"10500\">", "name=\"back\" value=\"file\"", "href=\"?file=long+%26+wide.txt&#38;#file-0-n10500\" data-cancel>Cancel"]);
        let head = with_git(&site.state, &repo, |g| Ok(g.branch_tip("topic").unwrap().to_string())).await.unwrap();
        let line = |back| vec![("path", "long & wide.txt"), ("side", "new"), ("line", "10500"), ("head", head.as_str()), ("body", "Why?"), ("back", back)];
        // It isn't on the page with all changes.
        ada.post("/ada/large/pull/1/comments", &line("files")).await.has(&["That line isn’t part of", "Why?</textarea>"]);
        let answer = ada.post("/ada/large/pull/1/comments", &line("file")).await;
        let id = answer.to().rsplit('-').next().unwrap().to_owned();
        assert_eq!(answer.to(), format!("{one}#comment-{id}"));
        let page = ada.get(one).await;
        page.has(&[&format!("id=\"comment-{id}\""), "name=\"back\" value=\"file\""]);
        // Answers and reactions lead back there.
        let answer = ada.post(&format!("/ada/large/pull/1/comments/{id}/reply"), &[("body", "So."), ("back", "file")]).await;
        assert!(answer.to().starts_with(&format!("{one}#comment-")), "{}", answer.to());
        let reaction = [("content", "+1"), ("comment", id.as_str()), ("back", "file")];
        assert_eq!(ada.post("/ada/large/issues/1/reactions", &reaction).await.to(), format!("{one}#comment-{id}"));
        // Elsewhere it isn't shown, but isn't outdated either.
        let page = ada.get("/ada/large/pull/1/files").await;
        page.has(&["1 more comment isn’t on this page"]);
        assert!(!page.text.contains(&format!("id=\"comment-{id}\"")) && !page.text.contains("outdated"));
        let page = ada.get("/ada/large/pull/1").await;
        page.has(&[&format!("id=\"comment-{id}\"")]);
        assert!(!page.text.contains("Outdated"));

        // The same for a commit and a comparison.
        let commit = format!("/ada/large/commit/{head}");
        for (page, compared) in [(commit.as_str(), "commit"), ("/ada/large/compare/main...topic", "branches")] {
            let answer = ada.get(page).await;
            answer.has(&["Showing <strong>300 of 302 changed files</strong>", &format!("href=\"{page}?file=f300#changes\"")]);
            let answer = ada.get(&format!("{page}?file=long+%26+wide.txt")).await;
            answer.has(&["Showing <strong>1 of 302 changed files</strong>", "line 11000", &format!("<a href=\"{page}\">Show all changes</a>")]);
            assert!(!answer.text.contains("add-comment"));
            assert_eq!(ada.get(&format!("{page}?file=a.txt")).await.status, 404, "{compared}");
        }
        // If the page with all changes doesn't show a file any more, whoever
        // was writing about it there gets the file's own.
        with_git(&site.state, &repo, |g| {
            let who = keel_git::Identity::new("Ada", "ada@example.com");
            Ok(g.commit_files("topic", g.branch_tip("topic"), &[("f000", Some(b"0\n1\n"))], "third", &who)?)
        })
        .await
        .unwrap();
        let page = ada.post("/ada/large/pull/1/comments", &line("files")).await;
        page.has(&["Showing <strong>1 of 302 changed files</strong>", "Does it still fit? Then send it again.", "data-for=\"new:10500:long &#38; wide.txt\""]);

        // An address with the number of an issue leads to that.
        site.state.core.create_issue(repo.id, &site.user("ada").await, "Two", "").await.unwrap();
        for tab in ["", "/files", "/commits"] {
            assert_eq!(ada.get(&format!("/ada/large/pull/2{tab}")).await.to(), "/ada/large/issues/2");
        }
        assert_eq!(issue.number, 1);
    }

    /// Closed pull requests that an earlier version imported: nobody recorded
    /// where they began, until somebody looks at one.
    #[tokio::test]
    async fn imported_before() {
        let site = crate::tests::Site::start("imported-before", |_| ()).await;
        let core = &site.state.core;
        let ada = site.user("ada").await;
        let repo = core.create_repo(&ada, "old", "", false).await.unwrap();
        let path = core.repo_path(&repo);
        let git = |args: &[&str]| crate::tests::git(&path, args, "");
        let g = GitRepo::open(&path).unwrap();
        let who = keel_git::Identity::new("Ada", "ada@example.com");
        let on = |branch: &str, file: &str| {
            g.commit_files(branch, g.branch_tip(branch), &[(file, Some(format!("{file}\n").as_bytes()))], file, &who).unwrap().to_string()
        };
        let first = on("main", "first.txt");
        let mut newest = Vec::new();
        for (number, branch) in [(1, "merged"), (2, "closed"), (3, "open"), (4, "lost")] {
            git(&["branch", branch, "main"]);
            on(branch, &format!("{branch}-1.txt"));
            newest.push(on(branch, &format!("{branch}-2.txt")));
            git(&["update-ref", &format!("refs/pull/{number}/head"), branch]);
        }
        on("main", "second.txt");
        let tree = git(&["merge-tree", "--write-tree", "main", "merged"]);
        let merge = git(&["commit-tree", "-m", "merge", "-p", "main", "-p", "merged", &tree]);
        git(&["update-ref", "refs/heads/main", &merge]);
        on("main", "third.txt");
        for (number, base_ref, state) in [(1, "main", "merged"), (2, "main", "closed"), (3, "master", "open"), (4, "develop", "closed"), (5, "main", "closed")] {
            let pull = ImportedIssue {
                number,
                title: "From before".into(),
                body: String::new(),
                author: "https://example.com/octo".into(),
                state: state.into(),
                created_at: 1,
                updated_at: 1,
                closed_at: Some(2),
                labels: Vec::new(),
                milestone: None,
                pull: Some(ImportedPull {
                    base_ref: base_ref.into(),
                    head_ref: "topic".into(),
                    from_fork: true,
                    head_commit: None,
                    merge_base: None,
                    base_commit: None,
                    merge_commit: (state == "merged").then(|| merge.clone()),
                    merged_at: (state == "merged").then_some(2),
                    draft: false,
                }),
            };
            assert!(core.import_issue(repo.id, &pull).await.unwrap());
        }
        let recorded = async |number: i64| {
            let issue = core.issue(repo.id, number).await.unwrap().unwrap();
            let pull = core.pull(issue.id).await.unwrap().unwrap();
            assert_eq!(whose(&repo, &issue, &pull), ada.id, "not that of accounts that are gone");
            (pull.base_commit, pull.head_commit)
        };
        assert_eq!(recorded(1).await, (None, None));

        let (mut browser, mut another) = (site.browser(), site.browser());
        for (number, branch) in [(1, "merged"), (2, "closed"), (3, "open")] {
            let words = if number == 1 { "merged 2 commits into" } else { "wants to merge 2 commits into" };
            let address = format!("/ada/old/pull/{number}");
            let (page, same) = tokio::join!(browser.get(&address), another.get(&address));
            for page in [page, same, browser.get(&address).await] {
                page.has(&[words, "Commits <span class=\"count\">2</span>", "Files changed <span class=\"count\">2</span>"]);
                assert!(!page.text.contains("can’t be shown"));
            }
            let head = newest[number as usize - 1].clone();
            assert_eq!(recorded(number).await, (Some(first.clone()), (branch != "open").then_some(head)));
            let page = browser.get(&format!("{address}/files")).await;
            page.has(&[&format!("{branch}-1.txt"), &format!("{branch}-2.txt")]);
            assert!(!page.text.contains("second.txt") && !page.text.contains("third.txt"));
        }
        // Nobody knows any more where `develop` was. That's found out once,
        // also if there's a branch of that name again.
        for tab in ["", "/commits", "/files"] {
            let page = browser.get(&format!("/ada/old/pull/4{tab}")).await;
            page.has(&["wants to merge commits into", "can’t be shown: it isn’t known which commit it branched off from.</p>"]);
            assert_eq!(page.text.matches("can’t be shown").count(), 1, "that's all it says");
            assert!(!page.text.contains("No commits."));
            git(&["branch", "-f", "develop", "main"]);
        }
        assert_eq!(recorded(4).await, (Some(String::new()), newest.pop()));
        // The commits of this one didn't come.
        browser.get("/ada/old/pull/5").await.has(&["can’t be shown: its commits are missing here"]);
        assert_eq!(recorded(5).await, (None, None));
    }

    #[tokio::test]
    async fn long_branches() {
        let site = crate::tests::Site::start("long-branches", |_| ()).await;
        let (repo, _) = pull_with(&site, "long", &[("b.txt".into(), "b\n".into())]).await;
        let mut ada = site.signed_in("ada", 0).await;
        let page = ada.get("/ada/long/pull/1/commits").await;
        page.has(&["merge 1 commit into", "Commits <span class=\"count\">1</span>"]);
        assert!(!page.text.contains("Showing the newest"));
        ada.get("/ada/long/compare/main...topic").await.has(&["<h3>1 commit</h3>"]);

        // 1,250 commits more.
        let commit = |i| format!("commit refs/heads/topic\ncommitter Ada <ada@example.com> {} +0000\ndata <<.\nnumber {i}\n.\n", 1_700_000_000 + i);
        let first = "from refs/heads/topic^0\n";
        let more: String = (1..=1250).map(|i| commit(i) + if i == 1 { first } else { "" } + &format!("M 644 inline n\ndata <<.\n{i}\n.\n\n")).collect();
        crate::tests::git(&site.state.core.repo_path(&repo), &["fast-import", "--quiet"], &more);
        let page = ada.get("/ada/long/pull/1/commits").await;
        page.has(&["merge 1,251 commits into", "Commits <span class=\"count\">1,251</span>", "Showing the newest 250 of 1,251 commits.", ">number 1001<", ">number 1250<"]);
        assert!(!page.text.contains(">number 1000<"));
        ada.get("/ada/long/compare/main...topic").await.has(&["<h3>1,251 commits</h3>", "Showing the newest 250 of them.", ">number 1250<"]);
    }

    /// What the merge box says, as text.
    fn merge_box(page: &str) -> String {
        let html = page.split("merge-box\">").nth(1).expect(page).split("id=\"comment-form").next().unwrap();
        let text: String = html.split('<').skip(1).filter_map(|tag| tag.split_once('>')).map(|(_, text)| text).collect();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[tokio::test]
    async fn whose_review_counts() {
        let site = crate::tests::Site::start("reviews", |_| ()).await;
        let core = site.state.core.clone();
        let (repo, issue) = pull_with(&site, "reviewed", &[("b.txt".into(), "b\n".into())]).await;
        for name in ["carol", "dave"] {
            core.register(name, &format!("{name}@example.com"), "password1").await.unwrap();
        }
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        core.set_collaborator(&repo, "carol", Access::Write).await.unwrap();
        let (mut ada, mut bob, mut dave) = (site.signed_in("ada", 0).await, site.signed_in("bob", 0).await, site.signed_in("dave", 0).await);
        assert!(bob.post("/ada/reviewed/pull/1/review", &[("verdict", "request_changes"), ("body", "Tests?")]).await.to().contains("#comment-"));
        assert!(dave.post("/ada/reviewed/pull/1/review", &[("verdict", "approve")]).await.to().contains("#comment-"));

        // Without a rule nothing is in the way, and a stranger's review
        // looks like one.
        let page = ada.get("/ada/reviewed/pull/1").await;
        let shown = merge_box(&page.text);
        assert!(shown.starts_with("bob requested changes Dismiss dave approved these changes no write access Dismiss This branch has no conflicts with main."), "{shown}");
        page.has(&["<li class=\"review-approved review-outsider\"><strong>dave", "<li class=\"review-changes_requested\"><strong>bob"]);
        assert_eq!(page.text.matches("· no write access").count(), 1);
        // Where reviews are required, only bob's matters.
        let rule = keel_core::BranchRule {
            id: 0,
            pattern: "main".into(),
            require_pull: true,
            required_approvals: 1,
            dismiss_stale: true,
            allow_force_push: false,
            required_checks: String::new(),
            require_signed: true,
        };
        core.save_branch_rule(repo.id, &rule).await.unwrap();
        let shown = merge_box(&ada.get("/ada/reviewed/pull/1").await.text);
        assert!(shown.contains("Merging is blocked. bob requested changes. Only verified commits are accepted."), "{shown}");

        // Dismissing it: not for everybody.
        let states = core.review_states(&repo, &issue).await.unwrap();
        let dismiss = |by: &str| format!("/ada/reviewed/pull/1/reviews/{}/dismiss", states.iter().find(|r| r.by == by).unwrap().id);
        let page = dave.get("/ada/reviewed/pull/1").await;
        page.has(&[&format!("action=\"{}\"", dismiss("dave"))]);
        assert!(!page.text.contains(&dismiss("bob")));
        dave.post(&dismiss("bob"), &[]).await.has(&["flash-error\" data-saved>Only people with write access can dismiss reviews.</p>"]);
        assert_eq!(ada.post(&dismiss("bob"), &[]).await.to(), "/ada/reviewed/pull/1");
        ada.post(&dismiss("bob"), &[]).await.has(&["flash-error\" data-saved>That review doesn’t count any more"]);
        assert_eq!(dave.post(&dismiss("dave"), &[]).await.to(), "/ada/reviewed/pull/1");
        let page = ada.get("/ada/reviewed/pull/1").await;
        page.has(&["Tests?", ">Dismissed</span>", "dismissed <strong>bob</strong>’s review", "dismissed their review", "No reviews yet"]);
        let shown = merge_box(&page.text);
        assert!(shown.starts_with("Merging is blocked. 1 approving review from people with write access required (0 so far)."), "{shown}");

        // Merged, it doesn't matter who may push now.
        let id = core.branch_rules(repo.id).await.unwrap()[0].id;
        core.save_branch_rule(repo.id, &keel_core::BranchRule { id, required_approvals: 0, require_signed: false, ..rule }).await.unwrap();
        dave.post("/ada/reviewed/pull/1/review", &[("verdict", "approve")]).await.to();
        assert_eq!(ada.post("/ada/reviewed/pull/1/merge", &[("style", "merge")]).await.to(), "/ada/reviewed/pull/1");
        let page = ada.get("/ada/reviewed/pull/1").await;
        assert!(!page.text.contains("no write access") && !page.text.contains("/dismiss\""));
        ada.post("/ada/reviewed/pull/1/draft", &[]).await.has(&["flash-error"]);
        ada.post("/ada/reviewed/pull/1/merge", &[("style", "merge")]).await.has(&["flash-error\" data-saved>This pull request is merged already."]);
    }

    #[tokio::test]
    async fn nothing_to_merge() {
        let site = crate::tests::Site::start("nothing-to-merge", |_| ()).await;
        let (repo, _) = pull_with(&site, "started-over", &[("b.txt".into(), "b\n".into())]).await;
        let path = site.state.core.repo_path(&repo);
        crate::tests::git(&path, &["update-ref", "refs/heads/topic", "main"], "");
        let mut ada = site.signed_in("ada", 0).await;
        let shown = merge_box(&ada.get("/ada/started-over/pull/1").await.text);
        assert!(shown.starts_with("There’s nothing to merge. main already contains all commits of topic."), "{shown}");
        let page = ada.post("/ada/started-over/pull/1/merge", &[("style", "merge")]).await;
        page.has(&["flash-error\" data-saved>main already contains all commits of topic, so there’s nothing to merge.</p>"]);
    }

    #[tokio::test]
    async fn commits_pushed_while_writing() {
        let site = crate::tests::Site::start("pushed-while-writing", |_| ()).await;
        let lines = |range: std::ops::RangeInclusive<i32>| range.map(|i| format!("line {i}\n")).collect::<String>();
        let (repo, issue) = pull_with(&site, "moving", &[("b.txt".into(), lines(1..=30))]).await;
        let mut bob = site.signed_in("bob", 0).await;
        let first = bob.get("/ada/moving/pull/1/files").await.field("head").to_owned();
        fn comment<'a>(line: &'a str, head: &'a str, body: &'a str) -> [(&'a str, &'a str); 6] {
            [("path", "b.txt"), ("side", "new"), ("line", line), ("head", head), ("body", body), ("back", "files")]
        }
        let post = "/ada/moving/pull/1/comments";
        // One that's too long is in its form again.
        let long = format!("{}<end>", "x".repeat(65_536));
        let page = bob.post(post, &comment("10", &first, &long)).await;
        page.has(&["<p class=\"flash flash-error\">That comment is too long.</p>", "data-for=\"new:10:b.txt\"", "x&#60;end&#62;</textarea>"]);
        assert_eq!(page.field("line"), "10");

        // Three lines come in front, and one goes.
        let changed = format!("a\nb\nc\n{}{}", lines(1..=19), lines(21..=30));
        with_git(&site.state, &repo, move |g| {
            let who = keel_git::Identity::new("Ada", "ada@example.com");
            Ok(g.commit_files("topic", g.branch_tip("topic"), &[("b.txt", Some(changed.as_bytes()))], "third", &who)?)
        })
        .await
        .unwrap();
        let page = bob.post(post, &comment("10", &first, "Is <this> right?")).await;
        page.has(&["New commits were pushed while you were writing, so this wasn’t saved. Does it still fit? Then send it again.</p>"]);
        page.has(&["data-for=\"new:13:b.txt\"", "Is &#60;this&#62; right?</textarea>"]);
        let now = page.field("head").to_owned();
        assert_ne!(now, first);
        assert!(bob.post(post, &comment("13", &now, "Is <this> right?")).await.to().starts_with("/ada/moving/pull/1/files#comment-"));
        // What it was on is gone.
        let page = bob.post(post, &comment("20", &first, "And this?")).await;
        page.has(&["so this wasn’t saved. Its line can’t be found in the changes as they are now.</p>"]);
        page.has(&["New commits were pushed", "Your comment on line 20 of b.txt <textarea rows=\"6\" readonly>\nAnd this?</textarea>"]);
        assert!(!page.text.contains("data-for="));
        // Nor was it ever there.
        let page = bob.post(post, &comment("300", &now, "Or this?")).await;
        page.has(&["That line isn’t part of this pull request’s changes, so this wasn’t saved.</p>", "Your comment on line 300 of b.txt", "Or this?</textarea>"]);

        // A review is about what was looked at, too.
        fn review<'a>(head: &'a str, body: &'a str, verdict: &'a str) -> [(&'a str, &'a str); 3] {
            [("head", head), ("body", body), ("verdict", verdict)]
        }
        let page = bob.post("/ada/moving/pull/1/review", &review(&first, "Good & short", "approve")).await;
        page.has(&["flash-error", "Good &#38; short</textarea>", "value=\"approve\" checked>"]);
        assert!(!page.text.contains("value=\"comment\" checked"));
        assert_eq!(page.field("head"), now);
        assert!(bob.post("/ada/moving/pull/1/review", &review(&now, "Good & short", "approve")).await.to().contains("#comment-"));
        let page = bob.post("/ada/moving/pull/1/review", &review(&now, " ", "comment")).await;
        page.has(&["flash-error\">Write something first.", "value=\"comment\" checked>"]);
        assert_eq!(site.state.core.timeline(issue.id, None).await.unwrap().entries.len(), 2);
        let page = site.signed_in("ada", 0).await.post("/ada/moving/pull/1/merge", &[("style", "merge"), ("head", &first)]).await;
        page.has(&["flash-error", "New commits were pushed to this pull request."]);

        // A reply has no form to go back to.
        let to = bob.post(post, &comment("13", &now, "Hm")).await.to().rsplit('-').next().unwrap().to_owned();
        let page = bob.post(&format!("/ada/moving/pull/1/comments/{to}/reply"), &[("body", &long)]).await;
        assert_eq!(page.status, 400);
        page.has(&["That comment is too long.", "to copy before you go on", "x&#60;end&#62;</textarea>"]);

        // It was closed after that push.
        site.state.core.sync_pulls(repo.id, None).await.unwrap();
        site.state.core.set_issue_open(&issue, &site.user("ada").await, false).await.unwrap();
        let page = bob.post(post, &comment("10", &first, "And now?")).await;
        page.has(&["Does it still fit? Then send it again.</p>", "data-for=\"new:13:b.txt\"", "And now?</textarea>"]);
        assert!(bob.post(post, &comment("13", page.field("head"), "And now?")).await.to().contains("#comment-"));
        let closed = site.state.core.issue(repo.id, 1).await.unwrap().unwrap();
        site.state.core.set_issue_open(&closed, &site.user("ada").await, true).await.unwrap();
        // The page that the file had is gone with its changes.
        with_git(&site.state, &repo, move |g| {
            let who = keel_git::Identity::new("Ada", "ada@example.com");
            Ok(g.commit_files("topic", g.branch_tip("topic"), &[("b.txt", None), ("c.txt", Some(b"c\n"))], "fourth", &who)?)
        })
        .await
        .unwrap();
        let mut on_its_page = comment("13", &now, "Too late?");
        on_its_page[5].1 = "file";
        let page = bob.post(post, &on_its_page).await;
        page.has(&["New commits were pushed", "Its line can’t be found", "Your comment on line 13 of b.txt", "Too late?</textarea>", "c.txt"]);
        assert_eq!(page.status, 200);

        // The line is as it was, but none near it is changed any more.
        let path = site.state.core.repo_path(&repo);
        let changed = |from: &str| lines(1..=30).replace(from, "changed").replace("line 28\n", "changed\n");
        let (long, both, one) = (lines(1..=30), changed("line 2\n"), changed("none"));
        with_git(&site.state, &repo, move |g| {
            let who = keel_git::Identity::new("Ada", "ada@example.com");
            let main = g.commit_files("main", g.branch_tip("main"), &[("b.txt", Some(long.as_bytes()))], "long", &who)?;
            crate::tests::git(&path, &["branch", "apart", "main"], "");
            Ok(g.commit_files("apart", Some(main), &[("b.txt", Some(both.as_bytes()))], "both", &who)?)
        })
        .await
        .unwrap();
        site.state.core.create_pull(&repo, &site.user("ada").await, "Apart", "", "main", &repo, "apart", false).await.unwrap();
        let head = bob.get("/ada/moving/pull/2/files").await.field("head").to_owned();
        with_git(&site.state, &repo, move |g| {
            let who = keel_git::Identity::new("Ada", "ada@example.com");
            Ok(g.commit_files("apart", g.branch_tip("apart"), &[("b.txt", Some(one.as_bytes()))], "one", &who)?)
        })
        .await
        .unwrap();
        let post = "/ada/moving/pull/2/comments";
        let page = bob.post(post, &comment("4", &head, "Here?")).await;
        page.has(&["so this wasn’t saved. Its line isn’t among those that are shown now.</p>", "Your comment on line 4 of b.txt", "Here?</textarea>"]);

        // Too much is changed to show it with the other files: it's on its own page.
        let seen = page.field("head").to_owned();
        let (path, short) = (site.state.core.repo_path(&repo), lines(1..=30));
        let changed = short.replace("line 28\n", "changed\n");
        let (much, top) = (format!("{changed}{}", lines(31..=10_100)), [format!("top\n{short}"), format!("top\n{changed}")]);
        with_git(&site.state, &repo, move |g| {
            let who = keel_git::Identity::new("Ada", "ada@example.com");
            Ok(g.commit_files("apart", g.branch_tip("apart"), &[("b.txt", Some(much.as_bytes()))], "much", &who)?)
        })
        .await
        .unwrap();
        let page = bob.post(post, &comment("28", &seen, "This one?")).await;
        page.has(&["Does it still fit? Then send it again.</p>", "data-for=\"new:28:b.txt\"", "This one?</textarea>"]);
        assert_eq!(page.field("back"), "file");

        // It started over from where main is now, with a line more, and was
        // closed: a removed line is one further down.
        with_git(&site.state, &repo, move |g| {
            let who = keel_git::Identity::new("Ada", "ada@example.com");
            let main = g.commit_files("main", g.branch_tip("main"), &[("b.txt", Some(top[0].as_bytes()))], "top", &who)?;
            crate::tests::git(&path, &["update-ref", "refs/heads/apart", "main"], "");
            Ok(g.commit_files("apart", Some(main), &[("b.txt", Some(top[1].as_bytes()))], "again", &who)?)
        })
        .await
        .unwrap();
        site.state.core.sync_pulls(repo.id, None).await.unwrap();
        let apart = site.state.core.issue(repo.id, 2).await.unwrap().unwrap();
        site.state.core.set_issue_open(&apart, &site.user("ada").await, false).await.unwrap();
        let mut removed = comment("28", &seen, "Why?");
        removed[1].1 = "old";
        let page = bob.post(post, &removed).await;
        page.has(&["Does it still fit? Then send it again.</p>", "data-for=\"old:29:b.txt\"", "Why?</textarea>"]);
    }

    /// A suggestion goes where whoever applies it saw its line.
    #[tokio::test]
    async fn suggestions_in_a_file_that_changed() {
        let site = crate::tests::Site::start("suggestions", |_| ()).await;
        let (repo, _) = pull_with(&site, "s", &[("b&c.txt".into(), "{\n1\n}\n".into())]).await;
        let (mut ada, mut bob) = (site.signed_in("ada", 0).await, site.signed_in("bob", 0).await);
        let (talk, files) = ("/ada/s/pull/1", "/ada/s/pull/1/files");
        let head = ada.get(files).await.field("head").to_owned();
        let on = [("path", "b&c.txt"), ("side", "new"), ("line", "3"), ("head", &head), ("body", "```suggestion\n};\n```"), ("back", "files")];
        let id = bob.post("/ada/s/pull/1/comments", &on).await.to().rsplit('-').next().unwrap().to_owned();
        let apply = format!("/ada/s/pull/1/comments/{id}/apply");
        let button = format!("action=\"{apply}\"");
        // Only for those who can push.
        assert!(!bob.get(files).await.text.contains(&button));
        let page = ada.get(talk).await;
        page.has(&[&button]);
        let (digest, version) = (page.field("expected").to_owned(), page.field("version").to_owned());
        assert_eq!(ada.get(files).await.field("version"), version);

        // More is written before it. In the conversation it's shown as it
        // was, so that doesn't say which line would be replaced.
        with_git(&site.state, &repo, |g| {
            let who = keel_git::Identity::new("Ada", "ada@example.com");
            Ok(g.commit_files("topic", g.branch_tip("topic"), &[("b&c.txt", Some(b"{\n0\n}\n{\n1\n}\n"))], "third", &who)?)
        })
        .await
        .unwrap();
        let link = format!("{files}?file=b%26c.txt&amp;at={id}#comment-{id}");
        let page = ada.get(talk).await;
        page.has(&["The file has changed since.", &format!("<a href=\"{link}\">See where this belongs now</a>")]);
        assert!(!page.text.contains(&button));
        let form = |version: &str| [("expected".to_owned(), digest.clone()), ("version".to_owned(), version.to_owned())];
        for old in [version.as_str(), ""] {
            let form = form(old);
            let page = ada.post(&apply, &form.each_ref().map(|(k, v)| (k.as_str(), v.as_str()))).await;
            page.has(&["flash-error\" data-saved>The file changed since you loaded the page. Look again where this belongs now.</p>"]);
        }
        let page = ada.get(&link.replace("&amp;", "&")).await;
        page.has(&[&button, &format!("id=\"comment-{id}\"")]);
        assert_ne!(page.field("version"), version);
        let form = form(page.field("version"));
        assert_eq!(ada.post(&apply, &form.each_ref().map(|(k, v)| (k.as_str(), v.as_str()))).await.to(), files);
        let now = with_git(&site.state, &repo, |g| Ok(g.blob(g.branch_tip("topic").unwrap(), "b&c.txt", 100)?.unwrap().data)).await.unwrap();
        assert_eq!(String::from_utf8(now).unwrap(), "{\n0\n}\n{\n1\n};\n");
    }

    /// Links to more of a long thread stay on the page of its file.
    #[tokio::test]
    async fn long_threads_on_one_file() {
        let site = crate::tests::Site::start("long-threads", |_| ()).await;
        let (_, issue) = pull_with(&site, "s", &[("b.txt".into(), "1\n".into())]).await;
        let mut ada = site.signed_in("ada", 0).await;
        let files = "/ada/s/pull/1/files";
        let head = ada.get(files).await.field("head").to_owned();
        let on = [("path", "b.txt"), ("side", "new"), ("line", "1"), ("head", &head), ("body", "Long"), ("back", "file")];
        let id: i64 = ada.post("/ada/s/pull/1/comments", &on).await.to().rsplit('-').next().unwrap().parse().unwrap();
        let bob = site.user("bob").await;
        let root = site.state.core.comment(issue.id, id).await.unwrap().unwrap();
        for i in 0..60 {
            site.state.core.reply_inline(&issue, &root, &bob, &format!("Reply {i}")).await.unwrap();
        }
        let gap = |page: &str| page.split("data-gap><a href=\"").nth(1).unwrap().split('"').next().unwrap().replace("&#38;", "&");
        let to = gap(&ada.get(&format!("{files}?file=b.txt")).await.text);
        assert!(to.starts_with("?file=b.txt&at="), "{to}");
        let page = ada.get(&format!("{files}{}", to.split('#').next().unwrap())).await;
        page.has(&["Showing <strong>1 changed file</strong>", &format!("id=\"{}\"", to.split('#').nth(1).unwrap())]);
        for elsewhere in [files, "/ada/s/pull/1"] {
            let to = gap(&ada.get(elsewhere).await.text);
            assert!(to.starts_with("?at="), "{elsewhere}: {to}");
        }
    }

    /// Somebody else's large merges don't keep anybody from merging.
    #[tokio::test]
    async fn merging_while_it_is_checked() {
        let site = crate::tests::Site::start("checking", |_| ()).await;
        let (repo, issue) = pull_with(&site, "busy", &[("b.txt".into(), "b\n".into())]).await;
        // One of the account's own that takes long.
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let (state, of) = (site.state.clone(), repo.clone());
        let slow = tokio::spawn(async move {
            let none = keel_git::Oid::ZERO_SHA1;
            let merge = move |_: &keel_git::GitRepo, _: &(Oid, Oid)| {
                let _ = wait.recv_timeout(std::time::Duration::from_secs(60));
                Ok(Mergeability::Unrelated)
            };
            let _ = state.comparisons.merges.get(&state, Source::of(&of), (none, none), merge).await;
        });
        let (mut ada, mut bob) = (site.signed_in("ada", 0).await, site.signed_in("bob", 0).await);
        let (page, other) = tokio::join!(ada.get("/ada/busy/pull/1"), bob.get("/ada/busy/pull/1"));
        let shown = merge_box(&page.text);
        assert!(shown.starts_with("Checking for conflicts with main. Reload the page in a moment, or go ahead: if there are conflicts, nothing is merged. "), "{shown}");
        page.has(&["action=\"/ada/busy/pull/1/merge\"", "name=\"delete_branch\" checked", ">Merge pull request</button>"]);
        assert!(merge_box(&other.text).starts_with("Checking for conflicts with main. Reload the page in a moment. Comment "), "{}", merge_box(&other.text));
        assert!(!other.text.contains("/pull/1/merge\""));
        let form = [("style", "squash"), ("head", page.field("head"))];
        assert_eq!(ada.post("/ada/busy/pull/1/merge", &form).await.to(), "/ada/busy/pull/1");
        assert_eq!(site.state.core.issue(repo.id, issue.number).await.unwrap().unwrap().state, "merged");
        drop(done);
        slow.await.unwrap();
    }

    /// What was written for a pull request that can't be opened any more is
    /// there to be copied.
    #[tokio::test]
    async fn opened_by_somebody_else() {
        let site = crate::tests::Site::start("opened-twice", |_| ()).await;
        let (repo, _) = pull_with(&site, "x", &[("b.txt".into(), "b\n".into())]).await;
        let mut ada = site.signed_in("ada", 0).await;
        let form = [("base", "main"), ("head", "topic"), ("title", "My \"title\""), ("body", "\nWhy & how")];
        let kept = ["<input value=\"My &#34;title&#34;\" readonly>", "aria-label=\"Description\" readonly>\n\nWhy &#38; how</textarea>"];
        let page = ada.post("/ada/x/pulls", &form).await;
        page.has(&["flash-error\">Pull request #1 for these branches is already open.</p>", "Pull request <a href=\"/ada/x/pull/1\">#1</a>"]);
        page.has(&kept);
        assert!(!page.text.contains("Create pull request"));
        // If there's a form to go on with, it's in there.
        ada.post("/ada/x/issues/1/comments", &[("body", ""), ("action", "close")]).await.to();
        let page = ada.post("/ada/x/pulls", &[("base", "main"), ("head", "topic"), ("title", " "), ("body", "Why & how")]).await;
        page.has(&["flash-error", "\nWhy &#38; how</textarea>", "Create pull request"]);
        assert!(!page.text.contains("What you wrote"));
        // Somebody else can also have merged it with git.
        crate::tests::git(&site.state.core.repo_path(&repo), &["update-ref", "refs/heads/topic", "main"], "");
        ada.post("/ada/x/pulls", &form).await.has(&kept);
        assert!(!ada.get("/ada/x/compare/main...topic").await.text.contains("What you wrote"));
    }

    #[tokio::test]
    async fn deleting_them() {
        let site = crate::tests::Site::start("deleting", |_| ()).await;
        let core = &site.state.core;
        let (repo, issue) = pull_with(&site, "x", &[("b.txt".into(), "b\n".into())]).await;
        core.add_comment(&issue, &site.user("bob").await, "Nice").await.unwrap();
        let (mut ada, mut bob) = (site.signed_in("ada", 0).await, site.signed_in("bob", 0).await);
        let (page, delete) = ("/ada/x/pull/1", "/ada/x/pull/1/delete");
        assert!(!ada.get(page).await.text.contains(delete), "it's open");
        // Somebody can have reopened it since the page was loaded.
        ada.post(delete, &[]).await.has(&[">Only closed pull requests can be deleted. Close it first.</p>", "Topic"]);
        ada.post("/ada/x/issues/1/comments", &[("body", ""), ("action", "close")]).await.to();
        ada.get(page).await.has(&["action=\"/ada/x/pull/1/delete\"", "href=\"/ada/x/settings#removed-commits\""]);
        assert!(!bob.get(page).await.text.contains(delete) && !site.browser().get(page).await.text.contains(delete));
        bob.post(delete, &[]).await.has(&[">Only administrators of the repository can"]);
        assert_eq!(site.browser().post(delete, &[]).await.status, 403);
        assert_eq!(ada.post(delete, &[]).await.to(), "/ada/x/pulls?state=closed");

        // Others still have links to it, or its page.
        let gone = |answer: crate::tests::Answer| {
            assert_eq!(answer.status, 410);
            answer.has(&["Deleted", "Pull request #1 was deleted."]);
            answer
        };
        for page in [page, "/ada/x/pull/1/files", "/ada/x/issues/1"] {
            gone(bob.get(page).await);
        }
        gone(bob.post("/ada/x/issues/1/comments", &[("body", "But <why>?"), ("action", "comment")]).await).has(&["But &#60;why&#62;?</textarea>"]);
        gone(ada.post(delete, &[]).await);
        assert_eq!(bob.get("/ada/x/pull/2").await.status, 404);
        // Whoever can't see the repository doesn't hear of it.
        core.change_repo(repo.id, keel_core::RepoChange { is_private: Some(true), ..Default::default() }, None).await.unwrap();
        assert_eq!(bob.get(page).await.status, 404);
    }

    /// Whoever opened one from a fork may delete it too, but not change the
    /// repository's settings.
    #[tokio::test]
    async fn deleting_ones_own() {
        let site = crate::tests::Site::start("deleting-own", |_| ()).await;
        let core = &site.state.core;
        let (repo, _) = pull_with(&site, "x", &[("b.txt".into(), "b\n".into())]).await;
        let (ada, bob) = (site.user("ada").await, site.user("bob").await);
        let fork = core.fork_repo(&repo, &bob, "x").await.unwrap();
        for branch in ["topic", "main"] {
            with_git(&site.state, &fork, move |g| {
                let who = keel_git::Identity::new("Bob", "bob@example.com");
                Ok(g.commit_files(branch, g.branch_tip(branch), &[("c.txt", Some(b"c\n"))], "third", &who)?)
            })
            .await
            .unwrap();
            let issue = core.create_pull(&repo, &bob, "Mine", "", "main", &fork, branch, false).await.unwrap();
            core.set_issue_open(&issue, &bob, false).await.unwrap();
        }
        let mut browser = site.signed_in("bob", 0).await;
        let (page, delete, settings) = ("/ada/x/pull/2", "/ada/x/pull/2/delete", "/ada/x/settings");
        let shown = browser.get(page).await;
        shown.has(&[delete, "two to four weeks later"]);
        assert!(!shown.text.contains(settings), "{}", shown.text);
        site.signed_in("ada", 0).await.get(page).await.has(&[delete, settings]);

        let issue = core.issue(repo.id, 2).await.unwrap().unwrap();
        core.add_comment(&issue, &ada, "What a pity").await.unwrap();
        assert!(!browser.get(page).await.text.contains(delete));
        browser.post(delete, &[]).await.has(&["as long as nobody else has written in it.</p>", "What a pity"]);
        let (_, token) = core.create_token(bob.id, "t", true, false, false, None).await.unwrap();
        for (number, status) in [(1, 403), (2, 422), (3, 204)] {
            let path = format!("/repos/ada/x/pulls/{number}");
            let answer = browser.api(axum::http::Method::DELETE, &path, &token, &serde_json::Value::Null).await;
            assert_eq!(answer.status, status, "{}", answer.text);
        }
    }

    #[tokio::test]
    async fn comments_that_are_refused() {
        let site = crate::tests::Site::start("refused-comments", |_| ()).await;
        let core = &site.state.core;
        let (repo, _) = pull_with(&site, "talk", &[("b.txt".into(), "b\n".into())]).await;
        let mut ada = site.signed_in("ada", 0).await;
        let post = "/ada/talk/issues/1/comments";
        let long = format!("{}<end>", "x".repeat(65_536));
        let page = ada.post(post, &[("body", &long), ("action", "close")]).await;
        page.has(&["That comment is too long.", "x&#60;end&#62;</textarea>", "Topic"]);
        assert!(core.issue(repo.id, 1).await.unwrap().unwrap().is_open(), "nor was it closed");

        // In an archived repository there's no form.
        let change = keel_core::RepoChange { archived: Some(true), ..Default::default() };
        core.change_repo(repo.id, change, None).await.unwrap();
        let page = ada.post(post, &[("body", "Too <late>"), ("action", "comment")]).await;
        page.has(&["Archived repository; closed to new comments.", "Too &#60;late&#62;</textarea>"]);
    }

    /// The base branch can be changed on a page of its own, and what was
    /// begun before is only sent for the one it was about.
    #[tokio::test]
    async fn changing_the_base() {
        let site = crate::tests::Site::start("another-base", |_| ()).await;
        let core = &site.state.core;
        let lines = |range: std::ops::RangeInclusive<i32>| range.map(|i| format!("line {i}\n")).collect::<String>();
        let (repo, issue) = pull_with(&site, "x", &[("b.txt".into(), lines(1..=9)), ("a.txt".into(), "b\n".into())]).await;
        crate::tests::git(&core.repo_path(&repo), &["branch", "next", "main"], "");
        crate::tests::git(&core.repo_path(&repo), &["branch", "all", "topic"], "");
        with_git(&site.state, &repo, |g| {
            let who = keel_git::Identity::new("Ada", "ada@example.com");
            Ok(g.commit_files("next", g.branch_tip("next"), &[("c.txt", Some(b"next\n"))], "third", &who)?)
        })
        .await
        .unwrap();
        let (mut ada, mut bob) = (site.signed_in("ada", 0).await, site.signed_in("bob", 0).await);
        let (talk, files, form) = ("/ada/x/pull/1", "/ada/x/pull/1/files", "/ada/x/pull/1/base");
        let link = "<a class=\"small\" href=\"/ada/x/pull/1/base\">Change base branch</a>";
        for page in [talk, files, "/ada/x/pull/1/commits"] {
            ada.get(page).await.has(&[link]);
            assert!(!bob.get(page).await.text.contains(link));
        }
        // Each form says which one was seen: the one for merging, those for
        // comments on lines (with and without JavaScript), and the review's.
        let says = |page: &crate::tests::Answer, base: &str| page.text.matches(&format!("name=\"base\" value=\"{base}\"")).count();
        assert_eq!(says(&ada.get(talk).await, "main"), 1);
        assert_eq!(says(&bob.get(files).await, "main"), 2);
        assert_eq!((bob.get(form).await.status, bob.post(form, &[("base", "next")]).await.status), (403, 403));
        let page = ada.get(form).await;
        page.has(&["<h2>Change the base branch</h2>", "is to be merged into <span class=\"branch\">main</span>", "<option value=\"next\">", "<option value=\"all\">"]);
        assert!(!page.text.contains("<option value=\"main\">") && !page.text.contains("<option value=\"topic\">"), "{}", page.text);
        for (to, why) in [("all", "all already contains all commits of topic."), ("<gone>", "That branch doesn’t exist."), ("topic", "own branch")] {
            let page = ada.post(form, &[("base", to)]).await;
            page.has(&["flash-error", why]);
            assert_eq!(page.field("base"), to.replace('<', "&#60;").replace('>', "&#62;"));
        }
        let head = bob.get(files).await.field("head").to_owned();
        assert_eq!(ada.post(form, &[("base", " next ")]).await.to(), talk);
        ada.get(talk).await.has(&["changed the base branch from <span class=\"branch\">main</span> to <span class=\"branch\">next</span>", "name=\"base\" value=\"next\""]);

        // What was begun before.
        let page = ada.post("/ada/x/pull/1/merge", &[("style", "merge"), ("head", &head), ("base", "main")]).await;
        page.has(&["flash-error", "The base branch was changed to next since you loaded this pull request."]);
        let page = ada.post("/ada/x/pull/1/auto-merge", &[("style", "merge"), ("head", &head), ("base", "main")]).await;
        page.has(&["flash-error", "The base branch was changed to next since you loaded this pull request."]);
        let page = bob.post("/ada/x/pull/1/review", &[("verdict", "approve"), ("body", "Good"), ("head", &head), ("base", "main")]).await;
        page.has(&["flash-error", "The base branch was changed to next since", "Good</textarea>", "value=\"approve\" checked", "name=\"base\" value=\"next\""]);
        fn comment<'a>(path: &'a str, side: &'a str, line: &'a str, head: &'a str, base: &'a str) -> [(&'a str, &'a str); 7] {
            [("path", path), ("side", side), ("line", line), ("head", head), ("base", base), ("body", "Is this right?"), ("back", "files")]
        }
        let post = "/ada/x/pull/1/comments";
        let page = bob.post(post, &comment("b.txt", "new", "3", &head, "main")).await;
        page.has(&["The base branch was changed while you were writing", "data-for=\"new:3:b.txt\"", "Is this right?</textarea>"]);
        assert_eq!(says(&page, "next"), 3);
        let page = bob.post(post, &comment("a.txt", "old", "1", &head, "main")).await;
        page.has(&["The base branch was changed", "Your comment on line 1 of a.txt <textarea rows=\"6\" readonly>\nIs this right?</textarea>"]);
        assert!(bob.post(post, &comment("b.txt", "new", "3", &head, "next")).await.to().contains("#comment-"));

        // Without its base branch, the page says what can be done.
        crate::tests::git(&core.repo_path(&repo), &["branch", "-D", "next"], "");
        ada.get(talk).await.has(&["The <span class=\"branch\">next</span> branch no longer exists.", "<a href=\"/ada/x/pull/1/base\">Change the base branch</a>"]);
        let page = bob.get(talk).await;
        assert!(page.text.contains("no longer exists") && !page.text.contains("/pull/1/base"));
        assert_eq!(ada.post(form, &[("base", "main")]).await.to(), talk);
        // A closed one keeps its own.
        let issue = core.issue(repo.id, issue.number).await.unwrap().unwrap();
        core.set_issue_open(&issue, &site.user("ada").await, false).await.unwrap();
        assert!(!ada.get(talk).await.text.contains(link));
        assert_eq!(ada.get(form).await.to(), talk);
        ada.post(form, &[("base", "all")]).await.has(&["This pull request is not open."]);
    }

    /// Names of branches can look like markup, and a fork's can be called
    /// like one here.
    #[tokio::test]
    async fn branches_with_odd_names() {
        let site = crate::tests::Site::start("odd-branches", |_| ()).await;
        let core = &site.state.core;
        let (odd, escaped) = ("a\"><odd>", "a&#34;&#62;&#60;odd&#62;");
        let (repo, _) = pull_with(&site, "x", &[("b.txt".into(), "b\n".into())]).await;
        let bob = site.user("bob").await;
        let fork = core.fork_repo(&repo, &bob, "x").await.unwrap();
        crate::tests::git(&core.repo_path(&repo), &["branch", odd, "main"], "");
        crate::tests::git(&core.repo_path(&fork), &["branch", odd, "topic"], "");
        let issue = core.create_pull(&repo, &bob, "One", "", "main", &fork, odd, false).await.unwrap();
        core.edit_issue(&issue, &bob, Some("An <odd> one"), None, None).await.unwrap();
        // `~` stands for the name.
        let shows = |page: crate::tests::Answer, parts: &[&str]| {
            assert!(!page.text.contains("<odd>"), "{}", page.text);
            parts.iter().for_each(|part| page.has(&[&part.replace('~', escaped)]));
            page
        };
        let mut ada = site.signed_in("ada", 0).await;
        let (talk, files, form) = ("/ada/x/pull/2", "/ada/x/pull/2/files", "/ada/x/pull/2/base");
        shows(ada.get(form).await, &["An &#60;odd&#62; one</a>", "<option value=\"~\">"]);
        shows(ada.post(form, &[("base", "topic")]).await, &["flash-error\">topic already contains all commits of ~."]);
        assert_eq!(ada.post(form, &[("base", odd)]).await.to(), talk);
        shows(ada.get(form).await, &["into <span class=\"branch\">~</span>"]);
        shows(ada.get(talk).await, &["to <span class=\"branch\">~</span>", "name=\"base\" value=\"~\""]);
        let head = shows(ada.get(files).await, &[]).field("head").to_owned();
        let old = [("path", "b.txt"), ("side", "new"), ("line", "1"), ("head", &head), ("base", "main"), ("body", "Hm"), ("back", "files")];
        let page = shows(ada.post("/ada/x/pull/2/comments", &old).await, &[]);
        assert_eq!(page.text.matches(&format!("name=\"base\" value=\"{escaped}\"")).count(), 3);
        // Without the one, and without both.
        crate::tests::git(&core.repo_path(&repo), &["branch", "-D", odd], "");
        shows(ada.get(talk).await, &["The <span class=\"branch\">~</span> branch no longer exists."]);
        crate::tests::git(&core.repo_path(&fork), &["branch", "-D", odd], "");
        shows(ada.get(talk).await, &["The <span class=\"branch\">bob:~</span> branch no longer exists."]);
        crate::tests::git(&core.repo_path(&fork), &["branch", odd, "topic"], "");
        assert_eq!(ada.post(form, &[("base", "main")]).await.to(), talk);
        shows(ada.get(talk).await, &["from <span class=\"branch\">~</span> to <span class=\"branch\">main</span>"]);
    }
}
