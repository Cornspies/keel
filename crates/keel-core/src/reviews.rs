//! Code review on pull requests: comments on lines of the diff (with reply
//! threads), suggested changes, review requests and review verdicts.

use std::collections::HashMap;
use std::sync::Arc;

use keel_git::{Identity, Oid, RefChange, replace_line};

use crate::activity::{Activity, IssueAction};
use crate::issues::{ensure_issue_unarchived, ensure_room, insert_comment, touch, validate_comment};
use crate::labels::{Chosen, writers_and};
use crate::protection::pinned_head;
use crate::pulls::{Seen, ensure_open, other_base};
use crate::{Access, Behind, Comment, Core, Error, Issue, Repo, Result, User, conflict, invalid, now};

const MAX_REVIEWERS: usize = 10;

/// Part of a comment on a line of a diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommentPart<'a> {
    /// Lines of Markdown.
    Text(Vec<&'a str>),
    /// The lines to put in place of the one that was commented on, from a
    /// ```` ```suggestion ```` block. If there are none, it's to be deleted.
    Suggestion(Vec<&'a str>),
}

/// Takes a comment apart into text and up to `most` suggested changes; the
/// others stay in the text. What a comment looks like and what applying its
/// suggestion does both go by this.
pub fn comment_parts(body: &str, most: usize) -> Vec<CommentPart<'_>> {
    /// What a line may open a block of code with, or close it if nothing
    /// follows: so many backticks or tildes.
    struct Fence<'a> {
        mark: char,
        len: usize,
        info: &'a str,
    }
    fn fence(line: &str) -> Option<Fence<'_>> {
        let t = line.trim_start();
        let mark = t.chars().next().filter(|c| matches!(c, '`' | '~'))?;
        let len = t.len() - t.trim_start_matches(mark).len();
        let info = t[len..].trim();
        // ```like this``` isn't one.
        (len >= 3 && !(mark == '`' && info.contains('`'))).then_some(Fence { mark, len, info })
    }
    let lines: Vec<&str> = body.lines().collect();
    let fences: Vec<Option<Fence>> = lines.iter().map(|line| fence(line)).collect();
    // From how many on nothing closes a block. Without that, a comment with
    // thousands of fences would be searched to its end for each.
    let mut never = [('`', usize::MAX), ('~', usize::MAX)];
    let mut parts = Vec::new();
    let mut text = Vec::new();
    let (mut at, mut found) = (0, 0);
    while let Some(line) = lines.get(at) {
        let block = fences[at].as_ref().and_then(|open| {
            let (_, never) = never.iter_mut().find(|(mark, _)| *mark == open.mark)?;
            if open.len >= *never {
                return None;
            }
            let closes = |f: &Option<Fence>| f.as_ref().is_some_and(|f| f.info.is_empty() && f.mark == open.mark && f.len >= open.len);
            let end = fences[at + 1..].iter().position(closes);
            if end.is_none() {
                *never = open.len;
            }
            Some((open.info, at + 1 + end?))
        });
        match block {
            Some(("suggestion", end)) if found < most => {
                if !text.is_empty() {
                    parts.push(CommentPart::Text(std::mem::take(&mut text)));
                }
                parts.push(CommentPart::Suggestion(lines[at + 1..end].to_vec()));
                found += 1;
                at = end + 1;
            }
            // What's in another block is just shown.
            Some((_, end)) => {
                text.extend(&lines[at..=end]);
                at = end + 1;
            }
            None => {
                text.push(line);
                at += 1;
            }
        }
    }
    if !text.is_empty() {
        parts.push(CommentPart::Text(text));
    }
    parts
}

/// The first change that a comment suggests, which is the one that can be
/// applied: the lines to put in place of the one that was commented on.
pub fn suggestion(body: &str) -> Option<Vec<&str>> {
    comment_parts(body, 1).into_iter().find_map(|part| match part {
        CommentPart::Suggestion(lines) => Some(lines),
        CommentPart::Text(_) => None,
    })
}

/// SHA-256 hex digest of the comment's first [`suggestion`], so applying
/// from a stale page fails if the author edited the suggestion meanwhile.
pub fn suggestion_digest(body: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut sha = Sha256::new();
    for line in suggestion(body)? {
        sha.update(line.as_bytes());
        sha.update(b"\n");
    }
    Some(hex::encode(sha.finalize()))
}

/// Where an inline comment is made.
#[derive(Clone, Debug)]
pub struct InlineAnchor {
    /// The file as shown in the diff (its new path unless deleted).
    pub path: String,
    /// `true` for the new version of the file, `false` for the old one
    /// (deleted lines).
    pub new_side: bool,
    pub line: i64,
    /// The pull request's head when the comment was made.
    pub commit_id: Oid,
    /// The blob of `path` on that side, so later diffs can tell whether the
    /// line still says the same thing.
    pub blob_id: Oid,
    /// A few lines of diff ending at the commented line.
    pub hunk: String,
}

/// Longest line of an excerpt that's kept with a comment, in characters. A
/// line can be megabytes long, and every page with the comment shows it.
const MAX_HUNK_LINE: usize = 500;

/// `hunk` with its lines cut at [`MAX_HUNK_LINE`].
fn short_hunk(hunk: &str) -> String {
    let short = |line: &str| match line.char_indices().nth(MAX_HUNK_LINE) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_owned(),
    };
    hunk.split('\n').map(short).collect::<Vec<_>>().join("\n")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Approved,
    ChangesRequested,
}

impl Verdict {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "approve" | "approved" => Some(Self::Approved),
            "request_changes" | "changes_requested" => Some(Self::ChangesRequested),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ChangesRequested => "changes_requested",
        }
    }
}

/// Somebody's latest verdict on a pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewState {
    /// The review in the timeline.
    pub id: i64,
    /// Their username.
    pub by: String,
    pub verdict: Verdict,
    /// Which commit they looked at, if that's known.
    pub commit: Option<String>,
    /// Whether it counts for branch rules: if they can push to the
    /// repository, and didn't open the pull request themselves.
    pub counts: bool,
}

#[derive(sqlx::FromRow)]
struct ReviewRow {
    review_id: i64,
    verdict: String,
    commit_id: Option<String>,
    limited: bool,
    #[sqlx(flatten)]
    user: User,
}

impl Core {
    pub async fn add_inline_comment(
        &self,
        issue: &Issue,
        author: &User,
        anchor: &InlineAnchor,
        body: &str,
    ) -> Result<i64> {
        if !issue.is_pull {
            return Err(Error::NotFound);
        }
        validate_comment(body)?;
        let most = self.most_comments(issue, author).await?;
        let mut tx = self.write_tx().await?;
        ensure_issue_unarchived(&mut *tx, issue.id).await?;
        ensure_room(&mut *tx, issue.id, most).await?;
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO comments (issue_id, author_id, kind, body, created_at, updated_at,
                path, side, line, commit_id, blob_id, hunk)
             VALUES (?1, ?2, 'inline', ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?9, ?10) RETURNING id",
        )
        .bind(issue.id)
        .bind(author.id)
        .bind(body.trim_end())
        .bind(now())
        .bind(&anchor.path)
        .bind(if anchor.new_side { "new" } else { "old" })
        .bind(anchor.line)
        .bind(anchor.commit_id.to_string())
        .bind(anchor.blob_id.to_string())
        .bind(short_hunk(&anchor.hunk))
        .fetch_one(&mut *tx)
        .await?;
        touch(&mut tx, issue.id).await?;
        tx.commit().await?;
        self.record(Activity::Comment { issue_id: issue.id, comment_id: id }).await;
        Ok(id)
    }

    /// Replies to the thread of inline comment `to` (or of the comment it
    /// replies to).
    pub async fn reply_inline(&self, issue: &Issue, to: &Comment, author: &User, body: &str) -> Result<i64> {
        if to.kind != "inline" || to.issue_id != issue.id {
            return Err(Error::NotFound);
        }
        validate_comment(body)?;
        let root = to.reply_to.unwrap_or(to.id);
        let most = self.most_comments(issue, author).await?;
        let mut tx = self.write_tx().await?;
        ensure_issue_unarchived(&mut *tx, issue.id).await?;
        ensure_room(&mut *tx, issue.id, most).await?;
        // The excerpt is only kept with the first comment.
        let (id,): (i64,) = sqlx::query_as(
            "INSERT INTO comments (issue_id, author_id, kind, body, created_at, updated_at,
                path, side, line, commit_id, blob_id, reply_to)
             SELECT issue_id, ?2, 'inline', ?3, ?4, ?4, path, side, line, commit_id, blob_id, id
             FROM comments WHERE id = ?1
             RETURNING id",
        )
        .bind(root)
        .bind(author.id)
        .bind(body.trim_end())
        .bind(now())
        .fetch_one(&mut *tx)
        .await?;
        touch(&mut tx, issue.id).await?;
        tx.commit().await?;
        self.record(Activity::Comment { issue_id: issue.id, comment_id: id }).await;
        Ok(id)
    }

    /// Approves or requests changes, with an optional comment. Authors
    /// can't review their own pull requests. Rejects with Conflict if it isn't
    /// as they have `seen` it any more.
    pub async fn add_review(
        &self,
        issue: &Issue,
        author: &User,
        verdict: Verdict,
        body: &str,
        seen: impl Into<Seen<'_>>,
    ) -> Result<i64> {
        let seen = seen.into();
        if !issue.is_pull {
            return Err(Error::NotFound);
        }
        if issue.is_author(author) {
            return invalid("You can't review your own pull request.");
        }
        ensure_open(issue)?;
        if !body.trim().is_empty() {
            validate_comment(body)?;
        }
        // The commit reviewed (the branch's current tip, as shown to the
        // reviewer), so branch rules can disregard stale reviews.
        let pull = self.pull(issue.id).await?;
        let head = match &pull {
            Some(pull) => {
                let tips = self.pull_tips(issue, pull).await?;
                // If they can't be copied, what's there is all that can be
                // reviewed; it won't be merged without them either.
                if let Some(copying @ Behind::Copying) = &tips.behind {
                    return conflict(copying.message());
                }
                match tips.head {
                    Some(head) => Some(head.to_string()),
                    None => pinned_head(self, issue.repo_id, issue.number).await?,
                }
            }
            None => None,
        };
        if let Some(expected) = seen.head
            && head.as_deref() != Some(expected)
        {
            return conflict("New commits were pushed since you loaded this pull request.");
        }
        let most = self.most_comments(issue, author).await?;
        let mut tx = self.write_tx().await?;
        // An approval for one branch isn't one for the next.
        let now: Option<(String,)> = sqlx::query_as("SELECT base_ref FROM pull_requests WHERE issue_id = ?1")
            .bind(issue.id)
            .fetch_optional(&mut *tx)
            .await?;
        let base = seen.base.or(pull.as_ref().map(|pull| pull.base_ref.as_str()));
        if let Some((now,)) = now
            && base.is_some_and(|base| base != now)
        {
            return conflict(other_base(&now));
        }
        // An approval without a word always has room.
        if !body.trim().is_empty() {
            ensure_room(&mut *tx, issue.id, most).await?;
        }
        let id = insert_comment(&mut tx, issue.id, Some(author.id), verdict.as_str(), body).await?;
        // An administrator with an access token that isn't for that is
        // anybody else here, also when the review is counted later.
        sqlx::query("UPDATE comments SET commit_id = ?2, limited = (SELECT is_admin FROM users WHERE id = ?3) AND NOT ?4 WHERE id = ?1")
            .bind(id)
            .bind(head)
            .bind(author.id)
            .bind(author.is_admin)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM review_requests WHERE issue_id = ?1 AND user_id = ?2")
            .bind(issue.id)
            .bind(author.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.record(Activity::Comment { issue_id: issue.id, comment_id: id }).await;
        self.auto_merge_soon(issue.repo_id);
        Ok(id)
    }

    /// Each reviewer's latest verdict, unless it was dismissed. What they
    /// said before doesn't come back then.
    pub async fn review_states(&self, repo: &Repo, issue: &Issue) -> Result<Vec<ReviewState>> {
        let rows: Vec<ReviewRow> = sqlx::query_as(concat!(
            "SELECT c.id AS review_id, c.kind AS verdict, c.commit_id, c.limited, ",
            user_columns!(u),
            " FROM comments c JOIN users u ON u.id = c.author_id
             WHERE c.id IN (SELECT MAX(id) FROM comments
                            WHERE issue_id = ?1 AND kind IN ('approved', 'changes_requested')
                            GROUP BY author_id)
               AND c.dismissed_at IS NULL
             ORDER BY c.id"
        ))
        .bind(issue.id)
        .fetch_all(&self.db)
        .await?;
        let mut states = Vec::with_capacity(rows.len());
        for ReviewRow { review_id: id, verdict, commit_id: commit, limited, mut user } in rows {
            let Some(verdict) = Verdict::parse(&verdict) else { continue };
            user.is_admin &= !limited;
            let counts = !issue.is_author(&user) && self.access(repo, Some(&user)).await? >= Access::Write;
            states.push(ReviewState { id, by: user.username, verdict, commit, counts });
        }
        Ok(states)
    }

    /// Takes the verdict of review `id` back as `actor`, who wrote it or has
    /// write access: it counts no more and is in the way no more, until its
    /// author reviews the pull request again. What they wrote stays.
    pub async fn dismiss_review(&self, repo: &Repo, issue: &Issue, actor: &User, id: i64) -> Result<()> {
        if !issue.is_pull {
            return Err(Error::NotFound);
        }
        ensure_open(issue)?;
        let Some(review) = self.review_states(repo, issue).await?.into_iter().find(|r| r.id == id) else {
            return invalid("That review doesn’t count any more: there’s a newer one, or it was dismissed.");
        };
        if review.by != actor.username && self.access(repo, Some(actor)).await? < Access::Write {
            return invalid("Only people with write access can dismiss reviews.");
        }
        let mut tx = self.write_tx().await?;
        let done = sqlx::query("UPDATE comments SET dismissed_at = ?2 WHERE id = ?1 AND dismissed_at IS NULL")
            .bind(id)
            .bind(now())
            .execute(&mut *tx)
            .await?;
        if done.rows_affected() == 0 {
            return Ok(());
        }
        insert_comment(&mut tx, issue.id, Some(actor.id), "review_dismissed", &review.by).await?;
        tx.commit().await?;
        let why = String::new();
        self.record(Activity::ReviewDismissed { issue_id: issue.id, comment_id: id, actor: actor.id, why }).await;
        self.auto_merge_soon(issue.repo_id);
        Ok(())
    }
}

impl Core {
    // -- Review requests ----------------------------------------------------

    /// People asked to review a pull request who haven't yet: (id, name).
    pub async fn review_requests(&self, issue_id: i64) -> Result<Vec<(i64, String)>> {
        Ok(sqlx::query_as(
            "SELECT u.id, u.username FROM review_requests r JOIN users u ON u.id = r.user_id
             WHERE r.issue_id = ?1 ORDER BY u.username",
        )
        .bind(issue_id)
        .fetch_all(&self.db)
        .await?)
    }

    /// The names of those asked to review each of `issues`, by issue id.
    pub(crate) async fn review_requests_of(&self, issues: &[i64]) -> Result<HashMap<i64, Vec<String>>> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT r.issue_id, u.username FROM review_requests r JOIN users u ON u.id = r.user_id
             WHERE r.issue_id IN (SELECT value FROM json_each(?1)) ORDER BY u.username",
        )
        .bind(serde_json::to_string(issues).map_err(anyhow::Error::from)?)
        .fetch_all(&self.db)
        .await?;
        let mut out: HashMap<i64, Vec<String>> = HashMap::new();
        for (issue, name) in rows {
            out.entry(issue).or_default().push(name);
        }
        Ok(out)
    }

    /// Who can be ticked as asked to review: people with write access other
    /// than the author, and those who were asked before they lost it.
    pub async fn reviewer_choices(&self, repo: &Repo, issue: &Issue) -> Result<Vec<User>> {
        let mut users = writers_and(&self.db, repo, None, Some(issue.id)).await?;
        users.retain(|u| !issue.is_author(u));
        Ok(users)
    }

    /// Sets who is asked to review (ignoring people who can't be) and
    /// records what changed.
    pub async fn set_review_requests(&self, repo: &Repo, issue: &Issue, actor: &User, chosen: impl Into<Chosen<'_>>) -> Result<()> {
        if !issue.is_pull {
            return Err(Error::NotFound);
        }
        let chosen = chosen.into();
        let mut tx = self.write_tx().await?;
        ensure_issue_unarchived(&mut *tx, issue.id).await?;
        let mut candidates = writers_and(&mut *tx, repo, None, Some(issue.id)).await?;
        candidates.retain(|u| !issue.is_author(u));
        let current: Vec<(i64,)> = sqlx::query_as("SELECT user_id FROM review_requests WHERE issue_id = ?1")
            .bind(issue.id)
            .fetch_all(&mut *tx)
            .await?;
        let was = |user: &User| current.contains(&(user.id,));
        if candidates.iter().filter(|user| chosen.includes(user.id, was(user))).count() > MAX_REVIEWERS {
            return invalid(format!("At most {MAX_REVIEWERS} people can be asked to review."));
        }
        let mut changed = Vec::new();
        for user in candidates {
            let is = chosen.includes(user.id, was(&user));
            if was(&user) == is {
                continue;
            }
            if is {
                sqlx::query(
                    "INSERT INTO review_requests (issue_id, user_id, requested_by, created_at) VALUES (?1, ?2, ?3, ?4)",
                )
                .bind(issue.id)
                .bind(user.id)
                .bind(actor.id)
                .bind(now())
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query("DELETE FROM review_requests WHERE issue_id = ?1 AND user_id = ?2")
                    .bind(issue.id)
                    .bind(user.id)
                    .execute(&mut *tx)
                    .await?;
            }
            let kind = if is { "review_requested" } else { "review_request_removed" };
            insert_comment(&mut tx, issue.id, Some(actor.id), kind, &user.username).await?;
            changed.push(if is { IssueAction::ReviewRequested(user) } else { IssueAction::ReviewRequestRemoved(user) });
        }
        tx.commit().await?;
        for action in changed {
            self.record(Activity::Issue { issue_id: issue.id, actor: Some(actor.id), action }).await;
        }
        Ok(())
    }

    // -- Suggested changes --------------------------------------------------

    /// Commits the change suggested in inline comment `comment` to the pull
    /// request's head branch, as `user` (who needs write access to the
    /// repository that branch is in). Returns the new commit. `seen` is what
    /// they looked at: the comment's [`suggestion_digest`], and the version
    /// of the file (its blob) in which they saw where it belongs.
    pub async fn apply_suggestion(
        &self,
        issue: &Issue,
        comment: &Comment,
        user: &User,
        seen: Option<(&str, &str)>,
    ) -> Result<Oid> {
        if comment.kind != "inline" || comment.issue_id != issue.id {
            return Err(Error::NotFound);
        }
        if let Some((digest, _)) = seen
            && suggestion_digest(&comment.body).as_deref() != Some(digest)
        {
            return conflict("The suggestion was edited since you loaded the page.");
        }
        let Some(replacement) = suggestion(&comment.body) else {
            return invalid("That comment doesn't suggest a change.");
        };
        let replacement: Vec<String> = replacement.into_iter().map(str::to_owned).collect();
        ensure_open(issue)?;
        ensure_issue_unarchived(&self.db, issue.id).await?;
        if comment.side.as_deref() != Some("new") {
            return invalid("Only suggestions on added or unchanged lines can be applied.");
        }
        let pull = self.pull(issue.id).await?.ok_or(Error::NotFound)?;
        let head_repo = match pull.head_repo_id {
            Some(id) => self.repo_by_id(id).await?,
            None => None,
        };
        let Some(head_repo) = head_repo else {
            return invalid("The branch of this pull request no longer exists.");
        };
        if self.access(&head_repo, Some(user)).await? < Access::Write {
            return invalid("Only people who can push to the branch can apply suggestions.");
        }
        if self.is_mirror(head_repo.id).await? {
            return invalid("The branch is in a mirror, which can't be changed here.");
        }
        let bytes: usize = replacement.iter().map(|line| line.len() + 2).sum();
        let room = self.reserve_repo_storage(head_repo.id, bytes.max(1) as u64).await?;
        if !self.may_update_branch(head_repo.id, &pull.head_ref, false, false).await? {
            return invalid(format!("{} is protected; change it through a pull request.", pull.head_ref));
        }
        let blob = comment.blob_id.as_deref().and_then(|id| Oid::from_str(id).ok());
        let (Some(path), Some(line), Some(blob)) = (comment.path.clone(), comment.line.and_then(|l| u32::try_from(l).ok()), blob)
        else {
            return Err(Error::NotFound);
        };
        let suggester = comment.author.clone().unwrap_or_else(|| "ghost".into());
        let message = format!("Apply suggestion from code review\n\nSuggested by @{suggester} in #{}.", issue.number);
        let (name, email, signer) = (user.username.clone(), self.commit_email(user), self.signer());
        let (branch, version) = (pull.head_ref.clone(), seen.map(|(_, version)| version.to_owned()));
        let edited = self
            .git(head_repo.id, move |g| {
                let Some(tip) = g.branch_tip(&branch) else {
                    return Ok(conflict("The branch of this pull request no longer exists."));
                };
                // So it is if the file is gone, too.
                let mut problem = Some("The line changed since this was suggested.");
                let who = Identity::new(&name, &email).signed_by(&*signer);
                let result = g.commit_file_edit(&branch, tip, &path, &message, &who, |text, now| {
                    let new = if version.as_ref().is_some_and(|seen| *seen != now.to_string()) {
                        // The same line can be somewhere else than where
                        // they saw it: a bracket, say.
                        problem = Some("The file changed since you loaded the page. Look again where this belongs now.");
                        None
                    } else {
                        // The rest of the file can have changed since it was
                        // suggested.
                        let line = if now == blob { Some(line) } else { g.line_map(blob, now)?.and_then(|map| map.line(line)) };
                        let text = std::str::from_utf8(text).ok();
                        text.zip(line).and_then(|(text, line)| replace_line(text, line as usize, &replacement))
                    };
                    let new = new.ok_or_else(|| keel_git::Error::Other("the line changed".into()))?;
                    problem = None;
                    Ok(new.into_bytes())
                });
                Ok(match (result, problem) {
                    (Ok(commit), _) => Ok((tip, commit)),
                    (Err(keel_git::Error::Other(_)), Some(problem)) => conflict(problem),
                    (Err(keel_git::Error::Moved), _) => {
                        conflict(format!("Somebody pushed to {branch} at the same moment. Reload and try again."))
                    }
                    // E.g. a `.gitmodules` git would refuse in a push.
                    (Err(keel_git::Error::Refused(why)), _) => invalid(format!("Can't apply this suggestion: {why}.")),
                    (Err(e), _) => Err(e.into()),
                })
            })
            .await;
        let (old, commit) = edited??;
        let change = RefChange::branch(&pull.head_ref, Some(old), Some(commit));
        self.after_arrival(head_repo.id, Some(user.id), vec![change], Some(Arc::new(room))).await?;
        Ok(commit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inline_comments_and_reviews() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let issue = core.create_issue(repo.id, &ada, "Not a pull", "").await.unwrap();
        // Pull requests need branches; flip the flag for these tests.
        sqlx::query("UPDATE issues SET is_pull = 1 WHERE id = ?1").bind(issue.id).execute(&core.db).await.unwrap();
        let pull = core.issue(repo.id, 1).await.unwrap().unwrap();

        let anchor = InlineAnchor {
            path: "src/main.rs".into(),
            new_side: true,
            line: 3,
            commit_id: Oid::from_str("1111111111111111111111111111111111111111").unwrap(),
            blob_id: Oid::from_str("2222222222222222222222222222222222222222").unwrap(),
            hunk: "@@ -1,2 +1,3 @@\n a\n+b".into(),
        };
        assert!(core.add_inline_comment(&issue, &bob, &anchor, "x").await.is_err(), "issues have no diff");
        assert!(core.add_inline_comment(&pull, &bob, &anchor, " ").await.is_err());
        let root = core.add_inline_comment(&pull, &bob, &anchor, "Why?").await.unwrap();
        let root = core.comment(pull.id, root).await.unwrap().unwrap();
        assert_eq!((root.path.as_deref(), root.side.as_deref(), root.line), (Some("src/main.rs"), Some("new"), Some(3)));

        let reply = core.reply_inline(&pull, &root, &ada, "Because.").await.unwrap();
        let reply = core.comment(pull.id, reply).await.unwrap().unwrap();
        assert_eq!((reply.reply_to, reply.line), (Some(root.id), Some(3)));
        // Replying to a reply joins the same thread.
        let again = core.reply_inline(&pull, &reply, &bob, "Ok").await.unwrap();
        assert_eq!(core.comment(pull.id, again).await.unwrap().unwrap().reply_to, Some(root.id));
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().comment_count, 3);
        // The excerpt is stored once.
        assert_eq!(reply.hunk, root.hunk);
        let hunks = core.comments(pull.id).await.unwrap().into_iter().map(|c| c.hunk).collect::<Vec<_>>();
        assert_eq!(hunks, [root.hunk.clone(), None, None]);

        // Without its first comment, the next one starts the thread.
        core.delete_comment(&root, &bob).await.unwrap();
        let left = core.comments(pull.id).await.unwrap();
        let left: Vec<_> = left.iter().map(|c| (c.id, c.reply_to, c.hunk.as_deref())).collect();
        assert_eq!(left, [(reply.id, None, root.hunk.as_deref()), (again, Some(reply.id), None)]);
        for id in [again, reply.id] {
            let comment = core.comment(pull.id, id).await.unwrap().unwrap();
            let author = if comment.author_id == Some(ada.id) { &ada } else { &bob };
            core.delete_comment(&comment, author).await.unwrap();
        }
        assert!(core.comments(pull.id).await.unwrap().is_empty());
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().comment_count, 0);

        // Long lines are cut.
        let long = InlineAnchor { hunk: format!("@@ -1 +1 @@\n-{}\n+short", "ä".repeat(1000)), ..anchor };
        let id = core.add_inline_comment(&pull, &bob, &long, "Hm").await.unwrap();
        let cut = core.comment(pull.id, id).await.unwrap().unwrap();
        assert_eq!(cut.hunk, Some(format!("@@ -1 +1 @@\n-{}…\n+short", "ä".repeat(MAX_HUNK_LINE - 1))));
        core.delete_comment(&cut, &bob).await.unwrap();

        // Reviews.
        assert!(core.add_review(&pull, &ada, Verdict::Approved, "", None).await.is_err(), "own pull request");
        // This one has no commits to look at.
        let bobs = |id, verdict, counts| ReviewState { id, by: "bob".into(), verdict, commit: None, counts };
        let first = core.add_review(&pull, &bob, Verdict::ChangesRequested, "Needs tests", None).await.unwrap();
        let states = async || core.review_states(&repo, &pull).await.unwrap();
        assert_eq!(states().await, [bobs(first, Verdict::ChangesRequested, false)], "bob can't write");
        let second = core.add_review(&pull, &bob, Verdict::Approved, "", None).await.unwrap();
        assert_eq!(states().await, [bobs(second, Verdict::Approved, false)]);
        assert_eq!(core.issue(repo.id, 1).await.unwrap().unwrap().comment_count, 1, "only reviews with text");
        core.set_collaborator(&repo, "bob", Access::Write).await.unwrap();
        assert_eq!(states().await, [bobs(second, Verdict::Approved, true)]);

        // Dismissed reviews don't count, and what they replaced doesn't
        // come back.
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        for (id, by, why) in [(second, &eve, "write access"), (first, &ada, "newer"), (root.id, &ada, "newer")] {
            let err = core.dismiss_review(&repo, &pull, by, id).await.unwrap_err();
            assert!(matches!(&err, Error::Invalid(m) if m.contains(why)), "{err:?}");
        }
        let hook = crate::HookOwner::Repo(repo.id);
        let hook = core.create_webhook(hook, "https://ci.example.com/x", "", &["pull_request_review".into()], true).await.unwrap();
        core.dismiss_review(&repo, &pull, &ada, second).await.unwrap();
        assert!(states().await.is_empty());
        assert!(core.dismiss_review(&repo, &pull, &ada, second).await.is_err(), "it is already");
        let last = core.comments(pull.id).await.unwrap().pop().unwrap();
        assert_eq!((last.kind.as_str(), last.author.as_deref(), last.body.as_str()), ("review_dismissed", Some("ada"), "bob"));
        assert!(core.comment(pull.id, second).await.unwrap().unwrap().dismissed_at.is_some());
        let told = core.notifications(bob.id, true, 0, 10).await.unwrap().remove(0);
        assert_eq!((told.activity.as_str(), told.actor.as_deref()), ("dismissed your review", Some("ada")));
        let sent = core.deliveries(hook.id, 10).await.unwrap().remove(0);
        let payload: serde_json::Value = serde_json::from_str(&sent.payload).unwrap();
        assert_eq!((sent.action.as_str(), &payload["review"]["state"]), ("dismissed", &serde_json::json!("dismissed")));
        assert_eq!((&payload["review"]["author_association"], &payload["sender"]["login"]), (&"COLLABORATOR".into(), &"ada".into()));
        // One's own can always be taken back. Another one counts again.
        let evil = core.add_review(&pull, &eve, Verdict::ChangesRequested, "Hm", None).await.unwrap();
        core.dismiss_review(&repo, &pull, &eve, evil).await.unwrap();
        let third = core.add_review(&pull, &bob, Verdict::Approved, "", None).await.unwrap();
        assert_eq!(states().await, [bobs(third, Verdict::Approved, true)]);

        // Review requests: only people with write access, not the author;
        // reviewing clears the request.
        core.set_review_requests(&repo, &pull, &ada, &[ada.id, bob.id, eve.id]).await.unwrap();
        assert_eq!(core.review_requests(pull.id).await.unwrap(), [(bob.id, "bob".to_owned())]);
        core.add_review(&pull, &bob, Verdict::Approved, "", None).await.unwrap();
        assert!(core.review_requests(pull.id).await.unwrap().is_empty());
        core.set_review_requests(&repo, &pull, &ada, &[bob.id]).await.unwrap();
        // Also when they can't write any more.
        core.set_collaborator(&repo, "bob", crate::Access::Read).await.unwrap();
        assert_eq!(core.reviewer_choices(&repo, &pull).await.unwrap().len(), 1);
        // What somebody else has changed since stays.
        core.set_review_requests(&repo, &pull, &ada, Chosen { ids: &[bob.id], before: Some(&[bob.id]) }).await.unwrap();
        core.set_review_requests(&repo, &pull, &ada, &[]).await.unwrap();
        core.set_review_requests(&repo, &pull, &ada, Chosen { ids: &[bob.id], before: Some(&[bob.id]) }).await.unwrap();
        assert!(core.review_requests(pull.id).await.unwrap().is_empty());
        assert!(core.reviewer_choices(&repo, &pull).await.unwrap().is_empty());
        let kinds: Vec<String> = core.comments(pull.id).await.unwrap().into_iter().map(|c| c.kind).collect();
        assert!(kinds.ends_with(&["review_requested".into(), "approved".into(), "review_requested".into(), "review_request_removed".into()]));
    }

    #[test]
    fn suggestions() {
        let lines = |body| suggestion(body).map(|lines| lines.join("|"));
        assert_eq!(lines("Try:\n```suggestion\nlet x = 1;\n```\nok").as_deref(), Some("let x = 1;"));
        assert_eq!(lines("```suggestion\r\na\r\nb\r\n```").as_deref(), Some("a|b"));
        assert_eq!(lines("````suggestion\n```\n````").as_deref(), Some("```"));
        assert_eq!(suggestion("```suggestion\n```").unwrap(), [""; 0], "deletes the line");
        assert_eq!(suggestion("```suggestion\n\n```").unwrap(), [""], "makes it empty");
        assert_eq!(suggestion("```suggestion\na\n\n```").unwrap(), ["a", ""]);
        for body in ["```rust\nx\n```", "```suggestion\nunclosed", "plain text", "```suggestion``` is\nhow\n```\nx\n```"] {
            assert_eq!(suggestion(body), None, "{body}");
        }
        // How to write one isn't one.
        let how = "Write this:\n````md\n```suggestion\nx\n```\n````\n~~~\n```suggestion\ny\n```\n~~~\nor\n```suggestion\nz\n```";
        assert_eq!(lines(how).as_deref(), Some("z"));
        // Neither is what follows a block that doesn't end.
        assert_eq!(lines("````\n```suggestion\nx\n```").as_deref(), Some("x"), "that's no block");
        use CommentPart::{Suggestion, Text};
        let two = "a\n```suggestion\nb\n```\n\n```suggestion\nc\n```\nd";
        let all = [Text(vec!["a"]), Suggestion(vec!["b"]), Text(vec![""]), Suggestion(vec!["c"]), Text(vec!["d"])];
        assert_eq!(comment_parts(two, 9), all);
        let first = [Text(vec!["a"]), Suggestion(vec!["b"]), Text(vec!["", "```suggestion", "c", "```", "d"])];
        assert_eq!(comment_parts(two, 1), first);
        assert_eq!(comment_parts("", 1), []);

        // Every other text has another digest.
        let bodies = ["```suggestion\na\n```", "```suggestion\nb\n```", "```suggestion\n```", "```suggestion\n\n```", "```suggestion\na\n\n```"];
        let digests: std::collections::HashSet<_> = bodies.iter().map(|body| suggestion_digest(body).unwrap()).collect();
        assert_eq!(digests.len(), bodies.len());
        assert_eq!(suggestion_digest("plain text"), None);

        // Doesn't take long, whatever it is.
        let started = std::time::Instant::now();
        let fences: String = (3..200).rev().map(|n| format!("{}a\n", "`".repeat(n))).collect();
        for body in ["```a\n".repeat(13_000), fences + &"```a\n".repeat(9_000), "```\n~~~\n".repeat(8_000)] {
            assert_eq!(suggestion(&body), None);
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "{:?}", started.elapsed());
    }

    /// Suggestions on different lines of a file can all be applied, one
    /// after the other, also after other changes.
    #[tokio::test]
    async fn suggestions_follow_their_lines() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let edit = |branch: &str, new_branch: Option<&str>, text: &str, base: Option<Oid>| {
            let write = crate::FileWrite { path: "list".into(), content: Some(text.into()), from: None, new: base.is_none() };
            crate::FileEdit { branch: branch.into(), base, new_branch: new_branch.map(Into::into), message: "Edit".into(), files: vec![write] }
        };
        core.commit_file_edit(&repo, &ada, edit("main", None, "zero\n", None)).await.unwrap();
        let main = core.git(repo.id, |g| Ok(g.branch_tip("main"))).await.unwrap();
        let text = "one\ntwo\nthree\nfour\nfive\n";
        let (_, head) = core.commit_file_edit(&repo, &ada, edit("main", Some("topic"), text, main)).await.unwrap();
        let pull = core.create_pull(&repo, &ada, "List", "", "main", &repo, "topic", false).await.unwrap();
        let blob = core.git(repo.id, move |g| Ok(g.blob_info(head, "list")?.unwrap().id)).await.unwrap();
        let suggest = async |line: i64, new: &str| {
            let anchor =
                InlineAnchor { path: "list".into(), new_side: true, line, commit_id: head, blob_id: blob, hunk: "@@ -1 +1 @@".into() };
            let id = core.add_inline_comment(&pull, &ada, &anchor, &format!("```suggestion\n{new}```")).await.unwrap();
            core.comment(pull.id, id).await.unwrap().unwrap()
        };
        let now = async || {
            let data = core.git(repo.id, |g| Ok(g.blob(g.branch_tip("topic").unwrap(), "list", usize::MAX)?.unwrap().data)).await;
            String::from_utf8(data.unwrap()).unwrap()
        };
        let [first, longer, gone, blank, same] =
            [suggest(1, "ONE\n").await, suggest(2, "2a\n2b\n2c\n").await, suggest(3, "").await, suggest(5, "\n").await, suggest(1, "eins\n").await];
        core.apply_suggestion(&pull, &longer, &ada, None).await.unwrap();
        core.apply_suggestion(&pull, &first, &ada, None).await.unwrap();
        core.apply_suggestion(&pull, &gone, &ada, None).await.unwrap();
        core.apply_suggestion(&pull, &blank, &ada, None).await.unwrap();
        assert_eq!(now().await, "ONE\n2a\n2b\n2c\nfour\n\n");
        // Those whose line changed can't be, nor again.
        for old in [&same, &first, &gone] {
            let err = core.apply_suggestion(&pull, old, &ada, None).await.unwrap_err();
            assert!(matches!(&err, Error::Conflict(m) if m == "The line changed since this was suggested."), "{err:?}");
        }
        // Nor if the file is gone.
        let four = suggest(4, "4\n").await;
        let tip = core.git(repo.id, |g| Ok(g.branch_tip("topic"))).await.unwrap();
        let delete = crate::FileWrite { path: "list".into(), content: None, from: None, new: false };
        core.commit_file_edit(&repo, &ada, crate::FileEdit { files: vec![delete], ..edit("topic", None, "", tip) }).await.unwrap();
        let err = core.apply_suggestion(&pull, &four, &ada, None).await.unwrap_err();
        assert!(matches!(&err, Error::Conflict(m) if m == "The line changed since this was suggested."), "{err:?}");
    }

    #[tokio::test]
    async fn suggestions_git_refuses() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let write = |path: &str, text: &str| crate::FileWrite { path: path.into(), content: Some(text.into()), from: None, new: true };
        let edit = |files| crate::FileEdit { branch: "main".into(), base: None, new_branch: None, message: "Add".into(), files };
        core.commit_file_edit(&repo, &ada, edit(vec![write("README.md", "# Engine\n")])).await.unwrap();
        let text = "[submodule \"sub\"]\n\tpath = vendor/sub\n\turl = https://example.com/sub.git\n";
        let mut branched = edit(vec![write(".gitmodules", text)]);
        branched.new_branch = Some("sub".into());
        let (_, head) = core.commit_file_edit(&repo, &ada, branched).await.unwrap();
        let pull = core.create_pull(&repo, &ada, "Add sub", "", "main", &repo, "sub", false).await.unwrap();
        let blob = core.git(repo.id, move |g| Ok(g.blob_info(head, ".gitmodules")?.unwrap().id)).await.unwrap();
        let anchor = InlineAnchor {
            path: ".gitmodules".into(),
            new_side: true,
            line: 3,
            commit_id: head,
            blob_id: blob,
            hunk: "@@ -0,0 +1,3 @@\n+[submodule \"sub\"]\n+\tpath = vendor/sub\n+\turl = https://example.com/sub.git".into(),
        };
        let suggest = |body: &'static str| {
            let (core, pull, ada, anchor) = (core.clone(), pull.clone(), ada.clone(), anchor.clone());
            async move {
                let id = core.add_inline_comment(&pull, &ada, &anchor, body).await.unwrap();
                core.comment(pull.id, id).await.unwrap().unwrap()
            }
        };

        let evil = suggest("```suggestion\n\turl = -uext::sh\n```").await;
        let err = core.apply_suggestion(&pull, &evil, &ada, None).await.unwrap_err();
        let refused = "Can't apply this suggestion: git refuses .gitmodules (gitmodulesUrl: disallowed submodule url: -uext::sh).";
        assert!(matches!(&err, Error::Invalid(m) if m == refused), "{err}");
        assert_eq!(core.git(repo.id, |g| Ok(g.branch_tip("sub"))).await.unwrap(), Some(head));

        let fine = suggest("```suggestion\n\turl = ../sub.git\n```").await;
        let commit = core.apply_suggestion(&pull, &fine, &ada, None).await.unwrap();
        let text = core.git(repo.id, move |g| Ok(g.blob(commit, ".gitmodules", usize::MAX)?.unwrap().data)).await.unwrap();
        assert!(String::from_utf8(text).unwrap().ends_with("\turl = ../sub.git\n"));
    }
}
