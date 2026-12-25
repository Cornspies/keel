//! Issues and their comments. Pull requests are issues too (`is_pull`);
//! see `pulls.rs` for what they add.

use sqlx::SqliteConnection;

use crate::activity::{Activity, IssueAction};
use crate::{Access, Core, Error, Result, User, invalid, now};

const MAX_TITLE: usize = 256;
const MAX_BODY: usize = 65_536;
/// Comments an issue or pull request can have, as on GitHub.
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
}

impl Issue {
    pub fn is_open(&self) -> bool {
        self.state == "open"
    }

    pub fn is_author(&self, user: &User) -> bool {
        self.author_id == Some(user.id)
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
    /// (the body is why, if keel did it).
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

macro_rules! issue_select {
    () => {
        concat!(
            "SELECT i.id, i.repo_id, i.number, i.author_id, u.username AS author, i.title, ",
            shown_text!("i.body"),
            " AS body,
            i.is_pull, i.state, i.comment_count, i.created_at, i.updated_at, i.closed_at, i.original_author,
            i.is_pull AND EXISTS (SELECT 1 FROM pull_requests p WHERE p.issue_id = i.id AND p.is_draft) AS is_draft
         FROM issues i LEFT JOIN users u ON u.id = i.author_id "
        )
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
            " AS hunk, c.reply_to, c.dismissed_at, c.original_author
             FROM comments c LEFT JOIN users u ON u.id = c.author_id "
        )
    };
}
pub(crate) use comment_select;

/// `text` on one line: line breaks and other control characters, which names
/// and titles can't have, become spaces.
pub(crate) fn one_line(text: &str) -> String {
    let breaks = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');
    text.trim().replace(breaks, " ")
}

/// Whether an issue or pull request can have this title and text.
pub fn validate_issue(title: &str, body: &str) -> Result<()> {
    if title.trim().is_empty() || title.len() > MAX_TITLE {
        return invalid(format!("Titles are 1–{MAX_TITLE} characters."));
    }
    if body.len() > MAX_BODY {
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

/// Inserts an issue with the next number in the repository. A single
/// statement, so concurrent inserts can't pick the same number.
pub(crate) const ARCHIVED: &str = "This repository is archived, so it’s read-only.";

/// Refuses changes to an archived repository's issues and pull requests.
pub(crate) async fn ensure_unarchived<'c>(db: impl sqlx::SqliteExecutor<'c>, repo_id: i64) -> Result<()> {
    let archived: Option<(bool,)> = sqlx::query_as("SELECT archived_at IS NOT NULL FROM repositories WHERE id = ?1")
        .bind(repo_id)
        .fetch_optional(db)
        .await?;
    if archived.is_some_and(|(a,)| a) { invalid(ARCHIVED) } else { Ok(()) }
}

/// [`ensure_unarchived`] for the repository of an issue.
pub(crate) async fn ensure_issue_unarchived<'c>(db: impl sqlx::SqliteExecutor<'c>, issue_id: i64) -> Result<()> {
    let archived: Option<(bool,)> = sqlx::query_as(
        "SELECT r.archived_at IS NOT NULL FROM issues i JOIN repositories r ON r.id = i.repo_id WHERE i.id = ?1",
    )
    .bind(issue_id)
    .fetch_optional(db)
    .await?;
    if archived.is_some_and(|(a,)| a) { invalid(ARCHIVED) } else { Ok(()) }
}

pub(crate) async fn insert_issue(
    conn: &mut SqliteConnection,
    repo_id: i64,
    author: &User,
    title: &str,
    body: &str,
    is_pull: bool,
) -> Result<(i64, i64)> {
    validate_issue(title, body)?;
    ensure_unarchived(&mut *conn, repo_id).await?;
    let now = now();
    Ok(sqlx::query_as(
        "INSERT INTO issues (repo_id, number, author_id, title, body, is_pull, created_at, updated_at)
         VALUES (?1, (SELECT COALESCE(MAX(number), 0) + 1 FROM issues WHERE repo_id = ?1),
                 ?2, ?3, ?4, ?5, ?6, ?6)
         RETURNING id, number",
    )
    .bind(repo_id)
    .bind(author.id)
    .bind(title.trim())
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

/// Refuses another comment on an issue that has as many as it can have.
pub(crate) async fn ensure_room<'c>(db: impl sqlx::SqliteExecutor<'c>, issue_id: i64) -> Result<()> {
    let full: Option<(bool,)> = sqlx::query_as("SELECT comment_count >= ?2 FROM issues WHERE id = ?1")
        .bind(issue_id)
        .bind(MAX_COMMENTS)
        .fetch_optional(db)
        .await?;
    match full {
        Some((true,)) => invalid(format!("There are {MAX_COMMENTS} comments here, and no room for more. Open a new issue and link to this one.")),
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

    /// `limit` comments from `offset` on, oldest first: no events, reviews
    /// or comments on lines.
    pub async fn plain_comments(&self, issue_id: i64, offset: i64, limit: i64) -> Result<Vec<Comment>> {
        Ok(sqlx::query_as(concat!(
            comment_select!("c.hunk"),
            "WHERE c.issue_id = ?1 AND c.kind = 'comment' ORDER BY c.id LIMIT ?3 OFFSET ?2"
        ))
        .bind(issue_id)
        .bind(offset)
        .bind(limit)
        .fetch_all(&self.db)
        .await?)
    }

    /// One comment; if it's a reply, with the `hunk` of the comment that
    /// started the thread.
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

    pub async fn add_comment(&self, issue: &Issue, author: &User, body: &str) -> Result<i64> {
        validate_comment(body)?;
        let mut tx = self.write_tx().await?;
        ensure_room(&mut *tx, issue.id).await?;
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
            && let Some(head_repo) = pull.head_repo_id
        {
            self.sync_branch_soon(head_repo, pull.head_ref);
        }
        self.move_cards_of(issue.id, open, Some(actor.id)).await
    }

    pub async fn edit_issue(&self, issue: &Issue, actor: &User, title: &str, body: &str) -> Result<()> {
        validate_issue(title, body)?;
        ensure_issue_unarchived(&self.db, issue.id).await?;
        sqlx::query("UPDATE issues SET title = ?2, body = ?3, updated_at = ?4 WHERE id = ?1")
            .bind(issue.id)
            .bind(title.trim())
            .bind(body.trim_end())
            .bind(now())
            .execute(&self.db)
            .await?;
        self.record(Activity::Issue { issue_id: issue.id, actor: Some(actor.id), action: IssueAction::Edited }).await;
        Ok(())
    }

    pub async fn edit_comment(&self, comment: &Comment, body: &str) -> Result<()> {
        validate_comment(body)?;
        ensure_issue_unarchived(&self.db, comment.issue_id).await?;
        sqlx::query("UPDATE comments SET body = ?2, updated_at = ?3 WHERE id = ?1 AND kind IN ('comment', 'inline')")
            .bind(comment.id)
            .bind(body.trim_end())
            .bind(now())
            .execute(&self.db)
            .await?;
        Ok(())
    }

    /// Deletes a comment. If others replied to it on a line of a pull
    /// request's diff, their thread starts with the first reply from then
    /// on.
    pub async fn delete_comment(&self, comment: &Comment) -> Result<()> {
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
        sqlx::query("DELETE FROM comments WHERE id = ?1 AND kind IN ('comment', 'inline')")
            .bind(comment.id)
            .execute(&mut *tx)
            .await?;
        touch(&mut tx, comment.issue_id).await?;
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        core.edit_comment(&comment, "Thanks a lot!").await.unwrap();
        assert_eq!(core.comment(first.id, c).await.unwrap().unwrap().body, "Thanks a lot!");
        core.delete_comment(&comment).await.unwrap();
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().comment_count, 0);

        core.edit_issue(&first, &bob, "It crashes on start", "More detail").await.unwrap();
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().title, "It crashes on start");

        // Deleting the author keeps the issue.
        sqlx::query("DELETE FROM users WHERE id = ?1").bind(bob.id).execute(&core.db).await.unwrap();
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().author, None);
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
