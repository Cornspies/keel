//! Issue pages. The list, the timeline and the comment handlers are shared
//! with pull requests, which are issues with extra data.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::response::{IntoResponse, Redirect};
use keel_core::{
    Access, Comment, Edited, Error, Gap, Issue, IssueFilter, Label, MAX_ASSIGNEES, MAX_ISSUE_LABELS, ProjectOwner, ReactionGroup, Repo,
    ReviewState, User,
};
use serde::Deserialize;

use crate::error::{AppResult, html, why};
use crate::extract::{Path, Query};
use crate::labels::LabelView;
use crate::milestones::milestone_url;
use crate::pulls::{Shown, ThreadView, Threads, tab_of, thread_texts};
use crate::render::{datetime, relative_time};
use crate::repo::{RepoView, encode_path, load, with_git};
use crate::session::{SignedIn, Viewer};
use crate::texts::{Renderer, Text};
use crate::unsaved::{Editing, Written};
use crate::{AppError, AppState, Page};

const PER_PAGE: i64 = 50;

// ---------------------------------------------------------------------------
// Shared view models
// ---------------------------------------------------------------------------

pub(crate) struct IssueRow {
    pub number: i64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub author: String,
    pub opened: String,
    pub opened_full: String,
    pub comments: i64,
    pub labels: Vec<LabelView>,
    pub assignees: Vec<String>,
    /// Open pull requests: the status badge of the head commit (HTML).
    pub status: String,
    /// `owner/name`, in lists across repositories.
    pub repo: String,
}

impl IssueRow {
    pub(crate) fn new(repo: &Repo, i: &Issue, labels: &mut HashMap<i64, Vec<Label>>, assignees: &mut HashMap<i64, Vec<String>>) -> Self {
        Self {
            labels: labels
                .remove(&i.id)
                .unwrap_or_default()
                .iter()
                .map(|l| LabelView::new(repo, l, i.is_pull))
                .collect(),
            assignees: assignees.remove(&i.id).unwrap_or_default(),
            url: issue_url(repo, i),
            number: i.number,
            title: i.title.clone(),
            // Only shown as the icon.
            state: if i.is_draft && i.is_open() { "draft".into() } else { i.state.clone() },
            author: person(&i.author, &i.original_author).name,
            opened: relative_time(i.created_at),
            opened_full: datetime(i.created_at),
            comments: i.comment_count,
            status: String::new(),
            repo: String::new(),
        }
    }
}

/// Who wrote something: someone with an account here, someone whose words
/// were imported (no account here; their profile where it came from), or a
/// deleted account ("ghost").
pub(crate) struct Person {
    /// `name@host` for someone elsewhere: accounts here can have the same
    /// name.
    pub name: String,
    pub url: String,
    pub avatar: String,
    pub elsewhere: bool,
}

pub(crate) fn person(author: &Option<String>, original: &Option<String>) -> Person {
    let here = |name: &str| Person { url: format!("/{name}"), avatar: format!("/avatars/{name}"), name: name.into(), elsewhere: false };
    match (author, original) {
        (Some(name), _) => here(name),
        (None, Some(profile)) => {
            let name = profile.trim_end_matches('/').rsplit('/').next().unwrap_or("ghost");
            let host = profile.split("://").nth(1).and_then(|r| r.split('/').next()).unwrap_or_default();
            let name = format!("{name}@{host}");
            // The picture is a pattern for that name.
            Person { avatar: format!("/avatars/{}", encode_path(&name)), name, url: profile.clone(), elsewhere: true }
        }
        (None, None) => here("ghost"),
    }
}

/// That a text was changed after it was written.
pub(crate) struct EditedView {
    /// Who that was, if it wasn't its author.
    pub by: Option<Person>,
    pub when: String,
}

impl EditedView {
    /// The last time was `at`.
    pub(crate) fn new(edited: Edited<'_>, at: i64) -> Option<Self> {
        let by = match edited {
            Edited::No => return None,
            Edited::Yes => None,
            Edited::By(name) => Some(person(&name.map(str::to_owned), &None)),
        };
        Some(Self { by, when: datetime(at) })
    }
}

/// Why something that somebody did to an issue or a pull request couldn't be
/// done, for its page.
pub(crate) enum Problem {
    Other(String),
    /// A comment wasn't saved. Its text goes back into the form.
    Comment(NotSaved),
}

/// What somebody wrote that couldn't be saved, and why.
pub(crate) struct NotSaved {
    pub why: String,
    pub text: String,
}

pub(crate) fn issue_url(repo: &Repo, issue: &Issue) -> String {
    let kind = if issue.is_pull { "pull" } else { "issues" };
    format!("/{}/{}/{kind}/{}", repo.owner, repo.name, issue.number)
}

/// The author of a deleted comment, by what [`Comment::deleted`] says.
fn whose(author: String) -> Person {
    match author.as_str() {
        "" => person(&None, &None),
        _ if author.contains("://") => person(&None, &Some(author)),
        _ => person(&Some(author), &None),
    }
}

/// The address of a comment, on the page of the issue or on its `tab`. If
/// there are many, only the one that's asked for is shown for sure.
pub(crate) fn comment_url(repo: &Repo, issue: &Issue, tab: &str, id: i64) -> String {
    let and = if tab.contains('?') { '&' } else { '?' };
    let at = if issue.comment_count >= 50 { format!("{and}at={id}") } else { String::new() };
    format!("{}{tab}{at}#comment-{id}", issue_url(repo, issue))
}

/// Which comment of a long conversation is wanted: it's shown with those
/// around it.
#[derive(Default, Deserialize)]
pub struct AtQuery {
    at: Option<String>,
}

impl AtQuery {
    /// Anything but a number is ignored.
    pub(crate) fn id(&self) -> Option<i64> {
        self.at.as_deref()?.parse().ok()
    }
}

/// The texts on a page, as HTML, by the comments they belong to (0: the
/// description).
pub(crate) struct Bodies(HashMap<i64, Option<Arc<str>>>);

impl Bodies {
    /// Renders them, first the comment that's asked for, if there's one,
    /// then in the order given. When the page is long enough, the rest is
    /// left out.
    pub(crate) async fn render(state: &AppState, renderer: &Renderer, mut texts: Vec<(i64, Text)>, at: Option<i64>) -> AppResult<Self> {
        texts.sort_by_key(|(id, _)| at != Some(*id));
        let ids: Vec<i64> = texts.iter().map(|(id, _)| *id).collect();
        Ok(Self(ids.into_iter().zip(renderer.all(state, texts).await?).collect()))
    }

    pub(crate) fn of(&self, id: i64) -> Body {
        Body(self.0.get(&id).cloned())
    }
}

/// The text of a comment on a page: nothing if it has none, and otherwise
/// its HTML, unless that's left out.
#[derive(Default)]
pub(crate) struct Body(Option<Option<Arc<str>>>);

impl Body {
    pub(crate) const LEFT_OUT: Self = Self(Some(None));

    pub(crate) fn html(&self) -> Option<&str> {
        self.0.as_ref()?.as_deref()
    }

    pub(crate) fn is_left_out(&self) -> bool {
        matches!(self.0, Some(None))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_none()
    }
}

/// Reactions to the description or a comment, and how to add more.
pub(crate) struct ReactionsView {
    /// Element id, so a script can swap in the updated reactions.
    pub id: String,
    pub url: String,
    /// The comment reacted to; `None` for the description.
    pub comment: Option<i64>,
    pub groups: Vec<ReactionGroup>,
    /// Signed in (and so able to read the repository).
    pub can_react: bool,
    pub choices: &'static [(&'static str, &'static str)],
    /// Where to go back to: `files` for the files tab of a pull request.
    pub back: &'static str,
}

/// Reactions of an issue and its comments, by comment (`None`: the
/// issue), for building [`ReactionsView`]s.
pub(crate) struct Reactions {
    url: String,
    groups: HashMap<Option<i64>, Vec<ReactionGroup>>,
    can_react: bool,
}

impl Reactions {
    /// Those to the issue itself and to `comments`.
    pub(crate) async fn load(state: &AppState, repo: &Repo, issue: &Issue, comments: &[i64], viewer: Option<&User>) -> AppResult<Self> {
        Ok(Self {
            url: format!("/{}/{}/issues/{}/reactions", repo.owner, repo.name, issue.number),
            groups: state.core.reaction_groups(issue.id, comments, viewer.map(|v| v.id)).await?,
            can_react: viewer.is_some() && !repo.is_archived(),
        })
    }

    pub(crate) fn view(&self, comment: Option<i64>) -> ReactionsView {
        ReactionsView {
            id: match comment {
                Some(id) => format!("reactions-{id}"),
                None => "reactions-description".into(),
            },
            url: self.url.clone(),
            comment,
            groups: self.groups.get(&comment).cloned().unwrap_or_default(),
            can_react: self.can_react,
            choices: &keel_core::REACTIONS,
            back: "",
        }
    }
}

/// One entry of the conversation: the description, a comment, a review,
/// a thread of inline comments or an event.
pub(crate) struct TimelineItem {
    /// What isn't shown right before it.
    pub gap: Option<Gap>,
    /// The one that was asked for.
    pub here: bool,
    pub id: i64,
    /// `description` or a comment kind (see [`Comment`]).
    pub kind: String,
    pub author: Person,
    pub when: String,
    pub when_full: String,
    /// For comments and reviews.
    pub body: Body,
    pub edited: Option<EditedView>,
    pub can_edit: bool,
    pub edit_url: String,
    pub delete_url: Option<String>,
    /// For `inline`: the thread this comment starts.
    pub thread: Option<ThreadView>,
    /// For `labeled`/`unlabeled`: the label (gray if since deleted).
    pub label: Option<LabelView>,
    /// For `assigned`/`unassigned`, `review_requested`/`review_request_removed`:
    /// who; for `milestoned`/`demilestoned`: the milestone.
    pub target: String,
    /// For milestone events: the milestone's issues; for board events, the
    /// board.
    pub target_url: String,
    /// For board events: the column, and the one it moved from.
    pub column: String,
    pub from_column: String,
    /// For `renamed` and `base_changed`: the title or branch before, and the
    /// one after.
    pub from_to: Option<(String, String)>,
    /// For `comment_deleted`: whose comments, and how many.
    pub deleted: Option<(Person, i64)>,
    /// For reviews and new commits: the short id of the commit, and its page.
    pub commit: Option<(String, String)>,
    /// For reviews: there are newer commits since.
    pub outdated: bool,
    /// For reviews: somebody took the verdict back, or it was about another
    /// base branch.
    pub dismissed: bool,
    /// For reviews of open pull requests: it's not from somebody whose
    /// verdict counts.
    pub outsider: bool,
    /// For events: who it was isn't known, or it was keel itself.
    pub by_nobody: bool,
    pub reactions: ReactionsView,
}

/// Someone asked to review a pull request, or who reviewed it.
pub(crate) struct ReviewerView {
    pub name: String,
    /// `requested`, `approved` or `changes_requested`.
    pub state: &'static str,
    /// There are newer commits since.
    pub outdated: bool,
    /// They can't push here, so their verdict doesn't count. That's only
    /// said while the pull request is open: afterwards it doesn't matter,
    /// and it may have been different then.
    pub outsider: bool,
    /// Takes their verdict back, if the viewer may do that.
    pub dismiss_url: Option<String>,
}

/// Everything the conversation partial (`issues/conversation.html`) needs.
pub(crate) struct Conversation {
    pub number: i64,
    pub title: String,
    pub state: String,
    /// An open pull request that is still a draft.
    pub draft: bool,
    pub author: Person,
    pub opened: String,
    pub comment_count: i64,
    pub timeline: Vec<TimelineItem>,
    /// What isn't shown after the last entry.
    pub gap: Option<Gap>,
    /// Signed in with read access.
    pub can_comment: bool,
    pub not_saved: Option<NotSaved>,
    /// Open boards it's on: title, column and URL.
    pub projects: Vec<(String, String, String)>,
    /// Boards it could be added to: the form value (`12`, or `org:12` for
    /// the organization's), and the name.
    pub project_choices: Vec<(String, String)>,
    /// The repository is archived, so nobody can comment.
    pub archived: bool,
    /// Author or a writer.
    pub can_close: bool,
    /// The same, but not the author if somebody else closed their pull
    /// request.
    pub can_reopen: bool,
    pub can_edit: bool,
    pub is_pull: bool,
    pub base_url: String,
    pub labels: Vec<LabelView>,
    pub assignees: Vec<String>,
    /// May set labels and assignees (write access).
    pub can_triage: bool,
    pub label_choices: Vec<(LabelView, bool)>,
    pub assignee_choices: Vec<(i64, String, bool)>,
    /// Whether the viewer gets notified, and why (signed in only).
    pub subscription: Option<keel_core::Subscription>,
    /// Pull requests: each reviewer's latest verdict.
    pub reviews: Vec<ReviewerView>,
    /// Pull requests: requested reviewers and those who reviewed.
    pub reviewers: Vec<ReviewerView>,
    /// May ask people to review (writers and the author).
    pub can_request_review: bool,
    pub reviewer_choices: Vec<(i64, String, bool)>,
    /// The milestone: (title, url).
    pub milestone: Option<(String, String)>,
    pub milestone_choices: Vec<(i64, String, bool)>,
}

impl Conversation {
    /// Takes the text of a comment that couldn't be saved; what else there
    /// is to say goes to the top of the page.
    pub(crate) fn say(&mut self, problem: Option<Problem>) -> Option<String> {
        match problem? {
            Problem::Other(why) => Some(why),
            Problem::Comment(comment) => {
                self.not_saved = Some(comment);
                None
            }
        }
    }
}

/// Builds the conversation of an issue or pull request for `viewer`: if
/// it's long, the part around `at`. For a pull request, `shown` says which
/// comments and reviews are outdated.
pub(crate) async fn conversation(
    state: &AppState,
    repo: &Repo,
    access: Access,
    issue: &Issue,
    viewer: Option<&User>,
    at: Option<i64>,
    shown: Option<&Shown>,
) -> AppResult<Conversation> {
    let base_url = format!("/{}/{}/issues/{}", repo.owner, repo.name, issue.number);
    let subscription = match viewer {
        Some(v) => {
            if state.core.mark_issue_read(v.id, issue.id).await? {
                state.refresh_unread(v.id).await?;
            }
            Some(state.core.subscription(v, issue).await?)
        }
        None => None,
    };
    let writer = access >= Access::Write;
    // Archived repositories are read-only for authors too.
    let is_author = !repo.is_archived() && viewer.is_some_and(|v| issue.is_author(v));

    let part = state.core.timeline(issue.id, at).await?;
    let ids: Vec<i64> = part.entries.iter().flat_map(|e| std::iter::once(&e.comment).chain(&e.replies)).map(|c| c.id).collect();
    let reactions = Reactions::load(state, repo, issue, &ids, viewer).await?;
    // Like a description, and unlike an event, whose body says what
    // happened.
    let has_text = |c: &Comment| matches!(c.kind.as_str(), "comment" | "approved" | "changes_requested") && !c.body.is_empty();
    let mut texts: Vec<(i64, Text)> = Vec::new();
    for e in &part.entries {
        if e.comment.kind == "inline" {
            texts.extend(thread_texts(e));
        } else if has_text(&e.comment) {
            texts.push((e.comment.id, Text::Simple(e.comment.body.clone())));
        }
    }
    if at.is_none() {
        // The newest are the last to be left out.
        texts.reverse();
    }
    if !issue.body.trim().is_empty() {
        texts.insert(0, (0, Text::Simple(issue.body.clone())));
    }
    let bodies = Bodies::render(state, &Renderer::new(state, repo).await?, texts, at).await?;

    let all_labels = state.core.labels(repo.id).await?;
    let label_view = |name: &str| match all_labels.iter().find(|l| l.name == name) {
        Some(l) => LabelView::new(repo, l, issue.is_pull),
        None => LabelView {
            id: 0,
            name: name.to_owned(),
            color: "gray".into(),
            description: String::new(),
            url: crate::labels::label_url(repo, name, issue.is_pull),
        },
    };

    let mut timeline = vec![TimelineItem {
        gap: None,
        here: false,
        id: 0,
        kind: "description".into(),
        author: person(&issue.author, &issue.original_author),
        when: relative_time(issue.created_at),
        when_full: datetime(issue.created_at),
        body: bodies.of(0),
        edited: EditedView::new(issue.edited(), issue.edited_at.unwrap_or_default()),
        can_edit: is_author || writer,
        edit_url: format!("{base_url}/edit"),
        delete_url: None,
        thread: None,
        label: None,
        target: String::new(),
        target_url: String::new(),
        column: String::new(),
        from_column: String::new(),
        from_to: None,
        deleted: None,
        commit: None,
        outdated: false,
        dismissed: false,
        outsider: false,
        by_nobody: false,
        reactions: reactions.view(None),
    }];
    // The organization's boards are for its members.
    let org = state.core.user_by_id(repo.owner_id).await?.filter(keel_core::User::is_org);
    let org_boards = match &org {
        Some(org) => state.core.org_board_access(org, viewer).await?,
        None => Access::None,
    };
    // Those that are still there: entries stay when a board is deleted.
    let (mut boards, mut boards_of_org) = (HashSet::new(), HashSet::new());
    if part.entries.iter().any(|e| e.comment.kind.ends_with("_project")) {
        boards = state.core.project_numbers(ProjectOwner::Repo(repo.id)).await?;
        if let Some(org) = org.as_ref().filter(|_| org_boards >= Access::Read) {
            boards_of_org = state.core.project_numbers(ProjectOwner::Org(org.id)).await?;
        }
    }
    let reviews = shown.map_or(&[][..], |s| &s.reviews);
    let outsider = |name: &str| issue.is_open() && reviews.iter().any(|r| r.by == name && !r.counts);
    // Whether there are newer commits than one that was reviewed.
    let outdated = |commit: Option<&String>| {
        let newest = shown.and_then(|s| s.head.as_ref());
        newest.is_some() && commit.is_some() && commit != newest
    };
    let can_apply = crate::pulls::can_apply_suggestions(state, repo, issue, viewer).await?;
    let threads = Threads { repo, issue, viewer, access, can_apply, bodies: &bodies, reactions: &reactions };
    // Isn't lost with an entry that's skipped.
    let mut gap = None;
    for e in part.entries {
        gap = gap.or(e.gap);
        let thread = (e.comment.kind == "inline").then(|| {
            let mut thread = threads.view(&e);
            let spot = shown.and_then(|s| s.spots.get(&thread.id));
            thread.outdated = shown.is_some() && spot.is_none();
            // It's shown as it was when somebody commented on it.
            thread.version = spot.and_then(|(_, now)| *now).map(|now| now.to_string()).filter(|now| e.comment.blob_id.as_ref() == Some(now));
            thread
        });
        let c = e.comment;
        let board = matches!(c.kind.as_str(), "added_to_project" | "moved_columns_in_project" | "removed_from_project")
            .then(|| serde_json::from_str::<serde_json::Value>(&c.body).unwrap_or_default());
        let board_org = board.as_ref().and_then(|b| b["org"].as_str().map(str::to_owned));
        // (Those of an organization that had the repository before were kept.)
        let its_org = |name: &String| org.as_ref().is_some_and(|org| org.username == *name) && org_boards >= Access::Read;
        if board_org.as_ref().is_some_and(|name| !its_org(name)) {
            continue;
        }
        let mine = !repo.is_archived() && viewer.is_some_and(|v| c.author_id == Some(v.id));
        let editable = c.is_editable() && (mine || writer);
        let text = |key: &str| board.as_ref().and_then(|b| b[key].as_str()).unwrap_or_default().to_owned();
        let board_url = board.as_ref().and_then(|b| {
            let number = b["number"].as_i64().unwrap_or_default();
            match &board_org {
                Some(org) => boards_of_org.contains(&number).then(|| format!("/org/{org}/projects/{number}")),
                None => boards.contains(&number).then(|| format!("/{}/{}/projects/{number}", repo.owner, repo.name)),
            }
        });
        let review = matches!(c.kind.as_str(), "approved" | "changes_requested");
        timeline.push(TimelineItem {
            gap: gap.take(),
            here: at == Some(c.id),
            id: c.id,
            commit: c
                .commit_id
                .as_ref()
                .filter(|_| review || matches!(c.kind.as_str(), "pushed" | "force_pushed"))
                .map(|id| (id.chars().take(10).collect(), format!("/{}/{}/commit/{id}", repo.owner, repo.name))),
            outdated: review && outdated(c.commit_id.as_ref()),
            dismissed: c.dismissed_at.is_some(),
            outsider: review && c.author.as_deref().is_some_and(outsider),
            by_nobody: c.author.is_none() && c.original_author.is_none(),
            author: person(&c.author, &c.original_author),
            when: relative_time(c.created_at),
            when_full: datetime(c.created_at),
            body: if c.text_left_out { Body::LEFT_OUT } else { bodies.of(c.id) },
            edited: EditedView::new(c.edited(), c.updated_at),
            can_edit: editable,
            edit_url: format!("{base_url}/comments/{}/edit", c.id),
            delete_url: editable.then(|| format!("{base_url}/comments/{}/delete", c.id)),
            thread,
            label: matches!(c.kind.as_str(), "labeled" | "unlabeled").then(|| label_view(&c.body)),
            target_url: if matches!(c.kind.as_str(), "milestoned" | "demilestoned") {
                milestone_url(repo, &c.body, issue.is_pull)
            } else {
                board_url.unwrap_or_default()
            },
            reactions: reactions.view(Some(c.id)),
            column: text("column"),
            from_column: text("from"),
            from_to: c.from_to(),
            deleted: c.deleted().map(|(of, count)| (whose(of), count)),
            target: if board.is_some() { text("project") } else { c.body },
            kind: c.kind,
        });
    }

    let mut labels = state.core.labels_of(&[issue.id]).await?.remove(&issue.id).unwrap_or_default();
    labels.sort_by(|a, b| a.name.cmp(&b.name));
    let assignees = state.core.assignees_of(&[issue.id]).await?.remove(&issue.id).unwrap_or_default();
    let (label_choices, assignee_choices) = if writer {
        (
            all_labels
                .iter()
                .map(|l| (LabelView::new(repo, l, issue.is_pull), labels.iter().any(|x| x.id == l.id)))
                .collect(),
            state
                .core
                .assignee_choices(repo, issue)
                .await?
                .into_iter()
                .map(|u| {
                    let on = assignees.contains(&u.username);
                    (u.id, u.username, on)
                })
                .collect(),
        )
    } else {
        (Vec::new(), Vec::new())
    };
    let review = |s: &ReviewState| ReviewerView {
        name: s.by.clone(),
        state: s.verdict.as_str(),
        outdated: outdated(s.commit.as_ref()),
        outsider: outsider(&s.by),
        dismiss_url: (issue.is_open() && !repo.is_archived() && (writer || viewer.is_some_and(|v| v.username == s.by)))
            .then(|| format!("{}/reviews/{}/dismiss", issue_url(repo, issue), s.id)),
    };
    let requested = if issue.is_pull { state.core.review_requests(issue.id).await? } else { Vec::new() };
    let mut reviewers: Vec<ReviewerView> = requested
        .iter()
        .map(|(_, name)| ReviewerView { name: name.clone(), state: "requested", outdated: false, outsider: false, dismiss_url: None })
        .collect();
    reviewers.extend(reviews.iter().filter(|s| !requested.iter().any(|(_, name)| *name == s.by)).map(review));
    let can_reopen = match viewer {
        Some(v) if !issue.is_open() && !repo.is_archived() => state.core.may_reopen(issue, v, writer).await?,
        _ => false,
    };
    let can_request_review = issue.is_pull && issue.is_open() && (writer || is_author);
    let reviewer_choices = if can_request_review {
        state
            .core
            .reviewer_choices(repo, issue)
            .await?
            .into_iter()
            .map(|u| {
                let on = requested.iter().any(|(id, _)| *id == u.id);
                (u.id, u.username, on)
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut cards = state.core.issue_cards(issue.id).await?;
    cards.retain(|c| c.org_id.is_none() || org_boards >= Access::Read);
    let on = |org_id: Option<i64>, number: i64| cards.iter().any(|c| c.org_id == org_id && c.number == number);
    let project_choices = if writer {
        let mut choices: Vec<(String, String)> = state
            .core
            .open_projects(ProjectOwner::Repo(repo.id))
            .await?
            .into_iter()
            .filter(|(number, _)| !on(None, *number))
            .map(|(number, title)| (number.to_string(), title))
            .collect();
        if let Some(org) = org.as_ref().filter(|_| org_boards >= Access::Write) {
            let theirs = state.core.open_projects(ProjectOwner::Org(org.id)).await?;
            choices.extend(
                theirs
                    .into_iter()
                    .filter(|(number, _)| !on(Some(org.id), *number))
                    .map(|(number, title)| (format!("org:{number}"), format!("{title} ({})", org.username))),
            );
        }
        choices
    } else {
        Vec::new()
    };
    let projects = cards
        .into_iter()
        .map(|c| {
            let url = match &c.org {
                Some(org) => format!("/org/{org}/projects/{}", c.number),
                None => format!("/{}/{}/projects/{}", repo.owner, repo.name, c.number),
            };
            (c.title, c.column, url)
        })
        .collect();
    let milestone = state.core.issue_milestone(issue).await?;
    let milestone_choices = if writer {
        let mut all = state.core.open_milestones(repo.id).await?;
        if let Some(m) = milestone.as_ref().filter(|m| !m.is_open()) {
            all.push((m.id, m.title.clone()));
        }
        all.into_iter()
            .map(|(id, title)| {
                let on = milestone.as_ref().is_some_and(|m| m.id == id);
                (id, title, on)
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok(Conversation {
        number: issue.number,
        title: issue.title.clone(),
        state: issue.state.clone(),
        draft: issue.is_draft && issue.is_open(),
        author: person(&issue.author, &issue.original_author),
        opened: relative_time(issue.created_at),
        comment_count: issue.comment_count,
        timeline,
        gap: part.gap,
        can_comment: viewer.is_some() && !repo.is_archived(),
        not_saved: None,
        projects,
        project_choices,
        archived: repo.is_archived(),
        can_close: is_author || writer,
        can_reopen,
        can_edit: is_author || writer,
        is_pull: issue.is_pull,
        base_url,
        labels: labels.iter().map(|l| LabelView::new(repo, l, issue.is_pull)).collect(),
        assignees,
        can_triage: writer,
        label_choices,
        assignee_choices,
        subscription,
        reviews: reviews.iter().map(review).collect(),
        reviewers,
        can_request_review,
        reviewer_choices,
        milestone: milestone.map(|m| {
            let url = milestone_url(repo, &m.title, issue.is_pull);
            (m.title, url)
        }),
        milestone_choices,
    })
}

/// Only what a page's head shows of a [`Conversation`], for the pages of a
/// pull request that don't show its timeline or sidebar.
pub(crate) async fn conversation_head(
    state: &AppState,
    repo: &Repo,
    access: Access,
    issue: &Issue,
    viewer: Option<&User>,
) -> AppResult<Conversation> {
    if let Some(v) = viewer
        && state.core.mark_issue_read(v.id, issue.id).await?
    {
        state.refresh_unread(v.id).await?;
    }
    let writer = access >= Access::Write;
    let is_author = !repo.is_archived() && viewer.is_some_and(|v| issue.is_author(v));
    Ok(Conversation {
        number: issue.number,
        title: issue.title.clone(),
        state: issue.state.clone(),
        draft: issue.is_draft && issue.is_open(),
        author: person(&issue.author, &issue.original_author),
        opened: relative_time(issue.created_at),
        comment_count: issue.comment_count,
        timeline: Vec::new(),
        gap: None,
        can_comment: viewer.is_some() && !repo.is_archived(),
        not_saved: None,
        projects: Vec::new(),
        project_choices: Vec::new(),
        archived: repo.is_archived(),
        can_close: false,
        can_reopen: false,
        can_edit: is_author || writer,
        is_pull: issue.is_pull,
        base_url: format!("/{}/{}/issues/{}", repo.owner, repo.name, issue.number),
        labels: Vec::new(),
        assignees: Vec::new(),
        can_triage: writer,
        label_choices: Vec::new(),
        assignee_choices: Vec::new(),
        subscription: None,
        reviews: Vec::new(),
        reviewers: Vec::new(),
        can_request_review: false,
        reviewer_choices: Vec::new(),
        milestone: None,
        milestone_choices: Vec::new(),
    })
}

/// Loads an issue or pull request by number (either kind).
pub(crate) async fn load_issue(state: &AppState, repo: &Repo, number: i64) -> AppResult<Issue> {
    if let Some(issue) = state.core.issue(repo.id, number).await? {
        return Ok(issue);
    }
    // Others may still have links to it.
    if state.core.pull_deleted(repo.id, number).await? {
        return Err(AppError::Gone(format!("Pull request #{number} was deleted.")));
    }
    Err(AppError::NotFound)
}

// ---------------------------------------------------------------------------
// List
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "issues/list.html")]
struct ListPage {
    page: Page,
    repo: RepoView,
    pulls: bool,
    show_open: bool,
    open_count: i64,
    closed_count: i64,
    rows: Vec<IssueRow>,
    newer_url: Option<String>,
    older_url: Option<String>,
    signed_in: bool,
    open_url: String,
    closed_url: String,
    /// Filter choices: (label or name, url, selected).
    label_filters: Vec<(LabelView, String, bool)>,
    assignee_filters: Vec<(String, String, bool)>,
    milestone_filters: Vec<(String, String, bool)>,
    /// Pull requests: the viewer's review requests, (url, selected).
    review_filter: Option<(String, bool)>,
    /// The active filters, described, and a link to clear them.
    filter_note: Option<(String, String)>,
    /// The list's address (also for searching it).
    here: String,
}

#[derive(Deserialize)]
pub struct ListQuery {
    /// A search with qualifiers, instead of the filters.
    q: Option<String>,
    state: Option<String>,
    page: Option<i64>,
    label: Option<String>,
    assignee: Option<String>,
    milestone: Option<String>,
    /// Pull requests waiting for this user's review.
    review_requested: Option<String>,
}

/// The filters of an issue list, by name, as in its query string.
#[derive(Clone, Copy, Default)]
struct Filters<'a> {
    label: Option<&'a str>,
    assignee: Option<&'a str>,
    milestone: Option<&'a str>,
    review_requested: Option<&'a str>,
}

/// A query string for an issue list.
fn list_query(open: bool, f: Filters<'_>, page: Option<i64>) -> String {
    let mut q = form_urlencoded::Serializer::new(String::new());
    q.append_pair("state", if open { "open" } else { "closed" });
    for (key, value) in [
        ("label", f.label),
        ("assignee", f.assignee),
        ("milestone", f.milestone),
        ("review_requested", f.review_requested),
    ] {
        if let Some(v) = value {
            q.append_pair(key, v);
        }
    }
    if let Some(p) = page {
        q.append_pair("page", &p.to_string());
    }
    q.finish()
}

pub async fn list(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<ListQuery>,
) -> AppResult {
    list_page(state, viewer, owner, name, q, false).await
}

/// Status badges for the head commits of open pull requests.
async fn pull_badges(state: &AppState, repo: &Repo, issues: &[Issue], rows: &mut [IssueRow]) -> AppResult<()> {
    let numbers: Vec<i64> = issues.iter().filter(|i| i.is_open()).map(|i| i.number).collect();
    if numbers.is_empty() {
        return Ok(());
    }
    let heads: HashMap<i64, String> = with_git(state, repo, move |g| {
        Ok(numbers
            .into_iter()
            .filter_map(|n| Some((n, g.ref_tip(&keel_core::pull_ref(n))?.to_string())))
            .collect())
    })
    .await?;
    let shas: Vec<String> = heads.values().cloned().collect();
    let statuses = state.core.statuses_of(repo.id, &shas).await?;
    let base = format!("/{}/{}", repo.owner, repo.name);
    for row in rows {
        if let Some(list) = heads.get(&row.number).and_then(|sha| statuses.get(sha)) {
            row.status = crate::statuses::badge(list, &format!("{base}/commit/{}", list[0].sha));
        }
    }
    Ok(())
}

pub(crate) async fn list_page(
    state: AppState,
    viewer: Option<User>,
    owner: String,
    name: String,
    q: ListQuery,
    pulls: bool,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let show_open = q.state.as_deref() != Some("closed");
    let page_no = q.page.unwrap_or(1).clamp(1, 100_000);
    if let Some(text) = q.q.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        return crate::issue_search::repo_page(&state, viewer, &repo, access, text, pulls, page_no).await;
    }
    fn nonempty(v: &Option<String>) -> Option<&str> {
        v.as_deref().map(str::trim).filter(|v| !v.is_empty())
    }
    let f = Filters {
        label: nonempty(&q.label),
        assignee: nonempty(&q.assignee),
        milestone: nonempty(&q.milestone),
        review_requested: if pulls { nonempty(&q.review_requested) } else { None },
    };

    // Unknown names match nothing rather than everything.
    let all_labels = state.core.labels(repo.id).await?;
    let label_id = f.label.map(|name| all_labels.iter().find(|l| l.name.eq_ignore_ascii_case(name)).map_or(-1, |l| l.id));
    let assignable = state.core.assignable_users(&repo).await?;
    let user_id = |name: Option<&str>| {
        let state = state.clone();
        let name = name.map(str::to_owned);
        async move {
            Ok::<_, AppError>(match name {
                Some(name) => Some(state.core.user_by_name(&name).await?.map_or(-1, |u| u.id)),
                None => None,
            })
        }
    };
    let assignee_id = user_id(f.assignee).await?;
    let reviewer_id = user_id(f.review_requested).await?;
    let milestones = state.core.open_milestones(repo.id).await?;
    let milestone_id = match f.milestone {
        Some(title) => Some(state.core.milestone_by_title(repo.id, title).await?.map_or(-1, |m| m.id)),
        None => None,
    };
    let filter = IssueFilter { label: label_id, assignee: assignee_id, milestone: milestone_id, review_requested: reviewer_id };

    let mut issues = state
        .core
        .issues(repo.id, pulls, Some(show_open), filter, page_no.saturating_sub(1).saturating_mul(PER_PAGE), PER_PAGE + 1)
        .await?;
    let has_more = issues.len() as i64 > PER_PAGE;
    issues.truncate(PER_PAGE as usize);
    let (open_count, closed_count) = state.core.filtered_counts(repo.id, pulls, filter).await?;
    let ids: Vec<i64> = issues.iter().map(|i| i.id).collect();
    let mut labels = state.core.labels_of(&ids).await?;
    let mut assignees = state.core.assignees_of(&ids).await?;

    let kind = if pulls { "pulls" } else { "issues" };
    let here = format!("/{}/{}/{kind}", repo.owner, repo.name);
    let url = |open: bool, f: Filters<'_>, page: Option<i64>| format!("{here}?{}", list_query(open, f, page));
    let mut parts = Vec::new();
    if let Some(l) = f.label {
        parts.push(format!("labeled “{l}”"));
    }
    if let Some(a) = f.assignee {
        parts.push(format!("assigned to {a}"));
    }
    if let Some(m) = f.milestone {
        parts.push(format!("in milestone “{m}”"));
    }
    if let Some(r) = f.review_requested {
        parts.push(format!("awaiting review from {r}"));
    }
    let filter_note = (!parts.is_empty()).then(|| (parts.join(" and "), url(show_open, Filters::default(), None)));
    let review_filter = match (&viewer, pulls) {
        (Some(v), true) => {
            let on = f.review_requested.is_some_and(|r| r.eq_ignore_ascii_case(&v.username));
            let target = if on { None } else { Some(v.username.as_str()) };
            Some((url(show_open, Filters { review_requested: target, ..f }, None), on))
        }
        _ => None,
    };
    let default_branch = with_git(&state, &repo, |g| Ok(g.default_branch()?.unwrap_or_default())).await?;
    html(ListPage {
        repo: RepoView::new(&state, &repo, access, viewer.as_ref(), kind, &default_branch).await?,
        page: Page::new(
            &state,
            viewer.clone(),
            format!("{} · {}/{}", if pulls { "Pull requests" } else { "Issues" }, repo.owner, repo.name),
        ),
        pulls,
        show_open,
        open_count,
        closed_count,
        rows: {
            let mut rows: Vec<IssueRow> = issues.iter().map(|i| IssueRow::new(&repo, i, &mut labels, &mut assignees)).collect();
            if pulls {
                pull_badges(&state, &repo, &issues, &mut rows).await?;
            }
            rows
        },
        newer_url: (page_no > 1).then(|| url(show_open, f, Some(page_no - 1))),
        older_url: has_more.then(|| url(show_open, f, Some(page_no + 1))),
        signed_in: viewer.is_some(),
        open_url: url(true, f, None),
        closed_url: url(false, f, None),
        label_filters: all_labels
            .iter()
            .map(|l| {
                let on = label_id == Some(l.id);
                let target = if on { None } else { Some(l.name.as_str()) };
                (LabelView::new(&repo, l, pulls), url(show_open, Filters { label: target, ..f }, None), on)
            })
            .collect(),
        assignee_filters: assignable
            .iter()
            .map(|u| {
                let on = assignee_id == Some(u.id);
                let target = if on { None } else { Some(u.username.as_str()) };
                (u.username.clone(), url(show_open, Filters { assignee: target, ..f }, None), on)
            })
            .collect(),
        milestone_filters: milestones
            .iter()
            .map(|(id, title)| {
                let on = milestone_id == Some(*id);
                let target = if on { None } else { Some(title.as_str()) };
                (title.clone(), url(show_open, Filters { milestone: target, ..f }, None), on)
            })
            .collect(),
        review_filter,
        filter_note,
        here,
    })
}

// ---------------------------------------------------------------------------
// New issue
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "issues/new.html")]
struct NewIssuePage {
    page: Page,
    repo: RepoView,
    error: Option<String>,
    title: String,
    body: String,
    /// The template the issue starts from (its file), if chosen.
    template: String,
    template_name: String,
    /// Other templates can be chosen instead.
    can_choose: bool,
}

#[derive(Template)]
#[template(path = "issues/choose.html")]
struct ChoosePage {
    page: Page,
    repo: RepoView,
    templates: Vec<keel_core::IssueTemplate>,
    blank_allowed: bool,
}

#[derive(Deserialize)]
pub struct NewIssueQuery {
    /// A template's file, or `blank`.
    template: Option<String>,
    title: Option<String>,
    body: Option<String>,
}

pub async fn new_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    Query(q): Query<NewIssueQuery>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let templates = state.core.issue_templates(repo.id).await?;
    let chosen = match q.template.as_deref() {
        Some("blank") if templates.blank_allowed || !templates.choose => None,
        Some(file) => templates.find(file),
        None if !templates.choose => templates.templates.first(),
        None => None,
    };
    let blank = q.template.as_deref() == Some("blank") && (templates.blank_allowed || !templates.choose);
    if templates.choose && chosen.is_none() && !blank {
        return html(ChoosePage {
            repo: RepoView::new(&state, &repo, access, Some(&user), "issues", "").await?,
            page: Page::new(&state, Some(user), format!("New issue · {}/{}", repo.owner, repo.name)),
            templates: templates.templates,
            blank_allowed: templates.blank_allowed,
        });
    }
    let (title, body) = match chosen {
        Some(t) => (t.title.clone(), t.body.clone()),
        None => Default::default(),
    };
    html(NewIssuePage {
        repo: RepoView::new(&state, &repo, access, Some(&user), "issues", "").await?,
        page: Page::new(&state, Some(user), format!("New issue · {}/{}", repo.owner, repo.name)),
        error: None,
        title: q.title.unwrap_or(title),
        body: q.body.unwrap_or(body),
        template: chosen.map(|t| t.file.clone()).unwrap_or_default(),
        template_name: chosen.filter(|_| templates.choose).map(|t| t.name.clone()).unwrap_or_default(),
        can_choose: templates.choose,
    })
}

/// Sets the labels and assignees that a template asks for: those that there
/// are, and no more than an issue can have.
async fn apply_template(state: &AppState, repo: &Repo, issue: &Issue, user: &User, file: &str) -> keel_core::Result<()> {
    let templates = state.core.issue_templates(repo.id).await?;
    let Some(t) = templates.find(file) else { return Ok(()) };
    // In the template's order, and each once.
    let choose = |names: &[String], ids: HashMap<String, i64>, max: usize| {
        let mut chosen = Vec::new();
        for id in names.iter().filter_map(|name| ids.get(&name.to_ascii_lowercase())) {
            if chosen.len() < max && !chosen.contains(id) {
                chosen.push(*id);
            }
        }
        chosen
    };
    if !t.labels.is_empty() {
        let labels = state.core.labels(repo.id).await?.into_iter().map(|l| (l.name.to_ascii_lowercase(), l.id)).collect();
        let labels = choose(&t.labels, labels, MAX_ISSUE_LABELS);
        state.core.set_issue_labels(issue, user, &labels).await?;
    }
    if !t.assignees.is_empty() {
        let people = state.core.assignable_users(repo).await?.into_iter().map(|u| (u.username.to_ascii_lowercase(), u.id)).collect();
        let people = choose(&t.assignees, people, MAX_ASSIGNEES);
        state.core.set_assignees(repo, issue, user, &people).await?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct IssueForm {
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    template: String,
}

pub async fn create(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name)): Path<(String, String)>,
    Form(f): Form<IssueForm>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    match state.core.create_issue(repo.id, &user, &f.title, &f.body).await {
        Ok(issue) => {
            // The issue is there, whatever becomes of this.
            if !f.template.is_empty()
                && let Err(e) = apply_template(&state, &repo, &issue, &user, &f.template).await
            {
                tracing::warn!("couldn't apply the template {:?} of {}/{}: {e}", f.template, repo.owner, repo.name);
            }
            Ok(Redirect::to(&issue_url(&repo, &issue)).into_response())
        }
        Err(keel_core::Error::Invalid(msg)) => html(NewIssuePage {
            repo: RepoView::new(&state, &repo, access, Some(&user), "issues", "").await?,
            page: Page::new(&state, Some(user), format!("New issue · {}/{}", repo.owner, repo.name)),
            error: Some(msg),
            title: f.title,
            body: f.body,
            template: f.template,
            template_name: String::new(),
            can_choose: false,
        }),
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------
// Issue page
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "issues/show.html")]
struct IssuePage {
    page: Page,
    repo: RepoView,
    conv: Conversation,
    error: Option<String>,
}

pub async fn show(
    State(state): State<AppState>,
    Viewer(viewer): Viewer,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Query(q): Query<AtQuery>,
) -> AppResult {
    let (repo, access) = load(&state, viewer.as_ref(), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    if issue.is_pull {
        let at = q.id().map(|id| format!("?at={id}")).unwrap_or_default();
        return Ok(Redirect::to(&format!("{}{at}", issue_url(&repo, &issue))).into_response());
    }
    show_page(&state, viewer, &repo, access, &issue, q.id(), None).await
}

/// The page of an issue or a pull request, saying that something couldn't be
/// done.
async fn page_with(state: &AppState, user: User, repo: &Repo, access: Access, issue: &Issue, problem: Problem) -> AppResult {
    if issue.is_pull {
        crate::pulls::show_page(state, Some(user), repo, access, issue.number, None, Some(problem)).await
    } else {
        show_page(state, Some(user), repo, access, issue, None, Some(problem)).await
    }
}

async fn show_page(
    state: &AppState,
    viewer: Option<User>,
    repo: &Repo,
    access: Access,
    issue: &Issue,
    at: Option<i64>,
    problem: Option<Problem>,
) -> AppResult {
    let mut conv = conversation(state, repo, access, issue, viewer.as_ref(), at, None).await?;
    let error = conv.say(problem);
    html(IssuePage {
        repo: RepoView::new(state, repo, access, viewer.as_ref(), "issues", "").await?,
        page: Page::new(state, viewer, format!("{} · Issue #{} · {}/{}", issue.title, issue.number, repo.owner, repo.name)),
        conv,
        error,
    })
}

// ---------------------------------------------------------------------------
// Comments, closing and editing (issues and pull requests)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct CommentForm {
    #[serde(default)]
    body: String,
    /// `comment`, `close` or `reopen`.
    #[serde(default)]
    action: String,
}

pub async fn comment(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Form(f): Form<CommentForm>,
) -> AppResult {
    let (repo, access) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    let can_close = issue.is_author(&user) || access >= Access::Write;
    let has_body = !f.body.trim().is_empty();
    let state_change = match f.action.as_str() {
        "close" => Some(false),
        "reopen" => Some(true),
        _ => None,
    };
    match state_change {
        Some(false) if !can_close => return Err(AppError::Forbidden),
        // Before the comment that comes with it is added.
        Some(true) if !state.core.may_reopen(&issue, &user, access >= Access::Write).await? => return Err(AppError::Forbidden),
        _ => {}
    }
    let anchor = if has_body {
        match state.core.add_comment(&issue, &user, &f.body).await {
            Ok(id) => format!("#comment-{id}"),
            Err(e) => {
                let problem = Problem::Comment(NotSaved { why: why(e)?, text: f.body });
                return page_with(&state, user, &repo, access, &issue, problem).await;
            }
        }
    } else if state_change.is_none() {
        return Ok(Redirect::to(&issue_url(&repo, &issue)).into_response());
    } else {
        String::new()
    };
    if let Some(open) = state_change
        && let Err(e) = state.core.set_issue_open(&issue, &user, open).await
    {
        // (The comment is there already.)
        return page_with(&state, user, &repo, access, &issue, Problem::Other(why(e)?)).await;
    }
    Ok(Redirect::to(&format!("{}{anchor}", issue_url(&repo, &issue))).into_response())
}

#[derive(Deserialize)]
pub struct ReactionForm {
    content: String,
    comment: Option<i64>,
    #[serde(default)]
    back: String,
}

/// Adds the viewer's reaction to an issue, pull request or comment, or
/// takes it back.
pub async fn react(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Form(f): Form<ReactionForm>,
) -> AppResult {
    let (repo, _) = load(&state, Some(&user), &owner, &name).await?;
    let issue = load_issue(&state, &repo, number).await?;
    state.core.toggle_reaction(&issue, f.comment, &user, &f.content).await?;
    let url = match f.comment {
        Some(id) => {
            // Only a comment on a line has a path.
            let comment = state.core.comment(issue.id, id).await?.ok_or(AppError::NotFound)?;
            let tab = if comment.path.is_some() { tab_of(&f.back, comment.path.as_deref()) } else { String::new() };
            comment_url(&repo, &issue, &tab, id)
        }
        None => format!("{}#description", issue_url(&repo, &issue)),
    };
    Ok(Redirect::to(&url).into_response())
}

#[derive(Template)]
#[template(path = "issues/edit.html")]
struct EditPage {
    page: Page,
    repo: RepoView,
    heading: String,
    action: String,
    cancel_url: String,
    /// Editing the issue itself (with a title) rather than a comment.
    with_title: bool,
    title: String,
    body: String,
    edit: Editing,
}

#[derive(Deserialize)]
pub struct EditForm {
    #[serde(default)]
    title: String,
    body: String,
    #[serde(default)]
    was: String,
}

/// The form for changing an issue, or a `comment` there. If that was refused:
/// what was `typed`, and why.
async fn edit_page(
    state: &AppState,
    user: User,
    (repo, access): (&Repo, Access),
    issue: &Issue,
    comment: Option<&Comment>,
    typed: Option<(EditForm, Error)>,
) -> AppResult {
    let base = format!("/{}/{}/issues/{}", repo.owner, repo.name, issue.number);
    let heading = if comment.is_some() { "Edit comment".into() } else { format!("Edit #{}", issue.number) };
    let (digest, text) = comment.map_or_else(|| (issue.digest(), &issue.body), |c| (c.digest(), &c.body));
    let (typed, refused) = typed.map(|(f, e)| ((f.title, f.body), (f.was, e))).unzip();
    let edit = Editing::new(digest, refused, || match comment {
        Some(_) => vec![Written::new("Comment", text)],
        None => vec![Written::new("Title", &issue.title), Written::new("Description", text)],
    })?;
    let (title, body) = typed.unwrap_or_else(|| (issue.title.clone(), text.clone()));
    html(EditPage {
        repo: RepoView::new(state, repo, access, Some(&user), if issue.is_pull { "pulls" } else { "issues" }, "").await?,
        page: Page::new(state, Some(user), format!("{heading} · {}/{}", repo.owner, repo.name)),
        heading,
        action: comment.map_or_else(|| format!("{base}/edit"), |c| format!("{base}/comments/{}/edit", c.id)),
        cancel_url: comment.map_or_else(|| issue_url(repo, issue), |c| comment_url(repo, issue, "", c.id)),
        with_title: comment.is_none(),
        title,
        body,
        edit,
    })
}

/// Loads an issue or pull request whose title and description the user may
/// edit.
pub(crate) async fn own_issue(state: &AppState, user: &User, owner: &str, name: &str, number: i64) -> AppResult<(Repo, Access, Issue)> {
    let (repo, access) = load(state, Some(user), owner, name).await?;
    let issue = load_issue(state, &repo, number).await?;
    if !(issue.is_author(user) || access >= Access::Write) {
        return Err(AppError::Forbidden);
    }
    Ok((repo, access, issue))
}

pub async fn edit_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
) -> AppResult {
    let (repo, access, issue) = own_issue(&state, &user, &owner, &name, number).await?;
    edit_page(&state, user, (&repo, access), &issue, None, None).await
}

pub async fn edit(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number)): Path<(String, String, i64)>,
    Form(f): Form<EditForm>,
) -> AppResult {
    let (repo, access, issue) = own_issue(&state, &user, &owner, &name, number).await?;
    match state.core.edit_issue(&issue, &user, Some(&f.title), Some(&f.body), Some(&f.was)).await {
        Ok(()) => Ok(Redirect::to(&issue_url(&repo, &issue)).into_response()),
        Err(e) => {
            // It may have been changed just now.
            let issue = load_issue(&state, &repo, number).await?;
            edit_page(&state, user, (&repo, access), &issue, None, Some((f, e))).await
        }
    }
}

/// Loads a comment the user may edit or delete.
async fn own_comment(
    state: &AppState,
    user: &User,
    owner: &str,
    name: &str,
    number: i64,
    comment_id: i64,
) -> AppResult<(Repo, Access, Issue, Comment)> {
    let (repo, access) = load(state, Some(user), owner, name).await?;
    let issue = load_issue(state, &repo, number).await?;
    let comment = state
        .core
        .comment(issue.id, comment_id)
        .await?
        .filter(Comment::is_editable)
        .ok_or(AppError::NotFound)?;
    if comment.author_id != Some(user.id) && access < Access::Write {
        return Err(AppError::Forbidden);
    }
    Ok((repo, access, issue, comment))
}

pub async fn edit_comment_form(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number, id)): Path<(String, String, i64, i64)>,
) -> AppResult {
    let (repo, access, issue, comment) = own_comment(&state, &user, &owner, &name, number, id).await?;
    edit_page(&state, user, (&repo, access), &issue, Some(&comment), None).await
}

pub async fn edit_comment(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number, id)): Path<(String, String, i64, i64)>,
    Form(f): Form<EditForm>,
) -> AppResult {
    let (repo, access, issue, comment) = own_comment(&state, &user, &owner, &name, number, id).await?;
    match state.core.edit_comment(&comment, &user, &f.body, Some(&f.was)).await {
        Ok(()) => Ok(Redirect::to(&comment_url(&repo, &issue, "", id)).into_response()),
        Err(e) => {
            let comment = state.core.comment(issue.id, id).await?.ok_or(AppError::NotFound)?;
            edit_page(&state, user, (&repo, access), &issue, Some(&comment), Some((f, e))).await
        }
    }
}

pub async fn delete_comment(
    State(state): State<AppState>,
    SignedIn(user): SignedIn,
    Path((owner, name, number, id)): Path<(String, String, i64, i64)>,
) -> AppResult {
    let (repo, _, issue, comment) = own_comment(&state, &user, &owner, &name, number, id).await?;
    state.core.delete_comment(&comment, &user).await?;
    Ok(Redirect::to(&issue_url(&repo, &issue)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Site;

    #[tokio::test]
    async fn texts_that_others_changed() {
        let site = Site::start("stale-texts", |_| ()).await;
        let core = &site.state.core;
        let (ada, bob) = (site.user("ada").await, site.user("bob").await);
        let repo = core.create_repo(&ada, "x", "", false).await.unwrap();
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        let issue = core.create_issue(repo.id, &bob, "It <crashes>", "Sometimes").await.unwrap();
        let mut writer = site.signed_in("ada", 0).await;
        let form = writer.get("/ada/x/issues/1/edit").await;
        let was = form.field("was").to_owned();

        // One that isn't right is asked about, with what was typed.
        let page = writer.post("/ada/x/issues/1/edit", &[("title", " "), ("body", "Mine"), ("was", &was)]).await;
        page.has(&["Titles are 1–256 characters.", "Mine</textarea>"]);
        assert_eq!(page.field("was"), was);
        assert!(!page.text.contains("What it says now"));
        // Meanwhile bob changes it.
        core.edit_issue(&issue, &bob, None, Some("Always & everywhere"), None).await.unwrap();
        let mine = |was| [("title", "It hangs"), ("body", "Mine"), ("was", was)];
        let page = writer.post("/ada/x/issues/1/edit", &mine(&was)).await;
        page.has(&["This was changed while you were writing. What it says now is below", "value=\"It hangs\"", "Mine</textarea>"]);
        page.has(&["What it says now</h3>", "It &#60;crashes&#62;</textarea>", "Always &#38; everywhere</textarea>"]);
        let now = page.field("was").to_owned();
        assert_ne!(now, was);
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().title, "It <crashes>");
        assert_eq!(writer.post("/ada/x/issues/1/edit", &mine(&now)).await.to(), "/ada/x/issues/1");
        let page = writer.get("/ada/x/issues/1").await;
        page.has(&["edited by <a href=\"/ada\">ada</a>", "changed the title from", "It &#60;crashes&#62;"]);

        // The same for a comment. Bob's own changes don't say his name.
        let id = core.add_comment(&issue, &bob, "Here too").await.unwrap();
        let edit = format!("/ada/x/issues/1/comments/{id}/edit");
        let was = writer.get(&edit).await.field("was").to_owned();
        let comment = core.comment(issue.id, id).await.unwrap().unwrap();
        core.edit_comment(&comment, &bob, "Here not", None).await.unwrap();
        let page = writer.get("/ada/x/issues/1").await;
        assert_eq!((page.text.matches("\">edited</span>").count(), page.text.matches("\">edited by <a").count()), (1, 1));
        let page = writer.post(&edit, &[("body", "Theirs"), ("was", &was)]).await;
        page.has(&["This was changed while you were writing.", "Theirs</textarea>", "Comment <textarea rows=\"1\" readonly>\nHere not</textarea>"]);
        let now = page.field("was").to_owned();
        assert!(writer.post(&edit, &[("body", "Theirs"), ("was", &now)]).await.to().ends_with(&format!("#comment-{id}")));
        assert_eq!(writer.get("/ada/x/issues/1").await.text.matches("edited by <a href=\"/ada\">").count(), 2);

        // Deleting asks first. What somebody else deleted leaves a trace.
        let delete = format!("/ada/x/issues/1/comments/{id}/delete");
        writer.get("/ada/x/issues/1").await.has(&[&format!("Delete</summary><form method=\"post\" action=\"{delete}\" class=\"dropdown-menu ask\">")]);
        assert_eq!(writer.post(&delete, &[]).await.to(), "/ada/x/issues/1");
        let page = writer.get("/ada/x/issues/1").await;
        page.has(&["deleted a comment by <a"]);
        assert!(!page.text.contains("Theirs"));
    }

    #[tokio::test]
    async fn only_what_was_ticked() {
        let site = Site::start("ticked", |_| ()).await;
        let core = &site.state.core;
        let ada = site.user("ada").await;
        let repo = core.create_repo(&ada, "x", "", false).await.unwrap();
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        let issue = core.create_issue(repo.id, &ada, "One", "").await.unwrap();
        let ids: HashMap<String, i64> = core.labels(repo.id).await.unwrap().into_iter().map(|l| (l.name, l.id)).collect();
        let id = |name: &str| ids[name].to_string();
        let labels = async || {
            let labels = core.labels_of(&[issue.id]).await.unwrap().remove(&issue.id).unwrap_or_default();
            labels.into_iter().map(|l| l.name).collect::<Vec<_>>()
        };
        core.set_issue_labels(&issue, &ada, &[ids["bug"]]).await.unwrap();

        // The form says what was set when it was made. Another label came
        // since, and isn't taken off.
        let mut browser = site.signed_in("ada", 0).await;
        let page = browser.get("/ada/x/issues/1").await;
        page.has(&[&format!("name=\"had\" value=\"{}\"", id("bug"))]);
        core.set_issue_labels(&issue, &ada, &[ids["bug"], ids["question"]]).await.unwrap();
        let (bug, wanted) = (id("bug"), id("help wanted"));
        assert_eq!(browser.post("/ada/x/issues/1/labels", &[("had", ""), ("had", &bug), ("label", &wanted)]).await.to(), "/ada/x/issues/1");
        assert_eq!(labels().await, ["help wanted", "question"]);
        // Without that, as in forms from before an update, it's all of it.
        browser.post("/ada/x/issues/1/labels", &[("label", &bug)]).await.to();
        assert_eq!(labels().await, ["bug"]);

        // People, and the milestone.
        let bob = site.user("bob").await.id;
        core.set_assignees(&repo, &issue, &ada, &[bob]).await.unwrap();
        let ada_id = ada.id.to_string();
        browser.post("/ada/x/issues/1/assignees", &[("had", ""), ("user", &ada_id)]).await.to();
        assert_eq!(core.assignees_of(&[issue.id]).await.unwrap()[&issue.id], ["ada", "bob"]);
        let milestone = core.create_milestone(repo.id, "v1", "", None).await.unwrap();
        core.set_issue_milestone(&issue, &ada, Some(milestone)).await.unwrap();
        browser.post("/ada/x/issues/1/milestone", &[("had", ""), ("milestone", "")]).await.to();
        assert_eq!(core.issue_milestone(&issue).await.unwrap().unwrap().id, milestone);
        browser.post("/ada/x/issues/1/milestone", &[("had", &milestone.to_string()), ("milestone", "")]).await.to();
        assert!(core.issue_milestone(&issue).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn templates_that_name_many() {
        let site = Site::start("templates", |_| ()).await;
        let core = &site.state.core;
        let ada = site.user("ada").await;
        let repo = core.create_repo(&ada, "x", "", false).await.unwrap();
        let names: Vec<String> = (0..120).map(|i| format!("label-{i:03}")).collect();
        for name in &names {
            core.save_label(repo.id, None, name, "red", "").await.unwrap();
        }
        // The last label first, one that isn't there, one twice; and people
        // who have nothing to do with the repository.
        let labels: Vec<&str> = names.iter().rev().map(String::as_str).chain(["nothing", "label-119"]).collect();
        let text = format!("---\nname: All\nlabels: {}\nassignees: bob, nobody, Ada, ada\n---\nHello", labels.join(", "));
        crate::repo::with_git(&site.state, &repo, move |g| {
            let who = keel_git::Identity::new("Ada", "ada@example.com");
            Ok(g.commit_files("main", None, &[(".github/ISSUE_TEMPLATE/all.md", Some(text.as_bytes()))], "x", &who)?)
        })
        .await
        .unwrap();
        let mut browser = site.signed_in("bob", 0).await;
        let page = browser.get("/ada/x/issues/new?template=all.md").await;
        page.has(&["Hello</textarea>"]);
        assert_eq!(page.field("template"), "all.md");
        page.has(&["data-for=\"all.md\""]);
        let form = [("title", "One"), ("body", "Hello"), ("template", "all.md")];
        assert_eq!(browser.post("/ada/x/issues", &form).await.to(), "/ada/x/issues/1");
        let issue = core.issue(repo.id, 1).await.unwrap().unwrap();
        let set = core.labels_of(&[issue.id]).await.unwrap().remove(&issue.id).unwrap();
        assert_eq!(set.len(), MAX_ISSUE_LABELS);
        assert!(set.iter().any(|l| l.name == "label-119") && !set.iter().any(|l| l.name == "label-000"));
        assert_eq!(core.assignees_of(&[issue.id]).await.unwrap()[&issue.id], ["ada"]);
    }
}
