//! Deleting pull requests: closed ones that weren't merged, with their whole
//! conversation. Their commits are kept in the repository by a ref for as
//! long as they're there, also after their branch or fork is gone, so this
//! frees the space of what somebody put into one.
//!
//! What remains is a row in `deleted_pulls`, with the number. Until git has
//! deleted the commits, they count towards the same storage as before (see
//! `fork_commits`). Commits that no pull request has after they were copied,
//! as it couldn't be opened after all or others took their place, count like
//! those of one that was deleted then, without a number.

use keel_git::{GitRepo, Oid};
use sqlx::SqliteConnection;

use crate::fork_commits::LEFTOVERS_KEPT;
use crate::issues::ARCHIVED;
use crate::pulls::pull_ref;
use crate::{Access, Core, Error, Issue, Repo, Result, User, invalid, now};

/// Why `user`, who administers its repository if `admin`, can't delete a
/// pull request, if so.
async fn why_not<'c>(db: impl sqlx::SqliteExecutor<'c>, issue_id: i64, user: &User, admin: bool) -> Result<Option<&'static str>> {
    let found: Option<(String, bool, bool)> = sqlx::query_as(
        "SELECT i.state, r.archived_at IS NOT NULL,
            i.author_id IS ?2 AND p.head_repo_id IS NOT i.repo_id AND COALESCE(i.edited_by, ?2) = ?2 AND NOT EXISTS (
                SELECT 1 FROM comments c WHERE c.issue_id = i.id AND (c.author_id IS NOT ?2 OR c.edited_by != ?2)
                    AND c.kind IN ('comment', 'inline', 'approved', 'changes_requested'))
         FROM issues i JOIN pull_requests p ON p.issue_id = i.id JOIN repositories r ON r.id = i.repo_id
         WHERE i.id = ?1",
    )
    .bind(issue_id)
    .bind(user.id)
    .fetch_optional(db)
    .await?;
    let Some((state, archived, theirs)) = found else { return Ok(None) };
    Ok(match state.as_str() {
        _ if archived => Some(ARCHIVED),
        "merged" => Some("This pull request was merged, so it can’t be deleted."),
        "open" => Some("Only closed pull requests can be deleted. Close it first."),
        _ if admin || theirs => None,
        _ => Some(
            "Only administrators of the repository can delete a pull request, and whoever opened it from a fork as long as \
             nobody else has written in it.",
        ),
    })
}

/// Writes down what remains of a pull request that is deleted next, whose
/// commits are `kept` in the repository. `false` if there's no such one.
async fn remember(conn: &mut SqliteConnection, issue_id: i64, kept: Option<Oid>) -> Result<bool> {
    let done = sqlx::query(
        "INSERT INTO deleted_pulls (repo_id, number, deleted_at, head_commit, user_id, bytes)
         SELECT i.repo_id, i.number, ?3, COALESCE(?2, p.head_commit), c.user_id, COALESCE(c.bytes, 0)
         FROM issues i JOIN pull_requests p ON p.issue_id = i.id LEFT JOIN pull_copies c ON c.issue_id = i.id
         WHERE i.id = ?1",
    )
    .bind(issue_id)
    .bind(kept.map(|c| c.to_string()))
    .bind(now())
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// A deleted pull request whose commits may still be there.
#[derive(sqlx::FromRow)]
struct Leftover {
    number: i64,
    deleted_at: i64,
    head_commit: String,
    bytes: i64,
}

impl Leftover {
    /// Its newest commit, unless it's gone or never counted.
    fn head(&self, g: &GitRepo) -> keel_git::Result<Option<Oid>> {
        // keel stopped before it could delete the ref, or was just writing it.
        let name = pull_ref(self.number);
        if g.ref_target(&name).is_some() {
            g.update_ref(&name, None, None)?;
        }
        let head = Oid::from_str(&self.head_commit)?;
        Ok((self.bytes > 0 && g.has_commit(head)).then_some(head))
    }
}

/// The numbers of those of `left`, deleted in repository `repo_id`, whose
/// commits don't count any more: they're gone, or something else has them.
/// Then they count there: for the repository's owner, or for whoever opened
/// another pull request.
fn are_over(repo_id: i64, g: &GitRepo, left: &[Leftover]) -> Vec<i64> {
    let (mut over, mut still_here) = (Vec::new(), Vec::new());
    // Others that a forced push replaced are gone by then, too.
    let long_ago = now() - LEFTOVERS_KEPT;
    for pull in left {
        match pull.head(g) {
            Ok(None) => over.push(pull.number),
            Ok(Some(head)) if pull.deleted_at < long_ago => still_here.push((pull.number, head)),
            Ok(Some(_)) => {}
            Err(e) => tracing::warn!(repo = repo_id, "looking for the commits of the deleted pull request #{}: {e}", pull.number),
        }
    }
    if !still_here.is_empty() {
        // For all of them at once: there can be thousands, as git keeps what
        // later ones build on.
        match g.used(&still_here.iter().map(|(_, head)| *head).collect::<Vec<_>>()) {
            Ok(used) => over.extend(still_here.iter().filter(|(_, head)| used.contains(head)).map(|(number, _)| number)),
            Err(e) => tracing::warn!(repo = repo_id, "looking for what has the commits of deleted pull requests: {e}"),
        }
    }
    over
}

/// See [`Core::count_left_behind`].
pub(crate) async fn leave_behind<'c>(
    db: impl sqlx::SqliteExecutor<'c>,
    repo_id: i64,
    user_id: i64,
    head: Oid,
    bytes: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO deleted_pulls (repo_id, number, deleted_at, head_commit, user_id, bytes)
         SELECT ?1, MIN(COALESCE(MIN(number), 0), 0) - 1, ?2, ?3, ?4, ?5 FROM deleted_pulls WHERE repo_id = ?1",
    )
    .bind(repo_id)
    .bind(now())
    .bind(head.to_string())
    .bind(user_id)
    .bind(bytes)
    .execute(db)
    .await?;
    Ok(())
}

impl Core {
    /// Whether `user` may delete `issue`: a closed pull request that wasn't
    /// merged. Administrators of the repository may, and its author if it
    /// came from a fork, so that its commits take their storage, as long as
    /// it's nobody else's conversation as well.
    pub async fn may_delete_pull(&self, repo: &Repo, issue: &Issue, user: &User) -> Result<bool> {
        if !issue.is_pull || issue.state != "closed" {
            return Ok(false);
        }
        let admin = self.access(repo, Some(user)).await? >= Access::Admin;
        Ok(why_not(&self.db, issue.id, user, admin).await?.is_none())
    }

    /// Deletes a closed pull request with all that hangs on it, as `user`
    /// (see [`may_delete_pull`](Self::may_delete_pull)). Its commits go
    /// some weeks later, unless something else has them.
    pub async fn delete_pull(&self, repo: &Repo, issue: &Issue, user: &User) -> Result<()> {
        if !issue.is_pull {
            return Err(Error::NotFound);
        }
        let (issue_id, number) = (issue.id, issue.number);
        let admin = self.access(repo, Some(user)).await? >= Access::Admin;
        // Now already, so that whoever may not doesn't hold up merges.
        if let Some(why) = why_not(&self.db, issue_id, user, admin).await? {
            return invalid(why);
        }
        // Put together first, as nothing is left of it afterwards.
        let hooks = self.hooks_wanting(repo.id, "pull_request").await?;
        let payload = if hooks.is_empty() {
            serde_json::Value::Null
        } else {
            self.issue_payload(repo, issue, Some(user.id), "deleted").await?
        };
        {
            // One that somebody closes while it's merged isn't seen as merged
            // until that's written down.
            let sync = self.pull_sync.of(repo.id);
            let _turn = sync.turn_to_merge().await?;
            let (repo, user) = &self.as_of_now(repo, user).await?;
            let admin = self.access(repo, Some(user)).await? >= Access::Admin;
            let kept = self.git(repo.id, move |g| Ok(g.ref_tip(&pull_ref(number)))).await?;
            let mut tx = self.write_tx().await?;
            if let Some(why) = why_not(&mut *tx, issue_id, user, admin).await? {
                return invalid(why);
            }
            // They would be kept again, and count for the wrong account. Now
            // that it's closed, no others are copied, not even those that
            // wait for their turn.
            if self.fork_copies.is_copying(issue_id) {
                return Err(Error::Busy("Its newest commits are being copied from the fork. Try again in a minute.".into()));
            }
            if !remember(&mut tx, issue_id, kept).await? {
                // Somebody else was faster.
                return Ok(());
            }
            crate::projects::take_off_boards(&mut tx, issue_id).await?;
            // Mail about it that waits to be sent, whatever the repository
            // was called then. The other index has all that was sent there
            // within a week.
            sqlx::query(
                "DELETE FROM mail_outbox INDEXED BY mail_outbox_priority
                 WHERE repo_id = ?1 AND status = 'pending' AND priority = 0 AND thread LIKE '%/pull/' || ?2 || '@%'",
            )
            .bind(repo.id)
            .bind(number)
            .execute(&mut *tx)
            .await?;
            sqlx::query("DELETE FROM issues WHERE id = ?1").bind(issue_id).execute(&mut *tx).await?;
            tx.commit().await?;
        }
        self.unread_cache.invalidate_all();
        // If keel stops before this, or if it fails, upkeep does it.
        if let Err(e) = self.git(repo.id, move |g| g.update_ref(&pull_ref(number), None, None)).await {
            tracing::warn!(repo = repo.id, "deleting the ref of pull request #{number}: {e}");
        }
        let told = async {
            self.tell_author(repo, issue, user).await?;
            self.enqueue_for(&hooks, "pull_request", "deleted", &payload).await
        };
        if let Err(e) = told.await {
            tracing::warn!(repo = repo.id, "telling others that pull request #{number} was deleted: {e}");
        }
        Ok(())
    }

    /// Tells the author of a pull request that `user` deleted it: it was
    /// under their name, so they need to know. By mail only, as there's
    /// nothing left that their inbox could show.
    async fn tell_author(&self, repo: &Repo, issue: &Issue, user: &User) -> Result<()> {
        let Some(author) = issue.author_id.filter(|id| *id != user.id) else { return Ok(()) };
        let Some(author) = self.user_by_id(author).await? else { return Ok(()) };
        if self.access(repo, Some(&author)).await? == Access::None {
            return Ok(());
        }
        self.email_notification(&author, repo, issue, "author", Some(user), "deleted", &issue.body).await
    }

    /// Counts `bytes` of commits up to `head`, which were copied into
    /// `repo_id` for a pull request that hasn't got them after all, towards
    /// the storage of whoever opened it or tried to, until git has deleted
    /// them. This only logs if that fails, as something else did before.
    pub(crate) async fn count_left_behind(&self, repo_id: i64, user_id: i64, head: Oid, bytes: u64) {
        if bytes == 0 {
            return;
        }
        if let Err(e) = leave_behind(&self.db, repo_id, user_id, head, bytes.min(i64::MAX as u64) as i64).await {
            tracing::warn!(repo = repo_id, "counting commits that were copied for nothing: {e}");
        }
    }

    /// Whether there was a pull request with this number that was deleted.
    pub async fn pull_deleted(&self, repo_id: i64, number: i64) -> Result<bool> {
        let (deleted,): (bool,) =
            sqlx::query_as("SELECT EXISTS (SELECT 1 FROM deleted_pulls WHERE repo_id = ?1 AND number = ?2 AND number > 0)")
                .bind(repo_id)
                .bind(number)
                .fetch_one(&self.db)
                .await?;
        Ok(deleted)
    }

    /// Stops counting the commits of deleted pull requests in `repo_id` once
    /// git has deleted them.
    pub(crate) async fn finish_deleted_pulls(&self, repo_id: i64) -> Result<()> {
        // What was under way when they were deleted is over by then.
        let settled = now() - keel_git::SETTLED.as_secs() as i64;
        let left: Vec<Leftover> = sqlx::query_as(
            "SELECT number, deleted_at, head_commit, bytes FROM deleted_pulls
             WHERE repo_id = ?1 AND head_commit IS NOT NULL AND deleted_at <= ?2",
        )
        .bind(repo_id)
        .bind(settled)
        .fetch_all(&self.db)
        .await?;
        if left.is_empty() {
            return Ok(());
        }
        let over = self.git(repo_id, move |g| Ok(are_over(repo_id, g, &left))).await?;
        sqlx::query(
            "UPDATE deleted_pulls SET head_commit = NULL, user_id = NULL, bytes = 0
             WHERE repo_id = ?1 AND number IN (SELECT value FROM json_each(?2))",
        )
        .bind(repo_id)
        .bind(serde_json::to_string(&over).map_err(anyhow::Error::from)?)
        .execute(&self.db)
        .await?;
        // Nobody knows of these.
        sqlx::query("DELETE FROM deleted_pulls WHERE repo_id = ?1 AND number < 0 AND head_commit IS NULL")
            .bind(repo_id)
            .execute(&self.db)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::fork_commits::tests::{forked, has};
    use crate::pulls::tests::{noise, pull_head, with_branches};
    use crate::{HookOwner, ProjectOwner};

    /// Has `by` open a pull request for the branch `name` of `from`, and
    /// close it.
    async fn closed(core: &Core, repo: &Repo, by: &User, from: &Repo, name: &str) -> Issue {
        let issue = core.create_pull(repo, by, name, "", "main", from, name, false).await.unwrap();
        core.set_issue_open(&issue, by, false).await.unwrap();
        core.issue(repo.id, issue.number).await.unwrap().unwrap()
    }

    fn refused(done: Result<()>, why: &str) {
        assert!(matches!(&done, Err(Error::Invalid(m)) if m.contains(why)), "{done:?}");
    }

    /// What's left of the deleted pull request `number`: its head, whom it
    /// counts towards, and how much.
    async fn left(core: &Core, repo: &Repo, number: i64) -> (Option<String>, Option<i64>, i64) {
        sqlx::query_as("SELECT head_commit, user_id, bytes FROM deleted_pulls WHERE repo_id = ?1 AND number = ?2")
            .bind(repo.id)
            .bind(number)
            .fetch_one(&core.db)
            .await
            .unwrap()
    }

    /// As if they had been deleted `secs` earlier.
    async fn earlier(core: &Core, secs: i64) {
        sqlx::query("UPDATE deleted_pulls SET deleted_at = deleted_at - ?1").bind(secs).execute(&core.db).await.unwrap();
    }

    #[tokio::test]
    async fn numbers_are_given_out_once() {
        let (core, _dir, _work, ada, repo) = with_branches(&["one", "two"]).await;
        let one = closed(&core, &repo, &ada, &repo, "one").await;
        core.delete_pull(&repo, &one, &ada).await.unwrap();
        assert!(core.issue(repo.id, 1).await.unwrap().is_none());
        assert!(core.pull_deleted(repo.id, 1).await.unwrap() && !core.pull_deleted(repo.id, 2).await.unwrap());
        // It was the highest one, and the only one.
        assert_eq!(core.create_issue(repo.id, &ada, "Next", "").await.unwrap().number, 2);
        let two = closed(&core, &repo, &ada, &repo, "two").await;
        assert_eq!(two.number, 3);
        core.delete_pull(&repo, &two, &ada).await.unwrap();
        core.delete_pull(&repo, &two, &ada).await.unwrap();
        // Neither by an import that comes across it again.
        let imported = |number: i64| crate::ImportedIssue {
            number,
            title: "Old".into(),
            body: String::new(),
            author: String::new(),
            state: "open".into(),
            created_at: 1,
            updated_at: 1,
            closed_at: None,
            labels: Vec::new(),
            milestone: None,
            pull: None,
        };
        assert!(!core.import_issue(repo.id, &imported(3)).await.unwrap());
        assert!(!core.import_issue(repo.id, &imported(2)).await.unwrap());
        assert!(core.import_issue(repo.id, &imported(4)).await.unwrap());
        assert_eq!(core.create_issue(repo.id, &ada, "Last", "").await.unwrap().number, 5);
        // Each repository has its own.
        let other = core.create_repo(&ada, "other", "", false).await.unwrap();
        assert_eq!(core.create_issue(other.id, &ada, "First", "").await.unwrap().number, 1);
        assert!(!core.pull_deleted(other.id, 3).await.unwrap() && core.import_issue(other.id, &imported(3)).await.unwrap());
        core.delete_repo(&repo).await.unwrap();
        let (rows,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM deleted_pulls").fetch_one(&core.db).await.unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn who_may_delete_them() {
        let (core, _dir, work, [_, bob, eve], repo, fork) = forked(50 << 20).await;
        let carol = core.register("carol", "carol@example.com", "password1").await.unwrap();
        core.set_collaborator(&repo, "carol", Access::Write).await.unwrap();
        for name in ["one", "two", "three", "four", "five"] {
            work.branch(name, "main");
            work.commit(name, "1");
            work.push(&core, &fork, name);
            work.push(&core, &repo, name);
        }
        let only = "Only administrators";
        let issue = closed(&core, &repo, &eve, &fork, "one").await;
        assert!(!core.may_delete_pull(&repo, &issue, &carol).await.unwrap(), "she can only push");
        refused(core.delete_pull(&repo, &issue, &carol).await, only);
        // What she wrote herself doesn't matter, nor who closed it, but others
        // may still want what they wrote.
        core.add_comment(&issue, &eve, "Never mind").await.unwrap();
        core.set_issue_open(&issue, &bob, true).await.unwrap();
        core.set_issue_open(&Issue { state: "open".into(), ..issue.clone() }, &bob, false).await.unwrap();
        assert!(core.may_delete_pull(&repo, &issue, &eve).await.unwrap());
        let tip = work.tip();
        let line = crate::InlineAnchor { path: "one".into(), new_side: true, line: 1, commit_id: tip, blob_id: tip, hunk: "@@ -0,0 +1 @@\n+1".into() };
        for on_a_line in [false, true] {
            let answer = match on_a_line {
                true => core.add_inline_comment(&issue, &carol, &line, "What a pity").await.unwrap(),
                false => core.add_comment(&issue, &carol, "What a pity").await.unwrap(),
            };
            assert!(!core.may_delete_pull(&repo, &issue, &eve).await.unwrap());
            refused(core.delete_pull(&repo, &issue, &eve).await, only);
            assert!(core.may_delete_pull(&repo, &issue, &bob).await.unwrap());
            let answer = core.comment(issue.id, answer).await.unwrap().unwrap();
            core.delete_comment(&answer, &carol).await.unwrap();
        }
        // Also what they wrote into her texts, unless she has changed them
        // again.
        let hers = core.comments(issue.id).await.unwrap().into_iter().find(|c| c.body == "Never mind").unwrap();
        for (by, may) in [(&bob, false), (&eve, true)] {
            core.edit_issue(&issue, by, None, Some(&by.username), None).await.unwrap();
            assert_eq!(core.may_delete_pull(&repo, &issue, &eve).await.unwrap(), may);
        }
        core.edit_comment(&hers, &bob, "Do mind", None).await.unwrap();
        refused(core.delete_pull(&repo, &issue, &eve).await, only);
        core.edit_comment(&hers, &eve, "Never mind", None).await.unwrap();
        core.delete_pull(&repo, &issue, &eve).await.unwrap();
        // Verdicts without a word do, too, and what's on a line, or by
        // somebody whose account is gone.
        let issue = core.create_pull(&repo, &eve, "Five", "", "main", &fork, "five", false).await.unwrap();
        let review = core.add_review(&issue, &carol, crate::Verdict::Approved, "", None).await.unwrap();
        core.set_issue_open(&issue, &eve, false).await.unwrap();
        refused(core.delete_pull(&repo, &issue, &eve).await, only);
        let issue = core.issue(repo.id, issue.number).await.unwrap().unwrap();
        for (kind, by, may) in [
            ("changes_requested", Some(carol.id), false),
            ("inline", Some(carol.id), false),
            ("comment", None, false),
            ("labeled", Some(carol.id), true),
        ] {
            let change = sqlx::query("UPDATE comments SET kind = ?2, author_id = ?3 WHERE id = ?1").bind(review).bind(kind).bind(by);
            change.execute(&core.db).await.unwrap();
            assert_eq!(core.may_delete_pull(&repo, &issue, &eve).await.unwrap(), may, "{kind}");
        }
        // They hear that at once, and don't hold up merges.
        let sync = core.pull_sync.of(repo.id);
        let turn = sync.merging.lock().await;
        let answer = tokio::time::timeout(Duration::from_secs(5), core.delete_pull(&repo, &issue, &carol)).await;
        refused(answer.unwrap(), only);
        drop(turn);
        // Between branches of the repository the commits aren't hers.
        let issue = closed(&core, &repo, &carol, &repo, "two").await;
        refused(core.delete_pull(&repo, &issue, &carol).await, only);
        core.delete_pull(&repo, &issue, &bob).await.unwrap();
        // Nobody opened an imported one, or one whose author is gone.
        let three = closed(&core, &repo, &eve, &fork, "three").await;
        let four = closed(&core, &repo, &eve, &fork, "four").await;
        sqlx::query("UPDATE issues SET author_id = NULL, original_author = 'eve' WHERE id = ?1").bind(three.id).execute(&core.db).await.unwrap();
        refused(core.delete_pull(&repo, &three, &eve).await, only);
        core.delete_pull(&repo, &three, &bob).await.unwrap();
        // They still are if she has deleted her fork.
        core.delete_repo(&fork).await.unwrap();
        core.delete_pull(&repo, &four, &eve).await.unwrap();
    }

    #[tokio::test]
    async fn only_closed_ones() {
        let (core, _dir, _work, ada, repo) = with_branches(&["one", "two"]).await;
        let issue = core.create_issue(repo.id, &ada, "Bug", "").await.unwrap();
        core.set_issue_open(&issue, &ada, false).await.unwrap();
        let issue = core.issue(repo.id, issue.number).await.unwrap().unwrap();
        assert!(!core.may_delete_pull(&repo, &issue, &ada).await.unwrap());
        assert!(matches!(core.delete_pull(&repo, &issue, &ada).await, Err(Error::NotFound)));

        // It can have been reopened since the page was loaded, or merged.
        let one = closed(&core, &repo, &ada, &repo, "one").await;
        core.set_issue_open(&one, &ada, true).await.unwrap();
        refused(core.delete_pull(&repo, &one, &ada).await, "Close it first");
        core.merge_pull(&repo, &core.issue(repo.id, one.number).await.unwrap().unwrap(), &ada, keel_git::MergeStyle::Merge, false, None).await.unwrap();
        refused(core.delete_pull(&repo, &one, &ada).await, "was merged");
        assert!(pull_head(&core, &repo, one.number).await.is_some());

        let two = closed(&core, &repo, &ada, &repo, "two").await;
        core.set_archived(repo.id, true, Some(ada.id)).await.unwrap();
        let archived = core.repo_by_id(repo.id).await.unwrap().unwrap();
        assert!(!core.may_delete_pull(&archived, &two, &ada).await.unwrap());
        for repo in [&repo, &archived] {
            refused(core.delete_pull(repo, &two, &ada).await, "archived");
        }
        assert!(core.issue(repo.id, two.number).await.unwrap().is_some());
    }

    /// Makes the files of a repository older.
    fn age(path: &std::path::Path, by: Duration) {
        if path.is_dir() {
            std::fs::read_dir(path).unwrap().for_each(|entry| age(&entry.unwrap().path(), by));
        } else {
            let file = std::fs::File::open(path).unwrap();
            let was = file.metadata().unwrap().modified().unwrap();
            file.set_modified(was - by).unwrap();
        }
    }

    #[tokio::test]
    async fn commits_count_until_git_has_deleted_them() {
        let (core, _dir, work, [_, bob, eve], repo, fork) = forked(50 << 20).await;
        work.branch("big", "main");
        let big = work.commit("big.bin", noise(1, 300 << 10));
        work.push(&core, &fork, "big");
        let issue = closed(&core, &repo, &eve, &fork, "big").await;
        // Packed and measured, which the copy has done in the background.
        let used = async || {
            core.count_again();
            (core.storage_used(bob.id).await.unwrap() as i64, core.storage_used(eve.id).await.unwrap() as i64)
        };
        tokio::time::sleep(Duration::from_millis(500)).await;
        core.pack_repos().await.unwrap();
        for id in [repo.id, fork.id] {
            core.measure_repo(id).await.unwrap();
        }
        let before = used().await;
        core.delete_pull(&repo, &issue, &eve).await.unwrap();
        assert_eq!(pull_head(&core, &repo, 1).await, None);
        assert_eq!(used().await, before, "the commits are still there");
        let bytes = left(&core, &repo, 1).await.2;
        assert!((300 << 10..340 << 10).contains(&bytes), "{bytes}");
        // However long that takes.
        for secs in [0, 600, LEFTOVERS_KEPT] {
            earlier(&core, secs).await;
            core.finish_deleted_pulls(repo.id).await.unwrap();
            assert_eq!(left(&core, &repo, 1).await, (Some(big.to_string()), Some(eve.id), bytes), "after {secs} s");
        }

        // An administrator needn't wait for weeks.
        age(&core.repo_path(&repo), Duration::from_secs(3600));
        core.delete_unused(&repo).await.unwrap();
        age(&core.repo_path(&repo), keel_git::SETTLED);
        earlier(&core, 600).await;
        core.pack_repos().await.unwrap();
        assert!(!has(&core, &repo, big).await);
        assert_eq!(left(&core, &repo, 1).await, (None, None, 0), "only the number remains");
        let after = used().await;
        assert!((before.0 - after.0).abs() < 40 << 10, "Bob's {} were {}", after.0, before.0);
        assert!((before.1 - after.1 - bytes).abs() < 40 << 10, "Eve's {} were {}", after.1, before.1);
    }

    #[tokio::test]
    async fn commits_that_something_else_has() {
        let (core, _dir, work, [_, _, eve], repo, fork) = forked(50 << 20).await;
        work.branch("one", "main");
        work.commit("big.bin", noise(1, 300 << 10));
        let head = work.commit("b", "1").to_string();
        for name in ["one", "one:two"] {
            work.push(&core, &fork, name);
        }
        let one = closed(&core, &repo, &eve, &fork, "one").await;
        let two = closed(&core, &repo, &eve, &fork, "two").await;
        core.delete_pull(&repo, &one, &eve).await.unwrap();
        let bytes = left(&core, &repo, one.number).await.2;
        let finish = async |secs: i64| {
            earlier(&core, secs).await;
            core.finish_deleted_pulls(repo.id).await.unwrap();
        };
        // The other one counts for itself. But what a forced push replaced
        // may still be there.
        finish(LEFTOVERS_KEPT - 60).await;
        assert_eq!(left(&core, &repo, one.number).await, (Some(head.clone()), Some(eve.id), bytes));
        finish(61).await;
        assert_eq!(left(&core, &repo, one.number).await, (None, None, 0));
        let (counted,): (i64,) = sqlx::query_as("SELECT bytes FROM pull_copies").fetch_one(&core.db).await.unwrap();
        assert!(counted >= 300 << 10, "{counted}");
        // Somebody pushed them to a branch.
        core.delete_pull(&repo, &two, &eve).await.unwrap();
        finish(LEFTOVERS_KEPT + 1).await;
        assert_eq!(left(&core, &repo, two.number).await, (Some(head), Some(eve.id), counted), "nothing has them, but they're there");
        work.push(&core, &repo, "one:main");
        finish(0).await;
        assert_eq!(left(&core, &repo, two.number).await, (None, None, 0));
        // Of those that couldn't be opened, nothing remains.
        for bytes in [0, 5, 7] {
            core.count_left_behind(repo.id, eve.id, work.tip(), bytes).await;
        }
        assert_eq!((left(&core, &repo, -1).await.2, left(&core, &repo, -2).await.2), (5, 7));
        finish(LEFTOVERS_KEPT + 1).await;
        let numbers: Vec<(i64,)> = sqlx::query_as("SELECT number FROM deleted_pulls ORDER BY number").fetch_all(&core.db).await.unwrap();
        assert_eq!(numbers, [(one.number,), (two.number,)]);
    }

    #[tokio::test]
    async fn nothing_keeps_the_commits() {
        let (core, _dir, work, ada, repo) = with_branches(&["two", "one"]).await;
        let head = work.tip();
        let issue = closed(&core, &repo, &ada, &repo, "one").await;
        core.delete_pull(&repo, &issue, &ada).await.unwrap();
        // It can be missing already: after restoring a backup, say.
        let two = closed(&core, &repo, &ada, &repo, "two").await;
        let was = pull_head(&core, &repo, 2).await.unwrap().to_string();
        core.git(repo.id, |g| g.update_ref(&pull_ref(2), None, None)).await.unwrap();
        core.delete_pull(&repo, &two, &ada).await.unwrap();
        assert_eq!(left(&core, &repo, 2).await.0, Some(was));
        // keel stopped before it was deleted, or was just writing it.
        let keep = async || core.git(repo.id, move |g| g.update_ref(&pull_ref(1), Some(head), None)).await.unwrap();
        keep().await;
        core.finish_deleted_pulls(repo.id).await.unwrap();
        assert_eq!(pull_head(&core, &repo, 1).await, Some(head), "it may still be under way");
        earlier(&core, 600).await;
        core.finish_deleted_pulls(repo.id).await.unwrap();
        assert_eq!(pull_head(&core, &repo, 1).await, None);
        assert_eq!(left(&core, &repo, 1).await, (None, None, 0));
    }

    /// Either the ref or the database can be without them.
    #[tokio::test]
    async fn which_commits_it_had() {
        let (core, _dir, work, ada, repo) = with_branches(&["one", "two"]).await;
        let had = async |number: i64| left(&core, &repo, number).await.0;
        let one = closed(&core, &repo, &ada, &repo, "one").await;
        sqlx::query("UPDATE pull_requests SET head_commit = NULL").execute(&core.db).await.unwrap();
        core.delete_pull(&repo, &one, &ada).await.unwrap();
        assert_eq!(had(1).await, Some(work.git(&["rev-parse", "one"])));
        let two = closed(&core, &repo, &ada, &repo, "two").await;
        core.git(repo.id, |g| g.update_ref(&pull_ref(2), None, None)).await.unwrap();
        core.delete_pull(&repo, &two, &ada).await.unwrap();
        assert_eq!(had(2).await, Some(work.git(&["rev-parse", "two"])));
    }

    /// Others have the same numbers.
    #[tokio::test]
    async fn each_repository_on_its_own() {
        let (core, _dir, work, ada, repo) = with_branches(&[]).await;
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let other = core.create_repo(&ada, "other", "", false).await.unwrap();
        let mut had = Vec::new();
        for repo in [&repo, &other] {
            let head = work.commit("b", &repo.name).to_string();
            work.push(&core, repo, "main");
            sqlx::query("INSERT INTO deleted_pulls (repo_id, number, deleted_at, head_commit, user_id, bytes) VALUES (?1, 1, ?2, ?3, ?4, 100)")
                .bind(repo.id)
                .bind(now() - 3600)
                .bind(&head)
                .bind(eve.id)
                .execute(&core.db)
                .await
                .unwrap();
            had.push((Some(head), Some(eve.id), 100));
        }
        let finish = async || {
            core.finish_deleted_pulls(repo.id).await.unwrap();
            [left(&core, &repo, 1).await, left(&core, &other, 1).await]
        };
        assert_eq!(finish().await[..], had, "their commits are still there");
        sqlx::query("UPDATE deleted_pulls SET bytes = 0 WHERE repo_id = ?1").bind(repo.id).execute(&core.db).await.unwrap();
        had[0] = (None, None, 0);
        for _ in 0..2 {
            assert_eq!(finish().await[..], had);
        }
        // Without her account, they count for nobody.
        let used = async || {
            core.measure_repo(other.id).await.unwrap();
            core.storage_used(ada.id).await.unwrap()
        };
        let before = used().await;
        assert!(before > 100);
        core.delete_user(&ada, &eve).await.unwrap();
        had[1].1 = None;
        assert_eq!(finish().await[..], had);
        assert_eq!(used().await, before);
    }

    #[tokio::test]
    async fn everything_goes_with_it() {
        let (core, _dir, work, [ada, bob, eve], repo, fork) = forked(50 << 20).await;
        work.branch("one", "main");
        work.commit("b", "1");
        work.push(&core, &fork, "one");
        core.set_watching(ada.id, repo.id, true).await.unwrap();
        let before = core.create_issue(repo.id, &bob, "Before", "").await.unwrap();
        let issue = core.create_pull(&repo, &eve, "One", "@ada", "main", &fork, "one", false).await.unwrap();
        let after = core.create_issue(repo.id, &bob, "After", "").await.unwrap();
        core.add_comment(&issue, &bob, "No").await.unwrap();
        let comment = core.comments(issue.id).await.unwrap()[0].id;
        core.toggle_reaction(&issue, Some(comment), &eve, "heart").await.unwrap();
        let project = core.create_project(ProjectOwner::Repo(repo.id), &bob, "Plan", "", true).await.unwrap();
        let column = core.project_columns(project.id).await.unwrap()[2].id;
        for issue in [&before, &issue, &after] {
            core.add_issue_card(&project, column, issue, &bob).await.unwrap();
        }
        let second = core.create_project(ProjectOwner::Repo(repo.id), &bob, "Later", "", true).await.unwrap();
        let first_column = core.project_columns(second.id).await.unwrap()[0].id;
        core.add_issue_card(&second, first_column, &issue, &bob).await.unwrap();
        core.set_issue_open(&issue, &bob, false).await.unwrap();
        core.mark_all_read(bob.id).await.unwrap();
        let unread = core.unread_notifications(ada.id).await.unwrap();
        sqlx::query("UPDATE projects SET updated_at = 0").execute(&core.db).await.unwrap();
        core.delete_pull(&repo, &issue, &bob).await.unwrap();
        assert_eq!(core.unread_notifications(ada.id).await.unwrap(), unread - 1);
        let cards: Vec<_> = core.project_cards(project.id).await.unwrap().into_iter().map(|c| (c.issue_id, c.position)).collect();
        assert_eq!(cards, [(Some(before.id), 0), (Some(after.id), 1)]);
        assert!(core.project_cards(second.id).await.unwrap().is_empty());
        let boards = core.projects(ProjectOwner::Repo(repo.id), None, 0, 9).await.unwrap();
        assert!(boards.len() == 2 && boards.iter().all(|board| board.updated_at > 0));
        let feed = core.feed(&ada, None, 100).await.unwrap();
        assert!(!feed.is_empty() && feed.iter().all(|event| event.issue_title.as_deref() != Some("One")));
        let broken: Vec<(String,)> = sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check").fetch_all(&core.db).await.unwrap();
        assert_eq!(broken, []);
    }

    #[tokio::test]
    async fn whoever_comes_too_late() {
        let (core, _dir, work, ada, repo) = with_branches(&["one"]).await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let head = work.tip().to_string();
        let issue = core.create_pull(&repo, &ada, "One", "", "main", &repo, "one", false).await.unwrap();
        let comment = core.add_comment(&issue, &ada, "Hm").await.unwrap();
        let comment = core.comment(issue.id, comment).await.unwrap().unwrap();
        let project = core.create_project(ProjectOwner::Repo(repo.id), &ada, "Plan", "", true).await.unwrap();
        let column = core.project_columns(project.id).await.unwrap()[0].id;
        let card = core.add_issue_card(&project, column, &issue, &ada).await.unwrap();
        let label = core.label_by_name(repo.id, "bug").await.unwrap().unwrap().id;
        let milestone = core.create_milestone(repo.id, "v1", "", None).await.unwrap();
        let line = crate::InlineAnchor { path: "one".into(), new_side: true, line: 1, commit_id: work.tip(), blob_id: work.tip(), hunk: "@@ -0,0 +1 @@\n+1".into() };
        core.set_issue_open(&issue, &ada, false).await.unwrap();
        // They all have it as it was before.
        core.delete_pull(&repo, &issue, &ada).await.unwrap();
        let mut done: Vec<(&str, Result<()>)> = Vec::new();
        done.push(("comment", core.add_comment(&issue, &ada, "Too late").await.map(drop)));
        done.push(("edit comment", core.edit_comment(&comment, &ada, "Too late", None).await));
        done.push(("delete comment", core.delete_comment(&comment, &ada).await));
        done.push(("edit", core.edit_issue(&issue, &ada, Some("Late"), None, None).await));
        done.push(("review", core.add_review(&issue, &bob, crate::Verdict::Approved, "", Some(head.as_str())).await.map(drop)));
        done.push(("comment on a line", core.add_inline_comment(&issue, &bob, &line, "Too late").await.map(drop)));
        done.push(("reviewers", core.set_review_requests(&repo, &issue, &ada, &[bob.id]).await));
        done.push(("labels", core.set_issue_labels(&issue, &ada, &[label]).await));
        done.push(("assignees", core.set_assignees(&repo, &issue, &ada, &[ada.id]).await));
        done.push(("milestone", core.set_issue_milestone(&issue, &ada, Some(milestone)).await));
        done.push(("subscribe", core.set_subscription(ada.id, issue.id, true).await));
        done.push(("react", core.toggle_reaction(&issue, None, &ada, "heart").await.map(drop)));
        done.push(("react to a comment", core.add_reaction(&issue, Some(comment.id), &ada, "heart").await.map(drop)));
        done.push(("card", core.add_issue_card(&project, column, &issue, &ada).await.map(drop)));
        done.push(("move card", core.move_card(&project, card, column, 0, &ada).await));
        done.push(("draft", core.set_draft(&repo, &issue, &ada, true).await));
        done.push(("close", core.set_issue_open(&issue, &ada, false).await));
        let closed = Issue { state: "closed".into(), ..issue.clone() };
        done.push(("reopen", core.set_issue_open(&closed, &ada, true).await));
        done.push(("merge", core.merge_pull(&repo, &issue, &ada, keel_git::MergeStyle::Merge, false, None).await.map(drop)));
        for (what, done) in done {
            assert!(!matches!(done, Err(Error::Internal(_))), "{what}: {done:?}");
        }
        core.sync_pulls(repo.id, Some(ada.id)).await.unwrap();
        assert_eq!(pull_head(&core, &repo, 1).await, None);
        // A card can also go while it's about to be moved.
        let card = core.add_note_card(&project, column, "Going", &ada).await.unwrap();
        let mut writing = core.write_tx().await.unwrap();
        let moving = tokio::spawn({
            let (core, project, ada) = (core.clone(), project.clone(), ada.clone());
            async move { core.move_card(&project, card, column, 0, &ada).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        sqlx::query("DELETE FROM project_cards WHERE id = ?1").bind(card).execute(&mut *writing).await.unwrap();
        writing.commit().await.unwrap();
        assert!(matches!(moving.await.unwrap(), Err(Error::NotFound)));
    }

    /// Pages that show it as it was before look for new commits in the fork.
    #[tokio::test]
    async fn no_commits_come_afterwards() {
        let (core, _dir, work, [_, _, eve], repo, fork) = forked(50 << 20).await;
        work.branch("one", "main");
        work.commit("b", "1");
        work.push(&core, &fork, "one");
        let issue = core.create_pull(&repo, &eve, "One", "", "main", &fork, "one", false).await.unwrap();
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        let newer = work.commit("big.bin", noise(1, 300 << 10));
        work.push(&core, &fork, "one");
        core.set_issue_open(&issue, &eve, false).await.unwrap();
        core.delete_pull(&repo, &issue, &eve).await.unwrap();
        let before = left(&core, &repo, 1).await;
        let tips = core.pull_tips_by(&issue, &pull, None).await.unwrap();
        assert_eq!((tips.head, tips.behind), (None, Some(crate::Behind::Copying)));
        core.sync_pulls(fork.id, Some(eve.id)).await.unwrap();
        assert!(!has(&core, &repo, newer).await && pull_head(&core, &repo, 1).await.is_none());
        assert_eq!(left(&core, &repo, 1).await, before);
        let (copies,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM pull_copies").fetch_one(&core.db).await.unwrap();
        assert_eq!(copies, 0);
    }

    #[tokio::test]
    async fn not_while_it_is_merged_or_copied() {
        let (core, _dir, work, [_, bob, eve], repo, fork) = forked(50 << 20).await;
        work.branch("one", "main");
        let head = work.commit("b", "1");
        work.push(&core, &fork, "one");
        let issue = closed(&core, &repo, &eve, &fork, "one").await;
        // Its merge is in the branch, but not written down yet. Or somebody
        // reopens it meanwhile.
        let sync = core.pull_sync.of(repo.id);
        for (state, why) in [("merged", "was merged"), ("open", "Close it first")] {
            let turn = sync.merging.lock().await;
            let deletion = {
                let (core, repo, issue, bob) = (core.clone(), repo.clone(), issue.clone(), bob.clone());
                tokio::spawn(async move { core.delete_pull(&repo, &issue, &bob).await })
            };
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(!deletion.is_finished());
            let becomes = async |state: &str| sqlx::query("UPDATE issues SET state = ?1").bind(state).execute(&core.db).await.unwrap();
            becomes(state).await;
            drop(turn);
            refused(deletion.await.unwrap(), why);
            assert_eq!(pull_head(&core, &repo, 1).await, Some(head));
            becomes("closed").await;
        }

        let copying = crate::fork_commits::tests::copying(&core, &issue);
        let busy = core.delete_pull(&repo, &issue, &bob).await;
        assert!(matches!(&busy, Err(Error::Busy(why)) if why.contains("being copied")), "{busy:?}");
        drop(copying);
        core.delete_pull(&repo, &issue, &bob).await.unwrap();

        // New commits wait to be copied when it's closed: then they aren't.
        work.push(&core, &fork, "one:two");
        let issue = core.create_pull(&repo, &eve, "Two", "", "main", &fork, "two", false).await.unwrap();
        let pull = core.pull(issue.id).await.unwrap().unwrap();
        let turn = core.fork_copies.turn_to_open(eve.id).await.unwrap();
        let newer = work.commit("c", "1");
        work.push(&core, &fork, "one:two");
        let soon = tokio::time::Instant::now() + Duration::from_millis(50);
        assert_eq!(core.pull_tips_by(&issue, &pull, Some(soon)).await.unwrap().behind, Some(crate::Behind::Copying));
        core.set_issue_open(&issue, &eve, false).await.unwrap();
        core.delete_pull(&repo, &issue, &bob).await.unwrap();
        drop(turn);
        // Whoever comes next has to wait for those before.
        drop(core.fork_copies.turn_to_open(eve.id).await.unwrap());
        assert!(pull_head(&core, &repo, 2).await.is_none() && !has(&core, &repo, newer).await);
    }

    #[tokio::test]
    async fn not_without_the_right_to() {
        let (core, _dir, _work, ada, repo) = with_branches(&["one"]).await;
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        core.set_collaborator(&repo, "bob", Access::Admin).await.unwrap();
        let issue = closed(&core, &repo, &ada, &repo, "one").await;
        let sync = core.pull_sync.of(repo.id);
        let turn = sync.merging.lock().await;
        let deletion = {
            let (core, repo, issue, bob) = (core.clone(), repo.clone(), issue.clone(), bob.clone());
            tokio::spawn(async move { core.delete_pull(&repo, &issue, &bob).await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        // It's taken away while the deletion waits.
        core.set_collaborator(&repo, "bob", Access::Read).await.unwrap();
        drop(turn);
        refused(deletion.await.unwrap(), "Only administrators");
        assert!(core.issue(repo.id, 1).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn telling_others() {
        let (core, _dir, work, [_, bob, eve], repo, fork) = forked(50 << 20).await;
        let hook = HookOwner::Repo(repo.id);
        let hook = core.create_webhook(hook, "https://ci.example.com/x", "", &["pull_request".to_owned()], true).await.unwrap();
        work.branch("one", "main");
        let head = work.commit("b", "1");
        work.push(&core, &fork, "one");
        let issue = closed(&core, &repo, &eve, &fork, "one").await;
        // Once, whoever else deletes it at the same time.
        let both = tokio::join!(core.delete_pull(&repo, &issue, &bob), core.delete_pull(&repo, &issue, &bob));
        assert!(matches!(both, (Ok(()), Ok(()))), "{both:?}");
        let sent: Vec<(String, String)> =
            sqlx::query_as("SELECT action, payload FROM webhook_deliveries WHERE hook_id = ?1 ORDER BY id").bind(hook.id).fetch_all(&core.db).await.unwrap();
        assert_eq!(sent.iter().map(|(action, _)| action.as_str()).collect::<Vec<_>>(), ["", "opened", "closed", "deleted"], "after the ping");
        let told: serde_json::Value = serde_json::from_str(&sent[3].1).unwrap();
        assert_eq!((&told["number"], &told["sender"]["login"]), (&1.into(), &"bob".into()));
        assert_eq!(told["pull_request"]["head"]["sha"], head.to_string());
    }
}
