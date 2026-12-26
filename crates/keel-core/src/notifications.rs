//! Notifications: an inbox of issues and pull requests with new activity.
//!
//! Someone hears about activity on an issue when they are assigned to it,
//! mentioned in it, wrote it, commented on it, subscribed to it or watch
//! its repository, unless they unsubscribed from it, did it themselves or
//! can no longer read the repository. Each person has at most one
//! notification per issue, which new activity marks unread again.

use std::collections::HashMap;

use crate::references::mentions;
use crate::{Core, Issue, Result, User, now};

/// How many days notifications are kept after the last news: read ones, and
/// unread ones.
const KEEP_READ: i64 = 180;
const KEEP_UNREAD: i64 = 365;

/// SQL condition: the notification's user `n.user_id` can (still) read
/// repository `r`, as [`Core::access`] decides. Removed collaborators and
/// members keep their notifications, but don't see them.
macro_rules! still_readable {
    () => {
        "(r.is_private = 0 OR r.owner_id = n.user_id
          OR EXISTS (SELECT 1 FROM users me WHERE me.id = n.user_id AND me.is_admin)
          OR EXISTS (SELECT 1 FROM collaborators c WHERE c.repo_id = r.id AND c.user_id = n.user_id)
          OR EXISTS (SELECT 1 FROM org_members m WHERE m.org_id = r.owner_id AND m.user_id = n.user_id))"
    };
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct Notification {
    pub id: i64,
    pub issue_id: i64,
    pub owner: String,
    pub repo: String,
    pub number: i64,
    pub title: String,
    pub is_pull: bool,
    /// The issue's state: open, closed or merged.
    pub state: String,
    /// Why the user is notified: assigned, review_requested, mentioned,
    /// author, participating, subscribed or watching.
    pub reason: String,
    /// What happened last, e.g. `commented`.
    pub activity: String,
    pub actor: Option<String>,
    pub unread: bool,
    pub updated_at: i64,
}

/// Whether someone follows an issue, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subscription {
    pub subscribed: bool,
    /// `assigned`, `review_requested`, `author`, `participating`,
    /// `watching`, `subscribed`
    /// (explicitly), `unsubscribed` (explicitly) or `none`.
    pub reason: &'static str,
}

impl Core {
    // -- Watching repositories ----------------------------------------------

    pub async fn set_watching(&self, user_id: i64, repo_id: i64, on: bool) -> Result<()> {
        let sql = if on {
            "INSERT OR IGNORE INTO watches (user_id, repo_id, created_at) VALUES (?1, ?2, ?3)"
        } else {
            "DELETE FROM watches WHERE user_id = ?1 AND repo_id = ?2 AND ?3 = ?3"
        };
        sqlx::query(sql).bind(user_id).bind(repo_id).bind(now()).execute(&self.db).await?;
        Ok(())
    }

    pub async fn is_watching(&self, user_id: i64, repo_id: i64) -> Result<bool> {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM watches WHERE user_id = ?1 AND repo_id = ?2")
            .bind(user_id)
            .bind(repo_id)
            .fetch_one(&self.db)
            .await?;
        Ok(n > 0)
    }

    pub async fn watcher_count(&self, repo_id: i64) -> Result<i64> {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM watches WHERE repo_id = ?1")
            .bind(repo_id)
            .fetch_one(&self.db)
            .await?;
        Ok(n)
    }

    // -- Subscribing to one issue -------------------------------------------

    pub async fn set_subscription(&self, user_id: i64, issue_id: i64, on: bool) -> Result<()> {
        sqlx::query(
            "INSERT INTO issue_subscriptions (user_id, issue_id, subscribed) VALUES (?1, ?2, ?3)
             ON CONFLICT (user_id, issue_id) DO UPDATE SET subscribed = excluded.subscribed",
        )
        .bind(user_id)
        .bind(issue_id)
        .bind(on)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    pub async fn subscription(&self, user: &User, issue: &Issue) -> Result<Subscription> {
        let (explicit, assigned, requested, commented, watching): (Option<bool>, bool, bool, bool, bool) = sqlx::query_as(
            "SELECT (SELECT subscribed FROM issue_subscriptions WHERE user_id = ?1 AND issue_id = ?2),
                    EXISTS (SELECT 1 FROM issue_assignees WHERE user_id = ?1 AND issue_id = ?2),
                    EXISTS (SELECT 1 FROM review_requests WHERE user_id = ?1 AND issue_id = ?2),
                    EXISTS (SELECT 1 FROM comments WHERE author_id = ?1 AND issue_id = ?2
                            AND kind IN ('comment', 'inline', 'approved', 'changes_requested')),
                    EXISTS (SELECT 1 FROM watches WHERE user_id = ?1 AND repo_id = ?3)",
        )
        .bind(user.id)
        .bind(issue.id)
        .bind(issue.repo_id)
        .fetch_one(&self.db)
        .await?;
        let (subscribed, reason) = match explicit {
            Some(true) => (true, "subscribed"),
            Some(false) => (false, "unsubscribed"),
            None if assigned => (true, "assigned"),
            None if requested => (true, "review_requested"),
            None if issue.is_author(user) => (true, "author"),
            None if commented => (true, "participating"),
            None if watching => (true, "watching"),
            None => (false, "none"),
        };
        Ok(Subscription { subscribed, reason })
    }

    // -- Sending ------------------------------------------------------------

    /// Notifies everyone following `issue` that `actor` did `activity`
    /// (e.g. "commented"), and those mentioned in `text`. With `only`,
    /// notifies just that user (e.g. someone who was assigned).
    pub(crate) async fn notify(
        &self,
        issue: &Issue,
        actor: Option<i64>,
        activity: &str,
        text: &str,
        only: Option<(i64, &'static str)>,
    ) -> Result<()> {
        let Some(repo) = self.repo_by_id(issue.repo_id).await? else {
            return Ok(());
        };
        // Strongest reason first; `or_insert` keeps it.
        let mut recipients: HashMap<i64, &'static str> = HashMap::new();
        if let Some((user_id, reason)) = only {
            recipients.insert(user_id, reason);
        } else {
            let ids = |sql: &'static str| {
                let db = self.db.clone();
                async move {
                    let rows: Vec<(i64,)> = sqlx::query_as(sql).bind(issue.id).bind(issue.repo_id).fetch_all(&db).await?;
                    Ok::<_, crate::Error>(rows.into_iter().map(|(id,)| id))
                }
            };
            for id in ids("SELECT user_id FROM issue_assignees WHERE issue_id = ?1 AND ?2 = ?2").await? {
                recipients.entry(id).or_insert("assigned");
            }
            for id in ids("SELECT user_id FROM review_requests WHERE issue_id = ?1 AND ?2 = ?2").await? {
                recipients.entry(id).or_insert("review_requested");
            }
            if text.contains('@') {
                let text = text.to_owned();
                let names = tokio::task::spawn_blocking(move || mentions(&text)).await.map_err(anyhow::Error::from)?;
                for name in names {
                    if let Some(user) = self.user_by_name(&name).await? {
                        recipients.entry(user.id).or_insert("mentioned");
                    }
                }
            }
            if let Some(author) = issue.author_id {
                recipients.entry(author).or_insert("author");
            }
            for id in ids(
                "SELECT DISTINCT author_id FROM comments WHERE issue_id = ?1 AND ?2 = ?2 AND author_id IS NOT NULL
                 AND kind IN ('comment', 'inline', 'approved', 'changes_requested')",
            )
            .await?
            {
                recipients.entry(id).or_insert("participating");
            }
            for id in ids("SELECT user_id FROM issue_subscriptions WHERE issue_id = ?1 AND subscribed = 1 AND ?2 = ?2").await? {
                recipients.entry(id).or_insert("subscribed");
            }
            for id in ids("SELECT user_id FROM watches WHERE repo_id = ?2 AND ?1 = ?1").await? {
                recipients.entry(id).or_insert("watching");
            }
            for id in ids("SELECT user_id FROM issue_subscriptions WHERE issue_id = ?1 AND subscribed = 0 AND ?2 = ?2").await? {
                recipients.remove(&id);
            }
        }
        if let Some(actor) = actor {
            recipients.remove(&actor);
        }

        let now = now();
        let by = match actor {
            Some(id) => self.user_by_id(id).await?,
            None => None,
        };
        let mut deliveries = Vec::new();
        for (user_id, reason) in recipients {
            let Some(user) = self.user_by_id(user_id).await?.filter(|u| !u.is_org() && !u.disabled) else {
                continue;
            };
            if self.access(&repo, Some(&user)).await? == crate::Access::None {
                continue;
            }
            deliveries.push((user, reason));
        }
        if deliveries.is_empty() {
            return Ok(());
        }
        let mut tx = self.write_tx().await?;
        for (user, reason) in &deliveries {
            sqlx::query(
                "INSERT INTO notifications (user_id, issue_id, reason, activity, actor_id, unread, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)
                 ON CONFLICT (user_id, issue_id) DO UPDATE SET reason = excluded.reason,
                    activity = excluded.activity, actor_id = excluded.actor_id, unread = 1,
                    updated_at = excluded.updated_at",
            )
            .bind(user.id)
            .bind(issue.id)
            .bind(*reason)
            .bind(activity)
            .bind(actor)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        for (user, reason) in &deliveries {
            self.unread_cache.invalidate(&user.id);
            self.email_notification(user, &repo, issue, reason, by.as_ref(), activity, text)
                .await?;
        }
        Ok(())
    }

    // -- The inbox ----------------------------------------------------------

    /// A user's notifications, most recent first.
    pub async fn notifications(&self, user_id: i64, unread_only: bool, offset: i64, limit: i64) -> Result<Vec<Notification>> {
        let sql = if unread_only {
            concat!(
                "SELECT n.id, n.issue_id, o.username AS owner, r.name AS repo, i.number, i.title, i.is_pull, i.state,
                    n.reason, n.activity, a.username AS actor, n.unread, n.updated_at
                 FROM notifications n
                 JOIN issues i ON i.id = n.issue_id
                 JOIN repositories r ON r.id = i.repo_id
                 JOIN users o ON o.id = r.owner_id
                 LEFT JOIN users a ON a.id = n.actor_id
                 WHERE n.user_id = ?1 AND n.unread = 1 AND ",
                still_readable!(),
                " ORDER BY n.updated_at DESC, n.id DESC LIMIT ?2 OFFSET ?3",
            )
        } else {
            concat!(
                "SELECT n.id, n.issue_id, o.username AS owner, r.name AS repo, i.number, i.title, i.is_pull, i.state,
                    n.reason, n.activity, a.username AS actor, n.unread, n.updated_at
                 FROM notifications n
                 JOIN issues i ON i.id = n.issue_id
                 JOIN repositories r ON r.id = i.repo_id
                 JOIN users o ON o.id = r.owner_id
                 LEFT JOIN users a ON a.id = n.actor_id
                 WHERE n.user_id = ?1 AND ",
                still_readable!(),
                " ORDER BY n.updated_at DESC, n.id DESC LIMIT ?2 OFFSET ?3",
            )
        };
        Ok(sqlx::query_as(sql).bind(user_id).bind(limit).bind(offset).fetch_all(&self.db).await?)
    }

    /// The first of [`inbox_counts`](Self::inbox_counts), for tests.
    pub async fn unread_notifications(&self, user_id: i64) -> Result<i64> {
        Ok(self.inbox_counts(user_id).await?.0)
    }

    /// How many unread notifications somebody has, and how many invitations
    /// wait for their answer. Both together are the number next to the bell.
    pub async fn inbox_counts(&self, user_id: i64) -> Result<(i64, i64)> {
        if let Some(cached) = self.unread_cache.get(&user_id) {
            return Ok(cached);
        }
        let counts: (i64, i64) = sqlx::query_as(concat!(
            "SELECT (SELECT COUNT(*) FROM notifications n
                     JOIN issues i ON i.id = n.issue_id
                     JOIN repositories r ON r.id = i.repo_id
                     WHERE n.user_id = ?1 AND n.unread = 1 AND ",
            still_readable!(),
            "),
             (SELECT COUNT(*)",
            crate::invitations::working_invitations!(),
            " AND n.user_id = ?1 AND n.declined = 0)",
        ))
        .bind(user_id)
        .fetch_one(&self.db)
        .await?;
        self.unread_cache.insert(user_id, counts);
        Ok(counts)
    }

    /// Marks the notification about an issue read (when it is viewed).
    /// Returns whether there was an unread one.
    pub async fn mark_issue_read(&self, user_id: i64, issue_id: i64) -> Result<bool> {
        let done = sqlx::query("UPDATE notifications SET unread = 0 WHERE user_id = ?1 AND issue_id = ?2 AND unread = 1")
            .bind(user_id)
            .bind(issue_id)
            .execute(&self.db)
            .await?;
        if done.rows_affected() > 0 {
            self.unread_cache.invalidate(&user_id);
        }
        Ok(done.rows_affected() > 0)
    }

    pub async fn mark_notification_read(&self, user_id: i64, id: i64) -> Result<()> {
        sqlx::query("UPDATE notifications SET unread = 0 WHERE user_id = ?1 AND id = ?2")
            .bind(user_id)
            .bind(id)
            .execute(&self.db)
            .await?;
        self.unread_cache.invalidate(&user_id);
        Ok(())
    }

    pub async fn mark_all_read(&self, user_id: i64) -> Result<()> {
        sqlx::query("UPDATE notifications SET unread = 0 WHERE user_id = ?1")
            .bind(user_id)
            .execute(&self.db)
            .await?;
        self.unread_cache.invalidate(&user_id);
        Ok(())
    }

    /// Forgets the notifications of issues that nothing has happened to for a
    /// long time.
    pub(crate) async fn prune_notifications(&self) -> Result<()> {
        let days_ago = |days: i64| now() - days * 86_400;
        self.in_parts(
            "DELETE FROM notifications
             WHERE id IN (SELECT id FROM notifications WHERE unread = 0 AND updated_at < ?1 LIMIT ?2)",
            days_ago(KEEP_READ),
        )
        .await?;
        // Finding these means looking at all, which mustn't keep others from
        // writing.
        let unread: Vec<(i64,)> = sqlx::query_as("SELECT id FROM notifications WHERE unread = 1 AND updated_at < ?1")
            .bind(days_ago(KEEP_UNREAD))
            .fetch_all(&self.db)
            .await?;
        for some in unread.chunks(1000) {
            let ids: Vec<i64> = some.iter().map(|(id,)| *id).collect();
            sqlx::query("DELETE FROM notifications WHERE updated_at < ?1 AND id IN (SELECT value FROM json_each(?2))")
                .bind(days_ago(KEEP_UNREAD))
                .bind(serde_json::to_string(&ids).map_err(anyhow::Error::from)?)
                .execute(&self.db)
                .await?;
        }
        if !unread.is_empty() {
            self.unread_cache.invalidate_all();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn who_hears_about_what() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let eve = core.register("eve", "eve@example.com", "password1").await.unwrap();
        let dan = core.register("dan", "dan@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        let secret = core.create_repo(&ada, "secret", "", true).await.unwrap();
        core.set_watching(ada.id, repo.id, true).await.unwrap();
        core.set_watching(ada.id, secret.id, true).await.unwrap();
        assert_eq!(core.watcher_count(repo.id).await.unwrap(), 1);

        // Bob opens an issue mentioning eve: ada (watching) and eve hear.
        let issue = core.create_issue(repo.id, &bob, "Crash", "cc @eve").await.unwrap();
        let inbox = |u: i64| {
            let core = core.clone();
            async move { core.notifications(u, true, 0, 50).await.unwrap() }
        };
        assert_eq!(inbox(ada.id).await[0].reason, "watching");
        assert_eq!(inbox(eve.id).await[0].reason, "mentioned");
        assert!(inbox(bob.id).await.is_empty(), "not about your own activity");
        assert!(inbox(dan.id).await.is_empty());

        // Ada comments: bob (author) and eve hear; dan subscribes.
        core.mark_issue_read(bob.id, issue.id).await.unwrap();
        core.add_comment(&issue, &ada, "Thanks").await.unwrap();
        let n = &inbox(bob.id).await[0];
        assert_eq!((n.reason.as_str(), n.activity.as_str(), n.actor.as_deref()), ("author", "commented", Some("ada")));
        core.set_subscription(dan.id, issue.id, true).await.unwrap();
        core.set_subscription(eve.id, issue.id, false).await.unwrap();
        core.mark_all_read(eve.id).await.unwrap();
        core.add_comment(&issue, &bob, "More").await.unwrap();
        assert_eq!(inbox(dan.id).await[0].reason, "subscribed");
        assert!(inbox(eve.id).await.is_empty(), "unsubscribed");
        assert_eq!(core.unread_notifications(ada.id).await.unwrap(), 1, "one per issue");
        assert_eq!(core.subscription(&dan, &issue).await.unwrap().reason, "subscribed");
        assert_eq!(core.subscription(&ada, &issue).await.unwrap().reason, "participating");
        assert_eq!(core.subscription(&eve, &issue).await.unwrap(), Subscription { subscribed: false, reason: "unsubscribed" });

        // Assigning notifies only the assignee.
        core.mark_all_read(ada.id).await.unwrap();
        core.set_collaborator(&repo, "dan", crate::Access::Write).await.unwrap();
        core.mark_all_read(dan.id).await.unwrap();
        core.set_assignees(&repo, &issue, &bob, &[dan.id]).await.unwrap();
        assert_eq!(inbox(dan.id).await[0].reason, "assigned");
        assert!(inbox(ada.id).await.is_empty());

        // Mentions in private repositories reach only those with access.
        core.create_issue(secret.id, &ada, "Plans", "@eve look").await.unwrap();
        assert!(inbox(eve.id).await.is_empty());

        // Losing access hides them again.
        core.set_collaborator(&secret, "eve", crate::Access::Read).await.unwrap();
        core.create_issue(secret.id, &ada, "More plans", "@eve look").await.unwrap();
        assert_eq!(inbox(eve.id).await[0].title, "More plans");
        assert_eq!(core.unread_notifications(eve.id).await.unwrap(), 1);
        core.remove_collaborator(secret.id, eve.id).await.unwrap();
        assert!(inbox(eve.id).await.is_empty());
        assert_eq!(core.unread_notifications(eve.id).await.unwrap(), 0);

        core.mark_issue_read(dan.id, issue.id).await.unwrap();
        assert_eq!(core.unread_notifications(dan.id).await.unwrap(), 0);
        assert_eq!(core.notifications(dan.id, false, 0, 50).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn old_ones_are_forgotten() {
        let (core, _dir) = Core::for_tests().await;
        let ada = core.register("ada", "ada@example.com", "password1").await.unwrap();
        let bob = core.register("bob", "bob@example.com", "password1").await.unwrap();
        let repo = core.create_repo(&ada, "engine", "", false).await.unwrap();
        for title in ["read", "read lately", "unread for long", "unread for a year"] {
            core.create_issue(repo.id, &bob, title, "@ada").await.unwrap();
        }
        for (number, unread, days) in [(1, false, KEEP_READ + 1), (2, false, KEEP_READ - 1), (3, true, KEEP_UNREAD - 1), (4, true, KEEP_UNREAD + 1)] {
            let sql = "UPDATE notifications SET unread = ?2, updated_at = ?3
                       WHERE issue_id = (SELECT id FROM issues WHERE number = ?1)";
            sqlx::query(sql).bind(number).bind(unread).bind(now() - days * 86_400).execute(&core.db).await.unwrap();
        }
        assert_eq!(core.unread_notifications(ada.id).await.unwrap(), 2);
        core.prune_notifications().await.unwrap();
        let left = core.notifications(ada.id, false, 0, 10).await.unwrap();
        assert_eq!(left.iter().map(|n| n.title.as_str()).collect::<Vec<_>>(), ["read lately", "unread for long"]);
        assert_eq!(core.unread_notifications(ada.id).await.unwrap(), 1);
    }
}
