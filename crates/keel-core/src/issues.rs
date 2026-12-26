//! Issues and their comments. Pull requests are issues too (`is_pull`);
//! see `pulls.rs` for what they add.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;

use crate::activity::{Activity, CommentChange, IssueAction};
use crate::{Access, Core, Error, Result, User, invalid, now, one_line};

const MAX_TITLE: usize = 256;
const MAX_BODY: usize = 65_536;
/// Comments an issue or pull request can have, as on GitHub. After that,
/// people with write access can add as many again: others can't fill it to
/// keep them from writing there.
pub(crate) const MAX_COMMENTS: i64 = 2_500;

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Issue {
    pub id: i64,
    pub repo_id: i64,
    pub number: i64,
    pub author_id: Option<i64>,
    /// Username of the author; `None` if the account was deleted.
    pub author: Option<String>,
    pub title: String,
    pub body: String,
    pub is_pull: bool,
    /// `open`, `closed` or `merged`.
    pub state: String,
    pub comment_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub closed_at: Option<i64>,
    /// Imported: the author's profile where it came from.
    #[sqlx(default)]
    pub original_author: Option<String>,
    /// A pull request that is still a draft.
    #[sqlx(default)]
    pub is_draft: bool,
    /// The account that changed the description last (also if it was deleted
    /// since), its name, and when that was.
    pub edited_by: Option<i64>,
    pub editor: Option<String>,
    pub edited_at: Option<i64>,
}

impl Issue {
    pub fn is_open(&self) -> bool {
        self.state == "open"
    }

    pub fn is_author(&self, user: &User) -> bool {
        self.author_id == Some(user.id)
    }

    /// Whether the description was changed, and by whom.
    pub fn edited(&self) -> Edited<'_> {
        Edited::new(self.edited_at.is_some(), self.author_id, self.edited_by, self.editor.as_deref())
    }

    /// What somebody who changes the title and the description has seen of
    /// them, for [`Core::edit_issue`].
    pub fn digest(&self) -> String {
        digest(&[&self.title, &self.body])
    }
}

/// Whether a text was changed after it was written. People with write access
/// can change what others wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edited<'a> {
    No,
    /// By its author, as far as is known.
    Yes,
    /// By somebody else: this account, or one that was deleted since.
    By(Option<&'a str>),
}

impl<'a> Edited<'a> {
    fn new(edited: bool, author: Option<i64>, by: Option<i64>, name: Option<&'a str>) -> Self {
        match (author, by) {
            _ if !edited => Self::No,
            (_, None) => Self::Yes,
            (Some(author), Some(by)) if author == by => Self::Yes,
            // Both accounts were deleted; they may be the same.
            (None, Some(_)) if name.is_none() => Self::Yes,
            _ => Self::By(name),
        }
    }
}

#[derive(Clone, Debug, Default, sqlx::FromRow)]
pub struct Comment {
    pub id: i64,
    pub issue_id: i64,
    pub author_id: Option<i64>,
    pub author: Option<String>,
    /// `comment`, `inline` (on a line of a pull request's diff), a review
    /// verdict (`approved`, `changes_requested`) or an event: `closed`,
    /// `reopened`, `merged`, `pushed` or `force_pushed` (new commits in a
    /// pull request, up to `commit_id`), `labeled`, `unlabeled`, `assigned`,
    /// `unassigned`, `review_requested`, `review_request_removed`,
    /// `review_dismissed`, `milestoned`, `demilestoned` (the body is the
    /// label, user or milestone name), `ready_for_review`,
    /// `converted_to_draft`, `auto_merge_enabled`, `auto_merge_disabled`
    /// (the body is why, if keel did it), `renamed` or `base_changed` (see
    /// [`Comment::from_to`]) or `comment_deleted` (see
    /// [`Comment::deleted`]).
    pub kind: String,
    pub body: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// Where an inline comment was made; see [`crate::InlineAnchor`].
    pub path: Option<String>,
    pub side: Option<String>,
    pub line: Option<i64>,
    /// Also the commit a review was made at.
    pub commit_id: Option<String>,
    pub blob_id: Option<String>,
    /// Only of the first comment of a thread; see [`Core::comment`].
    pub hunk: Option<String>,
    /// The inline comment this one replies to.
    pub reply_to: Option<i64>,
    /// Of a review: since when it doesn't count any more.
    pub dismissed_at: Option<i64>,
    /// The account that changed the text last, if that's known (also if it
    /// was deleted since), and its name.
    pub edited_by: Option<i64>,
    pub editor: Option<String>,
    /// Imported: the author's profile where it came from.
    #[sqlx(default)]
    pub original_author: Option<String>,
    /// The body is empty here, because others already make a page long
    /// enough.
    #[sqlx(default)]
    pub text_left_out: bool,
}

impl Comment {
    /// Comments the author may edit and delete (not events).
    pub fn is_editable(&self) -> bool {
        matches!(self.kind.as_str(), "comment" | "inline")
    }

    /// Whether it was changed, and by whom.
    pub fn edited(&self) -> Edited<'_> {
        // Before keel remembered who it was, only the time says it.
        let edited = self.edited_by.is_some() || self.updated_at > self.created_at;
        Edited::new(edited, self.author_id, self.edited_by, self.editor.as_deref())
    }

    /// What somebody who changes it has seen of it, for
    /// [`Core::edit_comment`].
    pub fn digest(&self) -> String {
        digest(&[&self.body])
    }

    /// Of a changed title (`renamed`) or base branch (`base_changed`): the
    /// one before and the new one.
    pub fn from_to(&self) -> Option<(String, String)> {
        let changed = matches!(self.kind.as_str(), "renamed" | "base_changed");
        let Renamed { from, to } = serde_json::from_str(&self.body).ok().filter(|_| changed)?;
        Some((from, to))
    }

    /// Of deleted comments (`comment_deleted`): whose they were, and how
    /// many. That's a username, the address of a profile elsewhere (for an
    /// imported comment), or nothing if the account was deleted.
    pub fn deleted(&self) -> Option<(String, i64)> {
        let Deleted { of, count } = serde_json::from_str(&self.body).ok().filter(|_| self.kind == "comment_deleted")?;
        Some((of, count))
    }
}

/// What the body of a `renamed` or `base_changed` entry holds, as JSON.
#[derive(Serialize, Deserialize)]
struct Renamed {
    from: String,
    to: String,
}

/// And that of a `comment_deleted` entry.
#[derive(Serialize, Deserialize)]
struct Deleted {
    of: String,
    count: i64,
}

/// Which issues a list shows besides open/closed.
#[derive(Clone, Copy, Debug, Default)]
pub struct IssueFilter {
    pub label: Option<i64>,
    pub assignee: Option<i64>,
    pub milestone: Option<i64>,
    /// Pull requests waiting for this user's review.
    pub review_requested: Option<i64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IssueCounts {
    pub open_issues: i64,
    pub closed_issues: i64,
    pub open_pulls: i64,
    /// Closed or merged.
    pub closed_pulls: i64,
}

/// SQL for a column with text people wrote. An import could bring texts of
/// up to 32 MiB before there was a limit: of what's longer than anybody can
/// write on GitHub (65,536 characters), that much is shown.
macro_rules! shown_text {
    ($column:literal) => {
        concat!(
            "CASE WHEN octet_length(",
            $column,
            ") > 262200 THEN substr(",
            $column,
            ", 1, 65536) || '\n\n*(The rest is too long to show.)*' ELSE ",
            $column,
            " END"
        )
    };
}
pub(crate) use shown_text;

/// The columns of an [`Issue`], from `issues i` and its author `users u`.
macro_rules! issue_columns {
    () => {
        concat!(
            "i.id, i.repo_id, i.number, i.author_id, u.username AS author, i.title, ",
            shown_text!("i.body"),
            " AS body,
            i.is_pull, i.state, i.comment_count, i.created_at, i.updated_at, i.closed_at, i.original_author,
            i.is_pull AND EXISTS (SELECT 1 FROM pull_requests p WHERE p.issue_id = i.id AND p.is_draft) AS is_draft,
            i.edited_by, (SELECT e.username FROM users e WHERE e.id = i.edited_by) AS editor, i.edited_at"
        )
    };
}
pub(crate) use issue_columns;

macro_rules! issue_select {
    () => {
        concat!("SELECT ", issue_columns!(), " FROM issues i LEFT JOIN users u ON u.id = i.author_id ")
    };
}

/// SQL condition for an [`IssueFilter`] in parameters `?6` to `?9`.
macro_rules! filtered {
    () => {
        "(?6 IS NULL OR EXISTS (SELECT 1 FROM issue_labels l WHERE l.issue_id = i.id AND l.label_id = ?6))
         AND (?7 IS NULL OR EXISTS (SELECT 1 FROM issue_assignees a WHERE a.issue_id = i.id AND a.user_id = ?7))
         AND (?8 IS NULL OR i.milestone_id = ?8)
         AND (?9 IS NULL OR EXISTS (SELECT 1 FROM review_requests r WHERE r.issue_id = i.id AND r.user_id = ?9))"
    };
}

macro_rules! comment_select {
    ($hunk:literal) => {
        comment_select!($hunk, shown_text!("c.body"), " AS body")
    };
    ($hunk:literal, $($body:expr),+) => {
        concat!(
            "SELECT c.id, c.issue_id, c.author_id, u.username AS author, c.kind, ",
            $($body,)+
            ", c.created_at, c.updated_at, c.path, c.side, c.line, c.commit_id, c.blob_id, ",
            $hunk,
            " AS hunk, c.reply_to, c.dismissed_at, c.original_author,
                c.edited_by, (SELECT e.username FROM users e WHERE e.id = c.edited_by) AS editor
             FROM comments c LEFT JOIN users u ON u.id = c.author_id "
        )
    };
}
pub(crate) use comment_select;

/// Whether these are the same texts, line by line. Browsers send others line
/// breaks than they were given.
pub(crate) fn same_text(a: &str, b: &str) -> bool {
    a.lines().eq(b.lines())
}

/// Refuses to replace texts that aren't any more what somebody saw when they
/// began to change them. `seen` is their digest then, if that's known, and
/// `now` is what it is now.
pub fn unchanged(seen: Option<&str>, now: &str) -> Result<()> {
    if seen.is_some_and(|seen| !seen.is_empty() && seen != now) {
        return Err(Error::Conflict("This was changed while you were writing.".into()));
    }
    Ok(())
}

/// Identifies what somebody saw of `texts` when they began to change them.
pub(crate) fn digest(texts: &[&str]) -> String {
    let mut sha = Sha256::new();
    for text in texts {
        sha.update((text.len() as u64).to_le_bytes());
        sha.update(text.as_bytes());
    }
    hex::encode(&sha.finalize()[..16])
}

/// Whether an issue or pull request can have this title and this text.
pub fn validate_issue(title: Option<&str>, body: Option<&str>) -> Result<()> {
    if title.is_some_and(|title| !(1..=MAX_TITLE).contains(&one_line(title).chars().count())) {
        return invalid(format!("Titles are 1–{MAX_TITLE} characters."));
    }
    if body.is_some_and(|body| body.len() > MAX_BODY) {
        return invalid("That text is too long.");
    }
    Ok(())
}

pub(crate) fn validate_comment(body: &str) -> Result<()> {
    if body.trim().is_empty() {
        return invalid("Write something first.");
    }
    if body.len() > MAX_BODY {
        return invalid("That comment is too long.");
    }
    Ok(())
}

pub(crate) const ARCHIVED: &str = "This repository is archived, so it’s read-only.";

/// Refuses changes to an archived repository's issues and pull requests.
pub(crate) async fn ensure_unarchived<'c>(db: impl sqlx::SqliteExecutor<'c>, repo_id: i64) -> Result<()> {
    let archived: Option<(bool,)> = sqlx::query_as("SELECT archived_at IS NOT NULL FROM repositories WHERE id = ?1")
        .bind(repo_id)
        .fetch_optional(db)
        .await?;
    if archived.is_some_and(|(a,)| a) { invalid(ARCHIVED) } else { Ok(()) }
}

/// Refuses new issues and pull requests in an archived repository, and while
/// another server's are imported into it, which bring their numbers.
pub(crate) async fn ensure_takes_new<'c>(db: impl sqlx::SqliteExecutor<'c>, repo_id: i64) -> Result<()> {
    let found: Option<(bool, bool)> = sqlx::query_as(
        "SELECT archived_at IS NOT NULL, EXISTS (
            SELECT 1 FROM imports WHERE repo_id = ?1 AND with_issues AND status IN ('queued', 'running'))
         FROM repositories WHERE id = ?1",
    )
    .bind(repo_id)
    .fetch_optional(db)
    .await?;
    match found {
        Some((true, _)) => invalid(ARCHIVED),
        Some((_, true)) => invalid(
            "Issues and pull requests are being imported into this repository. You can open new ones once that’s done.",
        ),
        _ => Ok(()),
    }
}

/// [`ensure_unarchived`] for the repository of an issue. Not found if it was
/// deleted meanwhile.
pub(crate) async fn ensure_issue_unarchived<'c>(db: impl sqlx::SqliteExecutor<'c>, issue_id: i64) -> Result<()> {
    let archived: Option<(bool,)> = sqlx::query_as(
        "SELECT r.archived_at IS NOT NULL FROM issues i JOIN repositories r ON r.id = i.repo_id WHERE i.id = ?1",
    )
    .bind(issue_id)
    .fetch_optional(db)
    .await?;
    let (archived,) = archived.ok_or(Error::NotFound)?;
    if archived { invalid(ARCHIVED) } else { Ok(()) }
}

/// Inserts an issue with the next number in the repository. A single
/// statement, so concurrent inserts can't pick the same number.
pub(crate) async fn insert_issue(
    conn: &mut SqliteConnection,
    repo_id: i64,
    author: &User,
    title: &str,
    body: &str,
    is_pull: bool,
) -> Result<(i64, i64)> {
    validate_issue(Some(title), Some(body))?;
    ensure_takes_new(&mut *conn, repo_id).await?;
    let now = now();
    Ok(sqlx::query_as(
        "INSERT INTO issues (repo_id, number, author_id, title, body, is_pull, created_at, updated_at)
         VALUES (?1, MAX((SELECT COALESCE(MAX(number), 0) FROM issues WHERE repo_id = ?1),
                         (SELECT COALESCE(MAX(number), 0) FROM deleted_pulls WHERE repo_id = ?1)) + 1,
                 ?2, ?3, ?4, ?5, ?6, ?6)
         RETURNING id, number",
    )
    .bind(repo_id)
    .bind(author.id)
    .bind(one_line(title))
    .bind(body.trim_end())
    .bind(is_pull)
    .bind(now)
    .fetch_one(conn)
    .await?)
}

/// Adds a timeline entry and updates the issue's counters.
pub(crate) async fn insert_comment(
    conn: &mut SqliteConnection,
    issue_id: i64,
    author_id: Option<i64>,
    kind: &str,
    body: &str,
) -> Result<i64> {
    // Every change to the timeline comes through here.
    ensure_issue_unarchived(&mut *conn, issue_id).await?;
    let (id,): (i64,) = sqlx::query_as(
        "INSERT INTO comments (issue_id, author_id, kind, body, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5) RETURNING id",
    )
    .bind(issue_id)
    .bind(author_id)
    .bind(kind)
    .bind(body.trim_end())
    .bind(now())
    .fetch_one(&mut *conn)
    .await?;
    // As `touch` counts. Counting them all again takes long where a loop
    // adds entries to a long timeline, and nobody else can write meanwhile.
    let counts = match kind {
        "comment" | "inline" => true,
        "approved" | "changes_requested" => !body.trim_end().is_empty(),
        _ => false,
    };
    sqlx::query("UPDATE issues SET updated_at = ?2, comment_count = comment_count + ?3 WHERE id = ?1")
        .bind(issue_id)
        .bind(now())
        .bind(counts)
        .execute(conn)
        .await?;
    Ok(id)
}

/// The newest entry of a conversation, if it's a `kind` that `actor` caused
/// within the last hour: more of the same is added to it.
async fn last_entry(conn: &mut SqliteConnection, issue_id: i64, actor: i64, kind: &str) -> Result<Option<(i64, String)>> {
    Ok(sqlx::query_as(
        "SELECT id, body FROM comments WHERE id = (SELECT MAX(id) FROM comments WHERE issue_id = ?1)
            AND kind = ?2 AND author_id = ?3 AND created_at > ?4",
    )
    .bind(issue_id)
    .bind(kind)
    .bind(actor)
    .bind(now() - 3600)
    .fetch_optional(conn)
    .await?)
}

/// Records what `actor` did as an entry of `kind`: a new one, or instead of
/// `last` (see [`last_entry`]).
async fn put_entry(conn: &mut SqliteConnection, issue_id: i64, actor: i64, kind: &str, last: Option<i64>, body: &impl Serialize) -> Result<()> {
    let body = serde_json::to_string(body).map_err(anyhow::Error::from)?;
    let Some(last) = last else {
        return insert_comment(conn, issue_id, Some(actor), kind, &body).await.map(drop);
    };
    sqlx::query("UPDATE comments SET body = ?2, created_at = ?3, updated_at = ?3 WHERE id = ?1")
        .bind(last)
        .bind(body)
        .bind(now())
        .execute(&mut *conn)
        .await?;
    touch(conn, issue_id).await
}

/// Refuses another comment on an issue that has as many as it can have, which
/// is `most` (see [`Core::most_comments`]).
pub(crate) async fn ensure_room<'c>(db: impl sqlx::SqliteExecutor<'c>, issue_id: i64, most: i64) -> Result<()> {
    let full: Option<(bool,)> = sqlx::query_as("SELECT comment_count >= ?2 FROM issues WHERE id = ?1")
        .bind(issue_id)
        .bind(most)
        .fetch_optional(db)
        .await?;
    match full {
        Some((true,)) => invalid(format!("There are {most} comments here, and no room for more. Open a new issue and link to this one.")),
        _ => Ok(()),
    }
}

/// Bumps `updated_at` and recounts the comments of an issue: everything
/// people wrote, but not events or review verdicts without text.
pub(crate) async fn touch(conn: &mut SqliteConnection, issue_id: i64) -> Result<()> {
    sqlx::query(
        "UPDATE issues SET updated_at = ?2, comment_count = (
            SELECT COUNT(*) FROM comments WHERE issue_id = ?1 AND (kind IN ('comment', 'inline')
                OR (kind IN ('approved', 'changes_requested') AND body != '')))
         WHERE id = ?1",
    )
    .bind(issue_id)
    .bind(now())
    .execute(conn)
    .await?;
    Ok(())
}

impl Core {
    pub async fn create_issue(&self, repo_id: i64, author: &User, title: &str, body: &str) -> Result<Issue> {
        let mut conn = self.db.acquire().await?;
        let (issue_id, number) = insert_issue(&mut conn, repo_id, author, title, body, false).await?;
        drop(conn);
        self.record(Activity::Issue { issue_id, actor: Some(author.id), action: IssueAction::Opened }).await;
        self.issue(repo_id, number).await?.ok_or(Error::NotFound)
    }

    pub async fn issue(&self, repo_id: i64, number: i64) -> Result<Option<Issue>> {
        Ok(sqlx::query_as(concat!(issue_select!(), "WHERE i.repo_id = ?1 AND i.number = ?2"))
            .bind(repo_id)
            .bind(number)
            .fetch_optional(&self.db)
            .await?)
    }

    /// Issues or pull requests, newest first. `open` selects open ones,
    /// or closed (and merged) ones; `None` both.
    pub async fn issues(
        &self,
        repo_id: i64,
        pulls: bool,
        open: Option<bool>,
        filter: IssueFilter,
        offset: i64,
        limit: i64,
    ) -> Result<Vec<Issue>> {
        Ok(sqlx::query_as(concat!(
            issue_select!(),
            "WHERE i.repo_id = ?1 AND i.is_pull = ?2 AND (?3 IS NULL OR (i.state = 'open') = ?3) AND ",
            filtered!(),
            " ORDER BY i.number DESC LIMIT ?4 OFFSET ?5"
        ))
        .bind(repo_id)
        .bind(pulls)
        .bind(open)
        .bind(limit)
        .bind(offset)
        .bind(filter.label)
        .bind(filter.assignee)
        .bind(filter.milestone)
        .bind(filter.review_requested)
        .fetch_all(&self.db)
        .await?)
    }

    /// Open and closed counts for a filtered list.
    pub async fn filtered_counts(&self, repo_id: i64, pulls: bool, filter: IssueFilter) -> Result<(i64, i64)> {
        Ok(sqlx::query_as(concat!(
            "SELECT COALESCE(SUM(i.state = 'open'), 0), COALESCE(SUM(i.state != 'open'), 0)
             FROM issues i WHERE i.repo_id = ?1 AND i.is_pull = ?2 AND ?3 = ?3 AND ?4 = ?4 AND ?5 = ?5 AND ",
            filtered!()
        ))
        .bind(repo_id)
        .bind(pulls)
        .bind(0)
        .bind(0)
        .bind(0)
        .bind(filter.label)
        .bind(filter.assignee)
        .bind(filter.milestone)
        .bind(filter.review_requested)
        .fetch_one(&self.db)
        .await?)
    }

    pub async fn issue_counts(&self, repo_id: i64) -> Result<IssueCounts> {
        let rows: Vec<(bool, bool, i64)> = sqlx::query_as(
            "SELECT is_pull, state = 'open', COUNT(*) FROM issues WHERE repo_id = ?1 GROUP BY 1, 2",
        )
        .bind(repo_id)
        .fetch_all(&self.db)
        .await?;
        let mut c = IssueCounts::default();
        for (pull, open, n) in rows {
            match (pull, open) {
                (false, true) => c.open_issues = n,
                (false, false) => c.closed_issues = n,
                (true, true) => c.open_pulls = n,
                (true, false) => c.closed_pulls = n,
            }
        }
        Ok(c)
    }

    /// All of them, events too. Pages show [`Core::timeline`].
    #[cfg(test)]
    pub(crate) async fn comments(&self, issue_id: i64) -> Result<Vec<Comment>> {
        Ok(sqlx::query_as(concat!(comment_select!("c.hunk"), "WHERE c.issue_id = ?1 ORDER BY c.id"))
            .bind(issue_id)
            .fetch_all(&self.db)
            .await?)
    }

    /// `limit` comments of these [kinds](Comment::kind) from `offset` on,
    /// oldest first. Replies have the `hunk` of the comment that started the
    /// thread.
    pub async fn comments_of(&self, issue_id: i64, kinds: &[&str], offset: i64, limit: i64) -> Result<Vec<Comment>> {
        Ok(sqlx::query_as(concat!(
            comment_select!("COALESCE(c.hunk, (SELECT first.hunk FROM comments first WHERE first.id = c.reply_to))"),
            "WHERE c.issue_id = ?1 AND c.kind IN (SELECT value FROM json_each(?4)) ORDER BY c.id LIMIT ?3 OFFSET ?2"
        ))
        .bind(issue_id)
        .bind(offset)
        .bind(limit)
        .bind(serde_json::to_string(kinds).map_err(anyhow::Error::from)?)
        .fetch_all(&self.db)
        .await?)
    }

    /// One comment, like [`comments_of`](Self::comments_of).
    pub async fn comment(&self, issue_id: i64, comment_id: i64) -> Result<Option<Comment>> {
        Ok(sqlx::query_as(concat!(
            comment_select!("COALESCE(c.hunk, (SELECT first.hunk FROM comments first WHERE first.id = c.reply_to))"),
            "WHERE c.issue_id = ?1 AND c.id = ?2"
        ))
        .bind(issue_id)
        .bind(comment_id)
        .fetch_optional(&self.db)
        .await?)
    }

    /// How many comments `issue` can have when `author` adds one.
    pub(crate) async fn most_comments(&self, issue: &Issue, author: &User) -> Result<i64> {
        if issue.comment_count < MAX_COMMENTS {
            return Ok(MAX_COMMENTS);
        }
        let repo = self.repo_by_id(issue.repo_id).await?.ok_or(Error::NotFound)?;
        let writer = self.access(&repo, Some(author)).await? >= Access::Write;
        Ok(if writer { 2 * MAX_COMMENTS } else { MAX_COMMENTS })
    }

    pub async fn add_comment(&self, issue: &Issue, author: &User, body: &str) -> Result<i64> {
        validate_comment(body)?;
        let most = self.most_comments(issue, author).await?;
        let mut tx = self.write_tx().await?;
        ensure_room(&mut *tx, issue.id, most).await?;
        let id = insert_comment(&mut tx, issue.id, Some(author.id), "comment", body).await?;
        tx.commit().await?;
        self.record(Activity::Comment { issue_id: issue.id, comment_id: id }).await;
        Ok(id)
    }

    /// Whether `user`, who may write to its repository if `writer`, may
    /// reopen a closed issue or pull request. The author of a pull request
    /// may only if they closed it: others closed it to refuse it.
    pub async fn may_reopen(&self, issue: &Issue, user: &User, writer: bool) -> Result<bool> {
        if writer || !issue.is_author(user) || !issue.is_pull {
            return Ok(writer || issue.is_author(user));
        }
        let closed: Option<(Option<i64>,)> = sqlx::query_as(
            "SELECT author_id FROM comments WHERE issue_id = ?1 AND kind = 'closed' ORDER BY id DESC LIMIT 1",
        )
        .bind(issue.id)
        .fetch_optional(&self.db)
        .await?;
        Ok(closed.is_none_or(|(by,)| by == Some(user.id)))
    }

    /// Closes or reopens an issue or pull request, recording who did it.
    /// Merged pull requests can't be reopened.
    pub async fn set_issue_open(&self, issue: &Issue, actor: &User, open: bool) -> Result<()> {
        if issue.state == "merged" || issue.is_open() == open {
            return Ok(());
        }
        if open && issue.is_pull {
            let repo = self.repo_by_id(issue.repo_id).await?.ok_or(Error::NotFound)?;
            let writer = self.access(&repo, Some(actor)).await? >= Access::Write;
            if !self.may_reopen(issue, actor, writer).await? {
                return invalid("Only people who can push here can reopen a pull request that somebody else closed.");
            }
        }
        let next_state = if open { "open" } else { "closed" };
        let mut tx = self.write_tx().await?;
        let done = sqlx::query(
            "UPDATE issues SET state = ?2, closed_at = ?3 WHERE id = ?1 AND state != 'merged' AND state != ?2",
        )
        .bind(issue.id)
        .bind(next_state)
        .bind((!open).then(now))
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 0 {
            return Ok(());
        }
        // Also when it's opened again, in case it was turned on at the same
        // moment as it was closed.
        if issue.is_pull {
            crate::auto_merge::clear_auto_merge(&mut tx, issue.id).await?;
        }
        insert_comment(&mut tx, issue.id, Some(actor.id), if open { "reopened" } else { "closed" }, "").await?;
        tx.commit().await?;
        let action = if open { IssueAction::Reopened } else { IssueAction::Closed };
        self.record(Activity::Issue { issue_id: issue.id, actor: Some(actor.id), action }).await;
        // While it was closed, nobody looked for new commits.
        if open && issue.is_pull
            && let Some(pull) = self.pull(issue.id).await?
        {
            self.sync_pull_soon(issue, &pull.base_ref, pull.head_repo_id.unwrap_or(issue.repo_id));
        }
        self.move_cards_of(issue.id, open, Some(actor.id)).await
    }

    /// Changes the title, the description or both. If somebody else changed
    /// them since `actor` saw them (`seen` is their [`Issue::digest`] then),
    /// that's a conflict.
    pub async fn edit_issue(
        &self,
        issue: &Issue,
        actor: &User,
        title: Option<&str>,
        body: Option<&str>,
        seen: Option<&str>,
    ) -> Result<()> {
        let mut tx = self.write_tx().await?;
        ensure_issue_unarchived(&mut *tx, issue.id).await?;
        let (old_title, old_body): (String, String) =
            sqlx::query_as(concat!("SELECT title, ", shown_text!("body"), " FROM issues WHERE id = ?1"))
                .bind(issue.id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(Error::NotFound)?;
        // What isn't different isn't touched, and can be longer than what
        // people write: it may have been imported.
        let title = title.map(one_line).filter(|title| *title != old_title);
        let body = body.map(str::trim_end).filter(|body| !same_text(&old_body, body));
        if title.is_none() && body.is_none() {
            return Ok(());
        }
        validate_issue(title.as_deref(), body)?;
        unchanged(seen, &digest(&[&old_title, &old_body]))?;
        sqlx::query(
            "UPDATE issues SET title = COALESCE(?2, title), updated_at = ?4, body = COALESCE(?3, body),
                edited_by = IIF(?3 IS NULL, edited_by, ?5), edited_at = IIF(?3 IS NULL, edited_at, ?4) WHERE id = ?1",
        )
        .bind(issue.id)
        .bind(&title)
        .bind(body)
        .bind(now())
        .bind(actor.id)
        .execute(&mut *tx)
        .await?;
        let action = IssueAction::Edited { title: title.is_some().then(|| old_title.clone()), body: body.map(|_| old_body) };
        if let Some(title) = title {
            let last = last_entry(&mut tx, issue.id, actor.id, "renamed").await?;
            let last = last.and_then(|(id, body)| Some((id, serde_json::from_str::<Renamed>(&body).ok()?.from)));
            match last {
                // It's what it was before.
                Some((id, first)) if first == title => {
                    sqlx::query("DELETE FROM comments WHERE id = ?1").bind(id).execute(&mut *tx).await?;
                }
                last => {
                    let (last, from) = last.map_or((None, old_title), |(id, first)| (Some(id), first));
                    put_entry(&mut tx, issue.id, actor.id, "renamed", last, &Renamed { from, to: title }).await?;
                }
            }
        }
        tx.commit().await?;
        self.record(Activity::Issue { issue_id: issue.id, actor: Some(actor.id), action }).await;
        Ok(())
    }

    /// Changes a comment; `seen` is as for [`edit_issue`](Self::edit_issue).
    pub async fn edit_comment(&self, comment: &Comment, actor: &User, body: &str, seen: Option<&str>) -> Result<()> {
        validate_comment(body)?;
        let body = body.trim_end();
        let mut tx = self.write_tx().await?;
        ensure_issue_unarchived(&mut *tx, comment.issue_id).await?;
        let (old,): (String,) = sqlx::query_as(concat!(
            "SELECT ",
            shown_text!("body"),
            " FROM comments WHERE id = ?1 AND kind IN ('comment', 'inline')"
        ))
        .bind(comment.id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::NotFound)?;
        if same_text(&old, body) {
            return Ok(());
        }
        unchanged(seen, &digest(&[&old]))?;
        sqlx::query("UPDATE comments SET body = ?2, updated_at = ?3, edited_by = ?4 WHERE id = ?1")
            .bind(comment.id)
            .bind(body)
            .bind(now())
            .bind(actor.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let change = CommentChange::Edited { from: old };
        self.record(Activity::CommentChanged { comment: Box::new(comment.clone()), actor: actor.id, change }).await;
        Ok(())
    }

    /// Deletes a comment. If others replied to it on a line of a pull
    /// request's diff, their thread starts with the first reply from then
    /// on.
    pub async fn delete_comment(&self, comment: &Comment, actor: &User) -> Result<()> {
        let mut tx = self.write_tx().await?;
        ensure_issue_unarchived(&mut *tx, comment.issue_id).await?;
        let (first,): (Option<i64>,) = sqlx::query_as("SELECT MIN(id) FROM comments WHERE reply_to = ?1")
            .bind(comment.id)
            .fetch_one(&mut *tx)
            .await?;
        if let Some(first) = first {
            sqlx::query("UPDATE comments SET reply_to = ?2 WHERE reply_to = ?1")
                .bind(comment.id)
                .bind(first)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "UPDATE comments SET reply_to = NULL, hunk = (SELECT c.hunk FROM comments c WHERE c.id = ?1)
                 WHERE id = ?2",
            )
            .bind(comment.id)
            .bind(first)
            .execute(&mut *tx)
            .await?;
        }
        let deleted = sqlx::query("DELETE FROM comments WHERE id = ?1 AND kind IN ('comment', 'inline')")
            .bind(comment.id)
            .execute(&mut *tx)
            .await?;
        if deleted.rows_affected() == 0 {
            // Somebody else was faster.
            return Ok(());
        }
        touch(&mut tx, comment.issue_id).await?;
        if comment.author_id != Some(actor.id) {
            let of = comment.author.clone().or_else(|| comment.original_author.clone()).unwrap_or_default();
            let last = last_entry(&mut tx, comment.issue_id, actor.id, "comment_deleted").await?;
            let more = last.and_then(|(id, body)| Some((id, serde_json::from_str::<Deleted>(&body).ok().filter(|d| d.of == of)?.count)));
            let count = more.map_or(0, |(_, count)| count) + 1;
            put_entry(&mut tx, comment.issue_id, actor.id, "comment_deleted", more.map(|(id, _)| id), &Deleted { of, count }).await?;
        }
        tx.commit().await?;
        let change = CommentChange::Deleted;
        self.record(Activity::CommentChanged { comment: Box::new(comment.clone()), actor: actor.id, change }).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HookOwner;

    #[tokio::test]
    async fn issue_lifecycle() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let other = core.create_repo(&ada, "other", "", false).await.unwrap();

        assert!(core.create_issue(repo.id, &bob, "  ", "").await.is_err());
        let first = core.create_issue(repo.id, &bob, "It crashes", "Steps…").await.unwrap();
        let second = core.create_issue(repo.id, &ada, "Docs", "").await.unwrap();
        let elsewhere = core.create_issue(other.id, &ada, "Other", "").await.unwrap();
        assert_eq!((first.number, second.number, elsewhere.number), (1, 2, 1));
        assert_eq!(first.author.as_deref(), Some("bob"));
        assert!(first.is_author(&bob) && !first.is_author(&ada));

        assert!(core.add_comment(&first, &ada, " ").await.is_err());
        let c = core.add_comment(&first, &ada, "Thanks!").await.unwrap();
        core.set_issue_open(&first, &ada, false).await.unwrap();
        let first = core.issue(repo.id, 1).await.unwrap().unwrap();
        assert_eq!((first.state.as_str(), first.comment_count), ("closed", 1));
        let kinds: Vec<String> = core.comments(first.id).await.unwrap().into_iter().map(|c| c.kind).collect();
        assert_eq!(kinds, ["comment", "closed"]);

        let counts = core.issue_counts(repo.id).await.unwrap();
        assert_eq!((counts.open_issues, counts.closed_issues), (1, 1));
        let all = IssueFilter::default();
        assert_eq!(core.issues(repo.id, false, Some(true), all, 0, 10).await.unwrap()[0].number, 2);
        assert_eq!(core.issues(repo.id, false, Some(false), all, 0, 10).await.unwrap()[0].number, 1);
        assert_eq!(core.filtered_counts(repo.id, false, all).await.unwrap(), (1, 1));
        let bug = core.label_by_name(repo.id, "bug").await.unwrap().unwrap();
        core.set_issue_labels(&first, &ada, &[bug.id]).await.unwrap();
        let bugs = IssueFilter { label: Some(bug.id), ..all };
        assert_eq!(core.filtered_counts(repo.id, false, bugs).await.unwrap(), (0, 1));
        assert_eq!(core.issues(repo.id, false, Some(false), bugs, 0, 10).await.unwrap()[0].number, 1);
        assert!(core.issues(repo.id, false, Some(true), bugs, 0, 10).await.unwrap().is_empty());
        core.set_assignees(&repo, &second, &ada, &[ada.id]).await.unwrap();
        let mine = IssueFilter { assignee: Some(ada.id), ..all };
        assert_eq!(core.filtered_counts(repo.id, false, mine).await.unwrap(), (1, 0));

        let comment = core.comment(first.id, c).await.unwrap().unwrap();
        core.edit_comment(&comment, &ada, "Thanks a lot!", None).await.unwrap();
        assert_eq!(core.comment(first.id, c).await.unwrap().unwrap().body, "Thanks a lot!");
        core.delete_comment(&comment, &ada).await.unwrap();
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().comment_count, 0);

        core.edit_issue(&first, &bob, Some("It crashes on start"), Some("More detail"), None).await.unwrap();
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().title, "It crashes on start");

        // Deleting the author keeps the issue.
        sqlx::query("DELETE FROM users WHERE id = ?1").bind(bob.id).execute(&core.db).await.unwrap();
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().author, None);
    }

    #[tokio::test]
    async fn who_changed_what() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let issue = core.create_issue(repo.id, &bob, "Crash", "On start\n\nSince v2").await.unwrap();
        let hook = core
            .create_webhook(HookOwner::Repo(repo.id), "https://example.com/hook", "", &["issues".into(), "issue_comment".into()], true)
            .await
            .unwrap();
        let sent = async || {
            let newest = core.deliveries(hook.id, 1).await.unwrap().remove(0);
            let payload = core.delivery(hook.id, newest.id).await.unwrap().unwrap().payload;
            (newest.action, serde_json::from_str::<serde_json::Value>(&payload).unwrap())
        };
        let now = async || core.issue(repo.id, 1).await.unwrap().unwrap();
        let entries = async || core.comments(issue.id).await.unwrap();
        // What bob was told last, and by whom it was done.
        let told = async || {
            let mut inbox = core.notifications(bob.id, true, 0, 1).await.unwrap();
            core.mark_all_read(bob.id).await.unwrap();
            inbox.pop().map(|n| (n.activity, n.actor.unwrap()))
        };

        // The author's own changes.
        assert_eq!(now().await.edited(), Edited::No);
        core.edit_issue(&issue, &bob, Some("Crash"), Some("On start\r\n\r\nSince v2"), None).await.unwrap();
        assert_eq!((now().await.edited(), sent().await.0.as_str()), (Edited::No, ""), "only the line breaks differ");
        core.edit_issue(&issue, &bob, Some("Crash"), Some("On start"), None).await.unwrap();
        assert_eq!((now().await.edited(), told().await), (Edited::Yes, None));
        let (action, payload) = sent().await;
        assert_eq!((action.as_str(), &payload["changes"]), ("edited", &serde_json::json!({ "body": { "from": "On start\n\nSince v2" } })));
        assert_eq!(payload["issue"]["edited_by"]["login"], "bob");

        // Somebody else's.
        core.edit_issue(&now().await, &ada, Some("Crash"), Some("I love ada"), None).await.unwrap();
        assert_eq!(now().await.edited(), Edited::By(Some("ada")));
        assert_eq!(told().await, Some(("changed your description".into(), "ada".into())));
        assert!(entries().await.is_empty());

        // Changed titles are in the conversation, several in a row as one.
        for (title, entry) in [("It crashes", Some("It crashes")), ("It crashes!", Some("It crashes!")), ("Crash", None)] {
            core.edit_issue(&now().await, &ada, Some(title), Some("I love ada"), None).await.unwrap();
            let all = entries().await;
            assert_eq!(all.last().map(|c| c.from_to().unwrap()), entry.map(|to| ("Crash".into(), to.into())));
            assert!(all.len() < 2 && all.iter().all(|c| c.author.as_deref() == Some("ada")));
            assert_eq!(told().await, Some(("changed the title".into(), "ada".into())));
        }
        core.edit_issue(&now().await, &ada, Some("Crash on start"), Some("I love ada"), None).await.unwrap();
        core.edit_issue(&now().await, &bob, Some("It crashes"), Some("On start"), None).await.unwrap();
        let titles: Vec<_> = entries().await.iter().map(|c| c.from_to().unwrap()).collect();
        assert_eq!(titles, [("Crash".into(), "Crash on start".into()), ("Crash on start".into(), "It crashes".into())]);
        let (_, payload) = sent().await;
        assert_eq!(payload["changes"], serde_json::json!({ "title": { "from": "Crash on start" }, "body": { "from": "I love ada" } }));
        assert_eq!(now().await.edited(), Edited::Yes);
        told().await;

        // Comments.
        let mut ids = Vec::new();
        for text in ["One", "Two", "Three"] {
            ids.push(core.add_comment(&issue, &bob, text).await.unwrap());
        }
        let comment = async |n: usize| core.comment(issue.id, ids[n]).await.unwrap().unwrap();
        assert_eq!(comment(0).await.edited(), Edited::No);
        core.edit_comment(&comment(0).await, &bob, "One!", None).await.unwrap();
        assert_eq!((comment(0).await.edited(), told().await), (Edited::Yes, None));
        core.edit_comment(&comment(0).await, &ada, "One for ada", None).await.unwrap();
        assert_eq!(comment(0).await.edited(), Edited::By(Some("ada")));
        assert_eq!(told().await, Some(("changed your comment".into(), "ada".into())));
        let (action, payload) = sent().await;
        assert_eq!((action.as_str(), &payload["changes"]["body"]["from"]), ("edited", &"One!".into()));
        assert_eq!((&payload["comment"]["body"], &payload["comment"]["edited_by"]["login"]), (&"One for ada".into(), &"ada".into()));
        assert_eq!((&payload["comment"]["user"]["login"], &payload["sender"]["login"]), (&"bob".into(), &"ada".into()));

        // Whoever deletes their own leaves nothing behind.
        core.delete_comment(&comment(2).await, &bob).await.unwrap();
        assert_eq!((entries().await.len(), told().await, sent().await.0.as_str()), (4, None, "deleted"));
        let (first, second) = (comment(0).await, comment(1).await);
        for (comment, count) in [(&first, 1), (&second, 2)] {
            core.delete_comment(comment, &ada).await.unwrap();
            // At the same time as somebody else.
            core.delete_comment(comment, &ada).await.unwrap();
            let all = entries().await;
            let last = all.last().unwrap();
            assert_eq!((last.deleted(), last.author.as_deref()), (Some(("bob".into(), count)), Some("ada")));
            assert_eq!(told().await, Some(("deleted your comment".into(), "ada".into())));
        }
        assert_eq!((entries().await.len(), now().await.comment_count), (3, 0));
        assert_eq!(sent().await.1["comment"]["body"], "Two");

        // Accounts that are gone.
        let by = |author, by, name| Edited::new(true, author, by, name);
        assert_eq!(by(Some(1), Some(2), None), Edited::By(None));
        assert_eq!([by(None, Some(2), None), by(Some(1), None, None), by(Some(1), Some(1), Some("ada"))], [Edited::Yes; 3]);
        assert_eq!(by(None, Some(2), Some("ada")), Edited::By(Some("ada")), "imported");
    }

    #[tokio::test]
    async fn two_people_change_a_text() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        // Also a text of which only the beginning is shown.
        for body in ["On start".into(), "x".repeat(300_000)] {
            let issue = core.create_issue(repo.id, &bob, "Crash", "").await.unwrap();
            sqlx::query("UPDATE issues SET body = ?2 WHERE id = ?1").bind(issue.id).bind(&body).execute(&core.db).await.unwrap();
            let seen = core.issue(repo.id, issue.number).await.unwrap().unwrap();
            core.edit_issue(&seen, &ada, Some("Crash"), Some("Since v2"), Some(&seen.digest())).await.unwrap();
            for (title, body) in [("Crash!", "On start"), ("Crash", "On start, always")] {
                let refused = core.edit_issue(&seen, &bob, Some(title), Some(body), Some(&seen.digest())).await;
                assert!(matches!(refused, Err(Error::Conflict(_))));
            }
            // It says that already.
            core.edit_issue(&seen, &bob, Some("Crash"), Some("Since v2"), Some(&seen.digest())).await.unwrap();
            let now = core.issue(repo.id, issue.number).await.unwrap().unwrap();
            assert_eq!((now.title.as_str(), now.body.as_str()), ("Crash", "Since v2"));
            core.edit_issue(&now, &bob, Some("Crash"), Some("Since v2, always"), Some(&now.digest())).await.unwrap();

            let id = core.add_comment(&issue, &bob, "Hm").await.unwrap();
            sqlx::query("UPDATE comments SET body = ?2 WHERE id = ?1").bind(id).bind(&body).execute(&core.db).await.unwrap();
            let seen = core.comment(issue.id, id).await.unwrap().unwrap();
            core.edit_comment(&seen, &bob, "Me too", Some(&seen.digest())).await.unwrap();
            assert!(matches!(core.edit_comment(&seen, &ada, "No", Some(&seen.digest())).await, Err(Error::Conflict(_))));
            core.edit_comment(&seen, &ada, "Me too", Some(&seen.digest())).await.unwrap();
            core.edit_comment(&seen, &ada, "No", None).await.unwrap();
            core.delete_comment(&seen, &ada).await.unwrap();
            assert!(matches!(core.edit_comment(&seen, &bob, "Yes", None).await, Err(Error::NotFound)));
        }
        assert_ne!(digest(&["ab", "c"]), digest(&["a", "bc"]));
    }

    /// Of those who change a text at the same moment, one does, and the
    /// others hear of it.
    #[tokio::test]
    async fn changes_at_the_same_moment() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let one_did = |results: [Result<()>; 3]| {
            let done = results.iter().filter(|done| done.is_ok()).count();
            let refused = results.iter().filter(|done| matches!(done, Err(Error::Conflict(_)))).count();
            assert_eq!((done, refused), (1, 2), "{results:?}");
        };

        let issue = core.create_issue(repo.id, &ada, "Crash", "On start").await.unwrap();
        let seen = issue.digest();
        let edit = |text: &'static str| core.edit_issue(&issue, &ada, None, Some(text), Some(&seen));
        one_did(tokio::join!(edit("a"), edit("b"), edit("c")).into());

        let id = core.create_milestone(repo.id, "v1", "First", None).await.unwrap();
        let seen = core.milestone(repo.id, id).await.unwrap().unwrap().digest();
        let edit = |text: &'static str| core.edit_milestone(repo.id, id, "v1", text, None, Some(&seen));
        one_did(tokio::join!(edit("a"), edit("b"), edit("c")).into());
        // Sent twice, it's the same as once.
        let now = core.milestone(repo.id, id).await.unwrap().unwrap();
        core.edit_milestone(repo.id, id, " v1 ", &format!("{}\r\n", now.description), None, Some(&seen)).await.unwrap();

        let board = core.create_project(crate::ProjectOwner::Repo(repo.id), &ada, "Plan", "First", true).await.unwrap();
        let seen = board.digest();
        let edit = |text: &'static str| core.edit_project(&board, "Plan", text, &ada, Some(&seen));
        one_did(tokio::join!(edit("a"), edit("b"), edit("c")).into());
        let column = core.project_columns(board.id).await.unwrap()[0].id;
        let card = core.add_note_card(&board, column, "Tea", &ada).await.unwrap();
        let seen = digest(&["Tea"]);
        let edit = |text: &'static str| core.edit_note_card(&board, card, text, &ada, Some(&seen));
        one_did(tokio::join!(edit("a"), edit("b"), edit("c")).into());

        let file = crate::FileWrite { path: "a".into(), content: Some(b"a".to_vec()), from: None, new: true };
        let first = crate::FileEdit { branch: "main".into(), base: None, new_branch: None, message: "a".into(), files: vec![file] };
        core.commit_file_edit(&repo, &ada, first).await.unwrap();
        let release = core.create_release(&repo, &ada, "v1", "main", "One", "First", false, false).await.unwrap();
        let seen = release.digest();
        let edit = async |text: &'static str| core.edit_release(&release, &ada, None, Some(text), None, Some(&seen)).await.map(drop);
        one_did(tokio::join!(edit("a"), edit("b"), edit("c")).into());
    }

    #[tokio::test]
    async fn titles_are_one_line() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "A\nB", false).await.unwrap();
        assert_eq!(repo.description, "A B");
        let title = "\u{1}Subject\r\n\nCo-authored-by: X\0\u{2028}y\n";
        let issue = core.create_issue(repo.id, &ada, title, "").await.unwrap();
        assert_eq!(issue.title, "Subject   Co-authored-by: X  y");
        for bad in ["\0", " \n ", &"ж".repeat(257)] {
            assert!(core.create_issue(repo.id, &ada, bad, "").await.is_err());
            assert!(core.edit_issue(&issue, &ada, Some(bad), Some(""), None).await.is_err());
        }
        // Only one of the two.
        core.edit_issue(&issue, &ada, None, Some("Text"), None).await.unwrap();
        core.edit_issue(&issue, &ada, Some("Subject"), None, None).await.unwrap();
        let now = core.issue(repo.id, 1).await.unwrap().unwrap();
        assert_eq!((now.title.as_str(), now.body.as_str()), ("Subject", "Text"));
        // Characters, not bytes.
        let long = "ж".repeat(256);
        core.edit_issue(&issue, &ada, Some(&format!("{long}\n")), Some(""), None).await.unwrap();
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().title, long);
        assert_eq!(core.create_token(ada.id, &"ж".repeat(100), false, false, false, None).await.unwrap().0.name.chars().count(), 100);

        // Other names.
        core.save_label(repo.id, None, "a\nb", "red", "c\td").await.unwrap();
        assert_eq!(core.label_by_name(repo.id, "a b").await.unwrap().unwrap().description, "c d");
        assert!(core.save_label(repo.id, None, "\0", "red", "").await.is_err());
        let milestone = core.create_milestone(repo.id, "v1\n", "Two\nlines", None).await.unwrap();
        let milestone = core.milestone(repo.id, milestone).await.unwrap().unwrap();
        assert_eq!((milestone.title.as_str(), milestone.description.as_str()), ("v1", "Two\nlines"));
        let board = core.create_project(crate::ProjectOwner::Repo(repo.id), &ada, "Road\nmap", "", false).await.unwrap();
        core.add_project_column(&board, "To\ndo", &ada).await.unwrap();
        assert_eq!((board.title.as_str(), core.project_columns(board.id).await.unwrap()[0].name.as_str()), ("Road map", "To do"));
    }

    /// Imported texts can be longer than those that people write, and longer
    /// than what's shown of them. They stay when something else is changed.
    #[tokio::test]
    async fn long_texts_stay() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let id = core.create_issue(repo.id, &ada, "Crash", "").await.unwrap().id;
        let file = crate::FileWrite { path: "a".into(), content: Some(b"a".to_vec()), from: None, new: true };
        let first = crate::FileEdit { branch: "main".into(), base: None, new_branch: None, message: "a".into(), files: vec![file] };
        core.commit_file_edit(&repo, &ada, first).await.unwrap();
        let release = core.create_release(&repo, &ada, "v1", "main", "", "", false, false).await.unwrap();
        for len in [150_000, 400_000] {
            let long = "x".repeat(len);
            sqlx::query("UPDATE issues SET body = ?1").bind(&long).execute(&core.db).await.unwrap();
            sqlx::query("UPDATE releases SET notes = ?1").bind(&long).execute(&core.db).await.unwrap();
            let title = format!("{len}");
            // As the forms send it: all that they show.
            let issue = core.issue(repo.id, 1).await.unwrap().unwrap();
            core.edit_issue(&issue, &ada, Some(&title), Some(&issue.body), Some(&issue.digest())).await.unwrap();
            let shown = core.release(repo.id, release.id).await.unwrap().unwrap();
            let edited = core.edit_release(&shown, &ada, Some(&title), Some(&shown.notes), Some(true), Some(&shown.digest())).await.unwrap();
            assert_eq!((edited.title, edited.notes, edited.prerelease), (title.clone(), shown.notes.clone(), true));
            let stored: (String, String, String) =
                sqlx::query_as("SELECT title, body, (SELECT notes FROM releases) FROM issues WHERE id = ?1").bind(id).fetch_one(&core.db).await.unwrap();
            assert!(stored == (title, long.clone(), long), "{len}");
            // Others have to fit.
            let other = "y".repeat(len);
            let err = core.edit_issue(&issue, &ada, None, Some(&other), None).await.unwrap_err();
            assert!(matches!(err, Error::Invalid(_)), "{err:?}");
            let err = core.edit_release(&shown, &ada, None, Some(&other), None, None).await.unwrap_err();
            assert!(matches!(err, Error::Invalid(_)), "{err:?}");
        }
    }

    #[tokio::test]
    async fn reopening_pull_requests() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        core.create_issue(repo.id, &bob, "Issue", "").await.unwrap();
        core.create_issue(repo.id, &bob, "Pull request", "").await.unwrap();
        // They need branches; the flag is enough here.
        sqlx::query("UPDATE issues SET is_pull = 1 WHERE number = 2").execute(&core.db).await.unwrap();
        // Who closed it, and whether Bob may reopen it.
        for (number, closer, may) in [(1, &ada, true), (1, &bob, true), (2, &bob, true), (2, &ada, false)] {
            let issue = async || core.issue(repo.id, number).await.unwrap().unwrap();
            core.set_issue_open(&issue().await, closer, false).await.unwrap();
            let closed = issue().await;
            assert!(!closed.is_open());
            assert_eq!(core.may_reopen(&closed, &bob, false).await.unwrap(), may);
            assert_eq!(core.set_issue_open(&closed, &bob, true).await.is_ok(), may, "{number} closed by {}", closer.username);
            assert_eq!(issue().await.is_open(), may);
            core.set_issue_open(&issue().await, &ada, true).await.unwrap();
            assert!(issue().await.is_open());
        }
    }
}
